//! Starts that ask Colab for a runtime at the same time.
//!
//! A runtime that a start got is listed without a name (`[?]`) until that start's `colab new`
//! returns: the CLI records it only once it has the runtime. A start whose `colab new` failed
//! releases the unnamed runtimes that turned up while it asked, as they may be what its request
//! got after all. Were another start's request open then, its runtime would look the same. So a
//! start looks for what it left only while no request is open, and waits for the open ones to
//! return. The requests themselves run side by side.

use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use crate::clock::CancelToken;
use crate::error::{Error, Result};
use crate::provision::SessionLimit;

/// How often a request that waits for a cleanup looks whether it was cancelled.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// The session limit of a start of `name` while the starts named in `starting` are under way,
/// or why it cannot begin: the CLI records a name only once it has the runtime, and a second
/// record under that name would leave the first runtime without one.
pub fn starting_limit(
    starting: &[String],
    limit: SessionLimit,
    name: &str,
) -> Result<SessionLimit> {
    if starting.iter().any(|other| other == name) {
        return Err(being_started(name));
    }
    Ok(SessionLimit {
        starting: starting.to_vec(),
        ..limit
    })
}

/// Why a start of `name` cannot begin while another start of that name is under way.
pub fn being_started(name: &str) -> Error {
    Error::invalid("name", "a session with this name is being started already").with("value", name)
}

/// One per backend: starts run only on the active account, which does not change while one runs.
#[derive(Default)]
pub struct AllocationGate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    open: u32,
    cleaning: bool,
    /// Cleanups waiting for the open requests to return. New requests wait behind them, so a
    /// start that keeps asking cannot hold another start's cleanup off.
    waiting: u32,
}

/// A request for a runtime that is open.
pub struct OpenRequest<'a>(&'a AllocationGate);

/// A failed start looking for what its request left, with no request open.
pub struct Cleanup<'a>(&'a AllocationGate);

impl AllocationGate {
    /// Opens a request once no cleanup runs or waits. Cancelled while it waits, nothing was asked
    /// yet, so nothing is left to look for.
    pub fn open(&self, cancel: &CancelToken) -> Result<OpenRequest<'_>> {
        let mut state = self.lock();
        while state.cleaning || state.waiting > 0 {
            cancel.check()?;
            state = self
                .changed
                .wait_timeout(state, CANCEL_POLL)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        state.open += 1;
        Ok(OpenRequest(self))
    }

    /// A cleanup right away, when no request is open and no other cleanup runs.
    pub fn try_clean_up(&self) -> Option<Cleanup<'_>> {
        let mut state = self.lock();
        if state.cleaning || state.open > 0 {
            return None;
        }
        state.cleaning = true;
        Some(Cleanup(self))
    }

    /// Waits until no request is open and no other cleanup runs. It cannot be cancelled: what a
    /// failed request left bills until it is found.
    pub fn clean_up(&self) -> Cleanup<'_> {
        let mut state = self.lock();
        state.waiting += 1;
        while state.cleaning || state.open > 0 {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.waiting -= 1;
        state.cleaning = true;
        Cleanup(self)
    }

    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl Drop for OpenRequest<'_> {
    fn drop(&mut self) {
        self.0.lock().open -= 1;
        self.0.changed.notify_all();
    }
}

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        self.0.lock().cleaning = false;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::AllocationGate;
    use crate::clock::CancelToken;
    use crate::error::ErrorKind;

    /// Long enough for a thread that should be waiting to have got past the gate if it could.
    const BLOCKED_FOR: Duration = Duration::from_millis(300);
    const TOLD_WITHIN: Duration = Duration::from_secs(10);

    #[test]
    fn requests_run_side_by_side() {
        let gate = AllocationGate::default();
        let first = gate.open(&CancelToken::new()).expect("open");
        let second = gate
            .open(&CancelToken::new())
            .expect("a second one opens beside it");
        drop((first, second));
    }

    /// Until `ready` holds for the gate's state (another thread is about to get there).
    fn until(gate: &AllocationGate, ready: impl Fn(&super::GateState) -> bool) {
        let deadline = std::time::Instant::now() + TOLD_WITHIN;
        while !ready(&gate.lock()) {
            assert!(
                std::time::Instant::now() < deadline,
                "the gate never got there"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_cleanup_waits_for_the_open_requests_and_holds_new_ones_back() {
        let gate = AllocationGate::default();
        let open = gate.open(&CancelToken::new()).expect("open");
        let (cleaning, cleaned) = mpsc::channel();
        let (done, finish) = mpsc::channel::<()>();
        let (asked, answered) = mpsc::channel();
        std::thread::scope(|scope| {
            let gate = &gate;
            scope.spawn(move || {
                let cleanup = gate.clean_up();
                cleaning.send(()).unwrap();
                finish.recv().unwrap();
                drop(cleanup);
            });
            until(gate, |state| state.waiting == 1);
            scope.spawn(move || {
                let request = gate
                    .open(&CancelToken::new())
                    .expect("open after the cleanup");
                asked.send(()).unwrap();
                drop(request);
            });
            assert!(
                cleaned.recv_timeout(BLOCKED_FOR).is_err(),
                "no cleanup while a request is open"
            );
            assert!(
                answered.recv_timeout(BLOCKED_FOR).is_err(),
                "a waiting cleanup holds new requests back"
            );
            drop(open);
            cleaned.recv_timeout(TOLD_WITHIN).expect("the cleanup runs");
            assert!(
                answered.recv_timeout(BLOCKED_FOR).is_err(),
                "no request opens while it runs"
            );
            done.send(()).unwrap();
            answered
                .recv_timeout(TOLD_WITHIN)
                .expect("the request opens once the cleanup is done");
        });
    }

    #[test]
    fn a_request_waiting_for_a_cleanup_can_be_cancelled() {
        let gate = AllocationGate::default();
        let cleanup = gate.clean_up();
        let cancel = CancelToken::new();
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| gate.open(&cancel).map(drop));
            std::thread::sleep(BLOCKED_FOR);
            cancel.cancel();
            let result = waiting.join().expect("the thread ends");
            assert!(result.is_err_and(|e| e.kind == ErrorKind::Cancelled));
        });
        drop(cleanup);
        assert!(
            gate.open(&CancelToken::new()).is_ok(),
            "nothing is left held"
        );
    }
}
