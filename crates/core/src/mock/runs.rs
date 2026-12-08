//! Plugin runs on the simulated world: their stages and how they end, giving back a runtime the
//! run provisioned.

use std::collections::BTreeMap;

use crate::accounts::AccountId;
use crate::backend::*;
use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::plugins::{InputValue, LoadedPlugin};
use crate::quant::{FitInput, fit_auto};
use crate::sessions::{RunRecord, StopReason};
use crate::vm::{RunState, RunStatus};

use super::{LLAMA_CPP, MockBackend, mock_listing};

impl MockBackend {
    /// The stages of a run, one step each, then its end: what a run that is followed reports
    /// (`values`: the inputs, when the run was started now).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn simulate_run(
        &self,
        plugin: &LoadedPlugin,
        account: &AccountId,
        session: &str,
        record: &RunRecord,
        values: Option<&BTreeMap<String, InputValue>>,
        events: &Events<PluginRunEvent>,
        cancel: &CancelToken,
    ) -> Result<PluginRunOutcome> {
        let vram = self.w().runtime(account, session).and_then(|r| r.vram_mib);
        let fail_stage = self.w().failures.plugin_fail_stage.clone();
        let stages: Vec<String> = plugin
            .manifest
            .stages
            .iter()
            .map(|s| s.id.clone())
            .collect();
        for (i, stage) in stages.iter().enumerate() {
            if self.step(cancel).is_err() {
                return Err(Error::cancelled());
            }
            let status = RunStatus {
                state: RunState::Running,
                stage: Some(stage.clone()),
                progress: Some((i as f64 + 0.5) / stages.len() as f64),
                message: Some(format!("simulated {stage}")),
                outputs: Default::default(),
            };
            let _ = events.send(PluginRunEvent::Status(status));
            let _ = events.send(PluginRunEvent::Log {
                lines: vec![format!("[mock] {stage}: working")],
            });
            if fail_stage.as_deref() == Some(stage.as_str()) {
                let failed = RunStatus {
                    state: RunState::Failed,
                    stage: Some(stage.clone()),
                    progress: None,
                    message: Some(format!("simulated failure in {stage}")),
                    outputs: Default::default(),
                };
                let _ = events.send(PluginRunEvent::Status(failed));
                return Err(Error::new(ErrorKind::PluginRunFailed)
                    .with("stage", stage)
                    .with("message", format!("simulated failure in {stage}")));
            }
        }
        let mut outputs = serde_json::Map::new();
        // A worker reports outputs of its own choosing, and the mock knows only the llama.cpp
        // worker's, so any other plugin's run reports none.
        if plugin.manifest.id == LLAMA_CPP {
            if let Some(InputValue::Text(repo)) = values.and_then(|values| values.get("repo")) {
                let listing = mock_listing(repo);
                let input = FitInput {
                    vram_mib: vram.unwrap_or(16_384),
                    ctx: 0,
                    model_ctx: Some(131_072),
                    kv_bytes_per_token: Some(65_536),
                    mmproj_bytes: 0,
                    kv: None,
                };
                if let Ok(choice) = fit_auto(&listing, &input) {
                    outputs.insert("quant".into(), choice.quant.clone().into());
                    outputs.insert("n_ctx".into(), choice.ctx.into());
                    outputs.insert("kv".into(), choice.kv.as_str().into());
                }
                outputs.insert(
                    "model_id".into(),
                    repo.rsplit('/')
                        .next()
                        .unwrap_or(repo)
                        .trim_end_matches("-GGUF")
                        .to_ascii_lowercase()
                        .into(),
                );
            }
            if let Some(v) = vram {
                outputs.insert("vram_total_mib".into(), v.into());
            }
            outputs.insert("tok_per_s".into(), 64.2.into());
        }
        let status = RunStatus {
            state: RunState::Ready,
            stage: stages.last().cloned(),
            progress: Some(1.0),
            message: Some("ready (simulated)".into()),
            outputs,
        };
        let _ = events.send(PluginRunEvent::Status(status.clone()));
        Ok(PluginRunOutcome {
            session: session.to_owned(),
            account: account.clone(),
            run_id: record.run_id.clone(),
            status,
            endpoints: record.endpoints.clone(),
        })
    }

    /// After a run was followed, like the real backend: one that failed or was cancelled is
    /// forgotten, and the session it provisioned is stopped where the run says so.
    pub(super) fn end_run(
        &self,
        account: &AccountId,
        session: &str,
        record: &RunRecord,
        result: &Result<PluginRunOutcome>,
    ) {
        let Err(error) = result else {
            return;
        };
        let cancelled = error.is(ErrorKind::Cancelled);
        if !cancelled && !error.is(ErrorKind::PluginRunFailed) {
            return;
        }
        self.w().ledger.change(account, session, |e| {
            if e.run.as_ref().is_some_and(|r| r.run_id == record.run_id) {
                e.run = None;
            }
        });
        if record.provisioned && (cancelled || record.stop_on_failure) {
            self.give_back(account, session);
        }
    }

    /// Stops `session`, which a run provisioned, as the run gives it back.
    pub(super) fn give_back(&self, account: &AccountId, session: &str) {
        let endpoint = self
            .w()
            .runtime(account, session)
            .map(|r| r.endpoint.clone());
        if let Some(endpoint) = endpoint {
            let _ = self.stop_inner(
                &RuntimeRef {
                    account: account.clone(),
                    endpoint,
                    name: Some(session.to_owned()),
                },
                StopReason::Provision,
            );
        }
    }
}
