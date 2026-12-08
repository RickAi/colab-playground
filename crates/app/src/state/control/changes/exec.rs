//! `exec`: code run on a runtime, followed until it ends.
//!
//! The code runs as a process of its own, followed with short backend calls, never inside one
//! `colab exec` that waits for it: the runtime's kernel runs one cell at a time, so code waiting
//! in it would hold up every other call to that runtime, the app's own included, and a long call
//! can end in a lost connection (`docs/COLAB_NOTES.md`, "`colab exec`"). So no thread of the app
//! waits on the code however long it runs, and the code does not depend on the app either: it
//! keeps running when the app quits, with its whole output in its folder on the runtime.

use std::time::Duration;

use colab_playground_core::{
    Error, ErrorKind,
    backend::{CodeLanguage, CodePoll, CodeRun, RuntimeRef},
    sessions::validate_session_name,
    vm::{CODE_OUTPUT, CODE_WORKDIR},
};
use gpui::Context;
use serde::Serialize;

use super::{Body, Kind, Operation, Preview, Refusal, TargetRuntime, unknown_operation};
use crate::{
    control::{CancelArgs, Code, ExecArgs, MAX_CODE_BYTES, OperationState},
    i18n::keys,
    state::{AppState, Op, control::RuntimeAnswer, key_of, runtime_label},
};

/// How long the app waits between two asks about code that runs.
pub const CODE_POLL: Duration = Duration::from_secs(5);
/// The most code the app follows at once: it asks about each every [`CODE_POLL`].
pub const RUNNING_CODE_LIMIT: usize = 4;
/// The end of the output that an operation keeps, in bytes. All of it stays on the runtime.
pub const OUTPUT_KEPT: usize = 64 * 1024;
/// Asks that follow each other without a wait while output is waiting to be read, so that code
/// which never stops writing is still asked about at the usual pace.
const READS_AT_ONCE: u32 = 8;
/// Asks in a row that fail before the operation fails with the last one's error.
const FAILED_ASKS: u32 = 5;

/// What an operation that runs code keeps.
pub(super) struct Exec {
    target: RuntimeRef,
    label: String,
    language: CodeLanguage,
    code_bytes: usize,
    /// Known once the code runs.
    run: Option<CodeRun>,
    /// The end of the output.
    output: String,
    /// Bytes of output left out before `output`.
    skipped: u64,
    /// Where the next read of the output starts.
    offset: u64,
    exit_code: Option<i32>,
    stop: Stop,
    failed_asks: u32,
    reads_at_once: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stop {
    No,
    /// A cancel was asked: the next ask stops the code.
    Asked,
    /// The code was stopped: it ends as cancelled once what it wrote is read.
    Done,
}

/// What follows an answer about the code.
#[derive(Debug, PartialEq)]
enum Next {
    /// The next ask waits for the next tick.
    Wait,
    /// The next ask goes at once.
    Now,
    End(Result<(), Error>),
}

impl Exec {
    fn new(target: RuntimeRef, label: String, language: CodeLanguage, code_bytes: usize) -> Self {
        Exec {
            target,
            label,
            language,
            code_bytes,
            run: None,
            output: String::new(),
            skipped: 0,
            offset: 0,
            exit_code: None,
            stop: Stop::No,
            failed_asks: 0,
            reads_at_once: 0,
        }
    }

    /// Takes what a poll read. The operation ends once the code has ended and its output is
    /// read, as far as [`READS_AT_ONCE`] reads go.
    fn polled(&mut self, result: Result<CodePoll, Error>) -> Next {
        let poll = match result {
            Ok(poll) => poll,
            // A cancel asked while this poll ran still goes out before a failure that cannot
            // pass ends the operation: the stop may still reach the code, and its answer tells
            // how the operation ends.
            Err(error) if self.stop == Stop::Asked && !passes(&error) => return Next::Now,
            Err(error) => return self.failed(error),
        };
        self.failed_asks = 0;
        self.keep(&poll);
        let more = poll.offset < poll.size && self.reads_at_once < READS_AT_ONCE;
        if more {
            self.reads_at_once += 1;
        }
        if poll.running {
            // A cancel that came while this poll ran stops the code without a wait.
            return if more || self.stop == Stop::Asked {
                Next::Now
            } else {
                Next::Wait
            };
        }
        self.exit_code = poll.exit_code;
        if more {
            return Next::Now;
        }
        Next::End(match (self.stop, poll.exit_code) {
            (Stop::Done, _) => Err(Error::new(ErrorKind::Cancelled)),
            (_, Some(0)) => Ok(()),
            (_, Some(code)) => Err(Error::new(ErrorKind::CodeFailed).with("exit_code", code)),
            (_, None) => Err(Error::new(ErrorKind::CodeFailed)
                .detail("it ended without an exit code: something on the runtime ended it")),
        })
    }

    /// Takes what a stop did; what the code wrote last is read next.
    fn stopped(&mut self, result: Result<bool, Error>) -> Next {
        match result {
            Ok(signalled) => {
                self.failed_asks = 0;
                // Not running any more: it ended on its own, and ends as it ended.
                self.stop = if signalled { Stop::Done } else { Stop::No };
                Next::Now
            }
            // The runtime is gone, and the code with it.
            Err(error) if error.is(ErrorKind::SessionGone) => {
                Next::End(Err(Error::new(ErrorKind::Cancelled)))
            }
            Err(error) => self.failed(error),
        }
    }

    /// An ask that failed is asked again at the next tick when the failure can pass, up to
    /// [`FAILED_ASKS`] in a row. The code may still run; the operation tells where its output is.
    fn failed(&mut self, error: Error) -> Next {
        self.failed_asks += 1;
        if passes(&error) && self.failed_asks < FAILED_ASKS {
            Next::Wait
        } else {
            Next::End(Err(error))
        }
    }

    /// Adds what a poll read to the end of the output that is kept. Output read after a part
    /// the poll left out does not follow what was kept before it, so it takes its place.
    fn keep(&mut self, poll: &CodePoll) {
        if poll.skipped > 0 {
            self.skipped = self.offset;
            self.output.clear();
        }
        self.offset = poll.offset;
        self.skipped += poll.skipped;
        self.output.push_str(&poll.output);
        if self.output.len() > OUTPUT_KEPT {
            let mut cut = self.output.len() - OUTPUT_KEPT;
            while !self.output.is_char_boundary(cut) {
                cut += 1;
            }
            self.output.drain(..cut);
            self.skipped += cut as u64;
        }
    }

    pub(super) fn cancelling(&self) -> bool {
        self.stop != Stop::No
    }

    pub(super) fn answer(&self) -> ExecAnswer<'_> {
        ExecAnswer {
            runtime: TargetRuntime {
                id: &self.target,
                label: &self.label,
            },
            language: self.language,
            code_bytes: self.code_bytes,
            output_file: self
                .run
                .as_ref()
                .map(|run| format!("{}/{CODE_OUTPUT}", run.dir)),
            output: &self.output,
            output_skipped_bytes: self.skipped,
            exit_code: self.exit_code,
        }
    }
}

/// Whether an ask that failed this way can go through when it is asked again.
fn passes(error: &Error) -> bool {
    matches!(
        error.kind,
        ErrorKind::ConnectionLost
            | ErrorKind::ExecTimeout
            | ErrorKind::Parse
            | ErrorKind::Busy
            | ErrorKind::Timeout
    )
}

/// What `exec` would run, and where.
#[derive(Serialize)]
pub(super) struct ExecPreview<'a> {
    runtime: RuntimeAnswer<'a>,
    language: CodeLanguage,
    code_bytes: usize,
    working_dir: &'static str,
}

#[derive(Serialize)]
pub(super) struct ExecAnswer<'a> {
    runtime: TargetRuntime<'a>,
    language: CodeLanguage,
    code_bytes: usize,
    /// All of the output, a file on the runtime; `null` until the code runs.
    output_file: Option<String>,
    /// The end of the output: standard output and standard error together, as written.
    output: &'a str,
    /// Bytes of output before `output` that the answer leaves out.
    output_skipped_bytes: u64,
    /// `null` while the code runs, and when it was ended without one.
    exit_code: Option<i32>,
}

/// The backend calls about operation `id`'s code: one at a time.
fn code_op(id: &str) -> Op {
    Op::Code(key_of(&id))
}

impl AppState {
    /// `exec`: runs code on a named runtime of the active account and follows it.
    pub(in crate::state::control) fn control_exec(
        &mut self,
        args: ExecArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        let runtime = self.runtime_on_active_account(&args.runtime, args.account.as_deref())?;
        let label = runtime_label(runtime);
        // The CLI reaches a runtime by its session name, and this app passes it only a name it
        // could have given itself. The label can be a name from the Colab CLI, which this app
        // cannot reach it by, and a session name the CLI took before its account was added can
        // hold what this app does not pass on, such as a space.
        let reachable = runtime
            .id
            .name
            .as_deref()
            .is_some_and(|name| validate_session_name(name).is_ok());
        if !reachable {
            return Err(Refusal::new(
                Code::UnnamedRuntime,
                format!(
                    "{label} has no session name this app can reach it by, which running code on \
                     it needs"
                ),
            ));
        }
        if args.code.trim().is_empty() {
            return Err(Refusal::new(
                Code::InvalidRequest,
                "there is no code to run",
            ));
        }
        if args.code.len() > MAX_CODE_BYTES {
            return Err(Refusal::new(
                Code::InvalidRequest,
                format!(
                    "the code is {} bytes, more than the {MAX_CODE_BYTES} that exec takes",
                    args.code.len()
                ),
            ));
        }
        if self.running_code() >= RUNNING_CODE_LIMIT {
            return Err(Refusal::new(
                Code::CodeLimitReached,
                format!(
                    "code runs in {RUNNING_CODE_LIMIT} operations already, as many as the app \
                     follows at once; wait for one to end, or cancel one"
                ),
            ));
        }
        if !args.yes {
            let preview = ExecPreview {
                runtime: self.runtime_answer(runtime),
                language: args.language,
                code_bytes: args.code.len(),
                working_dir: CODE_WORKDIR,
            };
            return Ok(self.reply(Body::Preview(Preview::Exec(preview))));
        }
        let target = runtime.id.clone();
        let email = runtime.account_email.clone();
        let started_at = self.backend_now();
        let exec = Exec::new(
            target.clone(),
            label.clone(),
            args.language,
            args.code.len(),
        );
        let id = self.operations.begin(|id| Operation {
            id,
            account: Some(target.account.clone()),
            email,
            started_at,
            ended_at: None,
            state: OperationState::Running,
            error: None,
            kind: Kind::Exec(exec),
        });
        log::info!("control: running code on {label} as operation {id}");
        let (language, code, follow) = (args.language, args.code, id.clone());
        self.run_backend(
            code_op(&id),
            cx,
            move |backend, cancel| backend.start_code(&target, language, &code, cancel),
            move |state, result, cx| state.code_started(&follow, result, cx),
        );
        self.toast_from_command_line(keys::CTL_RUNNING_CODE_TOAST, &[("name", &label)], cx);
        self.operation_reply(&id)
    }

    /// `cancel` of an operation that runs code: stops the code, and what it started in its
    /// process group.
    pub(super) fn control_cancel_exec(
        &mut self,
        args: CancelArgs,
        cx: &mut Context<Self>,
    ) -> Result<serde_json::Value, Refusal> {
        if !args.yes {
            let operation = self
                .operations
                .find(&args.id)
                .ok_or_else(|| unknown_operation(&args.id))?;
            let operation = self.operation_answer(operation);
            return Ok(self.reply(Body::Preview(Preview::Cancel { operation })));
        }
        // A second cancel changes nothing.
        if let Some(exec) = self.exec_mut(&args.id)
            && exec.stop == Stop::No
        {
            exec.stop = Stop::Asked;
            let label = exec.label.clone();
            log::info!("control: cancelling operation {}", args.id);
            self.code_next(&args.id, cx);
            self.toast_from_command_line(keys::CTL_STOPPING_CODE_TOAST, &[("name", &label)], cx);
            cx.notify();
        }
        self.operation_reply(&args.id)
    }

    /// How many operations run code now.
    pub(in crate::state::control) fn running_code(&self) -> usize {
        self.operations
            .list
            .iter()
            .filter(|operation| {
                operation.state == OperationState::Running
                    && matches!(operation.kind, Kind::Exec(_))
            })
            .count()
    }

    fn exec_mut(&mut self, id: &str) -> Option<&mut Exec> {
        match self.operations.find_mut(id) {
            Some(Operation {
                state: OperationState::Running,
                kind: Kind::Exec(exec),
                ..
            }) => Some(exec),
            _ => None,
        }
    }

    /// The code that operation `id` runs started, or could not be started.
    fn code_started(
        &mut self,
        id: &str,
        result: colab_playground_core::Result<CodeRun>,
        cx: &mut Context<Self>,
    ) {
        let run = match result {
            Ok(run) => run,
            Err(error) => {
                self.operation_ended(id, Err(&error));
                return;
            }
        };
        let Some(exec) = self.exec_mut(id) else {
            return;
        };
        exec.run = Some(run);
        let follow = id.to_owned();
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CODE_POLL).await;
                let following = this
                    .update(cx, |state, cx| state.code_tick(&follow, cx))
                    .unwrap_or(false);
                if !following {
                    break;
                }
            }
        })
        .detach();
        // Quick code has ended by the time a first read gets there.
        self.code_next(id, cx);
    }

    /// One tick of following operation `id`; false once it has ended.
    fn code_tick(&mut self, id: &str, cx: &mut Context<Self>) -> bool {
        let Some(exec) = self.exec_mut(id) else {
            return false;
        };
        exec.reads_at_once = 0;
        self.code_next(id, cx);
        true
    }

    /// Asks about operation `id`'s code, unless an ask about it is under way or the code has not
    /// started yet: a stop once a cancel was asked, else what it wrote and whether it runs.
    fn code_next(&mut self, id: &str, cx: &mut Context<Self>) {
        let op = code_op(id);
        if self.ops.is_running(op) {
            return;
        }
        let Some((run, stop, offset)) = self
            .exec_mut(id)
            .and_then(|exec| Some((exec.run.clone()?, exec.stop, exec.offset)))
        else {
            return;
        };
        let follow = id.to_owned();
        if stop == Stop::Asked {
            self.run_backend(
                op,
                cx,
                move |backend, cancel| backend.stop_code(&run, cancel),
                move |state, result, cx| {
                    let next = state.exec_mut(&follow).map(|exec| exec.stopped(result));
                    state.code_then(&follow, next, cx);
                },
            );
        } else {
            self.run_backend(
                op,
                cx,
                move |backend, cancel| backend.poll_code(&run, offset, cancel),
                move |state, result, cx| {
                    let next = state.exec_mut(&follow).map(|exec| exec.polled(result));
                    state.code_then(&follow, next, cx);
                },
            );
        }
    }

    fn code_then(&mut self, id: &str, next: Option<Next>, cx: &mut Context<Self>) {
        match next {
            Some(Next::Now) => self.code_next(id, cx),
            Some(Next::End(result)) => self.operation_ended(id, result.as_ref().map(|()| None)),
            Some(Next::Wait) | None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use colab_playground_core::{
        Error, ErrorKind,
        accounts::AccountId,
        backend::{CodeLanguage, CodePoll, RuntimeRef},
    };

    use super::{Exec, FAILED_ASKS, Next, OUTPUT_KEPT, READS_AT_ONCE, Stop};

    fn exec() -> Exec {
        let target = RuntimeRef {
            account: AccountId::new("ada").expect("an account id"),
            endpoint: "m-1".into(),
            name: Some("t4-1".into()),
        };
        Exec::new(target, "t4-1".into(), CodeLanguage::Python, 9)
    }

    fn read(output: &str, offset: u64, size: u64) -> CodePoll {
        CodePoll {
            output: output.into(),
            offset,
            size,
            running: true,
            ..CodePoll::default()
        }
    }

    fn ended(poll: CodePoll, exit_code: Option<i32>) -> CodePoll {
        CodePoll {
            running: false,
            exit_code,
            ..poll
        }
    }

    #[test]
    fn code_ends_with_its_exit_code_once_its_output_is_read() {
        let mut code = exec();
        assert_eq!(code.polled(Ok(read("one\n", 4, 4))), Next::Wait);
        assert_eq!(
            code.polled(Ok(ended(read("two\n", 8, 12), Some(0)))),
            Next::Now,
            "the rest is read before it ends"
        );
        assert_eq!(code.exit_code, Some(0), "known before then");
        assert_eq!(
            code.polled(Ok(ended(read("three\n", 12, 12), Some(0)))),
            Next::End(Ok(()))
        );
        assert_eq!(code.output, "one\ntwo\nthree\n");
        assert_eq!(code.offset, 12);

        let mut failing = exec();
        let Next::End(Err(error)) = failing.polled(Ok(ended(read("", 0, 0), Some(3)))) else {
            panic!("an exit code other than 0 fails it");
        };
        assert_eq!(error.kind, ErrorKind::CodeFailed);
        assert_eq!(error.params["exit_code"], "3");
        let Next::End(Err(error)) = exec().polled(Ok(ended(read("", 0, 0), None))) else {
            panic!("no exit code fails it");
        };
        assert_eq!(error.kind, ErrorKind::CodeFailed);
        assert!(!error.params.contains_key("exit_code"));
    }

    #[test]
    fn code_that_writes_without_end_is_still_read_at_the_usual_pace() {
        let mut code = exec();
        for _ in 0..READS_AT_ONCE {
            assert_eq!(code.polled(Ok(read("x\n", 2, 100))), Next::Now);
        }
        assert_eq!(code.polled(Ok(read("x\n", 2, 100))), Next::Wait);
        code.reads_at_once = 0;
        assert_eq!(code.polled(Ok(read("x\n", 2, 100))), Next::Now);
        code.reads_at_once = READS_AT_ONCE;
        assert_eq!(
            code.polled(Ok(ended(read("x\n", 2, 100), Some(0)))),
            Next::End(Ok(())),
            "a background process that keeps writing does not hold the end back"
        );
    }

    #[test]
    fn only_the_end_of_the_output_is_kept() {
        let mut code = exec();
        let long = "é".repeat(OUTPUT_KEPT / 2 + 1);
        code.polled(Ok(CodePoll {
            skipped: 10,
            ..read(&long, 5, 5)
        }));
        assert!(code.output.len() <= OUTPUT_KEPT);
        assert!(code.output.chars().all(|c| c == 'é'), "whole characters");
        assert_eq!(
            code.skipped,
            10 + (long.len() - code.output.len()) as u64,
            "what is left out is counted"
        );
    }

    #[test]
    fn a_cancel_asked_while_a_poll_fails_for_good_still_goes_out() {
        for (kind, end) in [
            // The runtime is gone, and the code with it.
            (ErrorKind::SessionGone, ErrorKind::Cancelled),
            // The stop cannot reach the code either, which may still run.
            (ErrorKind::AccountNotActive, ErrorKind::AccountNotActive),
        ] {
            let mut code = exec();
            code.stop = Stop::Asked;
            assert_eq!(
                code.polled(Err(Error::new(kind))),
                Next::Now,
                "{kind:?}: the stop goes out first"
            );
            assert_eq!(
                code.stopped(Err(Error::new(kind))),
                Next::End(Err(Error::new(end))),
                "{kind:?}"
            );
        }
        let mut code = exec();
        code.stop = Stop::Asked;
        assert_eq!(
            code.polled(Err(Error::new(ErrorKind::ConnectionLost))),
            Next::Wait,
            "one that can pass waits for the next tick, which sends the stop"
        );
    }

    #[test]
    fn output_read_after_a_part_left_out_takes_the_place_of_what_came_before() {
        let mut code = exec();
        code.polled(Ok(read("banner\n", 7, 7)));
        code.polled(Ok(CodePoll {
            skipped: 1000,
            ..read("tail\n", 1012, 1012)
        }));
        assert_eq!(code.output, "tail\n", "never the banner joined to the tail");
        assert_eq!(code.skipped, 1007, "all that comes before the tail");
        code.polled(Ok(read("more\n", 1017, 1017)));
        assert_eq!(code.output, "tail\nmore\n");
        assert_eq!(code.skipped, 1007);
    }

    #[test]
    fn a_cancel_stops_the_code_and_ends_it_as_cancelled() {
        let mut code = exec();
        code.stop = Stop::Asked;
        assert_eq!(
            code.polled(Ok(read("", 0, 0))),
            Next::Now,
            "a cancel during a poll stops it right after"
        );
        assert_eq!(code.stopped(Ok(true)), Next::Now);
        assert!(code.cancelling());
        assert_eq!(
            code.polled(Ok(ended(read("bye\n", 4, 4), None))),
            Next::End(Err(Error::new(ErrorKind::Cancelled)))
        );

        let mut done = exec();
        done.stop = Stop::Asked;
        assert_eq!(done.stopped(Ok(false)), Next::Now);
        assert!(!done.cancelling(), "it had ended on its own");
        assert_eq!(
            done.polled(Ok(ended(read("", 0, 0), Some(0)))),
            Next::End(Ok(()))
        );

        let mut gone = exec();
        gone.stop = Stop::Asked;
        assert_eq!(
            gone.stopped(Err(Error::new(ErrorKind::SessionGone))),
            Next::End(Err(Error::new(ErrorKind::Cancelled))),
            "the code went with the runtime"
        );
    }

    #[test]
    fn asks_that_fail_are_asked_again_a_few_times() {
        let mut code = exec();
        for _ in 1..FAILED_ASKS {
            assert_eq!(
                code.polled(Err(Error::new(ErrorKind::ConnectionLost))),
                Next::Wait
            );
        }
        assert_eq!(
            code.polled(Err(Error::new(ErrorKind::ConnectionLost))),
            Next::End(Err(Error::new(ErrorKind::ConnectionLost)))
        );
        let mut recovered = exec();
        recovered.polled(Err(Error::new(ErrorKind::ExecTimeout)));
        recovered.polled(Ok(read("", 0, 0)));
        assert_eq!(recovered.failed_asks, 0, "only failures in a row count");
        assert_eq!(
            exec().polled(Err(Error::new(ErrorKind::SessionGone))),
            Next::End(Err(Error::new(ErrorKind::SessionGone))),
            "a runtime that stopped ends it at once"
        );
        assert_eq!(
            exec().polled(Err(Error::new(ErrorKind::AccountNotActive))),
            Next::End(Err(Error::new(ErrorKind::AccountNotActive)))
        );
    }
}
