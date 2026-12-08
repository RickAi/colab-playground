//! The steps of the provisioning loop ([`ProvisionOps`]) on the simulated world.

use crate::accounts::AccountId;
use crate::allocations::AllocationGate;
use crate::cli::StopOutcome;
use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::guard::GuardPolicy;
use crate::provision::{Hardware, ProvisionOps};
use crate::sessions::{Accelerator, ServerSession, WatchdogInfo};

use super::{ALLOCATION_HANG, MRuntime, MockBackend, UNAVAILABLE_ANSWER, mock_gpu, mock_vram};

pub(super) struct MockOps<'a> {
    pub(super) m: &'a MockBackend,
    pub(super) account: AccountId,
    /// Watchdog starts are restarts (`MockFailures::watchdog_restart_fails` applies).
    pub(super) restart: bool,
}

impl ProvisionOps for MockOps<'_> {
    fn sessions(&self, _: &CancelToken) -> Result<Vec<ServerSession>> {
        let w = self.m.w();
        Ok(w.runtimes
            .iter()
            .filter(|r| r.account == self.account)
            .map(|r| ServerSession {
                name: r.name.clone(),
                endpoint: r.endpoint.clone(),
                hardware: r.hardware(),
                accelerator: Some(r.accelerator),
                shape: if r.high_mem {
                    "High-RAM".into()
                } else {
                    "Standard".into()
                },
                variant: if r.accelerator.is_gpu() {
                    "GPU"
                } else if r.accelerator.is_tpu() {
                    "TPU"
                } else {
                    "DEFAULT"
                }
                .into(),
                status: None,
            })
            .collect())
    }

    fn create(
        &self,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<()> {
        let hangs = self.m.w().failures.allocation_hangs.contains(&accelerator);
        if hangs {
            if let Err(e) = self.m.cfg.clock.sleep(ALLOCATION_HANG, cancel) {
                // Killed mid-request, which Colab still answered with a VM.
                self.m.add_unmanaged_runtime(&self.account, accelerator);
                return Err(e);
            }
            return Err(Error::new(ErrorKind::AllocationTimeout).detail(
                "ReadTimeout: HTTPSConnectionPool(host='colab.research.google.com', port=443): Read timed out. (read timeout=120)",
            ));
        }
        let refused = {
            let w = self.m.w();
            w.failures.unavailable.contains(&accelerator) && w.unavailable_left > 0
        };
        if refused {
            self.m.cfg.clock.sleep(UNAVAILABLE_ANSWER, cancel)?;
            let mut w = self.m.w();
            if w.unavailable_left != u32::MAX {
                w.unavailable_left = w.unavailable_left.saturating_sub(1);
            }
            return Err(Error::new(ErrorKind::AcceleratorUnavailable)
                .with("accelerator", accelerator.as_str())
                .detail("ColabRequestError: Failed to issue request POST https://colab.research.google.com/tun/m/assign: Service Unavailable"));
        }
        self.m.step(cancel)?;
        let now = self.m.now_();
        let mut w = self.m.w();
        if w.failures.not_entitled.contains(&accelerator) {
            return Err(
                Error::new(ErrorKind::NotEntitled).with("accelerator", accelerator.as_str())
            );
        }
        w.settle(now);
        let vram = if accelerator == Accelerator::A100 {
            let seq = w.failures.a100_vram_sequence.clone();
            let v = seq
                .get(w.a100_attempt)
                .or(seq.last())
                .copied()
                .unwrap_or(40_960);
            w.a100_attempt += 1;
            Some(v)
        } else {
            mock_vram(accelerator)
        };
        let endpoint = w.endpoint();
        let region = w.region();
        w.runtimes.push(MRuntime {
            account: self.account.clone(),
            endpoint,
            name: Some(name.to_owned()),
            accelerator,
            // The real backend asks for high memory only where Colab has that shape.
            high_mem: high_mem && accelerator.supports_high_mem(),
            vram_mib: vram,
            region,
            watchdog_alive: false,
            cli_session: None,
        });
        Ok(())
    }

    fn probe(&self, name: &str, cancel: &CancelToken) -> Result<Hardware> {
        self.m.step(cancel)?;
        let w = self.m.w();
        let r = w
            .runtime(&self.account, name)
            .ok_or_else(|| Error::new(ErrorKind::SessionGone))?;
        Ok(Hardware {
            gpu: mock_gpu(r.accelerator, r.vram_mib),
            vram_mib: r.vram_mib,
        })
    }

    fn stop(&self, name: &str, _: &CancelToken) -> Result<StopOutcome> {
        let now = self.m.now_();
        let mut w = self.m.w();
        w.settle(now);
        let before = w.runtimes.len();
        w.runtimes.retain(|r| !r.is(&self.account, name));
        Ok(if w.runtimes.len() < before {
            StopOutcome::Terminated
        } else {
            StopOutcome::NotFound
        })
    }

    fn reap(&self, endpoint: &str, _: &CancelToken) -> Result<bool> {
        let mut w = self.m.w();
        let before = w.runtimes.len();
        w.runtimes
            .retain(|r| !(r.account == self.account && r.endpoint == endpoint));
        Ok(w.runtimes.len() < before)
    }

    fn start_watchdog(
        &self,
        name: &str,
        policy: &GuardPolicy,
        cancel: &CancelToken,
    ) -> Result<Option<WatchdogInfo>> {
        self.m.step(cancel)?;
        let now = self.m.now_();
        let mut w = self.m.w();
        if self.restart && w.failures.watchdog_restart_fails {
            return Err(Error::new(ErrorKind::Other).detail("the watchdog process is not running"));
        }
        let rt = w
            .runtime_mut(&self.account, name)
            .ok_or_else(|| Error::new(ErrorKind::SessionGone))?;
        rt.watchdog_alive = true;
        Ok(Some(WatchdogInfo {
            deadline: policy.max_runtime.map(|d| now + d),
            idle_timeout: policy.idle_timeout,
            cancelled: false,
            armed: true,
        }))
    }

    fn gate(&self) -> &AllocationGate {
        &self.m.allocations
    }
}
