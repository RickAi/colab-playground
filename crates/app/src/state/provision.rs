//! New session: the form (pre-filled from `Defaults`, every value overridable for this one
//! session) and the live progress of each start. Several starts can run at once, each with its
//! own Cancel, which leaves no billed runtime behind (core releases any VM it allocated).
//!
//! The same progress model serves a plugin run that provisions its own session.

use std::time::{Duration, SystemTime};

use colab_playground_core::{
    Error, ErrorKind,
    allocations::being_started,
    backend::accelerator_prefix,
    provision::{ProvisionEvent, ProvisionOutcome, ProvisionSpec},
};
use gpui::{Context, ScrollHandle};

use super::{AppState, InputSlot, Op, Overlay};
use crate::i18n::{keys, tr_args};

#[derive(Clone, Debug, PartialEq)]
pub enum ProvisionPhase {
    Editing,
    /// Asking Colab for a runtime (see the events).
    Running,
    Ready(ProvisionOutcome),
    Failed(Error),
    /// Cancelled; nothing is left running.
    Cancelled,
}

/// How long a request for a runtime may go unanswered before the progress says so. An answered
/// request takes up to about 30 s, and Colab's own "unavailable" reply comes at about 30 s too.
pub const SLOW_ANSWER: Duration = Duration::from_secs(60);

/// Adds `event` to the steps of a start. A wait for a free machine keeps only its latest
/// answer: the answer before and the request it repeated give way to it, so a long wait stays
/// a few steps.
pub fn push_step(steps: &mut Vec<ProvisionEvent>, event: ProvisionEvent) {
    if matches!(event, ProvisionEvent::WaitingForCapacity { .. })
        && matches!(
            steps.as_slice(),
            [
                ..,
                ProvisionEvent::WaitingForCapacity { .. },
                ProvisionEvent::Allocating { .. }
            ]
        )
    {
        steps.truncate(steps.len() - 2);
    }
    steps.push(event);
}

/// What provisioning reported so far, folded into what the progress view shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProvisionProgress {
    /// Every event in order, a wait for a free machine as its latest answer ([`push_step`]).
    pub events: Vec<ProvisionEvent>,
    /// By the backend's clock.
    pub latest_at: Option<SystemTime>,
}

impl ProvisionProgress {
    pub fn push(&mut self, event: ProvisionEvent, at: Option<SystemTime>) {
        push_step(&mut self.events, event);
        self.latest_at = at;
    }

    /// `colab new` waits two minutes for an answer before it gives up, so this can grow that
    /// long while the latest event is still `Allocating`.
    pub fn unanswered_for(&self, now: SystemTime) -> Option<Duration> {
        if !matches!(self.last(), Some(ProvisionEvent::Allocating { .. })) {
            return None;
        }
        let waited = now.duration_since(self.latest_at?).ok()?;
        (waited >= SLOW_ANSWER).then_some(waited)
    }

    /// `(attempt, of)` of the latest attempt.
    pub fn attempt(&self) -> Option<(u32, u32)> {
        self.events.iter().rev().find_map(|event| match event {
            ProvisionEvent::Allocating {
                attempt,
                max_attempts,
            } => Some((*attempt, *max_attempts)),
            _ => None,
        })
    }

    pub fn last(&self) -> Option<&ProvisionEvent> {
        self.events.last()
    }

    /// The latest answer that no machine is free, while provisioning still waits for one.
    pub fn waiting(&self) -> Option<&ProvisionEvent> {
        self.events
            .iter()
            .rev()
            .find(|event| !matches!(event, ProvisionEvent::Allocating { .. }))
            .filter(|event| matches!(event, ProvisionEvent::WaitingForCapacity { .. }))
    }

    /// The events in the order the progress list shows them. A wait for a free machine is one
    /// line, its latest answer, in place of the request it began with and the requests it
    /// repeated; the request Colab gave a machine to follows it.
    pub fn shown(&self) -> Vec<&ProvisionEvent> {
        let mut shown: Vec<&ProvisionEvent> = Vec::new();
        let mut asking = None;
        for event in &self.events {
            let waiting = matches!(
                shown.last(),
                Some(ProvisionEvent::WaitingForCapacity { .. })
            );
            match event {
                ProvisionEvent::WaitingForCapacity { .. } => {
                    shown.pop_if(|last| {
                        matches!(
                            last,
                            ProvisionEvent::WaitingForCapacity { .. }
                                | ProvisionEvent::Allocating { .. }
                        )
                    });
                    shown.push(event);
                }
                ProvisionEvent::Allocating { .. } if waiting => asking = Some(event),
                ProvisionEvent::Allocated { .. } if waiting => {
                    shown.extend(asking.take());
                    shown.push(event);
                }
                _ => shown.push(event),
            }
        }
        shown
    }
}

#[derive(Clone, Debug)]
pub struct NewSession {
    pub spec: ProvisionSpec,
    pub phase: ProvisionPhase,
    pub progress: ProvisionProgress,
    /// New on each opening and reset when a failed or cancelled attempt is edited again, so the
    /// form shows from the top.
    pub scroll: ScrollHandle,
    /// The name the form made up last. An empty name field starts the session under it, and
    /// it is the only text in the field that the next one replaces.
    suggested_name: String,
}

/// A runtime being started, or a start that failed while its progress was hidden and that the
/// user has not seen yet.
#[derive(Clone, Debug)]
pub struct Start {
    /// Its key in `Op::Provision`.
    pub id: u64,
    pub session: NewSession,
    /// The command-line operation that follows it.
    pub(super) operation: Option<String>,
}

impl AppState {
    /// What the New session dialog shows: the start it was opened on, or else the form. Also
    /// while the dialog is hidden and that start goes on.
    pub fn new_session(&self) -> Option<&NewSession> {
        match self.shown_start {
            Some(id) => self.start(id).map(|start| &start.session),
            None => self.new_session.as_ref(),
        }
    }

    /// The starts under way, oldest first, and those that failed while their progress was
    /// hidden.
    pub fn starts(&self) -> &[Start] {
        &self.starts
    }

    pub fn start(&self, id: u64) -> Option<&Start> {
        self.starts.iter().find(|start| start.id == id)
    }

    fn start_mut(&mut self, id: u64) -> Option<&mut Start> {
        self.starts.iter_mut().find(|start| start.id == id)
    }

    /// The start the New session dialog shows instead of the form, if it shows one.
    pub fn shown_start(&self) -> Option<u64> {
        self.shown_start
    }

    /// Whether a runtime is being started, from the dialog or the command line.
    pub fn is_provisioning(&self) -> bool {
        self.ops.any_of(|op| matches!(op, Op::Provision(_)))
    }

    /// Whether a start under `name` is under way, so another one under it would be refused.
    pub(super) fn is_being_started(&self, name: &str) -> bool {
        self.starts.iter().any(|start| {
            start.session.phase == ProvisionPhase::Running && start.session.spec.name == name
        })
    }

    /// The mock's clock in demo mode and tests, never the wall clock.
    pub fn backend_now(&self) -> Option<SystemTime> {
        self.backend.as_ref().ok().map(|backend| backend.now())
    }

    /// Opens the form, also while other runtimes are being started.
    pub fn open_new_session(&mut self, cx: &mut Context<Self>) {
        self.shown_start = None;
        self.forget_finished_starts();
        let defaults = self.defaults().clone();
        let spec = defaults.provision_spec(String::new());
        self.new_session = Some(NewSession {
            spec,
            phase: ProvisionPhase::Editing,
            progress: ProvisionProgress::default(),
            scroll: ScrollHandle::new(),
            suggested_name: String::new(),
        });
        self.overlay = Some(Overlay::NewSession);
        // Whatever an earlier opening left in the field is not a name typed for this one.
        self.set_input(InputSlot::SessionName, String::new());
        self.suggest_session_name(cx);
        cx.notify();
    }

    /// Opens the dialog on start `id`: its progress with Cancel and Hide, or how it ended.
    pub fn show_start(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.start(id).is_none() {
            return;
        }
        self.new_session = None;
        self.shown_start = Some(id);
        self.forget_finished_starts();
        self.overlay = Some(Overlay::NewSession);
        cx.notify();
    }

    /// Makes a name with the prefix of the hardware the form has chosen. An empty name field
    /// starts the session under it, and the field shows it unless the user typed another.
    fn suggest_session_name(&mut self, cx: &mut Context<Self>) {
        let Some(session) = &self.new_session else {
            return;
        };
        let accelerator = session.spec.accelerator;
        let prefix = accelerator_prefix(accelerator);
        self.run_backend(
            Op::SessionName,
            cx,
            move |backend, _| Ok(backend.new_session_name(Some(&prefix))),
            move |state, result, cx| {
                let Some(session) = &mut state.new_session else {
                    return;
                };
                if session.phase != ProvisionPhase::Editing {
                    return;
                }
                // The hardware changed while this name was made (a request made meanwhile
                // was ignored).
                if session.spec.accelerator != accelerator {
                    state.suggest_session_name(cx);
                    return;
                }
                if let Ok(name) = result {
                    session.spec.name = name.clone();
                    let replaces = std::mem::replace(&mut session.suggested_name, name.clone());
                    state.offer_input(InputSlot::SessionName, replaces, name);
                    cx.notify();
                }
            },
        );
    }

    pub fn edit_new_session(
        &mut self,
        edit: impl FnOnce(&mut ProvisionSpec),
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = &mut self.new_session
            && session.phase == ProvisionPhase::Editing
        {
            let accelerator = session.spec.accelerator;
            edit(&mut session.spec);
            if !session.spec.accelerator.is_gpu() {
                session.spec.min_vram_mib = None;
            }
            if session.spec.accelerator != accelerator {
                self.suggest_session_name(cx);
            }
            cx.notify();
        }
    }

    pub fn start_provision(&mut self, name: String, cx: &mut Context<Self>) {
        // Started again from a start that failed or was cancelled: with its values.
        if let Some(id) = self.shown_start
            && !self.reopen_as_form(id)
        {
            return;
        }
        let Some(session) = &mut self.new_session else {
            return;
        };
        if session.phase != ProvisionPhase::Editing
            && !matches!(
                session.phase,
                ProvisionPhase::Failed(_) | ProvisionPhase::Cancelled
            )
        {
            return;
        }
        let name = name.trim();
        // Not the name already in the spec: after a failed attempt that is the one typed for it.
        session.spec.name = if name.is_empty() {
            session.suggested_name.clone()
        } else {
            name.to_owned()
        };
        if let Err(error) = session.spec.validate() {
            session.phase = ProvisionPhase::Failed(error);
            cx.notify();
            return;
        }
        let name = session.spec.name.clone();
        if self.is_being_started(&name) {
            if let Some(session) = &mut self.new_session {
                session.phase = ProvisionPhase::Failed(being_started(&name));
            }
            cx.notify();
            return;
        }
        let Some(mut session) = self.new_session.take() else {
            return;
        };
        session.phase = ProvisionPhase::Running;
        session.progress = ProvisionProgress::default();
        let id = self.add_start(session, None);
        self.shown_start = Some(id);
        self.run_provision(id, cx);
    }

    /// Starts a runtime from `spec` the way the dialog's Start does, for the command-line
    /// operation `operation`. The dialog stays as it is: the Sessions page shows the progress
    /// with Cancel, as for a start whose dialog was hidden.
    pub(super) fn start_provision_for(
        &mut self,
        spec: ProvisionSpec,
        operation: String,
        cx: &mut Context<Self>,
    ) {
        let session = NewSession {
            suggested_name: spec.name.clone(),
            spec,
            phase: ProvisionPhase::Running,
            progress: ProvisionProgress::default(),
            scroll: ScrollHandle::new(),
        };
        let id = self.add_start(session, Some(operation));
        self.run_provision(id, cx);
    }

    fn add_start(&mut self, session: NewSession, operation: Option<String>) -> u64 {
        self.next_start += 1;
        let id = self.next_start;
        self.starts.push(Start {
            id,
            session,
            operation,
        });
        id
    }

    /// Provisions start `id`'s spec.
    fn run_provision(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(start) = self.start(id) else {
            return;
        };
        let spec = start.session.spec.clone();
        self.run_backend_streaming(
            Op::Provision(id),
            cx,
            move |backend, events, cancel| backend.provision(spec, events, cancel),
            move |state, event, cx| {
                let at = state.backend_now();
                if let Some(operation) = state.start(id).and_then(|start| start.operation.clone()) {
                    state.operation_progress(&operation, &event);
                }
                if let Some(start) = state.start_mut(id) {
                    start.session.progress.push(event, at);
                    cx.notify();
                }
            },
            move |state, result, cx| {
                if let Some(operation) = state.start(id).and_then(|start| start.operation.clone()) {
                    state.operation_ended(&operation, result.as_ref().map(Some));
                }
                if let Ok(outcome) = &result {
                    let name = outcome.name.clone();
                    let msg = tr_args(cx, keys::PROVISION_READY_TOAST, &[("name", &name)]);
                    let detail = match &outcome.hardware.gpu {
                        Some(gpu) => format!("{msg}（{gpu}）"),
                        None => msg.to_string(),
                    };
                    crate::platform::notify_ready("Colab Playground", &detail);
                    state.toast_done(msg, cx);
                    state.count_ready(cx);
                }
                if let Some(start) = state.start_mut(id) {
                    start.session.phase = match result {
                        Ok(outcome) => ProvisionPhase::Ready(outcome),
                        Err(error) if error.is(ErrorKind::Cancelled) => ProvisionPhase::Cancelled,
                        Err(error) => ProvisionPhase::Failed(error),
                    };
                }
                state.forget_finished_starts();
                state.after_runtime_change(cx);
                state.continue_stop_all(cx);
                cx.notify();
            },
        );
        cx.notify();
    }

    /// Cancels the start the dialog shows.
    pub fn cancel_provision(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.shown_start {
            self.cancel_start(id, cx);
        }
    }

    /// Asks start `id` to stop; it releases any VM it allocated before returning.
    pub fn cancel_start(&mut self, id: u64, cx: &mut Context<Self>) {
        self.ops.cancel(Op::Provision(id));
        cx.notify();
    }

    /// Cancels every start, as "Stop all" before quitting does.
    pub(super) fn cancel_starts(&self) {
        for start in &self.starts {
            self.ops.cancel(Op::Provision(start.id));
        }
    }

    /// Whether the start the dialog shows was cancelled and is still winding down.
    pub fn is_cancelling_provision(&self) -> bool {
        self.shown_start
            .is_some_and(|id| self.is_cancelling_start(id))
    }

    /// Whether start `id` was cancelled and is still winding down.
    pub fn is_cancelling_start(&self, id: u64) -> bool {
        self.ops.is_cancelling(Op::Provision(id))
    }

    /// Closes the dialog. A start it showed goes on behind its card on the Sessions page while
    /// it runs, and is done with once it ended; the form is dropped.
    pub fn close_new_session(&mut self, cx: &mut Context<Self>) {
        if matches!(self.overlay, Some(Overlay::NewSession)) {
            self.overlay = None;
        }
        match self.shown_start.take() {
            Some(id) => self
                .starts
                .retain(|start| start.id != id || start.session.phase == ProvisionPhase::Running),
            None => self.new_session = None,
        }
        self.forget_finished_starts();
        cx.notify();
    }

    /// Takes a start that failed while its progress was hidden off the Sessions page.
    pub fn dismiss_start(&mut self, id: u64, cx: &mut Context<Self>) {
        self.starts
            .retain(|start| start.id != id || start.session.phase == ProvisionPhase::Running);
        if self.shown_start == Some(id) && self.start(id).is_none() {
            self.shown_start = None;
        }
        cx.notify();
    }

    /// Back to the form after a failure or cancel, with the same values.
    pub fn edit_again(&mut self, cx: &mut Context<Self>) {
        match self.shown_start {
            Some(id) => {
                if !self.reopen_as_form(id) {
                    return;
                }
            }
            None => {
                let Some(session) = &mut self.new_session else {
                    return;
                };
                if !matches!(
                    session.phase,
                    ProvisionPhase::Failed(_) | ProvisionPhase::Cancelled
                ) {
                    return;
                }
                session.phase = ProvisionPhase::Editing;
                session.progress = ProvisionProgress::default();
                session.scroll.set_offset(gpui::Point::default());
            }
        }
        if let Some(session) = &self.new_session {
            let name = session.spec.name.clone();
            self.set_input(InputSlot::SessionName, name);
        }
        cx.notify();
    }

    /// Turns start `id`, which failed or was cancelled, back into the form with its values.
    /// False when it is not such a start.
    fn reopen_as_form(&mut self, id: u64) -> bool {
        let Some(index) = self.starts.iter().position(|start| {
            start.id == id
                && matches!(
                    start.session.phase,
                    ProvisionPhase::Failed(_) | ProvisionPhase::Cancelled
                )
        }) else {
            return false;
        };
        let start = self.starts.remove(index);
        self.new_session = Some(NewSession {
            phase: ProvisionPhase::Editing,
            progress: ProvisionProgress::default(),
            // A new one shows the form from the top.
            scroll: ScrollHandle::new(),
            ..start.session
        });
        self.shown_start = None;
        true
    }

    /// Drops the starts that the dialog does not show and that ended with a runtime, which the
    /// Sessions page lists now, or by a cancel, which leaves nothing. A failed one stays until
    /// the user has seen why.
    fn forget_finished_starts(&mut self) {
        let shown = self.shown_start;
        self.starts.retain(|start| {
            Some(start.id) == shown
                || !matches!(
                    start.session.phase,
                    ProvisionPhase::Ready(_) | ProvisionPhase::Cancelled
                )
        });
    }
}

/// The session cap on the active account, when it is reached.
#[derive(Clone, Debug, PartialEq)]
pub struct LimitReached {
    /// `max_concurrent_sessions` (this app's own setting).
    pub limit: u32,
    pub email: Option<String>,
    /// What counts: the runtimes this app can address by name (it started them), and the
    /// starts under way.
    pub counted: Vec<String>,
}

impl AppState {
    /// The session cap, checked before anything is asked of Colab (core still enforces it).
    /// Like core, it counts named runtimes on the active account and the starts under way;
    /// runtimes opened elsewhere do not count.
    pub fn session_limit_reached(&self) -> Option<LimitReached> {
        let counted = self.counted_toward_limit()?;
        let limit = self.defaults().max_concurrent_sessions.max(1);
        (counted.len() as u32 >= limit).then(|| LimitReached {
            limit,
            email: self.active_email(),
            counted,
        })
    }

    /// The names that count against the session limit, each once: a start whose runtime is
    /// listed already is that runtime. `None` while the runtimes are not listed.
    pub(super) fn counted_toward_limit(&self) -> Option<Vec<String>> {
        let view = self.runtimes().ready()?;
        let mut counted: Vec<String> = view
            .runtimes
            .iter()
            .filter(|r| r.on_active_account)
            .filter_map(|r| r.id.name.clone())
            .collect();
        for start in &self.starts {
            let name = &start.session.spec.name;
            if start.session.phase == ProvisionPhase::Running && !counted.contains(name) {
                counted.push(name.clone());
            }
        }
        Some(counted)
    }

    /// Opens Settings with the session limit called out at the top.
    pub fn open_limit_setting(&mut self, cx: &mut Context<Self>) {
        self.close_overlay(cx);
        self.new_session = None;
        self.navigate(crate::route::Route::Settings, cx);
        self.settings_focus = Some(super::SettingsFocus::Limit);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use colab_playground_core::{provision::ProvisionEvent, sessions::Accelerator};

    use super::{ProvisionProgress, SLOW_ANSWER};

    fn asking(at: SystemTime) -> ProvisionProgress {
        let mut progress = ProvisionProgress::default();
        progress.push(
            ProvisionEvent::Allocating {
                attempt: 1,
                max_attempts: 3,
            },
            Some(at),
        );
        progress
    }

    #[test]
    fn an_unanswered_request_counts_from_the_ask_once_it_is_overdue() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let progress = asking(at);
        assert_eq!(progress.unanswered_for(at + Duration::from_secs(30)), None);
        assert_eq!(progress.unanswered_for(at + SLOW_ANSWER), Some(SLOW_ANSWER));
        let later = Duration::from_secs(3 * 60 + 20);
        assert_eq!(progress.unanswered_for(at + later), Some(later));
        assert_eq!(
            progress.unanswered_for(at - Duration::from_secs(5)),
            None,
            "a clock that went back"
        );
    }

    fn waited(refused: u32) -> ProvisionEvent {
        ProvisionEvent::WaitingForCapacity {
            attempt: 1,
            accelerator: Accelerator::G4,
            refused,
            waited: Duration::from_secs(u64::from(refused) * 50),
            max_wait: Duration::from_secs(1800),
        }
    }

    fn names(events: &[&ProvisionEvent]) -> Vec<String> {
        events
            .iter()
            .map(|event| match event {
                ProvisionEvent::Allocating { .. } => "asking".to_owned(),
                ProvisionEvent::WaitingForCapacity { refused, .. } => format!("waited {refused}"),
                ProvisionEvent::Allocated { .. } => "allocated".to_owned(),
                other => format!("{other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_wait_for_a_free_machine_reads_as_one_line() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut progress = asking(at);
        for refused in 1..=3 {
            progress.push(waited(refused), Some(at));
            assert_eq!(names(&progress.shown()), [format!("waited {refused}")]);
            assert!(progress.waiting().is_some());
            progress.push(
                ProvisionEvent::Allocating {
                    attempt: 1,
                    max_attempts: 3,
                },
                Some(at),
            );
            assert_eq!(names(&progress.shown()), [format!("waited {refused}")]);
            assert!(
                progress.waiting().is_some(),
                "a repeated request still waits"
            );
        }
        assert_eq!(
            progress.events.len(),
            3,
            "the request that began it, the latest answer and the request out now"
        );
        progress.push(ProvisionEvent::Allocated { attempt: 1 }, Some(at));
        assert_eq!(
            names(&progress.shown()),
            ["waited 3", "asking", "allocated"]
        );
        assert!(progress.waiting().is_none());
    }

    #[test]
    fn an_answer_or_an_unknown_time_ends_the_count() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let late = at + Duration::from_secs(600);
        let mut answered = asking(at);
        answered.push(ProvisionEvent::Allocated { attempt: 1 }, Some(at));
        assert_eq!(answered.unanswered_for(late), None, "probing the hardware");
        let mut untimed = asking(at);
        untimed.latest_at = None;
        assert_eq!(untimed.unanswered_for(late), None);
        assert_eq!(ProvisionProgress::default().unanswered_for(late), None);
    }
}
