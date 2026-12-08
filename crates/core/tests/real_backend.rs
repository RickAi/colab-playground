//! `RealBackend` against the fake Colab toolchain (`tests/fake/`), unix only.
//!
//! Every test builds an isolated world in a temporary directory: the fake
//! `colab`, the fake CLI interpreter (which runs the real
//! `account_helper.py` with fake keyring/google-auth modules) and a fake
//! `ssh`, all given by absolute path; `HOME` and the data directories point
//! into the temp dir. No real `colab`, keyring or network is ever used.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant, SystemTime};

use colab_playground_core::accounts::{Account, AccountId, Helper};
use colab_playground_core::backend::{
    Backend, PluginRunEvent, PluginRunOutcome, PluginRunSpec, RunTarget, Runtime, RuntimeRef,
    StopOptions,
};
use colab_playground_core::cli::{Cli, StopOutcome};
use colab_playground_core::drive::DriveStep;
use colab_playground_core::guard::GuardPolicy;
use colab_playground_core::http::NoHttp;
use colab_playground_core::paths::HostPath;
use colab_playground_core::plugins::InputValue;
use colab_playground_core::provision::{ProvisionEvent, ProvisionSpec, WATCHDOG_ATTEMPTS};
use colab_playground_core::real::{RealBackend, RealConfig};
use colab_playground_core::sessions::{Accelerator, StopReason, WatchdogInfo};
use colab_playground_core::tunnel::{TunnelEvent, TunnelSpec, TunnelState};
use colab_playground_core::vm::RunState;
use colab_playground_core::{
    CancelToken, Defaults, Error, ErrorKind, Host, ManualClock, Toolchain,
};
use serde_json::{Value, json};

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    state: PathBuf,
    cfg: RealConfig,
    b: RealBackend,
}

fn nc() -> CancelToken {
    CancelToken::new()
}

fn token(name: &str) -> String {
    json!({
        "token": format!("fake-access-{name}"),
        "refresh_token": format!("rt-{name}"),
        "client_id": "fake-client",
        "client_secret": "fake-secret",
        "token_uri": "https://oauth2.googleapis.com/token",
    })
    .to_string()
}

fn install(src: &Path, dst: &Path, exec: bool) {
    std::fs::copy(src, dst).unwrap();
    if exec {
        std::fs::set_permissions(dst, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// The fake CLI interpreter at `python`, with the modules it loads from its own folder.
fn install_fake_python(fake: &Path, python: &Path) {
    install(&fake.join("python_shim.py"), python, true);
    let folder = python.parent().unwrap();
    for module in ["fake_common.py", "fake_automation.py"] {
        install(&fake.join(module), &folder.join(module), false);
    }
}

fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().to_path_buf();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fake");
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    install(&fake.join("colab.py"), &bin.join("colab"), true);
    install_fake_python(&fake, &bin.join("fake-python"));
    install(&fake.join("ssh.py"), &bin.join("ssh"), true);
    let state = root.join("state");
    let home = root.join("home");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::create_dir_all(&home).unwrap();
    let keyring = json!({ "google-colab-cli\u{0}oauth_token": token("alice") });
    std::fs::write(state.join("keyring.json"), keyring.to_string()).unwrap();
    let server = json!({
        "accounts": {
            "alice": {"balance": 50.0, "assignments": {}},
            "bob": {"balance": 80.0, "assignments": {}}
        },
        "knobs": {}
    });
    std::fs::write(state.join("server.json"), server.to_string()).unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let cfg = RealConfig {
        host: Host::Local,
        toolchain: Some(Toolchain {
            colab: s(&bin.join("colab")),
            helper_python: s(&bin.join("fake-python")),
        }),
        local_dir: root.join("local"),
        host_dir: Some(HostPath::new(s(&root.join("hostdata")))),
        base_env: vec![
            ("HOME".into(), s(&home)),
            ("CPG_FAKE_STATE".into(), s(&state)),
            ("CPG_SSH".into(), s(&bin.join("ssh"))),
            ("PYTHONDONTWRITEBYTECODE".into(), "1".into()),
        ],
        clock: Arc::new(ManualClock::fixed()),
        http: Arc::new(NoHttp),
        defaults: Defaults::default(),
        run_poll_interval: Duration::from_secs(1),
    };
    let b = RealBackend::new(cfg.clone()).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        state,
        cfg,
        b,
    }
}

impl Fixture {
    fn server(&self) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.state.join("server.json")).unwrap())
            .unwrap()
    }

    fn edit_server(&self, f: impl FnOnce(&mut Value)) {
        let mut v = self.server();
        f(&mut v);
        // Replaced in one step: a fake call can be reading it (`stop_hold` is polled).
        let tmp = self.state.join("server.json.edit");
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(tmp, self.state.join("server.json")).unwrap();
    }

    fn knob(&self, k: &str, v: Value) {
        self.edit_server(|s| s["knobs"][k] = v);
    }

    fn assignments(&self, account: &str) -> serde_json::Map<String, Value> {
        self.server()["accounts"][account]["assignments"]
            .as_object()
            .cloned()
            .unwrap_or_default()
    }

    fn slot(&self) -> String {
        let v: Value = serde_json::from_str(
            &std::fs::read_to_string(self.state.join("keyring.json")).unwrap(),
        )
        .unwrap();
        v["google-colab-cli\u{0}oauth_token"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    fn calls(&self) -> Vec<Value> {
        std::fs::read_to_string(self.state.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn history_path(&self, session: &str) -> PathBuf {
        self.root
            .join("home/.config/colab-cli/history")
            .join(format!("{session}.jsonl"))
    }

    fn history(&self, session: &str) -> String {
        std::fs::read_to_string(self.history_path(session)).unwrap_or_default()
    }

    /// `(op, pid)` for every account-helper operation recorded in `helper_calls.jsonl`.
    fn helper_call_pids(&self) -> Vec<(String, u64)> {
        std::fs::read_to_string(self.state.join("helper_calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .map(|c| {
                (
                    c["op"].as_str().unwrap().to_owned(),
                    c["pid"].as_u64().unwrap(),
                )
            })
            .collect()
    }

    /// The arguments of every `cli-sessions` the account helper ran, in order.
    fn cli_lookups(&self) -> Vec<Vec<String>> {
        std::fs::read_to_string(self.state.join("helper_calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|c| c["op"] == "cli-sessions")
            .map(|c| serde_json::from_value(c["args"].clone()).unwrap())
            .collect()
    }

    /// A runtime on `account` that a user started with the Colab CLI as `name`: its record in the
    /// CLI's default state file and a `session_created` line at `created`, as the CLI writes them.
    fn cli_started(&self, account: &str, endpoint: &str, name: &str, created: &str) {
        self.edit_server(|s| {
            s["accounts"][account]["assignments"][endpoint] =
                json!({"accelerator": "T4", "variant": "GPU", "shape": "STANDARD"});
        });
        let dir = self.root.join("home/.config/colab-cli");
        std::fs::create_dir_all(dir.join("history")).unwrap();
        let state = dir.join("sessions.json");
        let mut records: Value = std::fs::read_to_string(&state)
            .map(|t| serde_json::from_str(&t).unwrap())
            .unwrap_or_else(|_| json!({}));
        records[name] = json!({
            "name": name,
            "token": "cli-proxy-token",
            "url": format!("https://8080-{endpoint}-b.us-west1.prod.r.colab.dev"),
            "endpoint": endpoint,
        });
        std::fs::write(&state, records.to_string()).unwrap();
        let event = json!({
            "timestamp": created,
            "event_type": "session_created",
            "endpoint": endpoint,
            "variant": "GPU",
            "accelerator": "T4",
            "machine_shape": "STANDARD",
        });
        let mut history = self.history(name);
        history.push_str(&format!("{event}\n"));
        std::fs::write(self.history_path(name), history).unwrap();
    }

    fn helper(&self) -> Helper {
        let tc = self.cfg.toolchain.clone().unwrap();
        Helper::new(Host::Local, tc.helper_python, self.cfg.base_env.clone())
    }

    fn state_file(&self, id: &AccountId) -> PathBuf {
        self.root
            .join("hostdata")
            .join("accounts")
            .join(id.as_str())
            .join("sessions.json")
    }

    fn adopt_alice(&self) -> Account {
        let v = self.b.accounts(&nc()).unwrap();
        assert!(v.unadopted);
        assert_eq!(v.active_email.as_deref(), Some("alice@example.com"));
        self.b.adopt_active_account(&nc()).unwrap()
    }

    fn add_bob(&self) -> Account {
        let flow = self.b.begin_add_account(&nc()).unwrap();
        flow.submit_code("good-code", &nc()).unwrap()
    }

    /// Every `colab exec` that started the watchdog (only the start sends hooks).
    fn watchdog_starts(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter_map(|c| {
                let argv: Vec<String> = serde_json::from_value(c["argv"].clone()).ok()?;
                argv.iter()
                    .any(|a| a.starts_with("CPG_WD_HOOKS="))
                    .then_some(argv)
            })
            .collect()
    }

    fn listed_watchdog(&self, name: &str) -> (Runtime, WatchdogInfo) {
        let rt = self
            .b
            .runtimes(&nc())
            .unwrap()
            .runtimes
            .into_iter()
            .find(|r| r.id.name.as_deref() == Some(name))
            .unwrap();
        let wd = rt.tracked.as_ref().unwrap().watchdog.clone().unwrap();
        (rt, wd)
    }

    fn provision(
        &self,
        name: &str,
        accel: Accelerator,
    ) -> colab_playground_core::provision::ProvisionOutcome {
        let (tx, _rx) = channel();
        self.b
            .provision(
                ProvisionSpec::new(name, accel, &Defaults::default()),
                tx,
                &nc(),
            )
            .unwrap()
    }
}

fn wait_for<T>(rx: &Receiver<T>, secs: u64, mut pred: impl FnMut(&T) -> bool) -> Option<T> {
    let end = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < end {
        if let Ok(v) = rx.recv_timeout(Duration::from_millis(200))
            && pred(&v)
        {
            return Some(v);
        }
    }
    None
}

#[test]
fn cli_version_and_missing_toolchain() {
    let f = fixture();
    let tc = f.cfg.toolchain.clone().unwrap();
    let cli = Cli::new(Host::Local, tc.colab, f.cfg.base_env.clone());
    assert_eq!(cli.version(&nc()).unwrap(), "0.8.1-fake");

    let mut cfg = f.cfg.clone();
    cfg.toolchain = Some(Toolchain {
        colab: "/nonexistent/colab".into(),
        helper_python: "/nonexistent/python".into(),
    });
    cfg.local_dir = f.root.join("local-missing");
    let b = RealBackend::new(cfg).unwrap();
    assert!(b.accounts(&nc()).unwrap_err().is(ErrorKind::NotInstalled));
}

#[test]
fn login_rollback_cancel_drop_and_success() {
    let f = fixture();
    let alice = f.adopt_alice();
    assert_eq!(alice.email.as_deref(), Some("alice@example.com"));

    let flow = f.b.begin_add_account(&nc()).unwrap();
    assert!(flow.auth_url().starts_with("https://accounts.google.com/"));
    let err = flow.submit_code("wrong-code", &nc()).unwrap_err();
    assert!(err.is(ErrorKind::LoginInvalidCode), "{err}");
    assert_eq!(
        f.slot(),
        token("alice"),
        "the previous credential is restored"
    );
    let v = f.b.accounts(&nc()).unwrap();
    assert_eq!(v.active.as_ref(), Some(&alice.id));
    assert!(!v.recovered_pending_add);

    f.b.begin_add_account(&nc()).unwrap().cancel().unwrap();
    assert_eq!(f.slot(), token("alice"));
    {
        let _abandoned = f.b.begin_add_account(&nc()).unwrap();
    }
    assert_eq!(f.slot(), token("alice"));

    let bob = f.add_bob();
    assert_eq!(bob.email.as_deref(), Some("bob@example.com"));
    let v = f.b.accounts(&nc()).unwrap();
    assert_eq!(v.active.as_ref(), Some(&bob.id));
    assert_eq!(v.accounts.len(), 2);
    // No token ever reached the app-side data directory.
    let accounts_json = std::fs::read_to_string(f.cfg.local_dir.join("accounts.json")).unwrap();
    assert!(!accounts_json.contains("fake-access") && !accounts_json.contains("rt-"));
}

#[test]
fn per_account_state_files_switching_and_cross_account_stop() {
    let f = fixture();
    let alice = f.adopt_alice();
    let bob = f.add_bob();
    f.provision("bob-t4", Accelerator::T4);
    let impact = f.b.switch_impact(&alice.id).unwrap();
    assert_eq!(impact.sessions_left_running.len(), 1);
    f.b.switch_account(&alice.id, &nc()).unwrap();
    f.provision("alice-cpu", Accelerator::None);
    // `colab sessions` under alice did not prune bob's state file.
    assert!(
        std::fs::read_to_string(f.state_file(&bob.id))
            .unwrap()
            .contains("bob-t4")
    );
    // Every account-touching call carried the active account's own --config.
    let ids: BTreeMap<&str, &AccountId> = [("alice", &alice.id), ("bob", &bob.id)]
        .into_iter()
        .collect();
    for call in f.calls() {
        let argv: Vec<String> = serde_json::from_value(call["argv"].clone()).unwrap();
        if argv[0] == "whoami" || argv[0] == "version" {
            continue;
        }
        assert_eq!(argv[0], "--config", "{argv:?}");
        let who = call["account"].as_str().unwrap();
        assert_eq!(
            argv[1],
            f.state_file(ids[who]).to_string_lossy(),
            "{argv:?}"
        );
    }
    // Runtimes of every account, managed or not, can be listed and stopped.
    f.edit_server(|s| {
        s["accounts"]["alice"]["assignments"]["browser-1"] = json!({
            "accelerator": "L4", "variant": "GPU", "shape": "STANDARD",
            "proxy_url": "https://8080-browser-1-b.europe-west4.prod.r.colab.dev"
        });
    });
    let rt = f.b.runtimes(&nc()).unwrap();
    assert!(rt.errors.is_empty(), "{:?}", rt.errors);
    assert_eq!(rt.runtimes.len(), 3);
    // Each runtime's region comes from its proxy host; the proxy token never leaves the helper.
    let accounts = [alice.id.as_str().to_owned(), bob.id.as_str().to_owned()];
    let reply = f.helper().call("assignments", &accounts, &nc()).unwrap();
    assert!(!reply.to_string().contains("fake-proxy-token"), "{reply}");
    let bobs = rt.runtimes.iter().find(|r| r.id.account == bob.id).unwrap();
    assert!(!bobs.on_active_account && bobs.managed);
    assert_eq!(bobs.region.as_deref(), Some("us-west1"));
    let err =
        f.b.extend_session(&bobs.id, Duration::from_secs(3600), &nc())
            .unwrap_err();
    assert!(err.is(ErrorKind::AccountNotActive));
    assert_eq!(err.param("account"), Some(bob.id.as_str()));
    f.b.stop_session(&bobs.id, StopOptions::default(), &nc())
        .unwrap();
    assert!(f.assignments("bob").is_empty());
    let unmanaged = rt
        .runtimes
        .iter()
        .find(|r| r.id.endpoint == "browser-1")
        .unwrap();
    assert!(!unmanaged.managed && unmanaged.id.name.is_none());
    assert_eq!(unmanaged.region.as_deref(), Some("europe-west4"));
    f.b.stop_session(&unmanaged.id, StopOptions::default(), &nc())
        .unwrap();
    assert_eq!(f.assignments("alice").len(), 1);
}

#[test]
fn provision_retries_to_80_gb_and_enforces_entitlement_and_cap() {
    let f = fixture();
    f.adopt_alice();
    let mut spec = ProvisionSpec::new("big", Accelerator::A100, &Defaults::default());
    spec.min_vram_mib = Some(70_000);
    let (tx, rx) = channel();
    let out = f.b.provision(spec, tx, &nc()).unwrap();
    assert_eq!(out.attempts, 2);
    assert_eq!(out.hardware.vram_mib, Some(81_920));
    assert!(out.watchdog.is_some());
    let events: Vec<ProvisionEvent> = rx.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProvisionEvent::Rejected { attempt: 1, .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProvisionEvent::WatchdogStarted { .. }))
    );
    let mine = f.assignments("alice");
    assert_eq!(mine.len(), 1, "the 40 GB VM was released");
    let only = mine.values().next().unwrap();
    assert_eq!(only["vram"], 81_920);
    assert_eq!(only["watchdog"]["grace_s"], 300.0);

    f.knob("deny", json!(["H100"]));
    let (tx, _rx) = channel();
    let err =
        f.b.provision(
            ProvisionSpec::new("h", Accelerator::H100, &Defaults::default()),
            tx,
            &nc(),
        )
        .unwrap_err();
    assert!(err.is(ErrorKind::NotEntitled));
    assert_eq!(f.assignments("alice").len(), 1);

    f.provision("t4a", Accelerator::T4);
    let (tx, _rx) = channel();
    let err =
        f.b.provision(
            ProvisionSpec::new("t4b", Accelerator::T4, &Defaults::default()),
            tx,
            &nc(),
        )
        .unwrap_err();
    assert!(err.is(ErrorKind::SessionLimitReached));
}

impl Fixture {
    /// The `COLAB_CLI_ASSIGN_RETRIES` each `colab new` ran with.
    fn new_retries(&self) -> Vec<Value> {
        self.calls()
            .into_iter()
            .filter(|c| {
                c["argv"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!("new")))
            })
            .map(|c| c["assign_retries"].clone())
            .collect()
    }
}

/// A request Colab never answers is one attempt (`colab new` sends it once), and a
/// cancel kills the waiting `colab new` at once and stops the VM the request
/// got anyway.
#[test]
fn a_request_colab_never_answers_is_an_attempt_and_a_cancel_kills_it() {
    let f = fixture();
    f.adopt_alice();
    f.knob("no_answer", json!(["A100"]));
    let spec = |name| ProvisionSpec::new(name, Accelerator::A100, &Defaults::default());
    let (tx, _rx) = channel();
    let err = f.b.provision(spec("na"), tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::AllocationTimeout), "{err}");
    let attempts = Defaults::default().max_attempts as usize;
    assert_eq!(f.new_retries(), vec![json!("0"); attempts]);
    assert!(f.assignments("alice").is_empty());

    f.knob("no_answer_hangs", json!(true));
    let cancel = CancelToken::new();
    let canceller = {
        let cancel = cancel.clone();
        let server = f.state.join("server.json");
        std::thread::spawn(move || {
            // Cancel once the hanging request has got its VM.
            let end = Instant::now() + Duration::from_secs(30);
            while Instant::now() < end {
                let s: Value = std::fs::read_to_string(&server)
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                if s["accounts"]["alice"]["assignments"]
                    .as_object()
                    .is_some_and(|a| !a.is_empty())
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            cancel.cancel();
        })
    };
    let started = Instant::now();
    let (tx, rx) = channel();
    let err = f.b.provision(spec("nb"), tx, &cancel).unwrap_err();
    canceller.join().unwrap();
    assert!(err.is(ErrorKind::Cancelled), "{err}");
    assert!(
        started.elapsed() < Duration::from_secs(60),
        "the cancel waited for `colab new`: {:?}",
        started.elapsed()
    );
    let events: Vec<ProvisionEvent> = rx.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, ProvisionEvent::OrphanDetected { released: true, .. })),
        "{events:?}"
    );
    assert!(
        f.assignments("alice").is_empty(),
        "the VM the request got anyway was left: {:?}",
        f.assignments("alice")
    );
}

/// Colab's "no free machine" answer is recognised in what `colab new` prints, and the same
/// attempt asks again until a machine is free.
#[test]
fn a_request_colab_has_no_machine_for_is_asked_again() {
    let f = fixture();
    f.adopt_alice();
    f.knob("unavailable", json!({"G4": 2}));
    let (tx, rx) = channel();
    let out =
        f.b.provision(
            ProvisionSpec::new("g4", Accelerator::G4, &Defaults::default()),
            tx,
            &nc(),
        )
        .unwrap();
    assert_eq!(out.attempts, 1);
    let refused: Vec<u32> = rx
        .try_iter()
        .filter_map(|e| match e {
            ProvisionEvent::WaitingForCapacity { refused, .. } => Some(refused),
            _ => None,
        })
        .collect();
    assert_eq!(refused, [1, 2]);
    assert_eq!(f.new_retries(), vec![json!("0"); 3]);
    assert_eq!(f.assignments("alice").len(), 1);
}

/// Setting an auto-stop after a cancel puts it back on the runtime: the
/// watchdog is started again the way provisioning starts it.
#[test]
fn set_auto_stop_after_cancel_starts_the_watchdog_again() {
    let f = fixture();
    f.adopt_alice();
    let mut spec = ProvisionSpec::new("wd", Accelerator::T4, &Defaults::default());
    spec.guard.idle_timeout = Some(Duration::from_secs(900));
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    let vm = |f: &Fixture| f.assignments("alice").values().next().unwrap()["watchdog"].clone();
    assert_eq!(f.watchdog_starts().len(), 1);
    let (rt, wd) = f.listed_watchdog("wd");
    assert!(wd.armed && !wd.cancelled);

    // The cancel reply still shows the watchdog running (it exits at its
    // next poll), yet it is not armed any more.
    f.b.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let (rt, wd) = f.listed_watchdog("wd");
    assert!(!wd.armed && wd.cancelled);
    assert_eq!(rt.auto_stop_at, None);
    assert_eq!(vm(&f)["running"], false);

    let hour = Duration::from_secs(3600);
    let info = f.b.set_auto_stop(&rt.id, hour, &nc()).unwrap().watchdog;
    assert!(info.armed && !info.cancelled && info.deadline.is_some());
    assert_eq!(info.idle_timeout, Some(Duration::from_secs(900)));
    let starts = f.watchdog_starts();
    assert_eq!(starts.len(), 2, "the watchdog was started again");
    for env in [
        "CPG_WD_DEADLINE_S=3600",
        "CPG_WD_IDLE_S=900",
        "CPG_WD_GRACE_S=300",
    ] {
        assert!(starts[1].contains(&env.to_owned()), "{:?}", starts[1]);
    }
    assert_eq!(vm(&f)["running"], true);
    assert_eq!(vm(&f)["cancelled"], false);
    assert_eq!(vm(&f)["idle_timeout_s"], 900.0);
    let (rt, wd) = f.listed_watchdog("wd");
    assert_eq!(wd, info, "the listing shows the last known state");
    let tracked = rt.tracked.clone().unwrap();
    assert_eq!(
        tracked.started_at() + tracked.policy.max_runtime.unwrap(),
        f.b.now() + hour
    );
    assert!(rt.auto_stop_at.is_some());

    // A running watchdog only gets the new deadline.
    assert!(
        f.b.set_auto_stop(&rt.id, 2 * hour, &nc())
            .unwrap()
            .watchdog
            .armed
    );
    assert_eq!(f.watchdog_starts().len(), 2);

    // One that exited without a cancel is started again too.
    f.edit_server(|s| {
        for a in s["accounts"]["alice"]["assignments"]
            .as_object_mut()
            .unwrap()
            .values_mut()
        {
            a["watchdog"]["running"] = json!(false);
        }
    });
    assert!(
        f.b.set_auto_stop(&rt.id, hour, &nc())
            .unwrap()
            .watchdog
            .armed
    );
    assert_eq!(f.watchdog_starts().len(), 3);

    // It cannot be started: the call says the stop is not on the runtime and
    // the app-side limit still moves to the new time.
    f.b.cancel_auto_stop(&rt.id, &nc()).unwrap();
    f.knob("watchdog_start_fails", json!(true));
    let half = hour / 2;
    let info = f.b.set_auto_stop(&rt.id, half, &nc()).unwrap().watchdog;
    assert!(!info.armed && !info.cancelled);
    assert_eq!(info.deadline, None);
    assert_eq!(
        f.watchdog_starts().len(),
        3 + WATCHDOG_ATTEMPTS as usize,
        "tried like provisioning tries"
    );
    let (rt, wd) = f.listed_watchdog("wd");
    assert_eq!(wd, info);
    let tracked = rt.tracked.clone().unwrap();
    assert_eq!(
        tracked.started_at() + tracked.policy.max_runtime.unwrap(),
        f.b.now() + half
    );
    assert_eq!(rt.auto_stop_at, Some(f.b.now() + half));

    // Once it can start, trying again puts the stop back on the runtime.
    f.knob("watchdog_start_fails", json!(false));
    assert!(
        f.b.set_auto_stop(&rt.id, hour, &nc())
            .unwrap()
            .watchdog
            .armed
    );
    assert_eq!(vm(&f)["running"], true);
}

/// Extend adds to the stop the runtime has when the call is made, so two in a
/// row with no listing in between add twice.
#[test]
fn extend_adds_to_the_stop_the_session_has_at_that_moment() {
    let f = fixture();
    f.adopt_alice();
    let spec = ProvisionSpec::new("ext", Accelerator::T4, &Defaults::default());
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    let (rt, _) = f.listed_watchdog("ext");
    let left = rt.auto_stop_at.unwrap().duration_since(f.b.now()).unwrap();
    // The fake VM's clock runs while the backend's stands still, and the
    // deadline is sent in whole seconds.
    let close = |actual: Duration, expected: Duration| {
        assert!(
            actual.abs_diff(expected) <= Duration::from_secs(30),
            "{actual:?}, expected about {expected:?}"
        );
    };

    let hour = Duration::from_secs(3600);
    let set = f.b.extend_session(&rt.id, hour, &nc()).unwrap();
    assert!(set.watchdog.armed);
    close(set.runtime, left + hour);
    let set = f.b.extend_session(&rt.id, hour, &nc()).unwrap();
    close(set.runtime, left + 2 * hour);
    assert_eq!(
        f.watchdog_starts().len(),
        1,
        "the running watchdog was moved"
    );
    let (rt, wd) = f.listed_watchdog("ext");
    assert_eq!(wd, set.watchdog);
    close(
        rt.auto_stop_at.unwrap().duration_since(f.b.now()).unwrap(),
        left + 2 * hour,
    );

    // Without an auto-stop there is nothing to add to.
    f.b.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let set = f.b.extend_session(&rt.id, hour, &nc()).unwrap();
    assert!(set.watchdog.armed);
    assert_eq!(set.runtime, hour);
    assert_eq!(f.watchdog_starts().len(), 2);
}

/// An extension a program may ask for again and again waits until no more than one
/// extension's worth is left, and a refused one sends nothing that moves the deadline.
#[test]
fn an_extension_when_due_is_refused_without_moving_the_runtimes_deadline() {
    let f = fixture();
    f.adopt_alice();
    let spec = ProvisionSpec::new("due", Accelerator::T4, &Defaults::default());
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    let limit = Defaults::default().max_runtime.unwrap();
    let deadline_sends = |f: &Fixture| {
        f.calls()
            .iter()
            .filter(|c| {
                c["argv"].as_array().is_some_and(|argv| {
                    argv.iter().any(|a| {
                        a.as_str()
                            .is_some_and(|a| a.starts_with("CPG_WD_DEADLINE_S="))
                    })
                })
            })
            .count()
    };
    let vm = |f: &Fixture| f.assignments("alice").values().next().unwrap()["watchdog"].clone();

    // A fresh runtime has a little less than one runtime limit left (the fake VM's clock
    // runs), so it extends once; after that about two limits are left.
    let (rt, _) = f.listed_watchdog("due");
    let set = f.b.extend_session_if_due(&rt.id, limit, &nc()).unwrap();
    assert!(set.watchdog.armed);

    let (rt, wd) = f.listed_watchdog("due");
    let (sent, on_vm) = (deadline_sends(&f), vm(&f));
    let error = f.b.extend_session_if_due(&rt.id, limit, &nc()).unwrap_err();
    assert!(error.is(ErrorKind::ExtensionNotDue), "{error}");
    assert_eq!(
        deadline_sends(&f),
        sent,
        "nothing was sent to move the deadline"
    );
    assert_eq!(vm(&f), on_vm, "the watchdog on the runtime is as it was");
    assert_eq!(f.watchdog_starts().len(), 1);
    let (after, wd_after) = f.listed_watchdog("due");
    assert_eq!(wd_after, wd, "the ledger keeps the watchdog it had");
    let policy = |rt: &Runtime| rt.tracked.as_ref().map(|t| t.policy.clone());
    assert_eq!(policy(&after), policy(&rt), "and the runtime limit");
    assert_eq!(after.auto_stop_at, rt.auto_stop_at);

    // The window's own extension still adds.
    let set = f.b.extend_session(&rt.id, limit, &nc()).unwrap();
    assert!(set.watchdog.armed);
    assert!(deadline_sends(&f) > sent);
}

/// An auto-stop a program may ask for again and again is set only where none is ahead, and a
/// refused one sends nothing that moves the deadline.
#[test]
fn an_auto_stop_if_none_is_refused_without_moving_the_runtimes_deadline() {
    let f = fixture();
    f.adopt_alice();
    let spec = ProvisionSpec::new("none", Accelerator::T4, &Defaults::default());
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    let limit = Defaults::default().max_runtime.unwrap();
    let vm = |f: &Fixture| f.assignments("alice").values().next().unwrap()["watchdog"].clone();

    let (rt, wd) = f.listed_watchdog("none");
    let on_vm = vm(&f);
    let error = f.b.set_auto_stop_if_none(&rt.id, limit, &nc()).unwrap_err();
    assert!(error.is(ErrorKind::HasAutoStop), "{error}");
    assert_eq!(vm(&f), on_vm, "the watchdog on the runtime is as it was");
    let (after, wd_after) = f.listed_watchdog("none");
    assert_eq!(wd_after, wd, "the ledger keeps the watchdog it had");
    assert_eq!(after.auto_stop_at, rt.auto_stop_at);

    // Once it is cancelled, there is none to keep.
    f.b.cancel_auto_stop(&rt.id, &nc()).unwrap();
    let set = f.b.set_auto_stop_if_none(&rt.id, limit, &nc()).unwrap();
    assert!(set.watchdog.armed);
    assert_eq!(set.runtime, limit);
    let error = f.b.set_auto_stop_if_none(&rt.id, limit, &nc()).unwrap_err();
    assert!(error.is(ErrorKind::HasAutoStop), "{error}");
}

#[test]
fn staged_plugin_copies_do_not_outlive_their_preview() {
    let mut f = fixture();
    let src = f.root.join("plugin-src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("plugin.toml"),
        "api = 1\nid = \"demo\"\nversion = \"0.1.0\"\n[name]\nen = \"Demo\"\n[run]\nscript = \"main.py\"\n",
    )
    .unwrap();
    std::fs::write(src.join("main.py"), "print('hi')\n").unwrap();
    let staging = f.cfg.local_dir.join("staging");
    let staged = || -> Vec<PathBuf> {
        std::fs::read_dir(&staging)
            .map(|entries| entries.flatten().map(|e| e.path()).collect())
            .unwrap_or_default()
    };

    // Closing the confirmation drops the copy.
    let preview = f.b.inspect_plugin_folder(&src).unwrap();
    assert_eq!(staged(), std::slice::from_ref(&preview.staged_dir));
    f.b.discard_plugin_preview(&preview);
    assert!(staged().is_empty());

    // So does an install that fails.
    let preview = f.b.inspect_plugin_folder(&src).unwrap();
    std::fs::remove_file(preview.staged_dir.join("main.py")).unwrap();
    assert!(f.b.install_plugin(&preview).is_err());
    assert!(staged().is_empty());

    // What a run that did not get to either left behind goes at the next start.
    f.b.inspect_plugin_folder(&src).unwrap();
    std::fs::create_dir_all(staging.join("git-0123456789abcdef").join(".git")).unwrap();
    assert_eq!(staged().len(), 2);
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    assert!(staged().is_empty());

    let preview = f.b.inspect_plugin_folder(&src).unwrap();
    f.b.install_plugin(&preview).unwrap();
    assert!(staged().is_empty());
    let listed = f.b.plugins().unwrap();
    assert!(listed.plugins.iter().any(|p| p.manifest.id == "demo"));
    assert!(listed.failed.is_empty());
}

#[test]
fn plugin_run_passes_secrets_only_via_env_and_redacts_them() {
    let f = fixture();
    f.adopt_alice();
    f.b.set_secret("hf_token", "hf_SECRET123", &nc()).unwrap();
    assert!(f.b.has_secret("hf_token", &nc()).unwrap());
    let mut spec = f.b.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    spec.inputs
        .insert("api_key".into(), InputValue::Text("sk-SECRET456".into()));
    let (tx, rx) = channel();
    let out = f.b.run_plugin(spec, tx, &nc()).unwrap();
    assert_eq!(out.status.state, RunState::Ready);
    assert_eq!(out.endpoints[0].remote_port, 8000);
    let events: Vec<PluginRunEvent> = rx.try_iter().collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PluginRunEvent::Launched { .. }))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PluginRunEvent::Log { .. }))
    );
    let text = serde_json::to_string(&events).unwrap();
    assert!(
        !text.contains("hf_SECRET123") && !text.contains("sk-SECRET456"),
        "secrets leaked into events"
    );
    let run = &f.server()["runs"][&out.run_id];
    assert_eq!(run["env"]["PLUGIN_HF_TOKEN"], "hf_SECRET123");
    assert_eq!(run["env"]["PLUGIN_INPUT_API_KEY"], "sk-SECRET456");
    assert_eq!(run["env"]["PLUGIN_INPUT_REPO"], "unsloth/Qwen3-0.6B-GGUF");
    // Check the secret *values*: the env var name CPG_SECRET_KEYS legitimately
    // appears in recorded cells.
    let leaked = |text: &str| text.contains("hf_SECRET123") || text.contains("sk-SECRET456");
    for entry in walk(&f.cfg.local_dir) {
        let content = std::fs::read(&entry).unwrap_or_default();
        let content = String::from_utf8_lossy(&content);
        assert!(!leaked(&content), "secret written to {}", entry.display());
    }
    // The CLI recorded the launch cell with its --env prelude; it was scrubbed.
    let history = f.history(&out.session);
    assert!(
        history.contains("PLUGIN_HF_TOKEN") && history.contains("***"),
        "{history}"
    );
    assert!(
        !leaked(&history),
        "secret left in the CLI history: {history}"
    );
    // The status polls (whose printed log carried the secret) were recorded
    // and scrubbed too, not dropped.
    assert!(history.contains("poll 0 (debug secret=***)"), "{history}");
    assert!(
        history.contains("--query-gpu=name,memory.total"),
        "other cells kept"
    );
    let mode = std::fs::metadata(f.history_path(&out.session))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);

    // A failing stage stops the session provisioned for the run.
    f.knob("plugin_fail_stage", json!("download"));
    let before = f.assignments("alice").len();
    let mut spec = f.b.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    if let RunTarget::Provision(p) = &mut spec.target {
        p.accelerator = Accelerator::T4;
    }
    let (tx, _rx) = channel();
    let err = f.b.run_plugin(spec, tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::PluginRunFailed));
    assert_eq!(err.param("stage"), Some("download"));
    assert!(!leaked(err.param("message").unwrap_or_default()));
    let failed_session = f
        .calls()
        .iter()
        .rev()
        .find_map(|c| {
            let argv: Vec<String> = serde_json::from_value(c["argv"].clone()).ok()?;
            let i = argv.iter().position(|a| a == "exec")?;
            (argv.get(i + 1)? == "-s").then(|| argv[i + 2].clone())
        })
        .unwrap();
    assert_ne!(failed_session, out.session);
    let failed_history = f.history(&failed_session);
    assert!(failed_history.contains("download"), "{failed_history}");
    assert!(
        !leaked(&failed_history),
        "secret left after a failed run: {failed_history}"
    );
    assert_eq!(
        f.assignments("alice").len(),
        before,
        "no billed VM left behind"
    );
}

#[test]
fn plugin_run_shows_the_whole_log_without_waiting_for_what_is_already_written() {
    // `backlog` lines are written by each step of the script on top of the one a poll returns.
    let run = |backlog: u64, fail: bool| {
        let f = fixture();
        f.adopt_alice();
        f.knob("plugin_log_backlog", json!(backlog));
        if fail {
            f.knob("plugin_fail_stage", json!("download"));
            f.knob("plugin_log_skipped", json!(3000));
        }
        let mut spec = f.b.plugin_run_template("llama-cpp").unwrap();
        spec.inputs.insert(
            "repo".into(),
            InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
        );
        let (tx, rx) = channel();
        let before = f.cfg.clock.now();
        match f.b.run_plugin(spec, tx, &nc()) {
            Ok(out) => assert!(!fail && out.status.state == RunState::Ready),
            Err(e) => assert!(fail && e.is(ErrorKind::PluginRunFailed), "{e:?}"),
        }
        let took = f.cfg.clock.now().duration_since(before).unwrap();
        let lines: Vec<String> = rx
            .try_iter()
            .filter_map(|e| match e {
                PluginRunEvent::Log { lines } => Some(lines),
                PluginRunEvent::LogSkipped { path } => Some(vec![format!("not shown, see {path}")]),
                _ => None,
            })
            .flatten()
            .collect();
        (lines, took)
    };
    let (short, usual) = run(0, false);
    assert_eq!(short.len(), 6, "{short:?}");

    let whole = |steps: usize| -> Vec<String> {
        (0..steps)
            .flat_map(|step| {
                std::iter::once(format!("poll {step} (debug secret=)"))
                    .chain((0..3).map(move |i| format!("poll {step} line {i}")))
            })
            .collect()
    };
    let (lines, took) = run(3, false);
    assert_eq!(lines, whole(6), "the lines written last are shown too");
    assert_eq!(took, usual, "no wait before reading what is already there");
    let (lines, _) = run(3, true);
    assert!(
        lines[0].starts_with("not shown, see /root/.colab-playground/runs/")
            && lines[0].ends_with("/run.log"),
        "{}",
        lines[0]
    );
    let mut rest = whole(3);
    rest.push("exiting after the failure".into());
    assert_eq!(lines[1..], rest, "a failed run shows its last lines");
}

#[test]
fn plugin_run_cancelled_while_its_last_log_lines_are_read_ends_as_cancelled() {
    let f = fixture();
    f.adopt_alice();
    f.knob("plugin_log_backlog", json!(6));
    let mut spec = f.b.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    let (tx, rx) = channel();
    let cancel = CancelToken::new();
    let watcher = {
        let cancel = cancel.clone();
        std::thread::spawn(move || {
            for event in rx {
                // The first line read after the script reported that it is ready.
                if matches!(&event, PluginRunEvent::Log { lines } if lines.iter().any(|l| l == "poll 5 line 0"))
                {
                    cancel.cancel();
                }
            }
        })
    };
    let err = f.b.run_plugin(spec, tx, &cancel).unwrap_err();
    watcher.join().unwrap();
    assert!(err.is(ErrorKind::Cancelled), "{err:?}");
    assert!(
        f.assignments("alice").is_empty(),
        "the runtime started for the run is stopped"
    );
}

/// The template's run of the bundled plugin on a fresh runtime, with `api_key` when given.
fn llama_run(
    f: &Fixture,
    api_key: Option<&str>,
) -> colab_playground_core::backend::PluginRunOutcome {
    let mut spec = f.b.plugin_run_template("llama-cpp").unwrap();
    spec.inputs.insert(
        "repo".into(),
        InputValue::Text("unsloth/Qwen3-0.6B-GGUF".into()),
    );
    if let Some(key) = api_key {
        spec.inputs
            .insert("api_key".into(), InputValue::Text(key.into()));
    }
    let (tx, _rx) = channel();
    f.b.run_plugin(spec, tx, &nc()).unwrap()
}

/// The app was closed while the run's runtime kept running, and started again.
fn restart_and_find(f: &mut Fixture, session: &str) -> Runtime {
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    f.b.runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.as_deref() == Some(session))
        .expect("the run's runtime is listed")
}

#[test]
fn a_run_started_before_a_restart_is_followed_again() {
    let mut f = fixture();
    f.adopt_alice();
    let out = llama_run(&f, None);
    let runtime = restart_and_find(&mut f, &out.session);
    let record = runtime
        .tracked
        .as_ref()
        .and_then(|t| t.run.clone())
        .expect("the run is recorded on its session");
    assert_eq!(record.run_id, out.run_id);
    assert_eq!(record.endpoints, out.endpoints);
    assert!(record.provisioned && record.stop_on_failure && !record.secrets);

    let (tx, rx) = channel();
    let again = f.b.reattach_run(&runtime.id, tx, &nc()).unwrap();
    assert_eq!(
        (again.run_id.as_str(), again.status.state),
        (out.run_id.as_str(), RunState::Ready)
    );
    assert_eq!(again.endpoints, out.endpoints);
    let lines: Vec<String> = rx
        .try_iter()
        .filter_map(|e| match e {
            PluginRunEvent::Log { lines } => Some(lines),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(
        lines.first().map(String::as_str),
        Some("poll 0 (debug secret=)"),
        "the log is shown from its start: {lines:?}"
    );
    assert_eq!(lines.len(), 6, "{lines:?}");

    // The run failed while the app was closed again: the runtime started for it is stopped,
    // as it would have been with the app open, and the run is no longer recorded.
    f.knob("plugin_fail_stage", json!("download"));
    let runtime = restart_and_find(&mut f, &out.session);
    let (tx, _rx) = channel();
    let err = f.b.reattach_run(&runtime.id, tx, &nc()).unwrap_err();
    assert!(err.is(ErrorKind::PluginRunFailed), "{err:?}");
    assert!(
        f.assignments("alice").is_empty(),
        "the runtime started for the run is stopped"
    );
    let (tx, _rx) = channel();
    let err = f.b.reattach_run(&runtime.id, tx, &nc()).unwrap_err();
    assert!(
        err.is(ErrorKind::InvalidInput),
        "nothing left to follow: {err:?}"
    );
}

#[test]
fn a_followed_run_with_secrets_shows_nothing_it_wrote_once_the_kernel_lost_them() {
    let mut f = fixture();
    f.adopt_alice();
    let out = llama_run(&f, Some("sk-SECRET456"));
    f.knob("kernel_restarted", json!(true));
    let runtime = restart_and_find(&mut f, &out.session);
    assert!(
        runtime
            .tracked
            .as_ref()
            .and_then(|t| t.run.as_ref())
            .is_some_and(|r| r.secrets)
    );
    let (tx, rx) = channel();
    let again = f.b.reattach_run(&runtime.id, tx, &nc()).unwrap();
    assert_eq!(again.status.state, RunState::Ready);
    let events: Vec<PluginRunEvent> = rx.try_iter().collect();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PluginRunEvent::Log { .. })),
        "{events:?}"
    );
    let withheld = events
        .iter()
        .filter(|e| matches!(e, PluginRunEvent::LogWithheld { path } if path.ends_with("/run.log")))
        .count();
    assert_eq!(withheld, 1, "said once: {events:?}");
    assert!(
        !serde_json::to_string(&events)
            .unwrap()
            .contains("sk-SECRET456")
            && !f.history(&out.session).contains("sk-SECRET456")
    );
}

const DRIVE_PLUGIN: &str = "api = 1\nid = \"drive-demo\"\nversion = \"0.1.0\"\nneeds = [\"drive\"]\n\
                            [name]\nen = \"Drive demo\"\n[run]\nscript = \"main.py\"\n";
const DRIVE_FOLDER: &str = "/content/drive/MyDrive";

impl Fixture {
    fn install_drive_plugin(&self) {
        let src = self.root.join("drive-plugin");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("plugin.toml"), DRIVE_PLUGIN).unwrap();
        std::fs::write(src.join("main.py"), "print('hi')\n").unwrap();
        let preview = self.b.inspect_plugin_folder(&src).unwrap();
        self.b.install_plugin(&preview).unwrap();
    }

    fn drive_run(&self, connect: bool, target: Option<&str>) -> PluginRunSpec {
        let mut spec = self.b.plugin_run_template("drive-demo").unwrap();
        spec.drive = connect;
        if let Some(name) = target {
            spec.target = RunTarget::Existing { name: name.into() };
        }
        spec
    }

    /// The argv of every `colab drivemount`.
    fn drivemounts(&self) -> Vec<Vec<String>> {
        self.calls()
            .into_iter()
            .filter_map(|c| serde_json::from_value::<Vec<String>>(c["argv"].clone()).ok())
            .filter(|argv| argv.iter().any(|a| a == "drivemount"))
            .collect()
    }

    /// What the fake keeps about the Drive of `session`'s runtime.
    fn drive_record(&self, session: &str) -> Value {
        let (_, a) = self
            .assignments("alice")
            .into_iter()
            .find(|(_, a)| a["session"] == session)
            .unwrap();
        a["drive"].clone()
    }

    /// What the kernel of `session`'s runtime was answered each time it asked for the consent.
    fn drive_answers(&self, session: &str) -> Value {
        self.drive_record(session)["answers"].clone()
    }

    /// The kernel each Drive mount on `session`'s runtime ran in; `null` for one the CLI started.
    fn drive_kernels(&self, session: &str) -> Value {
        self.drive_record(session)["kernels"].clone()
    }

    /// The kernel `colab exec` recorded for `session` in `account`'s CLI state file.
    fn recorded_kernel(&self, account: &AccountId, session: &str) -> Value {
        let state = std::fs::read_to_string(self.state_file(account)).unwrap();
        serde_json::from_str::<Value>(&state).unwrap()[session]["kernel_id"].clone()
    }

    /// Whether the ledger has Drive connected to `session`'s runtime.
    fn drive_on_record(&self, session: &str) -> bool {
        self.b.runtimes(&nc()).unwrap().runtimes.iter().any(|r| {
            r.id.name.as_deref() == Some(session)
                && r.tracked
                    .as_ref()
                    .is_some_and(|t| t.drive_connected_at.is_some())
        })
    }
}

/// Runs `spec`, calling `on_consent` with the count, account and session each time it shows a
/// Google Drive consent page; returns its result and events.
fn run_answering(
    f: &Fixture,
    spec: PluginRunSpec,
    cancel: &CancelToken,
    mut on_consent: impl FnMut(usize, &AccountId, &str),
) -> (
    colab_playground_core::Result<PluginRunOutcome>,
    Vec<PluginRunEvent>,
) {
    let (tx, rx) = channel();
    let (b, token) = (f.b.clone(), cancel.clone());
    let run = std::thread::spawn(move || b.run_plugin(spec, tx, &token));
    let mut events = Vec::new();
    let mut consents = 0;
    // Ends when the run does, which drops its sender.
    for event in rx {
        if let PluginRunEvent::Drive {
            account,
            session,
            step: DriveStep::Consent { .. },
        } = &event
        {
            consents += 1;
            on_consent(consents, account, session.as_str());
        }
        events.push(event);
    }
    (run.join().unwrap(), events)
}

fn no_runs(f: &Fixture) -> bool {
    f.server()["runs"]
        .as_object()
        .is_none_or(|runs| runs.is_empty())
}

fn drive_steps(events: &[PluginRunEvent]) -> Vec<DriveStep> {
    events
        .iter()
        .filter_map(|e| match e {
            PluginRunEvent::Drive { step, .. } => Some(step.clone()),
            _ => None,
        })
        .collect()
}

fn consent_page() -> DriveStep {
    DriveStep::Consent {
        url: "https://accounts.google.com/o/oauth2/auth?client_id=fake-drive&scope=drive".into(),
    }
}

fn connected() -> DriveStep {
    DriveStep::Connected {
        folder: DRIVE_FOLDER.into(),
    }
}

#[test]
fn drive_is_connected_once_the_user_allows_access_and_its_folder_reaches_the_script() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.install_drive_plugin();
    let (result, events) = run_answering(&f, f.drive_run(true, None), &nc(), |_, account, s| {
        assert_eq!(account, &alice.id);
        // Allowed in the browser, then said so in the app.
        f.knob("drive_consent", json!(true));
        f.b.confirm_drive_access(account, s).unwrap();
    });
    let out = result.unwrap();
    assert_eq!(out.status.state, RunState::Ready);
    use DriveStep::Connecting;
    assert_eq!(
        drive_steps(&events),
        [Connecting, consent_page(), Connecting, connected()]
    );
    let run = &f.server()["runs"][&out.run_id];
    assert_eq!(run["env"]["PLUGIN_DRIVE_DIR"], DRIVE_FOLDER);
    assert_eq!(f.drive_answers(&out.session), json!(["ok"]));
    let state = f.state_file(&alice.id).to_string_lossy().into_owned();
    assert_eq!(
        f.drivemounts(),
        [vec![
            "--config".to_owned(),
            state,
            "drivemount".into(),
            "-s".into(),
            out.session.clone()
        ]],
        "the CLI ran once, with the account's own state file"
    );
    assert!(
        f.b.confirm_drive_access(&alice.id, &out.session).is_err(),
        "nothing waits now"
    );
    let listed = f.b.runtimes(&nc()).unwrap();
    let runtime = listed
        .runtimes
        .iter()
        .find(|r| r.id.name.as_deref() == Some(out.session.as_str()))
        .unwrap();
    assert!(
        runtime
            .tracked
            .as_ref()
            .unwrap()
            .drive_connected_at
            .is_some()
    );

    // On the same runtime Drive is found connected: no consent page, no `drivemount`.
    let (result, events) = run_answering(
        &f,
        f.drive_run(true, Some(&out.session)),
        &nc(),
        |_, _, _| panic!("asked again"),
    );
    let again = result.unwrap();
    assert_eq!(drive_steps(&events), [Connecting, connected()]);
    assert_eq!(
        f.server()["runs"][&again.run_id]["env"]["PLUGIN_DRIVE_DIR"],
        DRIVE_FOLDER
    );
    assert_eq!(f.drivemounts().len(), 1);

    // Without the switch it is neither connected nor passed on.
    let (result, events) = run_answering(&f, f.drive_run(false, None), &nc(), |_, _, _| {
        panic!("asked")
    });
    let plain = result.unwrap();
    assert!(drive_steps(&events).is_empty());
    assert!(
        f.server()["runs"][&plain.run_id]["env"]
            .get("PLUGIN_DRIVE_DIR")
            .is_none()
    );
    assert_eq!(f.drivemounts().len(), 1);
}

#[test]
fn a_consent_colab_did_not_get_is_asked_for_again_without_keeping_the_kernel_waiting() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.install_drive_plugin();
    let (result, events) = run_answering(&f, f.drive_run(true, None), &nc(), |n, account, s| {
        // The first time the user says so before allowing access.
        if n == 2 {
            f.knob("drive_consent", json!(true));
        }
        f.b.confirm_drive_access(account, s).unwrap();
    });
    let out = result.unwrap();
    use DriveStep::{Connecting, Missed};
    assert_eq!(
        drive_steps(&events),
        [
            Connecting,
            consent_page(),
            Connecting,
            Missed,
            Connecting,
            consent_page(),
            Connecting,
            connected()
        ]
    );
    // The CLI left the kernel without an answer the first time; the wrapper answered no.
    assert_eq!(f.drive_answers(&out.session), json!(["error", "ok"]));
    // Both tries ran in the kernel `colab exec` uses, which leaves no kernel behind.
    let kernel = f.recorded_kernel(&alice.id, &out.session);
    assert!(kernel.is_string(), "{kernel}");
    assert_eq!(f.drive_kernels(&out.session), json!([kernel, kernel]));
    assert_eq!(
        f.server()["runs"][&out.run_id]["env"]["PLUGIN_DRIVE_DIR"],
        DRIVE_FOLDER
    );
}

#[test]
fn a_run_stopped_once_colab_has_the_consent_leaves_drive_on_record() {
    let f = fixture();
    f.adopt_alice();
    f.install_drive_plugin();
    f.provision("drv1", Accelerator::None);
    // Allowed before, so no page; the mount then takes its time.
    f.knob("drive_consent", json!(true));
    f.knob("drive_mount_hold", json!(true));
    let cancel = CancelToken::new();
    let (tx, _rx) = channel();
    let (b, token) = (f.b.clone(), cancel.clone());
    let spec = f.drive_run(true, Some("drv1"));
    let run = std::thread::spawn(move || b.run_plugin(spec, tx, &token));
    // On record while the mount still runs.
    let deadline = Instant::now() + Duration::from_secs(30);
    while !f.drive_on_record("drv1") {
        assert!(Instant::now() < deadline, "Drive never went on record");
        std::thread::sleep(Duration::from_millis(50));
    }
    cancel.cancel();
    let error = run.join().unwrap().unwrap_err();
    f.knob("drive_mount_hold", json!(false));
    assert!(error.is(ErrorKind::Cancelled), "{error:?}");
    assert!(f.drive_on_record("drv1"), "the runtime keeps the consent");
    assert!(no_runs(&f), "the script never started");
    assert_eq!(
        f.assignments("alice").len(),
        1,
        "a runtime the run did not start stays"
    );
}

#[test]
fn a_run_stopped_during_the_hand_over_lets_the_cli_answer_the_kernel() {
    let f = fixture();
    f.adopt_alice();
    f.install_drive_plugin();
    f.provision("drv1", Accelerator::None);
    // Allowed before, so the CLI hands the consent over without a page, and takes its time.
    f.knob("drive_consent", json!(true));
    f.knob("drive_handover_hold", json!(true));
    let cancel = CancelToken::new();
    let (tx, _rx) = channel();
    let (b, token) = (f.b.clone(), cancel.clone());
    let spec = f.drive_run(true, Some("drv1"));
    let run = std::thread::spawn(move || b.run_plugin(spec, tx, &token));
    let deadline = Instant::now() + Duration::from_secs(30);
    while f.server()["drive_handover_held"] != json!(true) {
        assert!(Instant::now() < deadline, "the hand-over never started");
        std::thread::sleep(Duration::from_millis(50));
    }
    cancel.cancel();
    // Time for the stop to land while the hand-over is held.
    std::thread::sleep(Duration::from_millis(500));
    f.knob("drive_handover_hold", json!(false));
    let error = run.join().unwrap().unwrap_err();
    assert!(error.is(ErrorKind::Cancelled), "{error:?}");
    assert_eq!(
        f.server()["drive_handover_resumed"],
        json!(true),
        "ended at once, the CLI would leave the kernel without an answer"
    );
    assert!(f.drive_on_record("drv1"), "Colab has the consent");
    assert!(no_runs(&f), "the script never started");
    assert_eq!(
        f.assignments("alice").len(),
        1,
        "a runtime the run did not start stays"
    );
}

#[test]
fn cancelling_at_the_consent_page_answers_the_kernel_and_gives_back_a_new_runtime() {
    let f = fixture();
    f.adopt_alice();
    f.install_drive_plugin();
    f.provision("drv1", Accelerator::None);
    let cancel = CancelToken::new();
    let (result, _) = run_answering(&f, f.drive_run(true, Some("drv1")), &cancel, |_, _, _| {
        cancel.cancel();
    });
    assert!(result.unwrap_err().is(ErrorKind::Cancelled));
    assert_eq!(
        f.drive_answers("drv1"),
        json!(["error"]),
        "the kernel waits no more"
    );
    assert!(no_runs(&f), "the script never started");
    assert!(!f.drive_on_record("drv1"), "Colab never got the consent");
    assert_eq!(
        f.assignments("alice").len(),
        1,
        "a runtime the run did not start stays"
    );

    let cancel = CancelToken::new();
    let (result, _) = run_answering(&f, f.drive_run(true, None), &cancel, |_, _, _| {
        cancel.cancel();
    });
    assert!(result.unwrap_err().is(ErrorKind::Cancelled));
    assert_eq!(
        f.assignments("alice").len(),
        1,
        "the runtime started for the run is stopped"
    );
}

#[test]
fn a_cli_the_drive_wrapper_cannot_take_over_is_reported_not_run() {
    let f = fixture();
    f.adopt_alice();
    f.install_drive_plugin();
    f.provision("drv1", Accelerator::None);
    f.knob("cli_api_broken", json!(true));
    let (result, _) = run_answering(&f, f.drive_run(true, Some("drv1")), &nc(), |_, _, _| {
        panic!("no consent page")
    });
    let error = result.unwrap_err();
    assert!(error.is(ErrorKind::UnsupportedCliVersion), "{error}");
    assert!(f.drivemounts().is_empty(), "the CLI never got to run");
    assert!(no_runs(&f));
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                out.extend(walk(&p))
            } else {
                out.push(p)
            }
        }
    }
    out
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A switch that cannot start, because the active account is still at work, changes
/// nothing: the port forwards stay open.
#[test]
fn a_switch_that_cannot_start_leaves_the_tunnels_open() {
    let f = fixture();
    let alice = f.adopt_alice();
    let bob = f.add_bob();
    f.provision("tun", Accelerator::T4);
    let (tx, rx) = channel();
    f.b.open_tunnel(
        TunnelSpec {
            account: bob.id.clone(),
            session: "tun".into(),
            local_port: free_port(),
            remote_port: 8000,
            health_path: None,
        },
        tx,
    )
    .unwrap();
    let up = |e: &TunnelEvent| {
        matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Up,
                ..
            }
        )
    };
    assert!(wait_for(&rx, 60, up).is_some(), "tunnel never came up");

    // A request Colab does not answer keeps the account busy until it is cancelled.
    f.knob("no_answer", json!(["A100"]));
    f.knob("no_answer_hangs", json!(true));
    let cancel = CancelToken::new();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| {
            let (tx, _rx) = channel();
            let spec = ProvisionSpec::new("busy", Accelerator::A100, &Defaults::default());
            f.b.provision(spec, tx, &cancel)
        });
        let end = Instant::now() + Duration::from_secs(30);
        while f.assignments("bob").len() < 2 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        let err = f.b.switch_account(&alice.id, &nc()).unwrap_err();
        cancel.cancel();
        assert!(
            waiting
                .join()
                .unwrap()
                .unwrap_err()
                .is(ErrorKind::Cancelled)
        );
        assert!(err.is(ErrorKind::Busy), "{err}");
    });
    assert_eq!(
        f.b.tunnels().len(),
        1,
        "the refused switch closed the tunnel"
    );
    assert_eq!(f.b.accounts(&nc()).unwrap().active, Some(bob.id.clone()));

    f.b.switch_account(&alice.id, &nc()).unwrap();
    assert!(f.b.tunnels().is_empty());
}

#[test]
fn tunnel_uses_per_account_proxy_command_and_never_auto_creates() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("tun1", Accelerator::T4);
    let port = free_port();
    let spec = TunnelSpec {
        account: alice.id.clone(),
        session: "tun1".into(),
        local_port: port,
        remote_port: 8000,
        health_path: None,
    };
    let (tx, rx) = channel();
    let id = f.b.open_tunnel(spec.clone(), tx).unwrap();
    assert!(
        wait_for(&rx, 60, |e| matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Up,
                ..
            }
        ))
        .is_some(),
        "tunnel never came up"
    );
    let calls = std::fs::read_to_string(f.state.join("ssh_calls.jsonl")).unwrap();
    let proxy = calls
        .lines()
        .filter_map(|l| serde_json::from_str::<Vec<String>>(l).ok())
        .flatten()
        .find_map(|a| a.strip_prefix("ProxyCommand=").map(str::to_owned))
        .unwrap_or_else(|| panic!("{calls}"));
    // The CLI's interpreter runs the guard (its base64 in between), which runs the CLI.
    let python = &f.cfg.toolchain.as_ref().unwrap().helper_python;
    assert!(proxy.starts_with(&format!("{python} -P -c ")), "{proxy}");
    let tail = format!(
        " --config {} ssh --proxy-mode -s tun1",
        f.state_file(&alice.id).display()
    );
    assert!(proxy.ends_with(&tail), "{proxy}");
    assert!(calls.contains(&format!("\"127.0.0.1:{port}:127.0.0.1:8000\"")));
    f.b.close_tunnel(id).unwrap();
    assert!(f.b.tunnels().is_empty());

    // After the session is gone, a reconnect must not let --proxy-mode create a VM.
    let rt = f.b.runtimes(&nc()).unwrap();
    f.b.stop_session(&rt.runtimes[0].id, StopOptions::default(), &nc())
        .unwrap();
    let (tx, rx) = channel();
    f.b.open_tunnel(spec, tx).unwrap();
    let failed = wait_for(&rx, 30, |e| {
        matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Failed { .. },
                ..
            }
        )
    });
    match failed {
        Some(TunnelEvent::State {
            state: TunnelState::Failed { error },
            ..
        }) => assert!(error.is(ErrorKind::SessionGone), "{error}"),
        other => panic!("{other:?}"),
    }
    assert!(
        f.server().get("autocreated").is_none(),
        "a runtime was auto-created"
    );
    assert!(f.assignments("alice").is_empty());
}

/// `colab stop` drops the session's record only at its end, so a forward started during a stop
/// could pass its check and then have `--proxy-mode` create a runtime under the name.
#[test]
fn a_forward_asked_for_while_its_session_stops_is_refused_and_creates_nothing() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("race", Accelerator::T4);
    let target = f.b.runtimes(&nc()).unwrap().runtimes[0].id.clone();
    let spec = TunnelSpec {
        account: alice.id.clone(),
        session: "race".into(),
        local_port: free_port(),
        remote_port: 8000,
        health_path: None,
    };
    // Read without `calls()`: the fake can be appending a line meanwhile.
    let stops = || {
        std::fs::read_to_string(f.state.join("calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|c| {
                c["argv"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!("stop")))
            })
            .count()
    };
    let stops_before = stops();
    f.knob("stop_hold", json!(true));
    std::thread::scope(|scope| {
        let stopping = scope.spawn(|| f.b.stop_session(&target, StopOptions::default(), &nc()));
        let end = Instant::now() + Duration::from_secs(30);
        while stops() == stops_before && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(stops() > stops_before, "`colab stop` never started");
        let (tx, _rx) = channel();
        let opened = f.b.open_tunnel(spec, tx);
        f.knob("stop_hold", json!(false));
        stopping.join().unwrap().unwrap();
        match opened {
            Err(error) => assert!(error.is(ErrorKind::SessionGone), "{error}"),
            Ok(id) => panic!("forward {id:?} opened while its session was being stopped"),
        }
    });
    assert!(f.b.tunnels().is_empty());
    assert!(
        f.server().get("autocreated").is_none(),
        "a runtime was auto-created"
    );
    assert!(f.assignments("alice").is_empty());
}

/// Opens a forward to `session` of `account` and returns the error it fails with.
fn forward_failure(f: &Fixture, account: &AccountId, session: &str) -> Error {
    let (tx, rx) = channel();
    let spec = TunnelSpec {
        account: account.clone(),
        session: session.into(),
        local_port: free_port(),
        remote_port: 8000,
        health_path: None,
    };
    f.b.open_tunnel(spec, tx).unwrap();
    let failed = wait_for(&rx, 30, |e| {
        matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Failed { .. },
                ..
            }
        )
    });
    match failed {
        Some(TunnelEvent::State {
            state: TunnelState::Failed { error },
            ..
        }) => error,
        other => panic!("{other:?}"),
    }
}

/// The tunnel checks the record before it starts the CLI, which reads the state file only later.
/// A record pruned in between (as `colab sessions` on the account can do to a runtime that ended)
/// must not have `--proxy-mode` create a runtime under the name.
#[test]
fn a_record_pruned_after_the_tunnels_check_creates_no_runtime() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("pruned", Accelerator::T4);
    f.knob("proxy_record_pruned", json!(true));
    let error = forward_failure(&f, &alice.id, "pruned");
    assert!(error.is(ErrorKind::SessionGone), "{error}");
    assert!(
        error.detail.contains("refused to create a runtime"),
        "{error:?}"
    );
    assert!(
        f.server().get("autocreated").is_none(),
        "a runtime was auto-created"
    );
    assert_eq!(
        f.assignments("alice").len(),
        1,
        "{:?}",
        f.assignments("alice")
    );
}

/// A CLI without the `Client.assign` the guard takes away is not run at all, rather than run
/// unguarded.
#[test]
fn a_cli_the_proxy_guard_cannot_disarm_is_not_run() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("odd", Accelerator::T4);
    let ran = || {
        f.calls()
            .iter()
            .filter(|c| {
                c["argv"]
                    .as_array()
                    .is_some_and(|a| a.contains(&json!("ssh")))
            })
            .count()
    };
    f.knob("cli_api_broken", json!(true));
    let error = forward_failure(&f, &alice.id, "odd");
    f.knob("cli_api_broken", json!(false));
    assert!(error.is(ErrorKind::UnsupportedCliVersion), "{error}");
    assert!(error.detail.contains("unsupported colab CLI"), "{error:?}");
    assert_eq!(ran(), 0, "the CLI ran");
    assert!(f.server().get("autocreated").is_none());
    assert_eq!(f.assignments("alice").len(), 1);
}

#[test]
fn tunnel_reports_429_and_port_in_use() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("busy", Accelerator::T4);
    f.knob("ssh_busy", json!(true));
    let (tx, rx) = channel();
    let spec = TunnelSpec {
        account: alice.id.clone(),
        session: "busy".into(),
        local_port: free_port(),
        remote_port: 8000,
        health_path: None,
    };
    f.b.open_tunnel(spec.clone(), tx).unwrap();
    match wait_for(&rx, 90, |e| {
        matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Failed { .. },
                ..
            }
        )
    }) {
        Some(TunnelEvent::State {
            state: TunnelState::Failed { error },
            ..
        }) => assert!(error.is(ErrorKind::SshBusy), "{error}"),
        other => panic!("{other:?}"),
    }
    f.knob("ssh_busy", json!(false));
    let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (tx, rx) = channel();
    let spec = TunnelSpec {
        local_port: taken.local_addr().unwrap().port(),
        ..spec
    };
    f.b.open_tunnel(spec, tx).unwrap();
    match wait_for(&rx, 30, |e| {
        matches!(
            e,
            TunnelEvent::State {
                state: TunnelState::Failed { .. },
                ..
            }
        )
    }) {
        Some(TunnelEvent::State {
            state: TunnelState::Failed { error },
            ..
        }) => assert!(error.is(ErrorKind::PortInUse), "{error}"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn usage_guard_stop_and_vanished_sessions() {
    let f = fixture();
    let alice = f.adopt_alice();
    let views = f.b.refresh_usage(&[], &nc()).unwrap();
    let snap = views[0].snapshot.unwrap();
    assert_eq!(snap.balance_cu, 50.0);
    assert!(!snap.stale);

    let mut spec = ProvisionSpec::new("floor", Accelerator::T4, &Defaults::default());
    spec.guard = GuardPolicy {
        min_balance_cu: Some(40.0),
        ..GuardPolicy::unlimited()
    };
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    let r = f.b.guard_poll(&nc()).unwrap();
    assert_eq!(r.decisions.len(), 1);
    assert!(!r.decisions[0].stopped);
    let rates = f.b.measured_rates();
    assert_eq!(rates.len(), 1, "{rates:?}");
    assert!(rates[0].matches(Accelerator::T4, false));
    assert_eq!(rates[0].reading.cu_per_hour, 1.76);
    f.edit_server(|s| s["accounts"]["alice"]["balance"] = json!(30.0));
    let r = f.b.guard_poll(&nc()).unwrap();
    assert!(r.decisions[0].stopped, "{:?}", r.decisions);
    assert!(f.assignments("alice").is_empty());
    let rt = f.b.runtimes(&nc()).unwrap();
    assert!(rt.runtimes.is_empty());

    f.provision("vanish", Accelerator::T4);
    f.edit_server(|s| s["accounts"]["alice"]["assignments"] = json!({}));
    let r = f.b.guard_poll(&nc()).unwrap();
    assert_eq!(r.vanished.len(), 1);
    assert_eq!(
        r.vanished[0],
        RuntimeRef {
            account: alice.id.clone(),
            endpoint: r.vanished[0].endpoint.clone(),
            name: Some("vanish".into())
        }
    );
    let _ = StopReason::Vanished;
}

/// Keeps the ledger's next write in the returned file. The ledger is replaced through a
/// temporary file: as a link it sends that write to the returned file, and the ledger is
/// that link until a second write replaces it.
fn keep_next_ledger_write(f: &Fixture, to: &str) -> (PathBuf, PathBuf) {
    let ledger = f.root.join("local").join("ledger.json");
    let write = f.root.join(to);
    let temporary = ledger.with_file_name(format!(".ledger.json.{}.tmp", std::process::id()));
    std::os::unix::fs::symlink(&write, &temporary).unwrap();
    (ledger, write)
}

fn ledger_entries(file: &Path) -> Vec<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

#[test]
fn a_usage_round_writes_the_ledger_once() {
    // What runs, whether it ended before the round, whether the round is the guard's,
    // and how many rates the round measures: only a session running alone is measured.
    for (sessions, ended, guard, measured) in [
        (&["alone"][..], false, true, 1),
        (&["first", "second"][..], false, true, 0),
        (&["alone"][..], true, true, 0),
        (&["alone"][..], false, false, 1),
    ] {
        let f = fixture();
        f.adopt_alice();
        for name in sessions {
            f.provision(name, Accelerator::T4);
        }
        if ended {
            f.edit_server(|s| s["accounts"]["alice"]["assignments"] = json!({}));
        }
        let round = || {
            if guard {
                f.b.guard_poll(&nc()).unwrap();
            } else {
                f.b.refresh_usage(&[], &nc()).unwrap();
            }
        };
        let case = format!("{sessions:?}, ended: {ended}, guard round: {guard}");

        let (ledger, write) = keep_next_ledger_write(&f, "write.json");
        round();
        assert!(write.exists(), "nothing was written ({case})");
        assert!(ledger.is_symlink(), "written more than once ({case})");
        let saved = RealBackend::new(f.cfg.clone()).unwrap().measured_rates();
        assert_eq!(saved.len(), measured, "{saved:?} ({case})");
        if guard && !ended {
            let entries = ledger_entries(&write);
            assert_eq!(entries.len(), sessions.len(), "{entries:?} ({case})");
            for e in &entries {
                assert_eq!(e["spend"]["rate_known"], true, "{e} ({case})");
            }
        }

        // The backend's clock stands still, so the same round again reads what is saved.
        let (_, again) = keep_next_ledger_write(&f, "again.json");
        round();
        assert!(!again.exists(), "written with nothing new ({case})");
    }
}

/// Starts a session the guard stops in its next round: the balance is under its floor.
fn session_under_its_floor(f: &Fixture) {
    f.adopt_alice();
    let mut spec = ProvisionSpec::new("floor", Accelerator::T4, &Defaults::default());
    spec.guard = GuardPolicy {
        min_balance_cu: Some(40.0),
        ..GuardPolicy::unlimited()
    };
    let (tx, _rx) = channel();
    f.b.provision(spec, tx, &nc()).unwrap();
    f.edit_server(|s| s["accounts"]["alice"]["balance"] = json!(30.0));
}

#[test]
fn a_guard_stop_saves_what_the_round_read_before_it_stops() {
    let f = fixture();
    session_under_its_floor(&f);

    let (ledger, write) = keep_next_ledger_write(&f, "write.json");
    let r = f.b.guard_poll(&nc()).unwrap();
    assert!(r.decisions[0].stopped, "{:?}", r.decisions);
    let before = &ledger_entries(&write)[0];
    assert!(before["stopped"].is_null(), "{before}");
    assert_eq!(before["spend"]["rate_known"], true, "{before}");
    assert!(!before["measured_rate"].is_null(), "{before}");
    assert!(!ledger.is_symlink());
    let after = &ledger_entries(&ledger)[0];
    assert!(!after["stopped"].is_null(), "{after}");
}

#[test]
fn a_failed_stop_record_write_is_made_by_the_next_guard_round() {
    let f = fixture();
    session_under_its_floor(&f);
    let ledger = f.cfg.local_dir.join("ledger.json");
    let before = std::fs::read_to_string(&ledger).unwrap();
    // A folder where the file was makes every write fail.
    std::fs::remove_file(&ledger).unwrap();
    std::fs::create_dir(&ledger).unwrap();
    let r = f.b.guard_poll(&nc()).unwrap();
    assert!(r.decisions[0].stopped, "{:?}", r.decisions);
    std::fs::remove_dir(&ledger).unwrap();
    std::fs::write(&ledger, &before).unwrap();

    // No session is left for this round to read.
    assert!(f.b.guard_poll(&nc()).unwrap().decisions.is_empty());
    let e = &ledger_entries(&ledger)[0];
    assert!(!e["stopped"].is_null(), "{e}");
    assert_eq!(e["spend"]["rate_known"], true, "{e}");
}

#[test]
fn usage_reconciles_before_counting_managed_sessions() {
    for guard in [false, true] {
        let f = fixture();
        f.adopt_alice();
        f.provision("gone", Accelerator::T4);
        f.edit_server(|s| {
            s["accounts"]["alice"]["assignments"] = json!({
                "m-browser": {"accelerator": "T4", "high_mem": false}
            })
        });
        let views = if guard {
            let report = f.b.guard_poll(&nc()).unwrap();
            assert_eq!(report.vanished.len(), 1);
            report.usage
        } else {
            f.b.refresh_usage(&[], &nc()).unwrap()
        };
        assert!(views[0].ownership_verified);
        assert_eq!(views[0].unmanaged_runtimes, 1);
    }
}

#[test]
fn ownership_is_unverified_when_listing_fails_and_recovers_on_a_new_reading() {
    let f = fixture();
    f.adopt_alice();
    f.provision("managed", Accelerator::T4);
    f.knob("cli_api_broken", json!(true));
    for views in [
        f.b.refresh_usage(&[], &nc()).unwrap(),
        f.b.guard_poll(&nc()).unwrap().usage,
    ] {
        assert!(views[0].snapshot.is_some_and(|s| !s.stale));
        assert!(!views[0].ownership_verified);
    }
    f.knob("cli_api_broken", json!(false));
    f.b.runtimes(&nc()).unwrap();
    assert!(
        !f.b.usage()[0].ownership_verified,
        "listing does not rewrite a reading"
    );
    assert!(f.b.refresh_usage(&[], &nc()).unwrap()[0].ownership_verified);
}

#[test]
fn ownership_is_verified_without_live_ledger_entries_even_if_listing_fails() {
    for stopped in [false, true] {
        let f = fixture();
        f.adopt_alice();
        if stopped {
            f.provision("ended", Accelerator::T4);
            let target = f.b.runtimes(&nc()).unwrap().runtimes[0].id.clone();
            f.b.stop_session(&target, StopOptions::default(), &nc())
                .unwrap();
        }
        f.edit_server(|s| {
            s["accounts"]["alice"]["assignments"] = json!({
                "m-browser": {"accelerator": "T4"}
            });
        });
        f.knob("cli_api_broken", json!(true));
        let views = f.b.refresh_usage(&[], &nc()).unwrap();
        assert!(views[0].ownership_verified);
        assert_eq!(views[0].unmanaged_runtimes, 1);
        assert!(!views[0].snapshot.unwrap().stale);
    }
}

#[test]
fn runtime_listing_survives_ledger_write_failure() {
    let f = fixture();
    f.adopt_alice();
    f.provision("ended", Accelerator::T4);
    f.provision("running", Accelerator::T4);
    let running_endpoint =
        f.b.runtimes(&nc())
            .unwrap()
            .runtimes
            .into_iter()
            .find(|r| r.id.name.as_deref() == Some("running"))
            .unwrap()
            .id
            .endpoint;
    f.edit_server(|s| {
        s["accounts"]["alice"]["assignments"]
            .as_object_mut()
            .unwrap()
            .retain(|endpoint, _| endpoint == &running_endpoint);
    });
    let ledger_file = f.cfg.local_dir.join("ledger.json");
    std::fs::remove_file(&ledger_file).unwrap();
    std::fs::create_dir(&ledger_file).unwrap();
    let view = f.b.runtimes(&nc()).unwrap();
    assert_eq!(view.runtimes.len(), 1);
    assert_eq!(view.runtimes[0].id.name.as_deref(), Some("running"));
}

#[test]
fn endpoint_backfill_is_persisted_and_missing_names_do_not_end_sessions() {
    let mut f = fixture();
    let account = f.adopt_alice();
    f.provision("managed", Accelerator::T4);
    let state_file = f.state_file(&account.id);
    let state = std::fs::read_to_string(&state_file).unwrap();
    let ledger_file = f.cfg.local_dir.join("ledger.json");
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_file).unwrap()).unwrap();
    ledger[0]["endpoint"] = Value::Null;
    std::fs::write(&ledger_file, ledger.to_string()).unwrap();
    f.b = RealBackend::new(f.cfg.clone()).unwrap();

    for contents in [None, Some("not json"), Some("{}")] {
        if let Some(contents) = contents {
            std::fs::write(&state_file, contents).unwrap();
        } else {
            std::fs::remove_file(&state_file).unwrap();
        }
        let views = f.b.refresh_usage(&[], &nc()).unwrap();
        assert!(!views[0].ownership_verified);
        let ledger: Value =
            serde_json::from_str(&std::fs::read_to_string(&ledger_file).unwrap()).unwrap();
        assert!(ledger[0]["endpoint"].is_null());
        assert!(ledger[0]["stopped"].is_null());
    }
    std::fs::write(&state_file, state).unwrap();
    assert!(f.b.runtimes(&nc()).unwrap().runtimes[0].managed);
    let ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_file).unwrap()).unwrap();
    assert!(ledger[0]["endpoint"].is_string());
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    std::fs::remove_file(&state_file).unwrap();
    assert!(f.b.refresh_usage(&[], &nc()).unwrap()[0].ownership_verified);
    f.edit_server(|s| s["accounts"]["alice"]["assignments"] = json!({}));
    assert_eq!(f.b.guard_poll(&nc()).unwrap().vanished.len(), 1);
}

#[test]
fn a_session_without_an_endpoint_ends_once_nothing_listed_could_be_it() {
    let mut f = fixture();
    let account = f.adopt_alice();
    f.provision("managed", Accelerator::T4);
    let state_file = f.state_file(&account.id);
    let ledger_file = f.cfg.local_dir.join("ledger.json");
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_file).unwrap()).unwrap();
    ledger[0]["endpoint"] = Value::Null;
    std::fs::write(&ledger_file, ledger.to_string()).unwrap();
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    std::fs::remove_file(&state_file).unwrap();

    // Its runtime is still listed and unnamed, so it could be the session.
    assert!(!f.b.refresh_usage(&[], &nc()).unwrap()[0].ownership_verified);
    f.edit_server(|s| s["accounts"]["alice"]["assignments"] = json!({}));
    let report = f.b.guard_poll(&nc()).unwrap();
    assert_eq!(report.vanished.len(), 1);
    assert_eq!(report.vanished[0].name.as_deref(), Some("managed"));
    assert!(report.usage[0].ownership_verified);
}

#[test]
fn a_stop_without_an_endpoint_suspects_an_orphan_and_releases_nothing() {
    let mut f = fixture();
    let account = f.adopt_alice();
    f.provision("managed", Accelerator::T4);
    let state_file = f.state_file(&account.id);
    let ledger_file = f.cfg.local_dir.join("ledger.json");
    let mut ledger: Value =
        serde_json::from_str(&std::fs::read_to_string(&ledger_file).unwrap()).unwrap();
    ledger[0]["endpoint"] = Value::Null;
    std::fs::write(&ledger_file, ledger.to_string()).unwrap();
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    std::fs::remove_file(&state_file).unwrap();

    let target = RuntimeRef {
        account: account.id.clone(),
        endpoint: String::new(),
        name: Some("managed".into()),
    };
    let err =
        f.b.stop_session(&target, StopOptions::default(), &nc())
            .unwrap_err();
    assert!(err.is(ErrorKind::OrphanSuspected), "{err}");
    assert_eq!(f.assignments("alice").len(), 1);
}

#[test]
fn keyring_and_cli_api_failures_are_typed() {
    let f = fixture();
    f.adopt_alice();
    f.knob("cli_api_broken", json!(true));
    let rt = f.b.runtimes(&nc()).unwrap();
    assert!(rt.errors[0].error.is(ErrorKind::UnsupportedCliVersion));
    f.knob("cli_api_broken", json!(false));
    f.knob("keyring_locked", json!(true));
    assert!(
        f.b.accounts(&nc())
            .unwrap_err()
            .is(ErrorKind::KeyringUnavailable)
    );
}

/// A usage poll refreshes an expired token over HTTP, so a switch or a removal
/// can land before it writes the token back.
#[test]
fn a_token_refreshed_during_a_switch_or_removal_is_not_written_over_it() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.add_bob();
    f.b.switch_account(&alice.id, &nc()).unwrap();
    let path = f.state.join("keyring.json");
    let keyring =
        || -> Value { serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap() };
    let slot = "google-colab-cli\u{0}oauth_token".to_owned();
    let vault = format!("colab-playground\u{0}account:{}", alice.id.as_str());
    let fresh = || -> Value { serde_json::from_str(&token("alice")).unwrap() };
    let expire = |keys: &[&String]| {
        let mut k = keyring();
        let mut t = fresh();
        t["expired"] = json!(true);
        for key in keys {
            k[key.as_str()] = json!(t.to_string());
        }
        std::fs::write(&path, k.to_string()).unwrap();
    };
    let read = |key: &String| -> Option<Value> {
        keyring()[key.as_str()]
            .as_str()
            .map(|s| serde_json::from_str(s).unwrap())
    };
    let poll = || {
        let r = f
            .helper()
            .usage_many(std::slice::from_ref(&alice.id), &nc())
            .unwrap();
        assert!(r[0].1.is_ok(), "{r:?}");
    };

    // Nothing lands meanwhile: both copies get the refreshed token.
    expire(&[&slot, &vault]);
    poll();
    assert_eq!(read(&slot), Some(fresh()));
    assert_eq!(read(&vault), Some(fresh()));

    expire(&[&slot, &vault]);
    f.knob(
        "keyring_during_refresh",
        json!({ slot.clone(): token("bob") }),
    );
    poll();
    assert_eq!(f.slot(), token("bob"), "the switch to bob stands");
    assert_eq!(read(&vault), Some(fresh()));

    expire(&[&vault]);
    f.knob("keyring_during_refresh", json!({ vault.clone(): null }));
    poll();
    assert_eq!(read(&vault), None, "a removed account is not saved again");
    assert_eq!(f.slot(), token("bob"));
}

#[test]
fn history_redaction_scrubs_only_secret_values() {
    let f = fixture();
    let helper = f.helper();
    let secret = "hf_Ab'c\"d\\é";
    let missing = helper
        .history_redact("nothing-here", &[secret.to_owned()], &nc())
        .unwrap();
    assert!(!missing.present);
    assert_eq!(missing.redacted_lines, 0);

    let path = f.history_path("sess-1");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    // Line 1: the CLI's own encoding (repr inside the prelude, then JSON).
    let prelude = format!(
        "import os\nos.environ['PLUGIN_HF_TOKEN'] = {}\nprint('ok')",
        python_repr(secret)
    );
    let cell = json!({"event_type": "execution", "code": prelude, "outputs": [{"text": format!("token {secret}\n")}]});
    let unrelated =
        r#"{"event_type": "session_created", "endpoint": "gpu-t4-s-1",   "spacing": "kept"}"#;
    let raw = format!("not json at all {secret} tail");
    std::fs::write(&path, format!("{cell}\n{unrelated}\n{raw}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    let r = helper
        .history_redact("sess-1", &[secret.to_owned(), "abc".to_owned()], &nc())
        .unwrap();
    assert!(r.present);
    assert_eq!(r.redacted_lines, 2);
    let text = std::fs::read_to_string(&path).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert!(!text.contains("hf_Ab"), "{text}");
    let first: Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(
        first["code"],
        "import os\nos.environ['PLUGIN_HF_TOKEN'] = '***'\nprint('ok')"
    );
    assert_eq!(first["outputs"][0]["text"], "token ***\n");
    assert_eq!(
        lines[1], unrelated,
        "lines without secrets are left byte-for-byte"
    );
    assert_eq!(lines[2], "not json at all *** tail");
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(text.ends_with('\n'));
}

/// Python's `repr()` of a str, for the characters used in the test above.
fn python_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

#[test]
fn switch_impact_lists_unmanaged_runtimes_via_the_helper() {
    let f = fixture();
    let alice = f.adopt_alice();
    let bob = f.add_bob();
    f.provision("bob-t4", Accelerator::T4);
    f.edit_server(|s| {
        s["accounts"]["bob"]["assignments"]["browser-9"] =
            json!({"accelerator": "L4", "variant": "GPU", "shape": "STANDARD"});
    });
    let impact = f.b.switch_impact(&alice.id).unwrap();
    assert_eq!(impact.from.as_ref(), Some(&bob.id));
    assert_eq!(impact.sessions_left_running.len(), 1);
    let unmanaged = impact.unmanaged_left_running.unwrap();
    assert_eq!(unmanaged.len(), 1);
    assert_eq!(unmanaged[0].endpoint, "browser-9");
    assert_eq!(unmanaged[0].account, bob.id);
    let same = f.b.switch_impact(&bob.id).unwrap();
    assert_eq!(same.unmanaged_left_running, Some(vec![]));
}

#[test]
fn switch_impact_never_reports_unlisted_runtimes_as_none() {
    let f = fixture();
    let alice = f.adopt_alice();
    let bob = f.add_bob();
    let left = |to: &AccountId| f.b.switch_impact(to).unwrap().unmanaged_left_running;
    // The helper answers, but reports that bob's runtimes could not be listed.
    f.knob("cli_api_broken", json!(true));
    assert_eq!(left(&alice.id), None, "no list and no usage");
    assert_eq!(left(&bob.id), Some(vec![]), "staying leaves nothing behind");

    f.b.refresh_usage(&[], &nc()).unwrap();
    assert_eq!(
        left(&alice.id),
        None,
        "a usage reading of zero is not a list"
    );

    // Usage that shows the runtime does not stand in for the list either.
    f.edit_server(|s| {
        s["accounts"]["bob"]["assignments"]["browser-9"] =
            json!({"accelerator": "L4", "variant": "GPU", "shape": "STANDARD"});
    });
    let usage = f.b.refresh_usage(&[], &nc()).unwrap();
    let bobs = usage.iter().find(|u| u.account == bob.id).unwrap();
    assert_eq!(bobs.unmanaged_runtimes, 1);
    assert_eq!(left(&alice.id), None);

    // The helper failing outright, before it answers for any account.
    f.knob("cli_api_broken", json!(false));
    f.knob("keyring_locked", json!(true));
    assert_eq!(left(&alice.id), None);

    f.knob("keyring_locked", json!(false));
    let listed = left(&alice.id).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].endpoint, "browser-9");
}

/// Overriding only the `colab` path derives the interpreter from its
/// shebang (no Python is run), and bad paths say what to fix.
#[test]
fn colab_path_override_derives_the_interpreter() {
    let tmp = tempfile::tempdir().unwrap();
    // Canonical, because the launcher form resolves symlinks and macOS keeps its temp
    // directories behind one (/var -> /private/var).
    let root = tmp.path().canonicalize().unwrap();
    let root = root.as_path();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let exe = |p: &Path, text: &str| {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
    };
    let resolve = |p: &Path| Toolchain::from_colab_path(s(p)).resolve(&Host::Local, &[], &nc());
    let reason = |p: &Path| resolve(p).unwrap_err().param("reason").map(str::to_owned);

    assert_eq!(
        reason(&root.join("missing/colab")).as_deref(),
        Some("not_found")
    );
    let plain = root.join("plain/colab");
    std::fs::create_dir_all(plain.parent().unwrap()).unwrap();
    std::fs::write(&plain, "#!/usr/bin/python3\n").unwrap();
    assert_eq!(reason(&plain).as_deref(), Some("not_executable"));
    let shell = root.join("shell/colab");
    exe(&shell, "#!/bin/sh\necho hi\n");
    assert_eq!(reason(&shell).as_deref(), Some("no_python_shebang"));

    // A uv/pip entry script whose interpreter is missing, then present.
    let venv_python = root.join("venv/bin/python");
    let entry = root.join("venv/bin/colab");
    exe(&entry, &format!("#!{}\nimport sys\n", s(&venv_python)));
    let err = resolve(&entry).unwrap_err();
    assert_eq!(err.param("reason"), Some("interpreter_missing"));
    assert_eq!(err.param("interpreter"), Some(s(&venv_python).as_str()));
    exe(&venv_python, "#!/bin/sh\nexit 0\n");
    assert_eq!(resolve(&entry).unwrap().helper_python, s(&venv_python));

    // Through a symlink (as ~/.local/bin/colab is), and the /bin/sh launcher form.
    let link = root.join("bin/colab");
    std::fs::create_dir_all(link.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(&entry, &link).unwrap();
    assert_eq!(resolve(&link).unwrap().helper_python, s(&venv_python));
    let launcher = root.join("venv/bin/colab-launcher");
    exe(
        &launcher,
        "#!/bin/sh\n'''exec' \"$(dirname -- \"$(realpath -- \"$0\")\")\"/'python' \"$0\" \"$@\"\n' '''\n",
    );
    let t = resolve(&launcher).unwrap();
    assert_eq!(t.helper_python, s(&root.join("venv/bin").join("python")));
    assert_eq!(t.colab, s(&launcher));
}

/// The real launch and poll snippets, run in one Python process standing in
/// for the kernel (globals persist between cells, as in Colab): a secret the
/// script prints or puts into status.json never appears in the poll output.
#[test]
fn poll_snippet_scrubs_secrets_kept_in_kernel_memory() {
    use colab_playground_core::{vm, watchdog};
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("vm").to_string_lossy().into_owned();
    let script = br#"import json, os, time
secret = os.environ["PLUGIN_INPUT_API_KEY"]
print("leaking " + secret, flush=True)
st = os.environ["PLUGIN_STATUS_FILE"]
with open(st + ".tmp", "w") as fh:
    json.dump({"state": "running", "stage": "s", "message": "m " + secret, "outputs": {"k": [secret]}}, fh)
os.replace(st + ".tmp", st)
time.sleep(30)
"#;
    let write = |name: &str, text: String| {
        let p = tmp.path().join(name);
        std::fs::write(&p, text.replace(watchdog::VM_BASE, &base)).unwrap();
        p.to_string_lossy().into_owned()
    };
    let launch = write("launch.py", vm::plugin_launch_snippet(script));
    let poll = write("poll.py", vm::plugin_poll_snippet());
    let kill = write("kill.py", vm::plugin_kill_snippet());
    let driver = write(
        "driver.py",
        r#"import contextlib, io, json, os, sys, time
g = {"__name__": "__main__"}
os.environ.update({"PLUGIN_INPUT_API_KEY": "sk-VMSECRET789", "PLUGIN_INPUT_REPO": "a/b",
                   "CPG_RUN_ID": "r1", "CPG_SCRIPT_NAME": "w.py", "CPG_SECRET_KEYS": "PLUGIN_INPUT_API_KEY"})
exec(open(sys.argv[1]).read(), g)
assert "PLUGIN_INPUT_API_KEY" not in os.environ, "secret left in the kernel env"
result = None
for _ in range(100):
    time.sleep(0.1)
    os.environ.update({"CPG_RUN_ID": "r1", "CPG_LOG_OFFSET": "0"})
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        exec(open(sys.argv[2]).read(), g)
    result = buf.getvalue()
    if "leaking" in result and '"message"' in result:
        break
os.environ["CPG_RUN_ID"] = "r1"
with contextlib.redirect_stdout(io.StringIO()):
    exec(open(sys.argv[3]).read(), g)
print("POLL " + result.strip())
"#
        .to_owned(),
    );
    let out = Host::Local
        .run_program(
            "python3",
            &["-B".to_owned(), driver, launch, poll, kill],
            &[("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned())],
            &nc(),
            Some(Duration::from_secs(60)),
        )
        .unwrap();
    assert!(out.success(), "{}\n{}", out.stdout, out.stderr);
    let line = out.stdout.lines().find(|l| l.starts_with("POLL ")).unwrap();
    assert!(!out.stdout.contains("sk-VMSECRET789"), "{}", out.stdout);
    assert!(
        line.contains("leaking ***") && line.contains("m ***"),
        "{line}"
    );
    let v: Value = serde_json::from_str(line.trim_start_matches("POLL __CPG_RESULT__ ")).unwrap();
    assert_eq!(v["status"]["outputs"]["k"][0], "***");
}

#[test]
fn poll_snippet_reads_a_fast_growing_log_in_whole_lines_up_to_its_end() {
    use colab_playground_core::{vm, watchdog};
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("vm").to_string_lossy().into_owned();
    let poll = tmp.path().join("poll.py");
    std::fs::write(
        &poll,
        vm::plugin_poll_snippet().replace(watchdog::VM_BASE, &base),
    )
    .unwrap();
    let driver = tmp.path().join("driver.py");
    std::fs::write(
        &driver,
        r#"import contextlib, io, json, os, sys
poll_code, base, reads = open(sys.argv[1]).read(), sys.argv[2], int(sys.argv[3])
os.makedirs(base + "/runs/r1")
path = base + "/runs/r1/run.log"

def poll(offset):
    os.environ.update({"CPG_RUN_ID": "r1", "CPG_LOG_OFFSET": str(offset)})
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        exec(poll_code, {"__name__": "__main__"})
    return json.loads(buf.getvalue().split("__CPG_RESULT__ ", 1)[1])

def read_all(offset):
    """What the app shows from `offset` on: the text, the bytes left out, the next offset."""
    text, skipped = "", 0
    for n in range(reads + 1):
        r = poll(offset)
        assert len(r["log"].encode()) <= 16384, "one poll stays small"
        assert n == 0 or not r["skipped"], "bytes are left out once, not in the middle"
        text, skipped, offset = text + r["log"], skipped + r["skipped"], r["offset"]
        if offset >= r["size"]:
            assert r["size"] == os.path.getsize(path)
            return text, skipped, offset
        assert r["log"].endswith("\n"), "a line is not split between two polls"
    raise AssertionError("the end of the log was not reached in %d polls" % reads)

def write(mode, first, count):
    with open(path, mode) as fh:
        for i in range(first, first + count):
            fh.write("line %06d %s\u00e9\n" % (i, "x" * (i % 97)))

# More than one poll holds, less than the app keeps: all of it, with nothing left out.
write("w", 0, 2000)
size = os.path.getsize(path)
assert 16384 * 4 < size < 16384 * 16
text, skipped, offset = read_all(0)
assert (text, skipped, offset) == (open(path, encoding="utf-8").read(), 0, size)
assert poll(offset)["log"] == "" and poll(offset)["offset"] == offset

# Far more than the app keeps: the middle is left out and counted, the end is all there.
write("a", 2000, 20000)
with open(path, "a") as fh:
    fh.write("Traceback: the error, no newline after it")
whole = open(path, "rb").read()
text, skipped, end = read_all(offset)
assert skipped > 0 and end == len(whole)
shown = whole[offset + skipped:].decode()
assert text == shown and shown.startswith("line ") and shown.endswith("no newline after it")
assert len(shown.encode()) > 16384 * 15

# A log that became shorter than the offset is read from its start.
write("w", 0, 3)
assert read_all(end)[0] == open(path, encoding="utf-8").read()
print("OK")
"#,
    )
    .unwrap();
    let s = |p: &Path| p.to_string_lossy().into_owned();
    let out = Host::Local
        .run_program(
            "python3",
            &[
                "-B".to_owned(),
                s(&driver),
                s(&poll),
                base,
                vm::LOG_BACKLOG_READS.to_string(),
            ],
            &[("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned())],
            &nc(),
            Some(Duration::from_secs(60)),
        )
        .unwrap();
    assert!(
        out.success() && out.stdout.contains("OK"),
        "{}\n{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn worker_quant_fitting_matches_the_rust_vectors() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let worker = root.join("../../plugins/llama-cpp/worker.py");
    let vectors = root.join("tests/data/quant_fit_vectors.json");
    // -B / PYTHONDONTWRITEBYTECODE: never leave __pycache__ inside the repo.
    let args = vec![
        "-B".to_owned(),
        worker.to_string_lossy().into_owned(),
        "--fit-self-test".to_owned(),
        vectors.to_string_lossy().into_owned(),
    ];
    let env = vec![("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned())];
    let out = Host::Local
        .run_program("python3", &args, &env, &nc(), Some(Duration::from_secs(60)))
        .unwrap();
    assert!(out.success(), "{}\n{}", out.stdout, out.stderr);
    assert!(!out.stdout.contains("FAIL"), "{}", out.stdout);
}

#[test]
fn notebook_job_worker_passes_its_self_test() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let worker = root.join("../../plugins/notebook-job/worker.py");
    // Links, parameters and the run log; running cells needs a Jupyter kernel, which CI lacks.
    let args = vec![
        "-B".to_owned(),
        worker.to_string_lossy().into_owned(),
        "--self-test".to_owned(),
    ];
    let env = vec![("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned())];
    let out = Host::Local
        .run_program("python3", &args, &env, &nc(), Some(Duration::from_secs(60)))
        .unwrap();
    assert!(
        out.success() && out.stdout.contains("OK"),
        "{}\n{}",
        out.stdout,
        out.stderr
    );
}

#[test]
fn probe_uses_configured_colab_path_instead_of_path_binary() {
    let f = fixture();
    let expected = f.cfg.toolchain.clone().unwrap();
    let report = f.b.probe(&nc()).unwrap();
    assert_eq!(report.colab.as_deref(), Some(expected.colab.as_str()));
    assert_eq!(report.colab_version.as_deref(), Some("0.8.1-fake"));
    assert_eq!(
        report.helper_python.as_deref(),
        Some(expected.helper_python.as_str())
    );
    assert!(report.keyring_ok);

    // macOS rejects nested `#!` scripts, so test `Toolchain::from_colab_path` with the
    // `#!/bin/sh` + sibling `python` launcher layout produced by `uv` and `pip`.
    let custom = f.root.join("custom-cli");
    std::fs::create_dir_all(&custom).unwrap();
    // `RESOLVE_SCRIPT` resolves symlinks with `readlink -f` (e.g. `/var` -> `/private/var`).
    let custom = std::fs::canonicalize(&custom).unwrap();
    let fake = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fake");
    let custom_py = custom.join("python");
    install_fake_python(&fake, &custom_py);
    let custom_colab = custom.join("colab");
    std::fs::write(
        &custom_colab,
        format!("#!/bin/sh\nexec python3 \"{}\" \"$@\"\n", expected.colab),
    )
    .unwrap();
    std::fs::set_permissions(&custom_colab, std::fs::Permissions::from_mode(0o755)).unwrap();

    let mut cfg = f.cfg.clone();
    cfg.local_dir = f.root.join("local-custom");
    cfg.toolchain = Some(Toolchain::from_colab_path(
        custom_colab.to_string_lossy().into_owned(),
    ));
    let b2 = RealBackend::new(cfg).unwrap();
    let r2 = b2.probe(&nc()).unwrap();
    assert_eq!(
        r2.colab.as_deref(),
        Some(custom_colab.to_string_lossy().as_ref())
    );
    assert_eq!(r2.colab_version.as_deref(), Some("0.8.1-fake"));
    assert_eq!(
        r2.helper_python.as_deref(),
        Some(custom_py.to_string_lossy().as_ref())
    );
    assert!(r2.keyring_ok);

    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(f.b.probe(&cancelled).unwrap_err().is(ErrorKind::Cancelled));
}

#[test]
fn probe_blames_the_configured_path_when_nothing_runs_there() {
    let f = fixture();
    let mut cfg = f.cfg.clone();
    cfg.local_dir = f.root.join("local-missing");
    let mut toolchain = cfg.toolchain.clone().unwrap();
    toolchain.colab = f.root.join("no-such-colab").to_string_lossy().into_owned();
    cfg.toolchain = Some(toolchain);
    let backend = RealBackend::new(cfg).unwrap();
    // `NotInstalled` would make the checklist offer an install that cannot help.
    let error = backend.probe(&nc()).unwrap_err();
    assert!(error.is(ErrorKind::InvalidInput), "{error}");
}

#[test]
fn a_runtime_started_with_the_cli_is_listed_by_its_name_there_since_it_was_ready() {
    let f = fixture();
    f.adopt_alice();
    // Half an hour before the fixed clock (2026-01-01T00:00:00Z), after an older session of
    // the same name on another runtime.
    f.cli_started("alice", "old-1", "finetune", "2025-12-30T09:00:00+00:00");
    f.edit_server(|s| {
        s["accounts"]["alice"]["assignments"]
            .as_object_mut()
            .unwrap()
            .remove("old-1");
    });
    f.cli_started(
        "alice",
        "cli-1",
        "finetune",
        "2025-12-31T23:30:00.250000+00:00",
    );
    f.edit_server(|s| {
        s["accounts"]["alice"]["assignments"]["browser-1"] =
            json!({"accelerator": "L4", "variant": "GPU", "shape": "STANDARD"});
    });
    let rt = f.b.runtimes(&nc()).unwrap();
    assert!(rt.errors.is_empty(), "{:?}", rt.errors);
    let cli = rt
        .runtimes
        .iter()
        .find(|r| r.id.endpoint == "cli-1")
        .unwrap();
    assert!(!cli.managed && cli.id.name.is_none());
    let session = cli.cli_session.as_ref().unwrap();
    assert_eq!(session.name, "finetune");
    assert_eq!(
        session.created_at,
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs_f64(1_767_223_800.25))
    );
    let browser = rt
        .runtimes
        .iter()
        .find(|r| r.id.endpoint == "browser-1")
        .unwrap();
    assert_eq!(browser.cli_session, None);
    // The tokens in the CLI's state file stay in the helper.
    let reply = f
        .helper()
        .call("cli-sessions", &["cli-1".to_owned()], &nc())
        .unwrap();
    assert!(reply.to_string().contains("finetune"), "{reply}");
    assert!(!reply.to_string().contains("cli-proxy-token"), "{reply}");
    // The name is the CLI's: a stop goes by endpoint, as for any runtime opened elsewhere.
    f.b.stop_session(&cli.id, StopOptions::default(), &nc())
        .unwrap();
    assert!(!f.assignments("alice").contains_key("cli-1"));
}

#[test]
fn only_the_listing_looks_runtimes_up_in_the_cli_and_once_each() {
    let f = fixture();
    f.adopt_alice();
    f.provision("mine", Accelerator::T4);
    f.cli_started("alice", "cli-1", "finetune", "2025-12-31T23:30:00+00:00");
    let rt = f.b.runtimes(&nc()).unwrap();
    assert_eq!(
        f.cli_lookups(),
        [["cli-1"]],
        "the runtime without a name only"
    );
    f.b.runtimes(&nc()).unwrap();
    assert_eq!(f.cli_lookups().len(), 1, "found, kept");
    f.b.guard_poll(&nc()).unwrap();
    f.b.refresh_usage(&[], &nc()).unwrap();
    let mine = rt
        .runtimes
        .iter()
        .find(|r| r.id.name.as_deref() == Some("mine"))
        .unwrap();
    f.b.stop_session(&mine.id, StopOptions::default(), &nc())
        .unwrap();
    assert_eq!(
        f.cli_lookups().len(),
        1,
        "guard, usage and stop never look up"
    );
}

#[test]
fn a_failed_cli_lookup_leaves_the_listing_and_is_tried_again_a_minute_later() {
    let mut f = fixture();
    let clock = Arc::new(ManualClock::fixed());
    f.cfg.clock = clock.clone();
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    f.adopt_alice();
    f.cli_started("alice", "cli-1", "finetune", "2025-12-31T23:30:00+00:00");
    f.knob("helper_fails", json!(["cli-sessions"]));
    let listed = |f: &Fixture| {
        let rt = f.b.runtimes(&nc()).unwrap();
        assert!(rt.errors.is_empty(), "{:?}", rt.errors);
        rt.runtimes
            .into_iter()
            .find(|r| r.id.endpoint == "cli-1")
            .unwrap()
    };
    assert_eq!(listed(&f).cli_session, None);
    f.knob("helper_fails", json!([]));
    assert_eq!(listed(&f).cli_session, None, "not again within a minute");
    clock.advance(Duration::from_secs(60));
    assert_eq!(listed(&f).cli_session.unwrap().name, "finetune");
    assert_eq!(f.cli_lookups().len(), 2);
}

#[test]
fn a_runtime_the_cli_started_before_its_account_was_adopted_runs_since_it_was_ready() {
    let f = fixture();
    // Adopting copies the CLI's default state file into the account's: the runtime arrives with
    // a name, but this app did not start it. The CLI takes any string as a name.
    f.cli_started(
        "alice",
        "cli-1",
        "training run",
        "2025-12-31T23:30:00+00:00",
    );
    f.adopt_alice();
    let rt = f.b.runtimes(&nc()).unwrap();
    let cli = rt
        .runtimes
        .iter()
        .find(|r| r.id.endpoint == "cli-1")
        .unwrap();
    assert!(!cli.managed);
    assert_eq!(cli.id.name.as_deref(), Some("training run"));
    assert_eq!(
        cli.cli_session.as_ref().and_then(|s| s.created_at),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_223_800))
    );
}

// ---- code run on a runtime. The fake runs these snippets for real, in a folder that stands
// for the runtime's, so the code is a process on this computer. Linux only, as the runtime: the
// snippets read `/proc`.

#[cfg(target_os = "linux")]
fn listed_ref(f: &Fixture, name: &str) -> RuntimeRef {
    f.b.runtimes(&nc())
        .unwrap()
        .runtimes
        .into_iter()
        .find(|r| r.id.name.as_deref() == Some(name))
        .expect("listed")
        .id
}

/// Polls `run` until it has ended and all of its output is read; the output and the last poll.
#[cfg(target_os = "linux")]
fn run_to_end(
    f: &Fixture,
    run: &colab_playground_core::backend::CodeRun,
) -> (String, colab_playground_core::backend::CodePoll) {
    let (mut output, mut offset) = (String::new(), 0);
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        let poll = f.b.poll_code(run, offset, &nc()).unwrap();
        output.push_str(&poll.output);
        offset = poll.offset;
        if !poll.running && poll.offset >= poll.size {
            return (output, poll);
        }
        assert!(Instant::now() < end, "still running: {output}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Whether process `pid` still runs (a zombie does not).
#[cfg(target_os = "linux")]
fn process_runs(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        let state = stat.rsplit_once(')').map(|(_, rest)| rest.trim_start());
        !matches!(
            state.and_then(|rest| rest.chars().next()),
            Some('Z' | 'X') | None
        )
    })
}

#[cfg(target_os = "linux")]
#[test]
fn code_runs_on_its_own_and_ends_with_its_exit_code() {
    use colab_playground_core::backend::CodeLanguage;
    let f = fixture();
    f.adopt_alice();
    f.provision("box", Accelerator::None);
    let target = listed_ref(&f, "box");

    let code =
        "import os, sys\nprint('in', os.getcwd())\nprint('oops', file=sys.stderr)\nsys.exit(3)\n";
    let run =
        f.b.start_code(&target, CodeLanguage::Python, code, &nc())
            .unwrap();
    assert!(run.dir.ends_with(&format!("/code/{}", run.id)), "{run:?}");
    assert_eq!(run.session, "box");
    let (output, last) = run_to_end(&f, &run);
    assert_eq!(last.exit_code, Some(3));
    let content = f.state.join("vm").join(&target.endpoint).join("content");
    assert_eq!(
        output,
        format!("in {}\noops\n", content.display()),
        "both streams, in Colab's folder"
    );

    let bash = "echo \"$CPG_RUN_ID-$CPG_FAKE_STATE\"\nprintf 'é%.0s' 1 2 3\n";
    let run =
        f.b.start_code(&target, CodeLanguage::Bash, bash, &nc())
            .unwrap();
    let (output, last) = run_to_end(&f, &run);
    assert_eq!(last.exit_code, Some(0));
    assert_eq!(output, "-\nééé", "no CPG_ variables reach it");

    // What started it is in the CLI's history (the code base64-encoded), its output there only
    // as far as a poll printed it.
    assert!(f.history("box").contains("/code/"));

    f.b.stop_session(&target, StopOptions::default(), &nc())
        .unwrap();
    assert!(
        f.b.poll_code(&run, 0, &nc())
            .unwrap_err()
            .is(ErrorKind::SessionGone)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_poll_reads_a_short_part_and_skips_what_it_cannot_catch_up_with() {
    use colab_playground_core::backend::CodeLanguage;
    use colab_playground_core::vm::CODE_BACKLOG;
    let f = fixture();
    f.adopt_alice();
    f.provision("box", Accelerator::None);
    let target = listed_ref(&f, "box");
    let code =
        "import sys\nsys.stdout.write(''.join('line %06d é\\n' % i for i in range(20000)))\n";
    let run =
        f.b.start_code(&target, CodeLanguage::Python, code, &nc())
            .unwrap();
    let (output, last) = run_to_end(&f, &run);
    assert_eq!(last.exit_code, Some(0));
    let whole = 20000 * "line 000000 é\n".len() as u64;
    assert_eq!(last.size, whole);
    assert!(
        output.len() as u64 <= CODE_BACKLOG,
        "{} bytes read",
        output.len()
    );
    assert!(output.starts_with("line ") && output.ends_with("line 019999 é\n"));
    assert!(
        output
            .lines()
            .all(|line| line.len() == "line 000000 é".len())
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_poll_keeps_whole_characters_in_a_line_longer_than_it_reads() {
    use colab_playground_core::backend::CodeLanguage;
    use colab_playground_core::vm::CODE_BACKLOG;
    let f = fixture();
    f.adopt_alice();
    f.provision("box", Accelerator::None);
    let target = listed_ref(&f, "box");
    // Read once the code has ended, which reads differently from code that still runs.
    let run_ended = |code: &str| {
        let run =
            f.b.start_code(&target, CodeLanguage::Python, code, &nc())
                .unwrap();
        let exit = f
            .state
            .join("vm")
            .join(&target.endpoint)
            .join("code")
            .join(&run.id)
            .join("exit");
        let end = Instant::now() + Duration::from_secs(30);
        while !exit.exists() {
            assert!(Instant::now() < end, "it never ended");
            std::thread::sleep(Duration::from_millis(50));
        }
        run_to_end(&f, &run)
    };

    // One line of two-byte characters after one byte: a read of an even length ends inside one.
    let (output, last) = run_ended("import sys\nsys.stdout.write('a' + 'é' * 20000)\n");
    assert_eq!(last.exit_code, Some(0));
    assert!(
        output == format!("a{}", "é".repeat(20000)),
        "read in parts, whole: {} bytes, {} replaced",
        output.len(),
        output.matches('\u{fffd}').count()
    );

    // More of three-byte characters than a poll keeps up with: where the part it skips ends,
    // and where each read ends, is inside one.
    let (output, last) = run_ended("import sys\nsys.stdout.write('€' * 30000)\n");
    assert_eq!(last.size, 90_000);
    assert!(!output.is_empty() && output.len() as u64 <= CODE_BACKLOG);
    assert!(
        output.chars().all(|c| c == '€'),
        "{:?}",
        output.chars().take(4).collect::<String>()
    );
}

#[cfg(target_os = "linux")]
#[test]
fn stopping_code_ends_what_it_started_too() {
    use colab_playground_core::backend::CodeLanguage;
    let f = fixture();
    f.adopt_alice();
    f.provision("box", Accelerator::None);
    let target = listed_ref(&f, "box");
    // A child that ignores SIGTERM, so only the SIGKILL that follows ends it.
    let code = "python3 -c 'import signal, time; signal.signal(signal.SIGTERM, signal.SIG_IGN); \
                print(\"ready\", flush=True); time.sleep(300)' &\necho \"$!\"\nwait\n";
    let run =
        f.b.start_code(&target, CodeLanguage::Bash, code, &nc())
            .unwrap();
    let (mut output, mut offset) = (String::new(), 0);
    let end = Instant::now() + Duration::from_secs(30);
    while !output.contains("ready") {
        assert!(Instant::now() < end, "{output}");
        let poll = f.b.poll_code(&run, offset, &nc()).unwrap();
        assert!(poll.running);
        output.push_str(&poll.output);
        offset = poll.offset;
        std::thread::sleep(Duration::from_millis(100));
    }
    let child: u32 = output.lines().next().unwrap().parse().unwrap();
    assert!(process_runs(child));

    assert!(f.b.stop_code(&run, &nc()).unwrap(), "it was running");
    assert!(
        !process_runs(child),
        "the child that ignored SIGTERM is gone"
    );
    let poll = f.b.poll_code(&run, offset, &nc()).unwrap();
    assert!(!poll.running);
    assert_eq!(poll.exit_code, None, "ended by a signal, not on its own");
    assert!(
        !f.b.stop_code(&run, &nc()).unwrap(),
        "nothing is left to stop"
    );

    // A folder that is gone leaves nothing to read.
    std::fs::remove_dir_all(
        f.state
            .join("vm")
            .join(&target.endpoint)
            .join("code")
            .join(&run.id),
    )
    .unwrap();
    assert!(
        f.b.poll_code(&run, 0, &nc())
            .unwrap_err()
            .is(ErrorKind::CodeFailed)
    );
}

#[test]
fn refresh_usage_skips_assignments_for_accounts_without_live_sessions() {
    let f = fixture();
    let alice = f.adopt_alice();
    let bob = f.add_bob();
    let assignment_calls = |state: &Path| -> Vec<Vec<String>> {
        std::fs::read_to_string(state.join("helper_calls.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|c| c["op"] == "assignments")
            .map(|c| serde_json::from_value(c["args"].clone()).unwrap())
            .collect()
    };

    let before = assignment_calls(&f.state).len();
    let views = f.b.refresh_usage(&[], &nc()).unwrap();
    assert_eq!(views.len(), 2);
    assert!(views.iter().all(|v| v.ownership_verified));
    assert_eq!(
        assignment_calls(&f.state).len(),
        before,
        "no live sessions means no assignments lookup"
    );

    // Provision a session on the active account (bob); alice still has none.
    f.provision("sess-bob", Accelerator::T4);
    let before = assignment_calls(&f.state).len();
    let views = f.b.refresh_usage(&[], &nc()).unwrap();
    assert!(views.iter().all(|v| v.ownership_verified));
    let new_calls = &assignment_calls(&f.state)[before..];
    assert_eq!(new_calls.len(), 1);
    assert_eq!(new_calls[0], vec![bob.id.as_str().to_owned()]);
    assert!(!new_calls[0].iter().any(|a| a == alice.id.as_str()));
}

#[test]
fn plugin_run_polls_immediately_then_backs_off_to_run_poll_interval() {
    use colab_playground_core::clock::Clock;

    let mut f = fixture();
    let clock = Arc::new(ManualClock::fixed());
    f.cfg.clock = clock.clone();
    f.cfg.run_poll_interval = Duration::from_secs(10);
    f.b = RealBackend::new(f.cfg.clone()).unwrap();
    f.adopt_alice();

    // 5-stage run (6 polls): waits 0 + 250ms + 500ms + 1s + 2s + 4s = 7.75s (vs 53s fixed).
    let t0 = clock.now();
    let out = llama_run(&f, None);
    assert_eq!(
        clock.now().duration_since(t0).unwrap(),
        Duration::from_millis(7_750)
    );

    // Reattaching to a finished run polls immediately with no initial sleep.
    let runtime = restart_and_find(&mut f, &out.session);
    let t1 = clock.now();
    let (tx, _rx) = channel();
    let again = f.b.reattach_run(&runtime.id, tx, &nc()).unwrap();
    assert_eq!(again.status.state, RunState::Ready);
    assert_eq!(clock.now().duration_since(t1).unwrap(), Duration::ZERO);
}

#[test]
fn persistent_helper_reuses_worker_recovers_after_crash_and_preserves_parallel_order() {
    let f = fixture();
    let tc = f.cfg.toolchain.as_ref().unwrap();
    let helper = Helper::new(
        f.cfg.host.clone(),
        tc.helper_python.clone(),
        f.cfg.base_env.clone(),
    );

    // Seed three accounts in the fake keyring and server so multi-account ops exercise the
    // parallel path and a missing fourth account exercises per-account error isolation.
    let alice = AccountId::new("alice").unwrap();
    let bob = AccountId::new("bob").unwrap();
    let missing = AccountId::new("missing").unwrap();
    {
        let kr_path = f.state.join("keyring.json");
        let mut kr: serde_json::Map<String, Value> =
            serde_json::from_str(&std::fs::read_to_string(&kr_path).unwrap()).unwrap();
        kr.insert(
            "colab-playground\u{0}account:alice".into(),
            json!(token("alice")),
        );
        kr.insert(
            "colab-playground\u{0}account:bob".into(),
            json!(token("bob")),
        );
        std::fs::write(&kr_path, Value::Object(kr).to_string()).unwrap();
    }

    // Multiple ops on the same Helper reuse the persistent worker (including stdin secrets).
    let status = helper.status(&[alice.clone(), bob.clone()], &nc()).unwrap();
    assert_eq!(status.matches.as_ref(), Some(&alice));

    helper
        .secret_set("hf_token", "hf_secret_value_1234", &nc())
        .unwrap();
    assert_eq!(
        helper.secret_get("hf_token", &nc()).unwrap().as_deref(),
        Some("hf_secret_value_1234")
    );

    // Parallel usage_many and assignments preserve input order and per-account errors.
    let order = vec![bob.clone(), missing.clone(), alice.clone()];
    let usage = helper.usage_many(&order, &nc()).unwrap();
    let usage_ids: Vec<&AccountId> = usage.iter().map(|(id, _)| id).collect();
    assert_eq!(usage_ids, vec![&bob, &missing, &alice]);
    assert!(usage[0].1.is_ok());
    assert!(
        usage[1]
            .1
            .as_ref()
            .unwrap_err()
            .is(ErrorKind::AccountNotFound)
    );
    assert!(usage[2].1.is_ok());

    let listed = helper.assignments(&order, &nc()).unwrap();
    let listed_ids: Vec<&AccountId> = listed.iter().map(|(id, _)| id).collect();
    assert_eq!(listed_ids, vec![&bob, &missing, &alice]);
    assert!(listed[0].1.is_ok());
    assert!(
        listed[1]
            .1
            .as_ref()
            .unwrap_err()
            .is(ErrorKind::AccountNotFound)
    );
    assert!(listed[2].1.is_ok());

    // Duplicate account IDs preserve input length/order without racing on one credential.
    let dup_usage = helper
        .usage_many(&[alice.clone(), alice.clone()], &nc())
        .unwrap();
    assert_eq!(dup_usage.len(), 2);
    assert_eq!(dup_usage[0].0, alice);
    assert_eq!(dup_usage[1].0, alice);
    assert!(dup_usage[0].1.is_ok());
    assert!(dup_usage[1].1.is_ok());
    let dup_listed = helper
        .assignments(&[alice.clone(), alice.clone()], &nc())
        .unwrap();
    assert_eq!(dup_listed.len(), 2);
    assert!(dup_listed[0].1.is_ok());
    assert!(dup_listed[1].1.is_ok());

    // All seven operations above must have reused the same persistent worker process.
    let pids_before_crash = f.helper_call_pids();
    assert_eq!(pids_before_crash.len(), 7);
    let initial_pid = pids_before_crash[0].1;
    assert!(
        pids_before_crash.iter().all(|(_, pid)| *pid == initial_pid),
        "expected persistent helper reuse (one PID), got {pids_before_crash:?}"
    );

    // Crashing the worker via `helper_fails` surfaces the error and respawns cleanly next call.
    f.knob("helper_fails", json!(["status"]));
    let err = helper
        .status(std::slice::from_ref(&alice), &nc())
        .unwrap_err();
    assert!(err.is(ErrorKind::Other));

    f.knob("helper_fails", json!([]));
    let recovered = helper.status(&[alice.clone(), bob.clone()], &nc()).unwrap();
    assert_eq!(recovered.matches.as_ref(), Some(&alice));
    let post_crash_pid = f.helper_call_pids().last().unwrap().1;
    assert_ne!(
        post_crash_pid, initial_pid,
        "expected a fresh worker PID after crash"
    );

    // Keyring failures drop the worker so subsequent retries re-discover backends cleanly.
    f.knob("keyring_locked", json!(true));
    assert!(
        helper
            .status(std::slice::from_ref(&alice), &nc())
            .unwrap_err()
            .is(ErrorKind::KeyringUnavailable)
    );
    f.knob("keyring_locked", json!(false));
    assert_eq!(
        helper
            .status(std::slice::from_ref(&alice), &nc())
            .unwrap()
            .matches,
        Some(alice.clone())
    );
    let post_keyring_pid = f.helper_call_pids().last().unwrap().1;
    assert_ne!(
        post_keyring_pid, post_crash_pid,
        "expected a fresh worker PID after KeyringUnavailable"
    );

    // Cancellation before a call returns Cancelled without breaking subsequent calls.
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(
        helper
            .status(std::slice::from_ref(&alice), &cancelled)
            .unwrap_err()
            .is(ErrorKind::Cancelled)
    );
    assert_eq!(
        helper
            .status(std::slice::from_ref(&alice), &nc())
            .unwrap()
            .matches,
        Some(alice)
    );
    assert_eq!(
        f.helper_call_pids().last().unwrap().1,
        post_keyring_pid,
        "pre-cancelled call should not discard the live worker"
    );
}

#[test]
fn drive_propagation_failure_on_cli_0_8_1_does_not_mark_connected_and_retries_on_legacy_too() {
    // 0.8.1 sends an empty colab_reply even after reporting a propagation failure;
    // the wrapper must still answer the kernel with an error, avoid recording Drive
    // as connected, and ask the user again.
    let f = fixture();
    f.adopt_alice();
    f.install_drive_plugin();
    f.provision("drv081", Accelerator::None);
    let mut saw_unrecorded_after_miss = false;
    let (result, events) =
        run_answering(&f, f.drive_run(true, Some("drv081")), &nc(), |n, a, s| {
            if n == 2 {
                saw_unrecorded_after_miss = !f.drive_on_record("drv081");
                f.knob("drive_consent", json!(true));
            }
            f.b.confirm_drive_access(a, s).unwrap();
        });
    let out = result.unwrap();
    assert!(
        saw_unrecorded_after_miss,
        "propagation failure must not mark drive_connected_at on the ledger"
    );
    assert!(
        drive_steps(&events).contains(&DriveStep::Missed),
        "expected Missed step on 0.8.1 propagation failure, got {:?}",
        drive_steps(&events)
    );
    assert_eq!(f.drive_answers(&out.session), json!(["error", "ok"]));

    // 0.8.0 left the kernel unanswered on propagation failure; keep supporting it.
    let f_legacy = fixture();
    f_legacy.adopt_alice();
    f_legacy.install_drive_plugin();
    f_legacy.knob("drive_legacy_no_reply", json!(true));
    let (result, events) = run_answering(
        &f_legacy,
        f_legacy.drive_run(true, None),
        &nc(),
        |n, a, s| {
            if n == 2 {
                f_legacy.knob("drive_consent", json!(true));
            }
            f_legacy.b.confirm_drive_access(a, s).unwrap();
        },
    );
    let out = result.unwrap();
    assert!(drive_steps(&events).contains(&DriveStep::Missed));
    assert_eq!(f_legacy.drive_answers(&out.session), json!(["error", "ok"]));
}

#[test]
fn stop_and_reap_endpoint_treat_cli_0_8_1_missing_session_stderr_exit_1_as_not_found() {
    let f = fixture();
    let alice = f.adopt_alice();
    let tc = f.cfg.toolchain.clone().unwrap();
    let cli = Cli::new(Host::Local, tc.colab, f.cfg.base_env.clone());
    let state = HostPath::new(f.state_file(&alice.id).to_string_lossy().into_owned());

    assert_eq!(
        cli.stop(&state, "no-such-session", &nc()).unwrap(),
        StopOutcome::NotFound
    );
    let scratch = HostPath::new(f.root.join("hostdata").to_string_lossy().into_owned());
    assert!(
        !cli.reap_endpoint(&scratch, "m-s-already-gone", &nc())
            .unwrap()
    );
}

#[test]
fn exec_and_exec_json_keep_remote_python_exceptions_distinct_from_cli_failures_on_0_8_1() {
    let f = fixture();
    let alice = f.adopt_alice();
    f.provision("ex081", Accelerator::None);
    let tc = f.cfg.toolchain.clone().unwrap();
    let cli = Cli::new(Host::Local, tc.colab, f.cfg.base_env.clone());
    let state = HostPath::new(f.state_file(&alice.id).to_string_lossy().into_owned());

    // Remote Python exception (exits 1 in 0.8.1): `Cli::exec` returns Ok with stderr
    // intact, and `Cli::exec_json` classifies missing result as Parse (not Other).
    let out = cli
        .exec(&state, "ex081", &[], "def broken(:\n", 30, &nc())
        .expect("remote Python exception should return Ok from Cli::exec");
    assert!(out.result.is_none());
    assert!(out.stderr.contains("SyntaxError"), "stderr={}", out.stderr);

    let err = cli
        .exec_json(&state, "ex081", &[], "def broken(:\n", 30, &nc())
        .unwrap_err();
    assert!(
        err.is(ErrorKind::Parse),
        "expected Parse for remote Python exception, got {err:?}"
    );

    // Genuine CLI-level failures still return Err with their specific ErrorKind.
    let gone = cli
        .exec(&state, "no-such-session", &[], "print(1)\n", 30, &nc())
        .unwrap_err();
    assert!(
        gone.is(ErrorKind::SessionGone),
        "expected SessionGone, got {gone:?}"
    );
}
