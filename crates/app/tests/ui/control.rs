//! What `colab-playground ctl` is told, and what it does, answered from the app's state as the
//! window shows it. The transport is tested in `control::owner`; only the update test here takes
//! a lock and listens, in a folder of its own.
//!
//! A headless backend call runs to its end at the next settle, so an operation is seen running
//! by asking before settling.

use std::time::Duration;

use colab_playground::{
    control::{
        self, CancelArgs, Claim, CloseForwardArgs, Code, Command, ExtendArgs, ForwardArgs,
        OperationArgs, Owner, RefreshArgs, Response, SetAutoStopArgs, StartArgs, StopArgs,
        SwitchAccountArgs,
    },
    i18n::{self, keys},
    route::Route,
    state::{Overlay, POLL_CHECK, ProvisionPhase},
    ui::{
        overlays::UPDATE_CONFIRM,
        pages::{
            UPDATE_NOTICE_INSTALL,
            sessions::{
                NEW_SESSION_SELECTOR, PROVISIONING_SELECTOR, extend_selector, runtime_selector,
                start_selector,
            },
            settings::{CONTROL_CHANGES_SELECTOR, CONTROL_SELECTOR},
        },
    },
};
use colab_playground_core::{
    CancelToken,
    backend::{Backend, BackendKind as Flavor, RuntimeRef},
    guard::USAGE_STALE_AFTER,
    mock::{MockFailures, MockRuntime, MockScenario},
    sessions::Accelerator,
};
use gpui::TestAppContext;
use serde_json::Value;
use tempfile::TempDir;

use crate::support::{ConfigDir, Launch, Options, TestApp, on_sessions};

pub(crate) const ALLOWED: &str = r#"{ "allow_cli_control": true }"#;
pub(crate) const CHANGES_ALLOWED: &str =
    r#"{ "allow_cli_control": true, "allow_cli_changes": true }"#;
/// The demo's active account already has two named runtimes, the default limit.
const CHANGES_ALLOWED_ROOMY: &str = r#"{
    "allow_cli_control": true,
    "allow_cli_changes": true,
    "defaults": { "max_concurrent_sessions": 5 }
}"#;

fn allowed(scenario: MockScenario) -> Options {
    Options {
        config: ConfigDir::TempWith(ALLOWED.into()),
        ..Options::scenario(scenario)
    }
}

fn changes_allowed(settings: &str, scenario: MockScenario) -> Options {
    Options {
        config: ConfigDir::TempWith(settings.into()),
        ..Options::scenario(scenario)
    }
}

pub(crate) fn ask(app: &mut TestApp<'_>, command: Command) -> Response {
    let state = app.state.clone();
    app.cx.update(|_, cx| control::answer(command, &state, cx))
}

pub(crate) fn data(response: Response) -> Value {
    assert!(response.ok, "{response:?}");
    assert_eq!(response.backend, Some(Flavor::Mock));
    response.data.expect("data")
}

pub(crate) fn refusal(response: Response) -> Code {
    assert!(!response.ok, "{response:?}");
    assert_eq!(response.backend, Some(Flavor::Mock));
    assert!(
        response.data.is_none(),
        "nothing is done or told: {response:?}"
    );
    let failure = response.error.expect("why");
    assert!(
        failure
            .message
            .as_deref()
            .is_some_and(|text| !text.is_empty()),
        "{:?} says why",
        failure.code
    );
    failure.code
}

fn start(accelerator: Option<Accelerator>, name: Option<&str>, yes: bool) -> Command {
    Command::Start(StartArgs {
        accelerator,
        name: name.map(str::to_owned),
        yes,
    })
}

fn stop(runtime: &str, account: Option<&str>, yes: bool) -> Command {
    Command::Stop(StopArgs {
        runtime: runtime.into(),
        account: account.map(str::to_owned),
        yes,
    })
}

pub(crate) fn operation(id: &str) -> Command {
    Command::Operation(OperationArgs { id: id.into() })
}

pub(crate) fn cancel(id: &str, yes: bool) -> Command {
    Command::Cancel(CancelArgs { id: id.into(), yes })
}

/// The operation in an answer, and its id.
pub(crate) fn followed(response: Response) -> (Value, String) {
    let operation = data(response)["operation"].clone();
    let id = operation["id"].as_str().expect("an id").to_owned();
    (operation, id)
}

fn listed(app: &mut TestApp<'_>) -> Vec<Value> {
    data(ask(app, Command::Sessions))["runtimes"]
        .as_array()
        .expect("listed")
        .clone()
}

fn listed_names(app: &mut TestApp<'_>) -> Vec<String> {
    listed(app)
        .iter()
        .map(|runtime| runtime["label"].as_str().expect("a label").to_owned())
        .collect()
}

pub(crate) fn toast_text(app: &mut TestApp<'_>, key: &str, name: &str) -> gpui::SharedString {
    app.cx
        .update(|_, cx| i18n::tr_args(cx, key, &[("name", name)]))
}

#[gpui::test]
fn control_is_off_until_the_user_turns_it_on(cx: &mut TestAppContext) {
    let mut app = TestApp::new(cx);
    for command in Command::READ {
        let refused = ask(&mut app, command.clone());
        assert!(!refused.ok);
        assert_eq!(refused.code(), Some(Code::ControlOff), "{command:?}");
        assert_eq!(refused.backend, Some(Flavor::Mock));
        assert!(refused.data.is_none(), "nothing is read while it is off");
    }
    let message = ask(&mut app, Command::Status)
        .error
        .and_then(|failure| failure.message)
        .expect("says where to turn it on");
    for key in [
        keys::SETTINGS_CONTROL_SECTION_TITLE,
        keys::SETTINGS_CONTROL_TITLE,
    ] {
        let label = app.text(key);
        assert!(message.contains(label.as_ref()), "{message} names {label}");
    }
    assert!(
        ask(&mut app, Command::Activate).ok,
        "a second launch brings the window forward either way"
    );

    app.click(Route::Settings.nav_selector());
    app.click(CONTROL_SELECTOR);
    assert!(app.read(|state, _| state.allows_cli_control()));
    assert_eq!(
        app.saved_settings()
            .map(|settings| settings.allow_cli_control),
        Some(true)
    );
    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["version"], env!("CARGO_PKG_VERSION"));

    app.click(CONTROL_SELECTOR);
    assert_eq!(
        ask(&mut app, Command::Sessions).code(),
        Some(Code::ControlOff),
        "turning it off takes effect at once"
    );
}

#[gpui::test]
fn the_answers_carry_what_the_window_shows(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, allowed(MockScenario::demo()));

    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["environment"]["state"], "ready");
    assert_eq!(status["environment"]["cli_installed"], true);
    assert_eq!(status["accounts"]["state"], "ready");
    assert_eq!(status["accounts"]["saved"], 2);
    assert_eq!(status["accounts"]["active"]["email"], "ada@example.com");
    assert_eq!(status["runtimes"]["running"], 4);
    assert_eq!(status["usage"]["known_accounts"], 2);
    assert!(status["now"].is_u64());
    assert_eq!(status["activity"], serde_json::json!([]));

    let accounts = data(ask(&mut app, Command::Accounts));
    assert_eq!(accounts["state"], "ready");
    let emails: Vec<&str> = accounts["accounts"]
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|account| account["email"].as_str())
        .collect();
    assert_eq!(emails, ["ada@example.com", "lin@example.com"]);
    assert!(accounts["active"].is_string());

    let sessions = data(ask(&mut app, Command::Sessions));
    assert_eq!(sessions["state"], "ready");
    let runtimes = sessions["runtimes"].as_array().expect("a list");
    assert_eq!(runtimes.len(), 4);
    let a100 = runtimes
        .iter()
        .find(|runtime| runtime["label"] == "a100-7f3a")
        .expect("the A100 session");
    assert_eq!(a100["accelerator"], "A100");
    assert_eq!(a100["managed"], true);
    assert_eq!(a100["id"]["name"], "a100-7f3a");
    for field in [
        "hardware",
        "region",
        "estimated_rate_cu_per_hour",
        "estimated_spend_cu",
        "auto_stop_at",
        "auto_stop_on_runtime_at",
        "tunnels",
        "warnings",
        "stopping",
    ] {
        assert!(a100.get(field).is_some(), "{field} is in {a100}");
    }
    assert_eq!(a100.get("drive_connected_at"), Some(&Value::Null));
    let unmanaged = runtimes
        .iter()
        .find(|runtime| runtime["managed"] == false)
        .expect("the runtime opened in the browser");
    // Present and null, not left out: indexing alone reads a missing member as null too.
    assert_eq!(unmanaged["id"].get("name"), Some(&Value::Null));
    assert_eq!(sessions["unlisted_accounts"], serde_json::json!([]));

    let usage = data(ask(&mut app, Command::Usage));
    assert_eq!(usage["state"], "ready");
    assert_eq!(usage["total"]["known_accounts"], 2);
    assert_eq!(usage["total"]["unknown_accounts"], 0);
    assert!(usage["total"]["balance_cu"].is_f64());
    let accounts = usage["accounts"].as_array().expect("a list");
    assert_eq!(accounts.len(), 2);
    assert!(
        accounts
            .iter()
            .all(|account| account["snapshot"]["balance_cu"].is_f64())
    );
    assert_eq!(accounts[0]["stale"], false);
}

#[gpui::test]
fn a_runtime_started_with_the_cli_is_shown_by_its_name_there(cx: &mut TestAppContext) {
    let mut app = TestApp::with(
        cx,
        changes_allowed(CHANGES_ALLOWED, MockScenario::outside()),
    );
    on_sessions(&mut app);
    assert!(app.shown(&runtime_selector("finetune")));
    assert!(app.shown(&runtime_selector("L4")), "no name in the browser");

    let answer = data(ask(&mut app, Command::Sessions));
    let now = answer["now"].as_u64().expect("the app's clock");
    let runtimes = answer["runtimes"].as_array().expect("a list");
    let cli = runtimes
        .iter()
        .find(|runtime| runtime["label"] == "finetune")
        .expect("the runtime started with the CLI");
    assert_eq!(cli["managed"], false);
    assert_eq!(cli["id"].get("name"), Some(&Value::Null));
    let started = cli["started_at"]
        .as_u64()
        .expect("when the CLI had it ready");
    assert!(now - started >= 600, "{now} - {started}");
    let browser = runtimes
        .iter()
        .find(|runtime| runtime["label"] == "L4")
        .expect("the runtime opened in the browser");
    assert_eq!(
        browser.get("started_at"),
        Some(&Value::Null),
        "nothing tells when Colab assigned it"
    );
    // A command takes the name the window shows, as it takes a session name.
    let preview = data(ask(&mut app, stop("finetune", None, false)));
    assert_eq!(
        preview["preview"]["runtime"]["id"]["endpoint"],
        cli["id"]["endpoint"]
    );
}

#[gpui::test]
fn a_name_a_session_and_a_runtime_started_with_the_cli_share_names_neither(
    cx: &mut TestAppContext,
) {
    let mut scenario = MockScenario::outside();
    scenario.runtimes.push(MockRuntime {
        account: 0,
        name: Some("finetune".into()),
        cli_name: None,
        accelerator: Accelerator::A100,
        managed: true,
        run: None,
    });
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, scenario));
    on_sessions(&mut app);
    assert_eq!(
        refusal(ask(&mut app, stop("finetune", None, false))),
        Code::AmbiguousRuntime,
        "never a guess between the two runtimes the window shows as finetune"
    );
    let cli = listed(&mut app)
        .into_iter()
        .find(|runtime| runtime["label"] == "finetune" && runtime["managed"] == false)
        .expect("the runtime started with the CLI");
    let endpoint = cli["id"]["endpoint"].as_str().expect("an endpoint");
    let preview = data(ask(&mut app, stop(endpoint, None, false)));
    assert_eq!(preview["preview"]["runtime"]["managed"], false);
}

#[gpui::test]
fn unknown_is_never_reported_as_empty_or_zero(cx: &mut TestAppContext) {
    // Just launched: nothing has loaded yet.
    let launch = Launch::new(cx, allowed(MockScenario::demo()));
    let answer = |cx: &mut TestAppContext, command| {
        let state = launch.state.clone();
        cx.update(|cx| control::answer(command, &state, cx))
    };
    let sessions = data(answer(cx, Command::Sessions));
    assert!(
        matches!(sessions["state"].as_str(), Some("not_loaded" | "loading")),
        "{sessions}"
    );
    assert!(sessions.get("runtimes").is_none(), "not an empty list");
    let usage = data(answer(cx, Command::Usage));
    assert!(
        usage.get("total").is_none(),
        "no total over unknown accounts"
    );
    let status = data(answer(cx, Command::Status));
    assert!(status["usage"].get("balance_cu").is_none());
    assert!(status["runtimes"].get("running").is_none());
}

#[gpui::test]
fn a_failed_listing_says_so_with_the_error(cx: &mut TestAppContext) {
    let options = Options {
        failures: MockFailures {
            runtimes_listing_fails: true,
            usage_fetch_fails: true,
            ..MockFailures::default()
        },
        ..allowed(MockScenario::demo())
    };
    let mut app = TestApp::with(cx, options);
    let sessions = data(ask(&mut app, Command::Sessions));
    assert_eq!(sessions["state"], "failed", "{sessions}");
    assert_eq!(sessions["error"]["kind"], "http", "{sessions}");
    assert!(sessions.get("runtimes").is_none());
    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["runtimes"]["state"], "failed");
    assert!(status["runtimes"].get("running").is_none());

    let usage = data(ask(&mut app, Command::Usage));
    assert_eq!(usage["state"], "ready", "the accounts are known");
    assert_eq!(usage["total"]["known_accounts"], 0);
    assert_eq!(
        usage["total"].get("balance_cu"),
        Some(&Value::Null),
        "{usage}"
    );
    for account in usage["accounts"].as_array().expect("a list") {
        assert_eq!(account.get("snapshot"), Some(&Value::Null), "{account}");
        assert_eq!(account.get("stale"), Some(&Value::Null), "{account}");
    }
}

#[gpui::test]
fn an_account_that_could_not_be_listed_is_named_not_left_out(cx: &mut TestAppContext) {
    let options = Options {
        failures: MockFailures {
            unlisted_accounts: vec!["lin@example.com".into()],
            ..MockFailures::default()
        },
        ..allowed(MockScenario::demo())
    };
    let mut app = TestApp::with(cx, options);
    let sessions = data(ask(&mut app, Command::Sessions));
    assert_eq!(sessions["state"], "ready");
    let unlisted = sessions["unlisted_accounts"].as_array().expect("a list");
    assert_eq!(unlisted.len(), 1);
    assert_eq!(unlisted[0]["email"], "lin@example.com");
    assert!(unlisted[0]["error"]["kind"].is_string());
    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["runtimes"]["running"], 3);
    assert_eq!(status["runtimes"]["unlisted_accounts"], 1);
}

#[gpui::test]
fn values_the_window_marks_stale_are_marked_stale(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, allowed(MockScenario::demo()));
    let usage = data(ask(&mut app, Command::Usage));
    assert_eq!(usage["total"]["stale"], false);

    app.set_failures(MockFailures {
        usage_fetch_fails: true,
        ..MockFailures::default()
    });
    app.advance(USAGE_STALE_AFTER + POLL_CHECK);
    let usage = data(ask(&mut app, Command::Usage));
    assert_eq!(usage["total"]["stale"], true, "{usage}");
    for account in usage["accounts"].as_array().expect("a list") {
        assert_eq!(account["stale"], true, "{account}");
        assert!(
            account["snapshot"]["balance_cu"].is_f64(),
            "the last known values stay"
        );
    }
    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["usage"]["stale"], true);
}

/// Owns a fresh folder and serves requests from `app`, as `main` and `app::run` do.
fn serving(app: &mut TestApp<'_>) -> (TempDir, Owner) {
    let dir = tempfile::tempdir().expect("a temp dir");
    let Claim::Owner(mut owner) =
        control::claim_within(dir.path(), Flavor::Mock, Duration::from_millis(300))
    else {
        panic!("a fresh folder has no owner");
    };
    let service = owner.listen().expect("listens");
    let state = app.state.clone();
    app.cx.update(|_, cx| control::serve(service, state, cx));
    (dir, owner)
}

fn about_to_update(cx: &mut TestAppContext, relaunch_fails: bool) -> TestApp<'_> {
    let options = Options {
        failures: MockFailures {
            update_available: true,
            update_relaunch: true,
            update_relaunch_fails: relaunch_fails,
            ..MockFailures::default()
        },
        ..Options::default()
    };
    let mut app = TestApp::with(cx, options);
    app.advance(POLL_CHECK);
    app.click(UPDATE_NOTICE_INSTALL);
    app
}

#[gpui::test]
fn a_restart_into_an_update_tells_a_second_launch_to_wait(cx: &mut TestAppContext) {
    let mut app = about_to_update(cx, false);
    let _owner = serving(&mut app);
    assert!(ask(&mut app, Command::Activate).ok);
    app.click(UPDATE_CONFIRM);
    assert_eq!(app.mock.update_relaunches(), 1);
    assert_eq!(
        ask(&mut app, Command::Activate).code(),
        Some(Code::Quitting),
        "the new version waits for the lock instead of bringing this window forward"
    );
}

#[gpui::test]
fn a_restart_that_failed_shows_the_window_again(cx: &mut TestAppContext) {
    let mut app = about_to_update(cx, true);
    let _owner = serving(&mut app);
    app.click(UPDATE_CONFIRM);
    assert_eq!(app.mock.update_relaunches(), 1);
    assert!(
        ask(&mut app, Command::Activate).ok,
        "this copy stays, so a second launch brings it forward"
    );
}

#[gpui::test]
fn a_copy_that_only_allowed_reading_changes_nothing(cx: &mut TestAppContext) {
    // As a settings file from before changes could be allowed.
    let mut app = TestApp::with(cx, allowed(MockScenario::demo()));
    for command in [
        start(None, None, false),
        start(Some(Accelerator::T4), None, true),
        stop("a100-7f3a", None, false),
        stop("a100-7f3a", None, true),
        extend("a100-7f3a", None, false),
        extend("a100-7f3a", None, true),
        forward("a100-7f3a", None, None, false),
        forward("a100-7f3a", None, None, true),
        close_forward(8000, false),
        close_forward(8000, true),
        cancel("anything", true),
    ] {
        let response = ask(&mut app, command.clone());
        let message = response
            .error
            .as_ref()
            .and_then(|failure| failure.message.clone())
            .unwrap_or_default();
        assert_eq!(refusal(response), Code::ChangesOff, "{command:?}");
        let setting = app.text(keys::SETTINGS_CONTROL_CHANGES_TITLE);
        assert!(
            message.contains(setting.as_ref()),
            "{message} names {setting}"
        );
    }
    assert!(!app.read(|state, _| state.is_provisioning()));
    app.settle();
    assert_eq!(listed(&mut app).len(), 4, "nothing was stopped");
    assert!(
        app.read(|state, _| state.tunnels().next().is_none()),
        "nothing was forwarded"
    );
    assert!(ask(&mut app, Command::Sessions).ok, "reading still works");
    assert_eq!(
        refusal(ask(&mut app, operation("anything"))),
        Code::UnknownOperation,
        "following an operation only reads"
    );
}

#[gpui::test]
fn changes_are_a_second_step_in_settings(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, Options::scenario(MockScenario::single()));
    app.click(Route::Settings.nav_selector());
    app.click(CONTROL_CHANGES_SELECTOR);
    assert!(
        !app.read(|state, _| state.allows_cli_changes()),
        "off while control from the command line is"
    );

    app.click(CONTROL_SELECTOR);
    assert_eq!(
        refusal(ask(&mut app, start(None, None, false))),
        Code::ChangesOff
    );
    app.click(CONTROL_CHANGES_SELECTOR);
    assert!(app.read(|state, _| state.allows_cli_changes()));
    assert_eq!(
        app.saved_settings()
            .map(|settings| (settings.allow_cli_control, settings.allow_cli_changes)),
        Some((true, true))
    );
    assert!(data(ask(&mut app, start(None, None, false)))["preview"].is_object());

    app.click(CONTROL_SELECTOR);
    assert_eq!(
        app.saved_settings()
            .map(|settings| (settings.allow_cli_control, settings.allow_cli_changes)),
        Some((false, false)),
        "turning control off takes changes back"
    );
    app.click(CONTROL_SELECTOR);
    assert_eq!(
        refusal(ask(&mut app, start(None, None, false))),
        Code::ChangesOff,
        "turned on again, it reads only until changes are allowed again too"
    );
}

/// The file can hold this: one copy of the app allowed changes, and another that had loaded
/// before turned control off, which writes that one field.
#[gpui::test]
fn allowing_control_never_brings_back_an_older_yes_to_changes(cx: &mut TestAppContext) {
    let left_over = r#"{ "allow_cli_control": false, "allow_cli_changes": true }"#;
    let mut app = TestApp::with(cx, changes_allowed(left_over, MockScenario::single()));
    assert!(!app.read(|state, _| state.allows_cli_changes()));
    app.click(Route::Settings.nav_selector());
    app.click(CONTROL_SELECTOR);
    assert!(app.read(|state, _| state.allows_cli_control()));
    assert!(!app.read(|state, _| state.allows_cli_changes()));
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::ChangesOff
    );
    assert_eq!(
        app.saved_settings()
            .map(|settings| (settings.allow_cli_control, settings.allow_cli_changes)),
        Some((true, false))
    );
}

#[gpui::test]
fn a_preview_says_what_would_happen_and_changes_nothing(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    let preview = data(ask(&mut app, start(Some(Accelerator::T4), None, false)));
    assert!(preview["now"].is_u64());
    let preview = &preview["preview"];
    assert_eq!(preview["account"]["email"], "ada@example.com");
    assert!(preview["account"]["id"].is_string());
    let name = preview["name"].as_str().expect("a name").to_owned();
    assert!(name.starts_with("t4-"), "{name}");
    assert_eq!(preview["accelerator"], "T4");
    assert!(
        preview["estimated_rate_cu_per_hour"]
            .as_f64()
            .is_some_and(|rate| rate > 0.0)
    );
    assert_eq!(preview["rate_source"], "published");
    assert_eq!(preview["estimated_rates"][0]["vram_gib"], Value::Null);
    assert_eq!(
        preview["estimated_rates"][0]["cu_per_hour"],
        preview["estimated_rate_cu_per_hour"]
    );
    assert_eq!(preview["policy"]["max_runtime"], 7200, "{preview}");
    assert_eq!(preview["attempts"], 3);
    assert_eq!(preview["session_limit"]["limit"], 2);
    assert_eq!(preview["session_limit"]["counted"], serde_json::json!([]));
    assert_eq!(preview["session_limit"]["allows"], true);
    assert_eq!(
        data(ask(&mut app, start(Some(Accelerator::T4), None, false)))["preview"]["name"],
        name.as_str(),
        "the name it would get stays the same until it is used"
    );
    assert_eq!(
        data(ask(&mut app, start(Some(Accelerator::None), None, false)))["preview"]["min_vram_mib"],
        Value::Null
    );
    // Colab picks an A100's card: a figure for each, and the single one is the highest known.
    let a100 = data(ask(&mut app, start(Some(Accelerator::A100), None, false)));
    let a100 = &a100["preview"];
    assert_eq!(
        a100["estimated_rates"],
        serde_json::json!([
            { "vram_gib": 40, "cu_per_hour": 9.59, "source": "published", "measured_at": null },
            { "vram_gib": 80, "cu_per_hour": null, "source": null, "measured_at": null },
        ]),
        "{a100}"
    );
    assert_eq!(a100["estimated_rate_cu_per_hour"], 9.59);
    assert!(!app.read(|state, _| state.is_provisioning()));
    assert!(app.read(|state, _| state.new_session().is_none() && state.overlay().is_none()));
    app.settle();
    assert!(listed(&mut app).is_empty());
    assert!(app.toasts().is_empty());

    // Started under the name the preview showed.
    let (started, _) = followed(ask(&mut app, start(Some(Accelerator::T4), None, true)));
    assert_eq!(started["runtime"]["name"], name.as_str());
}

#[gpui::test]
fn a_stop_preview_names_the_runtime_and_what_ends_with_it(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let preview = data(ask(&mut app, stop("cpu-0b5e", None, false)));
    let preview = &preview["preview"];
    assert_eq!(preview["runtime"]["label"], "cpu-0b5e");
    assert_eq!(preview["runtime"]["account_email"], "lin@example.com");
    assert_eq!(preview["runtime"]["on_active_account"], false);
    assert_eq!(preview["ends"], serde_json::json!(["billing", "files"]));
    let stopping = app.read(|state, _| {
        state.runtimes().ready().is_some_and(|view| {
            view.runtimes
                .iter()
                .any(|runtime| state.is_stopping(&runtime.id))
        })
    });
    assert!(!stopping, "a preview stops nothing");
    app.settle();
    assert!(listed_names(&mut app).contains(&"cpu-0b5e".to_owned()));
}

#[gpui::test]
fn a_start_shows_in_the_window_and_ends_in_a_listed_runtime(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    on_sessions(&mut app);
    let (started, id) = followed(ask(
        &mut app,
        start(Some(Accelerator::T4), Some("train-1"), true),
    ));
    assert_eq!(started["kind"], "start");
    assert_eq!(started["state"], "running");
    assert_eq!(started["cancelling"], false);
    assert_eq!(started["runtime"]["name"], "train-1");
    assert_eq!(started["runtime"]["accelerator"], "T4");
    assert_eq!(started["account"]["email"], "ada@example.com");
    assert!(started["started_at"].is_u64());
    assert_eq!(started["ended_at"], Value::Null);

    // The window's own start: its progress, the quit prompt and the status all know of it.
    assert!(app.read(|state, _| state.is_provisioning()));
    assert!(app.read(|state, _| state.billing().provisioning));
    assert_eq!(
        app.read(|state, _| state
            .starts()
            .iter()
            .map(|start| (start.session.spec.name.clone(), start.session.phase.clone()))
            .collect::<Vec<_>>()),
        [("train-1".to_owned(), ProvisionPhase::Running)]
    );
    assert!(
        app.read(|state, _| state.overlay().is_none() && state.new_session().is_none()),
        "no dialog pops up"
    );
    let status = data(ask(&mut app, Command::Status));
    assert_eq!(status["activity"], serde_json::json!(["starting_runtime"]));
    let starting = toast_text(&mut app, keys::CTL_STARTING_TOAST, "train-1");
    assert!(app.toasts().contains(&starting));
    app.draw_now();
    assert!(
        app.shown(PROVISIONING_SELECTOR),
        "the Sessions page shows it"
    );
    let (running, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(running["state"], "running");

    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(ended["outcome"]["name"], "train-1");
    assert!(ended["ended_at"].is_u64());
    assert!(
        ended["progress"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| event["event"] == "ready")),
        "{ended}"
    );
    assert_eq!(ended["error"], Value::Null);
    let runtime = listed(&mut app)
        .into_iter()
        .find(|runtime| runtime["id"]["name"] == "train-1")
        .expect("listed like any other");
    assert_eq!(runtime["managed"], true);
    assert_eq!(runtime["accelerator"], "T4");
    assert!(!app.read(|state, _| state.is_provisioning()));
}

#[gpui::test]
fn operation_ids_are_told_apart_from_failed_operations(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    let (_, id) = followed(ask(&mut app, start(None, None, true)));
    app.settle();
    let (run, count) = id.rsplit_once('-').expect("a run and a count");
    assert_eq!(run.len(), 8, "{id}");
    let other_run = format!(
        "{}-{count}",
        if run == "00000000" {
            "ffffffff"
        } else {
            "00000000"
        }
    );
    for unknown in ["nope", "", other_run.as_str()] {
        assert_eq!(
            refusal(ask(&mut app, operation(unknown))),
            Code::UnknownOperation
        );
        assert_eq!(
            refusal(ask(&mut app, cancel(unknown, true))),
            Code::UnknownOperation
        );
    }
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::OperationEnded,
        "a start that is done is not cancelled"
    );
}

#[gpui::test]
fn a_start_that_fails_is_a_failed_operation(cx: &mut TestAppContext) {
    let options = Options {
        failures: MockFailures {
            not_entitled: vec![Accelerator::H100],
            ..MockFailures::default()
        },
        ..changes_allowed(CHANGES_ALLOWED, MockScenario::single())
    };
    let mut app = TestApp::with(cx, options);
    let (_, id) = followed(ask(&mut app, start(Some(Accelerator::H100), None, true)));
    app.settle();
    let response = ask(&mut app, operation(&id));
    assert!(response.ok, "the operation is known; it failed");
    let (failed, _) = followed(response);
    assert_eq!(failed["state"], "failed");
    assert_eq!(failed["error"]["kind"], "not_entitled");
    assert!(listed(&mut app).is_empty());
}

#[gpui::test]
fn a_programs_stop_does_not_ask_for_a_star(cx: &mut TestAppContext) {
    // Due to ask: after the user's own stop with nothing left billing, the prompt would open.
    let settings = r#"{ "allow_cli_control": true, "allow_cli_changes": true, "ready_count": 5 }"#;
    let mut app = TestApp::with(cx, changes_allowed(settings, MockScenario::single()));
    let (_, id) = followed(ask(&mut app, start(None, Some("only-one"), true)));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    let (_, id) = followed(ask(&mut app, stop("only-one", None, true)));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    assert!(listed(&mut app).is_empty());
    assert!(app.read(|state, _| state.overlay().is_none()));

    // The same again, stopped in the window: then it asks.
    ask(&mut app, start(None, Some("another"), true));
    app.settle();
    let target = app.read(|state, _| {
        state.runtimes().ready().expect("listed").runtimes[0]
            .id
            .clone()
    });
    app.update(|state, cx| {
        state.request_stop(target, cx);
        state.confirm_stop(cx);
    });
    assert!(matches!(
        app.read(|state, _| state.overlay().cloned()),
        Some(Overlay::Feedback)
    ));
}

#[gpui::test]
fn cancelling_a_start_leaves_no_runtime_behind(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    on_sessions(&mut app);
    let (_, id) = followed(ask(&mut app, start(Some(Accelerator::A100), None, true)));
    let preview = data(ask(&mut app, cancel(&id, false)));
    assert_eq!(preview["preview"]["operation"]["id"], id.as_str());
    let winding_down = |app: &mut TestApp<'_>| {
        app.read(|state, _| {
            state
                .starts()
                .iter()
                .any(|start| state.is_cancelling_start(start.id))
        })
    };
    assert!(!winding_down(&mut app), "a preview cancels nothing");
    let (cancelling, _) = followed(ask(&mut app, cancel(&id, true)));
    assert_eq!(cancelling["state"], "running");
    assert_eq!(cancelling["cancelling"], true);
    assert!(winding_down(&mut app));
    app.draw_now();
    assert!(
        app.shown(PROVISIONING_SELECTOR),
        "the window shows it winding down"
    );

    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert_eq!(ended["error"], Value::Null);
    let left = app.mock.runtimes(&CancelToken::new()).expect("listing");
    assert!(left.runtimes.is_empty(), "nothing billed is left: {left:?}");
    assert!(listed(&mut app).is_empty());
}

#[gpui::test]
fn a_cancel_in_the_window_shows_on_the_operation(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    // Wait 1 is in `create`, before the VM exists; wait 2 is the hardware probe, with a VM
    // allocated: the window's Cancel lands there.
    app.cancel_switch.arm(2);
    let (_, id) = followed(ask(&mut app, start(Some(Accelerator::A100), None, true)));
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert!(
        ended["progress"]
            .as_array()
            .is_some_and(|events| events.iter().any(|event| event["event"] == "releasing")),
        "the runtime it got was given back: {ended}"
    );
    let left = app.mock.runtimes(&CancelToken::new()).expect("listing");
    assert!(left.runtimes.is_empty(), "nothing billed is left: {left:?}");
}

#[gpui::test]
fn stop_reaches_every_runtime_sessions_lists(cx: &mut TestAppContext) {
    let mut app = TestApp::with(
        cx,
        changes_allowed(CHANGES_ALLOWED_ROOMY, MockScenario::demo()),
    );
    // One name on two accounts: the active one gets a runtime with the other's name.
    let (_, id) = followed(ask(
        &mut app,
        start(Some(Accelerator::None), Some("cpu-0b5e"), true),
    ));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    assert_eq!(
        refusal(ask(&mut app, stop("cpu-0b5e", None, true))),
        Code::AmbiguousRuntime,
        "never a guess"
    );
    assert_eq!(
        refusal(ask(&mut app, stop("nothing-here", None, true))),
        Code::NoSuchRuntime
    );
    assert_eq!(
        refusal(ask(
            &mut app,
            stop("a100-7f3a", Some("lin@example.com"), true)
        )),
        Code::NoSuchRuntime,
        "not on that account"
    );

    // On an account that is not the active one, named by its email.
    let (stopping, id) = followed(ask(
        &mut app,
        stop("cpu-0b5e", Some("lin@example.com"), true),
    ));
    assert_eq!(stopping["kind"], "stop");
    assert_eq!(stopping["state"], "running");
    assert_eq!(stopping["account"]["email"], "lin@example.com");
    assert_eq!(stopping["runtime"]["label"], "cpu-0b5e");
    let stopping_toast = toast_text(&mut app, keys::CTL_STOPPING_TOAST, "cpu-0b5e");
    assert!(app.toasts().contains(&stopping_toast));
    assert_eq!(
        refusal(ask(
            &mut app,
            stop("cpu-0b5e", Some("lin@example.com"), true)
        )),
        Code::AlreadyStopping
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    let runtimes = listed(&mut app);
    assert!(
        !runtimes
            .iter()
            .any(|runtime| runtime["account_email"] == "lin@example.com"),
        "{runtimes:?}"
    );
    let ended = data(ask(&mut app, Command::Sessions))["ended"][0].clone();
    assert_eq!(ended["label"], "cpu-0b5e");
    assert_eq!(ended["reason"], "command_line");

    // Opened in the browser: no name, so named by its endpoint.
    let endpoint = runtimes
        .iter()
        .find(|runtime| runtime["id"]["name"].is_null())
        .and_then(|runtime| runtime["id"]["endpoint"].as_str())
        .expect("the runtime opened in the browser")
        .to_owned();
    let (_, id) = followed(ask(&mut app, stop(&endpoint, None, true)));
    // By its session name, now that it is the only one.
    let (_, by_name) = followed(ask(&mut app, stop("cpu-0b5e", None, true)));
    app.settle();
    for id in [id, by_name] {
        assert_eq!(
            followed(ask(&mut app, operation(&id))).0["state"],
            "succeeded"
        );
    }
    let left = listed(&mut app);
    assert!(
        left.iter()
            .all(|runtime| !runtime["id"]["name"].is_null() && runtime["id"]["name"] != "cpu-0b5e"),
        "{left:?}"
    );
    assert_eq!(listed_names(&mut app), ["a100-7f3a", "t4-91c2"]);
}

#[gpui::test]
fn a_start_runs_beside_another_but_not_while_the_form_is_open(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::single()));
    on_sessions(&mut app);
    let (_, first) = followed(ask(&mut app, start(Some(Accelerator::T4), None, true)));
    let first_name = app.read(|state, _| state.starts()[0].session.spec.name.clone());
    for yes in [false, true] {
        assert_eq!(
            refusal(ask(
                &mut app,
                start(Some(Accelerator::L4), Some(&first_name), yes)
            )),
            Code::InvalidRequest,
            "not under the name of a start under way, also in a preview"
        );
    }
    let preview = data(ask(&mut app, start(Some(Accelerator::L4), None, false)));
    let limit = &preview["preview"]["session_limit"];
    assert_eq!(
        limit["counted"].as_array().map(Vec::len),
        Some(1),
        "the start under way counts: {limit}"
    );
    assert_eq!(limit["allows"], true);
    let name = preview["preview"]["name"]
        .as_str()
        .expect("a name")
        .to_owned();
    assert_ne!(name, first_name, "not the name of the start under way");
    let (second_op, second) = followed(ask(&mut app, start(Some(Accelerator::L4), None, true)));
    assert_eq!(second_op["state"], "running");
    assert_eq!(second_op["runtime"]["name"], name.as_str());
    assert_eq!(app.read(|state, _| state.starts().len()), 2);
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::SessionLimitReached,
        "both count against the limit of two"
    );
    // In a headless test a frame can run the starts to their end, so nothing is asked after it.
    app.draw_now();
    for start in [&first_name, &name] {
        assert!(
            app.shown(&start_selector(start)),
            "{start} has its own card"
        );
    }

    app.settle();
    for id in [&first, &second] {
        assert_eq!(
            followed(ask(&mut app, operation(id))).0["state"],
            "succeeded"
        );
    }
    assert_eq!(listed(&mut app).len(), 2, "both started");
    assert!(app.read(|state, _| state.starts().is_empty()));

    app.update(|state, cx| state.update_defaults(|d| d.max_concurrent_sessions = 3, cx));
    app.click(NEW_SESSION_SELECTOR);
    assert!(matches!(
        app.read(|state, _| state.overlay().cloned()),
        Some(Overlay::NewSession)
    ));
    let typed = app.read(|state, _| state.new_session().map(|session| session.spec.clone()));
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::FormOpen,
        "what is being filled in stays"
    );
    assert_eq!(
        app.read(|state, _| state.new_session().map(|session| session.spec.clone())),
        typed
    );
}

#[gpui::test]
fn a_start_leaves_a_dialog_that_holds_what_was_entered(cx: &mut TestAppContext) {
    let options = Options {
        failures: MockFailures {
            not_entitled: vec![Accelerator::H100],
            ..MockFailures::default()
        },
        ..changes_allowed(CHANGES_ALLOWED_ROOMY, MockScenario::single())
    };
    let mut app = TestApp::with(cx, options);
    let phase = |app: &mut TestApp<'_>| {
        app.read(|state, _| state.new_session().map(|session| session.phase.clone()))
    };
    on_sessions(&mut app);
    app.click(NEW_SESSION_SELECTOR);
    app.update(|state, cx| {
        state.edit_new_session(|spec| spec.accelerator = Accelerator::H100, cx);
        state.start_provision("mine".into(), cx);
    });
    assert!(matches!(phase(&mut app), Some(ProvisionPhase::Failed(_))));
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::FormOpen,
        "why it failed, and the values to try again with, stay"
    );
    assert!(matches!(phase(&mut app), Some(ProvisionPhase::Failed(_))));

    app.set_failures(MockFailures::default());
    app.update(|state, cx| state.start_provision("mine".into(), cx));
    assert!(matches!(phase(&mut app), Some(ProvisionPhase::Ready(_))));
    assert!(matches!(
        app.read(|state, _| state.overlay().cloned()),
        Some(Overlay::NewSession)
    ));
    let (_, id) = followed(ask(&mut app, start(None, None, true)));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded",
        "a dialog that shows the runtime it started holds nothing to keep"
    );
}

#[gpui::test]
fn a_start_is_refused_at_the_limit_while_accounts_change_or_the_app_closes(
    cx: &mut TestAppContext,
) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let response = ask(&mut app, start(None, None, false));
    let message = response
        .error
        .as_ref()
        .and_then(|failure| failure.message.clone())
        .unwrap_or_default();
    assert_eq!(refusal(response), Code::SessionLimitReached);
    assert!(
        message.contains("a100-7f3a") && message.contains("t4-91c2"),
        "{message}"
    );

    let lin = app.read(|state, _| {
        state
            .accounts()
            .ready()
            .and_then(|view| {
                view.accounts
                    .iter()
                    .find(|account| account.email.as_deref() == Some("lin@example.com"))
                    .map(|account| account.id.clone())
            })
            .expect("the second account")
    });
    // The switch dialog open, not confirmed yet: a start could otherwise run under the switch.
    app.update(|state, cx| state.request_switch(lin.clone(), cx));
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::AccountChanging
    );
    assert!(
        data(ask(&mut app, stop("a100-7f3a", None, false)))["preview"].is_object(),
        "a stop does not depend on which account is active"
    );
    app.update(|state, cx| state.close_dialog(cx));

    let state = app.state.clone();
    app.cx.update(|_, cx| {
        state.update(cx, |state, cx| {
            state.request_switch(lin, cx);
            state.confirm_switch(cx);
        })
    });
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::AccountChanging
    );
    assert_eq!(
        refusal(ask(&mut app, stop("a100-7f3a", None, true))),
        Code::AccountChanging
    );
    app.settle();

    app.update(|state, cx| state.request_quit(cx));
    assert!(matches!(
        app.read(|state, _| state.overlay().cloned()),
        Some(Overlay::Quit(_))
    ));
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::Quitting
    );
    assert_eq!(
        refusal(ask(&mut app, stop("a100-7f3a", None, true))),
        Code::Quitting
    );
}

#[gpui::test]
fn a_start_needs_an_active_account(cx: &mut TestAppContext) {
    let mut app = TestApp::with(
        cx,
        changes_allowed(CHANGES_ALLOWED, MockScenario::signed_out()),
    );
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::NoActiveAccount
    );
    assert!(!app.read(|state, _| state.is_provisioning()));
}

#[gpui::test]
fn what_is_not_loaded_yet_is_not_ready_rather_than_absent(cx: &mut TestAppContext) {
    let launch = Launch::new(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let answer = |cx: &mut TestAppContext, command| {
        let state = launch.state.clone();
        cx.update(|cx| control::answer(command, &state, cx))
    };
    assert_eq!(refusal(answer(cx, start(None, None, true))), Code::NotReady);
    assert_eq!(
        refusal(answer(cx, stop("a100-7f3a", None, true))),
        Code::NotReady,
        "not that no such runtime exists"
    );
    assert_eq!(
        refusal(answer(cx, extend("a100-7f3a", None, true))),
        Code::NotReady
    );
    assert_eq!(
        refusal(answer(cx, forward("a100-7f3a", None, None, true))),
        Code::NotReady
    );
    assert_eq!(
        refusal(answer(cx, set_auto_stop("a100-7f3a", true))),
        Code::NotReady
    );
    assert_eq!(refusal(answer(cx, refresh(true))), Code::NotReady);
    assert_eq!(
        refusal(answer(cx, switch_account("lin@example.com", true))),
        Code::NotReady,
        "not that no such account is saved"
    );
}

fn extend(runtime: &str, account: Option<&str>, yes: bool) -> Command {
    Command::Extend(ExtendArgs {
        runtime: runtime.into(),
        account: account.map(str::to_owned),
        yes,
    })
}

fn forward(runtime: &str, remote: Option<u16>, local: Option<u16>, yes: bool) -> Command {
    Command::Forward(ForwardArgs {
        runtime: runtime.into(),
        account: None,
        remote_port: remote,
        local_port: local,
        health_path: None,
        yes,
    })
}

fn close_forward(local_port: u16, yes: bool) -> Command {
    Command::CloseForward(CloseForwardArgs { local_port, yes })
}

/// A runtime as `sessions` lists it.
fn listed_runtime(app: &mut TestApp<'_>, label: &str) -> Value {
    listed(app)
        .into_iter()
        .find(|runtime| runtime["label"] == label)
        .unwrap_or_else(|| panic!("{label} is listed"))
}

/// The endpoint of the demo's runtime opened in the browser, which has no name.
fn browser_runtime(app: &mut TestApp<'_>) -> String {
    listed(app)
        .iter()
        .find(|runtime| runtime["id"]["name"].is_null())
        .and_then(|runtime| runtime["id"]["endpoint"].as_str())
        .expect("the runtime opened in the browser")
        .to_owned()
}

fn toast_with(app: &mut TestApp<'_>, key: &str, args: &[(&str, &str)]) -> gpui::SharedString {
    app.cx.update(|_, cx| i18n::tr_args(cx, key, args))
}

#[gpui::test]
fn an_extension_moves_the_auto_stop_as_the_card_does(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    on_sessions(&mut app);
    let at = listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"]
        .as_u64()
        .expect("an auto-stop");
    let preview = data(ask(&mut app, extend("a100-7f3a", None, false)));
    let preview = &preview["preview"];
    assert_eq!(preview["runtime"]["label"], "a100-7f3a");
    assert_eq!(preview["runtime"]["auto_stop_at"], at);
    assert_eq!(
        preview["extend_by"], 7200,
        "what Extend adds: the default runtime limit"
    );
    app.settle();
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        at,
        "a preview moves nothing"
    );

    let (extending, id) = followed(ask(&mut app, extend("a100-7f3a", None, true)));
    assert_eq!(extending["kind"], "extend");
    assert_eq!(extending["state"], "running");
    assert_eq!(extending["runtime"]["label"], "a100-7f3a");
    assert_eq!(extending["runtime"]["id"]["name"], "a100-7f3a");
    assert_eq!(extending["extend_by"], 7200);
    assert_eq!(extending["outcome"], Value::Null);
    assert_eq!(extending["account"]["email"], "ada@example.com");
    let notice = toast_text(&mut app, keys::CTL_EXTENDING_TOAST, "a100-7f3a");
    assert!(app.toasts().contains(&notice));
    assert_eq!(
        refusal(ask(&mut app, extend("a100-7f3a", None, true))),
        Code::AutoStopChanging,
        "the window's own extension runs, and a second one is refused, not queued"
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );

    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    let moved = ended["outcome"]["auto_stop_at"]
        .as_u64()
        .expect("the new auto-stop");
    assert_eq!(moved, at + 7200, "{ended}");
    assert_eq!(
        ended["outcome"]["auto_stop_on_runtime_at"], moved,
        "the runtime stops itself then, also with the app closed"
    );
    let listed = listed_runtime(&mut app, "a100-7f3a");
    assert_eq!(listed["auto_stop_at"], moved, "as `sessions` lists it");
    assert_eq!(listed["auto_stop_on_runtime_at"], moved);
}

#[gpui::test]
fn an_extension_the_runtime_could_not_take_says_so(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let a100 = app.read(|state, _| {
        state
            .runtimes()
            .ready()
            .and_then(|view| {
                view.runtimes
                    .iter()
                    .find(|runtime| runtime.id.name.as_deref() == Some("a100-7f3a"))
            })
            .map(|runtime| runtime.id.clone())
            .expect("the A100 session")
    });
    // Cancelled, then set again in the window while the watchdog cannot start: the stop is
    // the app's alone.
    app.update(|state, cx| state.cancel_auto_stop(a100.clone(), cx));
    app.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    app.update(|state, cx| state.set_auto_stop(a100, cx));
    let listed = listed_runtime(&mut app, "a100-7f3a");
    assert!(listed["auto_stop_at"].is_u64(), "{listed}");
    assert_eq!(listed["auto_stop_on_runtime_at"], Value::Null);

    let (_, id) = followed(ask(&mut app, extend("a100-7f3a", None, true)));
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert!(ended["outcome"]["auto_stop_at"].is_u64(), "{ended}");
    assert_eq!(
        ended["outcome"]["auto_stop_on_runtime_at"],
        Value::Null,
        "the stop holds only while the app runs, and the answer says so"
    );
}

/// Seconds from the app's clock to `label`'s auto-stop, from one `sessions` answer.
fn seconds_left(app: &mut TestApp<'_>, label: &str) -> u64 {
    let answer = data(ask(app, Command::Sessions));
    let now = answer["now"].as_u64().expect("the app's clock");
    let runtime = answer["runtimes"]
        .as_array()
        .expect("listed")
        .iter()
        .find(|runtime| runtime["label"] == label)
        .unwrap_or_else(|| panic!("{label} is listed"));
    runtime["auto_stop_at"].as_u64().expect("an auto-stop") - now
}

fn set_runtime_limit(app: &mut TestApp<'_>, limit: Duration) {
    app.update(|state, cx| {
        state.update_defaults(|defaults| defaults.max_runtime = Some(limit), cx)
    });
}

#[gpui::test]
fn an_extension_waits_until_no_more_than_one_is_left(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    on_sessions(&mut app);
    let left = seconds_left(&mut app, "a100-7f3a");
    let second = Duration::from_secs(1);

    // Extend adds the runtime limit; a second less than what is left is less than one
    // extension's worth.
    set_runtime_limit(&mut app, Duration::from_secs(left) - second);
    assert_eq!(
        refusal(ask(&mut app, extend("a100-7f3a", None, false))),
        Code::ExtensionNotDue,
        "the preview is refused as the change would be"
    );
    let refused = ask(&mut app, extend("a100-7f3a", None, true));
    assert_eq!(
        serde_json::to_value(&refused).expect("an answer")["error"]["code"],
        "extension_not_due",
        "the word of the error kind a failed operation carries"
    );
    assert_eq!(refusal(refused), Code::ExtensionNotDue);
    app.settle();
    assert_eq!(seconds_left(&mut app, "a100-7f3a"), left, "nothing moved");

    // Exactly what is left is one extension's worth.
    set_runtime_limit(&mut app, Duration::from_secs(left));
    let preview = data(ask(&mut app, extend("a100-7f3a", None, false)));
    assert_eq!(preview["preview"]["extend_by"], left);
    let (_, id) = followed(ask(&mut app, extend("a100-7f3a", None, true)));
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(seconds_left(&mut app, "a100-7f3a"), 2 * left);

    assert_eq!(
        refusal(ask(&mut app, extend("a100-7f3a", None, true))),
        Code::ExtensionNotDue,
        "two extensions' worth is left now"
    );
    app.click(&extend_selector("a100-7f3a"));
    assert_eq!(
        seconds_left(&mut app, "a100-7f3a"),
        3 * left,
        "the window's own Extend adds however much is left"
    );
}

/// Runs pending work one task at a time until operation `id` has ended, and no further, so
/// what its end set going (the listing an extension asks for) has not run yet.
fn run_until_ended(app: &mut TestApp<'_>, id: &str) -> Value {
    const MOST_TASKS: usize = 1000;
    for _ in 0..MOST_TASKS {
        let (now, _) = followed(ask(app, operation(id)));
        if now["state"] != "running" {
            return now;
        }
        assert!(
            app.cx.executor().tick(),
            "nothing is left to run, and {id} still runs"
        );
    }
    panic!("{id} still runs after {MOST_TASKS} tasks");
}

/// The listing is read again only after an extension succeeds, so a second one asked before
/// that passes the check at the request; core reads the time left again and refuses it.
#[gpui::test]
fn an_extension_the_listing_does_not_show_yet_still_counts(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let at = listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"]
        .as_u64()
        .expect("an auto-stop");
    let listings = app.mock.runtime_listings();
    let (_, first) = followed(ask(&mut app, extend("a100-7f3a", None, true)));
    let ended = run_until_ended(&mut app, &first);
    assert_eq!(ended["state"], "succeeded", "{ended}");
    let moved = ended["outcome"]["auto_stop_at"]
        .as_u64()
        .expect("the new auto-stop");
    assert_eq!(moved, at + 7200);
    assert_eq!(
        app.mock.runtime_listings(),
        listings,
        "the runtimes are not listed again yet"
    );
    assert_eq!(listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"], at);

    let (asked, second) = followed(ask(&mut app, extend("a100-7f3a", None, true)));
    assert_eq!(asked["state"], "running", "the old listing lets it through");
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&second)));
    assert_eq!(ended["state"], "failed", "{ended}");
    assert_eq!(ended["error"]["kind"], "extension_not_due", "{ended}");
    assert_eq!(ended["outcome"], Value::Null);
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        moved,
        "where the first extension put it"
    );
    let message = app.text(keys::ERR_EXTENSION_NOT_DUE);
    assert!(app.toasts().contains(&message), "{:?}", app.toasts());
}

#[gpui::test]
fn an_extension_is_refused_where_the_card_offers_none(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    assert_eq!(
        refusal(ask(&mut app, extend("cpu-0b5e", None, false))),
        Code::AccountNotActive,
        "the card offers to switch instead"
    );
    let endpoint = browser_runtime(&mut app);
    assert_eq!(
        refusal(ask(&mut app, extend(&endpoint, None, true))),
        Code::NoAutoStop,
        "opened in the browser: this app has no auto-stop on it"
    );
    assert_eq!(
        refusal(ask(&mut app, extend("nothing-here", None, true))),
        Code::NoSuchRuntime
    );

    let t4 = app.read(|state, _| {
        state
            .runtimes()
            .ready()
            .and_then(|view| {
                view.runtimes
                    .iter()
                    .find(|runtime| runtime.id.name.as_deref() == Some("t4-91c2"))
            })
            .map(|runtime| runtime.id.clone())
            .expect("the T4 session")
    });
    // Without settling, so the cancel is still under way.
    let state = app.state.clone();
    app.cx
        .update(|_, cx| state.update(cx, |state, cx| state.cancel_auto_stop(t4, cx)));
    assert_eq!(
        refusal(ask(&mut app, extend("t4-91c2", None, true))),
        Code::AutoStopChanging,
        "the window is cancelling it"
    );
    app.settle();
    assert_eq!(
        refusal(ask(&mut app, extend("t4-91c2", None, true))),
        Code::NoAutoStop,
        "setting one again is the window's \"Set auto-stop\", not an extension"
    );

    ask(&mut app, stop("a100-7f3a", None, true));
    assert_eq!(
        refusal(ask(&mut app, extend("a100-7f3a", None, true))),
        Code::AlreadyStopping
    );
    assert_eq!(
        refusal(ask(&mut app, forward("a100-7f3a", None, None, true))),
        Code::AlreadyStopping
    );
    app.settle();

    let lin = app.read(|state, _| {
        state
            .accounts()
            .ready()
            .and_then(|view| {
                view.accounts
                    .iter()
                    .find(|account| account.email.as_deref() == Some("lin@example.com"))
                    .map(|account| account.id.clone())
            })
            .expect("the second account")
    });
    // The switch dialog lists the forwards that will close as they were when it opened.
    app.update(|state, cx| state.request_switch(lin, cx));
    assert_eq!(
        refusal(ask(&mut app, forward("t4-91c2", None, None, false))),
        Code::AccountChanging
    );
    app.update(|state, cx| state.close_dialog(cx));
    app.update(|state, cx| state.request_quit(cx));
    assert_eq!(
        refusal(ask(&mut app, forward("t4-91c2", None, None, false))),
        Code::Quitting
    );
    assert_eq!(
        refusal(ask(&mut app, close_forward(8000, true))),
        Code::Quitting
    );
}

#[gpui::test]
fn a_forward_shows_in_the_window_and_ends_once_it_is_up(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    on_sessions(&mut app);
    let preview = data(ask(&mut app, forward("a100-7f3a", None, None, false)));
    let preview = &preview["preview"];
    assert_eq!(preview["runtime"]["label"], "a100-7f3a");
    assert_eq!(
        preview["forward"],
        serde_json::json!({
            "session": "a100-7f3a",
            "remote_port": 8000,
            "local_port": 8000,
            "health_path": null,
            "url": "http://localhost:8000"
        }),
        "the ports the window's dialog starts with"
    );
    assert!(
        app.read(|state, _| state.tunnels().next().is_none()),
        "a preview opens nothing"
    );

    let (opening, id) = followed(ask(&mut app, forward("a100-7f3a", Some(7860), None, true)));
    assert_eq!(opening["kind"], "forward");
    assert_eq!(opening["state"], "running");
    assert_eq!(opening["account"]["email"], "ada@example.com");
    assert_eq!(
        opening["forward"]["local_port"], 7860,
        "the same port on this computer"
    );
    let notice = toast_with(
        &mut app,
        keys::CTL_FORWARDING_TOAST,
        &[("name", "a100-7f3a"), ("port", "7860")],
    );
    assert!(app.toasts().contains(&notice));
    assert_eq!(
        refusal(ask(
            &mut app,
            forward("a100-7f3a", Some(7860), Some(17860), true)
        )),
        Code::AlreadyForwarding,
        "refused, not queued"
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );

    app.settle();
    let (up, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(up["state"], "succeeded", "{up}");
    assert_eq!(up["forward"]["url"], "http://localhost:7860");
    let tunnels = listed_runtime(&mut app, "a100-7f3a")["tunnels"].clone();
    assert_eq!(tunnels[0]["state"]["state"], "up", "{tunnels}");
    assert_eq!(tunnels[0]["spec"]["local_port"], 7860);
    assert_eq!(tunnels[0]["spec"]["remote_port"], 7860);
    app.draw_now();
    assert!(app.shown("tunnel-close 7860"), "the card shows it");

    assert_eq!(
        refusal(ask(&mut app, forward("t4-91c2", None, Some(7860), false))),
        Code::PortInUse,
        "one forward per port of this computer"
    );
    assert_eq!(
        refusal(ask(&mut app, forward("t4-91c2", Some(8080), None, false))),
        Code::InvalidRequest,
        "the runtime's port 8080 is Colab's"
    );
    let endpoint = browser_runtime(&mut app);
    assert_eq!(
        refusal(ask(&mut app, forward(&endpoint, None, None, false))),
        Code::UnnamedRuntime
    );
    assert_eq!(
        refusal(ask(&mut app, forward("cpu-0b5e", None, None, false))),
        Code::AccountNotActive
    );
}

#[gpui::test]
fn a_forward_that_fails_is_a_failed_operation(cx: &mut TestAppContext) {
    let options = Options {
        failures: MockFailures {
            ssh_busy_attempts: 1,
            ..MockFailures::default()
        },
        ..changes_allowed(CHANGES_ALLOWED, MockScenario::demo())
    };
    let mut app = TestApp::with(cx, options);
    let (_, id) = followed(ask(&mut app, forward("a100-7f3a", None, None, true)));
    app.settle();
    let (failed, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["error"]["kind"], "ssh_busy");
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["tunnels"],
        serde_json::json!([]),
        "as in the window, a forward that failed at once is not kept"
    );
    let (_, again) = followed(ask(&mut app, forward("a100-7f3a", None, None, true)));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&again))).0["state"],
        "succeeded"
    );
}

#[gpui::test]
fn closing_a_forward_leaves_the_runtime_billing(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    on_sessions(&mut app);
    ask(&mut app, forward("a100-7f3a", None, None, true));
    app.settle();
    let preview = data(ask(&mut app, close_forward(8000, false)));
    let preview = &preview["preview"];
    assert_eq!(preview["stops_billing"], false);
    assert_eq!(preview["forward"]["state"]["state"], "up");
    assert_eq!(preview["forward"]["spec"]["session"], "a100-7f3a");
    assert_eq!(preview["forward"]["url"], "http://localhost:8000");
    assert_eq!(
        refusal(ask(&mut app, close_forward(8001, true))),
        Code::NoSuchForward
    );

    let (closing, id) = followed(ask(&mut app, close_forward(8000, true)));
    assert_eq!(closing["kind"], "close_forward");
    assert_eq!(closing["state"], "running");
    assert_eq!(closing["forward"]["session"], "a100-7f3a");
    assert_eq!(closing["account"]["email"], "ada@example.com");
    let notice = toast_with(
        &mut app,
        keys::CTL_CLOSING_FORWARD_TOAST,
        &[("port", "8000")],
    );
    assert!(app.toasts().contains(&notice));
    assert_eq!(
        refusal(ask(&mut app, close_forward(8000, true))),
        Code::AlreadyClosing
    );

    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["tunnels"],
        serde_json::json!([])
    );
    let closed = app.text(keys::FORWARD_CLOSED);
    assert!(
        app.toasts().contains(&closed),
        "the window says that the runtime keeps billing"
    );
    assert_eq!(
        refusal(ask(&mut app, close_forward(8000, true))),
        Code::NoSuchForward
    );
}

fn set_auto_stop(runtime: &str, yes: bool) -> Command {
    Command::SetAutoStop(SetAutoStopArgs {
        runtime: runtime.into(),
        account: None,
        yes,
    })
}

fn refresh(yes: bool) -> Command {
    Command::Refresh(RefreshArgs { yes })
}

fn switch_account(account: &str, yes: bool) -> Command {
    Command::SwitchAccount(SwitchAccountArgs {
        account: account.into(),
        yes,
    })
}

/// The id of the listed runtime with session name `name`.
fn runtime_ref(app: &mut TestApp<'_>, name: &str) -> RuntimeRef {
    app.read(|state, _| {
        state
            .runtimes()
            .ready()
            .and_then(|view| {
                view.runtimes
                    .iter()
                    .find(|runtime| runtime.id.name.as_deref() == Some(name))
            })
            .map(|runtime| runtime.id.clone())
            .unwrap_or_else(|| panic!("{name} is listed"))
    })
}

#[gpui::test]
fn an_auto_stop_is_set_only_where_there_is_none(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    on_sessions(&mut app);
    for yes in [false, true] {
        assert_eq!(
            refusal(ask(&mut app, set_auto_stop("a100-7f3a", yes))),
            Code::HasAutoStop,
            "one it has is moved by extend, which keeps it within two extensions"
        );
    }
    let endpoint = browser_runtime(&mut app);
    assert_eq!(
        refusal(ask(&mut app, set_auto_stop(&endpoint, false))),
        Code::NotManaged
    );
    assert_eq!(
        refusal(ask(&mut app, set_auto_stop("cpu-0b5e", false))),
        Code::AccountNotActive
    );

    let a100 = runtime_ref(&mut app, "a100-7f3a");
    app.update(|state, cx| state.cancel_auto_stop(a100.clone(), cx));
    app.settle();
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        Value::Null
    );
    let preview = data(ask(&mut app, set_auto_stop("a100-7f3a", false)));
    let preview = &preview["preview"];
    assert_eq!(preview["runtime"]["label"], "a100-7f3a");
    assert_eq!(preview["runtime"]["auto_stop_at"], Value::Null);
    assert_eq!(
        preview["auto_stop_in"], 7200,
        "what the card's Set auto-stop puts it at: the default runtime limit"
    );
    app.settle();
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        Value::Null,
        "a preview sets nothing"
    );

    let (setting, id) = followed(ask(&mut app, set_auto_stop("a100-7f3a", true)));
    assert_eq!(setting["kind"], "set_auto_stop");
    assert_eq!(setting["state"], "running");
    assert_eq!(setting["runtime"]["label"], "a100-7f3a");
    assert_eq!(setting["auto_stop_in"], 7200);
    assert_eq!(setting["outcome"], Value::Null);
    assert_eq!(setting["account"]["email"], "ada@example.com");
    let notice = toast_text(&mut app, keys::CTL_SETTING_AUTO_STOP_TOAST, "a100-7f3a");
    assert!(app.toasts().contains(&notice));
    assert_eq!(
        refusal(ask(&mut app, set_auto_stop("a100-7f3a", true))),
        Code::AutoStopChanging,
        "refused, not queued"
    );
    assert_eq!(
        refusal(ask(&mut app, extend("a100-7f3a", None, true))),
        Code::NoAutoStop,
        "the listing shows none yet, and extend does not stand in for it"
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );

    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    let at = ended["outcome"]["auto_stop_at"]
        .as_u64()
        .expect("the new auto-stop");
    let started = ended["started_at"].as_u64().expect("when it began");
    assert!(at >= started + 7200, "{ended}");
    assert_eq!(
        ended["outcome"]["auto_stop_on_runtime_at"], at,
        "the runtime stops itself then, also with the app closed"
    );
    let listed = listed_runtime(&mut app, "a100-7f3a");
    assert_eq!(listed["auto_stop_at"], at, "as `sessions` lists it");
    assert_eq!(listed["auto_stop_on_runtime_at"], at);
    assert_eq!(
        refusal(ask(&mut app, set_auto_stop("a100-7f3a", true))),
        Code::HasAutoStop
    );

    // Where the watchdog cannot start again, the stop is the app's alone, and the answer says so.
    app.update(|state, cx| state.cancel_auto_stop(a100, cx));
    app.settle();
    app.set_failures(MockFailures {
        watchdog_restart_fails: true,
        ..MockFailures::default()
    });
    let (_, id) = followed(ask(&mut app, set_auto_stop("a100-7f3a", true)));
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert!(ended["outcome"]["auto_stop_at"].is_u64(), "{ended}");
    assert_eq!(ended["outcome"]["auto_stop_on_runtime_at"], Value::Null);
}

/// The listing is read again only after an auto-stop is set, so a second one asked before that
/// passes the check at the request; core finds the auto-stop and refuses it.
#[gpui::test]
fn an_auto_stop_the_listing_does_not_show_yet_still_counts(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let a100 = runtime_ref(&mut app, "a100-7f3a");
    app.update(|state, cx| state.cancel_auto_stop(a100, cx));
    app.settle();
    let listings = app.mock.runtime_listings();
    let (_, first) = followed(ask(&mut app, set_auto_stop("a100-7f3a", true)));
    let ended = run_until_ended(&mut app, &first);
    assert_eq!(ended["state"], "succeeded", "{ended}");
    let set = ended["outcome"]["auto_stop_at"]
        .as_u64()
        .expect("the new auto-stop");
    assert_eq!(
        app.mock.runtime_listings(),
        listings,
        "the runtimes are not listed again yet"
    );
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        Value::Null
    );

    let (asked, second) = followed(ask(&mut app, set_auto_stop("a100-7f3a", true)));
    assert_eq!(asked["state"], "running", "the old listing lets it through");
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&second)));
    assert_eq!(ended["state"], "failed", "{ended}");
    assert_eq!(ended["error"]["kind"], "has_auto_stop", "{ended}");
    assert_eq!(ended["outcome"], Value::Null);
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["auto_stop_at"],
        set,
        "where the first one put it"
    );
    let message = app.text(keys::ERR_HAS_AUTO_STOP);
    assert!(app.toasts().contains(&message), "{:?}", app.toasts());
}

#[gpui::test]
fn a_refresh_ends_once_the_runtimes_are_listed_again(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    let preview = data(ask(&mut app, refresh(false)));
    let preview = &preview["preview"];
    let emails: Vec<&Value> = preview["accounts"]
        .as_array()
        .expect("the accounts")
        .iter()
        .map(|account| &account["email"])
        .collect();
    assert_eq!(emails, ["ada@example.com", "lin@example.com"]);
    assert_eq!(preview["guard_round"], true, "the app manages runtimes");
    let guarded: Vec<&Value> = preview["guarded"]
        .as_array()
        .expect("listed")
        .iter()
        .map(|runtime| &runtime["label"])
        .collect();
    assert_eq!(
        guarded,
        ["a100-7f3a", "t4-91c2", "cpu-0b5e"],
        "those this app started; the one opened in the browser has no limits to check"
    );
    assert_eq!(
        data(ask(&mut app, Command::Usage))["refreshing"],
        false,
        "a preview fetches nothing"
    );

    // Past the A100's auto-stop on the mock's clock alone, so the poller stays asleep.
    let left = seconds_left(&mut app, "a100-7f3a");
    app.clock.advance(Duration::from_secs(left + 60));
    let listings = app.mock.runtime_listings();
    let (refreshing, id) = followed(ask(&mut app, refresh(true)));
    assert_eq!(refreshing["kind"], "refresh");
    assert_eq!(refreshing["state"], "running");
    assert_eq!(refreshing["guard_round"], true);
    assert_eq!(
        refreshing["account"],
        Value::Null,
        "it covers every saved account"
    );
    let notice = app.text(keys::CTL_REFRESHING_TOAST);
    assert!(app.toasts().contains(&notice));
    assert_eq!(data(ask(&mut app, Command::Usage))["refreshing"], true);
    assert_eq!(
        refusal(ask(&mut app, refresh(true))),
        Code::AlreadyRefreshing,
        "refused, not queued"
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );

    let ended = run_until_ended(&mut app, &id);
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert!(app.mock.runtime_listings() > listings);
    let sessions = data(ask(&mut app, Command::Sessions));
    assert_eq!(
        sessions["refreshing"], false,
        "no listing is left to come: {sessions}"
    );
    // Its cost-guard round stopped every runtime past its runtime limit, and the listing it
    // waited for shows only the one opened in the browser.
    let ended: Vec<(&Value, &Value)> = sessions["ended"]
        .as_array()
        .expect("ended")
        .iter()
        .map(|ended| (&ended["label"], &ended["reason"]))
        .collect();
    assert!(
        ended.contains(&(&Value::from("a100-7f3a"), &Value::from("guard"))),
        "{sessions}"
    );
    let left = listed(&mut app);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0]["managed"], false);
}

#[gpui::test]
fn a_refresh_marks_what_it_could_not_fetch(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    app.set_failures(MockFailures {
        usage_fetch_fails: true,
        ..MockFailures::default()
    });
    let (_, id) = followed(ask(&mut app, refresh(true)));
    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(
        ended["state"], "succeeded",
        "it ran; what it could not fetch is marked where it shows: {ended}"
    );
    let usage = data(ask(&mut app, Command::Usage));
    let accounts = usage["accounts"].as_array().expect("the accounts");
    assert!(
        accounts.iter().all(|account| account["error"].is_object()),
        "as the window marks it: {usage}"
    );

    // An account whose runtimes could not be listed may have some the round checks.
    app.set_failures(MockFailures {
        unlisted_accounts: vec!["lin@example.com".into()],
        ..MockFailures::default()
    });
    let (_, id) = followed(ask(&mut app, refresh(true)));
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&id))).0["state"],
        "succeeded"
    );
    let preview = data(ask(&mut app, refresh(false)));
    assert_eq!(preview["preview"]["guard_round"], true);
    assert_eq!(
        preview["preview"]["guarded"],
        Value::Null,
        "not a list that leaves out the runtimes of lin@example.com: {preview}"
    );

    // Nothing listed that the app manages, and still a round: it checks what the app started
    // on the accounts that could not be listed.
    app.set_failures(MockFailures {
        unlisted_accounts: vec!["ada@example.com".into(), "lin@example.com".into()],
        ..MockFailures::default()
    });
    app.update(|state, cx| state.load_runtimes(cx));
    app.settle();
    let preview = data(ask(&mut app, refresh(false)));
    assert_eq!(preview["preview"]["guard_round"], true, "{preview}");
    assert_eq!(preview["preview"]["guarded"], Value::Null);

    app.update(|state, cx| state.request_quit(cx));
    assert_eq!(refusal(ask(&mut app, refresh(true))), Code::Quitting);
}

#[gpui::test]
fn a_refresh_needs_a_saved_account(cx: &mut TestAppContext) {
    let mut app = TestApp::with(
        cx,
        changes_allowed(CHANGES_ALLOWED, MockScenario::signed_out()),
    );
    assert_eq!(refusal(ask(&mut app, refresh(false))), Code::NotReady);
    assert_eq!(
        refusal(ask(&mut app, switch_account("lin@example.com", false))),
        Code::NoSuchAccount
    );
}

#[gpui::test]
fn a_switch_goes_through_the_windows_own_switch(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, changes_allowed(CHANGES_ALLOWED, MockScenario::demo()));
    ask(&mut app, forward("a100-7f3a", None, None, true));
    app.settle();
    assert_eq!(
        refusal(ask(&mut app, switch_account("ada@example.com", true))),
        Code::AlreadyActive
    );
    assert_eq!(
        refusal(ask(&mut app, switch_account("nobody@example.com", true))),
        Code::NoSuchAccount
    );

    let preview = data(ask(&mut app, switch_account("LIN@example.com", false)));
    let preview = &preview["preview"];
    assert_eq!(preview["from"]["email"], "ada@example.com");
    assert_eq!(preview["to"]["email"], "lin@example.com");
    let lin = preview["to"]["id"].as_str().expect("an id").to_owned();
    let closing = preview["forwards_closing"].as_array().expect("listed");
    assert_eq!(closing.len(), 1, "{preview}");
    assert_eq!(closing[0]["spec"]["session"], "a100-7f3a");
    assert_eq!(closing[0]["url"], "http://localhost:8000");
    let left: Vec<(&Value, &Value)> = preview["runtimes_left_running"]
        .as_array()
        .expect("listed")
        .iter()
        .map(|runtime| (&runtime["id"]["name"], &runtime["managed"]))
        .collect();
    assert_eq!(left.len(), 3, "{preview}");
    assert!(left.contains(&(&Value::from("a100-7f3a"), &Value::Bool(true))));
    assert!(
        left.contains(&(&Value::Null, &Value::Bool(false))),
        "the one opened in the browser keeps billing too, with no auto-stop"
    );
    assert_eq!(
        data(ask(&mut app, switch_account(&lin, false)))["preview"]["to"]["email"],
        "lin@example.com",
        "named by its id as well"
    );
    app.settle();
    assert_eq!(
        data(ask(&mut app, Command::Accounts))["active_email"],
        "ada@example.com",
        "a preview switches nothing"
    );

    // The window's own dialog holds what it lists.
    let lin_id = app.read(|state, _| {
        state
            .accounts()
            .ready()
            .and_then(|view| {
                view.accounts
                    .iter()
                    .find(|account| account.id.as_str() == lin)
                    .map(|account| account.id.clone())
            })
            .expect("the second account")
    });
    app.update(|state, cx| state.request_switch(lin_id, cx));
    assert_eq!(
        refusal(ask(&mut app, switch_account("lin@example.com", true))),
        Code::AccountChanging
    );
    app.update(|state, cx| state.close_dialog(cx));

    // What the window has open for the active account stays tied to it.
    on_sessions(&mut app);
    app.click(NEW_SESSION_SELECTOR);
    assert_eq!(
        refusal(ask(&mut app, switch_account("lin@example.com", true))),
        Code::FormOpen,
        "a start from it would land on the other account"
    );
    app.update(|state, cx| state.close_overlay(cx));
    let a100 = runtime_ref(&mut app, "a100-7f3a");
    app.update(|state, cx| state.open_forward_dialog(a100.clone(), cx));
    assert_eq!(
        refusal(ask(&mut app, switch_account("lin@example.com", true))),
        Code::FormOpen
    );
    app.update(|state, cx| {
        state.close_overlay(cx);
        state.request_cancel_auto_stop(a100, cx);
    });
    assert_eq!(
        refusal(ask(&mut app, switch_account("lin@example.com", true))),
        Code::FormOpen
    );
    app.update(|state, cx| state.close_overlay(cx));
    assert!(app.read(|state, _| state.overlay().is_none()));

    let (switching, id) = followed(ask(&mut app, switch_account("lin@example.com", true)));
    assert_eq!(switching["kind"], "switch_account");
    assert_eq!(switching["state"], "running");
    assert_eq!(switching["account"]["email"], "lin@example.com");
    assert_eq!(switching["from"]["email"], "ada@example.com");
    let notice = toast_with(
        &mut app,
        keys::CTL_SWITCHING_TOAST,
        &[("email", "lin@example.com")],
    );
    assert!(app.toasts().contains(&notice));
    assert_eq!(
        refusal(ask(&mut app, switch_account("ada@example.com", true))),
        Code::AccountChanging,
        "refused, not queued"
    );
    assert_eq!(
        refusal(ask(&mut app, start(None, None, true))),
        Code::AccountChanging
    );
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::NotCancellable
    );

    app.settle();
    let (ended, _) = followed(ask(&mut app, operation(&id)));
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(
        data(ask(&mut app, Command::Accounts))["active_email"],
        "lin@example.com"
    );
    let done = toast_with(&mut app, keys::SWITCH_DONE, &[("email", "lin@example.com")]);
    assert!(app.toasts().contains(&done), "as the window's switch says");
    assert_eq!(
        listed_runtime(&mut app, "a100-7f3a")["tunnels"],
        serde_json::json!([]),
        "the forward closed"
    );
    assert_eq!(
        listed_runtime(&mut app, "cpu-0b5e")["on_active_account"],
        true
    );

    // A start under way is let end first, as the window does.
    let (_, start_id) = followed(ask(&mut app, start(Some(Accelerator::None), None, true)));
    assert_eq!(
        refusal(ask(&mut app, switch_account("ada@example.com", true))),
        Code::StartUnderWay
    );
    app.settle();
    assert_eq!(
        followed(ask(&mut app, operation(&start_id))).0["state"],
        "succeeded"
    );
}
