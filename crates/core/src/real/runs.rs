//! Plugin runs: starting a plugin on a runtime, following it until it ends, and scrubbing its
//! secrets from the Colab CLI's history as a best effort (a failure is a warning in the run log).

use std::time::Duration;

use crate::accounts::AccountId;
use crate::backend::*;
use crate::cli::Cli;
use crate::clock::CancelToken;
use crate::drive;
use crate::error::{Error, ErrorKind, Result};
use crate::paths::HostPath;
use crate::plugins::{contains_secret, redact, redact_json};
use crate::sessions::RunRecord;
use crate::vm::{self, RunState, RunStatus};

use super::RealBackend;

/// First wait after the initial immediate poll; doubles on each subsequent poll up to
/// `RealConfig::run_poll_interval` so quick runs and reattaches finish without sitting
/// through a fixed delay, while long runs still settle at the steady-state poll interval
/// (each poll is a `colab exec` cell on the runtime's single kernel and appends to the CLI's
/// local history and log).
const INITIAL_POLL_WAIT: Duration = Duration::from_millis(250);

struct PollBackoff {
    next: Duration,
    max: Duration,
}

impl PollBackoff {
    fn new(max: Duration) -> Self {
        Self {
            next: Duration::ZERO,
            max,
        }
    }

    fn next_wait(&mut self, catching_up: bool, transient_retry: bool) -> Duration {
        if transient_retry {
            // Keep the full steady-state retry window on transient poll errors so a brief
            // connection outage during startup does not exhaust retries in a few seconds.
            return self.max;
        }
        if catching_up {
            return Duration::ZERO;
        }
        let wait = self.next.min(self.max);
        self.next = if self.next.is_zero() {
            INITIAL_POLL_WAIT.min(self.max)
        } else {
            self.next.saturating_mul(2).min(self.max)
        };
        wait
    }
}

impl RealBackend {
    /// Best effort: removes `secrets` from the CLI's history file for
    /// `session` (the CLI appends every executed cell there, including the
    /// prelude built from `--env`). Never fails a run; callers only warn.
    pub fn redact_cli_history(
        &self,
        session: &str,
        secrets: &[String],
    ) -> Result<crate::accounts::HistoryRedaction> {
        if secrets.is_empty() {
            return Ok(crate::accounts::HistoryRedaction {
                present: false,
                redacted_lines: 0,
            });
        }
        self.inner
            .helper()?
            .history_redact(session, secrets, &CancelToken::new())
    }

    /// Connects the user's Google Drive to `session` ([`drive::Connection`]) and returns the
    /// folder holding the user's files. The ledger records it from the moment Colab may have the
    /// consent, even when the run ends before the mount.
    pub(super) fn connect_drive(
        &self,
        account: &AccountId,
        session: &str,
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<String> {
        let (_g, cli, state) = self.inner.cli_for(account, cancel)?;
        let python = self.inner.toolchain()?.helper_python;
        let step = |step| {
            let _ = events.send(PluginRunEvent::Drive {
                account: account.clone(),
                session: session.to_owned(),
                step,
            });
        };
        let record = || {
            let now = self.inner.now();
            // Changed in memory either way; a write that failed is made by the next one.
            let _ = self.inner.st().ledger.update(account, session, |e| {
                e.drive_connected_at.get_or_insert(now);
            });
        };
        let folder = drive::Connection {
            cli: &cli,
            python: &python,
            state: &state,
            account,
            session,
            consents: &self.inner.drive_consents,
            handed_over: &record,
        }
        .connect(&step, cancel)?;
        // Also when it was connected already.
        record();
        Ok(folder)
    }

    /// [`RealBackend::redact_cli_history`], reporting a failure as a warning
    /// line in the run log (never fatal).
    pub(super) fn scrub_history(
        &self,
        session: &str,
        secrets: &[String],
        events: &Events<PluginRunEvent>,
    ) {
        if let Err(e) = self.redact_cli_history(session, secrets) {
            let _ = events.send(PluginRunEvent::Log {
                lines: vec![format!(
                    "[colab-playground] warning: could not redact secrets from the Colab CLI history: {}",
                    redact(&e.to_string(), secrets)
                )],
            });
        }
    }

    /// Runs the plugin on `session`, then scrubs the CLI history once more,
    /// however the run ended (ready, failed, cancelled or error).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_on(
        &self,
        plugin: &crate::plugins::LoadedPlugin,
        account: &AccountId,
        session: &str,
        env: Vec<(String, String)>,
        secrets: &[String],
        record: &RunRecord,
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let result = self.run_on_inner(
            plugin, account, session, env, secrets, record, events, cancel,
        );
        if !secrets.is_empty() {
            self.scrub_history(session, secrets, events);
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn run_on_inner(
        &self,
        plugin: &crate::plugins::LoadedPlugin,
        account: &AccountId,
        session: &str,
        mut env: Vec<(String, String)>,
        secrets: &[String],
        record: &RunRecord,
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let (_g, cli, state) = self.inner.cli_for(account, cancel)?;
        let run_id = &record.run_id;
        let script_name = plugin
            .manifest
            .run
            .script
            .rsplit('/')
            .next()
            .unwrap_or("script.py")
            .to_owned();
        env.push(("PLUGIN_ID".into(), plugin.manifest.id.clone()));
        env.push(("PLUGIN_RUN_ID".into(), run_id.clone()));
        env.push((vm::ENV_RUN_ID.into(), run_id.clone()));
        env.push((vm::ENV_SCRIPT_NAME.into(), script_name));
        let launch_snippet = vm::plugin_launch_snippet(&plugin.script);
        let mut launch_ok = false;
        let mut last_launch_err: Option<Error> = None;
        for launch_attempt in 0..3 {
            if launch_attempt > 0
                && self
                    .inner
                    .cfg
                    .clock
                    .sleep(Duration::from_secs(2), cancel)
                    .is_err()
            {
                return Err(Error::cancelled());
            }
            let launched = cli
                .exec_json(&state, session, &env, &launch_snippet, 25, cancel)
                .map_err(|e| Error {
                    detail: redact(&e.detail, secrets),
                    ..e
                });
            // The CLI recorded the cell (with its --env prelude) in its local
            // history; scrub the secrets from it right away, success or not.
            self.scrub_history(session, secrets, events);
            match launched {
                Ok(_) => {
                    launch_ok = true;
                    break;
                }
                Err(e)
                    if matches!(
                        e.kind,
                        ErrorKind::ConnectionLost | ErrorKind::ExecTimeout | ErrorKind::Timeout
                    ) =>
                {
                    // First check whether the worker actually started before the WS dropped.
                    let nc = CancelToken::new();
                    let check_env = vec![
                        (vm::ENV_RUN_ID.into(), run_id.clone()),
                        (vm::ENV_LOG_OFFSET.into(), "0".into()),
                    ];
                    if let Ok(poll) = cli
                        .exec_json(&state, session, &check_env, &vm::plugin_poll_snippet(), 20, &nc)
                        .and_then(|v| vm::parse_poll(&v))
                        && (poll.alive || poll.status.is_some())
                    {
                        launch_ok = true;
                        break;
                    }
                    // Otherwise jupyter_kernel_client hung/dropped before sending the cell; retry.
                    last_launch_err = Some(e);
                }
                Err(e) => return Err(e),
            }
        }
        if !launch_ok {
            return Err(last_launch_err.unwrap_or_else(|| Error::new(ErrorKind::ConnectionLost)));
        }
        // The script runs now, whatever becomes of this app: a later one follows it from here.
        // Best effort, as a failed write only loses that.
        let _ = self
            .inner
            .st()
            .ledger
            .update(account, session, |e| e.run = Some(record.clone()));
        let _ = events.send(PluginRunEvent::Launched {
            session: session.to_owned(),
            run_id: run_id.clone(),
        });
        self.follow(
            &cli, &state, account, session, record, secrets, events, cancel,
        )
    }

    /// Drops the record of the run `run_id` from its session: the run is over.
    pub(super) fn forget_run(&self, account: &AccountId, session: &str, run_id: &str) {
        let mut st = self.inner.st();
        st.ledger.change(account, session, |e| {
            if e.run.as_ref().is_some_and(|r| r.run_id == run_id) {
                e.run = None;
            }
        });
        let _ = st.ledger.save_changes();
    }

    /// Polls a started run until it is ready, fails, or is cancelled.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn follow(
        &self,
        cli: &Cli,
        state: &HostPath,
        account: &AccountId,
        session: &str,
        record: &RunRecord,
        secrets: &[String],
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let run_id = record.run_id.clone();
        let endpoints = &record.endpoints;
        let withheld_told = std::cell::Cell::new(false);
        let nc = CancelToken::new();
        let kill = || {
            let _ = cli.exec_json(
                state,
                session,
                &[(vm::ENV_RUN_ID.into(), run_id.clone())],
                &vm::plugin_kill_snippet(),
                60,
                &nc,
            );
        };
        let poll_at = |offset: u64| -> Result<vm::RunPoll> {
            let mut env = vec![
                (vm::ENV_RUN_ID.into(), run_id.clone()),
                (vm::ENV_LOG_OFFSET.into(), offset.to_string()),
            ];
            if record.secrets {
                env.push((vm::ENV_SCRUB_REQUIRED.into(), "1".into()));
            }
            let poll = cli
                .exec_json(state, session, &env, &vm::plugin_poll_snippet(), 20, &nc)
                .and_then(|v| vm::parse_poll(&v))?;
            // The poll's printed output (log chunk, status) is recorded in the
            // CLI's history too. The VM side normally scrubs it already; if a
            // secret still came through, scrub the history again now.
            let status_text = poll
                .status
                .as_ref()
                .and_then(|s| serde_json::to_string(s).ok())
                .unwrap_or_default();
            if contains_secret(&poll.log, secrets) || contains_secret(&status_text, secrets) {
                self.scrub_history(session, secrets, events);
            }
            if poll.skipped > 0 {
                let _ = events.send(PluginRunEvent::LogSkipped {
                    path: format!("{}/run.log", vm::run_dir(&run_id)),
                });
            }
            if poll.withheld && !withheld_told.replace(true) {
                let _ = events.send(PluginRunEvent::LogWithheld {
                    path: format!("{}/run.log", vm::run_dir(&run_id)),
                });
            }
            if !poll.log.is_empty() {
                let lines: Vec<String> = redact(&poll.log, secrets)
                    .lines()
                    .map(str::to_owned)
                    .collect();
                let _ = events.send(PluginRunEvent::Log { lines });
            }
            Ok(poll)
        };
        // The run is over, so what the script wrote last (after a failure, the error) is shown
        // before the result. A script that reported its failure and is still alive may write
        // more while it exits, so its log is read once more even when all of it was read.
        // Best effort: the result does not depend on it, except that a run cancelled meanwhile
        // ends as cancelled, as it does between two polls.
        let show_rest_of_log = |mut poll: vm::RunPoll, mut exiting: bool| -> Result<()> {
            for _ in 0..vm::LOG_BACKLOG_READS {
                if poll.offset >= poll.size {
                    if !(exiting && poll.alive) {
                        break;
                    }
                    exiting = false;
                }
                if cancel.is_cancelled() {
                    kill();
                    return Err(Error::cancelled());
                }
                let Ok(next) = poll_at(poll.offset) else {
                    break;
                };
                poll = next;
            }
            Ok(())
        };
        let mut offset = 0u64;
        let mut last: Option<RunStatus> = None;
        let mut transient = 0u32;
        let mut backoff = PollBackoff::new(self.inner.cfg.run_poll_interval);
        let mut catching_up = 0u32;
        loop {
            let wait = backoff.next_wait(catching_up > 0, transient > 0);
            if self.inner.cfg.clock.sleep(wait, cancel).is_err() {
                kill();
                return Err(Error::cancelled());
            }
            let poll = match poll_at(offset) {
                Ok(p) => {
                    transient = 0;
                    p
                }
                Err(e)
                    if matches!(
                        e.kind,
                        ErrorKind::ConnectionLost
                            | ErrorKind::ExecTimeout
                            | ErrorKind::Timeout
                            | ErrorKind::Parse
                    ) && transient < 5 =>
                {
                    transient += 1;
                    catching_up = 0;
                    continue;
                }
                Err(e) => return Err(e),
            };
            offset = poll.offset;
            // More log than one poll returns is read at once, a bounded number of times, so
            // that a script which never stops writing is still polled at the usual pace.
            catching_up = if poll.offset < poll.size && catching_up < vm::LOG_BACKLOG_READS {
                catching_up + 1
            } else {
                0
            };
            if let Some(mut s) = poll.status.clone() {
                if let Some(m) = s.message.as_mut() {
                    *m = redact(m, secrets);
                }
                if let Some(st) = s.stage.as_mut() {
                    *st = redact(st, secrets);
                }
                for v in s.outputs.values_mut() {
                    redact_json(v, secrets);
                }
                if last.as_ref() != Some(&s) {
                    let _ = events.send(PluginRunEvent::Status(s.clone()));
                    last = Some(s.clone());
                }
                match s.state {
                    RunState::Ready => {
                        show_rest_of_log(poll, false)?;
                        return Ok(PluginRunOutcome {
                            session: session.to_owned(),
                            account: account.clone(),
                            run_id,
                            status: s,
                            endpoints: endpoints.to_vec(),
                        });
                    }
                    RunState::Failed => {
                        show_rest_of_log(poll, true)?;
                        return Err(Error::new(ErrorKind::PluginRunFailed)
                            .with("stage", s.stage.clone().unwrap_or_default())
                            .with("message", s.message.clone().unwrap_or_default()));
                    }
                    _ => {}
                }
            }
            if !poll.alive {
                show_rest_of_log(poll, false)?;
                let stage = last
                    .as_ref()
                    .and_then(|s| s.stage.clone())
                    .unwrap_or_default();
                return Err(Error::new(ErrorKind::PluginRunFailed)
                    .with("stage", stage)
                    .with("message", "the script exited without reporting"));
            }
        }
    }
}

/// The run itself ended without being ready: it failed, or it was cancelled. Any other error is
/// one of reaching the runtime, which says nothing about the run.
pub(super) fn ends_run(error: &Error) -> bool {
    matches!(
        error.kind,
        ErrorKind::Cancelled | ErrorKind::PluginRunFailed
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn poll_backoff_starts_immediate_and_caps_at_interval() {
        let mut backoff = PollBackoff::new(Duration::from_secs(10));
        let waits: Vec<Duration> = (0..9).map(|_| backoff.next_wait(false, false)).collect();
        assert_eq!(
            waits,
            vec![
                Duration::ZERO,
                Duration::from_millis(250),
                Duration::from_millis(500),
                Duration::from_secs(1),
                Duration::from_secs(2),
                Duration::from_secs(4),
                Duration::from_secs(8),
                Duration::from_secs(10),
                Duration::from_secs(10),
            ]
        );
    }

    #[test]
    fn poll_backoff_respects_small_and_zero_intervals() {
        let mut small = PollBackoff::new(Duration::from_millis(100));
        assert_eq!(small.next_wait(false, false), Duration::ZERO);
        assert_eq!(small.next_wait(false, false), Duration::from_millis(100));
        assert_eq!(small.next_wait(false, false), Duration::from_millis(100));

        let mut zero = PollBackoff::new(Duration::ZERO);
        assert_eq!(zero.next_wait(false, false), Duration::ZERO);
        assert_eq!(zero.next_wait(false, false), Duration::ZERO);
    }

    #[test]
    fn poll_backoff_uses_full_interval_for_transient_retries_and_zero_for_catchup() {
        let mut backoff = PollBackoff::new(Duration::from_secs(10));
        assert_eq!(backoff.next_wait(false, false), Duration::ZERO);
        // Transient retries wait the full poll interval without advancing the backoff step.
        assert_eq!(backoff.next_wait(false, true), Duration::from_secs(10));
        assert_eq!(backoff.next_wait(false, true), Duration::from_secs(10));
        // Log catch-up polls do not wait and do not advance the backoff step.
        assert_eq!(backoff.next_wait(true, false), Duration::ZERO);
        assert_eq!(backoff.next_wait(false, false), Duration::from_millis(250));
    }
}
