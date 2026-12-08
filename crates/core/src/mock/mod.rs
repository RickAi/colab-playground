//! A deterministic, clock-driven simulation of the whole backend.
//!
//! The mock keeps a small world model (accounts with balances that burn down
//! while runtimes exist, managed and unmanaged runtimes on several accounts,
//! tunnels, plugin runs) and reuses the real provisioning loop, guard, plugin
//! validation and quantisation fitting. Time comes from the injected clock and
//! every simulated step waits `step_delay` on it:
//!
//! * headless UI tests: [`MockConfig::headless`] uses a [`ManualClock`], so
//!   everything completes instantly while virtual time advances;
//! * interactive `--mock` runs: [`MockConfig::interactive`] uses the system
//!   clock with a human-paced delay.
//!
//! [`MockFailures`] injects each failure the UI must handle.
//!
//! [`ManualClock`]: crate::clock::ManualClock

mod backend;
mod login;
mod provisioning;
mod runs;
mod scenario;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use crate::accounts::{Account, AccountId, AccountsView};
use crate::allocations::AllocationGate;
use crate::backend::*;
use crate::clock::CancelToken;
use crate::defaults::Defaults;
use crate::drive::{self, DriveStep};
use crate::error::{Error, ErrorKind, Result};
use crate::guard::SpendMeter;
use crate::outside::CliSession;
use crate::plugins::{Manifest, PluginFailure, PluginStore, resolve_endpoints};
use crate::provision;
use crate::quant::{GgufFile, GgufListing, group};
use crate::sessions::{Accelerator, Ledger, RunRecord, StopReason, TrackedSession, WatchdogInfo};
use crate::tunnel::{TunnelEvent, TunnelId, TunnelInfo, TunnelState};
use crate::usage::{AccountUsage, RateReading, Usage};

use provisioning::MockOps;

pub use scenario::{
    ALLOCATION_HANG, MockAccount, MockConfig, MockFailures, MockLoginFailure, MockRuntime,
    MockScenario, UNAVAILABLE_ANSWER,
};

// A release download runs only the real backend. The workflow marks a download and leaves out
// this module with two separate switches; this keeps them from drifting apart.
const _: () = assert!(
    crate::updater::layout::RELEASE_BUILD.is_none(),
    "a release download is built without demo data: pass --no-default-features"
);

/// Simulated hourly rate of an 80 GB A100 (CU/h): Colab bills it above a 40 GB one.
pub const MOCK_A100_80_GB_RATE: f64 = 14.13;

/// Simulated hourly rate of an accelerator (CU/h); an 80 GB A100 burns
/// [`MOCK_A100_80_GB_RATE`].
pub fn mock_rate(a: Accelerator) -> f64 {
    match a {
        Accelerator::None => 0.08,
        Accelerator::T4 => 1.76,
        Accelerator::L4 => 4.82,
        Accelerator::G4 => 8.2,
        Accelerator::A100 => 11.77,
        Accelerator::H100 => 18.3,
        Accelerator::TpuV5e1 => 3.9,
        Accelerator::TpuV6e1 => 6.4,
    }
}

fn mock_gpu(a: Accelerator, vram: Option<u32>) -> Option<String> {
    match a {
        Accelerator::T4 => Some("Tesla T4".into()),
        Accelerator::L4 => Some("NVIDIA L4".into()),
        Accelerator::G4 => Some("NVIDIA RTX PRO 6000 Blackwell Server Edition".into()),
        Accelerator::A100 => Some(
            if vram.unwrap_or(0) > 50_000 {
                "NVIDIA A100-SXM4-80GB"
            } else {
                "NVIDIA A100-SXM4-40GB"
            }
            .into(),
        ),
        Accelerator::H100 => Some("NVIDIA H100 80GB HBM3".into()),
        _ => None,
    }
}

fn mock_vram(a: Accelerator) -> Option<u32> {
    match a {
        Accelerator::T4 => Some(15_360),
        Accelerator::L4 => Some(23_034),
        Accelerator::G4 => Some(97_887),
        Accelerator::H100 => Some(81_559),
        Accelerator::A100 => Some(40_960),
        _ => None,
    }
}

#[derive(Debug, Clone)]
struct MAccount {
    id: AccountId,
    email: String,
    created_at: SystemTime,
    balance: f64,
}

#[derive(Debug, Clone)]
struct MRuntime {
    account: AccountId,
    endpoint: String,
    name: Option<String>,
    accelerator: Accelerator,
    high_mem: bool,
    vram_mib: Option<u32>,
    region: String,
    /// Its VM watchdog is running (a cancelled one exits).
    watchdog_alive: bool,
    /// Its record in the Colab CLI, for one a user started there.
    cli_session: Option<CliSession>,
}

impl MRuntime {
    fn rate(&self) -> f64 {
        let card = self
            .vram_mib
            .and_then(|v| self.accelerator.vram_choice_gib(v));
        if self.accelerator == Accelerator::A100 && card == Some(80) {
            MOCK_A100_80_GB_RATE
        } else {
            mock_rate(self.accelerator)
        }
    }

    fn is(&self, account: &AccountId, name: &str) -> bool {
        &self.account == account && self.name.as_deref() == Some(name)
    }

    fn hardware(&self) -> String {
        if self.accelerator == Accelerator::None {
            "CPU".into()
        } else {
            self.accelerator.as_str().into()
        }
    }
}

struct World {
    cli_installed: bool,
    accounts: Vec<MAccount>,
    active: Option<AccountId>,
    runtimes: Vec<MRuntime>,
    balance_at: SystemTime,
    ledger: Ledger,
    usage: BTreeMap<AccountId, AccountUsage>,
    tunnels: BTreeMap<TunnelId, TunnelInfo>,
    next_tunnel: u64,
    ssh_busy_left: u32,
    /// "No free machine" answers still to give ([`MockFailures::unavailable`]).
    unavailable_left: u32,
    plugins: PluginStore,
    secrets: BTreeMap<String, String>,
    a100_attempt: usize,
    defaults: Defaults,
    /// Names of the starts under way.
    starting: Vec<String>,
    next_id: u32,
    failures: MockFailures,
    /// The slot holds this not-yet-saved credential (email).
    unadopted_email: Option<String>,
    /// An add-account backup is pending: the account that was in the slot.
    pending_add: Option<Option<AccountId>>,
    login_live: bool,
    update_checks: u32,
    runtime_listings: u32,
    plugin_listings: u32,
    update_installs: u32,
    update_relaunches: u32,
    /// Code started on runtimes, by run id.
    code_runs: BTreeMap<String, MCodeRun>,
}

/// How long code run on a mock runtime runs before it ends on its own.
pub const MOCK_CODE_RUN: Duration = Duration::from_secs(20);

/// Code run on a mock runtime ([`Backend::start_code`]).
struct MCodeRun {
    account: AccountId,
    session: String,
    started_at: SystemTime,
    output: String,
    /// Its exit code once it ended: `None` inside when it was stopped.
    ended: Option<Option<i32>>,
}

/// The session of [`MockScenario::left_running`].
pub const LEFT_RUNNING_SESSION: &str = "a100-3f9c";

/// Email of the credential `MockFailures::unadopted_slot` puts in the slot.
pub const MOCK_UNADOPTED_EMAIL: &str = "pat@example.com";

/// The folder [`MockFailures::plugin_unloadable`] puts in the plugins directory.
pub const UNLOADABLE_PLUGIN: &str = "image-studio";

/// The consent page a simulated Google Drive connection asks the user to open.
pub const MOCK_DRIVE_CONSENT_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth?client_id=demo.apps.googleusercontent.com&scope=drive";

/// Where a simulated Google Drive connection puts the user's files.
pub const MOCK_DRIVE_FOLDER: &str = "/content/drive/MyDrive";

/// How often a simulated Drive connection looks whether the user allowed access.
const CONSENT_POLL: Duration = Duration::from_millis(250);

fn unloadable_plugin() -> PluginFailure {
    let error = Manifest::parse("api = 2\n").expect_err("api 2 is newer than this build");
    PluginFailure {
        folder: UNLOADABLE_PLUGIN.to_owned(),
        path: PathBuf::from(UNLOADABLE_PLUGIN),
        error,
    }
}

impl World {
    /// Applies switches that model state (rather than being read on use)
    /// when they change from `old`.
    fn apply_switches(&mut self, old: &MockFailures) {
        let new = self.failures.clone();
        if new.cli_missing != old.cli_missing {
            self.cli_installed = !new.cli_missing;
        }
        self.ssh_busy_left = new.ssh_busy_attempts;
        self.unavailable_left = new.unavailable_requests;
        if new.a100_vram_sequence != old.a100_vram_sequence {
            self.a100_attempt = 0;
        }
        if new.unadopted_slot && !old.unadopted_slot {
            self.active = None;
            self.unadopted_email = Some(MOCK_UNADOPTED_EMAIL.to_owned());
        } else if !new.unadopted_slot && old.unadopted_slot {
            self.unadopted_email = None;
        }
        if new.interrupted_add && !old.interrupted_add && self.pending_add.is_none() {
            let previous = self.active.take();
            self.pending_add = Some(previous);
            self.tunnels.clear();
        }
        if new.plugin_unloadable && !old.plugin_unloadable {
            self.plugins.add_failure(unloadable_plugin());
        } else if !new.plugin_unloadable && old.plugin_unloadable {
            let _ = self.plugins.remove_failed(UNLOADABLE_PLUGIN);
        }
    }

    /// Restores the account backed up by a pending add (no-op without one).
    fn rollback_add(&mut self) -> bool {
        match self.pending_add.take() {
            Some(previous) => {
                self.active = previous;
                true
            }
            None => false,
        }
    }

    fn adopt_unadopted(&mut self, now: SystemTime) -> Option<AccountId> {
        let email = self.unadopted_email.take()?;
        let id = match self.accounts.iter().find(|a| a.email == email) {
            Some(a) => a.id.clone(),
            None => {
                let id = self.fresh_account_id();
                self.accounts.push(MAccount {
                    id: id.clone(),
                    email,
                    created_at: now,
                    balance: 100.0,
                });
                id
            }
        };
        self.active = Some(id.clone());
        Some(id)
    }

    fn fresh_account_id(&self) -> AccountId {
        let mut n = self.accounts.len() + 1;
        loop {
            let id = AccountId::new(format!("mock{n}")).unwrap_or_else(|_| AccountId::generate());
            if !self.accounts.iter().any(|a| a.id == id) {
                return id;
            }
            n += 1;
        }
    }

    fn taken_names(&self) -> Vec<String> {
        let mut taken: Vec<String> = self
            .runtimes
            .iter()
            .filter_map(|r| r.name.clone())
            .collect();
        taken.extend(self.ledger.names());
        taken.extend(self.starting.iter().cloned());
        taken
    }

    fn runtime(&self, account: &AccountId, name: &str) -> Option<&MRuntime> {
        self.runtimes.iter().find(|r| r.is(account, name))
    }

    fn runtime_mut(&mut self, account: &AccountId, name: &str) -> Option<&mut MRuntime> {
        self.runtimes.iter_mut().find(|r| r.is(account, name))
    }

    fn unmanaged_on(&self, account: &AccountId) -> Vec<RuntimeRef> {
        self.runtimes
            .iter()
            .filter(|r| &r.account == account)
            .filter(|r| {
                r.name
                    .as_ref()
                    .is_none_or(|n| self.ledger.live(account, n).is_none())
            })
            .map(|r| RuntimeRef {
                account: r.account.clone(),
                endpoint: r.endpoint.clone(),
                name: r.name.clone(),
            })
            .collect()
    }

    fn listing_fails_for(&self, account: &AccountId) -> bool {
        self.failures.runtimes_listing_fails
            || self
                .email(account)
                .is_some_and(|email| self.failures.unlisted_accounts.contains(&email))
    }

    /// Burns balances up to `now`.
    fn settle(&mut self, now: SystemTime) {
        let hours = now
            .duration_since(self.balance_at)
            .unwrap_or_default()
            .as_secs_f64()
            / 3600.0;
        if hours > 0.0 {
            for a in &mut self.accounts {
                let rate: f64 = self
                    .runtimes
                    .iter()
                    .filter(|r| r.account == a.id)
                    .map(MRuntime::rate)
                    .sum();
                a.balance = (a.balance - rate * hours).max(0.0);
            }
            self.balance_at = now;
        }
    }

    fn usage_of(&self, id: &AccountId) -> Option<Usage> {
        let a = self.accounts.iter().find(|a| &a.id == id)?;
        let rts: Vec<&MRuntime> = self.runtimes.iter().filter(|r| &r.account == id).collect();
        Some(Usage {
            balance_cu: a.balance,
            rate_cu_per_hour: rts.iter().map(|r| r.rate()).sum(),
            assignments: rts.len() as u32,
        })
    }

    fn live_names(&self, id: &AccountId) -> BTreeSet<String> {
        self.ledger.live_of(id).map(|e| e.name.clone()).collect()
    }

    fn endpoint(&mut self) -> String {
        self.next_id += 1;
        format!("m-mock-{:04x}", self.next_id * 7919 % 65536)
    }

    /// Where the runtime of the latest endpoint runs: the demo cycles through a few regions.
    fn region(&self) -> String {
        const REGIONS: [&str; 4] = ["us-west1", "europe-west4", "asia-east1", "us-central1"];
        let i = self.next_id.saturating_sub(1) as usize % REGIONS.len();
        REGIONS[i].to_owned()
    }

    fn email(&self, id: &AccountId) -> Option<String> {
        self.accounts
            .iter()
            .find(|a| &a.id == id)
            .map(|a| a.email.clone())
    }

    fn account_views(&self) -> Vec<Account> {
        self.accounts
            .iter()
            .map(|a| Account {
                id: a.id.clone(),
                email: Some(a.email.clone()),
                created_at: a.created_at,
                updated_at: a.created_at,
                usage: self.usage.get(&a.id).and_then(|u| u.snapshot),
            })
            .collect()
    }

    fn reconcile(&mut self, id: &AccountId, now: SystemTime) -> (bool, Vec<RuntimeRef>) {
        if self.listing_fails_for(id) {
            return (false, Vec::new());
        }
        let runtimes = || self.runtimes.iter().filter(|r| &r.account == id);
        let listed: Vec<&str> = runtimes().map(|r| r.endpoint.as_str()).collect();
        let names: Vec<(&str, &str)> = runtimes()
            .filter_map(|r| Some((r.endpoint.as_str(), r.name.as_deref()?)))
            .collect();
        let outcome = self.ledger.reconcile(id, |_| true, &listed, &names, now);
        let vanished = outcome
            .vanished
            .into_iter()
            .map(|(name, endpoint)| RuntimeRef {
                account: id.clone(),
                endpoint,
                name: Some(name),
            })
            .collect();
        (!outcome.unsettled, vanished)
    }

    fn record_usage(&mut self, id: &AccountId, now: SystemTime, verified: bool) {
        let live = self.live_names(id);
        let fails = self.failures.usage_fetch_fails;
        let reading = self.usage_of(id);
        let entry = self.usage.entry(id.clone()).or_default();
        match (fails, reading) {
            (false, Some(u)) => {
                entry.record_success(u, now, &live, verified);
                if verified && let Some(name) = u.sole_session(&live) {
                    let reading = RateReading {
                        cu_per_hour: u.rate_cu_per_hour,
                        at: now,
                    };
                    let _ = self
                        .ledger
                        .update(id, name, |e| e.measured_rate = Some(reading));
                }
            }
            _ => entry.record_failure(
                Error::new(ErrorKind::Http).detail("simulated usage failure"),
                now,
            ),
        }
    }

    fn usage_views(&self) -> Vec<AccountUsageView> {
        self.accounts
            .iter()
            .map(|a| {
                let u = self.usage.get(&a.id).cloned().unwrap_or_default();
                let known = self.ledger.live_of(&a.id).count();
                usage_view(&a.id, Some(a.email.clone()), &u, known)
            })
            .collect()
    }

    fn set_tunnel(
        &mut self,
        id: TunnelId,
        state: TunnelState,
        events: Option<&Events<TunnelEvent>>,
    ) {
        if let Some(t) = self.tunnels.get_mut(&id) {
            t.state = state.clone();
        }
        if let Some(tx) = events {
            let _ = tx.send(TunnelEvent::State { id, state });
        }
    }

    fn close_session_tunnels(&mut self, account: &AccountId, name: &str) {
        let ids: Vec<TunnelId> = self
            .tunnels
            .values()
            .filter(|t| &t.spec.account == account && t.spec.session == name)
            .map(|t| t.id)
            .collect();
        for id in ids {
            self.tunnels.remove(&id);
        }
    }
}

#[derive(Clone)]
pub struct MockBackend {
    cfg: Arc<MockConfig>,
    world: Arc<Mutex<World>>,
    allocations: Arc<AllocationGate>,
    /// Runs connecting Google Drive that wait for the user's consent.
    drive_consents: Arc<drive::Consents>,
}

impl std::fmt::Debug for MockBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MockBackend").finish_non_exhaustive()
    }
}

impl MockBackend {
    pub fn new(cfg: MockConfig) -> MockBackend {
        let now = cfg.clock.now();
        let accounts: Vec<MAccount> = cfg
            .scenario
            .accounts
            .iter()
            .enumerate()
            .map(|(i, a)| MAccount {
                id: AccountId::new(format!("mock{}", i + 1))
                    .unwrap_or_else(|_| AccountId::generate()),
                email: a.email.clone(),
                created_at: now - Duration::from_secs(86_400 * (30 + i as u64)),
                balance: a.balance_cu,
            })
            .collect();
        let mut world = World {
            cli_installed: !cfg.failures.cli_missing,
            active: accounts.first().map(|a| a.id.clone()),
            accounts,
            runtimes: vec![],
            balance_at: now,
            ledger: Ledger::in_memory(),
            usage: BTreeMap::new(),
            tunnels: BTreeMap::new(),
            next_tunnel: 0,
            ssh_busy_left: cfg.failures.ssh_busy_attempts,
            unavailable_left: cfg.failures.unavailable_requests,
            plugins: PluginStore::load(None, None).expect("bundled plugins are valid"),
            secrets: BTreeMap::new(),
            a100_attempt: 0,
            defaults: cfg.defaults.clone(),
            starting: Vec::new(),
            next_id: 0,
            failures: cfg.failures.clone(),
            unadopted_email: None,
            pending_add: None,
            login_live: false,
            update_checks: 0,
            runtime_listings: 0,
            plugin_listings: 0,
            update_installs: 0,
            update_relaunches: 0,
            code_runs: BTreeMap::new(),
        };
        let off = MockFailures {
            cli_missing: cfg.failures.cli_missing,
            ..MockFailures::default()
        };
        world.apply_switches(&off);
        for (i, r) in cfg.scenario.runtimes.iter().enumerate() {
            let Some(account) = world.accounts.get(r.account).map(|a| a.id.clone()) else {
                continue;
            };
            let endpoint = world.endpoint();
            let started = now - Duration::from_secs(600 * (i as u64 + 1));
            let policy = world.defaults.guard_policy();
            let watchdog = match (r.managed, &r.name) {
                (true, Some(_)) => policy.max_runtime.map(|d| WatchdogInfo {
                    deadline: Some(started + d),
                    idle_timeout: policy.idle_timeout,
                    cancelled: false,
                    armed: true,
                }),
                _ => None,
            };
            world.runtimes.push(MRuntime {
                account: account.clone(),
                endpoint: endpoint.clone(),
                name: r.name.clone(),
                accelerator: r.accelerator,
                high_mem: false,
                vram_mib: mock_vram(r.accelerator),
                region: world.region(),
                watchdog_alive: watchdog.is_some(),
                cli_session: r.cli_name.clone().map(|name| CliSession {
                    name,
                    created_at: Some(started),
                }),
            });
            if let (true, Some(name)) = (r.managed, &r.name) {
                let run = r.run.as_ref().and_then(|id| {
                    let plugin = world.plugins.get(id)?;
                    Some(RunRecord {
                        plugin: id.clone(),
                        run_id: format!("{id}-{}", &crate::accounts::nonce()[..8]),
                        started_at: started,
                        endpoints: default_endpoints(&plugin.manifest),
                        provisioned: true,
                        stop_on_failure: true,
                        secrets: false,
                    })
                });
                let _ = world.ledger.upsert(TrackedSession {
                    name: name.clone(),
                    account: account.clone(),
                    endpoint: Some(endpoint),
                    accelerator: r.accelerator,
                    high_mem: false,
                    gpu: mock_gpu(r.accelerator, mock_vram(r.accelerator)),
                    vram_mib: mock_vram(r.accelerator),
                    watchdog,
                    policy,
                    spend: SpendMeter::new(started),
                    stopped: None,
                    measured_rate: None,
                    drive_connected_at: None,
                    run,
                });
            }
        }
        MockBackend {
            cfg: Arc::new(cfg),
            world: Arc::new(Mutex::new(world)),
            allocations: Arc::default(),
            drive_consents: Arc::default(),
        }
    }

    /// How many update checks were made (the simulation never contacts GitHub).
    pub fn update_checks(&self) -> u32 {
        self.w().update_checks
    }

    /// How many times the runtimes were listed for the app (`Backend::runtimes`).
    pub fn runtime_listings(&self) -> u32 {
        self.w().runtime_listings
    }

    /// How many times the plugins were listed for the app (`Backend::plugins`).
    pub fn plugin_listings(&self) -> u32 {
        self.w().plugin_listings
    }

    /// How many simulated updates completed (nothing is ever downloaded or replaced).
    pub fn update_installs(&self) -> u32 {
        self.w().update_installs
    }

    /// How many times the app asked to start an updated version (nothing is started).
    pub fn update_relaunches(&self) -> u32 {
        self.w().update_relaunches
    }

    /// Replaces the failure switches at runtime (UI tests flip them mid-test).
    /// Every switch takes effect immediately: switches read on use apply to
    /// the next call; state switches (`cli_missing`, `unadopted_slot`,
    /// `interrupted_add`, `ssh_busy_attempts`, `a100_vram_sequence`) are
    /// applied when they change.
    pub fn set_failures(&self, failures: MockFailures) {
        let mut w = self.w();
        let old = std::mem::replace(&mut w.failures, failures);
        w.apply_switches(&old);
    }

    /// Adds an unmanaged runtime (as if opened in the browser) to `account`.
    pub fn add_unmanaged_runtime(&self, account: &AccountId, accelerator: Accelerator) -> String {
        let now = self.cfg.clock.now();
        let mut w = self.w();
        w.settle(now);
        let endpoint = w.endpoint();
        let region = w.region();
        w.runtimes.push(MRuntime {
            account: account.clone(),
            endpoint: endpoint.clone(),
            name: None,
            accelerator,
            high_mem: false,
            vram_mib: mock_vram(accelerator),
            region,
            watchdog_alive: false,
            cli_session: None,
        });
        endpoint
    }

    fn w(&self) -> MutexGuard<'_, World> {
        self.world.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now_(&self) -> SystemTime {
        self.cfg.clock.now()
    }

    fn step(&self, cancel: &CancelToken) -> Result<()> {
        self.cfg.clock.sleep(self.cfg.step_delay, cancel)
    }

    /// Simulates connecting the user's Google Drive: the consent page, waiting for the user to
    /// say they allowed access ([`Backend::confirm_drive_access`]), and the folder.
    fn connect_drive(
        &self,
        account: &AccountId,
        session: &str,
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<String> {
        let step = |step| {
            let _ = events.send(PluginRunEvent::Drive {
                account: account.clone(),
                session: session.to_owned(),
                step,
            });
        };
        let record = || {
            let now = self.now_();
            let _ = self.w().ledger.update(account, session, |e| {
                e.drive_connected_at.get_or_insert(now);
            });
        };
        step(DriveStep::Connecting);
        self.step(cancel)?;
        let connected = self
            .w()
            .ledger
            .live(account, session)
            .is_some_and(|e| e.drive_connected_at.is_some());
        if !connected {
            let mut miss = self.w().failures.drive_consent_missed;
            loop {
                let waiting = self.drive_consents.wait(account, session);
                step(DriveStep::Consent {
                    url: MOCK_DRIVE_CONSENT_URL.into(),
                });
                let asked = self.now_();
                while !waiting.confirmed() {
                    if self.now_().duration_since(asked).unwrap_or_default() > drive::CONSENT_WAIT {
                        return Err(drive::not_connected(
                            "nobody said access was allowed in time",
                        ));
                    }
                    self.cfg.clock.sleep(CONSENT_POLL, cancel)?;
                }
                drop(waiting);
                step(DriveStep::Connecting);
                if !miss {
                    // Colab has the consent: the runtime keeps it even if the run ends here.
                    record();
                    self.step(cancel)?;
                    break;
                }
                self.step(cancel)?;
                miss = false;
                step(DriveStep::Missed);
            }
        }
        record();
        step(DriveStep::Connected {
            folder: MOCK_DRIVE_FOLDER.into(),
        });
        Ok(MOCK_DRIVE_FOLDER.into())
    }

    fn ready(&self) -> Result<()> {
        let w = self.w();
        if !w.cli_installed {
            return Err(Error::new(ErrorKind::NotInstalled).with("program", "colab"));
        }
        if w.failures.keyring_unavailable {
            return Err(Error::new(ErrorKind::KeyringUnavailable));
        }
        Ok(())
    }

    fn require_active(&self, account: &AccountId) -> Result<()> {
        self.ready()?;
        if self.w().active.as_ref() != Some(account) {
            return Err(Error::new(ErrorKind::AccountNotActive).with("account", account));
        }
        Ok(())
    }

    fn active(&self) -> Result<AccountId> {
        self.ready()?;
        self.w()
            .active
            .clone()
            .ok_or_else(|| Error::new(ErrorKind::NoActiveAccount))
    }

    fn view(&self) -> AccountsView {
        let w = self.w();
        AccountsView {
            accounts: w.account_views(),
            active: w.active.clone(),
            has_token: w.active.is_some() || w.unadopted_email.is_some(),
            unadopted: w.unadopted_email.is_some(),
            active_email: w
                .active
                .as_ref()
                .and_then(|a| w.email(a))
                .or_else(|| w.unadopted_email.clone()),
            recovered_pending_add: false,
        }
    }

    fn stop_inner(&self, target: &RuntimeRef, reason: StopReason) -> Result<()> {
        // Like the real backend: without an endpoint it cannot tell that the runtime is gone.
        if target.endpoint.is_empty() {
            return Err(
                Error::new(ErrorKind::OrphanSuspected).detail("the session's runtime is not known")
            );
        }
        let now = self.now_();
        let mut w = self.w();
        w.settle(now);
        let before = w.runtimes.len();
        w.runtimes
            .retain(|r| !(r.account == target.account && r.endpoint == target.endpoint));
        if w.runtimes.len() == before {
            return Err(Error::new(ErrorKind::SessionGone).with("endpoint", &target.endpoint));
        }
        let name = target.name.clone().or_else(|| {
            w.ledger
                .live_by_endpoint(&target.account, &target.endpoint)
                .map(|e| e.name.clone())
        });
        if let Some(n) = name {
            w.close_session_tunnels(&target.account, &n);
            let _ = w.ledger.mark_stopped(&target.account, &n, now, reason);
        }
        Ok(())
    }
}

fn catalog() -> Vec<(&'static str, f64)> {
    // (repo, billions of parameters) for synthetic file sizes
    vec![
        ("unsloth/Qwen3-0.6B-GGUF", 0.6),
        ("unsloth/Qwen3-8B-GGUF", 8.2),
        ("bartowski/ScarletKc_ScarletKc-2.0-GGUF", 27.0),
        ("unsloth/gpt-oss-20b-GGUF", 20.9),
        ("bartowski/Llama-3.3-70B-Instruct-GGUF", 70.6),
    ]
}

/// The bundled plugin whose worker's outputs a simulated run reports.
const LLAMA_CPP: &str = "llama-cpp";

fn mock_listing(repo: &str) -> GgufListing {
    let params = catalog()
        .into_iter()
        .find(|(r, _)| *r == repo)
        .map(|(_, p)| p)
        .unwrap_or(7.0);
    let name = repo
        .rsplit('/')
        .next()
        .unwrap_or("model")
        .trim_end_matches("-GGUF");
    let bits = [
        ("BF16", 16.0),
        ("Q8_0", 8.5),
        ("Q6_K", 6.56),
        ("Q5_K_M", 5.69),
        ("Q4_K_M", 4.85),
        ("IQ4_XS", 4.25),
        ("Q3_K_M", 3.91),
    ];
    let files: Vec<GgufFile> = bits
        .iter()
        .map(|(q, b)| GgufFile {
            path: format!("{name}-{q}.gguf"),
            size: (params * 1e9 * b / 8.0) as u64,
        })
        .collect();
    group(&files)
}

impl MockBackend {
    fn move_auto_stop(
        &self,
        target: &RuntimeRef,
        runtime_from_time_left: impl FnOnce(Duration) -> Result<Duration>,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        self.require_active(&target.account)?;
        let name = target
            .name
            .clone()
            .ok_or_else(|| Error::invalid("name", "the session has no local name"))?;
        self.step(cancel)?;
        let gone = || Error::new(ErrorKind::SessionGone).with("session", &name);
        // Like the real backend: the runtime's own state decides between
        // moving the deadline of a running watchdog and starting it again.
        let (alive, tracked, vm_idle, stop_at) = {
            let w = self.w();
            let rt = w.runtime(&target.account, &name).ok_or_else(gone)?;
            let e = w.ledger.live(&target.account, &name).ok_or_else(gone)?;
            (
                rt.watchdog_alive,
                e.policy.clone(),
                e.watchdog.as_ref().and_then(|wd| wd.idle_timeout),
                e.auto_stop_at(),
            )
        };
        let time_left = stop_at
            .and_then(|at| at.duration_since(self.now_()).ok())
            .unwrap_or_default();
        // Before the watchdog or the ledger is touched: a refusal leaves both as they were.
        let runtime = runtime_from_time_left(time_left)?;
        let info = if alive {
            WatchdogInfo {
                deadline: Some(self.now_() + runtime),
                idle_timeout: vm_idle,
                cancelled: false,
                armed: true,
            }
        } else {
            let policy = crate::watchdog::restart_policy(Some(&tracked), vm_idle, runtime);
            let ops = MockOps {
                m: self,
                account: target.account.clone(),
                restart: true,
            };
            match provision::start_watchdog(&ops, &name, &policy) {
                Ok(Some(info)) if info.armed => info,
                _ => crate::watchdog::start_failed(&policy),
            }
        };
        let now = self.now_();
        let found = self.w().ledger.update(&target.account, &name, |e| {
            let elapsed = now.duration_since(e.spend.started_at).unwrap_or_default();
            e.policy.max_runtime = Some(elapsed + runtime);
            e.watchdog = Some(info.clone());
        })?;
        if !found {
            return Err(gone());
        }
        Ok(Extension {
            runtime,
            watchdog: info,
            set_at: now,
        })
    }
}

/// The folder the simulation says holds the app (named when it "cannot write" there).
pub fn mock_app_folder() -> &'static str {
    match crate::host::Platform::current() {
        Some(crate::host::Platform::Windows) => r"C:\Program Files\Colab Playground",
        Some(crate::host::Platform::MacOs) => "/Applications",
        _ => "/opt/colab-playground",
    }
}

/// The simulated download: its size and the steps it takes (long enough to watch).
const MOCK_UPDATE_SIZE: u64 = 31_457_280;
const MOCK_UPDATE_STEPS: u64 = 16;

/// A plugin's endpoints on the ports its inputs default to.
fn default_endpoints(manifest: &Manifest) -> Vec<crate::plugins::ResolvedEndpoint> {
    let values = manifest
        .inputs
        .iter()
        .filter_map(|i| i.default.clone().map(|d| (i.id.clone(), d)))
        .collect();
    resolve_endpoints(manifest, &values).unwrap_or_default()
}

#[cfg(test)]
mod tests;
