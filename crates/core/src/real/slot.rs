//! The credential slot lock of the [module doc](super): shared by CLI operations, held alone
//! while accounts change.

use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind, Result};

#[derive(Default)]
struct SlotState {
    readers: u32,
    writer: bool,
}

#[derive(Default)]
pub(super) struct SlotLock {
    state: Mutex<SlotState>,
    cv: Condvar,
}

pub(super) struct ReadGuard(Arc<SlotLock>);
pub(super) struct WriteGuard(Arc<SlotLock>);

impl Drop for ReadGuard {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        s.readers -= 1;
        self.0.cv.notify_all();
    }
}

impl Drop for WriteGuard {
    fn drop(&mut self) {
        let mut s = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
        s.writer = false;
        self.0.cv.notify_all();
    }
}

pub(super) fn slot_read(lock: &Arc<SlotLock>, timeout: Duration) -> Result<ReadGuard> {
    let deadline = Instant::now() + timeout;
    let mut s = lock.state.lock().unwrap_or_else(|e| e.into_inner());
    while s.writer {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::new(ErrorKind::Busy).detail("an account change is in progress"));
        }
        s = lock
            .cv
            .wait_timeout(s, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    s.readers += 1;
    Ok(ReadGuard(lock.clone()))
}

pub(super) fn slot_write(lock: &Arc<SlotLock>, timeout: Duration) -> Result<WriteGuard> {
    let deadline = Instant::now() + timeout;
    let mut s = lock.state.lock().unwrap_or_else(|e| e.into_inner());
    while s.writer || s.readers > 0 {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Error::new(ErrorKind::Busy)
                .detail("Colab operations are running on the active account"));
        }
        s = lock
            .cv
            .wait_timeout(s, left)
            .unwrap_or_else(|e| e.into_inner())
            .0;
    }
    s.writer = true;
    Ok(WriteGuard(lock.clone()))
}
