//! What the UI talks to.
//!
//! [`Backend`] is object-safe and `Send + Sync`; every method is blocking and
//! meant to run on a background executor. Long operations stream typed events
//! through an [`Events`] sender and accept a [`CancelToken`].

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::mpsc::Sender;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::accounts::{Account, AccountId, AccountsView};
use crate::clock::CancelToken;
use crate::defaults::Defaults;
use crate::drive::DriveStep;
use crate::error::{Error, ErrorKind, Result};
use crate::guard::Decision;
use crate::hf::HfModel;
use crate::host::{Line, ProbeReport};
use crate::outside::CliSession;
use crate::plugins::{InputValue, PluginInfo, PluginList, PluginPreview, ResolvedEndpoint};
use crate::provision::{ProvisionEvent, ProvisionOutcome, ProvisionSpec};
use crate::quant::GgufListing;
use crate::sessions::{Accelerator, HardwareRate, StopReason, TrackedSession, WatchdogInfo};
use crate::tunnel::{TunnelEvent, TunnelId, TunnelInfo, TunnelSpec};
use crate::updater::{Installed, SelfUpdate, Unsupported, UpdateProgress};
use crate::usage::{BalancePoint, UsageSnapshot};
use crate::vm::RunStatus;

/// Event channel for long operations (send errors are ignored).
pub type Events<T> = Sender<T>;

/// Which implementation is behind the trait (the UI shows "Demo data" for mock).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendKind {
    Real,
    Mock,
}

/// How to install the Colab CLI (always an explicit user action).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InstallMethod {
    /// `uv tool install google-colab-cli` (needs `uv`).
    Uv,
    /// Install `uv` with its official installer first, then as [`InstallMethod::Uv`].
    InstallUvThenCli,
    /// `python3 -m pip install --user google-colab-cli`.
    PipUser,
}

/// Interactive add-account flow. Dropping it without finishing rolls back,
/// restoring the previously active credential.
pub trait LoginFlow: Send {
    fn auth_url(&self) -> &str;
    /// On any failure the previous credential is restored and the flow must be
    /// started again.
    fn submit_code(self: Box<Self>, code: &str, cancel: &CancelToken) -> Result<Account>;
    /// Aborts and restores the previous credential.
    fn cancel(self: Box<Self>) -> Result<()>;
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RuntimeRef {
    pub account: AccountId,
    pub endpoint: String,
    /// Local session name, if known.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Runtime {
    pub id: RuntimeRef,
    pub account_email: Option<String>,
    /// The owner is the active account (exec, tunnels and plugin runs possible).
    pub on_active_account: bool,
    /// Parsed accelerator.
    pub accelerator: Option<Accelerator>,
    /// Raw hardware label.
    pub hardware: String,
    pub high_mem: bool,
    /// Google Cloud region it runs in (`us-west1`), when its proxy host names one.
    #[serde(default)]
    pub region: Option<String>,
    /// Created and tracked by this app.
    pub managed: bool,
    /// Ledger entry (start time, policy, spend, watchdog) when managed.
    pub tracked: Option<TrackedSession>,
    /// For a runtime this app did not start, its record in the Colab CLI when a user started it
    /// there.
    #[serde(default)]
    pub cli_session: Option<CliSession>,
    /// Estimated burn rate (≈).
    pub estimated_rate_cu_per_hour: Option<f64>,
    /// Estimated spend so far (≈).
    pub estimated_spend_cu: Option<f64>,
    /// When it will be stopped automatically (earliest of guard and watchdog).
    #[serde(default, with = "crate::clock::serde_secs::option")]
    pub auto_stop_at: Option<SystemTime>,
    pub tunnels: Vec<TunnelId>,
}

/// A per-account failure while listing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountError {
    pub account: AccountId,
    pub error: Error,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimesView {
    /// Active account first.
    pub runtimes: Vec<Runtime>,
    /// Accounts that could not be listed.
    pub errors: Vec<AccountError>,
}

/// What [`Backend::extend_session`] set.
#[derive(Debug, Clone, PartialEq)]
pub struct Extension {
    /// Time to the new auto-stop, from `set_at`.
    pub runtime: Duration,
    pub watchdog: WatchdogInfo,
    /// When the app's own limit was set, on the backend's clock.
    pub set_at: SystemTime,
}

impl Extension {
    /// The new auto-stop as a listing reports it: the earlier of the app's own limit and the
    /// stop the runtime enforces.
    pub fn auto_stop_at(&self) -> SystemTime {
        let app = self.set_at + self.runtime;
        self.watchdog
            .enforced_deadline()
            .map_or(app, |runtime| runtime.min(app))
    }
}

/// Whether [`Backend::extend_session_if_due`] extends by `by` with `time_left` before the
/// auto-stop: when no more than one extension's worth is left. Callers that check ahead of the
/// call use this too, so they refuse exactly what the call would.
pub fn extension_due(time_left: Duration, by: Duration) -> bool {
    time_left <= by
}

/// The time to the new auto-stop for [`Backend::extend_session_if_due`], or why there is none.
pub(crate) fn extend_if_due(time_left: Duration, by: Duration) -> Result<Duration> {
    if extension_due(time_left, by) {
        return Ok(time_left + by);
    }
    Err(Error::new(ErrorKind::ExtensionNotDue).detail(format!(
        "{} s left before the auto-stop, more than the {} s an extension adds",
        time_left.as_secs_f64().ceil(),
        by.as_secs()
    )))
}

/// The time to the new auto-stop for [`Backend::set_auto_stop_if_none`], or why there is none.
pub(crate) fn set_if_none(time_left: Duration, runtime: Duration) -> Result<Duration> {
    if time_left.is_zero() {
        return Ok(runtime);
    }
    Err(Error::new(ErrorKind::HasAutoStop).detail(format!(
        "{} s left before the auto-stop, which only an extension moves",
        time_left.as_secs_f64().ceil()
    )))
}

/// Options for stopping a runtime (more pre-stop steps will be added here).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StopOptions {
    /// Why it is stopped (recorded in the ledger).
    pub reason: StopReason,
}

impl Default for StopOptions {
    fn default() -> Self {
        StopOptions {
            reason: StopReason::User,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountUsageView {
    pub account: AccountId,
    pub email: Option<String>,
    /// Last snapshot (possibly stale).
    pub snapshot: Option<UsageSnapshot>,
    /// Time left at the current rate.
    #[serde(default, with = "crate::clock::serde_dur::option")]
    pub eta: Option<Duration>,
    /// Recent balances, oldest first.
    pub history: Vec<BalancePoint>,
    /// Runtimes on the account the app does not manage.
    pub unmanaged_runtimes: u32,
    #[serde(default)]
    pub ownership_verified: bool,
    /// Estimated rate per managed session name (≈).
    pub session_rates: BTreeMap<String, f64>,
    pub last_error: Option<Error>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GuardDecision {
    pub session: RuntimeRef,
    pub decision: Decision,
    /// The guard stopped it in this poll.
    pub stopped: bool,
    /// The stop failed.
    pub error: Option<Error>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GuardReport {
    /// Decisions for every tracked live session.
    pub decisions: Vec<GuardDecision>,
    /// Sessions found gone since the last poll.
    pub vanished: Vec<RuntimeRef>,
    pub usage: Vec<AccountUsageView>,
}

/// What switching to another account affects (shown before confirming).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchImpact {
    pub from: Option<AccountId>,
    pub to: AccountId,
    pub tunnels_closing: Vec<TunnelInfo>,
    /// Managed sessions of the current account that keep running (and
    /// billing) under their watchdog.
    pub sessions_left_running: Vec<TrackedSession>,
    /// Runtimes on the current account the app does not manage (e.g. opened
    /// in the browser). They keep billing too and have no watchdog. `None`
    /// when they could not be listed: unknown, never none.
    #[serde(default)]
    pub unmanaged_left_running: Option<Vec<RuntimeRef>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunTarget {
    /// An existing session on the active account.
    Existing {
        name: String,
    },
    Provision(ProvisionSpec),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRunSpec {
    pub plugin: String,
    /// Input values by id (missing ones take manifest defaults).
    pub inputs: BTreeMap<String, InputValue>,
    pub target: RunTarget,
    /// Stop a session provisioned for this run when the run fails. (A
    /// cancelled run always stops the session it provisioned.)
    pub stop_on_failure: bool,
    /// Connect the user's Google Drive to the runtime before the script starts. Only for a
    /// plugin that declares `needs = ["drive"]`; the user chooses it for each run.
    #[serde(default)]
    pub drive: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum PluginRunEvent {
    /// Provisioning progress (fresh sessions only).
    Provision(ProvisionEvent),
    /// Connecting the user's Google Drive to the session, before the script starts.
    Drive {
        account: AccountId,
        session: String,
        step: DriveStep,
    },
    Launched {
        session: String,
        /// Run id (run directory name on the VM).
        run_id: String,
    },
    /// `status.json` changed.
    Status(RunStatus),
    /// New log lines (secrets redacted).
    Log {
        /// Lines.
        lines: Vec<String>,
    },
    /// The script wrote its log faster than it was read: the part before the next
    /// [`PluginRunEvent::Log`] is left out.
    LogSkipped {
        /// The whole log, a file on the runtime.
        path: String,
    },
    /// The log and the status text cannot be shown: the run was given secrets, and the
    /// runtime no longer holds what hides them ([`crate::vm::ENV_SCRUB_REQUIRED`]). Sent once.
    LogWithheld {
        /// The whole log, a file on the runtime.
        path: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginRunOutcome {
    pub session: String,
    pub account: AccountId,
    pub run_id: String,
    /// Final status (`ready`).
    pub status: RunStatus,
    pub endpoints: Vec<ResolvedEndpoint>,
}

/// What code run on a runtime is written in ([`Backend::start_code`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeLanguage {
    /// The runtime's Python: the one notebook cells and `colab exec` use.
    #[default]
    Python,
    Bash,
}

impl CodeLanguage {
    /// Every language, the default first.
    pub const ALL: [CodeLanguage; 2] = [CodeLanguage::Python, CodeLanguage::Bash];

    /// Its name as it is serialized.
    pub fn as_str(self) -> &'static str {
        match self {
            CodeLanguage::Python => "python",
            CodeLanguage::Bash => "bash",
        }
    }
}

/// Code that [`Backend::start_code`] started, as the calls that follow it name it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeRun {
    pub runtime: RuntimeRef,
    /// The session name the CLI reaches the runtime by.
    pub session: String,
    /// The name of its folder on the runtime.
    pub id: String,
    /// Its folder on the runtime ([`crate::vm::code_dir`]): the code, its whole output
    /// ([`crate::vm::CODE_OUTPUT`]) and its exit code.
    pub dir: String,
}

/// What [`Backend::poll_code`] read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CodePoll {
    /// Output from the offset asked for on: standard output and standard error together, in
    /// the order they were written.
    pub output: String,
    /// The offset to read from next.
    pub offset: u64,
    /// The size of the whole output: more than `offset` while there is more to read.
    pub size: u64,
    /// Bytes left out before `output`, because the code wrote faster than it was read.
    pub skipped: u64,
    pub running: bool,
    /// Its exit code once it has exited. `None` while it runs, and after it was ended
    /// without one (by a signal that also ended the shell around it).
    pub exit_code: Option<i32>,
}

pub trait Backend: Send + Sync {
    fn kind(&self) -> BackendKind;
    fn defaults(&self) -> Defaults;
    /// Replaces the defaults (the app persists them in its settings file).
    fn set_defaults(&self, defaults: Defaults);
    /// Current time of the backend's clock.
    fn now(&self) -> SystemTime;

    // ---- environment
    /// Reports WSL, tools, `colab` and its helper interpreter.
    fn probe(&self, cancel: &CancelToken) -> Result<ProbeReport>;
    fn install_cli(
        &self,
        method: InstallMethod,
        log: Events<Line>,
        cancel: &CancelToken,
    ) -> Result<()>;

    // ---- accounts
    /// Saved accounts and the CLI slot (rolls back an interrupted add).
    fn accounts(&self, cancel: &CancelToken) -> Result<AccountsView>;
    /// Saves the credential currently in the CLI slot as an account.
    fn adopt_active_account(&self, cancel: &CancelToken) -> Result<Account>;
    fn begin_add_account(&self, cancel: &CancelToken) -> Result<Box<dyn LoginFlow>>;
    /// What switching to `to` affects (no side effects).
    fn switch_impact(&self, to: &AccountId) -> Result<SwitchImpact>;
    /// Makes `to` the active account (closes tunnels first).
    fn switch_account(&self, to: &AccountId, cancel: &CancelToken) -> Result<AccountsView>;
    /// Removes a saved, non-active account.
    fn remove_account(&self, id: &AccountId, cancel: &CancelToken) -> Result<()>;

    // ---- usage
    /// Fetches usage for `accounts` (all saved accounts if empty), without switching.
    fn refresh_usage(
        &self,
        accounts: &[AccountId],
        cancel: &CancelToken,
    ) -> Result<Vec<AccountUsageView>>;
    /// Cached usage (no I/O).
    fn usage(&self) -> Vec<AccountUsageView>;
    /// True when a background usage refresh is due (cadence from [`Defaults`]).
    fn usage_poll_due(&self) -> bool;
    /// What each hardware burned when a usage reading last measured it
    /// ([`crate::usage::Usage::sole_session`]); hardware never measured is absent.
    fn measured_rates(&self) -> Vec<HardwareRate>;

    // ---- runtimes and sessions
    /// Runtimes on every saved account, managed or not.
    fn runtimes(&self, cancel: &CancelToken) -> Result<RuntimesView>;
    /// A fresh readable name such as `a100-3f9c` (`prefix` defaults to the
    /// default accelerator).
    fn new_session_name(&self, prefix: Option<&str>) -> String;
    /// Provisions a session on the active account with its guard.
    fn provision(
        &self,
        spec: ProvisionSpec,
        events: Events<ProvisionEvent>,
        cancel: &CancelToken,
    ) -> Result<ProvisionOutcome>;
    /// Stops any runtime on any saved account and ends its billing.
    fn stop_session(
        &self,
        target: &RuntimeRef,
        options: StopOptions,
        cancel: &CancelToken,
    ) -> Result<()>;
    /// Moves the auto-stop `by` later than where the session has it (active
    /// account only). A session without an auto-stop, or with one that has
    /// passed, gets one `by` from now, so the stop never moves earlier.
    ///
    /// The time still left is read inside the call (the watchdog's own
    /// deadline and the ledger's runtime limit, whichever is earlier), so a
    /// call adds to what the call before it set, whatever listing the caller
    /// holds. The stop is then put in place like [`Backend::set_auto_stop`]
    /// does, with the same result when the watchdog cannot be started and
    /// the same errors.
    fn extend_session(
        &self,
        target: &RuntimeRef,
        by: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension>;
    /// [`Backend::extend_session`] for a caller that can ask again and again, such as a
    /// program: refused with [`ErrorKind::ExtensionNotDue`] while more than `by` is still left
    /// before the auto-stop ([`extension_due`]), before anything is changed. A caller that
    /// keeps asking keeps the runtime running, but never puts its auto-stop more than twice
    /// `by` away: the runtime limit may be the only cost guard the user has on.
    ///
    /// The time left is the one `extend_session` reads inside the call, so an extension the
    /// caller's listing does not show yet counts.
    fn extend_session_if_due(
        &self,
        target: &RuntimeRef,
        by: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension>;
    /// Moves the auto-stop to `runtime` from now (active account only); also
    /// sets one again after [`Backend::cancel_auto_stop`].
    ///
    /// The stop is put on the runtime itself, so it holds with the app
    /// closed. A running watchdog gets the new deadline. A watchdog that is
    /// not running (cancelled, exited, or never started) is started again
    /// the way provisioning starts it, with the new deadline and the
    /// session's tracked idle rule, and the cancel is cleared. The returned
    /// watchdog info is also recorded in the ledger.
    ///
    /// If that start fails, the result is what provisioning reports when it
    /// cannot start the watchdog: the call still succeeds, and the returned
    /// info has `armed == false` and no deadline, meaning the stop is not on
    /// the runtime. The app-side runtime limit is recorded in either case, so
    /// the guard still stops the runtime at the new time while the app runs;
    /// recording it never makes a runtime bill longer than not recording it.
    /// The returned [`Extension`] says when that limit was set, so the caller
    /// knows the new auto-stop without listing again.
    ///
    /// Errors (with nothing recorded) are those of reaching the runtime, e.g.
    /// `AccountNotActive` or `SessionGone`.
    fn set_auto_stop(
        &self,
        target: &RuntimeRef,
        runtime: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension>;
    /// [`Backend::set_auto_stop`] for a caller that can ask again and again, such as a
    /// program: refused with [`ErrorKind::HasAutoStop`] while the session has an auto-stop
    /// still ahead, before anything is changed. An auto-stop that is there moves only by
    /// [`Backend::extend_session_if_due`], which keeps it within its limit.
    ///
    /// The time left is the one [`Backend::extend_session`] reads inside the call, so an
    /// auto-stop the caller's listing does not show yet counts.
    fn set_auto_stop_if_none(
        &self,
        target: &RuntimeRef,
        runtime: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension>;
    /// Cancels the VM watchdog's deadline (active account only). The watchdog
    /// exits without releasing the runtime; the ledger records it as
    /// cancelled and not armed, and drops the app-side runtime limit.
    fn cancel_auto_stop(&self, target: &RuntimeRef, cancel: &CancelToken) -> Result<()>;
    /// One app-side guard round: usage, spend, decisions, automatic stops.
    fn guard_poll(&self, cancel: &CancelToken) -> Result<GuardReport>;

    // ---- tunnels
    /// Opens a port forward (the session's account must be active).
    fn open_tunnel(&self, spec: TunnelSpec, events: Events<TunnelEvent>) -> Result<TunnelId>;
    /// Closes a tunnel (billing continues).
    fn close_tunnel(&self, id: TunnelId) -> Result<()>;
    fn tunnels(&self) -> Vec<TunnelInfo>;

    // ---- plugins
    /// Reads the plugins directory again and lists what it holds, the folders that failed to
    /// load included.
    fn plugins(&self) -> Result<PluginList>;
    /// A run request pre-filled from the manifest and [`Defaults`] (fresh
    /// session with a generated name).
    fn plugin_run_template(&self, plugin: &str) -> Result<PluginRunSpec>;
    /// Validates a local plugin folder for the install confirmation.
    fn inspect_plugin_folder(&self, path: &Path) -> Result<PluginPreview>;
    /// Clones a Git URL with the local `git` and validates it.
    fn inspect_plugin_git(&self, url: &str, cancel: &CancelToken) -> Result<PluginPreview>;
    /// Installs a previewed plugin. The preview is used up whether or not this succeeds.
    fn install_plugin(&self, preview: &PluginPreview) -> Result<PluginInfo>;
    /// Drops a preview that will not be installed, with the copy staged for it.
    fn discard_plugin_preview(&self, preview: &PluginPreview);
    fn set_plugin_enabled(&self, id: &str, enabled: bool) -> Result<()>;
    /// Removes a user plugin.
    fn remove_plugin(&self, id: &str) -> Result<()>;
    /// Deletes a folder of the plugins directory that failed to load.
    fn remove_failed_plugin(&self, folder: &str) -> Result<()>;
    /// Runs a plugin until it reports `ready` (or fails / is cancelled). Once the script is
    /// started, the run is recorded on its session ([`TrackedSession::run`]) until it fails or
    /// is cancelled.
    fn run_plugin(
        &self,
        spec: PluginRunSpec,
        events: Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome>;
    /// Follows the run recorded on `target` again, from the start of its log, as
    /// [`Backend::run_plugin`] follows it after the start: for a run this app started before it
    /// was closed (active account only). It ends the way that run would have, the session it
    /// provisioned stopped where the run would have stopped it.
    fn reattach_run(
        &self,
        target: &RuntimeRef,
        events: Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome>;
    /// The user says they allowed access on the consent page that a run connecting Google
    /// Drive to `session` showed ([`DriveStep::Consent`]); the run goes on. Refused when no
    /// connection waits on that session.
    fn confirm_drive_access(&self, account: &AccountId, session: &str) -> Result<()>;

    // ---- code on a runtime
    /// Starts `code` on a named runtime of the active account and returns once it runs. It runs
    /// as a process of its own, apart from the kernel that `colab exec` runs cells in, so it
    /// holds up nothing else the app does on the runtime, can be stopped, and ends with an exit
    /// code. It runs as root, in Colab's folder ([`crate::vm::CODE_WORKDIR`]), and keeps running
    /// until it ends, [`Backend::stop_code`] stops it or the runtime stops, whatever happens to
    /// the caller.
    fn start_code(
        &self,
        target: &RuntimeRef,
        language: CodeLanguage,
        code: &str,
        cancel: &CancelToken,
    ) -> Result<CodeRun>;
    /// Whether `run` still runs, and its output from byte `offset` on: a short read, so ask again
    /// while `offset` is short of `size`. A runtime that stopped is `SessionGone`.
    fn poll_code(&self, run: &CodeRun, offset: u64, cancel: &CancelToken) -> Result<CodePoll>;
    /// Ends `run` and what it started in its process group: `SIGTERM`, then `SIGKILL` for what is
    /// left after [`crate::vm::CODE_STOP_GRACE_SECS`]. `Ok(false)`: it was not running.
    fn stop_code(&self, run: &CodeRun, cancel: &CancelToken) -> Result<bool>;

    // ---- app secrets (stored in the keyring vault; never returned to the UI)
    /// Stores a secret such as `hf_token`.
    fn set_secret(&self, name: &str, value: &str, cancel: &CancelToken) -> Result<()>;
    fn has_secret(&self, name: &str, cancel: &CancelToken) -> Result<bool>;
    fn delete_secret(&self, name: &str, cancel: &CancelToken) -> Result<()>;

    // ---- Hugging Face
    fn hf_search(&self, query: &str, limit: u32, cancel: &CancelToken) -> Result<Vec<HfModel>>;
    fn hf_files(&self, repo: &str, cancel: &CancelToken) -> Result<GgufListing>;
    // ---- updates
    /// Whether a newer release of this app is published (one request to GitHub; nothing is
    /// downloaded). Backends that cannot check say so.
    fn check_for_update(&self, cancel: &CancelToken) -> Result<crate::update::UpdateStatus> {
        let _ = cancel;
        Err(Error::new(ErrorKind::Unsupported).detail("this backend cannot check for updates"))
    }
    /// Whether this copy of the app can replace itself with a newer release, and if not, why.
    /// Cheap: looks at where the program is and tries to create a file next to it.
    fn self_update(&self) -> SelfUpdate {
        SelfUpdate::Unsupported(Unsupported::DevelopmentBuild)
    }
    /// Downloads `release`, checks its signature and checksum, and puts it in place of this
    /// copy; the running process keeps the old version until it is started again
    /// ([`Backend::relaunch`]). Cancellable until [`UpdateProgress::Installing`]. A failure
    /// at any step leaves the old version in place and runnable.
    fn install_update(
        &self,
        release: &crate::update::Release,
        events: Events<UpdateProgress>,
        cancel: &CancelToken,
    ) -> Result<Installed> {
        let _ = (release, events, cancel);
        Err(Error::new(ErrorKind::Unsupported).detail("this backend cannot install updates"))
    }
    /// Starts the version [`Backend::install_update`] put in place, as a separate process; the
    /// app quits right after.
    fn relaunch(&self, installed: &Installed) -> Result<()> {
        let _ = installed;
        Err(Error::new(ErrorKind::Unsupported).detail("this backend cannot restart the app"))
    }
    /// Deletes what an earlier update left beside the app (the replaced version among it).
    fn remove_update_leftovers(&self) {}
}

/// `<prefix>-<4 hex>`, unique among `taken`. The prefix is reduced to
/// `[a-z0-9-]` (at most 20 chars, `session` if empty).
pub fn generate_session_name(prefix: &str, taken: &[String]) -> String {
    let mut p: String = prefix
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    p = p
        .trim_matches('-')
        .chars()
        .take(20)
        .collect::<String>()
        .trim_end_matches('-')
        .to_owned();
    if p.is_empty() {
        p = "session".into();
    }
    loop {
        let name = format!("{p}-{}", &crate::accounts::nonce()[..4]);
        if !taken.contains(&name) {
            return name;
        }
    }
}

/// Default name prefix for an accelerator (`a100`, `cpu`, `v5e1`).
pub fn accelerator_prefix(a: Accelerator) -> String {
    if a == Accelerator::None {
        "cpu".into()
    } else {
        a.as_str().to_ascii_lowercase()
    }
}

pub fn run_template(info: &PluginInfo, defaults: &Defaults, taken: &[String]) -> PluginRunSpec {
    let m = &info.manifest;
    let mut spec = defaults.provision_spec(generate_session_name(&m.id, taken));
    if let Some(a) = m.provision.accelerator {
        spec.accelerator = a;
    }
    spec.high_mem = m.provision.high_mem || spec.high_mem;
    spec.min_vram_mib = (m.provision.min_vram_mib > 0)
        .then_some(m.provision.min_vram_mib)
        .or(spec.min_vram_mib);
    if !spec.accelerator.is_gpu() {
        spec.min_vram_mib = None;
    }
    let inputs = m
        .inputs
        .iter()
        .filter_map(|i| i.default.clone().map(|d| (i.id.clone(), d)))
        .collect();
    PluginRunSpec {
        plugin: m.id.clone(),
        inputs,
        target: RunTarget::Provision(spec),
        stop_on_failure: true,
        drive: false,
    }
}

pub fn usage_view(
    account: &AccountId,
    email: Option<String>,
    usage: &crate::usage::AccountUsage,
    known_sessions: usize,
) -> AccountUsageView {
    AccountUsageView {
        account: account.clone(),
        email,
        snapshot: usage.snapshot,
        eta: usage.snapshot.and_then(|s| s.eta()),
        history: usage.history.points(),
        unmanaged_runtimes: usage.unmanaged_runtimes(known_sessions),
        ownership_verified: usage.ownership_verified,
        session_rates: usage.attribution.rates(),
        last_error: usage.last_error.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_names_are_short_valid_and_unique() {
        let taken = vec![];
        let n = generate_session_name("llama-cpp", &taken);
        assert!(
            n.starts_with("llama-cpp-") && n.len() == "llama-cpp-".len() + 4,
            "{n}"
        );
        crate::sessions::validate_session_name(&n).unwrap();
        let n = generate_session_name("  Weird Name!! ", &taken);
        assert!(n.starts_with("weird-name-"), "{n}");
        assert!(generate_session_name("", &taken).starts_with("session-"));
        assert_eq!(accelerator_prefix(Accelerator::None), "cpu");
        assert_eq!(accelerator_prefix(Accelerator::TpuV5e1), "v5e1");
        let a = generate_session_name("x", &taken);
        let b = generate_session_name("x", std::slice::from_ref(&a));
        assert_ne!(a, b);
    }

    #[test]
    fn the_trait_is_object_safe() {
        fn takes(_: Option<&dyn Backend>) {}
        takes(None);
        fn send_sync<T: Send + Sync + ?Sized>() {}
        send_sync::<dyn Backend>();
    }

    #[test]
    fn a_language_is_named_as_it_is_serialized() {
        assert_eq!(CodeLanguage::ALL[0], CodeLanguage::default());
        for language in CodeLanguage::ALL {
            assert_eq!(
                serde_json::to_value(language).expect("serializes"),
                language.as_str()
            );
        }
    }
}
