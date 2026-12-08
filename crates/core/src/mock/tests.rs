use super::*;
use std::sync::mpsc;

use crate::clock::{Clock, ManualClock};
use crate::guard::Decision;
use crate::provision::{ProvisionEvent, ProvisionSpec};
use crate::tunnel::TunnelSpec;
use crate::vm::RunState;

fn mock(scenario: MockScenario) -> (MockBackend, ManualClock) {
    let (cfg, clock) = MockConfig::headless(scenario);
    (MockBackend::new(cfg), clock)
}

fn nc() -> CancelToken {
    CancelToken::new()
}

#[test]
fn reconciliation_precedes_usage_and_respects_listing_failures() {
    for guard in [false, true] {
        for per_account in [false, true] {
            let (m, _) = mock(MockScenario::demo());
            let (account, email) = {
                let mut w = m.w();
                let account = w.active.clone().unwrap();
                let email = w.email(&account).unwrap();
                let endpoint = w
                    .ledger
                    .entries()
                    .iter()
                    .find(|e| e.account == account)
                    .unwrap()
                    .endpoint
                    .clone()
                    .unwrap();
                w.runtimes.retain(|r| r.endpoint != endpoint);
                (account, email)
            };
            m.set_failures(MockFailures {
                runtimes_listing_fails: !per_account,
                unlisted_accounts: if per_account { vec![email] } else { vec![] },
                ..Default::default()
            });
            let refresh = || {
                if guard {
                    m.guard_poll(&nc()).unwrap().usage
                } else {
                    m.refresh_usage(&[], &nc()).unwrap()
                }
            };
            let views = refresh();
            let view = views.iter().find(|v| v.account == account).unwrap();
            assert!(!view.snapshot.unwrap().stale);
            assert!(!view.ownership_verified);
            assert_eq!(m.w().live_names(&account).len(), 2);
            m.set_failures(MockFailures::default());
            let views = refresh();
            let view = views.iter().find(|v| v.account == account).unwrap();
            assert!(view.ownership_verified);
            assert_eq!(view.unmanaged_runtimes, 1);
            assert_eq!(m.w().live_names(&account).len(), 1);
        }
    }
}

#[test]
fn reconciliation_backfills_but_does_not_invent_missing_identities() {
    let (m, _) = mock(MockScenario::demo());
    let mut w = m.w();
    let account = w.active.clone().unwrap();
    let entry = w
        .ledger
        .entries()
        .iter()
        .find(|e| e.account == account)
        .unwrap()
        .clone();
    w.ledger
        .update(&account, &entry.name, |e| e.endpoint = None)
        .unwrap();
    assert!(w.reconcile(&account, m.now_()).0);
    assert_eq!(
        w.ledger.live(&account, &entry.name).unwrap().endpoint,
        entry.endpoint
    );
    w.ledger
        .update(&account, &entry.name, |e| e.endpoint = None)
        .unwrap();
    w.runtimes
        .retain(|r| r.endpoint != entry.endpoint.as_deref().unwrap());
    assert!(!w.reconcile(&account, m.now_()).0);
    assert!(w.ledger.live(&account, &entry.name).is_some());
}

#[test]
fn a_session_without_an_endpoint_ends_once_no_runtime_could_be_it() {
    let (m, _) = mock(MockScenario::demo());
    let (active, other) = {
        let w = m.w();
        (w.accounts[0].id.clone(), w.accounts[1].id.clone())
    };
    let lose = |account: &AccountId, name: &str| {
        let mut w = m.w();
        let endpoint = w
            .ledger
            .live(account, name)
            .unwrap()
            .endpoint
            .clone()
            .unwrap();
        w.ledger
            .update(account, name, |e| e.endpoint = None)
            .unwrap();
        w.runtimes.retain(|r| r.endpoint != endpoint);
    };
    let verified = |views: &[AccountUsageView], account: &AccountId| {
        views
            .iter()
            .find(|v| &v.account == account)
            .unwrap()
            .ownership_verified
    };

    lose(&other, "cpu-0b5e");
    assert!(m.remove_account(&other, &nc()).is_err());
    let report = m.guard_poll(&nc()).unwrap();
    let cpu = RuntimeRef {
        account: other.clone(),
        endpoint: String::new(),
        name: Some("cpu-0b5e".into()),
    };
    assert_eq!(report.vanished, [cpu]);
    assert!(verified(&report.usage, &other));
    m.remove_account(&other, &nc()).unwrap();

    lose(&active, "t4-91c2");
    let views = m.refresh_usage(&[], &nc()).unwrap();
    assert!(m.w().ledger.live(&active, "t4-91c2").is_some());
    assert!(!verified(&views, &active), "the browser's L4 could be it");
    let browser = {
        let w = m.w();
        let r = w
            .runtimes
            .iter()
            .find(|r| r.account == active && r.name.is_none())
            .unwrap();
        RuntimeRef {
            account: active.clone(),
            endpoint: r.endpoint.clone(),
            name: None,
        }
    };
    m.stop_session(&browser, StopOptions::default(), &nc())
        .unwrap();
    let views = m.refresh_usage(&[], &nc()).unwrap();
    assert!(m.w().ledger.live(&active, "t4-91c2").is_none());
    assert!(verified(&views, &active));
}

#[test]
fn a_guard_stop_without_an_endpoint_suspects_an_orphan_and_keeps_the_session() {
    let (m, clock) = mock(MockScenario::demo());
    let (account, endpoint, limit) = {
        let mut w = m.w();
        let account = w.active.clone().unwrap();
        let entry = w.ledger.live(&account, "t4-91c2").unwrap().clone();
        let endpoint = entry.endpoint.unwrap();
        w.ledger
            .update(&account, "t4-91c2", |e| e.endpoint = None)
            .unwrap();
        let runtime = w
            .runtimes
            .iter_mut()
            .find(|r| r.endpoint == endpoint)
            .unwrap();
        runtime.name = None;
        (account, endpoint, entry.policy.max_runtime.unwrap())
    };
    clock.advance(limit);
    let report = m.guard_poll(&nc()).unwrap();
    let decision = report
        .decisions
        .iter()
        .find(|d| d.session.name.as_deref() == Some("t4-91c2"))
        .unwrap();
    assert!(matches!(decision.decision, Decision::Stop(_)));
    assert!(!decision.stopped);
    let error = decision.error.as_ref().unwrap();
    assert!(error.is(ErrorKind::OrphanSuspected), "{error:?}");
    assert!(m.w().ledger.live(&account, "t4-91c2").is_some());
    let listed = m.runtimes(&nc()).unwrap().runtimes;
    assert!(listed.iter().any(|r| r.id.endpoint == endpoint));
}

#[test]
fn ownership_without_live_ledger_entries_does_not_need_a_listing() {
    for stopped in [false, true] {
        let mut scenario = if stopped {
            MockScenario::demo()
        } else {
            MockScenario::single()
        };
        if !stopped {
            scenario
                .runtimes
                .push(MockScenario::demo().runtimes[2].clone());
        }
        let (m, _) = mock(scenario);
        let account = {
            let mut w = m.w();
            let account = w.active.clone().unwrap();
            let names = w.live_names(&account);
            for name in names {
                w.ledger
                    .mark_stopped(&account, &name, m.now_(), StopReason::User)
                    .unwrap();
            }
            account
        };
        m.set_failures(MockFailures {
            runtimes_listing_fails: true,
            ..Default::default()
        });
        let views = m.refresh_usage(&[], &nc()).unwrap();
        let view = views.iter().find(|v| v.account == account).unwrap();
        assert!(view.ownership_verified);
        assert_eq!(view.unmanaged_runtimes, view.snapshot.unwrap().assignments);
        assert!(view.unmanaged_runtimes > 0);
    }
}

#[test]
fn demo_lists_two_accounts_managed_unmanaged_and_other_account_runtimes() {
    let (m, _) = mock(MockScenario::demo());
    let v = m.runtimes(&nc()).unwrap();
    assert_eq!(v.runtimes.len(), 4);
    assert_eq!(
        v.runtimes
            .iter()
            .filter(|r| r.on_active_account && r.managed)
            .count(),
        2
    );
    let unmanaged = v.runtimes.iter().find(|r| !r.managed).unwrap();
    assert!(unmanaged.id.name.is_none());
    let other = v.runtimes.iter().find(|r| !r.on_active_account).unwrap();
    // Anything listed can be stopped, on any account.
    m.stop_session(&unmanaged.id, StopOptions::default(), &nc())
        .unwrap();
    m.stop_session(&other.id, StopOptions::default(), &nc())
        .unwrap();
    assert_eq!(m.runtimes(&nc()).unwrap().runtimes.len(), 2);
    // Exec-style operations on another account need a switch.
    let err = m
        .extend_session(&other.id, Duration::from_secs(60), &nc())
        .unwrap_err();
    assert!(err.is(ErrorKind::AccountNotActive));
    assert_eq!(err.next_step, crate::error::NextStep::SwitchAccount);
}

#[test]
fn balance_burns_and_attribution_splits_two_sessions() {
    let (m, clock) = mock(MockScenario::demo());
    let first = m.refresh_usage(&[], &nc()).unwrap();
    let a = &first[0];
    let s = a.snapshot.unwrap();
    assert!((s.rate_cu_per_hour - (11.77 + 1.76 + 4.82)).abs() < 1e-9);
    assert_eq!(a.unmanaged_runtimes, 1, "the browser runtime is flagged");
    assert_eq!(a.session_rates.len(), 2);
    clock.advance(Duration::from_secs(3600));
    let later = m.refresh_usage(&[], &nc()).unwrap();
    assert!(later[0].snapshot.unwrap().balance_cu < s.balance_cu - 18.0);
    assert!(later[0].history.len() >= 2);
    assert!(later[0].eta.is_some());
    let f = MockFailures {
        usage_fetch_fails: true,
        ..Default::default()
    };
    m.set_failures(f);
    let stale = m.refresh_usage(&[], &nc()).unwrap();
    assert!(stale[0].snapshot.unwrap().stale);
}

#[test]
fn a_runtime_alone_on_its_account_measures_its_hardware() {
    let (m, clock) = mock(MockScenario::single());
    let start = |accelerator| {
        let spec = ProvisionSpec {
            accelerator,
            min_vram_mib: None,
            ..m.defaults().provision_spec(m.new_session_name(None))
        };
        let (tx, _rx) = mpsc::channel();
        m.provision(spec, tx, &nc()).unwrap().name
    };
    let rate = |accelerator| {
        m.measured_rates()
            .into_iter()
            .find(|r| r.matches(accelerator, false))
            .map(|r| r.reading)
    };
    assert!(m.measured_rates().is_empty());
    let t4 = start(Accelerator::T4);
    m.refresh_usage(&[], &nc()).unwrap();
    let measured = rate(Accelerator::T4).unwrap();
    assert_eq!(measured.cu_per_hour, mock_rate(Accelerator::T4));
    // A guard round reads usage too, and keeps what it measured.
    clock.advance(Duration::from_secs(60));
    m.guard_poll(&nc()).unwrap();
    assert!(rate(Accelerator::T4).unwrap().at > measured.at);

    // With two runtimes the account rate is the sum: neither is measured.
    start(Accelerator::A100);
    let before = rate(Accelerator::T4);
    clock.advance(Duration::from_secs(60));
    m.guard_poll(&nc()).unwrap();
    assert_eq!(rate(Accelerator::T4), before);
    assert_eq!(rate(Accelerator::A100), None);

    // The stopped session's reading stays; the one left alone is measured.
    let t4 = m
        .runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.as_deref() == Some(&t4))
        .unwrap();
    m.stop_session(&t4.id, StopOptions::default(), &nc())
        .unwrap();
    m.guard_poll(&nc()).unwrap();
    assert_eq!(rate(Accelerator::T4), before);
    assert_eq!(
        rate(Accelerator::A100).unwrap().cu_per_hour,
        mock_rate(Accelerator::A100)
    );
}

#[test]
fn a_session_left_alone_is_charged_what_the_account_burns() {
    let (m, clock) = mock(MockScenario::single());
    let start = |accelerator| {
        let spec = ProvisionSpec {
            accelerator,
            min_vram_mib: None,
            ..m.defaults().provision_spec(m.new_session_name(None))
        };
        let (tx, _rx) = mpsc::channel();
        m.provision(spec, tx, &nc()).unwrap().name
    };
    let runtime = |name: &str| {
        m.runtimes(&nc())
            .unwrap()
            .runtimes
            .into_iter()
            .find(|r| r.id.name.as_deref() == Some(name))
            .unwrap()
    };
    let rate = |name: &str| runtime(name).estimated_rate_cu_per_hour.unwrap();
    // An A100 and a T4 start between two readings, so they share the rise.
    m.refresh_usage(&[], &nc()).unwrap();
    let a100 = start(Accelerator::A100);
    let t4 = start(Accelerator::T4);
    m.refresh_usage(&[], &nc()).unwrap();
    let shared = (mock_rate(Accelerator::A100) + mock_rate(Accelerator::T4)) / 2.0;
    assert!((rate(&t4) - shared).abs() < 1e-9, "{}", rate(&t4));

    m.stop_session(&runtime(&a100).id, StopOptions::default(), &nc())
        .unwrap();
    for _ in 0..4 {
        m.refresh_usage(&[], &nc()).unwrap();
        clock.advance(Duration::from_secs(30));
    }
    assert!((rate(&t4) - shared).abs() < 1e-9, "{}", rate(&t4));
    m.refresh_usage(&[], &nc()).unwrap();
    assert_eq!(rate(&t4), mock_rate(Accelerator::T4));
}

#[test]
fn a_session_beside_a_measured_one_is_charged_what_the_account_burns_beyond_it() {
    let (m, clock) = mock(MockScenario::single());
    let start = |accelerator| {
        let spec = ProvisionSpec {
            accelerator,
            min_vram_mib: None,
            ..m.defaults().provision_spec(m.new_session_name(None))
        };
        let (tx, _rx) = mpsc::channel();
        m.provision(spec, tx, &nc()).unwrap().name
    };
    let runtime = |name: &str| {
        m.runtimes(&nc())
            .unwrap()
            .runtimes
            .into_iter()
            .find(|r| r.id.name.as_deref() == Some(name))
            .unwrap()
    };
    let rate = |name: &str| runtime(name).estimated_rate_cu_per_hour.unwrap();
    let hold = || {
        for _ in 0..4 {
            m.refresh_usage(&[], &nc()).unwrap();
            clock.advance(Duration::from_secs(30));
        }
        m.refresh_usage(&[], &nc()).unwrap();
    };
    // A T4 runs alone until it is measured.
    m.refresh_usage(&[], &nc()).unwrap();
    let t4 = start(Accelerator::T4);
    hold();
    // An A100 starts between the same two readings as a CPU in the
    // browser, so its estimate holds the CPU's rate too.
    let account = runtime(&t4).id.account;
    let cpu = m.add_unmanaged_runtime(&account, Accelerator::None);
    let a100 = start(Accelerator::A100);
    m.refresh_usage(&[], &nc()).unwrap();
    let both = mock_rate(Accelerator::A100) + mock_rate(Accelerator::None);
    assert!((rate(&a100) - both).abs() < 1e-9, "{}", rate(&a100));

    let browser = RuntimeRef {
        account,
        endpoint: cpu,
        name: None,
    };
    m.stop_session(&browser, StopOptions::default(), &nc())
        .unwrap();
    for _ in 0..4 {
        m.refresh_usage(&[], &nc()).unwrap();
        clock.advance(Duration::from_secs(30));
    }
    assert!((rate(&a100) - both).abs() < 1e-9, "{}", rate(&a100));
    m.refresh_usage(&[], &nc()).unwrap();
    let a100_rate = mock_rate(Accelerator::A100);
    assert!((rate(&a100) - a100_rate).abs() < 1e-9, "{}", rate(&a100));
    assert_eq!(rate(&t4), mock_rate(Accelerator::T4));
}

#[test]
fn provision_retries_to_80_gb_and_respects_the_session_cap() {
    let (m, _) = mock(MockScenario::single());
    let mut spec = m.defaults().provision_spec(m.new_session_name(None));
    spec.min_vram_mib = Some(70_000);
    let (tx, rx) = mpsc::channel();
    let out = m.provision(spec, tx, &nc()).unwrap();
    assert_eq!(out.attempts, 2);
    assert_eq!(out.hardware.vram_mib, Some(81_920));
    assert!(
        rx.try_iter()
            .any(|e| matches!(e, ProvisionEvent::Rejected { .. }))
    );
    let spec2 = m.defaults().provision_spec(m.new_session_name(Some("t4")));
    let (tx, _rx) = mpsc::channel();
    m.provision(
        ProvisionSpec {
            accelerator: Accelerator::T4,
            ..spec2
        },
        tx,
        &nc(),
    )
    .unwrap();
    let spec3 = m.defaults().provision_spec(m.new_session_name(None));
    let (tx, _rx) = mpsc::channel();
    assert!(
        m.provision(spec3, tx, &nc())
            .unwrap_err()
            .is(ErrorKind::SessionLimitReached)
    );
}

#[test]
fn provisioning_waits_while_no_machine_is_free() {
    let (m, clock) = mock(MockScenario::single());
    m.set_failures(MockFailures {
        unavailable: vec![Accelerator::G4],
        unavailable_requests: 2,
        ..Default::default()
    });
    let spec = ProvisionSpec {
        accelerator: Accelerator::G4,
        ..m.defaults().provision_spec(m.new_session_name(Some("g4")))
    };
    let start = clock.now();
    let (tx, rx) = mpsc::channel();
    let out = m.provision(spec.clone(), tx, &nc()).unwrap();
    assert_eq!(out.attempts, 1);
    let refused: Vec<u32> = rx
        .try_iter()
        .filter_map(|e| match e {
            ProvisionEvent::WaitingForCapacity { refused, .. } => Some(refused),
            _ => None,
        })
        .collect();
    assert_eq!(refused, [1, 2]);
    assert!(clock.now() >= start + UNAVAILABLE_ANSWER * 2 + spec.retry_delay * 2);

    // Without a wait the first answer ends it, and nothing is left running.
    m.set_failures(MockFailures {
        unavailable: vec![Accelerator::G4],
        unavailable_requests: u32::MAX,
        ..Default::default()
    });
    let spec = ProvisionSpec {
        max_wait: Duration::ZERO,
        name: m.new_session_name(Some("g4")),
        ..spec
    };
    let (tx, _rx) = mpsc::channel();
    let err = m.provision(spec, tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::AcceleratorUnavailable));
    assert_eq!(err.param("accelerator"), Some("G4"));
    assert_eq!(m.runtimes(&nc()).unwrap().runtimes.len(), 1);
}

#[test]
fn guard_warns_then_stops_as_usage_burns() {
    let (m, clock) = mock(MockScenario::single());
    let mut d = m.defaults();
    d.max_spend_cu = Some(10.0);
    d.max_runtime = None;
    m.set_defaults(d);
    let spec = ProvisionSpec {
        accelerator: Accelerator::H100,
        ..m.defaults().provision_spec("h100-test")
    };
    let (tx, _rx) = mpsc::channel();
    m.provision(spec, tx, &nc()).unwrap();
    m.guard_poll(&nc()).unwrap();
    clock.advance(Duration::from_secs(27 * 60)); // ≈ 8.2 CU at 18.3 CU/h
    let r = m.guard_poll(&nc()).unwrap();
    assert!(
        matches!(r.decisions[0].decision, Decision::Warn(_)),
        "{:?}",
        r.decisions
    );
    clock.advance(Duration::from_secs(10 * 60));
    let r = m.guard_poll(&nc()).unwrap();
    assert!(r.decisions[0].stopped, "{:?}", r.decisions);
    assert!(m.runtimes(&nc()).unwrap().runtimes.is_empty());
}

#[test]
fn login_flows_and_failures() {
    let (m, _) = mock(MockScenario::single());
    let flow = m.begin_add_account(&nc()).unwrap();
    assert!(flow.auth_url().starts_with("https://accounts.google.com/"));
    let acct = flow.submit_code("4/0Abc", &nc()).unwrap();
    assert_eq!(m.accounts(&nc()).unwrap().active, Some(acct.id));
    let mut f = MockFailures {
        login: Some(MockLoginFailure::InvalidCode),
        ..Default::default()
    };
    m.set_failures(f.clone());
    assert!(
        m.begin_add_account(&nc())
            .unwrap()
            .submit_code("bad", &nc())
            .unwrap_err()
            .is(ErrorKind::LoginInvalidCode)
    );
    f.login = Some(MockLoginFailure::CancelledBeforeUrl);
    m.set_failures(f);
    assert!(
        m.begin_add_account(&nc())
            .err()
            .unwrap()
            .is(ErrorKind::LoginCancelled)
    );
}

#[test]
fn cli_missing_install_and_failures() {
    let (cfg, _) = MockConfig::headless(MockScenario::signed_out());
    let mut cfg = cfg;
    cfg.failures.cli_missing = true;
    cfg.failures.install_fails = true;
    let m = MockBackend::new(cfg);
    assert!(m.accounts(&nc()).unwrap_err().is(ErrorKind::NotInstalled));
    assert!(m.probe(&nc()).unwrap().colab.is_none());
    let (tx, rx) = mpsc::channel();
    assert!(
        m.install_cli(InstallMethod::Uv, tx, &nc())
            .unwrap_err()
            .is(ErrorKind::InstallFailed)
    );
    assert!(rx.try_iter().count() >= 4);
    m.set_failures(MockFailures::default());
    let (tx, _rx) = mpsc::channel();
    m.install_cli(InstallMethod::Uv, tx, &nc()).unwrap();
    let v = m.accounts(&nc()).unwrap();
    assert!(v.accounts.is_empty() && v.active.is_none());
}

/// How long [`HeldRetry`] holds on its own, and how long the test waits for an event in
/// that time: well inside it, so nothing sent after the hold can be taken for one.
const HELD_AT_MOST: Duration = Duration::from_secs(60);
const TOLD_WITHIN: Duration = Duration::from_secs(10);

/// A clock that holds the wait before a retry until the test lets it go.
struct HeldRetry {
    inner: ManualClock,
    held: Duration,
    waiting: Mutex<mpsc::Sender<()>>,
    go: Mutex<mpsc::Receiver<()>>,
}

impl Clock for HeldRetry {
    fn now(&self) -> SystemTime {
        self.inner.now()
    }

    fn sleep(&self, duration: Duration, cancel: &CancelToken) -> Result<()> {
        if duration == self.held {
            let _ = self.waiting.lock().unwrap().send(());
            // Never forever: the test lets it go, or this gives up.
            let _ = self.go.lock().unwrap().recv_timeout(HELD_AT_MOST);
        }
        self.inner.sleep(duration, cancel)
    }
}

#[test]
fn a_plugin_run_reports_its_provisioning_while_it_happens() {
    let (cfg, clock) = MockConfig::headless(MockScenario::single());
    let held = Duration::from_secs(77);
    let (waiting, at_the_wait) = mpsc::channel();
    let (go, let_go) = mpsc::channel();
    let m = MockBackend::new(MockConfig {
        clock: Arc::new(HeldRetry {
            inner: clock,
            held,
            waiting: Mutex::new(waiting),
            go: Mutex::new(let_go),
        }),
        ..cfg
    });
    let mut spec = m.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        crate::plugins::InputValue::Text("bartowski/ScarletKc_ScarletKc-2.0-GGUF".into()),
    );
    if let RunTarget::Provision(p) = &mut spec.target {
        p.min_vram_mib = Some(70_000);
        p.retry_delay = held;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::scope(|scope| {
        let run = scope.spawn(|| m.run_plugin(spec, tx, &nc()));
        at_the_wait
            .recv_timeout(TOLD_WITHIN)
            .expect("the first GPU is too small, so the run waits to ask again");
        // Still waiting to ask again, and what happened so far is already out.
        let until = std::time::Instant::now() + TOLD_WITHIN;
        let next = || {
            let left = until.saturating_duration_since(std::time::Instant::now());
            rx.recv_timeout(left).ok()
        };
        let told = std::iter::from_fn(next).any(|event| {
            matches!(
                event,
                PluginRunEvent::Provision(ProvisionEvent::Retrying { .. })
            )
        });
        go.send(()).unwrap();
        assert!(told, "the retry is only reported once provisioning is over");
        assert_eq!(run.join().unwrap().unwrap().status.state, RunState::Ready);
    });
}

#[test]
fn a_name_that_is_being_started_is_not_started_twice() {
    let (cfg, clock) = MockConfig::headless(MockScenario::single());
    let held = Duration::from_secs(77);
    let (waiting, at_the_wait) = mpsc::channel();
    let (go, let_go) = mpsc::channel();
    let m = MockBackend::new(MockConfig {
        clock: Arc::new(HeldRetry {
            inner: clock,
            held,
            waiting: Mutex::new(waiting),
            go: Mutex::new(let_go),
        }),
        ..cfg
    });
    let defaults = Defaults::default();
    let slow = ProvisionSpec {
        min_vram_mib: Some(70_000),
        retry_delay: held,
        ..ProvisionSpec::new("train", Accelerator::A100, &defaults)
    };
    let (events, _) = mpsc::channel();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| m.provision(slow, events, &nc()));
        at_the_wait
            .recv_timeout(TOLD_WITHIN)
            .expect("the first GPU is too small, so the start waits to ask again");
        let (events, _) = mpsc::channel();
        let again = ProvisionSpec::new("train", Accelerator::T4, &defaults);
        let second = m.provision(again, events, &nc());
        go.send(()).unwrap();
        let error = second.expect_err("refused while the first one runs");
        assert!(error.is(ErrorKind::InvalidInput), "{error:?}");
        assert_eq!(first.join().unwrap().unwrap().name, "train");
    });
    assert!(
        m.w().starting.is_empty(),
        "no start is left marked as under way"
    );
}

#[test]
fn a_run_of_another_plugin_reports_none_of_the_llama_cpp_outputs() {
    let (m, _) = mock(MockScenario::single());
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        "api = 1\nid = \"images\"\nversion = \"0.1.0\"\n[name]\nen = \"Images\"\n\
             [[inputs]]\nid = \"repo\"\ntype = \"text\"\n[inputs.label]\nen = \"Repository\"\n\
             [run]\nscript = \"main.py\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("main.py"), "print('hi')\n").unwrap();
    let preview = m.inspect_plugin_folder(dir.path()).unwrap();
    m.install_plugin(&preview).unwrap();
    let mut spec = m.plugin_run_template("images").unwrap();
    spec.inputs.insert(
        "repo".into(),
        crate::plugins::InputValue::Text("someone/model".into()),
    );
    let (tx, _rx) = mpsc::channel();
    let out = m.run_plugin(spec, tx, &nc()).unwrap();
    assert_eq!(out.status.state, RunState::Ready);
    assert!(out.status.outputs.is_empty(), "{:?}", out.status.outputs);
}

fn install_drive_plugin(m: &MockBackend) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        "api = 1\nid = \"drive-demo\"\nversion = \"0.1.0\"\nneeds = [\"drive\"]\n\
             [name]\nen = \"Drive demo\"\n[run]\nscript = \"main.py\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("main.py"), "print('hi')\n").unwrap();
    let preview = m.inspect_plugin_folder(dir.path()).unwrap();
    m.install_plugin(&preview).unwrap();
}

#[test]
fn drive_is_connected_only_when_the_run_asks_and_waits_for_the_users_consent() {
    let (m, clock) = mock(MockScenario::single());
    install_drive_plugin(&m);
    let drive_steps = |rx: mpsc::Receiver<PluginRunEvent>| -> Vec<DriveStep> {
        rx.try_iter()
            .filter_map(|e| match e {
                PluginRunEvent::Drive { step, .. } => Some(step),
                _ => None,
            })
            .collect()
    };

    let (tx, rx) = mpsc::channel();
    let spec = m.plugin_run_template("drive-demo").unwrap();
    assert!(!spec.drive, "off until the user turns it on");
    m.run_plugin(spec, tx, &nc()).unwrap();
    assert!(drive_steps(rx).is_empty());

    // Nobody says access was allowed: the run gives up and stops the runtime it started.
    let mut spec = m.plugin_run_template("drive-demo").unwrap();
    spec.drive = true;
    let before = m.runtimes(&nc()).unwrap().runtimes.len();
    let started = clock.now();
    let (tx, rx) = mpsc::channel();
    let err = m.run_plugin(spec, tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::DriveNotConnected), "{err:?}");
    assert!(clock.now().duration_since(started).unwrap() > drive::CONSENT_WAIT);
    assert_eq!(
        drive_steps(rx),
        [
            DriveStep::Connecting,
            DriveStep::Consent {
                url: MOCK_DRIVE_CONSENT_URL.into()
            }
        ]
    );
    assert_eq!(m.runtimes(&nc()).unwrap().runtimes.len(), before);
    let account = m.accounts(&nc()).unwrap().active.unwrap();
    assert!(
        m.confirm_drive_access(&account, "anything").is_err(),
        "nothing waits"
    );
}

#[test]
fn quick_deploy_reaches_a_ready_endpoint_and_tunnel() {
    let (m, _) = mock(MockScenario::single());
    let mut spec = m.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        crate::plugins::InputValue::Text("bartowski/ScarletKc_ScarletKc-2.0-GGUF".into()),
    );
    if let RunTarget::Provision(p) = &mut spec.target {
        p.min_vram_mib = Some(70_000);
    }
    let (tx, rx) = mpsc::channel();
    let out = m.run_plugin(spec, tx, &nc()).unwrap();
    assert_eq!(out.status.state, RunState::Ready);
    assert_eq!(
        out.status.outputs["quant"], "Q8_0",
        "80 GB A100 after a retry gets Q8_0"
    );
    assert!(rx.try_iter().any(|e| matches!(
        e,
        PluginRunEvent::Provision(ProvisionEvent::Retrying { .. })
    )));
    let ep = &out.endpoints[0];
    let (tx, trx) = mpsc::channel();
    let id = m
        .open_tunnel(
            TunnelSpec {
                account: out.account.clone(),
                session: out.session.clone(),
                local_port: ep.remote_port,
                remote_port: ep.remote_port,
                health_path: ep.health.clone(),
            },
            tx,
        )
        .unwrap();
    assert!(trx.try_iter().any(|e| matches!(
        e,
        TunnelEvent::State {
            state: TunnelState::Up,
            ..
        }
    )));
    assert_eq!(m.tunnels()[0].id, id);
}

#[test]
fn plugin_failure_at_a_stage_stops_the_fresh_session_and_429_is_reported() {
    let (cfg, _) = MockConfig::headless(MockScenario::single());
    let mut cfg = cfg;
    cfg.failures.plugin_fail_stage = Some("download".into());
    cfg.failures.ssh_busy_attempts = 1;
    let m = MockBackend::new(cfg);
    let mut spec = m.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        crate::plugins::InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    let (tx, _rx) = mpsc::channel();
    let err = m.run_plugin(spec, tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::PluginRunFailed));
    assert_eq!(err.param("stage"), Some("download"));
    assert!(
        m.runtimes(&nc()).unwrap().runtimes.is_empty(),
        "no billed VM left behind"
    );
    // 429 on the first tunnel attempt.
    let spec = m.defaults().provision_spec("t");
    let (tx, _rx) = mpsc::channel();
    m.provision(
        ProvisionSpec {
            accelerator: Accelerator::T4,
            ..spec
        },
        tx,
        &nc(),
    )
    .unwrap();
    let acct = m.accounts(&nc()).unwrap().active.unwrap();
    let (tx, trx) = mpsc::channel();
    m.open_tunnel(
        TunnelSpec {
            account: acct,
            session: "t".into(),
            local_port: 18001,
            remote_port: 8000,
            health_path: None,
        },
        tx,
    )
    .unwrap();
    assert!(trx.try_iter().any(|e| matches!(e, TunnelEvent::State { state: TunnelState::Failed { ref error }, .. } if error.is(ErrorKind::SshBusy))));
}

#[test]
fn switch_impact_lists_tunnels_and_sessions() {
    let (m, _) = mock(MockScenario::demo());
    let accts = m.accounts(&nc()).unwrap();
    let other = accts.accounts[1].id.clone();
    let (tx, _rx) = mpsc::channel();
    m.open_tunnel(
        TunnelSpec {
            account: accts.accounts[0].id.clone(),
            session: "a100-7f3a".into(),
            local_port: 18000,
            remote_port: 8000,
            health_path: None,
        },
        tx,
    )
    .unwrap();
    let impact = m.switch_impact(&other).unwrap();
    assert_eq!(impact.tunnels_closing.len(), 1);
    assert_eq!(impact.sessions_left_running.len(), 2);
    m.switch_account(&other, &nc()).unwrap();
    assert!(m.tunnels().is_empty());
}

#[test]
fn pending_add_clears_the_slot_and_every_non_success_restores_it() {
    let (m, _) = mock(MockScenario::demo());
    let original = m.accounts(&nc()).unwrap().active.unwrap();
    // While a flow is alive the slot is empty; cancel restores it.
    let flow = m.begin_add_account(&nc()).unwrap();
    let mid = m.accounts(&nc()).unwrap();
    assert_eq!(mid.active, None);
    assert!(!mid.has_token && !mid.recovered_pending_add);
    assert!(
        m.begin_add_account(&nc())
            .err()
            .unwrap()
            .is(ErrorKind::AddInProgress)
    );
    flow.cancel().unwrap();
    assert_eq!(m.accounts(&nc()).unwrap().active.as_ref(), Some(&original));
    // Dropping the flow restores it too.
    drop(m.begin_add_account(&nc()).unwrap());
    assert_eq!(m.accounts(&nc()).unwrap().active.as_ref(), Some(&original));
    // A rejected code restores it.
    m.set_failures(MockFailures {
        login: Some(MockLoginFailure::InvalidCode),
        ..Default::default()
    });
    let err = m
        .begin_add_account(&nc())
        .unwrap()
        .submit_code("x", &nc())
        .unwrap_err();
    assert!(err.is(ErrorKind::LoginInvalidCode));
    assert_eq!(m.accounts(&nc()).unwrap().active.as_ref(), Some(&original));
    // Success replaces it.
    m.set_failures(MockFailures::default());
    let added = m
        .begin_add_account(&nc())
        .unwrap()
        .submit_code("4/ok", &nc())
        .unwrap();
    let v = m.accounts(&nc()).unwrap();
    assert_eq!(v.active, Some(added.id));
    assert_eq!(v.accounts.len(), 3);
}

#[test]
fn unadopted_slot_and_interrupted_add_scenarios() {
    let (cfg, _) = MockConfig::headless(MockScenario::single());
    let mut cfg = cfg;
    cfg.failures.unadopted_slot = true;
    let m = MockBackend::new(cfg);
    let v = m.accounts(&nc()).unwrap();
    assert!(v.unadopted && v.has_token && v.active.is_none());
    assert_eq!(v.active_email.as_deref(), Some(MOCK_UNADOPTED_EMAIL));
    let adopted = m.adopt_active_account(&nc()).unwrap();
    assert_eq!(adopted.email.as_deref(), Some(MOCK_UNADOPTED_EMAIL));
    let v = m.accounts(&nc()).unwrap();
    assert!(!v.unadopted && v.active == Some(adopted.id.clone()));

    // An interrupted add is rolled back on the next accounts() and reported once.
    m.set_failures(MockFailures {
        interrupted_add: true,
        ..Default::default()
    });
    let v = m.accounts(&nc()).unwrap();
    assert!(v.recovered_pending_add);
    assert_eq!(v.active, Some(adopted.id.clone()));
    assert!(!m.accounts(&nc()).unwrap().recovered_pending_add);

    let (cfg, _) = MockConfig::headless(MockScenario::single());
    let mut cfg = cfg;
    cfg.failures.interrupted_add = true;
    let m = MockBackend::new(cfg);
    let v = m.accounts(&nc()).unwrap();
    assert!(v.recovered_pending_add && v.active.is_some());
}

#[test]
fn every_failure_switch_flips_at_runtime() {
    let (m, _) = mock(MockScenario::single());
    let on = |f: MockFailures| m.set_failures(f);
    let off = || m.set_failures(MockFailures::default());
    let d = MockFailures::default;

    on(MockFailures {
        cli_missing: true,
        ..d()
    });
    assert!(m.accounts(&nc()).unwrap_err().is(ErrorKind::NotInstalled));
    assert!(m.probe(&nc()).unwrap().colab.is_none());
    off();
    assert!(m.accounts(&nc()).is_ok());
    assert!(m.probe(&nc()).unwrap().colab.is_some());

    on(MockFailures {
        install_fails: true,
        ..d()
    });
    let (tx, _rx) = mpsc::channel();
    assert!(
        m.install_cli(InstallMethod::Uv, tx, &nc())
            .unwrap_err()
            .is(ErrorKind::InstallFailed)
    );
    off();

    on(MockFailures {
        keyring_unavailable: true,
        ..d()
    });
    assert!(
        m.accounts(&nc())
            .unwrap_err()
            .is(ErrorKind::KeyringUnavailable)
    );
    assert!(!m.probe(&nc()).unwrap().keyring_ok);
    off();

    on(MockFailures {
        usage_fetch_fails: true,
        ..d()
    });
    m.refresh_usage(&[], &nc()).unwrap();
    off();
    assert!(
        !m.refresh_usage(&[], &nc()).unwrap()[0]
            .snapshot
            .unwrap()
            .stale
    );
    on(MockFailures {
        usage_fetch_fails: true,
        ..d()
    });
    assert!(
        m.refresh_usage(&[], &nc()).unwrap()[0]
            .snapshot
            .unwrap()
            .stale
    );
    off();

    on(MockFailures {
        login: Some(MockLoginFailure::VerificationFailed),
        ..d()
    });
    let err = m
        .begin_add_account(&nc())
        .unwrap()
        .submit_code("c", &nc())
        .unwrap_err();
    assert!(err.is(ErrorKind::LoginVerificationFailed));
    off();

    on(MockFailures {
        not_entitled: vec![Accelerator::T4],
        ..d()
    });
    let spec = ProvisionSpec {
        accelerator: Accelerator::T4,
        ..m.defaults().provision_spec("t4-x")
    };
    let (tx, _rx) = mpsc::channel();
    assert!(
        m.provision(spec.clone(), tx, &nc())
            .unwrap_err()
            .is(ErrorKind::NotEntitled)
    );
    off();

    on(MockFailures {
        allocation_hangs: vec![Accelerator::T4],
        ..d()
    });
    let (tx, _rx) = mpsc::channel();
    assert!(
        m.provision(spec.clone(), tx, &nc())
            .unwrap_err()
            .is(ErrorKind::AllocationTimeout)
    );
    assert!(m.runtimes(&nc()).unwrap().runtimes.is_empty());
    off();
    let (tx, _rx) = mpsc::channel();
    m.provision(spec, tx, &nc()).unwrap();

    let acct = m.accounts(&nc()).unwrap().active.unwrap();
    let tspec = |port| TunnelSpec {
        account: acct.clone(),
        session: "t4-x".into(),
        local_port: port,
        remote_port: 8000,
        health_path: None,
    };
    on(MockFailures {
        ssh_busy_attempts: u32::MAX,
        ..d()
    });
    let (tx, trx) = mpsc::channel();
    m.open_tunnel(tspec(18100), tx).unwrap();
    assert!(trx.try_iter().any(|e| matches!(
        e,
        TunnelEvent::State {
            state: TunnelState::Failed { .. },
            ..
        }
    )));
    off();
    let (tx, trx) = mpsc::channel();
    m.open_tunnel(tspec(18101), tx).unwrap();
    assert!(trx.try_iter().any(|e| matches!(
        e,
        TunnelEvent::State {
            state: TunnelState::Up,
            ..
        }
    )));

    on(MockFailures {
        plugin_fail_stage: Some("plan".into()),
        ..d()
    });
    let mut run = m.plugin_run_template("llama-cpp").unwrap();
    run.inputs.insert(
        "repo".into(),
        crate::plugins::InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    run.target = RunTarget::Existing {
        name: "t4-x".into(),
    };
    let (tx, _rx) = mpsc::channel();
    assert_eq!(
        m.run_plugin(run.clone(), tx, &nc())
            .unwrap_err()
            .param("stage"),
        Some("plan")
    );
    off();
    let (tx, _rx) = mpsc::channel();
    assert_eq!(
        m.run_plugin(run, tx, &nc()).unwrap().status.state,
        RunState::Ready
    );

    // The A100 sequence restarts when it changes.
    on(MockFailures {
        a100_vram_sequence: vec![81_920],
        ..d()
    });
    m.stop_session(
        &m.runtimes(&nc()).unwrap().runtimes[0].id,
        StopOptions::default(),
        &nc(),
    )
    .unwrap();
    let (tx, _rx) = mpsc::channel();
    let out = m
        .provision(m.defaults().provision_spec("big"), tx, &nc())
        .unwrap();
    assert_eq!(out.hardware.vram_mib, Some(81_920));

    // A cancelled watchdog cannot be started again while the switch is on.
    let big = m
        .runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.as_deref() == Some("big"))
        .unwrap()
        .id;
    let hour = Duration::from_secs(3600);
    m.cancel_auto_stop(&big, &nc()).unwrap();
    on(MockFailures {
        watchdog_restart_fails: true,
        ..d()
    });
    assert!(!m.set_auto_stop(&big, hour, &nc()).unwrap().watchdog.armed);
    off();
    assert!(m.set_auto_stop(&big, hour, &nc()).unwrap().watchdog.armed);
}

fn tracked_watchdog(m: &MockBackend, name: &str) -> (Runtime, WatchdogInfo) {
    let rt = m
        .runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.as_deref() == Some(name))
        .unwrap();
    let wd = rt.tracked.as_ref().unwrap().watchdog.clone().unwrap();
    (rt, wd)
}

#[test]
fn setting_an_auto_stop_after_a_cancel_starts_the_watchdog_again() {
    let (m, _) = mock(MockScenario::single());
    let mut d = m.defaults();
    d.idle_timeout = Some(Duration::from_secs(900));
    m.set_defaults(d);
    let (tx, _rx) = mpsc::channel();
    let spec = ProvisionSpec {
        accelerator: Accelerator::T4,
        ..m.defaults().provision_spec("t4-wd")
    };
    m.provision(spec, tx, &nc()).unwrap();
    let (rt, wd) = tracked_watchdog(&m, "t4-wd");
    assert!(wd.armed && !wd.cancelled && wd.deadline.is_some());
    assert!(rt.auto_stop_at.is_some());

    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let (rt, wd) = tracked_watchdog(&m, "t4-wd");
    assert!(!wd.armed && wd.cancelled);
    assert_eq!(rt.auto_stop_at, None, "it bills until stopped");

    // "Set auto-stop": the watchdog runs on the runtime again.
    let hour = Duration::from_secs(3600);
    let info = m.set_auto_stop(&rt.id, hour, &nc()).unwrap().watchdog;
    assert!(info.armed && !info.cancelled);
    assert_eq!(info.idle_timeout, Some(Duration::from_secs(900)));
    let (rt, wd) = tracked_watchdog(&m, "t4-wd");
    assert_eq!(wd, info, "the listing shows the last known state");
    assert_eq!(rt.auto_stop_at, info.deadline);

    // The restart fails: the call reports it and keeps the app-side limit.
    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    m.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    let before = m.now();
    let info = m.set_auto_stop(&rt.id, hour, &nc()).unwrap().watchdog;
    assert!(!info.armed && !info.cancelled);
    assert_eq!(info.deadline, None);
    assert_eq!(info.idle_timeout, Some(Duration::from_secs(900)));
    let (rt, wd) = tracked_watchdog(&m, "t4-wd");
    assert_eq!(wd, info);
    let tracked = rt.tracked.as_ref().unwrap();
    let app_stop = tracked.started_at() + tracked.policy.max_runtime.unwrap();
    assert!(
        app_stop >= before + hour,
        "the app-side limit is the new time"
    );
    assert_eq!(rt.auto_stop_at, Some(app_stop));

    // Trying again once it can start works; after that the running
    // watchdog is only moved, so the switch no longer matters.
    m.set_failures(MockFailures::default());
    assert!(m.set_auto_stop(&rt.id, hour, &nc()).unwrap().watchdog.armed);
    m.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    let info = m.set_auto_stop(&rt.id, hour * 2, &nc()).unwrap().watchdog;
    assert!(info.armed);
    assert_eq!(info.deadline, Some(m.now() + hour * 2));
}

#[test]
fn extending_adds_to_the_stop_the_session_has_at_that_moment() {
    let (m, clock) = mock(MockScenario::single());
    let (tx, _rx) = mpsc::channel();
    let spec = ProvisionSpec {
        accelerator: Accelerator::T4,
        ..m.defaults().provision_spec("t4-ext")
    };
    m.provision(spec, tx, &nc()).unwrap();
    let (rt, _) = tracked_watchdog(&m, "t4-ext");
    let first_stop = rt.auto_stop_at.unwrap();
    let hour = Duration::from_secs(3600);
    let left = |m: &MockBackend, stop: SystemTime| stop.duration_since(m.now()).unwrap();

    // Two in a row, with no listing in between: the second adds to the first.
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert_eq!(set.watchdog.deadline, Some(first_stop + hour));
    assert_eq!(set.runtime, left(&m, first_stop + hour));
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert_eq!(set.watchdog.deadline, Some(first_stop + 2 * hour));
    assert_eq!(set.runtime, left(&m, first_stop + 2 * hour));
    let (rt, wd) = tracked_watchdog(&m, "t4-ext");
    assert_eq!(wd, set.watchdog);
    assert_eq!(rt.auto_stop_at, Some(first_stop + 2 * hour));
    assert_eq!(Some(set.auto_stop_at()), rt.auto_stop_at);

    // Setting an auto-stop counts from now, whatever time was left.
    let info = m.set_auto_stop(&rt.id, hour, &nc()).unwrap().watchdog;
    let set_stop = m.now() + hour;
    assert_eq!(info.deadline, Some(set_stop));
    clock.advance(hour / 2);
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert_eq!(set.watchdog.deadline, Some(set_stop + hour));

    // A stop that has passed, or none at all, leaves nothing to add to.
    clock.advance(3 * hour);
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert_eq!(set.runtime, hour);
    assert_eq!(set.watchdog.deadline, Some(m.now() + hour));
    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert_eq!(set.runtime, hour);
    assert_eq!(set.watchdog.deadline, Some(m.now() + hour));

    // A stop only the app holds counts from when it was set, however late it is read.
    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    m.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    let set = m.extend_session(&rt.id, hour, &nc()).unwrap();
    assert!(!set.watchdog.armed);
    clock.advance(hour / 4);
    let (rt, _) = tracked_watchdog(&m, "t4-ext");
    assert_eq!(Some(set.auto_stop_at()), rt.auto_stop_at);
}

#[test]
fn an_extension_when_due_waits_until_no_more_than_one_is_left() {
    // Without a step on the clock, the call reads exactly the time left set up here.
    let (mut cfg, clock) = MockConfig::headless(MockScenario::single());
    cfg.step_delay = Duration::ZERO;
    let m = MockBackend::new(cfg);
    let (tx, _rx) = mpsc::channel();
    let spec = ProvisionSpec {
        accelerator: Accelerator::T4,
        ..m.defaults().provision_spec("t4-due")
    };
    m.provision(spec, tx, &nc()).unwrap();
    let (rt, _) = tracked_watchdog(&m, "t4-due");
    let account = rt.id.account.clone();
    let limit = m.defaults().max_runtime.unwrap();
    let second = Duration::from_secs(1);
    let entry = |m: &MockBackend| m.w().ledger.live(&account, "t4-due").cloned().unwrap();
    let alive = |m: &MockBackend| m.w().runtime(&account, "t4-due").unwrap().watchdog_alive;
    let refused = |m: &MockBackend, by: Duration| {
        let error = m.extend_session_if_due(&rt.id, by, &nc()).unwrap_err();
        assert!(error.is(ErrorKind::ExtensionNotDue), "{error}");
    };

    // A fresh runtime has one runtime limit left, which is one extension's worth.
    let set = m.extend_session_if_due(&rt.id, limit, &nc()).unwrap();
    assert_eq!(set.runtime, 2 * limit);
    let stop = set.auto_stop_at();
    let before = entry(&m);
    refused(&m, limit);
    assert_eq!(entry(&m), before, "the ledger is left as it was");
    assert!(alive(&m));
    assert_eq!(tracked_watchdog(&m, "t4-due").0.auto_stop_at, Some(stop));

    // Both sides of the boundary, as time passes.
    clock.advance(stop.duration_since(m.now()).unwrap() - limit - second);
    refused(&m, limit);
    assert_eq!(entry(&m), before);
    clock.advance(second);
    let set = m.extend_session_if_due(&rt.id, limit, &nc()).unwrap();
    assert_eq!(
        set.auto_stop_at(),
        stop + limit,
        "exactly one extension's worth was left"
    );

    // The window's own extension still adds, however much is left.
    let stop = set.auto_stop_at();
    let set = m.extend_session(&rt.id, limit, &nc()).unwrap();
    assert_eq!(set.auto_stop_at(), stop + limit);

    // A watchdog that is not running is not started again by a refused call.
    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    m.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    assert!(
        !m.set_auto_stop(&rt.id, 3 * limit, &nc())
            .unwrap()
            .watchdog
            .armed
    );
    m.set_failures(MockFailures::default());
    let before = entry(&m);
    refused(&m, limit);
    assert!(!alive(&m), "the watchdog was not started again");
    assert_eq!(entry(&m), before);
}

#[test]
fn an_auto_stop_if_none_is_set_only_where_none_is_ahead() {
    // Without a step on the clock, the call reads exactly the time left set up here.
    let (mut cfg, clock) = MockConfig::headless(MockScenario::single());
    cfg.step_delay = Duration::ZERO;
    let m = MockBackend::new(cfg);
    let (tx, _rx) = mpsc::channel();
    let spec = ProvisionSpec {
        accelerator: Accelerator::T4,
        ..m.defaults().provision_spec("t4-none")
    };
    m.provision(spec, tx, &nc()).unwrap();
    let (rt, _) = tracked_watchdog(&m, "t4-none");
    let account = rt.id.account.clone();
    let limit = m.defaults().max_runtime.unwrap();
    let entry = |m: &MockBackend| m.w().ledger.live(&account, "t4-none").cloned().unwrap();
    let refused = |m: &MockBackend| {
        let error = m.set_auto_stop_if_none(&rt.id, limit, &nc()).unwrap_err();
        assert!(error.is(ErrorKind::HasAutoStop), "{error}");
    };

    // One that is ahead stays where it is, however close.
    let stop = tracked_watchdog(&m, "t4-none").0.auto_stop_at.unwrap();
    let before = entry(&m);
    refused(&m);
    assert_eq!(entry(&m), before, "the ledger is left as it was");
    clock.advance(stop.duration_since(m.now()).unwrap() - Duration::from_secs(1));
    refused(&m);
    assert_eq!(entry(&m), before);

    // Once there is none, it is set a runtime limit from now.
    m.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let set = m.set_auto_stop_if_none(&rt.id, limit, &nc()).unwrap();
    assert_eq!(set.runtime, limit);
    assert!(set.watchdog.armed);
    assert_eq!(set.auto_stop_at(), m.now() + limit);
    refused(&m);
    assert_eq!(
        tracked_watchdog(&m, "t4-none").0.auto_stop_at,
        Some(set.auto_stop_at())
    );

    // The window's own set still moves it.
    clock.advance(Duration::from_secs(60));
    let moved = m.set_auto_stop(&rt.id, limit, &nc()).unwrap();
    assert_eq!(moved.auto_stop_at(), m.now() + limit);
}

#[test]
fn switch_impact_reports_unmanaged_runtimes_left_running() {
    let (m, _) = mock(MockScenario::demo());
    let accts = m.accounts(&nc()).unwrap();
    let impact = m.switch_impact(&accts.accounts[1].id).unwrap();
    let unmanaged = impact.unmanaged_left_running.unwrap();
    assert_eq!(unmanaged.len(), 1);
    assert_eq!(unmanaged[0].account, accts.accounts[0].id);
    assert!(unmanaged[0].name.is_none());
    let same = m.switch_impact(&accts.accounts[0].id).unwrap();
    assert_eq!(same.unmanaged_left_running, Some(vec![]));
}

#[test]
fn switch_impact_never_reports_unlisted_runtimes_as_none() {
    let idle = |email: &str| MockAccount {
        email: email.into(),
        balance_cu: 100.0,
    };
    let (m, _) = mock(MockScenario {
        accounts: vec![idle("ada@example.com"), idle("lin@example.com")],
        runtimes: vec![],
    });
    let accts = m.accounts(&nc()).unwrap();
    let (ada, lin) = (&accts.accounts[0].id, &accts.accounts[1].id);
    let left = |to: &AccountId| m.switch_impact(to).unwrap().unmanaged_left_running;
    m.refresh_usage(&[], &nc()).unwrap();
    assert_eq!(left(lin), Some(vec![]), "listed, and nothing runs");

    m.set_failures(MockFailures {
        unlisted_accounts: vec!["ada@example.com".into()],
        ..MockFailures::default()
    });
    assert_eq!(left(lin), None, "a usage reading of zero is not a list");
    assert_eq!(left(ada), Some(vec![]), "staying leaves nothing behind");

    // Usage that shows the runtime does not stand in for the list either.
    let endpoint = m.add_unmanaged_runtime(ada, Accelerator::T4);
    m.refresh_usage(&[], &nc()).unwrap();
    assert_eq!(m.usage()[0].unmanaged_runtimes, 1);
    assert_eq!(left(lin), None);
    m.set_failures(MockFailures {
        runtimes_listing_fails: true,
        ..MockFailures::default()
    });
    assert_eq!(left(lin), None);

    m.set_failures(MockFailures::default());
    let listed = left(lin).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].endpoint, endpoint);
}

#[test]
fn listing_failure_switches() {
    let (m, _) = mock(MockScenario::demo());
    m.set_failures(MockFailures {
        unlisted_accounts: vec!["lin@example.com".into()],
        ..MockFailures::default()
    });
    let v = m.runtimes(&nc()).unwrap();
    assert_eq!(v.errors.len(), 1, "the unlisted account is reported");
    assert!(
        v.runtimes
            .iter()
            .all(|r| r.account_email.as_deref() != Some("lin@example.com")),
        "and its runtimes are left out"
    );
    assert_eq!(v.runtimes.len(), 3);
    m.set_failures(MockFailures {
        runtimes_listing_fails: true,
        ..MockFailures::default()
    });
    assert!(m.runtimes(&nc()).is_err());
}

#[test]
fn cancelling_provisioning_leaves_no_vm() {
    // Real clock with short steps, so the asynchronous cancel lands during
    // the retry wait (a manual clock would finish before it arrives).
    let mut cfg = MockConfig::interactive(Duration::from_millis(20));
    cfg.scenario = MockScenario::single();
    let m = MockBackend::new(cfg);
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let (tx, rx) = mpsc::channel();
    let spec = ProvisionSpec {
        min_vram_mib: Some(70_000),
        retry_delay: Duration::from_secs(30),
        ..m.defaults().provision_spec("x")
    };
    // Cancel as soon as the first rejection is reported.
    let h = std::thread::spawn(move || {
        for e in rx {
            if matches!(e, ProvisionEvent::Rejected { .. }) {
                c2.cancel();
            }
        }
    });
    let r = m.provision(spec, tx, &cancel);
    h.join().unwrap();
    assert!(r.unwrap_err().is(ErrorKind::Cancelled));
    assert!(m.runtimes(&nc()).unwrap().runtimes.is_empty());
}

#[test]
fn code_runs_for_a_while_and_ends_as_the_switch_says() {
    let (m, clock) = mock(MockScenario::demo());
    let named = |m: &MockBackend, name: &str| {
        m.runtimes(&nc())
            .unwrap()
            .runtimes
            .into_iter()
            .find(|r| r.id.name.as_deref() == Some(name))
            .unwrap()
            .id
    };
    let target = named(&m, "t4-91c2");
    let run = m
        .start_code(&target, CodeLanguage::Bash, "nvidia-smi\nls\n", &nc())
        .unwrap();
    assert_eq!(run.dir, crate::vm::code_dir(&run.id));
    let first = m.poll_code(&run, 0, &nc()).unwrap();
    assert!(first.running && first.exit_code.is_none());
    assert!(
        first
            .output
            .starts_with("[mock] 2 line(s) of Bash started on t4-91c2\n")
    );
    clock.advance(MOCK_CODE_RUN);
    let last = m.poll_code(&run, first.offset, &nc()).unwrap();
    assert!(!last.running);
    assert_eq!(last.exit_code, Some(0));
    assert!(last.output.ends_with("[mock] done\n"), "only what is new");
    assert!(!m.stop_code(&run, &nc()).unwrap(), "nothing left to stop");

    m.set_failures(MockFailures {
        code_fails: true,
        ..MockFailures::default()
    });
    let run = m
        .start_code(&target, CodeLanguage::Python, "1/0", &nc())
        .unwrap();
    clock.advance(MOCK_CODE_RUN);
    let failed = m.poll_code(&run, 0, &nc()).unwrap();
    assert_eq!(failed.exit_code, Some(1));
    assert!(failed.output.contains("Traceback"));

    let run = m
        .start_code(&target, CodeLanguage::Python, "import time", &nc())
        .unwrap();
    assert!(m.stop_code(&run, &nc()).unwrap());
    let stopped = m.poll_code(&run, 0, &nc()).unwrap();
    assert!(!stopped.running && stopped.exit_code.is_none());

    let unnamed = m
        .runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.is_none())
        .unwrap()
        .id;
    assert!(
        m.start_code(&unnamed, CodeLanguage::Python, "1", &nc())
            .unwrap_err()
            .is(ErrorKind::InvalidInput)
    );
    let elsewhere = named(&m, "cpu-0b5e");
    assert!(
        m.start_code(&elsewhere, CodeLanguage::Python, "1", &nc())
            .unwrap_err()
            .is(ErrorKind::AccountNotActive)
    );
    m.stop_session(&target, StopOptions::default(), &nc())
        .unwrap();
    assert!(
        m.poll_code(&run, 0, &nc())
            .unwrap_err()
            .is(ErrorKind::SessionGone)
    );
}
