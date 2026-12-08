//! Adding an account: the Colab CLI's sign-in, with the credential slot held alone.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use crate::accounts::{Account, AccountId, auth_url_from_line, classify_login_failure};
use crate::backend::*;
use crate::cli::CliCommand;
use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::host::Stream;

use super::slot::{WriteGuard, slot_write};
use super::{Inner, RealBackend, SLOT_TIMEOUT};

struct RealLoginFlow {
    inner: Arc<Inner>,
    child: Option<crate::host::HostChild>,
    url: String,
    new_id: AccountId,
    finished: bool,
    _guard: WriteGuard,
}

impl RealBackend {
    /// [`Backend::begin_add_account`]: starts the CLI's sign-in with the credential slot held
    /// alone and returns the flow once the CLI prints the URL to open.
    pub(super) fn begin_login(&self, cancel: &CancelToken) -> Result<Box<dyn LoginFlow>> {
        if self.inner.login_active.swap(true, Ordering::SeqCst) {
            return Err(Error::new(ErrorKind::AddInProgress));
        }
        let start = || -> Result<Box<dyn LoginFlow>> {
            let guard = slot_write(&self.inner.slot, SLOT_TIMEOUT)?;
            for t in self.inner.tunnels.list() {
                let _ = self.inner.tunnels.close(t.id);
            }
            let helper = self.inner.helper()?;
            let status = helper.status(&self.inner.known(), cancel)?;
            if status.has_token && status.matches.is_none() {
                self.inner.adopt_locked(cancel)?;
            }
            helper.begin_add(&self.inner.known(), cancel)?;
            self.inner.st().active_known = false;
            let cli = self.inner.cli()?;
            let req = cli.request(None, &CliCommand::Whoami)?.stdin_pipe();
            let mut flow = RealLoginFlow {
                inner: self.inner.clone(),
                child: None,
                url: String::new(),
                new_id: AccountId::generate(),
                finished: false,
                _guard: guard,
            };
            let mut child = match self.inner.cfg.host.spawn(req) {
                Ok(c) => c,
                Err(e) => {
                    let _ = flow.rollback();
                    return Err(e);
                }
            };
            let deadline = Instant::now() + Duration::from_secs(90);
            let mut err = Vec::new();
            loop {
                if cancel.is_cancelled() {
                    flow.child = Some(child);
                    let _ = flow.rollback();
                    return Err(Error::cancelled());
                }
                match child.recv_line(Duration::from_millis(100)) {
                    Ok(l) => {
                        if let Some(url) = (l.stream == Stream::Stderr)
                            .then(|| auth_url_from_line(&l.text))
                            .flatten()
                        {
                            flow.url = url;
                            flow.child = Some(child);
                            return Ok(Box::new(flow));
                        }
                        err.push(l.text);
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                    Err(RecvTimeoutError::Timeout) => {}
                }
                if Instant::now() > deadline {
                    break;
                }
            }
            child.kill();
            let _ = flow.rollback();
            Err(classify_login_failure("", &err.join("\n")))
        };
        let r = start();
        if r.is_err() {
            self.inner.login_active.store(false, Ordering::SeqCst);
        }
        r
    }
}

impl RealLoginFlow {
    fn rollback(&mut self) -> Result<()> {
        if let Some(mut c) = self.child.take() {
            c.kill();
        }
        self.finished = true;
        let r = self
            .inner
            .helper()
            .and_then(|h| h.rollback_add(&CancelToken::new()))
            .map(|_| ());
        self.inner.login_active.store(false, Ordering::SeqCst);
        self.inner.st().active_known = false;
        r
    }
}

impl Drop for RealLoginFlow {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.rollback();
        }
    }
}

impl LoginFlow for RealLoginFlow {
    fn auth_url(&self) -> &str {
        &self.url
    }

    fn submit_code(mut self: Box<Self>, code: &str, cancel: &CancelToken) -> Result<Account> {
        let code = code.trim();
        if code.is_empty() || code.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(Error::invalid("code", "paste the code exactly as shown"));
        }
        let mut child = self
            .child
            .take()
            .ok_or_else(|| Error::new(ErrorKind::LoginCancelled))?;
        child.write_stdin(format!("{code}\n").as_bytes())?;
        child.close_stdin();
        let deadline = Instant::now() + Duration::from_secs(180);
        let (mut out, mut err) = (Vec::new(), Vec::new());
        loop {
            if cancel.is_cancelled() {
                self.child = Some(child);
                let _ = self.rollback();
                return Err(Error::cancelled());
            }
            match child.recv_line(Duration::from_millis(100)) {
                Ok(l) if l.stream == Stream::Stdout => out.push(l.text),
                Ok(l) => err.push(l.text),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() > deadline {
                self.child = Some(child);
                let _ = self.rollback();
                return Err(Error::new(ErrorKind::Timeout));
            }
        }
        let code = child.wait();
        if code != Some(0) {
            let e = classify_login_failure(&out.join("\n"), &err.join("\n"));
            let _ = self.rollback();
            return Err(e);
        }
        let helper = self.inner.helper()?;
        let nc = CancelToken::new();
        let email = match helper.finish_add(&self.new_id, &nc) {
            Ok(e) => e,
            Err(e) => {
                let _ = self.rollback();
                return Err(e);
            }
        };
        self.finished = true;
        self.inner.login_active.store(false, Ordering::SeqCst);
        let now = self.inner.now();
        let existing = self.inner.st().accounts.by_email(&email).cloned();
        let account = match existing {
            // Signed in again to a saved account: keep its id (and state file).
            Some(mut a) => {
                helper.adopt(&a.id, &nc)?;
                let mut known = self.inner.known();
                known.push(self.new_id.clone());
                let _ = helper.remove(&self.new_id, &known, &nc);
                a.updated_at = now;
                a
            }
            None => Account {
                id: self.new_id.clone(),
                email: Some(email),
                created_at: now,
                updated_at: now,
                usage: None,
            },
        };
        let mut st = self.inner.st();
        st.accounts.upsert(account.clone())?;
        st.active = Some(account.id.clone());
        st.active_known = true;
        Ok(account)
    }

    fn cancel(mut self: Box<Self>) -> Result<()> {
        self.rollback()
    }
}
