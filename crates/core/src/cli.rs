//! Typed wrapper over the `colab` CLI.
//!
//! Failures are classified by [`classify_failure`] from the CLI's own messages
//! (see `google-colab-cli` sources), because exit codes differ across CLI
//! versions: `colab stop` of a missing session exited 0 on stdout in 0.8.0 and
//! exits 1 on stderr since 0.8.1, and `colab exec` exited 0 on remote Python
//! exceptions in 0.8.0 and exits non-zero since 0.8.1.

use std::time::Duration;

use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::host::{
    Host, Line, LineAction, ScriptOutput, ScriptRequest, StdinMode, Stream, is_env_key, tail,
};
use crate::paths::HostPath;
use crate::sessions::{Accelerator, ServerSession, validate_session_name};
use crate::usage::Usage;

/// Prefix of the single JSON result line printed by remote snippets.
pub const RESULT_MARKER: &str = "__CPG_RESULT__ ";

/// First line of every `colab exec` payload. If the CLI unexpectedly starts
/// its OAuth prompt, `input()` consumes this harmless line instead of code.
pub const EXEC_PREAMBLE: &str = "# colab-playground\n";

/// The CLI prints this on stderr right before reading an authorisation code.
pub const AUTH_PROMPT_MARKER: &str = "To authorize colab-cli";

/// VM port used by Colab itself; never forward or bind it.
pub const RESERVED_VM_PORT: u16 = 8080;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CliCommand {
    /// `colab sessions`.
    Sessions,
    /// `colab usage`.
    Usage,
    /// `colab new -s NAME [--gpu G|--tpu T] [--high-mem]`.
    New {
        name: String,
        accelerator: Accelerator,
        /// Request the high-RAM shape (ignored where unsupported).
        high_mem: bool,
    },
    /// `colab exec -s NAME --timeout S [--env K=V]...` (code on stdin).
    Exec {
        name: String,
        /// Environment for the remote kernel.
        env: Vec<(String, String)>,
        /// Idle timeout in seconds (0 = none).
        timeout_secs: u32,
    },
    /// `colab stop -s NAME`.
    Stop {
        /// Session name.
        name: String,
    },
    /// `colab version`.
    Version,
    /// `colab whoami` (triggers login when no credential exists).
    Whoami,
}

/// Builds the argument vector (without the program) for `cmd`.
pub fn build_argv(state_file: Option<&HostPath>, cmd: &CliCommand) -> Result<Vec<String>> {
    let mut argv = Vec::new();
    if let Some(state) = state_file {
        argv.push("--config".to_owned());
        argv.push(state.as_str().to_owned());
    }
    match cmd {
        CliCommand::Sessions => argv.push("sessions".into()),
        CliCommand::Usage => argv.push("usage".into()),
        CliCommand::Version => argv.push("version".into()),
        CliCommand::Whoami => argv.push("whoami".into()),
        CliCommand::New {
            name,
            accelerator,
            high_mem,
        } => {
            validate_session_name(name)?;
            argv.extend(["new".into(), "-s".into(), name.clone()]);
            argv.extend(accelerator.new_flags());
            if *high_mem && accelerator.supports_high_mem() {
                argv.push("--high-mem".into());
            }
        }
        CliCommand::Exec {
            name,
            env,
            timeout_secs,
        } => {
            validate_session_name(name)?;
            argv.extend([
                "exec".into(),
                "-s".into(),
                name.clone(),
                "--timeout".into(),
                timeout_secs.to_string(),
            ]);
            for (k, v) in env {
                if !is_env_key(k) {
                    return Err(Error::invalid(
                        "env",
                        format!("invalid environment key {k:?}"),
                    ));
                }
                if v.contains('\0') {
                    return Err(Error::invalid("env", format!("NUL byte in value of {k}")));
                }
                argv.push("--env".into());
                argv.push(format!("{k}={v}"));
            }
        }
        CliCommand::Stop { name } => {
            validate_session_name(name)?;
            argv.extend(["stop".into(), "-s".into(), name.clone()]);
        }
    }
    Ok(argv)
}

/// Parses `colab sessions` output. Lines that are not session lines (banners,
/// "Pruned N stale local session(s).", "No active sessions…") are ignored.
pub fn parse_sessions(stdout: &str) -> Vec<ServerSession> {
    stdout.lines().filter_map(parse_session_line).collect()
}

fn parse_session_line(line: &str) -> Option<ServerSession> {
    let line = line.trim();
    let rest = line.strip_prefix('[')?;
    let (name, rest) = rest.split_once("] ")?;
    let mut parts = rest.split(" | ");
    let endpoint = parts.next()?.trim();
    if endpoint.is_empty() || endpoint.contains(' ') {
        return None;
    }
    let mut s = ServerSession {
        name: if name == "?" {
            None
        } else {
            Some(name.to_owned())
        },
        endpoint: endpoint.to_owned(),
        hardware: String::new(),
        accelerator: None,
        shape: String::new(),
        variant: String::new(),
        status: None,
    };
    let mut saw_hardware = false;
    for part in parts {
        let (k, v) = part.split_once(": ")?;
        let v = v.trim().to_owned();
        match k.trim() {
            "Hardware" => {
                saw_hardware = true;
                s.accelerator = Accelerator::from_label(&v);
                s.hardware = v;
            }
            "Shape" => s.shape = v,
            "Variant" => s.variant = v,
            "Status" => s.status = Some(v),
            _ => {}
        }
    }
    saw_hardware.then_some(s)
}

pub fn parse_usage(stdout: &str) -> Result<Usage> {
    let mut balance = None;
    let mut rate = None;
    let mut count = None;
    for line in stdout.lines() {
        let line = line.trim();
        if let Some(v) = line.strip_prefix("Current balance:") {
            balance = v
                .trim()
                .trim_end_matches("compute units")
                .trim()
                .parse::<f64>()
                .ok();
        } else if let Some(v) = line.strip_prefix("Usage rate:") {
            rate = v.trim().trim_end_matches("/hr").trim().parse::<f64>().ok();
        } else if let Some(v) = line.strip_prefix("Active assignments:") {
            count = v.trim().parse::<f64>().ok().map(|c| c.max(0.0) as u32);
        }
    }
    match (balance, rate, count) {
        (Some(b), Some(r), Some(c)) if b.is_finite() && r.is_finite() => Ok(Usage {
            balance_cu: b,
            rate_cu_per_hour: r,
            assignments: c,
        }),
        _ => Err(Error::new(ErrorKind::Parse).detail(format!(
            "unexpected `colab usage` output: {}",
            tail(stdout, 300)
        ))),
    }
}

/// Extracts the JSON value printed after [`RESULT_MARKER`] (last one wins).
pub fn find_result(stdout: &str) -> Option<serde_json::Value> {
    stdout
        .lines()
        .rev()
        .find_map(|l| l.trim_start().strip_prefix(RESULT_MARKER))
        .and_then(|j| serde_json::from_str(j.trim()).ok())
}

/// Minimum `google-colab-cli` version whose `/colab/ssh` upgrade works against
/// current Colab runtimes (0.8.1 suppresses the `Origin` header, which Colab
/// rejects with HTTP 403 since 2026-12-02).
pub const MIN_CLI_VERSION: &str = "0.8.1";

/// Returns `true` when `installed` parses as a `major.minor[.patch]` version
/// older than [`MIN_CLI_VERSION`]. Unparseable strings return `false` so a
/// custom or unknown build is never falsely flagged.
pub fn cli_version_below_min(installed: &str) -> bool {
    parse_version_tuple(installed)
        .zip(parse_version_tuple(MIN_CLI_VERSION))
        .is_some_and(|(cur, min)| cur < min)
}

fn parse_version_tuple(version: &str) -> Option<(u64, u64, u64)> {
    let trimmed = version.trim().trim_start_matches('v');
    let mut parts = trimmed.split('.');
    let major = leading_digits(parts.next()?)?;
    let minor = leading_digits(parts.next()?)?;
    let patch = parts.next().and_then(leading_digits).unwrap_or(0);
    Some((major, minor, patch))
}

fn leading_digits(part: &str) -> Option<u64> {
    let digits = part.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits == 0 {
        return None;
    }
    part[..digits].parse().ok()
}

pub fn parse_version_output(out: &ScriptOutput) -> Result<String> {
    if !out.success() {
        return Err(classify_failure(out));
    }
    out.stdout
        .lines()
        .find_map(|l| {
            l.trim()
                .strip_prefix("Version:")
                .map(|v| v.trim().to_owned())
        })
        .ok_or_else(|| Error::new(ErrorKind::Parse).detail(tail(&out.stdout, 200)))
}

pub fn classify_failure(out: &ScriptOutput) -> Error {
    let all = format!("{}\n{}", out.stdout, out.stderr);
    let has = |s: &str| all.contains(s);
    let kind = if matches!(out.code, Some(126) | Some(127))
        && (has("No such file")
            || has("not found")
            || has("Permission denied")
            || has("cannot execute"))
    {
        ErrorKind::NotInstalled
    } else if has("Could not read the OAuth token from the OS keyring") {
        ErrorKind::KeyringUnavailable
    } else if has(AUTH_PROMPT_MARKER) || has("Enter the authorization code") {
        ErrorKind::AuthRequired
    } else if has("Backend rejected accelerator") {
        ErrorKind::NotEntitled
    } else if has("Allocation refused") {
        ErrorKind::CapacityRefused
    } else if has("(HTTP 429)") {
        ErrorKind::SshBusy
    } else if has("appears to be lost") || (has("ession '") && has("' not found")) {
        ErrorKind::SessionGone
    } else if has("Connection was lost") {
        ErrorKind::ConnectionLost
    } else if has("Timeout waiting for") {
        ErrorKind::ExecTimeout
    } else {
        ErrorKind::Other
    };
    let detail = if out.stderr.trim().is_empty() {
        &out.stdout
    } else {
        &out.stderr
    };
    let mut e = Error::new(kind).detail(tail(detail, 800));
    if let Some(code) = out.code {
        e = e.with("exit_code", code);
    }
    e
}

/// Whether `colab new` died of the `requests` read timeout: Colab never
/// answered the assignment request within about two minutes. google-colab-cli
/// 0.8.0 prints uncaught exceptions as a rich traceback that wraps long lines,
/// so this matches the exception line's start (`ReadTimeout: …`, or
/// `requests.exceptions.ReadTimeout: …` in a plain traceback), never the
/// message after it. Later releases print `[colab] Allocation request for …
/// timed out.` instead.
fn allocation_read_timed_out(stderr: &str) -> bool {
    stderr.lines().any(|line| {
        let line = line.trim_start();
        line.starts_with("ReadTimeout:")
            || line.starts_with("requests.exceptions.ReadTimeout:")
            || (line.starts_with("[colab] Allocation request for") && line.contains("timed out"))
    })
}

/// Colab's answer to `colab new` when it has no free machine with the accelerator (HTTP 503,
/// about 30 s after the request), as one line. google-colab-cli 0.8.0 lets that error escape
/// as a wrapped traceback whose exception line starts `ColabRequestError:` and ends with the
/// reason; later releases print `[colab] Backend returned HTTP 503 while allocating …`.
fn allocation_unavailable(stderr: &str) -> Option<String> {
    if let Some(line) = stderr
        .lines()
        .find(|line| line.contains("Backend returned HTTP 503 while allocating"))
    {
        return Some(line.trim().to_owned());
    }
    // The frames above it quote the code that raises the error, so only a line that starts
    // with the error's name counts. Its wrap may fall inside the URL or between the reason's
    // words, so whitespace is dropped before matching.
    let at = stderr
        .match_indices("ColabRequestError:")
        .map(|(at, _)| at)
        .filter(|&at| at == 0 || stderr[..at].ends_with('\n'))
        .last()?;
    let text = &stderr[at..];
    let compact: String = text.split_whitespace().collect();
    let unavailable = (compact.contains("/tun/m/assign?") || compact.contains("/tun/m/assign:"))
        && compact.contains(":ServiceUnavailable");
    // The frames tell a reader nothing; the wrap ends each line where it splits the text, so
    // joining the lines undoes it.
    unavailable.then(|| {
        text.lines()
            .map(|line| line.trim_end_matches('\r'))
            .collect::<String>()
            .trim()
            .to_owned()
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopOutcome {
    /// "Session terminated."
    Terminated,
    /// The CLI had no local record (it prints "not found" and exits 0).
    NotFound,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ExecOutput {
    pub stdout: String,
    /// Remote stderr (tracebacks land here).
    pub stderr: String,
    /// The value after [`RESULT_MARKER`], if printed.
    pub result: Option<serde_json::Value>,
}

#[derive(Debug, Clone)]
pub struct Cli {
    pub host: Host,
    /// Absolute path of `colab` on the host.
    pub colab: String,
    /// Environment added to every invocation (tests isolate `HOME` here).
    pub base_env: Vec<(String, String)>,
}

const RUN_COLAB: &str = r#"exec "$CPG_COLAB" "$@""#;

/// How many more times `colab new` sends a request Colab answered with HTTP 502, 503 or 504,
/// or never answered (google-colab-cli's `Client.assign`).
const ASSIGN_RETRIES_ENV: &str = "COLAB_CLI_ASSIGN_RETRIES";

impl Cli {
    pub fn new(host: Host, colab: impl Into<String>, base_env: Vec<(String, String)>) -> Self {
        Cli {
            host,
            colab: colab.into(),
            base_env,
        }
    }

    pub fn request(&self, state: Option<&HostPath>, cmd: &CliCommand) -> Result<ScriptRequest> {
        let mut req = ScriptRequest::new(RUN_COLAB).args(build_argv(state, cmd)?);
        req.env = self.base_env.clone();
        req.env.push(("CPG_COLAB".into(), self.colab.clone()));
        if matches!(cmd, CliCommand::New { .. }) {
            // Left to itself the CLI asks three more times over about three minutes and
            // says nothing until it gives up, so provisioning could not tell "no free
            // machine" from "no answer" while it waits. Provisioning asks again itself.
            req.env.push((ASSIGN_RETRIES_ENV.into(), "0".into()));
        }
        Ok(req)
    }

    /// Runs `cmd`. An unexpected OAuth prompt kills the process and yields
    /// `AuthRequired` (or `KeyringUnavailable` if the keyring could not be read).
    /// Non-zero exits are *not* turned into errors here.
    pub fn run(
        &self,
        state: Option<&HostPath>,
        cmd: &CliCommand,
        stdin: StdinMode,
        timeout: Option<Duration>,
        cancel: &CancelToken,
        on_line: &mut dyn FnMut(&Line),
    ) -> Result<ScriptOutput> {
        let mut req = self.request(state, cmd)?;
        req.stdin = stdin;
        req.timeout = timeout;
        let interactive = matches!(cmd, CliCommand::Whoami);
        let out = self.host.run(req, cancel, &mut |line| {
            on_line(line);
            if !interactive
                && line.stream == Stream::Stderr
                && line.text.contains(AUTH_PROMPT_MARKER)
            {
                LineAction::Kill
            } else {
                LineAction::Continue
            }
        })?;
        if out.killed {
            let mut e = classify_failure(&out);
            if !matches!(e.kind, ErrorKind::KeyringUnavailable) {
                e = e.with_kind(ErrorKind::AuthRequired);
            }
            return Err(e);
        }
        Ok(out)
    }

    fn run_simple(
        &self,
        state: Option<&HostPath>,
        cmd: &CliCommand,
        timeout: u64,
        cancel: &CancelToken,
    ) -> Result<ScriptOutput> {
        self.run(
            state,
            cmd,
            StdinMode::Null,
            Some(Duration::from_secs(timeout)),
            cancel,
            &mut |_| {},
        )
    }

    pub fn sessions(&self, state: &HostPath, cancel: &CancelToken) -> Result<Vec<ServerSession>> {
        let out = self.run_simple(Some(state), &CliCommand::Sessions, 120, cancel)?;
        if !out.success() {
            return Err(classify_failure(&out));
        }
        Ok(parse_sessions(&out.stdout))
    }

    pub fn usage(&self, state: &HostPath, cancel: &CancelToken) -> Result<Usage> {
        let out = self.run_simple(Some(state), &CliCommand::Usage, 120, cancel)?;
        if !out.success() {
            return Err(classify_failure(&out));
        }
        parse_usage(&out.stdout)
    }

    /// `colab new`. Never pass a name that already exists: the CLI silently
    /// overwrites the local record and orphans the previous VM.
    pub fn new_session(
        &self,
        state: &HostPath,
        name: &str,
        accelerator: Accelerator,
        high_mem: bool,
        cancel: &CancelToken,
    ) -> Result<()> {
        let cmd = CliCommand::New {
            name: name.to_owned(),
            accelerator,
            high_mem,
        };
        let out = self.run_simple(Some(state), &cmd, 900, cancel)?;
        if out.success() && out.stdout.contains("Session READY") {
            Ok(())
        } else {
            let mut e = classify_failure(&out);
            if out.success() && e.kind == ErrorKind::Other {
                e = e.detail(format!(
                    "`colab new` did not report READY: {}",
                    tail(&out.stdout, 300)
                ));
            } else if e.kind == ErrorKind::Other && allocation_read_timed_out(&out.stderr) {
                e = e.with_kind(ErrorKind::AllocationTimeout);
            } else if e.kind == ErrorKind::Other
                && let Some(answer) = allocation_unavailable(&out.stderr)
            {
                e = e
                    .with_kind(ErrorKind::AcceleratorUnavailable)
                    .with("accelerator", accelerator.as_str())
                    .detail(answer);
            }
            Err(e)
        }
    }

    /// `colab exec` with `code` on stdin (prefixed by [`EXEC_PREAMBLE`]).
    ///
    /// Fails only for CLI-level problems (session gone, connection lost, idle
    /// timeout, auth); a Python exception in `code` returns `Ok` with the
    /// traceback in `stderr` and no `result`.
    pub fn exec(
        &self,
        state: &HostPath,
        name: &str,
        env: &[(String, String)],
        code: &str,
        timeout_secs: u32,
        cancel: &CancelToken,
    ) -> Result<ExecOutput> {
        let cmd = CliCommand::Exec {
            name: name.to_owned(),
            env: env.to_vec(),
            timeout_secs,
        };
        let stdin = StdinMode::Bytes(format!("{EXEC_PREAMBLE}{code}").into_bytes());
        // Hard wall-clock cap above the CLI's idle `--timeout` so a hung
        // jupyter_kernel_client WebSocket (pinging forever without reply) is
        // killed promptly and retried instead of stalling the UI for 6-10 min.
        let overall = Duration::from_secs(u64::from(timeout_secs.max(15)) + 30);
        let out = self.run(Some(state), &cmd, stdin, Some(overall), cancel, &mut |_| {})?;
        parse_exec_output(out)
    }

    /// Like [`Cli::exec`] but requires the [`RESULT_MARKER`] line.
    pub fn exec_json(
        &self,
        state: &HostPath,
        name: &str,
        env: &[(String, String)],
        code: &str,
        timeout_secs: u32,
        cancel: &CancelToken,
    ) -> Result<serde_json::Value> {
        let out = self.exec(state, name, env, code, timeout_secs, cancel)?;
        out.result.ok_or_else(|| {
            Error::new(ErrorKind::Parse)
                .detail(format!("remote snippet failed: {}", tail(&out.stderr, 600)))
        })
    }

    pub fn stop(&self, state: &HostPath, name: &str, cancel: &CancelToken) -> Result<StopOutcome> {
        let out = self.run_simple(
            Some(state),
            &CliCommand::Stop {
                name: name.to_owned(),
            },
            300,
            cancel,
        )?;
        parse_stop_output(&out)
    }

    pub fn version(&self, cancel: &CancelToken) -> Result<String> {
        let out = self.run_simple(None, &CliCommand::Version, 60, cancel)?;
        parse_version_output(&out)
    }

    /// Releases an assignment that has no local record, by endpoint.
    ///
    /// Writes a throw-away state file holding a placeholder record for the
    /// endpoint (no token expiry, so the CLI refreshes it from the server's
    /// assignment list) and runs `colab stop` on it. Returns `true` when the
    /// CLI reported "Session terminated"; `false` means the endpoint is not
    /// assigned to the active account.
    pub fn reap_endpoint(
        &self,
        scratch: &HostPath,
        endpoint: &str,
        cancel: &CancelToken,
    ) -> Result<bool> {
        if endpoint.is_empty()
            || !endpoint
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:-".contains(c))
        {
            return Err(Error::invalid(
                "endpoint",
                format!("invalid endpoint {endpoint:?}"),
            ));
        }
        let placeholder = format!("cpg-reap-{}", crate::accounts::nonce());
        let state = scratch.join(&format!("{placeholder}.json"));
        let record = serde_json::json!({
            placeholder.clone(): {
                "name": placeholder,
                "token": "placeholder",
                "url": "http://127.0.0.1:9/",
                "endpoint": endpoint,
            }
        });
        let fs = crate::hostfs::HostFs::new(&self.host, &self.base_env);
        fs.write(&state, record.to_string().as_bytes(), cancel)?;
        let result = self.stop(&state, &placeholder, cancel);
        let _ = fs.remove(&state, cancel);
        Ok(matches!(result?, StopOutcome::Terminated))
    }
}

/// Interprets `colab exec` output across CLI versions.
///
/// CLI-level failures (lost session, dropped connection, idle timeout, auth,
/// bad arguments, local CLI crash) return `Err`. Since google-colab-cli 0.8.1,
/// remote Python exceptions also exit non-zero with the kernel traceback on
/// stderr; those return `Ok` with `stderr` intact so `Cli::exec` keeps the same
/// contract on 0.8.0 and 0.8.1 and `Cli::exec_json` still reports a missing
/// result as `ErrorKind::Parse`.
fn parse_exec_output(out: ScriptOutput) -> Result<ExecOutput> {
    if !out.success() {
        let mut err = classify_failure(&out);
        if err.kind == ErrorKind::Other
            && looks_like_cli_error(&out)
            && (out.stderr.contains("ReadTimeout")
                || out.stderr.contains("Read timed out")
                || out.stderr.contains("ConnectTimeout"))
        {
            err = err.with_kind(ErrorKind::Timeout);
        }
        if err.kind != ErrorKind::Other || looks_like_cli_error(&out) {
            return Err(err);
        }
    }
    Ok(ExecOutput {
        result: find_result(&out.stdout),
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn looks_like_cli_error(out: &ScriptOutput) -> bool {
    out.code.is_none()
        || out.stderr.trim().is_empty()
        || out.stderr.contains("[colab]")
        || out.stderr.contains("Usage: ")
        || out.stderr.contains("colab_cli")
        || out.stderr.contains("╰─")
}

/// Interprets `colab stop` output across CLI versions: 0.8.0 prints "not found"
/// on stdout and exits 0; 0.8.1+ prints it on stderr and exits 1.
fn parse_stop_output(out: &ScriptOutput) -> Result<StopOutcome> {
    if out.success() && out.stdout.contains("Session terminated") {
        Ok(StopOutcome::Terminated)
    } else if (out.success() && out.stdout.contains("not found"))
        || (!out.success() && out.code == Some(1) && session_not_found(out))
    {
        Ok(StopOutcome::NotFound)
    } else {
        Err(classify_failure(out))
    }
}

fn session_not_found(out: &ScriptOutput) -> bool {
    (out.stdout.contains("ession '") && out.stdout.contains("' not found"))
        || (out.stderr.contains("ession '") && out.stderr.contains("' not found"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(code: i32, stdout: &str, stderr: &str) -> ScriptOutput {
        ScriptOutput {
            code: Some(code),
            stdout: stdout.into(),
            stderr: stderr.into(),
            killed: false,
        }
    }

    #[test]
    fn argv_puts_config_first_and_validates() {
        let state = HostPath::new("/d/accounts/a1/sessions.json");
        let argv = build_argv(
            Some(&state),
            &CliCommand::New {
                name: "llm".into(),
                accelerator: Accelerator::A100,
                high_mem: true,
            },
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "--config",
                "/d/accounts/a1/sessions.json",
                "new",
                "-s",
                "llm",
                "--gpu",
                "A100",
                "--high-mem"
            ]
        );
        let argv = build_argv(
            Some(&state),
            &CliCommand::New {
                name: "x".into(),
                accelerator: Accelerator::L4,
                high_mem: true,
            },
        )
        .unwrap();
        assert!(!argv.contains(&"--high-mem".to_owned()));
        let argv = build_argv(
            None,
            &CliCommand::Exec {
                name: "s".into(),
                env: vec![("PLUGIN_INPUT_REPO".into(), "a/b c".into())],
                timeout_secs: 60,
            },
        )
        .unwrap();
        assert_eq!(
            argv,
            [
                "exec",
                "-s",
                "s",
                "--timeout",
                "60",
                "--env",
                "PLUGIN_INPUT_REPO=a/b c"
            ]
        );
        assert!(build_argv(None, &CliCommand::Stop { name: "a b".into() }).is_err());
        assert!(
            build_argv(
                None,
                &CliCommand::Exec {
                    name: "s".into(),
                    env: vec![("1A".into(), "x".into())],
                    timeout_secs: 1
                }
            )
            .is_err()
        );
    }

    #[test]
    fn sessions_parser_handles_orphans_status_and_noise() {
        let text = "\
A new version of colab-cli is available
[colab] Pruned 1 stale local session(s).
[llm] gpu-a100-s-abc123 | Hardware: A100 | Shape: High-RAM | Variant: GPU
[?] m-s-xyz | Hardware: CPU | Shape: Standard | Variant: DEFAULT
[tpu1] t-1 | Hardware: V5E1 | Shape: Standard | Variant: TPU | Status: BUSY (exec(stdin))
[colab] No active sessions found on server.
[bad] has space | Hardware: CPU";
        let s = parse_sessions(text);
        assert_eq!(s.len(), 3);
        assert_eq!(s[0].name.as_deref(), Some("llm"));
        assert_eq!(s[0].accelerator, Some(Accelerator::A100));
        assert!(s[0].high_mem());
        assert_eq!(s[1].name, None);
        assert_eq!(s[1].accelerator, Some(Accelerator::None));
        assert_eq!(s[2].status.as_deref(), Some("BUSY (exec(stdin))"));
        assert!(parse_sessions("[colab] No active sessions found on server.").is_empty());
    }

    #[test]
    fn usage_parser() {
        let u = parse_usage(
            "Current balance: 87.50 compute units\nUsage rate: 11.77/hr\nActive assignments: 1\n",
        )
        .unwrap();
        assert_eq!(u.balance_cu, 87.5);
        assert_eq!(u.rate_cu_per_hour, 11.77);
        assert_eq!(u.assignments, 1);
        assert!(
            parse_usage("[colab] Warning: failed to fetch compute-unit info")
                .unwrap_err()
                .is(ErrorKind::Parse)
        );
    }

    #[test]
    fn result_marker() {
        let v = find_result("noise\n__CPG_RESULT__ {\"gpu\": \"A100\", \"vram_mib\": 81920}\n")
            .unwrap();
        assert_eq!(v["vram_mib"], 81920);
        assert!(find_result("Traceback ...").is_none());
    }

    #[test]
    fn failure_classification() {
        let k = |o: ScriptOutput| classify_failure(&o).kind;
        assert_eq!(
            k(out(
                127,
                "",
                "bash: line 1: /x/colab: No such file or directory"
            )),
            ErrorKind::NotInstalled
        );
        assert_eq!(
            k(out(
                1,
                "",
                "[colab] Backend rejected accelerator 'H100'. You may not have quota"
            )),
            ErrorKind::NotEntitled
        );
        assert_eq!(
            k(out(
                1,
                "",
                "[colab] Allocation refused (precondition failed)."
            )),
            ErrorKind::CapacityRefused
        );
        assert_eq!(
            k(out(
                255,
                "",
                "[colab] Already-active SSH session (HTTP 429): another `colab ssh` is connected"
            )),
            ErrorKind::SshBusy
        );
        assert_eq!(
            k(out(
                1,
                "[colab] Session 'x' appears to be lost (404/401). Cleaning up.",
                ""
            )),
            ErrorKind::SessionGone
        );
        assert_eq!(
            k(out(1, "[colab] Session 'x' not found.", "")),
            ErrorKind::SessionGone
        );
        assert_eq!(
            k(out(1, "", "RuntimeError: Connection was lost.")),
            ErrorKind::ConnectionLost
        );
        assert_eq!(
            k(out(
                1,
                "",
                "TimeoutError: Timeout waiting for reply: no message"
            )),
            ErrorKind::ExecTimeout
        );
        assert_eq!(
            k(out(
                1,
                "",
                "To authorize colab-cli, visit this URL in any browser:"
            )),
            ErrorKind::AuthRequired
        );
        assert_eq!(k(out(1, "", "boom")), ErrorKind::Other);
        assert_eq!(
            classify_failure(&out(3, "", "boom")).param("exit_code"),
            Some("3")
        );
    }

    /// How google-colab-cli 0.8.0 (Typer with rich) prints the read timeout that ends a
    /// `colab new` Colab never answered: the message wraps, the exception line starts it.
    const RICH_READ_TIMEOUT: &str = "\
│ ❱ 303 │   │   │   │   raise                                                  │
│   304 │   │   │   delay = backoff * (2**attempt)                             │
╰──────────────────────────────────────────────────────────────────────────────╯
ReadTimeout: HTTPSConnectionPool(host='colab.research.google.com', port=443):
Read timed out. (read timeout=120)";

    #[test]
    fn a_read_timeout_is_told_apart_from_code_that_mentions_it() {
        assert!(allocation_read_timed_out(RICH_READ_TIMEOUT));
        assert!(allocation_read_timed_out(
            "Traceback (most recent call last):\n  File \"client.py\", line 303, in assign\n    raise\nrequests.exceptions.ReadTimeout: HTTPSConnectionPool(host='colab.research.google.com', port=443): Read timed out. (read timeout=120)"
        ));
        // Releases after 0.8.0 print a message instead of the traceback.
        assert!(allocation_read_timed_out(
            "[colab] Allocation request for G4 timed out. Run `colab sessions` to check if an assignment succeeded on the server, or set COLAB_CLI_REQUEST_TIMEOUT to allow a longer wait."
        ));
        // Source lines shown in a traceback name the exception without being it.
        assert!(!allocation_read_timed_out(
            "│   296 │   │   except (ColabRequestError, requests.exceptions.ReadTimeout) as e: │\nColabRequestError: Failed to issue request POST https://colab.research.google.com/tun/m/assign: Bad Gateway"
        ));
        assert!(!allocation_read_timed_out(
            "urllib3.exceptions.ReadTimeoutError: HTTPSConnectionPool(host='x', port=443)"
        ));
        assert_eq!(
            classify_failure(&out(
                1,
                "[colab] Creating session 'a'...",
                RICH_READ_TIMEOUT
            ))
            .kind,
            ErrorKind::Other,
            "only `colab new` turns it into AllocationTimeout"
        );
    }

    /// How google-colab-cli 0.8.0 ended a `colab new --gpu G4` with one request
    /// (`COLAB_CLI_ASSIGN_RETRIES=0`) on 2026-12-05: Colab's HTTP 503 escapes as a traceback,
    /// and the exception line wraps at 80 columns, after a space and inside the URL.
    const RICH_UNAVAILABLE: &str = concat!(
        "│ ❱ 238 │   │   │   raise ColabRequestError(                                   │\n",
        "│   239 │   │   │   │   f\"Failed to issue request {method} {endpoint}:         │\n",
        "│       {response.reason}\",                                                    │\n",
        "╰──────────────────────────────────────────────────────────────────────────────╯\n",
        "ColabRequestError: Failed to issue request POST \n",
        "https://colab.research.google.com/tun/m/assign?nbh=0d1f6a2c_51b7_4c02_9e3a_7f5e2b\n",
        "41c9d0........&variant=GPU&accelerator=G4: Service Unavailable\n",
    );

    #[test]
    fn colab_saying_no_machine_is_free_is_told_apart() {
        assert_eq!(
            allocation_unavailable(RICH_UNAVAILABLE).as_deref(),
            Some(
                "ColabRequestError: Failed to issue request POST https://colab.research.google.com/tun/m/assign?nbh=0d1f6a2c_51b7_4c02_9e3a_7f5e2b41c9d0........&variant=GPU&accelerator=G4: Service Unavailable"
            ),
            "the traceback's frames are left out and the wrap undone"
        );
        let later = "[colab] Backend returned HTTP 503 while allocating G4. If this is a newly \
                     entitled or first-time Colab account, open https://colab.research.google.com/ once";
        assert_eq!(allocation_unavailable(later).as_deref(), Some(later));
        // Other failures of the same request say nothing about free machines.
        assert_eq!(
            allocation_unavailable(
                "│   296 │   │   except (ColabRequestError, requests.exceptions.ReadTimeout) as e: │\nColabRequestError: Failed to issue request POST https://colab.research.google.com/tun/m/assign: Bad Gateway"
            ),
            None
        );
        assert_eq!(allocation_unavailable(RICH_READ_TIMEOUT), None);
        assert_eq!(
            allocation_unavailable(
                "ColabRequestError: Failed to issue request GET https://colab.research.google.com/tun/m/assignments: Service Unavailable"
            ),
            None
        );
        assert_eq!(
            classify_failure(&out(1, "", RICH_UNAVAILABLE)).kind,
            ErrorKind::Other,
            "only `colab new` turns it into AcceleratorUnavailable"
        );
    }

    #[test]
    fn colab_new_sends_one_request() {
        let cli = Cli::new(Host::Local, "/x/colab", vec![]);
        let new = CliCommand::New {
            name: "g4".into(),
            accelerator: Accelerator::G4,
            high_mem: false,
        };
        let retries = |cmd: &CliCommand| {
            cli.request(None, cmd)
                .unwrap()
                .env
                .into_iter()
                .find(|(k, _)| k == ASSIGN_RETRIES_ENV)
                .map(|(_, v)| v)
        };
        assert_eq!(retries(&new).as_deref(), Some("0"));
        assert_eq!(retries(&CliCommand::Sessions), None);
    }

    #[test]
    fn parse_stop_output_handles_both_0_8_0_and_0_8_1_not_found() {
        assert_eq!(
            parse_stop_output(&out(0, "[colab] Session terminated.\n", "")).unwrap(),
            StopOutcome::Terminated
        );
        // 0.8.0: stdout + exit 0
        assert_eq!(
            parse_stop_output(&out(0, "[colab] Session 'a' not found.\n", "")).unwrap(),
            StopOutcome::NotFound
        );
        // 0.8.1+: stderr + exit 1
        assert_eq!(
            parse_stop_output(&out(1, "", "[colab] Session 'a' not found.\n")).unwrap(),
            StopOutcome::NotFound
        );
        // Missing binary (exit 127) must still be NotInstalled, never NotFound.
        assert_eq!(
            parse_stop_output(&out(127, "", "bash: colab: not found\n"))
                .unwrap_err()
                .kind,
            ErrorKind::NotInstalled
        );
        assert_eq!(
            parse_stop_output(&out(
                1,
                "",
                "Could not read the OAuth token from the OS keyring"
            ))
            .unwrap_err()
            .kind,
            ErrorKind::KeyringUnavailable
        );
    }

    #[test]
    fn parse_exec_output_separates_remote_python_exceptions_from_cli_errors() {
        let exec_out = |code: Option<i32>, stdout: &str, stderr: &str| ScriptOutput {
            code,
            stdout: stdout.into(),
            stderr: stderr.into(),
            killed: false,
        };
        // 0.8.0 remote exception (exit 0) and 0.8.1 remote exception (exit 1 / SystemExit 2)
        let ok_080 = parse_exec_output(exec_out(
            Some(0),
            "",
            "Traceback (most recent call last):\nZeroDivisionError: division by zero\n",
        ))
        .unwrap();
        assert!(ok_080.result.is_none());

        let ok_081 = parse_exec_output(exec_out(
            Some(1),
            "",
            "Traceback (most recent call last):\nZeroDivisionError: division by zero\n",
        ))
        .unwrap();
        assert!(ok_081.result.is_none());
        assert!(ok_081.stderr.contains("ZeroDivisionError"));

        let ok_sysexit = parse_exec_output(exec_out(
            Some(2),
            "",
            "An exception has occurred, use %tb to see the full traceback.\n\nSystemExit: 2\n",
        ))
        .unwrap();
        assert!(ok_sysexit.result.is_none());

        // Known CLI-level failures stay Err with their specific ErrorKind.
        assert_eq!(
            parse_exec_output(exec_out(Some(1), "", "[colab] Session 's' not found.\n"))
                .unwrap_err()
                .kind,
            ErrorKind::SessionGone
        );
        assert_eq!(
            parse_exec_output(exec_out(
                Some(1),
                "",
                "RuntimeError: Connection was lost.\n"
            ))
            .unwrap_err()
            .kind,
            ErrorKind::ConnectionLost
        );
        assert_eq!(
            parse_exec_output(exec_out(
                Some(1),
                "",
                "TimeoutError: Timeout waiting for output\n"
            ))
            .unwrap_err()
            .kind,
            ErrorKind::ExecTimeout
        );

        // Other CLI-level failures stay Err(Other): [colab] message, Typer usage,
        // local colab_cli traceback, empty stderr, or signal kill.
        for cli_err in [
            exec_out(Some(2), "", "[colab] Invalid --env value 'bad'\n"),
            exec_out(Some(2), "", "Usage: colab exec [OPTIONS]\n"),
            exec_out(
                Some(1),
                "",
                "File \".../colab_cli/commands/execution.py\", line 1\nRuntimeError: local\n",
            ),
            exec_out(Some(1), "", "╰──────────────────╯\nRuntimeError: local\n"),
            exec_out(Some(1), "", ""),
            exec_out(None, "", "Traceback (most recent call last):\n"),
        ] {
            assert_eq!(
                parse_exec_output(cli_err).unwrap_err().kind,
                ErrorKind::Other
            );
        }
    }

    #[test]
    fn cli_version_below_min_checks_semver_prefix() {
        for old in ["0.8.0", "0.8.0-fake", "0.7.9", "v0.8.0", "0.8"] {
            assert!(
                cli_version_below_min(old),
                "{old} should be below {MIN_CLI_VERSION}"
            );
        }
        for ok in [
            "0.8.1",
            "0.8.1-fake",
            "0.8.1.post1",
            "0.8.2",
            "0.9.0",
            "0.10.0",
            "1.0.0",
            "v0.8.1",
            "unknown",
            "",
        ] {
            assert!(
                !cli_version_below_min(ok),
                "{ok} should not be flagged as below {MIN_CLI_VERSION}"
            );
        }
    }
}
