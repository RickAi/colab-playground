//! Hardware targeting with retry.
//!
//! Colab picks the concrete machine (an A100 may be 40 GB or 80 GB), so the
//! loop is: `new` → probe hardware via `colab exec` → keep it if it meets the
//! spec, otherwise `stop`, wait, retry. The loop is written against
//! [`ProvisionOps`] so the real backend and the mock share it exactly.
//!
//! Safety properties:
//!
//! * A cancelled `colab new` is killed: Colab may never answer it, and the
//!   CLI then waits two minutes before giving up. The request may still
//!   allocate a VM (recorded by name if the CLI got the reply just before the
//!   kill, or a `[?]` assignment otherwise), so the account is checked right
//!   away (unless another start's request is open) and again after
//!   [`KILL_SETTLE`], and whatever appeared by then is stopped or reaped. A
//!   cancellation that lands after `new` returned stops its VM.
//! * After a failed `new`, any VM it allocated anyway is stopped (by name) or
//!   reaped (by endpoint, for `[?]` assignments that appeared during it). A
//!   `new` that timed out or got no answer gets the same two looks as a kill.
//!   The account is listed before every request, so a runtime opened elsewhere
//!   (in the browser, another tool) while provisioning waits is never taken for
//!   one a request got.
//! * A request Colab answers with "no free machine" got nothing: there is
//!   nothing to clean up, and it is not an attempt. The same attempt asks again
//!   while the wait stays within `max_wait`, so no VM is billed while it waits.
//! * Every stop is confirmed with `colab sessions`; an unverifiable release is
//!   reported as [`ErrorKind::OrphanSuspected`] instead of being ignored.
//! * `NotEntitled` (and auth/installation problems) abort immediately.
//! * Starts run side by side, but a failed one looks for what it left only
//!   while no other start's request is open ([`AllocationGate`]).

use std::collections::BTreeSet;
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::allocations::{AllocationGate, Cleanup};
use crate::cli::StopOutcome;
use crate::clock::{CancelToken, Clock, serde_dur};
use crate::error::{Error, ErrorKind, Result};
use crate::guard::GuardPolicy;
use crate::sessions::{
    Accelerator, MIB_PER_GIB, ServerSession, WatchdogInfo, validate_session_name,
};

/// Hard cap on attempts (a safety limit, not a user default).
pub const MAX_ATTEMPTS_CAP: u32 = 8;

pub const WATCHDOG_ATTEMPTS: u32 = 3;

/// How long provisioning waits after killing `colab new` before it checks the
/// account a second time for a VM that request allocated anyway. An answered
/// request takes about 3 s; the CLI itself waits 10 s before re-checking a
/// request that got no answer.
pub const KILL_SETTLE: Duration = Duration::from_secs(10);

/// Caps how many sessions the app keeps on one account, so a retry loop can
/// never fan out into many billed VMs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionLimit {
    /// `max_concurrent_sessions` (user-editable, default 2).
    pub max_concurrent: u32,
    /// Names of the other starts of this app under way. Each holds a place
    /// until its runtime is listed under its name, and then counts as that.
    pub starting: Vec<String>,
}

impl Default for SessionLimit {
    fn default() -> Self {
        crate::defaults::Defaults::default().session_limit()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnExhausted {
    #[default]
    StopAndFail,
    /// Keep the last VM even though it is below spec.
    KeepLast,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvisionSpec {
    /// Session name (must not exist yet).
    pub name: String,
    pub accelerator: Accelerator,
    /// Request the high-RAM shape.
    pub high_mem: bool,
    /// Minimum GPU memory, e.g. `Some(70_000)` to insist on an 80 GB A100.
    pub min_vram_mib: Option<u32>,
    /// Attempts (pre-filled from `Defaults`, clamped to 1..=8).
    pub max_attempts: u32,
    /// Wait between attempts, and between requests while waiting for a free machine
    /// (pre-filled from `Defaults`).
    #[serde(with = "serde_dur")]
    pub retry_delay: Duration,
    /// How long to keep asking while Colab has no free machine with the accelerator
    /// (pre-filled from `Defaults`; zero fails on the first such answer). No request goes
    /// out after it; the answer to the last one can come about 30 s later.
    #[serde(default, with = "serde_dur")]
    pub max_wait: Duration,
    pub on_exhausted: OnExhausted,
    /// Cost limits; also configures the VM watchdog.
    pub guard: GuardPolicy,
}

impl ProvisionSpec {
    /// A spec for `name` on `accelerator`, everything else from `defaults`.
    pub fn new(
        name: impl Into<String>,
        accelerator: Accelerator,
        defaults: &crate::defaults::Defaults,
    ) -> Self {
        ProvisionSpec {
            accelerator,
            ..defaults.provision_spec(name)
        }
    }

    pub fn validate(&self) -> Result<()> {
        validate_session_name(&self.name)?;
        if self.min_vram_mib.is_some_and(|m| m > 0) && !self.accelerator.is_gpu() {
            return Err(Error::invalid(
                "min_vram_mib",
                "a VRAM minimum needs a GPU accelerator",
            ));
        }
        Ok(())
    }

    /// `max_attempts` clamped to `1..=MAX_ATTEMPTS_CAP`, or `0` for unlimited retries.
    pub fn attempts(&self) -> u32 {
        if self.max_attempts == 0 {
            0
        } else {
            self.max_attempts.clamp(1, MAX_ATTEMPTS_CAP)
        }
    }

    fn min_vram(&self) -> Option<u32> {
        self.min_vram_mib.filter(|m| *m > 0)
    }

    /// The GPU memory sizes (GiB) a runtime started with this spec can end up with: those that
    /// meet the minimum, or all of them when the last attempt keeps a smaller one, or when none
    /// meets it (each attempt runs on what it got until it is given back).
    pub fn possible_vram_gib(&self) -> Vec<u32> {
        let sizes = self.accelerator.vram_choices_gib();
        let meet: Vec<u32> = sizes
            .iter()
            .copied()
            .filter(|gib| self.min_vram().is_none_or(|min| gib * MIB_PER_GIB >= min))
            .collect();
        if meet.is_empty() || self.on_exhausted == OnExhausted::KeepLast {
            sizes.to_vec()
        } else {
            meet
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hardware {
    /// GPU name from `nvidia-smi` (`None` on CPU/TPU or if probing failed).
    pub gpu: Option<String>,
    /// Total GPU memory in MiB.
    pub vram_mib: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ProvisionEvent {
    /// `colab new` is running.
    Allocating {
        /// 1-based attempt.
        attempt: u32,
        max_attempts: u32,
    },
    /// Until this (or `AllocationFailed`) arrives, Colab has not answered the
    /// request; the hardware probe comes after it.
    Allocated {
        /// Attempt.
        attempt: u32,
    },
    /// `colab new` failed (retryable unless followed by `Failed`).
    AllocationFailed {
        attempt: u32,
        error: Error,
    },
    /// Colab answered that it has no free machine with `accelerator`, so the request got
    /// nothing. The same attempt asks again after the retry delay.
    WaitingForCapacity {
        attempt: u32,
        accelerator: Accelerator,
        /// Requests Colab answered this way so far.
        refused: u32,
        /// Since the first of them was sent.
        #[serde(with = "serde_dur")]
        waited: Duration,
        #[serde(with = "serde_dur")]
        max_wait: Duration,
    },
    Probed {
        attempt: u32,
        gpu: Option<String>,
        vram_mib: Option<u32>,
    },
    Rejected {
        attempt: u32,
        gpu: Option<String>,
        vram_mib: Option<u32>,
        min_vram_mib: u32,
    },
    /// A VM is being stopped (rejected, cancelled, or cleanup).
    Releasing {
        attempt: u32,
    },
    /// `colab new` was killed by a cancel: checking whether the request
    /// allocated a VM anyway (any found is reported as `OrphanDetected`).
    Reconciling {
        /// Attempt.
        attempt: u32,
    },
    /// An unnamed assignment appeared after a failed `new`.
    OrphanDetected {
        endpoint: String,
        released: bool,
    },
    Retrying {
        /// The upcoming attempt.
        attempt: u32,
        /// Delay in seconds.
        delay_secs: u64,
    },
    WatchdogStarted {
        /// Its deadline (local clock), if any.
        #[serde(with = "crate::clock::serde_secs::option")]
        deadline: Option<SystemTime>,
    },
    /// The VM watchdog could not be started; the session is only protected
    /// by the app-side guard while the app runs.
    WatchdogFailed {
        error: Error,
    },
    Ready {
        name: String,
        gpu: Option<String>,
        vram_mib: Option<u32>,
        /// Kept although below spec (`OnExhausted::KeepLast`).
        below_spec: bool,
    },
    Failed {
        error: Error,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProvisionOutcome {
    pub name: String,
    pub hardware: Hardware,
    pub attempts: u32,
    /// Kept although below spec.
    pub below_spec: bool,
    /// Watchdog state (`None` if not started or failed).
    pub watchdog: Option<WatchdogInfo>,
    /// When the kept VM was allocated.
    #[serde(with = "crate::clock::serde_secs")]
    pub started_at: SystemTime,
}

/// The side effects [`provision`] needs.
pub trait ProvisionOps {
    /// `colab sessions` for the active account.
    fn sessions(&self, cancel: &CancelToken) -> Result<Vec<ServerSession>>;
    /// `colab new`.
    fn create(
        &self,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<()>;
    /// Probe GPU name and memory with `colab exec`.
    fn probe(&self, name: &str, cancel: &CancelToken) -> Result<Hardware>;
    /// `colab stop`.
    fn stop(&self, name: &str, cancel: &CancelToken) -> Result<StopOutcome>;
    /// Release an unnamed assignment by endpoint; `Ok(true)` if released.
    fn reap(&self, endpoint: &str, cancel: &CancelToken) -> Result<bool>;
    fn start_watchdog(
        &self,
        name: &str,
        policy: &GuardPolicy,
        cancel: &CancelToken,
    ) -> Result<Option<WatchdogInfo>>;
    /// Shared by every start of the backend.
    fn gate(&self) -> &AllocationGate;
}

fn aborts_immediately(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotEntitled
            | ErrorKind::AuthRequired
            | ErrorKind::KeyringUnavailable
            | ErrorKind::NotInstalled
            | ErrorKind::InvalidInput
            | ErrorKind::OrphanSuspected
            | ErrorKind::WslUnavailable
            | ErrorKind::Unsupported
    )
}

/// Starts the VM watchdog of `name` for `policy`, up to [`WATCHDOG_ATTEMPTS`]
/// times; returns the last error when every attempt failed. Provisioning
/// starts it this way, and so does setting an auto-stop on a runtime whose
/// watchdog is not running. Not cancellable, so the caller always gets the
/// start's own reply, the only word on whether the runtime has its stop.
pub fn start_watchdog(
    ops: &dyn ProvisionOps,
    name: &str,
    policy: &GuardPolicy,
) -> Result<Option<WatchdogInfo>> {
    let nc = CancelToken::new();
    let mut last = Error::new(ErrorKind::Other);
    for _ in 0..WATCHDOG_ATTEMPTS {
        match ops.start_watchdog(name, policy, &nc) {
            Ok(w) => return Ok(w),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// Stops `name` and confirms it is gone from `colab sessions`.
pub fn release(ops: &dyn ProvisionOps, name: &str) -> Result<()> {
    let nc = CancelToken::new();
    let mut last_err = None;
    for _ in 0..2 {
        if let Err(e) = ops.stop(name, &nc) {
            if e.kind == ErrorKind::SessionGone {
                // Already gone locally; still verify on the server below.
            } else {
                last_err = Some(e);
            }
        }
        match ops.sessions(&nc) {
            Ok(list) if !list.iter().any(|s| s.name.as_deref() == Some(name)) => return Ok(()),
            Ok(_) => {}
            Err(e) => last_err = Some(e),
        }
    }
    Err(Error::new(ErrorKind::OrphanSuspected)
        .with("name", name)
        .detail(
            last_err
                .map(|e| e.to_string())
                .unwrap_or_else(|| "still listed after stop".into()),
        ))
}

/// Cleans up after a failed `colab new`: stops a VM recorded under `name` and
/// reaps `[?]` assignments that were not present before.
///
/// Another start's runtime is unnamed while its request is open, so this
/// waits until none is ([`AllocationGate`]). What may be this start's is
/// decided before the wait: a runtime that turned up only during it, as one
/// opened in the browser does, is never taken for a leftover.
fn cleanup_failed_create(
    ops: &dyn ProvisionOps,
    name: &str,
    before: &BTreeSet<String>,
    events: &dyn Fn(ProvisionEvent),
) -> Result<()> {
    let (alone, mine) = match ops.gate().try_clean_up() {
        Some(alone) => (alone, Mine::All),
        None => {
            // Only narrows what may be this start's, so a failure must not keep the
            // runtime recorded under its name from being stopped after the wait.
            let mine = match listed_for_cleanup(ops) {
                Ok(list) => Mine::Listed(new_unnamed(&list, before)),
                Err(e) => Mine::Unknown(e),
            };
            (ops.gate().clean_up(), mine)
        }
    };
    release_leftovers(&alone, ops, name, before, &mine, events)
}

/// Which of the unnamed runtimes that were not listed before the request a
/// cleanup takes for what the request got.
enum Mine {
    /// Every one: no other start's request was open.
    All,
    /// Those listed before the cleanup waited for the open requests.
    Listed(BTreeSet<String>),
    /// None, as that listing failed: each one is reported instead.
    Unknown(Error),
}

/// Stops a VM recorded under `name` and reaps the unnamed runtimes that were
/// not listed before and are `mine`.
fn release_leftovers(
    _alone: &Cleanup<'_>,
    ops: &dyn ProvisionOps,
    name: &str,
    before: &BTreeSet<String>,
    mine: &Mine,
    events: &dyn Fn(ProvisionEvent),
) -> Result<()> {
    let list = listed_for_cleanup(ops)?;
    if list.iter().any(|s| s.name.as_deref() == Some(name)) {
        release(ops, name)?;
    }
    let nc = CancelToken::new();
    for endpoint in new_unnamed(&list, before) {
        match mine {
            Mine::All => {}
            Mine::Listed(mine) if mine.contains(&endpoint) => {}
            Mine::Listed(_) => continue,
            Mine::Unknown(e) => {
                events(ProvisionEvent::OrphanDetected {
                    endpoint: endpoint.clone(),
                    released: false,
                });
                return Err(e.clone().with("endpoint", &endpoint));
            }
        }
        let released = ops.reap(&endpoint, &nc).unwrap_or(false);
        events(ProvisionEvent::OrphanDetected {
            endpoint: endpoint.clone(),
            released,
        });
        if !released {
            return Err(Error::new(ErrorKind::OrphanSuspected).with("endpoint", &endpoint));
        }
    }
    Ok(())
}

/// Asked twice, as a cleanup that cannot list the account stops nothing, not
/// even a runtime recorded under the start's name.
fn listed_for_cleanup(ops: &dyn ProvisionOps) -> Result<Vec<ServerSession>> {
    let nc = CancelToken::new();
    ops.sessions(&nc)
        .or_else(|_| ops.sessions(&nc))
        .map_err(|e| {
            Error::new(ErrorKind::OrphanSuspected)
                .detail(format!("could not verify after a failed `colab new`: {e}"))
        })
}

fn new_unnamed(list: &[ServerSession], before: &BTreeSet<String>) -> BTreeSet<String> {
    list.iter()
        .filter(|s| s.name.is_none() && !before.contains(&s.endpoint))
        .map(|s| s.endpoint.clone())
        .collect()
}

/// Cleans up after a `colab new` whose request was abandoned without an answer
/// (killed by a cancel or at its time limit, or given up by the CLI). The
/// request may still get a VM up to [`KILL_SETTLE`] later, so the account is
/// looked at right away and again then; what turns up after that is not this
/// request's. While another start's request is open the first look is skipped:
/// nothing could be released before that request returns, and waiting for it
/// first would move the second look past the wait, where a runtime opened in
/// the browser meanwhile would be taken for this request's. Neither the wait
/// nor the looks can be cancelled.
fn cleanup_killed_create(
    ops: &dyn ProvisionOps,
    name: &str,
    before: &BTreeSet<String>,
    clock: &dyn Clock,
    events: &dyn Fn(ProvisionEvent),
) -> Result<()> {
    if let Some(alone) = ops.gate().try_clean_up() {
        release_leftovers(&alone, ops, name, before, &Mine::All, events)?;
    }
    let _ = clock.sleep(KILL_SETTLE, &CancelToken::new());
    cleanup_failed_create(ops, name, before, events)
}

/// Runs the provisioning loop. Emits every step through `events`; also emits
/// `Failed` before returning an error (except for cancellation).
///
/// Named sessions already on the account plus the other starts in
/// `limit.starting` must stay below `limit.max_concurrent`, otherwise
/// `SessionLimitReached` is returned before anything is created. (`[?]`
/// runtimes the app did not create do not count; a rejected VM is released
/// before the next attempt.)
pub fn provision(
    ops: &dyn ProvisionOps,
    spec: &ProvisionSpec,
    limit: SessionLimit,
    clock: &dyn Clock,
    cancel: &CancelToken,
    events: &dyn Fn(ProvisionEvent),
) -> Result<ProvisionOutcome> {
    let result = run(ops, spec, limit, clock, cancel, events);
    if let Err(e) = &result
        && e.kind != ErrorKind::Cancelled
    {
        events(ProvisionEvent::Failed { error: e.clone() });
    }
    result
}

fn run(
    ops: &dyn ProvisionOps,
    spec: &ProvisionSpec,
    limit: SessionLimit,
    clock: &dyn Clock,
    cancel: &CancelToken,
    events: &dyn Fn(ProvisionEvent),
) -> Result<ProvisionOutcome> {
    spec.validate()?;
    let max = spec.attempts();
    let name = spec.name.as_str();
    cancel.check()?;
    let existing = ops.sessions(cancel)?;
    if existing.iter().any(|s| s.name.as_deref() == Some(name)) {
        return Err(
            Error::invalid("name", "a session with this name already exists").with("value", name),
        );
    }
    let named: BTreeSet<&str> = existing.iter().filter_map(|s| s.name.as_deref()).collect();
    let others = limit
        .starting
        .iter()
        .filter(|other| !named.contains(other.as_str()))
        .count();
    if (named.len() + others) as u32 >= limit.max_concurrent.max(1) {
        return Err(Error::new(ErrorKind::SessionLimitReached).with("limit", limit.max_concurrent));
    }
    let endpoints = |list: Vec<ServerSession>| -> BTreeSet<String> {
        list.into_iter().map(|s| s.endpoint).collect()
    };
    let mut before = endpoints(existing);
    // Whether `before` was listed since the last request.
    let mut listed = true;
    // When the first request Colab answered with "no free machine" was sent, and how many
    // requests it answered so.
    let mut waiting: Option<(SystemTime, u32)> = None;
    // That answer to the request before this one, while the attempt asks again.
    let mut refused_by: Option<Error> = None;
    let wait_to_retry = |attempt: u32| {
        events(ProvisionEvent::Retrying {
            attempt: attempt + 1,
            delay_secs: spec.retry_delay.as_secs(),
        });
        clock.sleep(spec.retry_delay, cancel)
    };
    let give_back = |attempt: u32| {
        events(ProvisionEvent::Releasing { attempt });
        release(ops, name)
    };
    let give_back_if_cancelled = |attempt: u32| {
        if cancel.is_cancelled() {
            give_back(attempt)?;
            return Err(Error::cancelled());
        }
        Ok(())
    };

    let unlimited = max == 0;
    let mut attempt = 1u32;
    loop {
        let is_last = !unlimited && attempt >= max;
        cancel.check()?;
        if !listed {
            let list = ops.sessions(cancel)?;
            if list.iter().any(|s| s.name.as_deref() == Some(name)) {
                // Another start took the name meanwhile (this one's own runtime is released
                // and confirmed gone before it asks again): asking under it would overwrite
                // that runtime's record and leave it billing without one.
                return Err(
                    Error::invalid("name", "a session with this name already exists")
                        .with("value", name),
                );
            }
            before = endpoints(list);
        }
        listed = false;
        let refused = refused_by.take();
        let check_wait = || -> Result<()> {
            if let (Some(answer), Some((since, _))) = (&refused, waiting)
                && clock.now().duration_since(since).unwrap_or_default() >= spec.max_wait
            {
                events(ProvisionEvent::AllocationFailed {
                    attempt,
                    error: answer.clone(),
                });
                return Err(answer.clone());
            }
            Ok(())
        };
        // The listing may have taken the wait past its end.
        check_wait()?;
        events(ProvisionEvent::Allocating {
            attempt,
            max_attempts: max,
        });
        let (asked_at, created) = {
            let _open = ops.gate().open(cancel)?;
            // So may another start's cleanup, which keeps the gate closed while it runs.
            check_wait()?;
            (
                clock.now(),
                ops.create(name, spec.accelerator, spec.high_mem, cancel),
            )
        };
        if let Err(e) = created {
            if e.kind == ErrorKind::Cancelled {
                events(ProvisionEvent::Reconciling { attempt });
                cleanup_killed_create(ops, name, &before, clock, events)?;
                return Err(e);
            }
            if e.kind == ErrorKind::AcceleratorUnavailable {
                // Colab answered, so the request got nothing: no assignment ever turned up
                // after such an answer (2026-11-16 to 2026-12-05, neither the CLI's look by
                // notebook nor a later listing). A runtime that showed up meanwhile was
                // opened elsewhere.
                let (since, refused) = waiting.get_or_insert((asked_at, 0));
                *refused += 1;
                let waited = clock.now().duration_since(*since).unwrap_or_default();
                if waited.saturating_add(spec.retry_delay) >= spec.max_wait {
                    events(ProvisionEvent::AllocationFailed {
                        attempt,
                        error: e.clone(),
                    });
                    return Err(e);
                }
                events(ProvisionEvent::WaitingForCapacity {
                    attempt,
                    accelerator: spec.accelerator,
                    refused: *refused,
                    waited,
                    max_wait: spec.max_wait,
                });
                clock.sleep(spec.retry_delay, cancel)?;
                refused_by = Some(e);
                continue;
            }
            events(ProvisionEvent::AllocationFailed {
                attempt,
                error: e.clone(),
            });
            if matches!(e.kind, ErrorKind::Timeout | ErrorKind::AllocationTimeout) {
                // Killed at the CLI call's own time limit, or the CLI gave up on a request
                // Colab never answered: either may still get a VM after the first look.
                cleanup_killed_create(ops, name, &before, clock, events)?;
            } else {
                cleanup_failed_create(ops, name, &before, events)?;
            }
            if aborts_immediately(e.kind) || is_last {
                return Err(e);
            }
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            wait_to_retry(attempt)?;
            attempt += 1;
            continue;
        }
        events(ProvisionEvent::Allocated { attempt });
        let started_at = clock.now();
        give_back_if_cancelled(attempt)?;

        let hardware = match ops.probe(name, cancel) {
            Ok(hw) => hw,
            Err(e) if e.kind == ErrorKind::Cancelled => {
                give_back(attempt)?;
                return Err(e);
            }
            Err(e) if e.kind == ErrorKind::SessionGone => {
                events(ProvisionEvent::AllocationFailed {
                    attempt,
                    error: e.clone(),
                });
                events(ProvisionEvent::Releasing { attempt });
                release(ops, name)?;
                if is_last {
                    return Err(e);
                }
                wait_to_retry(attempt)?;
                attempt += 1;
                continue;
            }
            // Unknown hardware: acceptable only without a VRAM requirement.
            Err(_) => Hardware::default(),
        };
        events(ProvisionEvent::Probed {
            attempt,
            gpu: hardware.gpu.clone(),
            vram_mib: hardware.vram_mib,
        });

        let meets = match spec.min_vram() {
            None => true,
            Some(min) => hardware.vram_mib.is_some_and(|v| v >= min),
        };
        let below_spec = !meets;
        if !meets {
            let min = spec.min_vram().unwrap_or(0);
            events(ProvisionEvent::Rejected {
                attempt,
                gpu: hardware.gpu.clone(),
                vram_mib: hardware.vram_mib,
                min_vram_mib: min,
            });
            let keep = is_last && spec.on_exhausted == OnExhausted::KeepLast;
            if !keep {
                give_back(attempt)?;
                if is_last {
                    return Err(Error::new(ErrorKind::ProvisionExhausted)
                        .with("attempts", max)
                        .with("gpu", hardware.gpu.clone().unwrap_or_default())
                        .with(
                            "vram_mib",
                            hardware.vram_mib.map(|v| v.to_string()).unwrap_or_default(),
                        ));
                }
                wait_to_retry(attempt)?;
                attempt += 1;
                continue;
            }
        }

        give_back_if_cancelled(attempt)?;
        let watchdog = if spec.guard.needs_watchdog() {
            match start_watchdog(ops, name, &spec.guard) {
                Ok(w) => {
                    events(ProvisionEvent::WatchdogStarted {
                        deadline: w.as_ref().and_then(|w| w.deadline),
                    });
                    w
                }
                Err(e) => {
                    events(ProvisionEvent::WatchdogFailed { error: e });
                    None
                }
            }
        } else {
            None
        };
        give_back_if_cancelled(attempt)?;
        events(ProvisionEvent::Ready {
            name: name.to_owned(),
            gpu: hardware.gpu.clone(),
            vram_mib: hardware.vram_mib,
            below_spec,
        });
        return Ok(ProvisionOutcome {
            name: name.to_owned(),
            hardware,
            attempts: attempt,
            below_spec,
            watchdog,
            started_at,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::ManualClock;
    use crate::defaults::Defaults;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::sync::mpsc;

    /// Scripted fake: each `create` pops a behaviour.
    #[derive(Default)]
    struct Fake {
        creates: RefCell<VecDeque<std::result::Result<u32, ErrorKind>>>,
        orphan_on_fail: bool,
        live: RefCell<Vec<ServerSession>>,
        log: RefCell<Vec<String>>,
        stop_fails: bool,
        cancel_on_probe: Option<CancelToken>,
        /// The probe finds no session under the name, as when the CLI lost its record of it.
        probe_gone: bool,
        /// The user cancels while `colab new` waits for Colab, and the host kills it.
        cancel_on_create: Option<CancelToken>,
        /// The Nth `sessions` call (1-based) is the first to list an unnamed VM that a
        /// killed `colab new` got after all.
        orphan_on_listing: Option<usize>,
        vram: RefCell<Option<u32>>,
        /// The next N watchdog starts fail.
        watchdog_failures: RefCell<u32>,
        /// The user cancels as Colab answers that no machine is free.
        cancel_on_refusal: Option<CancelToken>,
        /// The Nth `sessions` call (1-based) is the first to list another start's runtime
        /// under the name being started.
        taken_on_listing: Option<usize>,
        /// Every `sessions` call moves this clock on by this much.
        slow_listing: Option<(ManualClock, Duration)>,
        gate: AllocationGate,
    }

    fn sess(name: Option<&str>, ep: &str) -> ServerSession {
        ServerSession {
            name: name.map(str::to_owned),
            endpoint: ep.into(),
            hardware: "A100".into(),
            accelerator: Some(Accelerator::A100),
            shape: "Standard".into(),
            variant: "GPU".into(),
            status: None,
        }
    }

    impl ProvisionOps for Fake {
        fn sessions(&self, _: &CancelToken) -> Result<Vec<ServerSession>> {
            self.log.borrow_mut().push("sessions".into());
            let listings = self
                .log
                .borrow()
                .iter()
                .filter(|l| *l == "sessions")
                .count();
            if self.orphan_on_listing == Some(listings) {
                self.live.borrow_mut().push(sess(None, "late-orphan"));
            }
            if self.taken_on_listing == Some(listings) {
                self.live.borrow_mut().push(sess(Some("llm"), "theirs"));
            }
            if let Some((clock, takes)) = &self.slow_listing {
                clock.advance(*takes);
            }
            Ok(self.live.borrow().clone())
        }
        fn create(&self, name: &str, _: Accelerator, _: bool, cancel: &CancelToken) -> Result<()> {
            self.log.borrow_mut().push("create".into());
            if let Some(c) = &self.cancel_on_create {
                c.cancel();
                assert!(cancel.is_cancelled(), "`colab new` runs under the cancel");
                if self.orphan_on_fail {
                    self.live.borrow_mut().push(sess(None, "orphan-1"));
                }
                return Err(Error::cancelled());
            }
            match self
                .creates
                .borrow_mut()
                .pop_front()
                .expect("unexpected create")
            {
                Ok(vram) => {
                    *self.vram.borrow_mut() = Some(vram);
                    self.live
                        .borrow_mut()
                        .push(sess(Some(name), &format!("ep-{}", self.log.borrow().len())));
                    Ok(())
                }
                Err(kind) => {
                    if self.orphan_on_fail {
                        self.live.borrow_mut().push(sess(None, "orphan-1"));
                    }
                    if kind == ErrorKind::AcceleratorUnavailable
                        && let Some(c) = &self.cancel_on_refusal
                    {
                        c.cancel();
                    }
                    Err(Error::new(kind))
                }
            }
        }
        fn probe(&self, _: &str, _: &CancelToken) -> Result<Hardware> {
            self.log.borrow_mut().push("probe".into());
            if let Some(c) = &self.cancel_on_probe {
                c.cancel();
            }
            if self.probe_gone {
                return Err(Error::new(ErrorKind::SessionGone));
            }
            Ok(Hardware {
                gpu: Some("NVIDIA A100-SXM4".into()),
                vram_mib: *self.vram.borrow(),
            })
        }
        fn stop(&self, name: &str, _: &CancelToken) -> Result<StopOutcome> {
            self.log.borrow_mut().push(format!("stop {name}"));
            if !self.stop_fails {
                self.live
                    .borrow_mut()
                    .retain(|s| s.name.as_deref() != Some(name));
            }
            Ok(StopOutcome::Terminated)
        }
        fn reap(&self, endpoint: &str, _: &CancelToken) -> Result<bool> {
            self.log.borrow_mut().push(format!("reap {endpoint}"));
            self.live.borrow_mut().retain(|s| s.endpoint != endpoint);
            Ok(true)
        }
        fn start_watchdog(
            &self,
            _: &str,
            _: &GuardPolicy,
            _: &CancelToken,
        ) -> Result<Option<WatchdogInfo>> {
            self.log.borrow_mut().push("watchdog".into());
            let mut failures = self.watchdog_failures.borrow_mut();
            if *failures > 0 {
                *failures -= 1;
                return Err(Error::new(ErrorKind::Other).detail("not running"));
            }
            Ok(Some(WatchdogInfo {
                deadline: None,
                idle_timeout: None,
                cancelled: false,
                armed: true,
            }))
        }
        fn gate(&self) -> &AllocationGate {
            &self.gate
        }
    }

    /// What a start does in [`a_start_fails_beside_another`].
    enum Role {
        /// Gets a runtime that stays unnamed until `record` says the CLI may record it.
        Gets {
            assigned: mpsc::Sender<()>,
            record: mpsc::Receiver<()>,
        },
        /// Says it is asking, then fails with `kind` once `other` says the other start has
        /// its runtime. With `recorded`, the CLI recorded a runtime under its name first, as
        /// when Colab answered just before the kill.
        Fails {
            kind: ErrorKind,
            recorded: bool,
            asking: mpsc::Sender<()>,
            other: mpsc::Receiver<()>,
        },
    }

    /// One start on an account that other starts of the same app share.
    struct Racer<'a> {
        role: Role,
        live: &'a std::sync::Mutex<Vec<ServerSession>>,
        reaped: &'a std::sync::Mutex<Vec<String>>,
        gate: &'a AllocationGate,
        /// Told after each listing.
        listed: Option<mpsc::Sender<()>>,
        /// These listings (1-based) fail.
        broken_listings: &'a [usize],
        listings: std::cell::Cell<usize>,
    }

    impl ProvisionOps for Racer<'_> {
        fn sessions(&self, _: &CancelToken) -> Result<Vec<ServerSession>> {
            let list = self.live.lock().unwrap().clone();
            if let Some(listed) = &self.listed {
                let _ = listed.send(());
            }
            self.listings.set(self.listings.get() + 1);
            if self.broken_listings.contains(&self.listings.get()) {
                return Err(Error::new(ErrorKind::Other).detail("`colab sessions` failed"));
            }
            Ok(list)
        }
        fn create(&self, name: &str, _: Accelerator, _: bool, _: &CancelToken) -> Result<()> {
            match &self.role {
                Role::Gets { assigned, record } => {
                    self.live.lock().unwrap().push(sess(None, "ep-other"));
                    assigned.send(()).unwrap();
                    record.recv().unwrap();
                    for s in self.live.lock().unwrap().iter_mut() {
                        if s.endpoint == "ep-other" {
                            s.name = Some(name.to_owned());
                        }
                    }
                    Ok(())
                }
                Role::Fails {
                    kind,
                    recorded,
                    asking,
                    other,
                } => {
                    asking.send(()).unwrap();
                    other.recv().unwrap();
                    if *recorded {
                        self.live
                            .lock()
                            .unwrap()
                            .push(sess(Some(name), "ep-recorded"));
                    }
                    Err(Error::new(*kind))
                }
            }
        }
        fn probe(&self, _: &str, _: &CancelToken) -> Result<Hardware> {
            Ok(Hardware::default())
        }
        fn stop(&self, name: &str, _: &CancelToken) -> Result<StopOutcome> {
            self.live
                .lock()
                .unwrap()
                .retain(|s| s.name.as_deref() != Some(name));
            Ok(StopOutcome::Terminated)
        }
        fn reap(&self, endpoint: &str, _: &CancelToken) -> Result<bool> {
            self.reaped.lock().unwrap().push(endpoint.to_owned());
            self.live.lock().unwrap().retain(|s| s.endpoint != endpoint);
            Ok(true)
        }
        fn start_watchdog(
            &self,
            _: &str,
            _: &GuardPolicy,
            _: &CancelToken,
        ) -> Result<Option<WatchdogInfo>> {
            Ok(None)
        }
        fn gate(&self) -> &AllocationGate {
            self.gate
        }
    }

    /// A VM that an abandoned request got after all turns up while the start waits out
    /// [`KILL_SETTLE`].
    struct LateVm<'a> {
        clock: ManualClock,
        live: &'a std::sync::Mutex<Vec<ServerSession>>,
    }

    impl Clock for LateVm<'_> {
        fn now(&self) -> SystemTime {
            self.clock.now()
        }
        fn sleep(&self, duration: Duration, cancel: &CancelToken) -> Result<()> {
            if duration == KILL_SETTLE {
                self.live.lock().unwrap().push(sess(None, "ep-late"));
            }
            self.clock.sleep(duration, cancel)
        }
    }

    /// Also covers a runtime opened in the browser while the failed start waits for the other
    /// start's request: it is not one it may have left. A request abandoned without an answer
    /// gets a second look, which still finds the VM it got by then.
    #[test]
    fn a_failed_start_never_takes_another_starts_runtime_for_its_own() {
        for kind in [ErrorKind::Other, ErrorKind::Cancelled, ErrorKind::Timeout] {
            let race = a_start_fails_beside_another(kind, false, &[]);
            assert!(race.failed.is(kind), "{kind:?}: {:?}", race.failed);
            assert!(
                race.reaped_meanwhile.is_empty(),
                "{kind:?}: the other start's unnamed runtime was released: {:?}",
                race.reaped_meanwhile
            );
            let late: &[&str] = if kind == ErrorKind::Other {
                &[]
            } else {
                &["ep-late"]
            };
            assert_eq!(race.reaped, late, "{kind:?}");
            assert_eq!(
                race.left,
                ["second@ep-other", "?@ep-browser"],
                "{kind:?}: the other start's runtime and the one opened in the browser are left running"
            );
        }
    }

    /// The listing before the wait only narrows what may be the failed start's. When it
    /// fails, the runtime recorded under the start's name is still stopped after the wait,
    /// and the unnamed one that turned up is reported instead of taken.
    #[test]
    fn a_failed_listing_before_the_wait_still_stops_the_named_runtime() {
        // Listing 1 is the check before asking, 2 and 3 the look before the wait.
        let race = a_start_fails_beside_another(ErrorKind::Other, true, &[2, 3]);
        assert!(
            race.failed.is(ErrorKind::OrphanSuspected),
            "{:?}",
            race.failed
        );
        assert_eq!(race.failed.param("endpoint"), Some("ep-browser"));
        assert!(race.reaped.is_empty(), "{:?}", race.reaped);
        assert_eq!(
            race.left,
            ["second@ep-other", "?@ep-browser"],
            "the runtime under the failed start's name is stopped"
        );
    }

    /// A cancelled start whose listing after the wait fails once still stops the runtime
    /// recorded under its name and releases the VM its request got.
    #[test]
    fn a_listing_that_fails_once_is_asked_again() {
        // Listing 1 is the check before asking, 2 the look before the wait, 3 the one after.
        let race = a_start_fails_beside_another(ErrorKind::Cancelled, true, &[3]);
        assert!(race.failed.is(ErrorKind::Cancelled), "{:?}", race.failed);
        assert_eq!(race.reaped, ["ep-late"]);
        assert_eq!(
            race.left,
            ["second@ep-other", "?@ep-browser"],
            "the runtime under the cancelled start's name is stopped"
        );
    }

    /// What became of a start that failed while another start's request was open.
    struct Race {
        failed: Error,
        /// Reaped while the other start's request was still open.
        reaped_meanwhile: Vec<String>,
        reaped: Vec<String>,
        /// What runs on the account in the end, as `name@endpoint` (`?` when unnamed).
        left: Vec<String>,
    }

    /// A start fails with `kind` while another start's request is open. Once the failed
    /// start has listed the account, a runtime is opened in the browser; a VM that a request
    /// abandoned without an answer got turns up while it waits out [`KILL_SETTLE`].
    fn a_start_fails_beside_another(
        kind: ErrorKind,
        recorded: bool,
        broken_listings: &[usize],
    ) -> Race {
        let live = std::sync::Mutex::new(Vec::new());
        let reaped = std::sync::Mutex::new(Vec::new());
        let gate = AllocationGate::default();
        let (asking, asked) = mpsc::channel();
        let (go, other) = mpsc::channel();
        let (assigned, got) = mpsc::channel();
        let (written, record) = mpsc::channel();
        let (listed, looked) = mpsc::channel();
        let one_try = |name: &str| ProvisionSpec {
            max_attempts: 1,
            ..ProvisionSpec::new(name, Accelerator::T4, &crate::defaults::Defaults::default())
        };
        let start = |ops: &Racer<'_>, name: &str| {
            provision(
                ops,
                &one_try(name),
                SessionLimit::default(),
                &LateVm {
                    clock: ManualClock::fixed(),
                    live: ops.live,
                },
                &CancelToken::new(),
                &|_| {},
            )
        };
        std::thread::scope(|scope| {
            let (live, reaped, gate) = (&live, &reaped, &gate);
            let failing = scope.spawn(move || {
                let ops = Racer {
                    role: Role::Fails {
                        kind,
                        recorded,
                        asking,
                        other,
                    },
                    live,
                    reaped,
                    gate,
                    listed: Some(listed),
                    broken_listings,
                    listings: std::cell::Cell::new(0),
                };
                start(&ops, "first")
            });
            // The failing start listed the account before the other start's runtime existed.
            asked.recv().unwrap();
            while looked.try_recv().is_ok() {}
            let getting = scope.spawn(move || {
                let ops = Racer {
                    role: Role::Gets { assigned, record },
                    live,
                    reaped,
                    gate,
                    listed: None,
                    broken_listings: &[],
                    listings: std::cell::Cell::new(0),
                };
                start(&ops, "second")
            });
            got.recv().unwrap();
            go.send(()).unwrap();
            // The failed start looks at what it may have left before it waits, which
            // without that look happens only once the other start's request is over.
            let _ = looked.recv_timeout(Duration::from_secs(10));
            live.lock().unwrap().push(sess(None, "ep-browser"));
            // Long enough for the failed start to release what it found, had it not to wait.
            std::thread::sleep(Duration::from_millis(300));
            let reaped_meanwhile = reaped.lock().unwrap().clone();
            written.send(()).unwrap();
            let failed = failing.join().unwrap().unwrap_err();
            assert_eq!(getting.join().unwrap().unwrap().name, "second");
            Race {
                failed,
                reaped_meanwhile,
                reaped: reaped.lock().unwrap().clone(),
                left: live
                    .lock()
                    .unwrap()
                    .iter()
                    .map(|s| format!("{}@{}", s.name.as_deref().unwrap_or("?"), s.endpoint))
                    .collect(),
            }
        })
    }

    fn spec(min: Option<u32>, attempts: u32, on: OnExhausted) -> ProvisionSpec {
        ProvisionSpec {
            min_vram_mib: min,
            max_attempts: attempts,
            on_exhausted: on,
            ..ProvisionSpec::new(
                "llm",
                Accelerator::A100,
                &crate::defaults::Defaults::default(),
            )
        }
    }

    fn run_fake(
        f: &Fake,
        s: &ProvisionSpec,
        cancel: &CancelToken,
    ) -> (Result<ProvisionOutcome>, Vec<ProvisionEvent>, ManualClock) {
        let clock = ManualClock::fixed();
        let events = RefCell::new(Vec::new());
        let r = provision(f, s, SessionLimit::default(), &clock, cancel, &|e| {
            events.borrow_mut().push(e)
        });
        (r, events.into_inner(), clock)
    }

    #[test]
    fn retries_from_40_to_80_gb() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(40_960), Ok(81_920)])),
            ..Default::default()
        };
        let (r, ev, clock) = run_fake(
            &f,
            &spec(Some(70_000), 3, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        let out = r.unwrap();
        assert_eq!(out.attempts, 2);
        assert_eq!(out.hardware.vram_mib, Some(81_920));
        assert!(!out.below_spec);
        // Each answered `colab new` is reported before its hardware is probed.
        let steps: Vec<&str> = ev
            .iter()
            .filter_map(|e| match e {
                ProvisionEvent::Allocating { .. } => Some("allocating"),
                ProvisionEvent::Allocated { .. } => Some("allocated"),
                ProvisionEvent::Probed { .. } => Some("probed"),
                _ => None,
            })
            .collect();
        assert_eq!(
            steps,
            [
                "allocating",
                "allocated",
                "probed",
                "allocating",
                "allocated",
                "probed"
            ]
        );
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::Rejected { attempt: 1, .. }))
        );
        assert!(ev.iter().any(|e| matches!(
            e,
            ProvisionEvent::Retrying {
                attempt: 2,
                delay_secs: 20
            }
        )));
        assert!(matches!(ev.last(), Some(ProvisionEvent::Ready { .. })));
        assert_eq!(f.live.borrow().len(), 1, "the rejected VM was stopped");
        assert!(
            clock.now() > ManualClock::fixed().now(),
            "the retry delay used the injected clock"
        );
        assert!(f.log.borrow().contains(&"watchdog".to_owned()));
    }

    #[test]
    fn the_watchdog_start_is_retried_then_reported() {
        let watchdogs = |f: &Fake| f.log.borrow().iter().filter(|l| *l == "watchdog").count();
        let f = Fake {
            watchdog_failures: RefCell::new(2),
            ..Default::default()
        };
        let policy = GuardPolicy::default();
        let w = start_watchdog(&f, "s", &policy).unwrap();
        assert!(w.is_some_and(|w| w.armed));
        assert_eq!(watchdogs(&f), 3);

        let f = Fake {
            watchdog_failures: RefCell::new(WATCHDOG_ATTEMPTS),
            ..Default::default()
        };
        let err = start_watchdog(&f, "s", &policy).unwrap_err();
        assert_eq!(err.detail, "not running");
        assert_eq!(watchdogs(&f), WATCHDOG_ATTEMPTS as usize);

        // Provisioning keeps the session and reports that the stop is not on it.
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(15_360)])),
            watchdog_failures: RefCell::new(WATCHDOG_ATTEMPTS),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(
            &f,
            &spec(None, 1, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert_eq!(r.unwrap().watchdog, None);
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::WatchdogFailed { .. }))
        );
    }

    #[test]
    fn keep_last_returns_below_spec() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(40_960), Ok(40_960)])),
            ..Default::default()
        };
        let (r, _, _) = run_fake(
            &f,
            &spec(Some(70_000), 2, OnExhausted::KeepLast),
            &CancelToken::new(),
        );
        let out = r.unwrap();
        assert!(out.below_spec);
        assert_eq!(f.live.borrow().len(), 1);
    }

    #[test]
    fn stop_and_fail_leaves_nothing() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(40_960), Ok(40_960)])),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(
            &f,
            &spec(Some(70_000), 2, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::ProvisionExhausted));
        assert!(f.live.borrow().is_empty());
        assert!(matches!(ev.last(), Some(ProvisionEvent::Failed { .. })));
    }

    fn creates(f: &Fake) -> usize {
        f.log.borrow().iter().filter(|l| *l == "create").count()
    }

    #[test]
    fn not_entitled_aborts_without_retry() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Err(ErrorKind::NotEntitled)])),
            ..Default::default()
        };
        let (r, _, _) = run_fake(
            &f,
            &spec(None, 3, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::NotEntitled));
        assert_eq!(creates(&f), 1);
    }

    #[test]
    fn an_unanswered_request_is_another_attempt() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([
                Err(ErrorKind::AllocationTimeout),
                Ok(15_360),
            ])),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(
            &f,
            &spec(None, 3, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert_eq!(r.unwrap().attempts, 2);
        assert!(ev.iter().any(|e| matches!(
            e,
            ProvisionEvent::AllocationFailed { attempt: 1, error } if error.is(ErrorKind::AllocationTimeout)
        )));
    }

    fn waiting_spec(max_wait: Duration) -> ProvisionSpec {
        ProvisionSpec {
            max_wait,
            ..spec(None, 1, OnExhausted::StopAndFail)
        }
    }

    fn unavailable(n: usize) -> VecDeque<std::result::Result<u32, ErrorKind>> {
        std::iter::repeat_n(Err(ErrorKind::AcceleratorUnavailable), n).collect()
    }

    #[test]
    fn no_free_machine_is_waited_for_without_spending_attempts() {
        let mut answers = unavailable(2);
        answers.push_back(Ok(15_360));
        let f = Fake {
            creates: RefCell::new(answers),
            ..Default::default()
        };
        let (r, ev, clock) = run_fake(
            &f,
            &waiting_spec(Duration::from_secs(30 * 60)),
            &CancelToken::new(),
        );
        assert_eq!(r.unwrap().attempts, 1, "the one attempt got a machine");
        let delay = Defaults::default().retry_delay;
        let waits: Vec<(u32, Duration)> = ev
            .iter()
            .filter_map(|e| match e {
                ProvisionEvent::WaitingForCapacity {
                    attempt: 1,
                    accelerator: Accelerator::A100,
                    refused,
                    waited,
                    ..
                } => Some((*refused, *waited)),
                _ => None,
            })
            .collect();
        assert_eq!(waits, [(1, Duration::ZERO), (2, delay)]);
        assert!(
            !ev.iter()
                .any(|e| matches!(e, ProvisionEvent::AllocationFailed { .. }))
        );
        assert_eq!(clock.now(), ManualClock::fixed().now() + delay * 2);
        let log = f.log.borrow();
        assert!(
            !log.iter()
                .any(|l| l.starts_with("reap") || l.starts_with("stop"))
        );
        assert_eq!(
            log.iter().filter(|l| *l == "sessions").count(),
            3,
            "the account is listed before each request"
        );
    }

    #[test]
    fn waiting_ends_before_it_would_pass_max_wait() {
        let delay = Defaults::default().retry_delay;
        // Requests go out at 0, 1 and 2 delays; the next would go out as the wait ends.
        let f = Fake {
            creates: RefCell::new(unavailable(10)),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(&f, &waiting_spec(delay * 3), &CancelToken::new());
        assert!(r.unwrap_err().is(ErrorKind::AcceleratorUnavailable));
        assert_eq!(creates(&f), 3);
        assert!(matches!(
            ev.as_slice(),
            [
                ..,
                ProvisionEvent::AllocationFailed { attempt: 1, .. },
                ProvisionEvent::Failed { .. }
            ]
        ));

        // Without a wait the first such answer ends it.
        let f = Fake {
            creates: RefCell::new(unavailable(10)),
            ..Default::default()
        };
        let (r, _, _) = run_fake(&f, &waiting_spec(Duration::ZERO), &CancelToken::new());
        assert!(r.unwrap_err().is(ErrorKind::AcceleratorUnavailable));
        assert_eq!(creates(&f), 1);
    }

    #[test]
    fn a_runtime_opened_elsewhere_while_waiting_is_left_alone() {
        // The listing before the second request is the first to show a runtime opened in the
        // browser meanwhile; that request then goes unanswered.
        let mut answers = unavailable(1);
        answers.push_back(Err(ErrorKind::AllocationTimeout));
        let f = Fake {
            creates: RefCell::new(answers),
            orphan_on_listing: Some(2),
            ..Default::default()
        };
        let (r, _, _) = run_fake(
            &f,
            &waiting_spec(Duration::from_secs(30 * 60)),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::AllocationTimeout));
        assert!(!f.log.borrow().iter().any(|l| l.starts_with("reap")));
        assert!(f.live.borrow().iter().any(|s| s.endpoint == "late-orphan"));
    }

    #[test]
    fn a_name_another_start_took_while_waiting_ends_the_start() {
        // The listing before the second request is the first to show it.
        let f = Fake {
            creates: RefCell::new(unavailable(3)),
            taken_on_listing: Some(2),
            ..Default::default()
        };
        let (r, _, _) = run_fake(
            &f,
            &waiting_spec(Duration::from_secs(30 * 60)),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::InvalidInput));
        assert_eq!(creates(&f), 1, "nothing was asked for under the taken name");
        assert!(
            !f.log
                .borrow()
                .iter()
                .any(|l| l.starts_with("stop") || l.starts_with("reap"))
        );
        assert!(f.live.borrow().iter().any(|s| s.endpoint == "theirs"));
    }

    #[test]
    fn no_request_goes_out_once_the_wait_is_over() {
        // Listings take longer than the wait has left after the retry delay.
        let delay = Defaults::default().retry_delay;
        let clock = ManualClock::fixed();
        let f = Fake {
            creates: RefCell::new(unavailable(3)),
            slow_listing: Some((clock.clone(), delay + delay / 4)),
            ..Default::default()
        };
        let events = RefCell::new(Vec::new());
        let r = provision(
            &f,
            &waiting_spec(delay * 2),
            SessionLimit::default(),
            &clock,
            &CancelToken::new(),
            &|e| events.borrow_mut().push(e),
        );
        assert!(r.unwrap_err().is(ErrorKind::AcceleratorUnavailable));
        assert_eq!(creates(&f), 1);
        assert!(matches!(
            events.borrow().as_slice(),
            [
                ..,
                ProvisionEvent::AllocationFailed { attempt: 1, .. },
                ProvisionEvent::Failed { .. }
            ]
        ));
    }

    #[test]
    fn no_request_goes_out_once_the_wait_ends_behind_a_cleanup() {
        // The retry gets past the look before the gate, then waits there while another start
        // looks for what its request left, until the wait is over.
        let delay = Defaults::default().retry_delay;
        let told_within = Duration::from_secs(10);
        let clock = ManualClock::fixed();
        let f = Fake {
            creates: RefCell::new(unavailable(3)),
            ..Default::default()
        };
        let (tell, heard) = mpsc::channel();
        let (cleaning, cleanup_runs) = mpsc::channel();
        let events = RefCell::new(Vec::new());
        let r = std::thread::scope(|scope| {
            let gate = &f.gate;
            let other = clock.clone();
            scope.spawn(move || {
                // Begins as the first request is refused, so the retry finds it running.
                heard.recv_timeout(told_within).expect("refused");
                let cleanup = gate.clean_up();
                cleaning.send(()).expect("cleaning");
                // Ends once the retry is on its way to the gate and the wait is over.
                heard.recv_timeout(told_within).expect("asking again");
                other.advance(delay * 2);
                drop(cleanup);
            });
            provision(
                &f,
                &waiting_spec(delay * 2),
                SessionLimit::default(),
                &clock,
                &CancelToken::new(),
                &|e| {
                    match &e {
                        ProvisionEvent::WaitingForCapacity { .. } => {
                            tell.send(()).expect("refused");
                            cleanup_runs.recv_timeout(told_within).expect("cleaning");
                        }
                        ProvisionEvent::Allocating { .. } if creates(&f) == 1 => {
                            tell.send(()).expect("asking again");
                        }
                        _ => {}
                    }
                    events.borrow_mut().push(e)
                },
            )
        });
        assert!(r.unwrap_err().is(ErrorKind::AcceleratorUnavailable));
        assert_eq!(creates(&f), 1, "the retry was not sent");
        assert!(matches!(
            events.borrow().as_slice(),
            [
                ..,
                ProvisionEvent::AllocationFailed { attempt: 1, .. },
                ProvisionEvent::Failed { .. }
            ]
        ));
    }

    #[test]
    fn cancelling_while_waiting_leaves_nothing() {
        let cancel = CancelToken::new();
        let f = Fake {
            creates: RefCell::new(unavailable(1)),
            cancel_on_refusal: Some(cancel.clone()),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(&f, &waiting_spec(Duration::from_secs(30 * 60)), &cancel);
        assert!(r.unwrap_err().is(ErrorKind::Cancelled));
        assert!(f.live.borrow().is_empty());
        assert_eq!(creates(&f), 1);
        assert!(
            !ev.iter()
                .any(|e| matches!(e, ProvisionEvent::Failed { .. }))
        );
    }

    #[test]
    fn cancelling_during_create_kills_it_and_reaps_what_it_left() {
        let cancel = CancelToken::new();
        let f = Fake {
            cancel_on_create: Some(cancel.clone()),
            orphan_on_fail: true,
            ..Default::default()
        };
        let (r, ev, _) = run_fake(&f, &spec(None, 3, OnExhausted::StopAndFail), &cancel);
        assert!(r.unwrap_err().is(ErrorKind::Cancelled));
        assert!(f.live.borrow().is_empty(), "the cancel left a VM behind");
        assert!(f.log.borrow().contains(&"reap orphan-1".to_owned()));
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::Reconciling { attempt: 1 }))
        );
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::OrphanDetected { released: true, .. }))
        );
        assert!(!ev.iter().any(|e| matches!(
            e,
            ProvisionEvent::Failed { .. }
                | ProvisionEvent::AllocationFailed { .. }
                | ProvisionEvent::Retrying { .. }
        )));
        assert_eq!(f.log.borrow().iter().filter(|l| *l == "create").count(), 1);
    }

    #[test]
    fn a_vm_that_shows_up_after_the_kill_is_reaped_on_the_second_look() {
        let cancel = CancelToken::new();
        // Listing 1 is the check before creating, 2 the first look after the kill.
        let f = Fake {
            cancel_on_create: Some(cancel.clone()),
            orphan_on_listing: Some(3),
            ..Default::default()
        };
        let (r, ev, clock) = run_fake(&f, &spec(None, 3, OnExhausted::StopAndFail), &cancel);
        assert!(r.unwrap_err().is(ErrorKind::Cancelled));
        assert!(f.log.borrow().contains(&"reap late-orphan".to_owned()));
        assert!(f.live.borrow().is_empty(), "the late VM was left billing");
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::OrphanDetected { released: true, .. }))
        );
        assert_eq!(
            clock.now(),
            ManualClock::fixed().now() + KILL_SETTLE,
            "the second look waited on the injected clock"
        );
    }

    #[test]
    fn an_unanswered_or_timed_out_create_also_gets_a_second_look() {
        for kind in [ErrorKind::Timeout, ErrorKind::AllocationTimeout] {
            let f = Fake {
                creates: RefCell::new(VecDeque::from([Err(kind)])),
                orphan_on_listing: Some(3),
                ..Default::default()
            };
            let (r, _, _) = run_fake(
                &f,
                &spec(None, 1, OnExhausted::StopAndFail),
                &CancelToken::new(),
            );
            assert!(r.unwrap_err().is(kind));
            assert!(
                f.log.borrow().contains(&"reap late-orphan".to_owned()),
                "{kind:?}"
            );
            assert!(f.live.borrow().is_empty(), "{kind:?} left a VM billing");
        }
    }

    #[test]
    fn failed_create_reaps_new_orphans_then_retries() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([
                Err(ErrorKind::CapacityRefused),
                Ok(15_360),
            ])),
            orphan_on_fail: true,
            ..Default::default()
        };
        let (r, ev, _) = run_fake(
            &f,
            &spec(None, 3, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert!(r.is_ok());
        assert!(f.log.borrow().contains(&"reap orphan-1".to_owned()));
        assert!(
            ev.iter()
                .any(|e| matches!(e, ProvisionEvent::OrphanDetected { released: true, .. }))
        );
    }

    #[test]
    fn cancellation_after_create_releases_the_vm() {
        let cancel = CancelToken::new();
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(81_920)])),
            cancel_on_probe: Some(cancel.clone()),
            ..Default::default()
        };
        let (r, ev, _) = run_fake(&f, &spec(None, 3, OnExhausted::StopAndFail), &cancel);
        assert!(r.unwrap_err().is(ErrorKind::Cancelled));
        assert!(f.live.borrow().is_empty(), "cancellation left a VM behind");
        assert!(
            !ev.iter()
                .any(|e| matches!(e, ProvisionEvent::Failed { .. }))
        );
    }

    #[test]
    fn unverifiable_stop_is_reported() {
        let f = Fake {
            creates: RefCell::new(VecDeque::from([Ok(40_960)])),
            stop_fails: true,
            ..Default::default()
        };
        let (r, _, _) = run_fake(
            &f,
            &spec(Some(70_000), 1, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::OrphanSuspected));
    }

    #[test]
    fn a_runtime_the_probe_lost_is_released_before_the_next_attempt() {
        let gone = |stop_fails| Fake {
            creates: RefCell::new(VecDeque::from([Ok(40_960), Ok(40_960)])),
            probe_gone: true,
            stop_fails,
            ..Default::default()
        };
        let s = spec(None, 2, OnExhausted::StopAndFail);

        let f = gone(false);
        let (r, ev, _) = run_fake(&f, &s, &CancelToken::new());
        assert!(r.unwrap_err().is(ErrorKind::SessionGone));
        assert!(f.live.borrow().is_empty());
        let releases = |ev: &[ProvisionEvent]| {
            ev.iter()
                .filter(|e| matches!(e, ProvisionEvent::Releasing { .. }))
                .count()
        };
        assert_eq!(releases(&ev), 2, "each release is announced: {ev:?}");
        assert_eq!(f.log.borrow().iter().filter(|l| *l == "create").count(), 2);

        // Still listed after the stop: no second runtime under the same name, and the
        // error says one may be left.
        let f = gone(true);
        let (r, _, _) = run_fake(&f, &s, &CancelToken::new());
        assert!(r.unwrap_err().is(ErrorKind::OrphanSuspected));
        assert_eq!(f.log.borrow().iter().filter(|l| *l == "create").count(), 1);
    }

    #[test]
    fn session_cap_is_enforced_before_creating() {
        let f = Fake::default();
        f.live.borrow_mut().push(sess(Some("other"), "ep-o"));
        f.live.borrow_mut().push(sess(None, "browser"));
        let clock = ManualClock::fixed();
        let s = spec(None, 3, OnExhausted::StopAndFail);
        let limit = |starting: &[&str]| SessionLimit {
            max_concurrent: 2,
            starting: starting.iter().map(|name| (*name).to_owned()).collect(),
        };
        let err = provision(
            &f,
            &s,
            limit(&["pending"]),
            &clock,
            &CancelToken::new(),
            &|_| {},
        )
        .unwrap_err();
        assert!(err.is(ErrorKind::SessionLimitReached));
        assert_eq!(err.param("limit"), Some("2"));
        assert!(!f.log.borrow().contains(&"create".to_owned()));
        // The unmanaged `[?]` runtime does not count against the cap, and another start whose
        // runtime is listed under its name already counts once.
        f.creates.borrow_mut().push_back(Ok(15_360));
        assert!(
            provision(
                &f,
                &s,
                limit(&["other"]),
                &clock,
                &CancelToken::new(),
                &|_| {}
            )
            .is_ok()
        );
    }

    #[test]
    fn existing_name_and_bad_specs_are_refused() {
        let f = Fake::default();
        f.live.borrow_mut().push(sess(Some("llm"), "ep"));
        let (r, _, _) = run_fake(
            &f,
            &spec(None, 3, OnExhausted::StopAndFail),
            &CancelToken::new(),
        );
        assert!(r.unwrap_err().is(ErrorKind::InvalidInput));
        let mut s = ProvisionSpec::new(
            "cpu",
            Accelerator::None,
            &crate::defaults::Defaults::default(),
        );
        s.min_vram_mib = Some(1000);
        assert!(s.validate().is_err());
        s.max_attempts = 99;
        assert_eq!(s.attempts(), MAX_ATTEMPTS_CAP);
    }
}
