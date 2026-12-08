//! [`Backend`] on the simulated world.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::accounts::{Account, AccountId, AccountsView};
use crate::allocations::starting_limit;
use crate::backend::*;
use crate::clock::CancelToken;
use crate::defaults::Defaults;
use crate::error::{Error, ErrorKind, Result};
use crate::guard::{Decision, SpendMeter, evaluate};
use crate::hf::HfModel;
use crate::host::{Host, Line, ProbeReport, Stream};
use crate::plugins::{
    Capability, PluginInfo, PluginList, PluginOrigin, PluginPreview, discard_preview,
    resolve_endpoints, resolve_inputs,
};
use crate::provision::{self, ProvisionEvent, ProvisionOutcome, ProvisionSpec};
use crate::quant::GgufListing;
use crate::sessions::{HardwareRate, RunRecord, StopReason, TrackedSession};
use crate::tunnel::{TunnelEvent, TunnelId, TunnelInfo, TunnelSpec, TunnelState};
use crate::updater::{Installed, SelfUpdate, Unsupported, UpdateProgress};
use crate::usage::poll_due;

use super::provisioning::MockOps;
use super::{
    MCodeRun, MOCK_CODE_RUN, MOCK_UPDATE_SIZE, MOCK_UPDATE_STEPS, MockBackend, catalog,
    mock_app_folder, mock_listing,
};

impl Backend for MockBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Mock
    }

    fn defaults(&self) -> Defaults {
        self.w().defaults.clone()
    }

    fn set_defaults(&self, defaults: Defaults) {
        self.w().defaults = defaults;
    }

    fn now(&self) -> SystemTime {
        self.now_()
    }

    fn probe(&self, cancel: &CancelToken) -> Result<ProbeReport> {
        self.step(cancel)?;
        let w = self.w();
        let colab = w
            .cli_installed
            .then(|| "/home/demo/.local/bin/colab".to_owned());
        let wsl = matches!(Host::detect(), Host::Wsl { .. });
        Ok(ProbeReport {
            wsl_installed: wsl,
            wsl_distros: if wsl { vec!["Ubuntu".into()] } else { vec![] },
            bash: Some("/usr/bin/bash".into()),
            ssh: Some("/usr/bin/ssh".into()),
            ssh_keygen: Some("/usr/bin/ssh-keygen".into()),
            git: Some("/usr/bin/git".into()),
            uv: Some("/home/demo/.local/bin/uv".into()),
            python3: Some("/usr/bin/python3".into()),
            colab_version: colab.as_ref().map(|_| {
                if w.failures.cli_outdated {
                    "0.8.0"
                } else {
                    "0.8.1"
                }
                .to_owned()
            }),
            helper_python: colab
                .as_ref()
                .map(|_| "/home/demo/.local/share/uv/tools/google-colab-cli/bin/python".to_owned()),
            keyring_ok: colab.is_some() && !w.failures.keyring_unavailable,
            ssh_key_present: true,
            home: Some("/home/demo".into()),
            colab,
            errors: vec![],
        })
    }

    fn install_cli(
        &self,
        method: InstallMethod,
        log: Events<Line>,
        cancel: &CancelToken,
    ) -> Result<()> {
        let lines = [
            format!(
                "$ {}",
                match method {
                    InstallMethod::Uv => "uv tool install --upgrade google-colab-cli",
                    InstallMethod::InstallUvThenCli =>
                        "curl -LsSf https://astral.sh/uv/install.sh | sh",
                    InstallMethod::PipUser => {
                        "python3 -m pip install --user --upgrade google-colab-cli"
                    }
                }
            ),
            "Resolved 42 packages in 1.2s".into(),
            "Prepared 42 packages in 3.4s".into(),
            "Installed 42 packages in 0.8s".into(),
        ];
        for l in lines {
            self.step(cancel)?;
            let _ = log.send(Line {
                stream: Stream::Stdout,
                text: l,
            });
        }
        if self.w().failures.install_fails {
            let _ = log.send(Line {
                stream: Stream::Stderr,
                text: "error: failed to download google-colab-cli".into(),
            });
            return Err(Error::new(ErrorKind::InstallFailed).with("exit_code", 2));
        }
        let _ = log.send(Line {
            stream: Stream::Stdout,
            text: "Installed 1 executable: colab".into(),
        });
        if self.w().failures.install_off_path {
            let _ = log.send(Line {
                stream: Stream::Stderr,
                text: "warning: `/home/demo/tools/bin` is not on your PATH.".into(),
            });
            return Ok(());
        }
        let mut w = self.w();
        w.cli_installed = true;
        w.failures.cli_missing = false;
        w.failures.cli_outdated = false;
        Ok(())
    }

    fn accounts(&self, cancel: &CancelToken) -> Result<AccountsView> {
        self.ready()?;
        self.step(cancel)?;
        // Like the real backend: an interrupted add (no live flow) is rolled back.
        let recovered = {
            let mut w = self.w();
            !w.login_live && w.rollback_add()
        };
        let mut view = self.view();
        view.recovered_pending_add = recovered;
        Ok(view)
    }

    fn adopt_active_account(&self, _: &CancelToken) -> Result<Account> {
        self.ready()?;
        let now = self.now_();
        let mut w = self.w();
        w.adopt_unadopted(now);
        let id = w
            .active
            .clone()
            .ok_or_else(|| Error::new(ErrorKind::AuthRequired))?;
        w.account_views()
            .into_iter()
            .find(|a| a.id == id)
            .ok_or_else(|| Error::new(ErrorKind::AccountNotFound))
    }

    fn begin_add_account(&self, cancel: &CancelToken) -> Result<Box<dyn LoginFlow>> {
        self.begin_login(cancel)
    }

    fn switch_impact(&self, to: &AccountId) -> Result<SwitchImpact> {
        let w = self.w();
        if !w.accounts.iter().any(|a| &a.id == to) {
            return Err(Error::new(ErrorKind::AccountNotFound).with("account", to));
        }
        let from = w.active.clone();
        let switching = from.as_ref() != Some(to);
        let unmanaged_left_running = match (&from, switching) {
            (Some(f), true) if w.listing_fails_for(f) => None,
            (Some(f), true) => Some(w.unmanaged_on(f)),
            _ => Some(vec![]),
        };
        Ok(SwitchImpact {
            from: from.clone(),
            to: to.clone(),
            tunnels_closing: if switching {
                w.tunnels.values().cloned().collect()
            } else {
                vec![]
            },
            sessions_left_running: from
                .as_ref()
                .filter(|_| switching)
                .map(|from| w.ledger.live_of(from).cloned().collect())
                .unwrap_or_default(),
            unmanaged_left_running,
        })
    }

    fn switch_account(&self, to: &AccountId, cancel: &CancelToken) -> Result<AccountsView> {
        self.ready()?;
        if !self.w().accounts.iter().any(|a| &a.id == to) {
            return Err(Error::new(ErrorKind::AccountNotFound).with("account", to));
        }
        self.step(cancel)?;
        let mut w = self.w();
        if w.active.as_ref() != Some(to) {
            w.tunnels.clear();
            w.active = Some(to.clone());
        }
        drop(w);
        Ok(self.view())
    }

    fn remove_account(&self, id: &AccountId, _: &CancelToken) -> Result<()> {
        self.ready()?;
        let mut w = self.w();
        if w.active.as_ref() == Some(id) {
            return Err(Error::invalid(
                "account",
                "switch to another account before removing this one",
            ));
        }
        if !w.live_names(id).is_empty() {
            return Err(Error::invalid("account", "stop its sessions first")
                .next(crate::error::NextStep::StopASession));
        }
        w.accounts.retain(|a| &a.id != id);
        w.usage.remove(id);
        Ok(())
    }

    fn refresh_usage(
        &self,
        accounts: &[AccountId],
        cancel: &CancelToken,
    ) -> Result<Vec<AccountUsageView>> {
        self.ready()?;
        self.step(cancel)?;
        let now = self.now_();
        let mut w = self.w();
        w.settle(now);
        let ids: Vec<AccountId> = if accounts.is_empty() {
            w.accounts.iter().map(|a| a.id.clone()).collect()
        } else {
            accounts.to_vec()
        };
        for id in ids {
            let (verified, _) = w.reconcile(&id, now);
            w.record_usage(&id, now, verified);
        }
        Ok(w.usage_views())
    }

    fn usage(&self) -> Vec<AccountUsageView> {
        self.w().usage_views()
    }

    fn measured_rates(&self) -> Vec<HardwareRate> {
        self.w().ledger.measured_rates()
    }

    fn usage_poll_due(&self) -> bool {
        let now = self.now_();
        let w = self.w();
        w.accounts.iter().any(|a| {
            let has = w.runtimes.iter().any(|r| r.account == a.id);
            poll_due(
                w.usage.get(&a.id).and_then(|u| u.last_attempt),
                now,
                has,
                &w.defaults,
            )
        })
    }

    fn runtimes(&self, cancel: &CancelToken) -> Result<RuntimesView> {
        self.ready()?;
        self.step(cancel)?;
        let now = self.now_();
        let mut w = self.w();
        w.runtime_listings += 1;
        if w.failures.runtimes_listing_fails {
            return Err(Error::new(ErrorKind::Http).detail("simulated runtime listing failure"));
        }
        w.settle(now);
        let mut view = RuntimesView::default();
        let ids: Vec<_> = w.accounts.iter().map(|a| a.id.clone()).collect();
        for id in ids {
            w.reconcile(&id, now);
        }
        for account in &w.accounts {
            if w.failures.unlisted_accounts.contains(&account.email) {
                view.errors.push(AccountError {
                    account: account.id.clone(),
                    error: Error::new(ErrorKind::Http).detail("simulated account listing failure"),
                });
            }
        }
        for r in &w.runtimes {
            if view.errors.iter().any(|failed| failed.account == r.account) {
                continue;
            }
            let tracked = r
                .name
                .as_ref()
                .and_then(|n| w.ledger.live(&r.account, n).cloned());
            let rate = r.name.as_ref().and_then(|n| {
                w.usage
                    .get(&r.account)
                    .and_then(|u| u.attribution.rate_of(n))
            });
            view.runtimes.push(Runtime {
                id: RuntimeRef {
                    account: r.account.clone(),
                    endpoint: r.endpoint.clone(),
                    name: r.name.clone(),
                },
                account_email: w.email(&r.account),
                on_active_account: w.active.as_ref() == Some(&r.account),
                accelerator: Some(r.accelerator),
                hardware: r.hardware(),
                high_mem: r.high_mem,
                region: Some(r.region.clone()),
                managed: tracked.is_some(),
                estimated_rate_cu_per_hour: rate.filter(|_| tracked.is_some()),
                estimated_spend_cu: tracked.as_ref().and_then(|t| t.spend.spend()),
                auto_stop_at: tracked.as_ref().and_then(|t| t.auto_stop_at()),
                // As the real backend: looked up only for runtimes this app did not start.
                cli_session: tracked.is_none().then(|| r.cli_session.clone()).flatten(),
                tunnels: w
                    .tunnels
                    .values()
                    .filter(|t| {
                        t.spec.account == r.account && Some(&t.spec.session) == r.name.as_ref()
                    })
                    .map(|t| t.id)
                    .collect(),
                tracked,
            });
        }
        view.runtimes.sort_by_key(|r| !r.on_active_account);
        Ok(view)
    }

    fn new_session_name(&self, prefix: Option<&str>) -> String {
        let w = self.w();
        let taken = w.taken_names();
        let p = prefix
            .map(str::to_owned)
            .unwrap_or_else(|| accelerator_prefix(w.defaults.accelerator));
        generate_session_name(&p, &taken)
    }

    fn provision(
        &self,
        spec: ProvisionSpec,
        events: Events<ProvisionEvent>,
        cancel: &CancelToken,
    ) -> Result<ProvisionOutcome> {
        let account = self.active()?;
        let limit = {
            let mut w = self.w();
            let limit = starting_limit(&w.starting, w.defaults.session_limit(), &spec.name)?;
            w.starting.push(spec.name.clone());
            limit
        };
        let ops = MockOps {
            m: self,
            account: account.clone(),
            restart: false,
        };
        let r = provision::provision(&ops, &spec, limit, self.cfg.clock.as_ref(), cancel, &|e| {
            let _ = events.send(e);
        });
        let mut w = self.w();
        w.starting.retain(|name| name != &spec.name);
        let outcome = r?;
        let endpoint = w
            .runtime(&account, &outcome.name)
            .map(|r| r.endpoint.clone());
        w.ledger.upsert(TrackedSession {
            name: outcome.name.clone(),
            account,
            endpoint,
            accelerator: spec.accelerator,
            high_mem: spec.high_mem,
            gpu: outcome.hardware.gpu.clone(),
            vram_mib: outcome.hardware.vram_mib,
            policy: spec.guard.clone(),
            spend: SpendMeter::new(outcome.started_at),
            watchdog: outcome.watchdog.clone(),
            stopped: None,
            measured_rate: None,
            drive_connected_at: None,
            run: None,
        })?;
        Ok(outcome)
    }

    fn stop_session(
        &self,
        target: &RuntimeRef,
        options: StopOptions,
        cancel: &CancelToken,
    ) -> Result<()> {
        self.ready()?;
        self.step(cancel)?;
        self.stop_inner(target, options.reason)
    }

    fn extend_session(
        &self,
        target: &RuntimeRef,
        by: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        self.move_auto_stop(target, |left| Ok(left + by), cancel)
    }

    fn extend_session_if_due(
        &self,
        target: &RuntimeRef,
        by: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        self.move_auto_stop(target, |left| extend_if_due(left, by), cancel)
    }

    fn set_auto_stop(
        &self,
        target: &RuntimeRef,
        runtime: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        self.move_auto_stop(target, |_| Ok(runtime), cancel)
    }

    fn set_auto_stop_if_none(
        &self,
        target: &RuntimeRef,
        runtime: Duration,
        cancel: &CancelToken,
    ) -> Result<Extension> {
        self.move_auto_stop(target, |left| set_if_none(left, runtime), cancel)
    }

    fn cancel_auto_stop(&self, target: &RuntimeRef, cancel: &CancelToken) -> Result<()> {
        self.require_active(&target.account)?;
        let name = target
            .name
            .clone()
            .ok_or_else(|| Error::invalid("name", "the session has no local name"))?;
        self.step(cancel)?;
        let mut w = self.w();
        // The cancelled watchdog exits without releasing the runtime.
        if let Some(rt) = w.runtime_mut(&target.account, &name) {
            rt.watchdog_alive = false;
        }
        w.ledger.update(&target.account, &name, |e| {
            e.policy.max_runtime = None;
            if let Some(wd) = e.watchdog.as_mut() {
                wd.cancelled = true;
                wd.armed = false;
            }
        })?;
        Ok(())
    }

    fn guard_poll(&self, cancel: &CancelToken) -> Result<GuardReport> {
        self.ready()?;
        self.step(cancel)?;
        let now = self.now_();
        let mut report = GuardReport::default();
        let live: Vec<TrackedSession> = {
            let mut w = self.w();
            w.settle(now);
            let live: Vec<TrackedSession> = w.ledger.all_live().cloned().collect();
            let ids: BTreeSet<AccountId> = live.iter().map(|e| e.account.clone()).collect();
            for id in &ids {
                let (verified, vanished) = w.reconcile(id, now);
                report.vanished.extend(vanished);
                w.record_usage(id, now, verified);
            }
            w.ledger
                .all_live()
                .filter(|e| ids.contains(&e.account))
                .cloned()
                .collect()
        };
        for e in live {
            if report
                .vanished
                .iter()
                .any(|v| v.account == e.account && v.name.as_deref() == Some(&e.name))
            {
                continue;
            }
            let (decision, target) = {
                let mut w = self.w();
                let fresh = !w.failures.usage_fetch_fails;
                let u = w.usage.get(&e.account).cloned().unwrap_or_default();
                let rate = if fresh {
                    u.attribution.rate_of(&e.name)
                } else {
                    None
                };
                let mut meter = e.spend.clone();
                meter.record(now, rate);
                let _ = w
                    .ledger
                    .update(&e.account, &e.name, |x| x.spend = meter.clone());
                let target = RuntimeRef {
                    account: e.account.clone(),
                    endpoint: e.endpoint.clone().unwrap_or_default(),
                    name: Some(e.name.clone()),
                };
                (
                    evaluate(&e.policy, now, u.snapshot.as_ref(), &meter),
                    target,
                )
            };
            let (mut stopped, mut error) = (false, None);
            if let Decision::Stop(concern) = &decision {
                match self.stop_inner(
                    &target,
                    StopReason::Guard {
                        concern: concern.clone(),
                    },
                ) {
                    Ok(()) => stopped = true,
                    Err(err) => error = Some(err),
                }
            }
            report.decisions.push(GuardDecision {
                session: target,
                decision,
                stopped,
                error,
            });
        }
        report.usage = self.w().usage_views();
        Ok(report)
    }

    fn open_tunnel(&self, spec: TunnelSpec, events: Events<TunnelEvent>) -> Result<TunnelId> {
        spec.validate()?;
        self.require_active(&spec.account)?;
        let mut w = self.w();
        if !w.runtime(&spec.account, &spec.session).is_some() {
            return Err(Error::new(ErrorKind::SessionGone).with("session", &spec.session));
        }
        if w.tunnels
            .values()
            .any(|t| t.spec.local_port == spec.local_port && !t.state.is_terminal())
        {
            return Err(Error::new(ErrorKind::PortInUse).with("port", spec.local_port));
        }
        w.next_tunnel += 1;
        let id = TunnelId(w.next_tunnel);
        w.tunnels.insert(
            id,
            TunnelInfo {
                id,
                spec,
                state: TunnelState::Starting,
                healthy: None,
            },
        );
        w.set_tunnel(id, TunnelState::Starting, Some(&events));
        if w.ssh_busy_left > 0 {
            w.ssh_busy_left = w
                .ssh_busy_left
                .saturating_sub(if w.ssh_busy_left == u32::MAX { 0 } else { 1 });
            w.set_tunnel(
                id,
                TunnelState::Failed {
                    error: Error::new(ErrorKind::SshBusy),
                },
                Some(&events),
            );
        } else {
            w.set_tunnel(id, TunnelState::Up, Some(&events));
            if let Some(t) = w.tunnels.get_mut(&id) {
                t.healthy = Some(true);
            }
            let _ = events.send(TunnelEvent::Health { id, healthy: true });
        }
        Ok(id)
    }

    fn close_tunnel(&self, id: TunnelId) -> Result<()> {
        self.w()
            .tunnels
            .remove(&id)
            .map(|_| ())
            .ok_or_else(|| Error::invalid("tunnel", "unknown tunnel"))
    }

    fn tunnels(&self) -> Vec<TunnelInfo> {
        self.w().tunnels.values().cloned().collect()
    }

    fn plugins(&self) -> Result<PluginList> {
        let mut w = self.w();
        w.plugin_listings += 1;
        w.plugins.refresh()
    }

    fn plugin_run_template(&self, plugin: &str) -> Result<PluginRunSpec> {
        let w = self.w();
        let info = w
            .plugins
            .list()
            .into_iter()
            .find(|p| p.manifest.id == plugin)
            .ok_or_else(|| Error::new(ErrorKind::PluginNotFound).with("plugin", plugin))?;
        let taken = w.taken_names();
        Ok(run_template(&info, &w.defaults, &taken))
    }

    fn inspect_plugin_folder(&self, path: &Path) -> Result<PluginPreview> {
        let staging =
            std::env::temp_dir().join(format!("colab-playground-mock-{}", std::process::id()));
        self.w().plugins.inspect_folder(
            path,
            &staging,
            PluginOrigin::Folder {
                path: path.display().to_string(),
            },
        )
    }

    fn inspect_plugin_git(&self, url: &str, _: &CancelToken) -> Result<PluginPreview> {
        crate::plugins::validate_git_url(url)?;
        Err(Error::new(ErrorKind::GitFailed)
            .with("url", url)
            .detail("Git installs are not simulated; use a folder"))
    }

    fn install_plugin(&self, preview: &PluginPreview) -> Result<PluginInfo> {
        self.w().plugins.install(preview)
    }

    fn discard_plugin_preview(&self, preview: &PluginPreview) {
        discard_preview(preview);
    }

    fn set_plugin_enabled(&self, id: &str, enabled: bool) -> Result<()> {
        self.w().plugins.set_enabled(id, enabled)
    }

    fn remove_plugin(&self, id: &str) -> Result<()> {
        self.w().plugins.remove(id)
    }

    fn remove_failed_plugin(&self, folder: &str) -> Result<()> {
        self.w().plugins.remove_failed(folder)
    }

    fn start_code(
        &self,
        target: &RuntimeRef,
        language: CodeLanguage,
        code: &str,
        cancel: &CancelToken,
    ) -> Result<CodeRun> {
        self.require_active(&target.account)?;
        let session = target
            .name
            .clone()
            .ok_or_else(|| Error::invalid("name", "the session has no local name"))?;
        if self.w().runtime(&target.account, &session).is_none() {
            return Err(Error::new(ErrorKind::SessionGone).with("session", &session));
        }
        self.step(cancel)?;
        let id = format!("code-{}", &crate::accounts::nonce()[..8]);
        let language = match language {
            CodeLanguage::Python => "Python",
            CodeLanguage::Bash => "Bash",
        };
        let run = MCodeRun {
            account: target.account.clone(),
            session: session.clone(),
            started_at: self.now_(),
            output: format!(
                "[mock] {} line(s) of {language} started on {session}\n",
                code.lines().count()
            ),
            ended: None,
        };
        self.w().code_runs.insert(id.clone(), run);
        Ok(CodeRun {
            runtime: target.clone(),
            session,
            dir: crate::vm::code_dir(&id),
            id,
        })
    }

    fn poll_code(&self, run: &CodeRun, offset: u64, cancel: &CancelToken) -> Result<CodePoll> {
        self.require_active(&run.runtime.account)?;
        self.step(cancel)?;
        let now = self.now_();
        let mut w = self.w();
        if w.runtime(&run.runtime.account, &run.session).is_none() {
            return Err(Error::new(ErrorKind::SessionGone).with("session", &run.session));
        }
        let fails = w.failures.code_fails;
        let code = w
            .code_runs
            .get_mut(&run.id)
            .filter(|code| code.account == run.runtime.account && code.session == run.session)
            .ok_or_else(|| {
                Error::new(ErrorKind::CodeFailed).detail("its folder on the runtime is gone")
            })?;
        if code.ended.is_none() {
            let ran = now.duration_since(code.started_at).unwrap_or_default();
            if ran < MOCK_CODE_RUN {
                code.output
                    .push_str(&format!("[mock] running for {} s\n", ran.as_secs()));
            } else if fails {
                code.output.push_str(
                    "Traceback (most recent call last):\n  File \"/content/code.py\", line 1, \
                     in <module>\nRuntimeError: simulated failure\n",
                );
                code.ended = Some(Some(1));
            } else {
                code.output.push_str("[mock] done\n");
                code.ended = Some(Some(0));
            }
        }
        let size = code.output.len() as u64;
        Ok(CodePoll {
            output: code
                .output
                .get(offset.min(size) as usize..)
                .unwrap_or_default()
                .to_owned(),
            offset: size,
            size,
            skipped: 0,
            running: code.ended.is_none(),
            exit_code: code.ended.flatten(),
        })
    }

    fn stop_code(&self, run: &CodeRun, cancel: &CancelToken) -> Result<bool> {
        self.require_active(&run.runtime.account)?;
        self.step(cancel)?;
        let mut w = self.w();
        if w.runtime(&run.runtime.account, &run.session).is_none() {
            return Err(Error::new(ErrorKind::SessionGone).with("session", &run.session));
        }
        Ok(match w.code_runs.get_mut(&run.id) {
            Some(code) if code.ended.is_none() => {
                code.ended = Some(None);
                true
            }
            _ => false,
        })
    }

    fn run_plugin(
        &self,
        spec: PluginRunSpec,
        events: Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let account = self.active()?;
        let (plugin, enabled) = {
            let w = self.w();
            let p = w.plugins.get(&spec.plugin).cloned().ok_or_else(|| {
                Error::new(ErrorKind::PluginNotFound).with("plugin", &spec.plugin)
            })?;
            (p, w.plugins.enabled(&spec.plugin))
        };
        if !enabled {
            return Err(
                Error::invalid("plugin", "the plugin is disabled").with("plugin", &spec.plugin)
            );
        }
        let resolved = resolve_inputs(&plugin.manifest, &spec.inputs)?;
        let endpoints = resolve_endpoints(&plugin.manifest, &resolved.values)?;
        let (session, provisioned) = match &spec.target {
            RunTarget::Existing { name } => {
                if !self.w().runtime(&account, name).is_some() {
                    return Err(Error::new(ErrorKind::SessionGone).with("session", name));
                }
                (name.clone(), false)
            }
            RunTarget::Provision(p) => {
                // Forwarded as they happen, like the real backend, so the progress shows.
                let (tx, rx) = std::sync::mpsc::channel();
                let ev = events.clone();
                let fwd = std::thread::spawn(move || {
                    for e in rx {
                        let _ = ev.send(PluginRunEvent::Provision(e));
                    }
                });
                let r = self.provision(p.clone(), tx, cancel);
                let _ = fwd.join();
                (r?.name, true)
            }
        };
        if spec.drive && plugin.manifest.needs.contains(&Capability::Drive) {
            match self.connect_drive(&account, &session, &events, cancel) {
                Ok(folder) => {
                    let _ = events.send(PluginRunEvent::Log {
                        lines: vec![format!("[mock] Google Drive: {folder}")],
                    });
                }
                Err(e) => {
                    if provisioned && (e.is(ErrorKind::Cancelled) || spec.stop_on_failure) {
                        self.give_back(&account, &session);
                    }
                    return Err(e);
                }
            }
        }
        let record = RunRecord {
            plugin: plugin.manifest.id.clone(),
            run_id: format!("{}-{}", plugin.manifest.id, &crate::accounts::nonce()[..8]),
            started_at: self.now_(),
            endpoints,
            provisioned,
            stop_on_failure: spec.stop_on_failure,
            secrets: !resolved.secrets.is_empty(),
        };
        self.w()
            .ledger
            .change(&account, &session, |e| e.run = Some(record.clone()));
        let _ = events.send(PluginRunEvent::Launched {
            session: session.clone(),
            run_id: record.run_id.clone(),
        });
        let result = self.simulate_run(
            &plugin,
            &account,
            &session,
            &record,
            Some(&resolved.values),
            &events,
            cancel,
        );
        self.end_run(&account, &session, &record, &result);
        result
    }

    fn reattach_run(
        &self,
        target: &RuntimeRef,
        events: Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let account = self.active()?;
        if target.account != account {
            return Err(Error::new(ErrorKind::AccountNotActive).with("account", &target.account));
        }
        let session = target
            .name
            .clone()
            .ok_or_else(|| Error::invalid("name", "the session has no local name"))?;
        let (record, plugin) = {
            let w = self.w();
            if w.runtime(&account, &session).is_none() {
                return Err(Error::new(ErrorKind::SessionGone).with("session", &session));
            }
            let record = w
                .ledger
                .live(&account, &session)
                .and_then(|e| e.run.clone())
                .ok_or_else(|| {
                    Error::invalid("session", "no plugin run is recorded on it")
                        .with("session", &session)
                })?;
            let plugin = w.plugins.get(&record.plugin).cloned().ok_or_else(|| {
                Error::new(ErrorKind::PluginNotFound).with("plugin", &record.plugin)
            })?;
            (record, plugin)
        };
        let result = self.simulate_run(&plugin, &account, &session, &record, None, &events, cancel);
        self.end_run(&account, &session, &record, &result);
        result
    }

    fn confirm_drive_access(&self, account: &AccountId, session: &str) -> Result<()> {
        self.drive_consents.confirm(account, session)
    }

    fn set_secret(&self, name: &str, value: &str, _: &CancelToken) -> Result<()> {
        crate::accounts::validate_secret_name(name)?;
        if value.trim().is_empty() {
            return Err(Error::invalid("secret", "empty secret"));
        }
        self.w().secrets.insert(name.to_owned(), value.to_owned());
        Ok(())
    }

    fn has_secret(&self, name: &str, _: &CancelToken) -> Result<bool> {
        crate::accounts::validate_secret_name(name)?;
        Ok(self.w().secrets.contains_key(name))
    }

    fn delete_secret(&self, name: &str, _: &CancelToken) -> Result<()> {
        crate::accounts::validate_secret_name(name)?;
        self.w().secrets.remove(name);
        Ok(())
    }

    fn hf_search(&self, query: &str, limit: u32, cancel: &CancelToken) -> Result<Vec<HfModel>> {
        self.step(cancel)?;
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return Ok(vec![]);
        }
        Ok(catalog()
            .into_iter()
            .filter(|(r, _)| r.to_ascii_lowercase().contains(&q))
            .take(limit as usize)
            .enumerate()
            .map(|(i, (r, _))| HfModel {
                id: r.into(),
                downloads: 100_000 / (i as u64 + 1),
                likes: 500 / (i as u64 + 1),
                gated: false,
            })
            .collect())
    }

    fn hf_files(&self, repo: &str, cancel: &CancelToken) -> Result<GgufListing> {
        if !crate::plugins::is_repo_id(repo) {
            return Err(Error::invalid("repo", "expected owner/name").with("value", repo));
        }
        self.step(cancel)?;
        Ok(mock_listing(repo))
    }

    fn check_for_update(&self, cancel: &CancelToken) -> Result<crate::update::UpdateStatus> {
        cancel.check()?;
        // Never touches the network: the answer comes from the failure switches.
        let mut w = self.w();
        w.update_checks += 1;
        if w.failures.update_check_fails {
            return Err(Error::new(ErrorKind::Http).detail("simulated update check failure"));
        }
        if !w.failures.update_available {
            return Ok(crate::update::UpdateStatus::UpToDate);
        }
        let current = crate::update::Version::parse(crate::update::CURRENT_VERSION).unwrap_or(
            crate::update::Version {
                major: 0,
                minor: 0,
                patch: 0,
                pre: Vec::new(),
            },
        );
        let next = crate::update::Version {
            major: current.major,
            minor: current.minor,
            patch: current.patch + 1,
            pre: Vec::new(),
        }
        .to_string();
        let page = crate::update::this_app_release_page(&next).unwrap_or_default();
        Ok(crate::update::UpdateStatus::Available(
            crate::update::Release {
                tag: format!("v{next}"),
                version: next,
                page,
            },
        ))
    }

    fn self_update(&self) -> SelfUpdate {
        if self.w().failures.update_unsupported {
            SelfUpdate::Unsupported(Unsupported::NotWritable {
                folder: mock_app_folder().to_owned(),
            })
        } else {
            SelfUpdate::Supported
        }
    }

    fn install_update(
        &self,
        release: &crate::update::Release,
        events: Events<UpdateProgress>,
        cancel: &CancelToken,
    ) -> Result<Installed> {
        // Never touches the network or a file: each phase is a paced step, and failures come
        // from the switches.
        let failures = self.w().failures.clone();
        if failures.update_unsupported {
            return Err(Error::new(ErrorKind::Unsupported).detail("simulated: not writable"));
        }
        let _ = events.send(UpdateProgress::Preparing);
        self.step(cancel)?;
        for step in 0..=MOCK_UPDATE_STEPS {
            let _ = events.send(UpdateProgress::Downloading {
                received: MOCK_UPDATE_SIZE * step / MOCK_UPDATE_STEPS,
                total: Some(MOCK_UPDATE_SIZE),
            });
            if failures.update_download_fails && step == MOCK_UPDATE_STEPS / 2 {
                return Err(Error::new(ErrorKind::Http)
                    .with("url", &release.page)
                    .detail("simulated: the connection dropped"));
            }
            if step < MOCK_UPDATE_STEPS {
                self.step(cancel)?;
            }
        }
        let _ = events.send(UpdateProgress::Verifying);
        self.step(cancel)?;
        if failures.update_unverified {
            return Err(Error::new(ErrorKind::UpdateUnverified)
                .detail("simulated: the download's SHA-256 differs from SHA256SUMS"));
        }
        // The point of no return, as in the real backend: a cancel from here on does not apply.
        cancel.commit()?;
        let _ = events.send(UpdateProgress::Installing);
        self.step(cancel)?;
        if failures.update_install_fails {
            return Err(Error::new(ErrorKind::Io)
                .with("path", mock_app_folder())
                .detail("simulated: access denied"));
        }
        self.w().update_installs += 1;
        Ok(Installed {
            version: release.version.clone(),
            relaunch: failures.update_relaunch.then(|| crate::updater::Relaunch {
                program: std::path::PathBuf::from("colab-playground (simulated)"),
                args: Vec::new(),
                launcher: false,
            }),
        })
    }

    fn relaunch(&self, installed: &Installed) -> Result<()> {
        let _ = installed;
        let mut w = self.w();
        w.update_relaunches += 1;
        if w.failures.update_relaunch_fails {
            return Err(Error::new(ErrorKind::Io).detail("simulated: the program did not start"));
        }
        Ok(())
    }
}
