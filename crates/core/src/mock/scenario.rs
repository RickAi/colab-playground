//! What the mock simulates: its accounts and runtimes, the failures it injects and how it is
//! paced.

use std::sync::Arc;
use std::time::Duration;

use crate::clock::{Clock, ManualClock, SystemClock};
use crate::defaults::Defaults;
use crate::sessions::Accelerator;

use super::{LEFT_RUNNING_SESSION, LLAMA_CPP};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MockLoginFailure {
    CancelledBeforeUrl,
    InvalidCode,
    VerificationFailed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockFailures {
    /// `colab` is not installed (until `install_cli` succeeds).
    pub cli_missing: bool,
    /// `colab` is installed at `0.8.0` (below [`crate::cli::MIN_CLI_VERSION`]) until `install_cli`
    /// upgrades it.
    pub cli_outdated: bool,
    pub install_fails: bool,
    /// The install succeeds but puts `colab` in a folder outside `PATH`, so it stays missing.
    pub install_off_path: bool,
    pub keyring_unavailable: bool,
    pub login: Option<MockLoginFailure>,
    /// Accelerators the accounts are not entitled to.
    pub not_entitled: Vec<Accelerator>,
    /// Accelerators Colab never answers a request for: `colab new` waits
    /// [`ALLOCATION_HANG`] and fails with `AllocationTimeout`. Cancelled during
    /// that wait, the request still gets an unnamed VM that provisioning must
    /// clean up.
    pub allocation_hangs: Vec<Accelerator>,
    /// Accelerators Colab has no free machine with: a request waits [`UNAVAILABLE_ANSWER`]
    /// and fails with `AcceleratorUnavailable`, until `unavailable_requests` such answers were
    /// given (`u32::MAX`: always).
    pub unavailable: Vec<Accelerator>,
    pub unavailable_requests: u32,
    /// GPU memory of successive A100 allocations (the last value repeats).
    pub a100_vram_sequence: Vec<u32>,
    /// The first N tunnel connections fail with HTTP 429 (`u32::MAX`: always).
    pub ssh_busy_attempts: u32,
    /// A plugin run fails at this stage id.
    pub plugin_fail_stage: Option<String>,
    /// Code run on a runtime prints a traceback and exits with code 1 when it ends.
    pub code_fails: bool,
    /// Usage fetches fail (snapshots turn stale).
    pub usage_fetch_fails: bool,
    /// The CLI's credential slot holds a signed-in Google account that is not
    /// saved yet, so `accounts()` reports `unadopted` (and no active account)
    /// until `adopt_active_account`. Applied at construction and whenever the
    /// switch is turned on with [`MockBackend::set_failures`]; turning it off
    /// signs that credential out.
    ///
    /// [`MockBackend::set_failures`]: super::MockBackend::set_failures
    pub unadopted_slot: bool,
    /// An add-account flow was interrupted (as after a crash): the credential
    /// slot is empty with a backup pending, and the next `accounts()` restores
    /// it and reports `recovered_pending_add` once. Applied at construction and
    /// whenever the switch is turned on.
    pub interrupted_add: bool,
    /// The VM watchdog cannot be started again: setting an auto-stop on a
    /// runtime whose watchdog is not running (after a cancel) leaves the stop
    /// app-side only (`WatchdogInfo::armed` is false). Watchdogs started by
    /// provisioning, and extending one that runs, are not affected.
    pub watchdog_restart_fails: bool,
    /// The update check finds a newer release (the next patch version).
    pub update_available: bool,
    /// The update check fails (as if GitHub could not be reached).
    pub update_check_fails: bool,
    /// This copy cannot replace itself: the folder holding it is not writable.
    pub update_unsupported: bool,
    /// The update's download fails halfway (as if the connection dropped).
    pub update_download_fails: bool,
    /// The downloaded update fails its checksum check, so it is not installed.
    pub update_unverified: bool,
    /// Putting the update in place fails; the old version stays.
    pub update_install_fails: bool,
    /// A completed update asks to be started again, as a real one does
    /// (`Installed::relaunch`); `relaunch` then only counts. Off, the update reports that
    /// nothing was installed, so the interactive demo keeps running.
    pub update_relaunch: bool,
    /// Starting the updated version fails.
    pub update_relaunch_fails: bool,
    /// `switch_impact` cannot list the unmanaged runtimes either.
    pub runtimes_listing_fails: bool,
    /// The plugins directory holds [`UNLOADABLE_PLUGIN`], a folder whose manifest is for a newer
    /// `api` than this build. Applied at construction and whenever the switch changes.
    ///
    /// [`UNLOADABLE_PLUGIN`]: super::UNLOADABLE_PLUGIN
    pub plugin_unloadable: bool,
    /// Accounts (by email) whose runtimes cannot be listed: listings leave their runtimes out
    /// and report each account in `RuntimesView::errors`. Leaving such an account affects
    /// `switch_impact` as `runtimes_listing_fails` does.
    pub unlisted_accounts: Vec<String>,
    /// Colab does not get the first consent a run connecting Google Drive asks for, so the run
    /// asks again.
    pub drive_consent_missed: bool,
}

impl Default for MockFailures {
    fn default() -> Self {
        MockFailures {
            cli_missing: false,
            cli_outdated: false,
            install_fails: false,
            install_off_path: false,
            keyring_unavailable: false,
            login: None,
            not_entitled: vec![],
            allocation_hangs: vec![],
            unavailable: vec![],
            unavailable_requests: 0,
            a100_vram_sequence: vec![40_960, 81_920],
            ssh_busy_attempts: 0,
            plugin_fail_stage: None,
            code_fails: false,
            usage_fetch_fails: false,
            unadopted_slot: false,
            interrupted_add: false,
            watchdog_restart_fails: false,
            update_available: false,
            update_check_fails: false,
            update_unsupported: false,
            update_download_fails: false,
            update_unverified: false,
            update_install_fails: false,
            update_relaunch: false,
            update_relaunch_fails: false,
            runtimes_listing_fails: false,
            plugin_unloadable: false,
            unlisted_accounts: vec![],
            drive_consent_missed: false,
        }
    }
}

/// How long a simulated `colab new` waits for an answer that never comes
/// ([`MockFailures::allocation_hangs`]): the CLI's two-minute read timeout on its one request.
pub const ALLOCATION_HANG: Duration = Duration::from_secs(120);

/// When Colab answers that no machine is free ([`MockFailures::unavailable`]): about 30 s
/// after the request, as seen on G4 requests on 2026-12-05.
pub const UNAVAILABLE_ANSWER: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, PartialEq)]
pub struct MockAccount {
    pub email: String,
    /// Starting balance in compute units.
    pub balance_cu: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MockRuntime {
    /// Index into [`MockScenario::accounts`].
    pub account: usize,
    /// Local name (`None` = created in the browser or with the Colab CLI, unmanaged).
    pub name: Option<String>,
    /// Its name in the Colab CLI, for an unmanaged runtime a user started there.
    pub cli_name: Option<String>,
    pub accelerator: Accelerator,
    /// Tracked by the app (ledger entry with the default guard policy).
    pub managed: bool,
    /// A plugin (by id) the app started on it before this launch, with the run's endpoints on
    /// their default ports (managed runtimes only).
    pub run: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MockScenario {
    /// Saved accounts; the first is active. Empty = signed out.
    pub accounts: Vec<MockAccount>,
    pub runtimes: Vec<MockRuntime>,
}

impl MockScenario {
    /// Two accounts; on the active one two managed sessions (A100 + T4) and a
    /// runtime opened in the browser; one runtime on the second account.
    pub fn demo() -> Self {
        MockScenario {
            accounts: vec![
                MockAccount {
                    email: "ada@example.com".into(),
                    balance_cu: 87.5,
                },
                MockAccount {
                    email: "lin@example.com".into(),
                    balance_cu: 240.0,
                },
            ],
            runtimes: vec![
                MockRuntime {
                    account: 0,
                    name: Some("a100-7f3a".into()),
                    cli_name: None,
                    accelerator: Accelerator::A100,
                    managed: true,
                    run: None,
                },
                MockRuntime {
                    account: 0,
                    name: Some("t4-91c2".into()),
                    cli_name: None,
                    accelerator: Accelerator::T4,
                    managed: true,
                    run: None,
                },
                MockRuntime {
                    account: 0,
                    name: None,
                    cli_name: None,
                    accelerator: Accelerator::L4,
                    managed: false,
                    run: None,
                },
                MockRuntime {
                    account: 1,
                    name: Some("cpu-0b5e".into()),
                    cli_name: None,
                    accelerator: Accelerator::None,
                    managed: true,
                    run: None,
                },
            ],
        }
    }

    /// One account with two runtimes this app did not start: a T4 a user started with the
    /// Colab CLI and an L4 opened in the browser.
    pub fn outside() -> Self {
        MockScenario {
            accounts: vec![MockAccount {
                email: "ada@example.com".into(),
                balance_cu: 100.0,
            }],
            runtimes: vec![
                MockRuntime {
                    account: 0,
                    name: None,
                    cli_name: Some("finetune".into()),
                    accelerator: Accelerator::T4,
                    managed: false,
                    run: None,
                },
                MockRuntime {
                    account: 0,
                    name: None,
                    cli_name: None,
                    accelerator: Accelerator::L4,
                    managed: false,
                    run: None,
                },
            ],
        }
    }

    pub fn single() -> Self {
        MockScenario {
            accounts: vec![MockAccount {
                email: "ada@example.com".into(),
                balance_cu: 100.0,
            }],
            runtimes: vec![],
        }
    }

    /// One account with an A100 session the app started for a deployment of the bundled
    /// plugin before it was last closed: the deployment is picked up again on start.
    pub fn left_running() -> Self {
        let mut scenario = Self::single();
        scenario.runtimes.push(MockRuntime {
            account: 0,
            name: Some(LEFT_RUNNING_SESSION.into()),
            cli_name: None,
            accelerator: Accelerator::A100,
            managed: true,
            run: Some(LLAMA_CPP.into()),
        });
        scenario
    }

    /// No account yet (first run).
    pub fn signed_out() -> Self {
        MockScenario {
            accounts: vec![],
            runtimes: vec![],
        }
    }
}

#[derive(Clone)]
pub struct MockConfig {
    pub clock: Arc<dyn Clock>,
    /// Wait per simulated step (on `clock`).
    pub step_delay: Duration,
    pub failures: MockFailures,
    pub scenario: MockScenario,
    pub defaults: Defaults,
}

impl MockConfig {
    /// Instant: manual clock (returned for advancing), 5 s of virtual time per step.
    pub fn headless(scenario: MockScenario) -> (MockConfig, ManualClock) {
        let clock = ManualClock::fixed();
        (
            MockConfig {
                clock: Arc::new(clock.clone()),
                step_delay: Duration::from_secs(5),
                failures: MockFailures::default(),
                scenario,
                defaults: Defaults::default(),
            },
            clock,
        )
    }

    /// Human-paced: system clock, `step_delay` per step.
    pub fn interactive(step_delay: Duration) -> MockConfig {
        MockConfig {
            clock: Arc::new(SystemClock),
            step_delay,
            failures: MockFailures::default(),
            scenario: MockScenario::demo(),
            defaults: Defaults::default(),
        }
    }
}
