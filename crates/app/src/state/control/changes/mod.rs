//! What `colab-playground ctl` may change: starting and stopping runtimes, extending or setting
//! their auto-stop, forwarding their ports, refreshing what the app shows, switching accounts,
//! and the operations that follow those changes.
//!
//! A command that changes something changes nothing without `yes`: it answers with what it
//! would do, from what the window's own confirmation shows, or is refused with the code the
//! change would get. A start goes through the New session dialog's provision, and the rest
//! through what the window's own buttons call, so the window shows them, the quit prompt knows
//! about them and the same limits hold. No argument loosens a cost guard; those stay with the
//! person at the window, and so does cancelling an auto-stop. An extension adds what the
//! window's Extend adds, and only once no more than that is left: a program in a loop could
//! otherwise pile up time without end, and the runtime limit can be the only cost guard the user
//! has on. Setting an auto-stop gives one only to a runtime that has none, so it cannot stand in
//! for an extension. A change that would get in the way of what the window is doing (closing,
//! updating, changing accounts, a start under way, a dialog holding what someone entered) is
//! refused, not queued.
//!
//! Each change gets an operation id: every one waits on a backend call, which the owner, which
//! answers one request at a time, never waits for. The record keeps the outcome itself, because
//! the window drops or replaces what showed it. An id starts with a part drawn at random once per
//! run, so an id from before a restart is unknown here instead of naming another operation.
//! Nothing ends an operation when the client that began it goes away: cancelling a start gives
//! the runtime back, so only its own command does that.

use std::{
    collections::HashMap,
    time::{Duration, SystemTime},
};

use colab_playground_core::{
    Error, ErrorKind,
    accounts::{Account, AccountId},
    backend::{
        Extension, Runtime, RuntimeRef, accelerator_prefix, extension_due, generate_session_name,
    },
    clock::{serde_dur, serde_secs},
    guard::GuardPolicy,
    provision::{ProvisionEvent, ProvisionOutcome, ProvisionSpec},
    sessions::Accelerator,
    tunnel::{TunnelId, TunnelInfo, TunnelSpec, TunnelState},
    usage::RateFigure,
};
use ely_gpui_component::{feedback::Toast, primitives::Severity};
use gpui::Context;
use serde::Serialize;

use super::RuntimeAnswer;
use crate::{
    control::{
        CancelArgs, CloseForwardArgs, Code, ExtendArgs, ForwardArgs, OperationState, RefreshArgs,
        SetAutoStopArgs, StartArgs, StopArgs, SwitchAccountArgs,
    },
    i18n::{keys, tr_args},
    state::{
        AccountDialog, AppState, FORWARD_START_PORT, Load, Op, Overlay, ProvisionPhase,
        SignInStatus, Start, UpdatePhase, key_of, local_url, provision::push_step, runtime_label,
    },
};

/// Operations that ended and can still be read; older ones are forgotten.
pub const ENDED_OPERATIONS_KEPT: usize = 100;

/// Why a command is not done, with a message for people.
pub(super) struct Refusal {
    pub(super) code: Code,
    pub(super) message: String,
}

impl Refusal {
    fn new(code: Code, message: impl Into<String>) -> Self {
        Refusal {
            code,
            message: message.into(),
        }
    }
}

mod exec;

pub use exec::{CODE_POLL, OUTPUT_KEPT, RUNNING_CODE_LIMIT};

pub(crate) struct Operations {
    /// The random part of this run's ids.
    run: String,
    count: u64,
    /// Oldest first.
    list: Vec<Operation>,
    /// The name a preview of a start without a name showed, by hardware: the start after it
    /// uses that name, as the dialog starts under the name it shows.
    suggested: HashMap<Accelerator, String>,
}

impl Default for Operations {
    fn default() -> Self {
        // The process id stands in should the OS have no randomness to give: it too differs
        // from the run before.
        let run = getrandom::u32().unwrap_or_else(|_| std::process::id());
        Operations {
            run: format!("{run:08x}"),
            count: 0,
            list: Vec::new(),
            suggested: HashMap::new(),
        }
    }
}

impl Operations {
    fn begin(&mut self, operation: impl FnOnce(String) -> Operation) -> String {
        self.count += 1;
        let id = format!("{}-{}", self.run, self.count);
        self.list.push(operation(id.clone()));
        id
    }

    fn find(&self, id: &str) -> Option<&Operation> {
        self.list.iter().find(|operation| operation.id == id)
    }

    fn find_mut(&mut self, id: &str) -> Option<&mut Operation> {
        self.list.iter_mut().find(|operation| operation.id == id)
    }

    /// Forgets the oldest operations that ended beyond [`ENDED_OPERATIONS_KEPT`].
    fn forget_old(&mut self) {
        let ended = self
            .list
            .iter()
            .filter(|operation| operation.state != OperationState::Running)
            .count();
        let mut excess = ended.saturating_sub(ENDED_OPERATIONS_KEPT);
        self.list.retain(|operation| {
            let forget = excess > 0 && operation.state != OperationState::Running;
            excess -= usize::from(forget);
            !forget
        });
    }
}

struct Operation {
    id: String,
    /// `None` for a refresh, which covers every saved account.
    account: Option<AccountId>,
    email: Option<String>,
    /// Backend clock.
    started_at: Option<SystemTime>,
    ended_at: Option<SystemTime>,
    state: OperationState,
    error: Option<Error>,
    kind: Kind,
}

enum Kind {
    Exec(exec::Exec),
    Start {
        name: String,
        accelerator: Accelerator,
        high_mem: bool,
        progress: Vec<ProvisionEvent>,
        outcome: Option<ProvisionOutcome>,
    },
    Stop {
        target: RuntimeRef,
        label: String,
    },
    Extend {
        target: RuntimeRef,
        label: String,
        by: Duration,
        outcome: Option<AutoStopOutcome>,
    },
    Forward {
        spec: TunnelSpec,
        /// Known once the backend has opened it.
        tunnel: Option<TunnelId>,
    },
    CloseForward {
        spec: TunnelSpec,
    },
    SetAutoStop {
        target: RuntimeRef,
        label: String,
        /// How far from when it is set.
        stop_in: Duration,
        outcome: Option<AutoStopOutcome>,
    },
    Refresh {
        guard_round: bool,
        /// Set once the usage is back: the number of listings begun by then. A listing begun
        /// before may have read an account before the usage did, and before the round stopped
        /// what crossed a limit.
        listed_after: Option<u64>,
    },
    /// The operation's account is the one switched to.
    SwitchAccount {
        from: Option<AccountId>,
        from_email: Option<String>,
    },
}

/// Where an extension, or an auto-stop set where there was none, put the auto-stop.
#[derive(Serialize)]
struct AutoStopOutcome {
    #[serde(serialize_with = "serde_secs::serialize")]
    auto_stop_at: SystemTime,
    /// When the runtime stops itself, also with the app closed. `None`: nothing on the runtime
    /// stops it, so the stop holds only while the app runs.
    #[serde(serialize_with = "serde_secs::option::serialize")]
    auto_stop_on_runtime_at: Option<SystemTime>,
}

#[derive(Serialize)]
struct Answer<'a> {
    #[serde(serialize_with = "serde_secs::option::serialize")]
    now: Option<SystemTime>,
    #[serde(flatten)]
    body: Body<'a>,
}

/// `{"preview": …}` for a command asked without `yes`, `{"operation": …}` for one under way.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Body<'a> {
    Preview(Preview<'a>),
    Operation(OperationAnswer<'a>),
}

#[derive(Serialize)]
#[serde(untagged)]
enum Preview<'a> {
    Exec(exec::ExecPreview<'a>),
    Start(StartPreview<'a>),
    Stop(StopPreview<'a>),
    Extend(ExtendPreview<'a>),
    Forward(ForwardPreview<'a>),
    CloseForward(CloseForwardPreview<'a>),
    SetAutoStop(SetAutoStopPreview<'a>),
    Refresh(RefreshPreview<'a>),
    SwitchAccount(SwitchAccountPreview<'a>),
    Cancel { operation: OperationAnswer<'a> },
}

#[derive(Serialize)]
struct AccountAnswer<'a> {
    id: &'a AccountId,
    email: Option<&'a str>,
}

/// What the New session dialog shows before Start.
#[derive(Serialize)]
struct StartPreview<'a> {
    account: AccountAnswer<'a>,
    name: &'a str,
    accelerator: Accelerator,
    high_mem: bool,
    min_vram_mib: Option<u32>,
    attempts: u32,
    /// The highest of `estimated_rates` that is known, `null` when none is.
    estimated_rate_cu_per_hour: Option<f64>,
    rate_source: Option<RateSource>,
    #[serde(serialize_with = "serde_secs::option::serialize")]
    rate_measured_at: Option<SystemTime>,
    /// What it is expected to burn on each card it can get (`≈` in the window).
    estimated_rates: Vec<RateAnswer>,
    /// When it stops on its own.
    policy: &'a GuardPolicy,
    session_limit: LimitAnswer,
}

/// What a runtime is expected to burn on one card it can get.
#[derive(Serialize)]
struct RateAnswer {
    /// The card's memory where the hardware comes in several sizes.
    vram_gib: Option<u32>,
    /// `null` while the app has not measured it and nobody published it.
    cu_per_hour: Option<f64>,
    source: Option<RateSource>,
    #[serde(serialize_with = "serde_secs::option::serialize")]
    measured_at: Option<SystemTime>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum RateSource {
    /// What a runtime on this hardware burned when the app last measured one.
    Measured,
    /// What other users published for this hardware.
    Published,
}

/// A figure as the preview gives it: the rate, where it comes from and when it was measured.
fn figure_answer(
    figure: Option<RateFigure>,
) -> (Option<f64>, Option<RateSource>, Option<SystemTime>) {
    match figure {
        Some(RateFigure::Measured(reading)) => (
            Some(reading.cu_per_hour),
            Some(RateSource::Measured),
            Some(reading.at),
        ),
        Some(RateFigure::Published(rate)) => (Some(rate), Some(RateSource::Published), None),
        None => (None, None, None),
    }
}

#[derive(Serialize)]
struct LimitAnswer {
    limit: u32,
    /// The runtimes that count against it; `null` while the runtimes are not listed.
    counted: Option<Vec<String>>,
    /// `null` while the runtimes are not listed (the start is checked again as it begins).
    allows: Option<bool>,
}

/// What the stop confirmation says.
#[derive(Serialize)]
struct StopPreview<'a> {
    runtime: RuntimeAnswer<'a>,
    /// What ends with it.
    ends: Vec<&'static str>,
}

/// What the card's "Extend by …" says. Not the new time: the backend reads the time left when
/// it extends, and the listing can be older than the last extension.
#[derive(Serialize)]
struct ExtendPreview<'a> {
    runtime: RuntimeAnswer<'a>,
    #[serde(serialize_with = "serde_dur::serialize")]
    extend_by: Duration,
}

#[derive(Serialize)]
struct ForwardPreview<'a> {
    runtime: RuntimeAnswer<'a>,
    forward: ForwardAnswer<'a>,
}

/// What the card's "Set auto-stop in …" says.
#[derive(Serialize)]
struct SetAutoStopPreview<'a> {
    runtime: RuntimeAnswer<'a>,
    #[serde(serialize_with = "serde_dur::serialize")]
    auto_stop_in: Duration,
}

/// What a refresh fetches, and what its cost-guard round checks.
#[derive(Serialize)]
struct RefreshPreview<'a> {
    /// The accounts whose usage is fetched and whose runtimes are listed.
    accounts: Vec<AccountAnswer<'a>>,
    /// A cost-guard round comes with the refresh while the app manages runtimes, or cannot
    /// tell yet whether it does.
    guard_round: bool,
    /// The runtimes the round checks against their limits, as `sessions` lists them; it stops
    /// one that crossed a limit. `None` while the runtimes are not listed, or an account's
    /// could not be.
    guarded: Option<Vec<RuntimeAnswer<'a>>>,
}

/// What the switch dialog lists.
#[derive(Serialize)]
struct SwitchAccountPreview<'a> {
    from: Option<AccountAnswer<'a>>,
    to: AccountAnswer<'a>,
    /// The forwards the switch closes.
    forwards_closing: Vec<ShownForward<'a>>,
    /// The runtimes on the account switched from, as `sessions` lists them. They keep running
    /// and billing until their auto-stop, or, where there is none, until they are stopped.
    /// `None` when that account's runtimes are not known.
    runtimes_left_running: Option<Vec<RuntimeAnswer<'a>>>,
}

#[derive(Serialize)]
struct CloseForwardPreview<'a> {
    forward: ShownForward<'a>,
    /// Always false: the runtime keeps running and billing, as the window says when it closes
    /// one.
    stops_billing: bool,
}

/// A forward as `sessions` lists it, with its address.
#[derive(Serialize)]
struct ShownForward<'a> {
    #[serde(flatten)]
    info: &'a TunnelInfo,
    url: String,
}

#[derive(Serialize)]
struct ForwardAnswer<'a> {
    session: &'a str,
    remote_port: u16,
    local_port: u16,
    health_path: Option<&'a str>,
    url: String,
}

impl<'a> ForwardAnswer<'a> {
    fn of(spec: &'a TunnelSpec) -> Self {
        ForwardAnswer {
            session: &spec.session,
            remote_port: spec.remote_port,
            local_port: spec.local_port,
            health_path: spec.health_path.as_deref(),
            url: local_url(spec),
        }
    }
}

#[derive(Serialize)]
struct OperationAnswer<'a> {
    id: &'a str,
    #[serde(flatten)]
    kind: KindAnswer<'a>,
    state: OperationState,
    /// A cancel was asked and the start is still winding down.
    cancelling: bool,
    #[serde(serialize_with = "serde_secs::option::serialize")]
    started_at: Option<SystemTime>,
    #[serde(serialize_with = "serde_secs::option::serialize")]
    ended_at: Option<SystemTime>,
    /// `None` for a refresh, which covers every saved account.
    account: Option<AccountAnswer<'a>>,
    error: Option<&'a Error>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum KindAnswer<'a> {
    Exec(exec::ExecAnswer<'a>),
    Start {
        runtime: NewRuntime<'a>,
        progress: &'a [ProvisionEvent],
        outcome: Option<&'a ProvisionOutcome>,
    },
    Stop {
        runtime: TargetRuntime<'a>,
    },
    Extend {
        runtime: TargetRuntime<'a>,
        #[serde(serialize_with = "serde_dur::serialize")]
        extend_by: Duration,
        outcome: Option<&'a AutoStopOutcome>,
    },
    Forward {
        forward: ForwardAnswer<'a>,
    },
    CloseForward {
        forward: ForwardAnswer<'a>,
    },
    SetAutoStop {
        runtime: TargetRuntime<'a>,
        #[serde(serialize_with = "serde_dur::serialize")]
        auto_stop_in: Duration,
        outcome: Option<&'a AutoStopOutcome>,
    },
    Refresh {
        guard_round: bool,
    },
    SwitchAccount {
        from: Option<AccountAnswer<'a>>,
    },
}

#[derive(Serialize)]
struct NewRuntime<'a> {
    name: &'a str,
    accelerator: Accelerator,
    high_mem: bool,
}

/// A listed runtime an operation acts on.
#[derive(Serialize)]
struct TargetRuntime<'a> {
    id: &'a RuntimeRef,
    label: &'a str,
}

fn unknown_operation(id: &str) -> Refusal {
    Refusal::new(
        Code::UnknownOperation,
        format!(
            "this run of the app has no operation {id:?}: an id lasts until the app quits, and \
             only the {ENDED_OPERATIONS_KEPT} most recent that ended are kept. That says nothing \
             about how the operation went; `sessions` shows what runs"
        ),
    )
}

/// The forward on `local_port` of this computer: the open one there (an open forward holds its
/// port alone), else one that failed there and is still shown. Never a guess between two.
fn pick_forward<'a>(
    tunnels: impl Iterator<Item = &'a TunnelInfo>,
    local_port: u16,
) -> Result<&'a TunnelInfo, Refusal> {
    let on_port: Vec<&TunnelInfo> = tunnels
        .filter(|tunnel| tunnel.spec.local_port == local_port)
        .collect();
    let open: Vec<&TunnelInfo> = on_port
        .iter()
        .copied()
        .filter(|tunnel| !tunnel.state.is_terminal())
        .collect();
    let candidates = if open.is_empty() { on_port } else { open };
    match candidates.as_slice() {
        [tunnel] => Ok(tunnel),
        [] => Err(Refusal::new(
            Code::NoSuchForward,
            format!("no forward listens on localhost:{local_port}"),
        )),
        many => {
            let named: Vec<String> = many
                .iter()
                .map(|tunnel| {
                    format!(
                        "port {} of {}",
                        tunnel.spec.remote_port, tunnel.spec.session
                    )
                })
                .collect();
            Err(Refusal::new(
                Code::AmbiguousForward,
                format!(
                    "{} forwards are listed on localhost:{local_port}: {}. Close them in the \
                     window",
                    many.len(),
                    named.join(", ")
                ),
            ))
        }
    }
}

/// How an operation that opens a forward ends when the forward reaches `state`: once it is up,
/// or once it failed or was closed before that. `None` while it is still coming up.
fn forward_outcome(state: &TunnelState) -> Option<Result<(), Error>> {
    match state {
        TunnelState::Up => Some(Ok(())),
        TunnelState::Failed { error } => Some(Err(error.clone())),
        // Closed by hand, by a stop of its runtime or by a switch of account.
        TunnelState::Stopped => Some(Err(Error::new(ErrorKind::Cancelled))),
        TunnelState::Starting | TunnelState::Reconnecting { .. } => None,
    }
}

impl AppState {
    /// `start`: a runtime on the active account under `args`' hardware and name, everything
    /// else from the Defaults as the dialog fills them in.
    pub(super) fn control_start(
        &mut self,
        args: StartArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let (account, email) = self.start_refusal()?;
        let defaults = self.defaults();
        let accelerator = args.accelerator.unwrap_or(defaults.accelerator);
        let name = match args.name {
            Some(name) => name,
            None => self.suggested_name(accelerator),
        };
        let mut spec = self.defaults().provision_spec(name);
        spec.accelerator = accelerator;
        // As the form does: a GPU memory minimum belongs to GPUs only.
        if !accelerator.is_gpu() {
            spec.min_vram_mib = None;
        }
        spec.validate()
            .map_err(|error| Refusal::new(Code::InvalidRequest, error.to_string()))?;
        // Refused here, so a preview says what the start would do; core refuses it too.
        if self.is_being_started(&spec.name) {
            return Err(Refusal::new(
                Code::InvalidRequest,
                format!(
                    "{} is being started already; wait for it, cancel it, or give another --name",
                    spec.name
                ),
            ));
        }
        if !args.yes {
            let preview = self.start_preview(&account, email.as_deref(), &spec);
            return Ok(self.reply(Body::Preview(Preview::Start(preview))));
        }
        self.operations.suggested.remove(&spec.accelerator);
        let started_at = self.backend_now();
        let name = spec.name.clone();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(account),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Start {
                name: spec.name.clone(),
                accelerator: spec.accelerator,
                high_mem: spec.high_mem && spec.accelerator.supports_high_mem(),
                progress: Vec::new(),
                outcome: None,
            },
        });
        log::info!("control: starting {name} as operation {id}");
        self.start_provision_for(spec, id.clone(), cx);
        self.toast_from_command_line(keys::CTL_STARTING_TOAST, &[("name", &name)], cx);
        self.operation_reply(&id)
    }

    /// The active account and its email, or why a start cannot begin now.
    fn start_refusal(&self) -> Result<(AccountId, Option<String>), Refusal> {
        let active = self.active_account()?;
        if self.new_session_holds_a_form() {
            return Err(Refusal::new(
                Code::FormOpen,
                "the New session dialog is open in the window with what was entered there; it \
                 stays as it is until it is started or closed there",
            ));
        }
        if let Some(reached) = self.session_limit_reached() {
            return Err(Refusal::new(
                Code::SessionLimitReached,
                format!(
                    "this app starts at most {} runtimes per account, and {} has {}. It is this \
                     app's own limit, set in the window's Settings; stopping one makes room",
                    reached.limit,
                    reached.email.as_deref().unwrap_or("the active account"),
                    reached.counted.join(", ")
                ),
            ));
        }
        Ok(active)
    }

    /// Whether the New session dialog is open with what someone entered: the form, or after a
    /// start that failed or was cancelled, the values to try again with and why it ended. One
    /// that shows a start under way, or the runtime one started, holds nothing more to act on.
    fn new_session_holds_a_form(&self) -> bool {
        matches!(self.overlay, Some(Overlay::NewSession))
            && self.new_session().is_some_and(|session| {
                matches!(
                    session.phase,
                    ProvisionPhase::Editing | ProvisionPhase::Failed(_) | ProvisionPhase::Cancelled
                )
            })
    }

    /// The start that operation `id` follows, while it runs or until it is seen.
    fn start_of(&self, id: &str) -> Option<&Start> {
        self.starts()
            .iter()
            .find(|start| start.operation.as_deref() == Some(id))
    }

    /// The active account and its email, or why nothing tied to it can happen now: a start, or
    /// extending, setting an auto-stop on, forwarding or running code on one of its runtimes.
    fn active_account(&self) -> Result<(AccountId, Option<String>), Refusal> {
        self.changes_refusal()?;
        // What is tied to the active account would run under a switch or sign-in opened before
        // it, so the window opens neither while a start runs, and the switch dialog lists the
        // forwards it will close as they were when it opened.
        if matches!(
            self.dialog,
            Some(AccountDialog::Switch { .. } | AccountDialog::Add(_))
        ) {
            return Err(Refusal::new(
                Code::AccountChanging,
                "an account switch or sign-in is open in the window; ask again once it is done \
                 or closed",
            ));
        }
        self.backend_refusal()?;
        let email = match self.sign_in_status() {
            SignInStatus::SignedIn { email } => email,
            SignInStatus::Checking => {
                return Err(Refusal::new(
                    Code::NotReady,
                    "the app is still checking the Colab CLI and the accounts",
                ));
            }
            SignInStatus::KeyringUnavailable(error) | SignInStatus::Failed(error) => {
                return Err(Refusal::new(
                    Code::NotReady,
                    format!("the accounts could not be loaded: {error}"),
                ));
            }
            SignInStatus::NeedsCli => {
                return Err(Refusal::new(
                    Code::NoActiveAccount,
                    "the Colab CLI is not set up yet",
                ));
            }
            SignInStatus::SignedOut => {
                return Err(Refusal::new(
                    Code::NoActiveAccount,
                    "no account is signed in",
                ));
            }
            SignInStatus::Unadopted { email } => {
                return Err(Refusal::new(
                    Code::NoActiveAccount,
                    format!(
                        "the Colab CLI is signed in to {}, which this app has not saved; save it \
                         in the window first",
                        email.as_deref().unwrap_or("an account")
                    ),
                ));
            }
        };
        let account = self
            .accounts
            .ready()
            .and_then(|view| view.active.clone())
            .ok_or_else(|| Refusal::new(Code::NoActiveAccount, "no account is active"))?;
        Ok((account, email))
    }

    /// The one listed runtime `wanted` names, for a change the window's card offers only on the
    /// active account. Checked against the account that is active now, not the listing's mark,
    /// which is out of date from a switch until the next listing.
    fn runtime_on_active_account(
        &self,
        wanted: &str,
        account: Option<&str>,
    ) -> Result<&Runtime, Refusal> {
        let (active, active_email) = self.active_account()?;
        let runtime = self.find_runtime(wanted, account)?;
        let label = runtime_label(runtime);
        if self.is_stopping(&runtime.id) {
            return Err(Refusal::new(
                Code::AlreadyStopping,
                format!("{label} is being stopped"),
            ));
        }
        if runtime.id.account != active {
            return Err(Refusal::new(
                Code::AccountNotActive,
                format!(
                    "{label} is on {}, and the active account is {}. Extending, setting an \
                     auto-stop, forwarding and running code need the runtime's account to be the \
                     active one; `switch-account` switches to it",
                    runtime
                        .account_email
                        .as_deref()
                        .unwrap_or(runtime.id.account.as_str()),
                    active_email.as_deref().unwrap_or(active.as_str())
                ),
            ));
        }
        Ok(runtime)
    }

    /// Why nothing may start or stop now: the app is closing or updating (the quit prompt shows
    /// what billed when it opened and "Stop all" stops from a listing of its own, and a start
    /// would hold up a restart or be cut off by the quit), or an account change is under way
    /// (core would refuse the call with `busy` after a wait).
    fn changes_refusal(&self) -> Result<(), Refusal> {
        let updating = matches!(
            self.update_prompt().map(|prompt| &prompt.phase),
            Some(UpdatePhase::Working(_) | UpdatePhase::Restarting)
        );
        if matches!(self.overlay, Some(Overlay::Quit(_))) || self.is_stopping_all() || updating {
            return Err(Refusal::new(
                Code::Quitting,
                "the app is about to close, or to restart into an update; ask again in a moment",
            ));
        }
        let changing = [
            Op::Login,
            Op::LoginRollback,
            Op::Switch,
            Op::Adopt,
            Op::Remove,
        ]
        .into_iter()
        .any(|op| self.ops.is_running(op))
            || self.login_flow.is_some();
        if changing {
            return Err(Refusal::new(
                Code::AccountChanging,
                "an account is being added, switched or removed in the window; ask again once \
                 that is done",
            ));
        }
        Ok(())
    }

    /// A name for a start without one, with the hardware's prefix. A preview remembers it, so
    /// the start that follows gets the name the preview showed.
    fn suggested_name(&mut self, accelerator: Accelerator) -> String {
        let mut taken: Vec<String> = self
            .sessions
            .runtimes
            .ready()
            .map(|view| {
                view.runtimes
                    .iter()
                    .filter_map(|runtime| runtime.id.name.clone())
                    .collect()
            })
            .unwrap_or_default();
        // A start under way has its runtime listed under its name only once it has one.
        taken.extend(
            self.starts()
                .iter()
                .map(|start| start.session.spec.name.clone()),
        );
        if let Some(name) = self.operations.suggested.get(&accelerator)
            && !taken.contains(name)
        {
            return name.clone();
        }
        let name = generate_session_name(&accelerator_prefix(accelerator), &taken);
        self.operations.suggested.insert(accelerator, name.clone());
        name
    }

    fn start_preview<'a>(
        &'a self,
        account: &'a AccountId,
        email: Option<&'a str>,
        spec: &'a ProvisionSpec,
    ) -> StartPreview<'a> {
        // The figures the form shows, marked there as estimates.
        let (rates, _) = self.expected_rates(spec);
        let highest = rates
            .iter()
            .filter_map(|rate| rate.figure)
            .max_by(|a, b| a.cu_per_hour().total_cmp(&b.cu_per_hour()));
        let (rate, source, measured_at) = figure_answer(highest);
        let estimated_rates = rates
            .iter()
            .map(|rate| {
                let (cu_per_hour, source, measured_at) = figure_answer(rate.figure);
                RateAnswer {
                    vram_gib: rate.vram_gib,
                    cu_per_hour,
                    source,
                    measured_at,
                }
            })
            .collect();
        let limit = self.defaults().max_concurrent_sessions.max(1);
        // Counted as the dialog counts.
        let counted = self.counted_toward_limit();
        StartPreview {
            account: AccountAnswer { id: account, email },
            name: &spec.name,
            accelerator: spec.accelerator,
            high_mem: spec.high_mem && spec.accelerator.supports_high_mem(),
            min_vram_mib: spec.min_vram_mib,
            attempts: spec.attempts(),
            estimated_rate_cu_per_hour: rate,
            rate_source: source,
            rate_measured_at: measured_at,
            estimated_rates,
            policy: &spec.guard,
            session_limit: LimitAnswer {
                limit,
                allows: counted
                    .as_ref()
                    .map(|counted| (counted.len() as u32) < limit),
                counted,
            },
        }
    }

    /// `stop`: a runtime on any saved account, named as `sessions` lists it.
    pub(super) fn control_stop(
        &mut self,
        args: StopArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        self.changes_refusal()?;
        let runtime = self.find_runtime(&args.runtime, args.account.as_deref())?;
        if self.is_stopping(&runtime.id) {
            return Err(Refusal::new(
                Code::AlreadyStopping,
                format!("{} is being stopped already", runtime_label(runtime)),
            ));
        }
        if !args.yes {
            let mut ends = vec!["billing"];
            if !self.tunnels_for(&runtime.id).is_empty() {
                ends.push("port_forwards");
            }
            ends.push("files");
            let preview = StopPreview {
                runtime: self.runtime_answer(runtime),
                ends,
            };
            return Ok(self.reply(Body::Preview(Preview::Stop(preview))));
        }
        let (target, label) = (runtime.id.clone(), runtime_label(runtime));
        let email = runtime.account_email.clone();
        let started_at = self.backend_now();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(target.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Stop {
                target: target.clone(),
                label: label.clone(),
            },
        });
        log::info!("control: stopping {label} as operation {id}");
        self.stop_runtime_for(target, Some(id.clone()), cx);
        self.toast_from_command_line(keys::CTL_STOPPING_TOAST, &[("name", &label)], cx);
        self.operation_reply(&id)
    }

    /// `extend`: moves a runtime's auto-stop later by what the card's Extend adds, once no more
    /// than that is left.
    pub(super) fn control_extend(
        &mut self,
        args: ExtendArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let runtime = self.runtime_on_active_account(&args.runtime, args.account.as_deref())?;
        let label = runtime_label(runtime);
        // Where the card offers Extend. The backend gives a runtime without an auto-stop a new
        // one, which is the card's "Set auto-stop", not an extension.
        if runtime.id.name.is_none() || runtime.auto_stop_at.is_none() {
            let why = if runtime.managed {
                "its auto-stop is off (it was started without one, or it was cancelled), so it \
                 bills until it is stopped; the window can set one"
            } else {
                "it was not started by this app, which has no auto-stop on it"
            };
            return Err(Refusal::new(
                Code::NoAutoStop,
                format!("{label} has no auto-stop to extend: {why}"),
            ));
        }
        let key = key_of(&runtime.id);
        if self.ops.is_running(Op::Extend(key)) || self.ops.is_running(Op::CancelAutoStop(key)) {
            return Err(Refusal::new(
                Code::AutoStopChanging,
                format!("the auto-stop of {label} is being changed already; ask again once it is"),
            ));
        }
        let Some(by) = self.rearm_duration() else {
            return Err(Refusal::new(
                Code::NoAutoStop,
                "no runtime limit is set to extend by",
            ));
        };
        // From the listing, which can be older than the last extension: core checks again with
        // the time it reads as it extends, and the operation fails with `extension_not_due`.
        let left = runtime
            .auto_stop_at
            .zip(self.backend_now())
            .map(|(at, now)| at.duration_since(now).unwrap_or_default());
        if let Some(left) = left
            && !extension_due(left, by)
        {
            return Err(Refusal::new(
                Code::ExtensionNotDue,
                format!(
                    "{label} still has {} seconds before its auto-stop, more than the {} an \
                     extension adds; ask again once {} seconds or less are left",
                    left.as_secs_f64().ceil(),
                    by.as_secs(),
                    by.as_secs()
                ),
            ));
        }
        if !args.yes {
            let preview = ExtendPreview {
                runtime: self.runtime_answer(runtime),
                extend_by: by,
            };
            return Ok(self.reply(Body::Preview(Preview::Extend(preview))));
        }
        let target = runtime.id.clone();
        let email = runtime.account_email.clone();
        let started_at = self.backend_now();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(target.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Extend {
                target: target.clone(),
                label: label.clone(),
                by,
                outcome: None,
            },
        });
        log::info!("control: extending {label} as operation {id}");
        self.extend_session_for(target, by, Some(id.clone()), cx);
        self.toast_from_command_line(keys::CTL_EXTENDING_TOAST, &[("name", &label)], cx);
        self.operation_reply(&id)
    }

    /// `forward`: forwards a port of a runtime on the active account to this computer, as the
    /// card's "Forward a port" does.
    pub(super) fn control_forward(
        &mut self,
        args: ForwardArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let runtime = self.runtime_on_active_account(&args.runtime, args.account.as_deref())?;
        let label = runtime_label(runtime);
        // The CLI reaches a runtime by its session name.
        let Some(session) = runtime.id.name.clone() else {
            return Err(Refusal::new(
                Code::UnnamedRuntime,
                // The label can be a name from the Colab CLI, which this app cannot reach it by.
                format!(
                    "{label} has no session name this app can reach it by, which a forward needs"
                ),
            ));
        };
        let remote_port = args.remote_port.unwrap_or(FORWARD_START_PORT);
        let spec = TunnelSpec {
            account: runtime.id.account.clone(),
            session,
            local_port: args.local_port.unwrap_or(remote_port),
            remote_port,
            health_path: args.health_path,
        };
        spec.validate()
            .map_err(|error| Refusal::new(Code::InvalidRequest, error.to_string()))?;
        let taken = self.tunnels().find(|tunnel| {
            tunnel.spec.local_port == spec.local_port && !tunnel.state.is_terminal()
        });
        if let Some(taken) = taken {
            return Err(Refusal::new(
                Code::PortInUse,
                format!(
                    "{} forwards port {} of {} already; close that forward first \
                     (close-forward {}), or choose another local port",
                    local_url(&taken.spec),
                    taken.spec.remote_port,
                    taken.spec.session,
                    taken.spec.local_port
                ),
            ));
        }
        if self.is_opening_forward(&spec) {
            return Err(Refusal::new(
                Code::AlreadyForwarding,
                format!(
                    "port {} of {label} is being forwarded already",
                    spec.remote_port
                ),
            ));
        }
        if !args.yes {
            let preview = ForwardPreview {
                runtime: self.runtime_answer(runtime),
                forward: ForwardAnswer::of(&spec),
            };
            return Ok(self.reply(Body::Preview(Preview::Forward(preview))));
        }
        let email = runtime.account_email.clone();
        let started_at = self.backend_now();
        let port = spec.remote_port.to_string();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(spec.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Forward {
                spec: spec.clone(),
                tunnel: None,
            },
        });
        log::info!("control: forwarding port {port} of {label} as operation {id}");
        self.open_tunnel_for(spec, false, Some(id.clone()), cx);
        self.toast_from_command_line(
            keys::CTL_FORWARDING_TOAST,
            &[("name", &label), ("port", &port)],
            cx,
        );
        self.operation_reply(&id)
    }

    /// `close-forward`: closes the forward on a port of this computer, as its button in the
    /// window does. The runtime keeps running and billing.
    pub(super) fn control_close_forward(
        &mut self,
        args: CloseForwardArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        self.changes_refusal()?;
        let tunnel = pick_forward(self.tunnels(), args.local_port)?;
        if self.ops.is_running(Op::CloseForward(tunnel.id.0)) {
            return Err(Refusal::new(
                Code::AlreadyClosing,
                format!(
                    "the forward at {} is being closed already",
                    local_url(&tunnel.spec)
                ),
            ));
        }
        if !args.yes {
            let preview = CloseForwardPreview {
                forward: ShownForward {
                    info: tunnel,
                    url: local_url(&tunnel.spec),
                },
                stops_billing: false,
            };
            return Ok(self.reply(Body::Preview(Preview::CloseForward(preview))));
        }
        let (tunnel_id, spec) = (tunnel.id, tunnel.spec.clone());
        let failed = tunnel.state.is_terminal();
        let email = self.account_email(&spec.account).map(str::to_owned);
        let started_at = self.backend_now();
        let port = spec.local_port.to_string();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(spec.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::CloseForward { spec },
        });
        log::info!("control: closing the forward at localhost:{port} as operation {id}");
        if failed {
            // The window shows a failed forward until it is dismissed; nothing is left to close.
            self.dismiss_forward(tunnel_id, cx);
            self.operation_ended(&id, Ok(None));
        } else {
            self.close_forward_for(tunnel_id, Some(id.clone()), cx);
        }
        self.toast_from_command_line(keys::CTL_CLOSING_FORWARD_TOAST, &[("port", &port)], cx);
        self.operation_reply(&id)
    }

    /// `set-auto-stop`: gives a runtime on the active account whose auto-stop is off one, the
    /// runtime limit from now, as the card's "Set auto-stop in …" does.
    pub(super) fn control_set_auto_stop(
        &mut self,
        args: SetAutoStopArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let runtime = self.runtime_on_active_account(&args.runtime, args.account.as_deref())?;
        let label = runtime_label(runtime);
        // Only where there is none, as the card offers it: one that is there moves only by
        // `extend`, never back to a runtime limit from now, which can cut short time someone
        // added in the window. From the listing, which can be older than an auto-stop just
        // set: core checks again with what it reads as it sets, and the operation fails with
        // `has_auto_stop`.
        if runtime.auto_stop_at.is_some() {
            return Err(Refusal::new(
                Code::HasAutoStop,
                format!("{label} has an auto-stop already; `extend` moves it later"),
            ));
        }
        // Where the card offers it: the stop goes on the runtime through the watchdog this app
        // started there, which a runtime opened elsewhere does not have.
        if !runtime.managed || runtime.id.name.is_none() {
            return Err(Refusal::new(
                Code::NotManaged,
                format!(
                    "{label} was not started by this app, which has no watchdog on it to give \
                     an auto-stop; stop it when it is no longer needed"
                ),
            ));
        }
        let key = key_of(&runtime.id);
        if self.ops.is_running(Op::Extend(key)) || self.ops.is_running(Op::CancelAutoStop(key)) {
            return Err(Refusal::new(
                Code::AutoStopChanging,
                format!("the auto-stop of {label} is being changed already; ask again once it is"),
            ));
        }
        let Some(stop_in) = self.rearm_duration() else {
            return Err(Refusal::new(
                Code::NoAutoStop,
                "no runtime limit is set to put the auto-stop at",
            ));
        };
        if !args.yes {
            let preview = SetAutoStopPreview {
                runtime: self.runtime_answer(runtime),
                auto_stop_in: stop_in,
            };
            return Ok(self.reply(Body::Preview(Preview::SetAutoStop(preview))));
        }
        let target = runtime.id.clone();
        let email = runtime.account_email.clone();
        let started_at = self.backend_now();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(target.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::SetAutoStop {
                target: target.clone(),
                label: label.clone(),
                stop_in,
                outcome: None,
            },
        });
        log::info!("control: setting an auto-stop on {label} as operation {id}");
        self.set_auto_stop_for(target, stop_in, Some(id.clone()), cx);
        self.toast_from_command_line(keys::CTL_SETTING_AUTO_STOP_TOAST, &[("name", &label)], cx);
        self.operation_reply(&id)
    }

    /// `refresh`: fetches the usage of every saved account and lists their runtimes again, as
    /// the window's refresh does, with the cost-guard round that comes with it.
    pub(super) fn control_refresh(
        &mut self,
        args: RefreshArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        self.changes_refusal()?;
        let accounts = self.refresh_refusal()?;
        // As the fetch decides it when it begins.
        let guard_round = self.has_managed_runtimes();
        if !args.yes {
            // An account whose runtimes could not be listed may have some the round checks.
            let guarded = self
                .sessions
                .runtimes
                .ready()
                .filter(|view| view.errors.is_empty())
                .map(|view| {
                    view.runtimes
                        .iter()
                        .filter(|runtime| runtime.managed)
                        .map(|runtime| self.runtime_answer(runtime))
                        .collect()
                });
            let preview = RefreshPreview {
                accounts: accounts
                    .iter()
                    .map(|account| AccountAnswer {
                        id: &account.id,
                        email: account.email.as_deref(),
                    })
                    .collect(),
                guard_round,
                guarded,
            };
            return Ok(self.reply(Body::Preview(Preview::Refresh(preview))));
        }
        let started_at = self.backend_now();
        let id = self.operations.begin(|id| Operation {
            id,
            account: None,
            email: None,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Refresh {
                guard_round,
                listed_after: None,
            },
        });
        log::info!("control: refreshing as operation {id}");
        self.refresh_usage_for(id.clone(), cx);
        self.toast_from_command_line(keys::CTL_REFRESHING_TOAST, &[], cx);
        self.operation_reply(&id)
    }

    /// The saved accounts, or why a refresh cannot begin now.
    fn refresh_refusal(&self) -> Result<&[Account], Refusal> {
        self.backend_refusal()?;
        if !self.cli_installed() {
            return Err(Refusal::new(
                Code::NotReady,
                "the Colab CLI is not set up yet, so there is nothing to refresh",
            ));
        }
        let accounts = match self.accounts() {
            Load::Ready(view) => &view.accounts,
            Load::Failed(error) => {
                return Err(Refusal::new(
                    Code::NotReady,
                    format!("the accounts could not be loaded: {error}"),
                ));
            }
            Load::Idle | Load::Loading => {
                return Err(Refusal::new(
                    Code::NotReady,
                    "the accounts are not loaded yet",
                ));
            }
        };
        if accounts.is_empty() {
            return Err(Refusal::new(
                Code::NotReady,
                "no account is saved yet, so there is nothing to refresh",
            ));
        }
        if self.ops.is_running(Op::Usage) {
            return Err(Refusal::new(
                Code::AlreadyRefreshing,
                "the usage is being fetched already; ask again once `usage` no longer shows \
                 `refreshing`",
            ));
        }
        Ok(accounts)
    }

    /// `switch-account`: makes a saved account the active one, as the window's switch does.
    pub(super) fn control_switch_account(
        &mut self,
        args: SwitchAccountArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        self.changes_refusal()?;
        // Each holds what someone is doing with the accounts in the window: a switch lists what
        // it affects as it was when it opened, and a removal is meant for an account that is
        // not the active one.
        if matches!(
            self.dialog,
            Some(
                AccountDialog::Switch { .. } | AccountDialog::Add(_) | AccountDialog::Remove { .. }
            )
        ) {
            return Err(Refusal::new(
                Code::AccountChanging,
                "an account switch, sign-in or removal is open in the window; ask again once it \
                 is done or closed",
            ));
        }
        if self.account_change_block().is_some() {
            return Err(Refusal::new(
                Code::StartUnderWay,
                "a runtime is being started or a plugin deployed, and the window changes \
                 accounts only once that has ended or been cancelled",
            ));
        }
        // These act on the active account: a start from the form would land on the account
        // switched to, and a forward, or cancelling an auto-stop, would be refused there. The
        // window's own switch closes them, as whoever switches there is the one who opened them.
        let open = if self.new_session_holds_a_form() {
            Some("the New session dialog")
        } else {
            match self.overlay {
                Some(Overlay::Forward(_)) => Some("the forward dialog"),
                Some(Overlay::CancelAutoStop(_)) => Some("the confirmation to cancel an auto-stop"),
                _ => None,
            }
        };
        if let Some(dialog) = open {
            return Err(Refusal::new(
                Code::FormOpen,
                format!(
                    "{dialog} is open in the window for the active account; it stays as it is, \
                     so ask again once it is done or closed there"
                ),
            ));
        }
        self.backend_refusal()?;
        match self.sign_in_status() {
            SignInStatus::Checking => {
                return Err(Refusal::new(
                    Code::NotReady,
                    "the app is still checking the Colab CLI and the accounts",
                ));
            }
            SignInStatus::KeyringUnavailable(error) | SignInStatus::Failed(error) => {
                return Err(Refusal::new(
                    Code::NotReady,
                    format!("the accounts could not be loaded: {error}"),
                ));
            }
            SignInStatus::NeedsCli => {
                return Err(Refusal::new(
                    Code::NotReady,
                    "the Colab CLI is not set up yet",
                ));
            }
            SignInStatus::SignedOut
            | SignInStatus::Unadopted { .. }
            | SignInStatus::SignedIn { .. } => {}
        }
        let Some(view) = self.accounts.ready() else {
            return Err(Refusal::new(
                Code::NotReady,
                "the accounts are not loaded yet",
            ));
        };
        let wanted = args.account.as_str();
        let target = view
            .accounts
            .iter()
            .find(|account| account.id.as_str() == wanted)
            .or_else(|| {
                view.accounts.iter().find(|account| {
                    account
                        .email
                        .as_deref()
                        .is_some_and(|email| email.eq_ignore_ascii_case(wanted))
                })
            })
            .ok_or_else(|| {
                Refusal::new(
                    Code::NoSuchAccount,
                    format!(
                        "no saved account has the email or id {wanted:?}; `accounts` lists them, \
                         and an account is added in the window"
                    ),
                )
            })?;
        let to_label = target.email.as_deref().unwrap_or(target.id.as_str());
        if view.active.as_ref() == Some(&target.id) {
            return Err(Refusal::new(
                Code::AlreadyActive,
                format!("{to_label} is the active account already"),
            ));
        }
        let from = view.active.as_ref().map(|id| AccountAnswer {
            id,
            email: self.account_email(id),
        });
        if !args.yes {
            let forwards_closing = self
                .tunnels()
                .filter(|tunnel| !tunnel.state.is_terminal())
                .map(|tunnel| ShownForward {
                    info: tunnel,
                    url: local_url(&tunnel.spec),
                })
                .collect();
            let preview = SwitchAccountPreview {
                runtimes_left_running: from.as_ref().and_then(|from| self.runtimes_of(from.id)),
                from,
                to: AccountAnswer {
                    id: &target.id,
                    email: target.email.as_deref(),
                },
                forwards_closing,
            };
            return Ok(self.reply(Body::Preview(Preview::SwitchAccount(preview))));
        }
        let (to, to_email) = (target.id.clone(), target.email.clone());
        let to_label = to_label.to_owned();
        let (from, from_email) = (
            from.as_ref().map(|from| from.id.clone()),
            from.and_then(|from| from.email.map(str::to_owned)),
        );
        let started_at = self.backend_now();
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(to.clone()),
            email: to_email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::SwitchAccount { from, from_email },
        });
        log::info!("control: switching to {to} as operation {id}");
        self.switch_account_for(to, Some(id.clone()), cx);
        self.toast_from_command_line(keys::CTL_SWITCHING_TOAST, &[("email", &to_label)], cx);
        self.operation_reply(&id)
    }

    /// The runtimes on `account`, as `sessions` lists them; `None` while they are not known.
    fn runtimes_of(&self, account: &AccountId) -> Option<Vec<RuntimeAnswer<'_>>> {
        let view = self.sessions.runtimes.ready()?;
        if view.errors.iter().any(|failed| &failed.account == account) {
            return None;
        }
        Some(
            view.runtimes
                .iter()
                .filter(|runtime| &runtime.id.account == account)
                .map(|runtime| self.runtime_answer(runtime))
                .collect(),
        )
    }

    /// Why nothing that needs the backend can begin: it could not start, or the app is setting
    /// it up again.
    fn backend_refusal(&self) -> Result<(), Refusal> {
        if let Some(error) = self.backend_error() {
            return Err(Refusal::new(
                Code::NotReady,
                format!("the backend could not start: {error}"),
            ));
        }
        if self.ops.is_running(Op::Rebuild) {
            return Err(Refusal::new(
                Code::NotReady,
                "the app is setting up the Colab CLI again after a change in Settings",
            ));
        }
        Ok(())
    }

    /// The one listed runtime with `wanted` as its session name, its name in the Colab CLI or its
    /// endpoint, on the account `account` names (by email or id) when given. Never a guess: none,
    /// or more than one, is refused, such as a session and a runtime the CLI started that both
    /// show one name.
    fn find_runtime(&self, wanted: &str, account: Option<&str>) -> Result<&Runtime, Refusal> {
        let view = match &self.sessions.runtimes {
            Load::Ready(view) => view,
            Load::Failed(error) => {
                return Err(Refusal::new(
                    Code::NotReady,
                    format!("the runtimes could not be listed: {error}"),
                ));
            }
            Load::Idle | Load::Loading => {
                return Err(Refusal::new(
                    Code::NotReady,
                    "the runtimes are not listed yet",
                ));
            }
        };
        let on_account = |runtime: &Runtime| {
            account.is_none_or(|account| {
                runtime.id.account.as_str() == account
                    || runtime
                        .account_email
                        .as_deref()
                        .is_some_and(|email| email.eq_ignore_ascii_case(account))
            })
        };
        let found: Vec<&Runtime> = view
            .runtimes
            .iter()
            .filter(|runtime| on_account(runtime))
            .filter(|runtime| {
                !wanted.is_empty()
                    && (runtime.id.name.as_deref() == Some(wanted)
                        || runtime.id.endpoint == wanted
                        || runtime
                            .cli_session
                            .as_ref()
                            .is_some_and(|session| session.name == wanted))
            })
            .collect();
        match found.as_slice() {
            [runtime] => Ok(runtime),
            [] => {
                let mut message = format!("no listed runtime has the name or endpoint {wanted:?}");
                if let Some(account) = account {
                    message.push_str(&format!(" on {account}"));
                }
                if !view.errors.is_empty() {
                    message.push_str(&format!(
                        "; {} account(s) could not be listed, so their runtimes are unknown",
                        view.errors.len()
                    ));
                }
                Err(Refusal::new(Code::NoSuchRuntime, message))
            }
            many => {
                let named: Vec<String> = many
                    .iter()
                    .map(|runtime| {
                        format!(
                            "{} ({}) on {}",
                            runtime_label(runtime),
                            runtime.id.endpoint,
                            runtime
                                .account_email
                                .as_deref()
                                .unwrap_or(runtime.id.account.as_str())
                        )
                    })
                    .collect();
                Err(Refusal::new(
                    Code::AmbiguousRuntime,
                    format!(
                        "{} runtimes match {wanted:?}: {}. Name one by its endpoint, or give its \
                         account (--account)",
                        many.len(),
                        named.join(", ")
                    ),
                ))
            }
        }
    }

    /// `operation`: where an operation stands.
    pub(super) fn control_operation(&self, id: &str) -> Result<serde_json::Value, Refusal> {
        self.operation_reply(id)
    }

    /// `cancel`: stops a start that is under way, which gives back any runtime it got, or code
    /// that runs.
    pub(super) fn control_cancel(
        &mut self,
        args: CancelArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let operation = self
            .operations
            .find(&args.id)
            .ok_or_else(|| unknown_operation(&args.id))?;
        if operation.state != OperationState::Running {
            return Err(Refusal::new(
                Code::OperationEnded,
                format!(
                    "operation {:?} has ended: {}",
                    args.id,
                    format!("{:?}", operation.state).to_lowercase()
                ),
            ));
        }
        let name = match &operation.kind {
            Kind::Exec(_) => return self.control_cancel_exec(args, cx),
            Kind::Start { name, .. } => name,
            Kind::Stop { .. } => {
                return Err(Refusal::new(
                    Code::NotCancellable,
                    "a stop cannot be cancelled: once asked, it ends the runtime's billing",
                ));
            }
            Kind::Forward { spec, .. } => {
                return Err(Refusal::new(
                    Code::NotCancellable,
                    format!(
                        "a forward cannot be cancelled: one that is coming up ends when it is \
                         closed (close-forward {})",
                        spec.local_port
                    ),
                ));
            }
            Kind::Extend { .. }
            | Kind::CloseForward { .. }
            | Kind::SetAutoStop { .. }
            | Kind::Refresh { .. }
            | Kind::SwitchAccount { .. } => {
                return Err(Refusal::new(
                    Code::NotCancellable,
                    "this operation cannot be cancelled; it ends on its own in a moment",
                ));
            }
        };
        if !args.yes {
            let operation = self.operation_answer(operation);
            return Ok(self.reply(Body::Preview(Preview::Cancel { operation })));
        }
        let name = name.clone();
        log::info!("control: cancelling operation {}", args.id);
        // While its record runs, its start does: the start's end ends the record.
        if let Some(start) = self.start_of(&args.id).map(|start| start.id) {
            self.ops.cancel(Op::Provision(start));
        }
        self.toast_from_command_line(keys::CTL_CANCELLING_TOAST, &[("name", &name)], cx);
        cx.notify();
        self.operation_reply(&args.id)
    }

    /// The extension, or the auto-stop set where there was none, that operation `id` follows
    /// ended with `result`.
    pub(in crate::state) fn operation_extended(
        &mut self,
        id: &str,
        result: Result<&Extension, &Error>,
    ) {
        if let (
            Ok(set),
            Some(Operation {
                kind: Kind::Extend { outcome, .. } | Kind::SetAutoStop { outcome, .. },
                ..
            }),
        ) = (result, self.operations.find_mut(id))
        {
            *outcome = Some(AutoStopOutcome {
                auto_stop_at: set.auto_stop_at(),
                auto_stop_on_runtime_at: set.watchdog.enforced_deadline(),
            });
        }
        self.operation_ended(id, result.map(|_| None));
    }

    /// The usage that refresh `id` fetched is back; it waits for a listing begun from now on.
    pub(in crate::state) fn operation_usage_back(&mut self, id: &str) {
        let begun = self.sessions.listings;
        if let Some(Operation {
            kind: Kind::Refresh { listed_after, .. },
            ..
        }) = self.operations.find_mut(id)
        {
            *listed_after = Some(begun);
        }
    }

    /// A listing ended, the one begun as number `listing`, with `error` when it failed as a
    /// whole; or, with neither, a refresh's usage came back and asked for its listing. A refresh
    /// whose usage is back ends once no listing runs or follows: the last one began after its
    /// usage did, so it shows what its cost-guard round left, and the refresh fails when that
    /// one failed. When none began after it, because what a listing needs (the CLI, a saved
    /// account) went away meanwhile, the refresh fails too: `sessions` still shows what was
    /// there before.
    pub(in crate::state) fn operations_listed(
        &mut self,
        listing: Option<u64>,
        error: Option<&Error>,
    ) {
        if self.ops.is_running(Op::Runtimes) {
            return;
        }
        let unlisted = || {
            if self.cli_installed() {
                Error::new(ErrorKind::NoActiveAccount)
                    .detail("no account is saved any more, so the runtimes were not listed")
            } else {
                Error::new(ErrorKind::NotInstalled)
                    .detail("the Colab CLI is not set up any more, so the runtimes were not listed")
            }
        };
        let ended: Vec<(String, Option<Error>)> = self
            .operations
            .list
            .iter()
            .filter(|operation| operation.state == OperationState::Running)
            .filter_map(|operation| match operation.kind {
                Kind::Refresh {
                    listed_after: Some(after),
                    ..
                } => {
                    let error = if listing.is_some_and(|listing| listing > after) {
                        error.cloned()
                    } else {
                        Some(unlisted())
                    };
                    Some((operation.id.clone(), error))
                }
                _ => None,
            })
            .collect();
        for (id, error) in ended {
            match error {
                Some(error) => self.operation_ended(&id, Err(&error)),
                None => self.operation_ended(&id, Ok(None)),
            }
        }
    }

    /// The forward that operation `id` opens got `tunnel` as its id.
    pub(in crate::state) fn operation_follows_tunnel(&mut self, id: &str, tunnel: TunnelId) {
        if let Some(Operation {
            kind: Kind::Forward {
                tunnel: followed, ..
            },
            ..
        }) = self.operations.find_mut(id)
        {
            *followed = Some(tunnel);
        }
    }

    /// Forward `tunnel` reached `state`. Every backend reports a forward's last state before it
    /// stops reporting, so an operation that opens one always ends here.
    pub(in crate::state) fn operation_tunnel_state(
        &mut self,
        tunnel: TunnelId,
        state: &TunnelState,
    ) {
        let opening = self.operations.list.iter().find(|operation| {
            operation.state == OperationState::Running
                && matches!(operation.kind, Kind::Forward { tunnel: Some(followed), .. } if followed == tunnel)
        });
        let Some(id) = opening.map(|operation| operation.id.clone()) else {
            return;
        };
        match forward_outcome(state) {
            Some(Ok(())) => self.operation_ended(&id, Ok(None)),
            Some(Err(error)) => self.operation_ended(&id, Err(&error)),
            None => {}
        }
    }

    /// The provision that operation `id` follows reported `event`.
    pub(in crate::state) fn operation_progress(&mut self, id: &str, event: &ProvisionEvent) {
        if let Some(Operation {
            kind: Kind::Start { progress, .. },
            ..
        }) = self.operations.find_mut(id)
        {
            push_step(progress, event.clone());
        }
    }

    /// What operation `id` follows ended with `result`; only a start has an outcome to keep.
    pub(in crate::state) fn operation_ended(
        &mut self,
        id: &str,
        result: Result<Option<&ProvisionOutcome>, &Error>,
    ) {
        let now = self.backend_now();
        let Some(operation) = self.operations.find_mut(id) else {
            return;
        };
        operation.ended_at = now;
        match result {
            Ok(outcome) => {
                operation.state = OperationState::Succeeded;
                if let (Some(outcome), Kind::Start { outcome: kept, .. }) =
                    (outcome, &mut operation.kind)
                {
                    *kept = Some(outcome.clone());
                }
            }
            Err(error) if error.is(ErrorKind::Cancelled) => {
                operation.state = OperationState::Cancelled;
            }
            Err(error) => {
                operation.state = OperationState::Failed;
                operation.error = Some(error.clone());
            }
        }
        log::info!("control: operation {id} ended ({:?})", operation.state);
        self.operations.forget_old();
    }

    fn toast_from_command_line(&self, key: &str, args: &[(&str, &str)], cx: &mut Context<Self>) {
        let toast = Toast::new(tr_args(cx, key, args)).severity(Severity::Info);
        self.toast(toast, cx);
    }

    fn operation_answer<'a>(&'a self, operation: &'a Operation) -> OperationAnswer<'a> {
        let kind = match &operation.kind {
            Kind::Exec(exec) => KindAnswer::Exec(exec.answer()),
            Kind::Start {
                name,
                accelerator,
                high_mem,
                progress,
                outcome,
            } => KindAnswer::Start {
                runtime: NewRuntime {
                    name,
                    accelerator: *accelerator,
                    high_mem: *high_mem,
                },
                progress,
                outcome: outcome.as_ref(),
            },
            Kind::Stop { target, label } => KindAnswer::Stop {
                runtime: TargetRuntime { id: target, label },
            },
            Kind::Extend {
                target,
                label,
                by,
                outcome,
            } => KindAnswer::Extend {
                runtime: TargetRuntime { id: target, label },
                extend_by: *by,
                outcome: outcome.as_ref(),
            },
            Kind::Forward { spec, .. } => KindAnswer::Forward {
                forward: ForwardAnswer::of(spec),
            },
            Kind::CloseForward { spec } => KindAnswer::CloseForward {
                forward: ForwardAnswer::of(spec),
            },
            Kind::SetAutoStop {
                target,
                label,
                stop_in,
                outcome,
            } => KindAnswer::SetAutoStop {
                runtime: TargetRuntime { id: target, label },
                auto_stop_in: *stop_in,
                outcome: outcome.as_ref(),
            },
            Kind::Refresh { guard_round, .. } => KindAnswer::Refresh {
                guard_round: *guard_round,
            },
            Kind::SwitchAccount { from, from_email } => KindAnswer::SwitchAccount {
                from: from.as_ref().map(|id| AccountAnswer {
                    id,
                    email: from_email.as_deref(),
                }),
            },
        };
        let running = operation.state == OperationState::Running;
        OperationAnswer {
            id: &operation.id,
            cancelling: running
                && match &operation.kind {
                    Kind::Start { .. } => self
                        .start_of(&operation.id)
                        .is_some_and(|start| self.is_cancelling_start(start.id)),
                    Kind::Exec(exec) => exec.cancelling(),
                    _ => false,
                },
            kind,
            state: operation.state,
            started_at: operation.started_at,
            ended_at: operation.ended_at,
            account: operation.account.as_ref().map(|id| AccountAnswer {
                id,
                email: operation.email.as_deref(),
            }),
            error: operation.error.as_ref(),
        }
    }

    fn operation_reply(&self, id: &str) -> Result<serde_json::Value, Refusal> {
        let operation = self
            .operations
            .find(id)
            .ok_or_else(|| unknown_operation(id))?;
        Ok(self.reply(Body::Operation(self.operation_answer(operation))))
    }

    fn reply(&self, body: Body<'_>) -> serde_json::Value {
        let answer = Answer {
            now: self.backend_now(),
            body,
        };
        serde_json::to_value(answer).expect("answers serialise to JSON")
    }
}

#[cfg(test)]
mod tests {
    use colab_playground_core::{
        Error, ErrorKind,
        accounts::AccountId,
        tunnel::{TunnelId, TunnelInfo, TunnelSpec, TunnelState},
    };

    use super::{forward_outcome, pick_forward};
    use crate::control::Code;

    fn forward(id: u64, local_port: u16, state: TunnelState) -> TunnelInfo {
        TunnelInfo {
            id: TunnelId(id),
            spec: TunnelSpec {
                account: AccountId::new("ada").expect("an account id"),
                session: format!("t4-{id}"),
                local_port,
                remote_port: 8000,
                health_path: None,
            },
            state,
            healthy: None,
        }
    }

    fn failed() -> TunnelState {
        TunnelState::Failed {
            error: Error::new(ErrorKind::SshBusy),
        }
    }

    #[test]
    fn a_forward_is_named_by_its_port_and_never_guessed() {
        let picked = |tunnels: &[TunnelInfo], port| {
            pick_forward(tunnels.iter(), port)
                .map(|tunnel| tunnel.id.0)
                .map_err(|refusal| refusal.code)
        };
        let open = forward(1, 8000, TunnelState::Up);
        assert_eq!(picked(std::slice::from_ref(&open), 8000), Ok(1));
        assert_eq!(
            picked(std::slice::from_ref(&open), 8001).unwrap_err(),
            Code::NoSuchForward
        );
        assert_eq!(
            picked(&[forward(2, 8000, failed()), open.clone()], 8000),
            Ok(1),
            "the open one, not one that failed on the same port before"
        );
        assert_eq!(
            picked(&[forward(2, 8000, failed())], 8000),
            Ok(2),
            "one that failed is cleared as the window's button does"
        );
        assert_eq!(
            picked(
                &[forward(2, 8000, failed()), forward(3, 8000, failed())],
                8000
            )
            .unwrap_err(),
            Code::AmbiguousForward
        );
        let reconnecting = TunnelState::Reconnecting {
            attempt: 1,
            delay_secs: 1,
        };
        assert_eq!(
            picked(&[open, forward(4, 8000, reconnecting)], 8000).unwrap_err(),
            Code::AmbiguousForward,
            "two open ones, as a listing a moment behind can show, are not guessed between"
        );
    }

    #[test]
    fn opening_a_forward_ends_once_it_is_up_or_gone() {
        assert_eq!(forward_outcome(&TunnelState::Starting), None);
        assert_eq!(
            forward_outcome(&TunnelState::Reconnecting {
                attempt: 2,
                delay_secs: 2
            }),
            None,
            "still trying to come up"
        );
        assert_eq!(forward_outcome(&TunnelState::Up), Some(Ok(())));
        assert_eq!(
            forward_outcome(&failed()),
            Some(Err(Error::new(ErrorKind::SshBusy)))
        );
        assert!(
            forward_outcome(&TunnelState::Stopped)
                .is_some_and(|ended| ended.is_err_and(|error| error.is(ErrorKind::Cancelled))),
            "closed before it was up"
        );
    }
}
