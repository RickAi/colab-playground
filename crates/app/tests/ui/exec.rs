//! `ctl exec`: code run on a runtime, followed by the app until it ends.
//!
//! The mock's code runs for [`MOCK_CODE_RUN`] of the mock's clock, which [`TestApp::advance`]
//! moves on together with the timer the app asks about the code on. A backend call runs to its
//! end at the next settle, so an operation is seen before its first call by asking before
//! settling.

use colab_playground::{
    control::{
        self, CancelArgs, Code, Command, ExecArgs, MAX_CODE_BYTES, OperationArgs, Response,
        StopArgs,
    },
    i18n::{self, keys},
    state::{CODE_POLL, RUNNING_CODE_LIMIT},
};
use colab_playground_core::{
    backend::{BackendKind as Flavor, CodeLanguage},
    mock::{MOCK_CODE_RUN, MockFailures, MockRuntime, MockScenario},
    sessions::Accelerator,
};
use gpui::TestAppContext;
use serde_json::Value;

use crate::support::{ConfigDir, Options, TestApp};

const ALLOWED: &str = r#"{ "allow_cli_control": true }"#;
const CHANGES_ALLOWED: &str = r#"{ "allow_cli_control": true, "allow_cli_changes": true }"#;

/// The demo: its active account has the named runtimes `a100-7f3a` and `t4-91c2`.
fn demo(settings: &str, failures: MockFailures) -> Options {
    Options {
        config: ConfigDir::TempWith(settings.into()),
        failures,
        ..Options::scenario(MockScenario::demo())
    }
}

fn ask(app: &mut TestApp<'_>, command: Command) -> Response {
    let state = app.state.clone();
    app.cx.update(|_, cx| control::answer(command, &state, cx))
}

fn data(response: Response) -> Value {
    assert!(response.ok, "{response:?}");
    assert_eq!(response.backend, Some(Flavor::Mock));
    response.data.expect("data")
}

fn refusal(response: Response) -> Code {
    assert!(!response.ok, "{response:?}");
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

fn exec(runtime: &str, language: CodeLanguage, code: &str, yes: bool) -> Command {
    Command::Exec(ExecArgs {
        runtime: runtime.into(),
        account: None,
        language,
        code: code.into(),
        yes,
    })
}

fn python(runtime: &str, code: &str, yes: bool) -> Command {
    exec(runtime, CodeLanguage::Python, code, yes)
}

fn operation(id: &str) -> Command {
    Command::Operation(OperationArgs { id: id.into() })
}

fn cancel(id: &str, yes: bool) -> Command {
    Command::Cancel(CancelArgs { id: id.into(), yes })
}

/// The operation in an answer, and its id.
fn followed(response: Response) -> (Value, String) {
    let operation = data(response)["operation"].clone();
    let id = operation["id"].as_str().expect("an id").to_owned();
    (operation, id)
}

fn now(app: &mut TestApp<'_>, id: &str) -> Value {
    followed(ask(app, operation(id))).0
}

fn activity(app: &mut TestApp<'_>) -> Value {
    data(ask(app, Command::Status))["activity"].clone()
}

fn toast_text(app: &mut TestApp<'_>, key: &str, name: &str) -> gpui::SharedString {
    app.cx
        .update(|_, cx| i18n::tr_args(cx, key, &[("name", name)]))
}

/// Moves time on, one wait between asks at a time, until operation `id` has ended.
fn run_to_end(app: &mut TestApp<'_>, id: &str) -> Value {
    let most = (MOCK_CODE_RUN.as_secs() / CODE_POLL.as_secs()) as usize + 2;
    for _ in 0..most {
        let operation = now(app, id);
        if operation["state"] != "running" {
            return operation;
        }
        app.advance(CODE_POLL);
    }
    panic!("{id} still runs after {most} waits");
}

#[gpui::test]
fn code_runs_on_a_runtime_until_it_ends_with_its_output(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, demo(CHANGES_ALLOWED, MockFailures::default()));
    let code = "print(1)\nprint(2)\n";
    let preview = data(ask(&mut app, python("a100-7f3a", code, false)));
    let preview = &preview["preview"];
    assert_eq!(preview["runtime"]["label"], "a100-7f3a");
    assert_eq!(preview["runtime"]["account_email"], "ada@example.com");
    assert_eq!(preview["language"], "python");
    assert_eq!(preview["code_bytes"], code.len());
    assert_eq!(preview["working_dir"], "/content");
    app.settle();
    assert!(app.toasts().is_empty(), "a preview runs nothing");
    assert_eq!(activity(&mut app), serde_json::json!([]));

    let (running, id) = followed(ask(&mut app, python("a100-7f3a", code, true)));
    assert_eq!(running["kind"], "exec");
    assert_eq!(running["state"], "running");
    assert_eq!(running["cancelling"], false);
    assert_eq!(running["account"]["email"], "ada@example.com");
    assert_eq!(running["runtime"]["label"], "a100-7f3a");
    assert_eq!(running["language"], "python");
    assert_eq!(running["code_bytes"], code.len());
    assert_eq!(running["output"], "");
    assert_eq!(running["output_file"], Value::Null, "not started yet");
    assert_eq!(running["exit_code"], Value::Null);
    let notice = toast_text(&mut app, keys::CTL_RUNNING_CODE_TOAST, "a100-7f3a");
    assert!(app.toasts().contains(&notice));
    assert_eq!(activity(&mut app), serde_json::json!(["running_code"]));

    // Started, and read once at once.
    app.settle();
    let started = now(&mut app, &id);
    assert_eq!(started["state"], "running");
    let file = started["output_file"].as_str().expect("its output file");
    assert!(
        file.starts_with("/root/.colab-playground/code/code-") && file.ends_with("/output.log"),
        "{file}"
    );
    assert!(
        started["output"]
            .as_str()
            .is_some_and(|output| output.starts_with(
                "[mock] 2 line(s) of Python started on a100-7f3a\n[mock] running for 0 s\n"
            )),
        "{started}"
    );

    let ended = run_to_end(&mut app, &id);
    assert_eq!(ended["state"], "succeeded", "{ended}");
    assert_eq!(ended["exit_code"], 0);
    assert_eq!(ended["error"], Value::Null);
    assert!(ended["ended_at"].is_u64());
    let output = ended["output"].as_str().expect("its output");
    assert!(output.ends_with("[mock] done\n"), "{output}");
    assert!(output.contains("[mock] running for 10 s\n"), "{output}");
    assert_eq!(ended["output_skipped_bytes"], 0);
    assert_eq!(activity(&mut app), serde_json::json!([]));
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::OperationEnded
    );

    let (_, id) = followed(ask(
        &mut app,
        exec("t4-91c2", CodeLanguage::Bash, "nvidia-smi", true),
    ));
    app.settle();
    let started = now(&mut app, &id);
    assert_eq!(started["language"], "bash");
    assert!(
        started["output"]
            .as_str()
            .is_some_and(|output| output.starts_with("[mock] 1 line(s) of Bash started on t4-91c2")),
        "{started}"
    );
}

#[gpui::test]
fn code_that_exits_with_another_code_fails_the_operation(cx: &mut TestAppContext) {
    let failures = MockFailures {
        code_fails: true,
        ..MockFailures::default()
    };
    let mut app = TestApp::with(cx, demo(CHANGES_ALLOWED, failures));
    let (_, id) = followed(ask(
        &mut app,
        python("a100-7f3a", "raise RuntimeError", true),
    ));
    let failed = run_to_end(&mut app, &id);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["exit_code"], 1);
    assert_eq!(failed["error"]["kind"], "code_failed");
    assert_eq!(failed["error"]["params"]["exit_code"], "1");
    assert_eq!(failed["error"]["next_step"], "view_log");
    assert!(
        failed["output"]
            .as_str()
            .is_some_and(|output| output.ends_with("RuntimeError: simulated failure\n")),
        "the traceback is in the output: {failed}"
    );
}

#[gpui::test]
fn cancelling_stops_the_code_and_ends_the_operation_as_cancelled(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, demo(CHANGES_ALLOWED, MockFailures::default()));
    let (_, id) = followed(ask(&mut app, python("a100-7f3a", "train()", true)));
    app.settle();
    app.advance(CODE_POLL);
    let preview = data(ask(&mut app, cancel(&id, false)));
    assert_eq!(preview["preview"]["operation"]["id"], id.as_str());
    assert_eq!(preview["preview"]["operation"]["kind"], "exec");
    assert_eq!(
        now(&mut app, &id)["cancelling"],
        false,
        "a preview stops nothing"
    );

    let (cancelling, _) = followed(ask(&mut app, cancel(&id, true)));
    assert_eq!(cancelling["state"], "running");
    assert_eq!(cancelling["cancelling"], true);
    let notice = toast_text(&mut app, keys::CTL_STOPPING_CODE_TOAST, "a100-7f3a");
    assert!(app.toasts().contains(&notice));
    let (again, _) = followed(ask(&mut app, cancel(&id, true)));
    assert_eq!(again["cancelling"], true, "a second cancel changes nothing");
    assert_eq!(
        app.toasts()
            .iter()
            .filter(|toast| **toast == notice)
            .count(),
        1
    );

    // Stopped without waiting for the next tick, then read once more.
    app.settle();
    let ended = now(&mut app, &id);
    assert_eq!(ended["state"], "cancelled", "{ended}");
    assert_eq!(ended["cancelling"], false);
    assert_eq!(ended["error"], Value::Null);
    assert_eq!(ended["exit_code"], Value::Null, "it was ended");
    let read_last = format!("[mock] running for {} s\n", CODE_POLL.as_secs());
    assert!(
        ended["output"]
            .as_str()
            .is_some_and(|output| output.ends_with(&read_last)),
        "what it wrote is kept: {ended}"
    );
    assert_eq!(activity(&mut app), serde_json::json!([]));
    assert_eq!(
        refusal(ask(&mut app, cancel(&id, true))),
        Code::OperationEnded
    );
}

#[gpui::test]
fn code_whose_runtime_stops_fails_with_it(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, demo(CHANGES_ALLOWED, MockFailures::default()));
    let (_, id) = followed(ask(&mut app, python("t4-91c2", "train()", true)));
    app.settle();
    followed(ask(
        &mut app,
        Command::Stop(StopArgs {
            runtime: "t4-91c2".into(),
            account: None,
            yes: true,
        }),
    ));
    app.settle();
    let failed = run_to_end(&mut app, &id);
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["error"]["kind"], "session_gone");
}

#[gpui::test]
fn code_is_refused_where_it_cannot_run(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, demo(CHANGES_ALLOWED, MockFailures::default()));
    let endpoint = data(ask(&mut app, Command::Sessions))["runtimes"]
        .as_array()
        .expect("listed")
        .iter()
        .find(|runtime| runtime["id"]["name"].is_null())
        .and_then(|runtime| runtime["id"]["endpoint"].as_str())
        .expect("the runtime opened in the browser")
        .to_owned();
    let too_long = "#".repeat(MAX_CODE_BYTES + 1);
    for (command, code) in [
        (python(&endpoint, "print(1)", false), Code::UnnamedRuntime),
        (
            python("cpu-0b5e", "print(1)", false),
            Code::AccountNotActive,
        ),
        (python("nope", "print(1)", false), Code::NoSuchRuntime),
        (python("a100-7f3a", " \n", false), Code::InvalidRequest),
        (python("a100-7f3a", &too_long, true), Code::InvalidRequest),
    ] {
        assert_eq!(refusal(ask(&mut app, command.clone())), code, "{command:?}");
    }

    let mut running = Vec::new();
    for _ in 0..RUNNING_CODE_LIMIT {
        running.push(followed(ask(&mut app, python("a100-7f3a", "train()", true))).1);
    }
    assert_eq!(
        refusal(ask(&mut app, python("t4-91c2", "print(1)", false))),
        Code::CodeLimitReached,
        "refused, not queued"
    );
    app.settle();
    followed(ask(&mut app, cancel(&running[0], true)));
    app.settle();
    assert_eq!(now(&mut app, &running[0])["state"], "cancelled");
    assert!(ask(&mut app, python("t4-91c2", "print(1)", true)).ok);
}

#[gpui::test]
fn code_is_refused_on_a_runtime_the_app_cannot_reach_by_name(cx: &mut TestAppContext) {
    // One a user started with the Colab CLI goes by its name there, which only the CLI's own
    // state knows; one the CLI started before its account was added keeps a session name this
    // app would not have given, which it does not pass to the CLI.
    let mut scenario = MockScenario::outside();
    scenario.runtimes.push(MockRuntime {
        account: 0,
        name: Some("training run".into()),
        cli_name: None,
        accelerator: Accelerator::A100,
        managed: false,
        run: None,
    });
    let mut app = TestApp::with(
        cx,
        Options {
            config: ConfigDir::TempWith(CHANGES_ALLOWED.into()),
            ..Options::scenario(scenario)
        },
    );
    for runtime in ["finetune", "training run"] {
        for yes in [false, true] {
            assert_eq!(
                refusal(ask(&mut app, python(runtime, "print(1)", yes))),
                Code::UnnamedRuntime,
                "{runtime}, yes: {yes}"
            );
        }
    }
    app.settle();
    assert_eq!(activity(&mut app), serde_json::json!([]), "nothing started");
}

#[gpui::test]
fn running_code_is_a_change_the_user_allows(cx: &mut TestAppContext) {
    let mut app = TestApp::with(cx, demo(ALLOWED, MockFailures::default()));
    for yes in [false, true] {
        assert_eq!(
            refusal(ask(&mut app, python("a100-7f3a", "print(1)", yes))),
            Code::ChangesOff
        );
    }
    app.settle();
    assert!(app.toasts().is_empty());
    assert_eq!(activity(&mut app), serde_json::json!([]));
}
