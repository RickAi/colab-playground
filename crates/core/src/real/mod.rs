//! The real backend: composes host, CLI, helper, provisioning, guard,
//! tunnels and plugins.
//!
//! Locking model: one *credential slot lock*. CLI operations (`sessions`,
//! `new`, `exec`, `stop`, tunnels) depend on which account is in the CLI's
//! single credential slot, so they take it shared and check that their
//! account is the active one (`AccountNotActive` otherwise). Switching,
//! adopting and adding accounts take it exclusively. Helper operations that
//! use saved (vault) credentials — usage, listing and releasing runtimes of any
//! account — need no lock.

mod backend;
mod login;
mod provisioning;
mod runs;
mod slot;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use crate::accounts::{Account, AccountId, AccountStore, AccountsView, Helper, RemoteAssignment};
use crate::allocations::AllocationGate;
use crate::backend::*;
use crate::cli::{Cli, StopOutcome};
use crate::clock::{CancelToken, Clock};
use crate::defaults::Defaults;
use crate::drive;
use crate::error::{Error, ErrorKind, Result};
use crate::host::{Host, HostKeepalive, ScriptRequest, Toolchain, tail};
use crate::hostfs::HostFs;
use crate::http::HttpClient;
use crate::outside;
use crate::paths::{DataLayout, HostPath};
use crate::plugins::{PluginStore, clear_staging};
use crate::provision;
use crate::sessions::{Ledger, StopReason, TrackedSession};
use crate::tunnel::TunnelManager;
use crate::usage::{AccountUsage, RateReading};
use crate::watchdog;

use provisioning::RealOps;
use slot::{ReadGuard, SlotLock, slot_read};

#[derive(Clone)]
pub struct RealConfig {
    pub host: Host,
    /// `colab` and its interpreter. `None`: discovered on first use (real
    /// app only; tests always pass explicit paths).
    pub toolchain: Option<Toolchain>,
    /// App-side data directory.
    pub local_dir: PathBuf,
    /// Host-side data directory. `None`: `${XDG_DATA_HOME:-~/.local/share}/colab-playground`
    /// on the host, resolved on first use.
    pub host_dir: Option<HostPath>,
    /// Environment added to every host script (tests isolate `HOME` here).
    pub base_env: Vec<(String, String)>,
    pub clock: Arc<dyn Clock>,
    /// HTTP client for Hugging Face.
    pub http: Arc<dyn HttpClient>,
    pub defaults: Defaults,
    pub run_poll_interval: Duration,
}

impl RealConfig {
    /// A configuration for the real app: `Host::detect()`, the OS data
    /// directory, lazy toolchain discovery.
    pub fn for_app(defaults: Defaults) -> Result<RealConfig> {
        let local_dir = crate::paths::default_local_data_dir()
            .ok_or_else(|| Error::new(ErrorKind::Io).detail("no data directory"))?;
        Ok(RealConfig {
            host: Host::detect(),
            toolchain: None,
            local_dir,
            host_dir: None,
            base_env: Vec::new(),
            clock: Arc::new(crate::clock::SystemClock),
            http: crate::http::default_client(),
            defaults,
            run_poll_interval: Duration::from_secs(10),
        })
    }
}

struct State {
    accounts: AccountStore,
    ledger: Ledger,
    plugins: PluginStore,
    usage: BTreeMap<AccountId, AccountUsage>,
    /// Listed runtimes this app did not start, looked up in the Colab CLI's own records.
    outside: outside::Lookups,
    defaults: Defaults,
    active: Option<AccountId>,
    active_known: bool,
    /// Names of the starts under way, which hold a place under the session limit and a name the
    /// CLI records only once it has the runtime.
    starting: Vec<String>,
    toolchain: Option<Toolchain>,
    helper: Option<(String, Helper)>,
    host_dir: Option<HostPath>,
}

struct Inner {
    cfg: RealConfig,
    slot: Arc<SlotLock>,
    allocations: AllocationGate,
    state: Mutex<State>,
    tunnels: TunnelManager,
    login_active: AtomicBool,
    /// Keeps WSL up between commands, so its keyring stays unlocked (see [`HostKeepalive`]).
    keepalive: HostKeepalive,
    /// Runs connecting Google Drive that wait for the user's consent.
    drive_consents: drive::Consents,
}

#[derive(Clone)]
pub struct RealBackend {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for RealBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RealBackend")
            .field("host", &self.inner.cfg.host)
            .finish()
    }
}

const HOST_DATA_DIR: &str =
    r#"printf '__CPG_DIR__ %s\n' "${XDG_DATA_HOME:-$HOME/.local/share}/colab-playground""#;
const COPY_DEFAULT_STATE: &str = r#"src="$HOME/.config/colab-cli/sessions.json"
[ -f "$src" ] || exit 0
[ -f "$1" ] && exit 0
umask 077
mkdir -p -- "$(dirname -- "$1")" && cp -- "$src" "$1""#;
const SLOT_TIMEOUT: Duration = Duration::from_secs(5);

impl RealBackend {
    /// Loads app-side files and removes what an earlier run left in the plugin staging
    /// directory; spawns nothing.
    pub fn new(cfg: RealConfig) -> Result<RealBackend> {
        std::fs::create_dir_all(&cfg.local_dir)?;
        let probe_layout = DataLayout::new(cfg.local_dir.clone(), HostPath::new("/"));
        clear_staging(&probe_layout.staging_dir());
        let state = State {
            accounts: AccountStore::load(&probe_layout.accounts_json())?,
            ledger: Ledger::load(&probe_layout.ledger_json())?,
            plugins: PluginStore::load(
                Some(&probe_layout.plugins_dir()),
                Some(&probe_layout.plugins_json()),
            )?,
            usage: BTreeMap::new(),
            outside: outside::Lookups::default(),
            defaults: cfg.defaults.clone(),
            active: None,
            active_known: false,
            starting: Vec::new(),
            toolchain: cfg.toolchain.clone(),
            helper: None,
            host_dir: cfg.host_dir.clone(),
        };
        Ok(RealBackend {
            inner: Arc::new(Inner {
                keepalive: HostKeepalive::new(cfg.host.clone()),
                cfg,
                slot: Arc::new(SlotLock::default()),
                allocations: AllocationGate::default(),
                state: Mutex::new(state),
                tunnels: TunnelManager::new(),
                login_active: AtomicBool::new(false),
                drive_consents: drive::Consents::default(),
            }),
        })
    }
}

impl Inner {
    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn now(&self) -> SystemTime {
        self.cfg.clock.now()
    }

    fn fs(&self) -> HostFs<'_> {
        HostFs::new(&self.cfg.host, &self.cfg.base_env)
    }

    fn toolchain(&self) -> Result<Toolchain> {
        if let Some(t) = self.st().toolchain.clone() {
            if !t.needs_resolution() {
                return Ok(t);
            }
            // Only the colab path was given: derive the interpreter.
            let resolved = t.resolve(&self.cfg.host, &self.cfg.base_env, &CancelToken::new())?;
            self.st().toolchain = Some(resolved.clone());
            return Ok(resolved);
        }
        let report = self.cfg.host.probe();
        match report.toolchain() {
            Some(t) => {
                self.st().toolchain = Some(t.clone());
                Ok(t)
            }
            None if self.cfg.host != Host::Local
                && (!report.wsl_installed || report.wsl_distros.is_empty()) =>
            {
                Err(Error::new(ErrorKind::WslUnavailable))
            }
            None => Err(Error::new(ErrorKind::NotInstalled).with("program", "colab")),
        }
    }

    fn layout(&self, cancel: &CancelToken) -> Result<DataLayout> {
        if let Some(h) = self.st().host_dir.clone() {
            return Ok(DataLayout::new(self.cfg.local_dir.clone(), h));
        }
        let mut req = ScriptRequest::new(HOST_DATA_DIR)
            .login_shell()
            .timeout(Duration::from_secs(60));
        req.env = self.cfg.base_env.clone();
        let out = self.cfg.host.run_quiet(req, cancel)?;
        let dir = out
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("__CPG_DIR__ "))
            .map(|d| HostPath::new(d.trim()))
            .ok_or_else(|| Error::new(ErrorKind::Other).detail(tail(&out.stderr, 300)))?;
        self.st().host_dir = Some(dir.clone());
        Ok(DataLayout::new(self.cfg.local_dir.clone(), dir))
    }

    fn local_layout(&self) -> DataLayout {
        DataLayout::new(self.cfg.local_dir.clone(), HostPath::new("/"))
    }

    // Both read the keyring, so both keep the host up first.
    fn cli(&self) -> Result<Cli> {
        let colab = self.toolchain()?.colab;
        self.keepalive.ensure();
        Ok(Cli::new(
            self.cfg.host.clone(),
            colab,
            self.cfg.base_env.clone(),
        ))
    }

    fn helper(&self) -> Result<Helper> {
        let python = self.toolchain()?.helper_python;
        self.keepalive.ensure();
        let mut st = self.st();
        if let Some((cached_python, helper)) = &st.helper
            && cached_python == &python
        {
            return Ok(helper.clone());
        }
        let helper = Helper::new(
            self.cfg.host.clone(),
            python.clone(),
            self.cfg.base_env.clone(),
        );
        st.helper = Some((python, helper.clone()));
        Ok(helper)
    }

    fn known(&self) -> Vec<AccountId> {
        self.st().accounts.ids()
    }

    /// The active account, asking the helper once if unknown.
    fn active(&self, cancel: &CancelToken) -> Result<Option<AccountId>> {
        if self.st().active_known {
            return Ok(self.st().active.clone());
        }
        let status = self.helper()?.status(&self.known(), cancel)?;
        let mut st = self.st();
        st.active = status.matches;
        st.active_known = true;
        Ok(st.active.clone())
    }

    /// Takes the slot shared and checks that `account` is active.
    fn cli_for(
        &self,
        account: &AccountId,
        cancel: &CancelToken,
    ) -> Result<(ReadGuard, Cli, HostPath)> {
        let guard = slot_read(&self.slot, SLOT_TIMEOUT)?;
        match self.active(cancel)? {
            Some(a) if &a == account => {}
            Some(_) | None => {
                return Err(Error::new(ErrorKind::AccountNotActive).with("account", account));
            }
        }
        let state = self.layout(cancel)?.account_state(account);
        Ok((guard, self.cli()?, state))
    }

    fn active_cli(&self, cancel: &CancelToken) -> Result<(ReadGuard, Cli, HostPath, AccountId)> {
        let account = self.active(cancel)?.ok_or_else(|| {
            let has_token = self
                .helper()
                .and_then(|h| h.status(&[], cancel))
                .map(|s| s.has_token)
                .unwrap_or(false);
            Error::new(if has_token {
                ErrorKind::ActiveAccountNotAdopted
            } else {
                ErrorKind::NoActiveAccount
            })
        })?;
        let (g, cli, state) = self.cli_for(&account, cancel)?;
        Ok((g, cli, state, account))
    }

    fn live_names(&self, account: &AccountId) -> BTreeSet<String> {
        self.st()
            .ledger
            .live_of(account)
            .map(|e| e.name.clone())
            .collect()
    }

    fn accounts_view(&self, cancel: &CancelToken, recover: bool) -> Result<AccountsView> {
        let helper = self.helper()?;
        let known = self.known();
        let mut status = helper.status(&known, cancel)?;
        let mut recovered = false;
        if recover && status.pending_add && !self.login_active.load(Ordering::SeqCst) {
            recovered = helper.rollback_add(cancel)?;
            status = helper.status(&known, cancel)?;
        }
        let now = self.now();
        let mut st = self.st();
        st.active = status.matches.clone();
        st.active_known = true;
        if let (Some(id), Some(email)) = (&status.matches, &status.email)
            && let Some(mut a) = st.accounts.get(id).cloned()
            && a.email.as_deref() != Some(email.as_str())
        {
            a.email = Some(email.clone());
            a.updated_at = now;
            st.accounts.upsert(a)?;
        }
        Ok(AccountsView {
            accounts: st.accounts.all().to_vec(),
            active: status.matches.clone(),
            has_token: status.has_token,
            unadopted: status.has_token && status.matches.is_none(),
            active_email: status.email,
            recovered_pending_add: recovered,
        })
    }

    /// Saves the slot's credential as an account (exclusive slot must be held).
    fn adopt_locked(&self, cancel: &CancelToken) -> Result<Account> {
        let helper = self.helper()?;
        let known = self.known();
        let status = helper.status(&known, cancel)?;
        if !status.has_token {
            return Err(Error::new(ErrorKind::AuthRequired));
        }
        if let Some(id) = status.matches {
            self.st().active = Some(id.clone());
            return self
                .st()
                .accounts
                .get(&id)
                .cloned()
                .ok_or_else(|| Error::new(ErrorKind::AccountNotFound));
        }
        let existing = status
            .email
            .as_deref()
            .and_then(|e| self.st().accounts.by_email(e).cloned());
        let id = existing
            .as_ref()
            .map(|a| a.id.clone())
            .unwrap_or_else(AccountId::generate);
        let email = helper.adopt(&id, cancel)?;
        if existing.is_none() {
            let layout = self.layout(cancel)?;
            let mut req =
                ScriptRequest::new(COPY_DEFAULT_STATE).arg(layout.account_state(&id).as_str());
            req.env = self.cfg.base_env.clone();
            let _ = self
                .cfg
                .host
                .run_quiet(req.timeout(Duration::from_secs(60)), cancel);
        }
        let now = self.now();
        let account = Account {
            id: id.clone(),
            email: email.or(status.email),
            created_at: existing.as_ref().map(|a| a.created_at).unwrap_or(now),
            updated_at: now,
            usage: existing.and_then(|a| a.usage),
        };
        let mut st = self.st();
        st.accounts.upsert(account.clone())?;
        st.active = Some(id);
        st.active_known = true;
        Ok(account)
    }

    fn ops<'a>(
        &'a self,
        cli: &'a Cli,
        account: &AccountId,
        state: &HostPath,
        scratch: HostPath,
    ) -> RealOps<'a> {
        RealOps {
            inner: self,
            cli,
            account: account.clone(),
            state: state.clone(),
            scratch,
        }
    }

    fn mark_stopped(&self, account: &AccountId, name: &str, reason: StopReason) {
        let now = self.now();
        let _ = self.st().ledger.mark_stopped(account, name, now, reason);
    }

    /// Names recorded in an account's state file, by endpoint.
    fn state_names(
        &self,
        account: &AccountId,
        cancel: &CancelToken,
    ) -> Option<BTreeMap<String, String>> {
        let layout = self.layout(cancel).ok()?;
        let text = self
            .fs()
            .read(&layout.account_state(account), cancel)
            .ok()
            .flatten()?;
        let map: serde_json::Map<String, serde_json::Value> = serde_json::from_str(&text).ok()?;
        Some(
            map.into_iter()
                .filter_map(|(name, rec)| {
                    rec.get("endpoint")
                        .and_then(|e| e.as_str())
                        .map(|e| (e.to_owned(), name))
                })
                .collect(),
        )
    }

    /// Looks up in the Colab CLI's own records the listed runtimes this app did not start
    /// (`outside`, every listed account's), those due for it. Runs without the state lock, as
    /// it waits for the helper, and a failure only leaves them to the next lookup: the listing
    /// stands without what it would add. A cancel is passed on.
    fn look_up_cli_sessions(
        &self,
        outside: &[(AccountId, Vec<String>)],
        cancel: &CancelToken,
    ) -> Result<()> {
        let now = self.now();
        let due: Vec<(&AccountId, Vec<String>)> = {
            let mut st = self.st();
            outside
                .iter()
                .map(|(account, endpoints)| (account, st.outside.due(account, endpoints, now)))
                .collect()
        };
        let asked: Vec<String> = due.iter().flat_map(|(_, e)| e.iter().cloned()).collect();
        if asked.is_empty() {
            return Ok(());
        }
        let found = match self.helper().and_then(|h| h.cli_sessions(&asked, cancel)) {
            Ok(found) => found,
            Err(e) if e.is(ErrorKind::Cancelled) => return Err(e),
            Err(_) => BTreeMap::new(),
        };
        // Read after the lookup: a start the CLI wrote while it ran is not in the future.
        let now = self.now();
        let mut st = self.st();
        for (account, endpoints) in &due {
            st.outside.record(account, endpoints, &found, now);
        }
        Ok(())
    }

    fn reconciliation_sample(&self) -> BTreeMap<AccountId, Vec<TrackedSession>> {
        let mut sample: BTreeMap<AccountId, Vec<TrackedSession>> = BTreeMap::new();
        for entry in self.st().ledger.all_live() {
            sample
                .entry(entry.account.clone())
                .or_default()
                .push(entry.clone());
        }
        sample
    }

    fn reconcile(
        &self,
        account: &AccountId,
        list: &[RemoteAssignment],
        names: Option<&BTreeMap<String, String>>,
        sample: &BTreeMap<AccountId, Vec<TrackedSession>>,
    ) -> Vec<RuntimeRef> {
        let listed: Vec<&str> = list.iter().map(|a| a.endpoint.as_str()).collect();
        let names: Vec<(&str, &str)> = names
            .into_iter()
            .flatten()
            .map(|(endpoint, name)| (endpoint.as_str(), name.as_str()))
            .collect();
        let sampled = |e: &TrackedSession| {
            sample.get(account).is_some_and(|entries| {
                entries.iter().any(|sampled| {
                    sampled.name == e.name
                        && sampled.started_at() == e.started_at()
                        && sampled.endpoint == e.endpoint
                })
            })
        };
        self.st()
            .ledger
            .reconcile(account, sampled, &listed, &names, self.now())
            .vanished
            .into_iter()
            .map(|(name, endpoint)| RuntimeRef {
                account: account.clone(),
                endpoint,
                name: Some(name),
            })
            .collect()
    }

    fn reconcile_accounts(
        &self,
        ids: &[AccountId],
        cancel: &CancelToken,
    ) -> (BTreeSet<AccountId>, Vec<RuntimeRef>) {
        let mut verified = BTreeSet::new();
        let mut vanished = Vec::new();
        let sample = self.reconciliation_sample();
        let to_reconcile: Vec<AccountId> = ids
            .iter()
            .filter(|id| sample.contains_key(*id))
            .cloned()
            .collect();
        if to_reconcile.is_empty() {
            return (verified, vanished);
        }
        if let Ok(helper) = self.helper()
            && let Ok(listed) = helper.assignments(&to_reconcile, cancel)
        {
            for (account, result) in listed {
                if let Ok(list) = result {
                    let needs_names = !list.is_empty()
                        && sample
                            .get(&account)
                            .is_some_and(|entries| entries.iter().any(|e| e.endpoint.is_none()));
                    let names = if needs_names {
                        self.state_names(&account, cancel)
                    } else {
                        None
                    };
                    vanished.extend(self.reconcile(&account, &list, names.as_ref(), &sample));
                    if !self
                        .st()
                        .ledger
                        .live_of(&account)
                        .any(|e| e.endpoint.is_none())
                    {
                        verified.insert(account);
                    }
                }
            }
        }
        (verified, vanished)
    }

    fn stop(&self, target: &RuntimeRef, opts: &StopOptions, cancel: &CancelToken) -> Result<()> {
        let nc = CancelToken::new();
        let name = target.name.clone().or_else(|| {
            self.st()
                .ledger
                .live_by_endpoint(&target.account, &target.endpoint)
                .map(|e| e.name.clone())
        });
        let _closed = name
            .as_ref()
            .map(|n| self.tunnels.close_for_stop(&target.account, n));
        let mut stopped_by_cli = false;
        if let Some(n) = &name
            && let Ok((_g, cli, state)) = self.cli_for(&target.account, cancel)
            && let Ok(StopOutcome::Terminated) = cli.stop(&state, n, &nc)
        {
            stopped_by_cli = true;
        }
        // The CLI did not end it and there is no endpoint to release, so its runtime may still
        // be billing; the session stays live until reconciliation can tell that it has ended.
        if !stopped_by_cli && target.endpoint.is_empty() {
            return Err(
                Error::new(ErrorKind::OrphanSuspected).detail("the session's runtime is not known")
            );
        }
        let helper = self.helper()?;
        if !stopped_by_cli {
            match helper.unassign(&target.account, &target.endpoint, &nc) {
                Ok(()) => {}
                Err(e) if e.kind == ErrorKind::SessionGone => {}
                Err(e) => return Err(e),
            }
        }
        // Verify: the endpoint must be gone from the server's list.
        let listed = helper.assignments(std::slice::from_ref(&target.account), &nc)?;
        let still = listed
            .into_iter()
            .find(|(a, _)| a == &target.account)
            .map(|(_, r)| r.map(|list| list.iter().any(|x| x.endpoint == target.endpoint)));
        match still {
            Some(Ok(false)) => {}
            Some(Ok(true)) => {
                return Err(
                    Error::new(ErrorKind::OrphanSuspected).with("endpoint", &target.endpoint)
                );
            }
            Some(Err(e)) => {
                return Err(Error::new(ErrorKind::OrphanSuspected)
                    .with("endpoint", &target.endpoint)
                    .detail(e.to_string()));
            }
            None => {
                return Err(
                    Error::new(ErrorKind::OrphanSuspected).with("endpoint", &target.endpoint)
                );
            }
        }
        if let Some(n) = &name {
            self.mark_stopped(&target.account, n, opts.reason.clone());
        }
        Ok(())
    }

    /// A measured rate is left unsaved: the caller's round ends with
    /// [`Ledger::save_changes`].
    fn record_usage(
        &self,
        results: Vec<(AccountId, Result<crate::usage::Usage>)>,
        verified: &BTreeSet<AccountId>,
    ) {
        let now = self.now();
        for (id, res) in results {
            let live = self.live_names(&id);
            let mut st = self.st();
            let entry = st.usage.entry(id.clone()).or_default();
            match res {
                Ok(u) => {
                    entry.record_success(u, now, &live, verified.contains(&id));
                    let snap = entry.snapshot;
                    if let Some(s) = snap {
                        let _ = st.accounts.set_usage(&id, s);
                    }
                    if verified.contains(&id)
                        && let Some(name) = u.sole_session(&live)
                    {
                        let reading = RateReading {
                            cu_per_hour: u.rate_cu_per_hour,
                            at: now,
                        };
                        st.ledger
                            .change(&id, name, |e| e.measured_rate = Some(reading));
                    }
                }
                Err(e) => entry.record_failure(e, now),
            }
        }
    }

    fn usage_views(&self) -> Vec<AccountUsageView> {
        let st = self.st();
        st.accounts
            .all()
            .iter()
            .map(|a| {
                let usage = st.usage.get(&a.id).cloned().unwrap_or_default();
                let known = st.ledger.live_of(&a.id).count();
                usage_view(&a.id, a.email.clone(), &usage, known)
            })
            .collect()
    }
}

impl RealBackend {
    fn move_auto_stop(
        &self,
        target: &RuntimeRef,
        runtime_from_time_left: impl FnOnce(Duration) -> Result<Duration>,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        let name = target
            .name
            .clone()
            .ok_or_else(|| Error::invalid("name", "the session has no local name"))?;
        let (_g, cli, state) = self.inner.cli_for(&target.account, cancel)?;
        // The VM decides: a running watchdog only gets the new deadline; one
        // that is not running (cancelled, exited, never started) is started
        // the way provisioning starts it.
        let v = cli.exec_json(&state, &name, &[], &watchdog::status_snippet(), 60, cancel)?;
        let mut reply = watchdog::parse_reply(&v, self.inner.now())?;
        // The stop as the listing shows it, with the watchdog's own answer in
        // place of the one last recorded.
        let stop_at = match self.inner.st().ledger.live(&target.account, &name) {
            Some(e) => TrackedSession {
                watchdog: Some(reply.info.clone()),
                ..e.clone()
            }
            .auto_stop_at(),
            None => reply.info.enforced_deadline(),
        };
        let time_left = stop_at
            .and_then(|at| at.duration_since(self.inner.now()).ok())
            .unwrap_or_default();
        // Before anything is sent to the runtime or recorded: a refusal leaves the deadline on
        // the runtime, the watchdog and the ledger as they were.
        let runtime = runtime_from_time_left(time_left)?;
        if reply.info.armed {
            let env = vec![(
                watchdog::ENV_DEADLINE.to_owned(),
                runtime.as_secs().to_string(),
            )];
            let v = cli.exec_json(&state, &name, &env, &watchdog::extend_snippet(), 60, cancel)?;
            reply = watchdog::parse_reply(&v, self.inner.now())?;
        }
        let info = if reply.info.armed {
            reply.info
        } else {
            let tracked = self
                .inner
                .st()
                .ledger
                .live(&target.account, &name)
                .map(|e| e.policy.clone());
            let policy =
                watchdog::restart_policy(tracked.as_ref(), reply.info.idle_timeout, runtime);
            let started = self.inner.layout(cancel).and_then(|layout| {
                let ops = self
                    .inner
                    .ops(&cli, &target.account, &state, layout.host_scratch());
                provision::start_watchdog(&ops, &name, &policy)
            });
            match started {
                Ok(Some(info)) if info.armed => info,
                _ => watchdog::start_failed(&policy),
            }
        };
        let now = self.inner.now();
        let _ = self.inner.st().ledger.update(&target.account, &name, |e| {
            e.watchdog = Some(info.clone());
            let elapsed = now.duration_since(e.spend.started_at).unwrap_or_default();
            e.policy.max_runtime = Some(elapsed + runtime);
        });
        Ok(Extension {
            runtime,
            watchdog: info,
            set_at: now,
        })
    }

    fn hf_token(&self, cancel: &CancelToken) -> Option<String> {
        self.inner
            .helper()
            .ok()?
            .secret_get("hf_token", cancel)
            .ok()
            .flatten()
    }
}

#[cfg(test)]
mod reconciliation_tests;
