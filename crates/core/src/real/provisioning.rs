//! The steps of the provisioning loop ([`ProvisionOps`]) through the Colab CLI and the helper.

use crate::accounts::AccountId;
use crate::allocations::AllocationGate;
use crate::cli::{Cli, StopOutcome};
use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::guard::GuardPolicy;
use crate::paths::HostPath;
use crate::provision::{Hardware, ProvisionOps};
use crate::sessions::{ServerSession, WatchdogInfo};
use crate::vm::{self};
use crate::watchdog;

use super::Inner;

pub(super) struct RealOps<'a> {
    pub(super) inner: &'a Inner,
    pub(super) cli: &'a Cli,
    pub(super) account: AccountId,
    pub(super) state: HostPath,
    pub(super) scratch: HostPath,
}

impl ProvisionOps for RealOps<'_> {
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<ServerSession>> {
        self.cli.sessions(&self.state, cancel)
    }
    fn create(
        &self,
        name: &str,
        accelerator: crate::sessions::Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<()> {
        self.cli
            .new_session(&self.state, name, accelerator, high_mem, cancel)
    }
    fn probe(&self, name: &str, cancel: &CancelToken) -> Result<Hardware> {
        let v = self
            .cli
            .exec_json(&self.state, name, &[], vm::PROBE_HARDWARE, 120, cancel)?;
        Ok(vm::parse_hardware(&v))
    }
    fn stop(&self, name: &str, cancel: &CancelToken) -> Result<StopOutcome> {
        // A runtime being provisioned is listed with its name, so a forward can be open to it.
        let _closed = self.inner.tunnels.close_for_stop(&self.account, name);
        self.cli.stop(&self.state, name, cancel)
    }
    fn reap(&self, endpoint: &str, cancel: &CancelToken) -> Result<bool> {
        match self
            .inner
            .helper()?
            .unassign(&self.account, endpoint, cancel)
        {
            Ok(()) => Ok(true),
            Err(e) if e.kind == ErrorKind::SessionGone => Ok(false),
            Err(e) if e.kind == ErrorKind::UnsupportedCliVersion => {
                self.cli.reap_endpoint(&self.scratch, endpoint, cancel)
            }
            Err(e) => Err(e),
        }
    }
    fn start_watchdog(
        &self,
        name: &str,
        policy: &GuardPolicy,
        cancel: &CancelToken,
    ) -> Result<Option<WatchdogInfo>> {
        // Read before the call: a state guard taken inside the argument list
        // would stay locked for the whole remote execution.
        let grace = self.inner.st().defaults.winddown_grace;
        let v = self.cli.exec_json(
            &self.state,
            name,
            &watchdog::start_env(policy, grace, &[]),
            &watchdog::start_snippet(),
            120,
            cancel,
        )?;
        let reply = watchdog::parse_reply(&v, self.inner.now())?;
        if !reply.alive {
            return Err(Error::new(ErrorKind::Other).detail("the watchdog process is not running"));
        }
        if !reply.can_release {
            return Err(
                Error::new(ErrorKind::Other).detail("TBE_RUNTIME_ADDR is unknown on the VM")
            );
        }
        Ok(Some(reply.info))
    }
    fn gate(&self) -> &AllocationGate {
        &self.inner.allocations
    }
}
