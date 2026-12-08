//! Where commands run.
//!
//! [`Host`] is the single seam through which this crate spawns processes. It
//! runs POSIX scripts either on the local machine ([`Host::Local`], unix only)
//! or inside WSL ([`Host::Wsl`], Windows only), plus direct program launches on
//! the local machine ([`Host::run_program`], used for `git`).
//!
//! # Script transport
//!
//! A script is never interpolated into a command line.
//!
//! On [`Host::Local`] (unix), `bash` is launched directly with `execve`
//! (`bash -c <script> bash <arg>...`, or `-lc` when [`ScriptRequest::login_shell`]
//! is set), with the environment applied to the process and `process_group(0)`
//! isolating the job so it can be killed as a group.
//!
//! Under [`Host::Wsl`] (Windows), every invocation is
//!
//! ```text
//! bash -lc 'eval "$(printf %s "$1" | { base64 -d 2>/dev/null || base64 -D; })"' bash <b64 bootstrap> <b64 script> <job> <n-env> <b64 KEY=VALUE>... <b64 arg>...
//! ```
//!
//! The fixed bootstrap decodes the script, exports the environment, restores
//! the positional arguments and evaluates the script. Only the short fixed
//! `-lc` string, the fixed `$0` and base64 text (`[A-Za-z0-9+/=]`) cross the
//! Windows → WSL command line, so quoting cannot corrupt anything. Large
//! payloads (Python helpers, plugin scripts) travel on stdin. Under WSL the
//! environment is passed positionally (the Windows process environment does
//! not reach WSL).
//!
//! # Process trees
//!
//! Scripts run in their own process group (`process_group(0)` locally; job
//! control in the bootstrap under WSL, which reports the group id on stderr).
//! Killing a [`HostChild`] (explicitly, on cancellation, or on drop) sends
//! `SIGTERM` and then `SIGKILL` to the whole group *on the host*, which also
//! works for processes inside WSL where killing `wsl.exe` alone would not.

use std::io::{Read, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Host {
    /// The local machine (POSIX shell). Script execution is unsupported on Windows.
    Local,
    /// A WSL distribution (Windows only). `None` means the default distribution.
    Wsl {
        /// Distribution name passed to `wsl.exe -d`.
        distro: Option<String>,
    },
}

/// The operating system of the computer the app runs on, where an update decides what to
/// replace and how (the app on the other side of `Host::Wsl` is still a Windows program).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Windows,
    Linux,
    MacOs,
}

impl Platform {
    pub fn current() -> Option<Platform> {
        if cfg!(windows) {
            Some(Platform::Windows)
        } else if cfg!(target_os = "macos") {
            Some(Platform::MacOs)
        } else if cfg!(target_os = "linux") {
            Some(Platform::Linux)
        } else {
            None
        }
    }
}

/// The target triple of the release download built for this system and processor, if the
/// release workflow builds one.
pub fn release_target() -> Option<&'static str> {
    if cfg!(all(windows, target_arch = "x86_64", target_env = "msvc")) {
        Some("x86_64-pc-windows-msvc")
    } else if cfg!(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_env = "gnu"
    )) {
        Some("x86_64-unknown-linux-gnu")
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        Some("aarch64-apple-darwin")
    } else {
        None
    }
}

/// The running program's file. On unix, its real path, so a link to it is never mistaken for
/// the file; on Windows as reported, since resolving would add the `\\?\` prefix to every path
/// shown.
pub fn current_program() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    if cfg!(unix) {
        Ok(std::fs::canonicalize(&exe).unwrap_or(exe))
    } else {
        Ok(exe)
    }
}

/// Makes the file at `path` executable (`rwxr-xr-x`). Only unix has the bit; elsewhere this
/// does nothing.
#[cfg(unix)]
pub fn make_executable(path: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
}

/// Makes the file at `path` executable (`rwxr-xr-x`). Only unix has the bit; elsewhere this
/// does nothing.
#[cfg(not(unix))]
pub fn make_executable(_: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// The `bash -lc` string shared by every invocation; see the module docs.
/// (`base64 -D` is the spelling of older macOS releases.)
pub const BOOTSTRAP: &str = r#"eval "$(printf %s "$1" | { base64 -d 2>/dev/null || base64 -D; })""#;

/// `$0` of every script. Bash starts its own messages with it
/// (`bash: line 3: x: command not found`), so it is a short name, as in the
/// usual `sh -c '…' sh`, and not one of the encoded arguments.
const SCRIPT_NAME: &str = "bash";

/// Decoder run by [`BOOTSTRAP`]. Positional layout after `$0`:
/// `$1` this decoder (b64), `$2` script (b64), `$3` job flag, `$4` env count,
/// then env pairs and args (b64).
///
/// `wait` drops its stderr: bash reports the finished job there (`[1]+  Done …`, `Exit 7`, or
/// the signal that killed it), and the exit status already says how it ended.
const BOOT_BODY: &str = r#"__cpg_d() { printf '%s' "$1" | { base64 -d 2>/dev/null || base64 -D; } && printf x; }
__cpg_s=$(__cpg_d "$2") || exit 125
__cpg_s=${__cpg_s%x}
__cpg_j=$3
__cpg_n=$4
shift 4
while [ "$__cpg_n" -gt 0 ]; do
  __cpg_v=$(__cpg_d "$1") || exit 125
  export "${__cpg_v%x}"
  shift
  __cpg_n=$((__cpg_n - 1))
done
__cpg_a=()
for __cpg_x in "$@"; do
  __cpg_v=$(__cpg_d "$__cpg_x") || exit 125
  __cpg_a+=("${__cpg_v%x}")
done
set -- "${__cpg_a[@]}"
unset __cpg_a __cpg_x __cpg_v __cpg_n
unset -f __cpg_d
if [ "$__cpg_j" = 1 ]; then
  set -m
  ( eval "$__cpg_s" ) &
  __cpg_p=$!
  printf '\036CPG-PGID %s\n' "$__cpg_p" >&2
  wait "$__cpg_p" 2>/dev/null
  exit $?
fi
eval "$__cpg_s"
"#;

/// Kills a process group on the host: `$1` is the group id.
const KILL_SCRIPT: &str = r#"kill -TERM -- "-$1" 2>/dev/null || exit 0
i=0
while kill -0 -- "-$1" 2>/dev/null && [ "$i" -lt 30 ]; do sleep 0.1; i=$((i + 1)); done
kill -KILL -- "-$1" 2>/dev/null
exit 0
"#;

/// Prefix of the stderr line carrying the job's process group id.
const PGID_MARKER: &str = "\u{1e}CPG-PGID ";

/// Conservative Windows command-line budget (the hard limit is 32 767 UTF-16 units).
pub const MAX_WSL_COMMAND_LINE: usize = 30_000;

/// Windows `CREATE_NO_WINDOW` process creation flag.
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum StdinMode {
    /// `/dev/null` (the default). An unexpected prompt reads EOF instead of hanging.
    #[default]
    Null,
    /// These bytes, then EOF.
    Bytes(Vec<u8>),
    /// Kept open for [`HostChild::write_stdin`].
    Pipe,
}

/// A POSIX script plus everything it receives. Values are never interpolated
/// into the script text; read them from `"$1"`… or the environment.
#[derive(Debug, Clone, Default)]
pub struct ScriptRequest {
    /// Script source (bash).
    pub script: String,
    /// Positional arguments (`$1`…).
    pub args: Vec<String>,
    /// Extra environment variables. Keys must match `^[A-Za-z_][A-Za-z0-9_]*$`.
    pub env: Vec<(String, String)>,
    pub stdin: StdinMode,
    /// Kill the script after this long ([`Host::run`] returns `Timeout`).
    pub timeout: Option<Duration>,
    /// Start `bash` as a login shell (`-lc`) on [`Host::Local`] so profile-managed
    /// `PATH` entries are visible (used by probe and CLI install).
    pub login_shell: bool,
}

impl ScriptRequest {
    pub fn new(script: impl Into<String>) -> Self {
        ScriptRequest {
            script: script.into(),
            ..Default::default()
        }
    }
    pub fn arg(mut self, a: impl Into<String>) -> Self {
        self.args.push(a.into());
        self
    }
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.env.push((k.into(), v.into()));
        self
    }
    pub fn stdin_bytes(mut self, data: impl Into<Vec<u8>>) -> Self {
        self.stdin = StdinMode::Bytes(data.into());
        self
    }
    pub fn stdin_pipe(mut self) -> Self {
        self.stdin = StdinMode::Pipe;
        self
    }
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }
    pub fn login_shell(mut self) -> Self {
        self.login_shell = true;
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stream {
    Stdout,
    Stderr,
}

/// One line of output (without the trailing newline, lossily UTF-8 decoded).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Line {
    pub stream: Stream,
    /// Text without `\n` / `\r\n`.
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineAction {
    Continue,
    /// Kill the process tree now (e.g. an unexpected interactive prompt).
    Kill,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScriptOutput {
    /// Exit code, `None` if terminated by a signal.
    pub code: Option<i32>,
    /// All stdout lines joined with `\n`.
    pub stdout: String,
    /// All stderr lines joined with `\n` (the internal job marker removed).
    pub stderr: String,
    /// True when a line callback requested a kill.
    pub killed: bool,
}

impl ScriptOutput {
    /// Exit code 0 and not killed.
    pub fn success(&self) -> bool {
        self.code == Some(0) && !self.killed
    }
}

/// A fully specified process launch, computed without spawning anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    /// Environment variables set on the spawned process itself.
    pub env: Vec<(String, String)>,
    /// Inherited environment variables removed on the spawned process before `env` is applied.
    pub env_remove: Vec<String>,
    /// Whether to pass `CREATE_NO_WINDOW` (Windows).
    pub no_window: bool,
    /// Put the spawned process in its own process group (unix).
    pub process_group: bool,
}

pub fn is_env_key(key: &str) -> bool {
    let mut chars = key.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// Quotes `s` for a POSIX shell (single quotes). Used only where a tool insists
/// on a shell string, such as OpenSSH's `ProxyCommand`.
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./=:@+,".contains(c))
    {
        return s.to_owned();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

fn validate_env_keys(env: &[(String, String)]) -> Result<()> {
    for (k, _) in env {
        if !is_env_key(k) {
            return Err(Error::invalid(
                "env",
                format!("invalid environment variable name {k:?}"),
            ));
        }
    }
    Ok(())
}

/// Encodes the `bash` argument vector (everything after `bash`).
///
/// With `positional_env` the environment travels as base64 arguments decoded by
/// the bootstrap (needed for WSL); otherwise the caller sets it on the process.
pub(crate) fn encode_bash_args(
    req: &ScriptRequest,
    job: bool,
    positional_env: bool,
) -> Result<Vec<String>> {
    validate_env_keys(&req.env)?;
    let mut args = vec![
        "-lc".to_owned(),
        BOOTSTRAP.to_owned(),
        SCRIPT_NAME.to_owned(),
        B64.encode(BOOT_BODY),
        B64.encode(&req.script),
        if job { "1" } else { "0" }.to_owned(),
    ];
    if positional_env {
        args.push(req.env.len().to_string());
        for (k, v) in &req.env {
            args.push(B64.encode(format!("{k}={v}")));
        }
    } else {
        args.push("0".to_owned());
    }
    args.extend(req.args.iter().map(|a| B64.encode(a)));
    Ok(args)
}

/// Approximate length of a Windows command line for `program` + `args`.
fn command_line_len(program: &str, args: &[String]) -> usize {
    program.len()
        + args
            .iter()
            .map(|a| a.len() + 3 + a.matches('"').count())
            .sum::<usize>()
}

impl Host {
    pub fn detect() -> Host {
        if cfg!(windows) {
            Host::Wsl { distro: None }
        } else {
            Host::Local
        }
    }

    pub(crate) fn is_local_posix(&self) -> bool {
        matches!(self, Host::Local) && !cfg!(windows)
    }

    /// Computes how a script would be launched, without spawning anything.
    ///
    /// `job` runs the script in its own process group (always used by
    /// [`Host::run`] and [`Host::spawn`]).
    pub fn invocation(&self, req: &ScriptRequest, job: bool) -> Result<Invocation> {
        match self {
            Host::Local => {
                if cfg!(windows) {
                    // `bash` on Windows usually resolves to System32\bash.exe, the
                    // WSL launcher. Never run it implicitly.
                    return Err(Error::new(ErrorKind::Unsupported).detail(
                        "POSIX scripts cannot run on a Windows Host::Local; use Host::Wsl",
                    ));
                }
                validate_env_keys(&req.env)?;
                let flag = if req.login_shell { "-lc" } else { "-c" };
                let mut args = Vec::with_capacity(3 + req.args.len());
                args.push(flag.to_owned());
                args.push(req.script.clone());
                args.push(SCRIPT_NAME.to_owned());
                args.extend(req.args.iter().cloned());
                Ok(Invocation {
                    program: "bash".to_owned(),
                    args,
                    env: req.env.clone(),
                    env_remove: Vec::new(),
                    no_window: false,
                    process_group: job,
                })
            }
            Host::Wsl { distro } => {
                let mut args = Vec::new();
                if let Some(d) = distro {
                    if d.is_empty()
                        || d.starts_with('-')
                        || d.chars().any(|c| c.is_whitespace() || c == '"')
                    {
                        return Err(Error::invalid(
                            "distro",
                            format!("invalid WSL distribution name {d:?}"),
                        ));
                    }
                    args.push("-d".to_owned());
                    args.push(d.clone());
                }
                args.push("-e".to_owned());
                args.push("bash".to_owned());
                args.extend(encode_bash_args(req, job, true)?);
                let len = command_line_len("wsl.exe", &args);
                if len > MAX_WSL_COMMAND_LINE {
                    return Err(Error::new(ErrorKind::CommandTooLong)
                        .with("length", len)
                        .detail("send large payloads on stdin"));
                }
                Ok(Invocation {
                    program: "wsl.exe".to_owned(),
                    args,
                    env: vec![("WSL_UTF8".to_owned(), "1".to_owned())],
                    env_remove: Vec::new(),
                    no_window: true,
                    process_group: false,
                })
            }
        }
    }

    /// Runs a script to completion, streaming lines to `on_line`.
    ///
    /// Cancellation and `req.timeout` kill the whole process tree and return
    /// `Cancelled` / `Timeout`. A [`LineAction::Kill`] from the callback kills
    /// the tree and returns the output so far with `killed = true`.
    pub fn run(
        &self,
        req: ScriptRequest,
        cancel: &CancelToken,
        on_line: &mut dyn FnMut(&Line) -> LineAction,
    ) -> Result<ScriptOutput> {
        let timeout = req.timeout;
        let mut child = self.spawn(req)?;
        collect(&mut child, timeout, cancel, on_line)
    }

    pub fn run_quiet(&self, req: ScriptRequest, cancel: &CancelToken) -> Result<ScriptOutput> {
        self.run(req, cancel, &mut |_| LineAction::Continue)
    }

    /// The returned handle kills the process tree when dropped.
    pub fn spawn(&self, req: ScriptRequest) -> Result<HostChild> {
        if matches!(self, Host::Wsl { .. }) && !cfg!(windows) {
            return Err(
                Error::new(ErrorKind::Unsupported).detail("WSL is only available on Windows")
            );
        }
        // Only the unix login-environment step below changes inv.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut inv = self.invocation(&req, true)?;
        #[cfg(unix)]
        if matches!(self, Host::Local)
            && !req.login_shell
            && !req.env.iter().any(|(k, _)| k == "HOME")
        {
            let delta = local_login_env_delta();
            if !delta.unset.is_empty() {
                inv.env_remove = delta.unset.clone();
            }
            if !delta.set.is_empty() {
                let mut merged = Vec::with_capacity(delta.set.len() + inv.env.len());
                merged.extend_from_slice(&delta.set);
                merged.extend(inv.env);
                inv.env = merged;
            }
        }
        let (stdin_cfg, initial) = match req.stdin {
            StdinMode::Null => (Stdio::null(), None),
            StdinMode::Bytes(b) => (Stdio::piped(), Some(b)),
            StdinMode::Pipe => (Stdio::piped(), None),
        };
        let mut child = spawn_invocation(&inv, stdin_cfg).map_err(|e| match (self, e.kind()) {
            (Host::Wsl { .. }, std::io::ErrorKind::NotFound) => {
                Error::new(ErrorKind::WslUnavailable).detail(e.to_string())
            }
            (_, std::io::ErrorKind::NotFound) => {
                Error::new(ErrorKind::NotInstalled).with("program", &inv.program)
            }
            _ => Error::from(e),
        })?;
        let mut stdin = child.stdin.take();
        if let Some(bytes) = initial
            && let Some(mut pipe) = stdin.take()
        {
            thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            });
        }
        let wsl = matches!(self, Host::Wsl { .. });
        let initial_pgid = inv.process_group.then(|| child.id());
        Ok(HostChild::start(
            self.clone(),
            child,
            stdin,
            wsl,
            initial_pgid,
        ))
    }

    /// Runs `program` directly (no shell) on the local machine. Only valid for
    /// [`Host::Local`] (on any OS); used for `git clone` of plugins.
    pub fn run_program(
        &self,
        program: &str,
        args: &[String],
        env: &[(String, String)],
        cancel: &CancelToken,
        timeout: Option<Duration>,
    ) -> Result<ScriptOutput> {
        if *self != Host::Local {
            return Err(Error::new(ErrorKind::Unsupported)
                .detail("run_program runs on the local machine only"));
        }
        let inv = Invocation {
            program: program.to_owned(),
            args: args.to_vec(),
            env: env.to_vec(),
            env_remove: Vec::new(),
            no_window: cfg!(windows),
            process_group: false,
        };
        let child = spawn_invocation(&inv, Stdio::null()).map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::new(ErrorKind::NotInstalled).with("program", program)
            }
            _ => Error::from(e),
        })?;
        let mut child = HostChild::start(Host::Local, child, None, false, None);
        child.direct = true;
        collect(&mut child, timeout, cancel, &mut |_| LineAction::Continue)
    }

    /// Starts `program` on the local machine and leaves it running on its own: nothing is
    /// piped, nothing waits for it and nothing kills it, so it outlives this process. Only
    /// valid for [`Host::Local`]; used to start the app again after an update.
    pub fn launch_detached(&self, program: &std::path::Path, args: &[String]) -> Result<()> {
        if *self != Host::Local {
            return Err(Error::new(ErrorKind::Unsupported)
                .detail("launch_detached runs on the local machine only"));
        }
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            // Its own process group and no console: closing a terminal this process was
            // started from must not take the new one with it.
            const DETACHED_PROCESS: u32 = 0x0000_0008;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
        }
        // Dropping a `Child` neither waits for nor kills the process.
        cmd.spawn()
            .map(drop)
            .map_err(|e| Error::from(e).with("program", program.display()))
    }

    /// Reports what is available on this host. Spawns real processes; never
    /// call it from tests.
    pub fn probe(&self) -> ProbeReport {
        self.probe_cancel(&CancelToken::new()).unwrap_or_default()
    }

    pub(crate) fn probe_cancel(&self, cancel: &CancelToken) -> Result<ProbeReport> {
        if cancel.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        let (mut report, host_ready) = self.probe_wsl(cancel)?;
        if !host_ready {
            return Ok(report);
        }
        let req = ScriptRequest::new(with_shebang_python(PROBE_SCRIPT))
            .login_shell()
            .timeout(Duration::from_secs(60));
        match self.run_quiet(req, cancel) {
            Ok(out) => report.apply_probe_output(&out.stdout),
            Err(e) if e.is(ErrorKind::Cancelled) => return Err(e),
            Err(e) => report.errors.push(e.to_string()),
        }
        Ok(report)
    }

    /// Probes host tools alongside a configured `colab` toolchain in one host
    /// script, skipping PATH `colab` discovery and combining resolution,
    /// `colab version`, and the `keyring` import check.
    pub(crate) fn probe_with_toolchain(
        &self,
        configured: &Toolchain,
        env: &[(String, String)],
        cancel: &CancelToken,
    ) -> Result<ConfiguredProbe> {
        if cancel.is_cancelled() {
            return Err(Error::new(ErrorKind::Cancelled));
        }
        let (mut report, host_ready) = self.probe_wsl(cancel)?;
        if !host_ready {
            return Ok(ConfiguredProbe::HostNotReady(report));
        }
        if configured.needs_resolution() && !configured.colab.starts_with('/') {
            return Err(colab_path_error(&configured.colab, "not_absolute", None));
        }
        let mut req = ScriptRequest::new(with_shebang_python(PROBE_CONFIGURED_SCRIPT))
            .arg(&configured.colab)
            .arg(&configured.helper_python)
            .login_shell()
            .timeout(Duration::from_secs(60));
        req.env = env.to_vec();
        let out = self.run_quiet(req, cancel)?;
        report.apply_probe_output(&out.stdout);
        let resolved = if configured.needs_resolution() {
            parse_resolution(&configured.colab, &out.stdout)?
        } else {
            configured.clone()
        };
        let version = parse_probe_version_output(&out.stdout);
        Ok(ConfiguredProbe::Ready {
            report,
            toolchain: resolved,
            version,
        })
    }

    fn probe_wsl(&self, cancel: &CancelToken) -> Result<(ProbeReport, bool)> {
        let mut report = ProbeReport::default();
        if let Host::Wsl { .. } = self {
            if !cfg!(windows) {
                report.errors.push("wsl requires Windows".into());
                return Ok((report, false));
            }
            let inv = Invocation {
                program: "wsl.exe".into(),
                args: vec!["-l".into(), "-q".into()],
                env: vec![("WSL_UTF8".into(), "1".into())],
                env_remove: Vec::new(),
                no_window: true,
                process_group: false,
            };
            match spawn_invocation(&inv, Stdio::null()) {
                Ok(child) => {
                    let mut child = HostChild::start(Host::Local, child, None, true, None);
                    child.direct = true;
                    match collect(
                        &mut child,
                        Some(Duration::from_secs(30)),
                        cancel,
                        &mut |_| LineAction::Continue,
                    ) {
                        Ok(out) => {
                            report.wsl_installed = true;
                            // Without a usable WSL (no distribution, or only the inbox
                            // stub that offers `--install`) `wsl -l` fails and prints
                            // a message or its usage on stdout, which is not a distro list.
                            if out.success() {
                                report.wsl_distros = parse_wsl_distros(&out.stdout);
                            } else {
                                report.errors.push(format!(
                                    "wsl -l failed: {}",
                                    tail(&format!("{}\n{}", out.stdout, out.stderr), 400)
                                ));
                            }
                        }
                        Err(e) if e.is(ErrorKind::Cancelled) => return Err(e),
                        Err(e) => report.errors.push(e.to_string()),
                    }
                }
                Err(e) => {
                    report.errors.push(format!("wsl.exe: {e}"));
                    return Ok((report, false));
                }
            }
            if report.wsl_distros.is_empty() {
                return Ok((report, false));
            }
        }
        Ok((report, true))
    }
}

pub(crate) enum ConfiguredProbe {
    HostNotReady(ProbeReport),
    Ready {
        report: ProbeReport,
        toolchain: Toolchain,
        version: ScriptOutput,
    },
}

fn parse_probe_version_output(stdout: &str) -> ScriptOutput {
    let mut code = None;
    let mut lines = Vec::new();
    for line in stdout.lines() {
        let Some(rest) = line.strip_prefix("CPG ") else {
            continue;
        };
        if let Some(c) = rest.strip_prefix("colab_version_code=") {
            code = c.trim().parse().ok();
        } else if let Some(l) = rest.strip_prefix("colab_version_out=") {
            lines.push(l);
        }
    }
    ScriptOutput {
        code,
        stdout: lines.join("\n"),
        stderr: String::new(),
        killed: false,
    }
}

fn parse_wsl_distros(stdout: &str) -> Vec<String> {
    stdout
        .lines()
        .map(|l| l.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}'))
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Shell function for the scripts below: prints the interpreter that runs the entry script
/// `$1`, read from its shebang, or the `python` next to it for the `#!/bin/sh` launcher that
/// `uv` and pip write. Prints nothing when the script names none.
const SHEBANG_PYTHON: &str = r#"shebang_python() {
  l1=$(head -n 1 -- "$1" 2>/dev/null)
  l2=$(sed -n 2p -- "$1" 2>/dev/null)
  case "$l1" in
    '#!/bin/sh'*|'#!/usr/bin/env sh'*) case "$l2" in *exec*) printf %s "$(dirname -- "$1")/python" ;; esac ;;
    '#!'*) set -- ${l1#??}; case "$1" in */env) command -v "$2" 2>/dev/null ;; *) printf %s "$1" ;; esac ;;
  esac
}
"#;

fn with_shebang_python(script: &str) -> String {
    format!("{SHEBANG_PYTHON}{script}")
}

/// Probe script: prints `CPG key=value` lines.
///
/// `uv` installs `colab` (and its own installer puts `uv`) in `~/.local/bin`, but only the
/// user's own shell profile adds it to `PATH`. On macOS that profile is zsh's, which `bash -l`
/// never reads, so the directory is appended here; anything earlier on `PATH` still wins.
const PROBE_SCRIPT: &str = r#"PATH="$PATH:$HOME/.local/bin"
for t in bash ssh ssh-keygen git uv python3 colab; do
  p=$(command -v "$t" 2>/dev/null) && printf 'CPG %s=%s\n' "$t" "$p"
done
if c=$(command -v colab 2>/dev/null); then
  r=$(readlink -f "$c" 2>/dev/null || printf %s "$c")
  py=$(shebang_python "$r")
  [ -n "$py" ] && printf 'CPG helper_python=%s\n' "$py"
  if [ -n "$py" ]; then
    "$py" -c 'import keyring' >/dev/null 2>&1 &
    kr_pid=$!
  fi
  v=$("$c" version 2>/dev/null | head -n 1)
  printf 'CPG colab_version=%s\n' "${v#Version: }"
  if [ -n "$py" ]; then
    wait "$kr_pid" && printf 'CPG keyring=ok\n'
  fi
fi
[ -f "$HOME/.ssh/id_ed25519.pub" ] || [ -f "$HOME/.ssh/id_ecdsa.pub" ] && printf 'CPG ssh_key=present\n'
printf 'CPG home=%s\n' "$HOME"
"#;

/// Combined probe script when a `colab` toolchain is configured: probes host
/// tools without touching any `colab` on PATH, optionally resolves
/// `helper_python` from `$1`, runs `"$1" version`, and checks `import keyring`.
const PROBE_CONFIGURED_SCRIPT: &str = r#"orig_path=$PATH
PATH="$PATH:$HOME/.local/bin"
for t in bash ssh ssh-keygen git uv python3; do
  p=$(command -v "$t" 2>/dev/null) && printf 'CPG %s=%s\n' "$t" "$p"
done
PATH=$orig_path
[ -f "$HOME/.ssh/id_ed25519.pub" ] || [ -f "$HOME/.ssh/id_ecdsa.pub" ] && printf 'CPG ssh_key=present\n'
printf 'CPG home=%s\n' "$HOME"
c=$1
py=$2
if [ -z "$py" ]; then
  [ -e "$c" ] || { echo "CPG reason=not_found"; exit 0; }
  r=$(readlink -f -- "$c" 2>/dev/null || printf %s "$c")
  [ -f "$r" ] || { echo "CPG reason=not_a_file"; exit 0; }
  [ -x "$r" ] || { echo "CPG reason=not_executable"; exit 0; }
  py=$(shebang_python "$r")
  case "$py" in *python*) ;; *) echo "CPG reason=no_python_shebang"; exit 0 ;; esac
  [ -x "$py" ] || { printf 'CPG interpreter=%s\nCPG reason=interpreter_missing\n' "$py"; exit 0; }
  printf 'CPG helper_python=%s\n' "$py"
fi
"$py" -c 'import keyring' >/dev/null 2>&1 &
kr_pid=$!
v_out=$("$c" version 2>&1)
v_code=$?
wait "$kr_pid"
kr_code=$?
printf 'CPG colab_version_code=%s\n' "$v_code"
while IFS= read -r v_line || [ -n "$v_line" ]; do
  printf 'CPG colab_version_out=%s\n' "$v_line"
done <<<"$v_out"
if [ "$v_code" -eq 0 ] && [ "$kr_code" -eq 0 ]; then
  printf 'CPG keyring=ok\n'
fi
"#;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeReport {
    /// `wsl.exe` answered (Windows only).
    pub wsl_installed: bool,
    /// Installed WSL distributions (default first, as `wsl -l -q` lists them).
    pub wsl_distros: Vec<String>,
    /// Paths of tools found on the host `PATH` (login shell).
    pub bash: Option<String>,
    pub ssh: Option<String>,
    pub ssh_keygen: Option<String>,
    /// `git` path (on the host; plugin clones use the local `git`).
    pub git: Option<String>,
    pub uv: Option<String>,
    pub python3: Option<String>,
    pub colab: Option<String>,
    pub colab_version: Option<String>,
    /// Interpreter of the `colab` entry script (runs the account helper).
    pub helper_python: Option<String>,
    /// The helper interpreter can `import keyring`.
    pub keyring_ok: bool,
    /// `~/.ssh/id_ed25519.pub` or `id_ecdsa.pub` exists.
    pub ssh_key_present: bool,
    pub home: Option<String>,
    /// Problems encountered while probing (log text).
    pub errors: Vec<String>,
}

impl ProbeReport {
    /// Parses `CPG key=value` lines produced by the probe script.
    pub fn apply_probe_output(&mut self, stdout: &str) {
        for line in stdout.lines() {
            let Some(rest) = line.strip_prefix("CPG ") else {
                continue;
            };
            let Some((k, v)) = rest.split_once('=') else {
                continue;
            };
            let v = v.trim().to_owned();
            let val = if v.is_empty() { None } else { Some(v) };
            match k {
                "bash" => self.bash = val,
                "ssh" => self.ssh = val,
                "ssh-keygen" => self.ssh_keygen = val,
                "git" => self.git = val,
                "uv" => self.uv = val,
                "python3" => self.python3 = val,
                "colab" => self.colab = val,
                "colab_version" => self.colab_version = val,
                "helper_python" => self.helper_python = val,
                "keyring" => self.keyring_ok = val.as_deref() == Some("ok"),
                "ssh_key" => self.ssh_key_present = val.as_deref() == Some("present"),
                "home" => self.home = val,
                _ => {}
            }
        }
    }

    /// The toolchain, when both paths were found.
    pub fn toolchain(&self) -> Option<Toolchain> {
        Some(Toolchain {
            colab: self.colab.clone()?,
            helper_python: self.helper_python.clone()?,
        })
    }
}

/// Paths (as seen by the host shell) of the `colab` executable and the Python
/// interpreter that runs it (and therefore has its `keyring` and `google-auth`).
///
/// An empty `helper_python` (see [`Toolchain::from_colab_path`]) means "derive
/// it from the shebang of `colab`"; the real backend does so on first use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Toolchain {
    /// Absolute path of `colab`.
    pub colab: String,
    /// Absolute path of the CLI's Python interpreter (empty: derive it).
    pub helper_python: String,
}

/// Validates a `colab` path on the host and derives its interpreter. Prints
/// `CPG key=value` lines; `reason=` explains a failure.
const RESOLVE_SCRIPT: &str = r#"c=$1
[ -e "$c" ] || { echo "CPG reason=not_found"; exit 0; }
r=$(readlink -f -- "$c" 2>/dev/null || printf %s "$c")
[ -f "$r" ] || { echo "CPG reason=not_a_file"; exit 0; }
[ -x "$r" ] || { echo "CPG reason=not_executable"; exit 0; }
py=$(shebang_python "$r")
case "$py" in *python*) ;; *) echo "CPG reason=no_python_shebang"; exit 0 ;; esac
[ -x "$py" ] || { printf 'CPG interpreter=%s
CPG reason=interpreter_missing
' "$py"; exit 0; }
printf 'CPG helper_python=%s
' "$py"
"#;

impl Toolchain {
    /// A toolchain from an overridden `colab` path only; the interpreter is
    /// derived from its shebang on first use ([`Toolchain::resolve`]).
    pub fn from_colab_path(colab: impl Into<String>) -> Toolchain {
        Toolchain {
            colab: colab.into(),
            helper_python: String::new(),
        }
    }

    pub fn needs_resolution(&self) -> bool {
        self.helper_python.is_empty()
    }

    /// Checks `colab` on the host (absolute, exists, executable, a Python
    /// entry script) and fills in `helper_python` from its shebang (also the
    /// `uv` / pip `#!/bin/sh` launcher form). Runs no Python. Spawns a host
    /// script: real mode only. Failures are `InvalidInput` with
    /// `field = "colab_path"`, `value`, and `reason`: `not_absolute`,
    /// `not_found`, `not_a_file`, `not_executable`, `no_python_shebang`, or
    /// `interpreter_missing` (with `interpreter`).
    pub fn resolve(
        &self,
        host: &Host,
        env: &[(String, String)],
        cancel: &CancelToken,
    ) -> Result<Toolchain> {
        if !self.needs_resolution() {
            return Ok(self.clone());
        }
        if !self.colab.starts_with('/') {
            return Err(colab_path_error(&self.colab, "not_absolute", None));
        }
        let mut req = ScriptRequest::new(with_shebang_python(RESOLVE_SCRIPT))
            .arg(&self.colab)
            .login_shell()
            .timeout(Duration::from_secs(60));
        req.env = env.to_vec();
        let out = host.run_quiet(req, cancel)?;
        parse_resolution(&self.colab, &out.stdout)
    }
}

fn colab_path_error(path: &str, reason: &str, interpreter: Option<&str>) -> Error {
    let what = match reason {
        "not_absolute" => "give the absolute path of the colab executable on the host",
        "not_found" => "no file at this path on the host; check the path (inside WSL on Windows)",
        "not_a_file" => "the path is not a regular file",
        "not_executable" => {
            "the file is not executable (chmod +x, or point at the installed entry script)"
        }
        "no_python_shebang" => {
            "not a Python entry script; point at the colab installed by uv or pip"
        }
        "interpreter_missing" => {
            "the interpreter named in its shebang does not exist; reinstall the CLI"
        }
        _ => "invalid colab path",
    };
    let mut e = Error::invalid("colab_path", what)
        .with("value", path)
        .with("reason", reason);
    if let Some(i) = interpreter {
        e = e.with("interpreter", i);
    }
    e
}

pub fn parse_resolution(colab: &str, stdout: &str) -> Result<Toolchain> {
    let mut helper = None;
    let mut reason = None;
    let mut interpreter = None;
    for line in stdout.lines() {
        let Some((k, v)) = line.strip_prefix("CPG ").and_then(|r| r.split_once('=')) else {
            continue;
        };
        match k {
            "helper_python" => helper = Some(v.trim().to_owned()),
            "reason" => reason = Some(v.trim().to_owned()),
            "interpreter" => interpreter = Some(v.trim().to_owned()),
            _ => {}
        }
    }
    match (helper, reason) {
        (Some(h), None) if !h.is_empty() => Ok(Toolchain {
            colab: colab.to_owned(),
            helper_python: h,
        }),
        (_, Some(r)) => Err(colab_path_error(colab, &r, interpreter.as_deref())),
        _ => Err(Error::new(ErrorKind::Parse).detail(tail(stdout, 300))),
    }
}

#[cfg(any(unix, test))]
const LOGIN_ENV_MARKER: &[u8] = b"\x1eCPG-ENV\0";
#[cfg(any(unix, test))]
const LOGIN_ENV_END: &[u8] = b"\x1eCPG-ENV-END\0";

#[cfg(any(unix, test))]
#[derive(Debug, Default, PartialEq, Eq)]
struct LoginEnvDelta {
    set: Vec<(String, String)>,
    unset: Vec<String>,
}

/// Login-profile environment changes cached once per process, so local `bash -c`
/// commands still see `PATH`, `XDG_DATA_HOME`, proxies, and `unset`s from profile
/// files without re-sourcing the profile on every spawn.
#[cfg(unix)]
fn local_login_env_delta() -> &'static LoginEnvDelta {
    use std::collections::HashMap;
    use std::io::Read as _;
    use std::os::unix::process::CommandExt as _;
    use std::sync::{OnceLock, mpsc};

    static DELTA: OnceLock<LoginEnvDelta> = OnceLock::new();
    DELTA.get_or_init(|| {
        let base: HashMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        // Use bash's `compgen -e` builtin instead of `env -0` so older macOS
        // `/usr/bin/env` (which lacks `-0`) works without an external binary.
        let Ok(mut child) = Command::new("bash")
            .args([
                "-lc",
                r#"__cpg_dump() { local __cpg_keys __cpg_k; __cpg_keys=$(compgen -e) || return 1; printf '\036CPG-ENV\0'; while IFS= read -r __cpg_k; do [ -n "$__cpg_k" ] && printf '%s=%s\0' "$__cpg_k" "${!__cpg_k}"; done <<< "$__cpg_keys"; printf '\036CPG-ENV-END\0'; }; __cpg_dump"#,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
        else {
            return LoginEnvDelta::default();
        };
        let Some(mut stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return LoginEnvDelta::default();
        };
        let (tx, rx) = mpsc::sync_channel(1);
        thread::spawn(move || {
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                match stdout.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        if buf.windows(LOGIN_ENV_END.len()).any(|w| w == LOGIN_ENV_END) {
                            break;
                        }
                    }
                }
            }
            let _ = tx.send(buf);
        });
        let captured = rx.recv_timeout(Duration::from_secs(5)).ok();
        let deadline = Instant::now() + Duration::from_secs(1);
        let exited = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                _ => break None,
            }
        };
        if exited.is_none() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let Some(buf) = captured else {
            return LoginEnvDelta::default();
        };
        if exited.is_some_and(|s| !s.success()) {
            return LoginEnvDelta::default();
        }
        parse_login_env_delta(&buf, &base)
    })
}

#[cfg(any(unix, test))]
fn is_shell_internal_env_key(k: &str) -> bool {
    matches!(
        k,
        "SHLVL" | "_" | "PWD" | "OLDPWD" | "BASH_EXECUTION_STRING"
    )
}

#[cfg(any(unix, test))]
fn parse_login_env_delta(
    stdout: &[u8],
    base: &std::collections::HashMap<String, String>,
) -> LoginEnvDelta {
    use std::collections::HashSet;

    let Some(start) = stdout
        .windows(LOGIN_ENV_MARKER.len())
        .position(|w| w == LOGIN_ENV_MARKER)
    else {
        return LoginEnvDelta::default();
    };
    let rest = &stdout[start + LOGIN_ENV_MARKER.len()..];
    let Some(end) = rest
        .windows(LOGIN_ENV_END.len())
        .position(|w| w == LOGIN_ENV_END)
    else {
        return LoginEnvDelta::default();
    };
    let mut set = Vec::new();
    let mut seen = HashSet::new();
    for entry in rest[..end].split(|&b| b == 0) {
        let Ok(s) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((k, v)) = s.split_once('=') else {
            continue;
        };
        if is_shell_internal_env_key(k) {
            continue;
        }
        seen.insert(k);
        if base.get(k).map(String::as_str) != Some(v) {
            set.push((k.to_owned(), v.to_owned()));
        }
    }
    if seen.is_empty() {
        return LoginEnvDelta::default();
    }
    let mut unset: Vec<String> = base
        .keys()
        .filter(|k| !is_shell_internal_env_key(k) && !seen.contains(k.as_str()))
        .cloned()
        .collect();
    unset.sort();
    LoginEnvDelta { set, unset }
}

fn spawn_invocation(inv: &Invocation, stdin: Stdio) -> std::io::Result<Child> {
    let mut cmd = Command::new(&inv.program);
    cmd.args(&inv.args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for k in &inv.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &inv.env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        if inv.process_group {
            cmd.process_group(0);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        if inv.no_window {
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
    }
    cmd.spawn()
}

fn exit_status_code(status: std::process::ExitStatus, direct: bool) -> Option<i32> {
    if let Some(code) = status.code() {
        return Some(code);
    }
    #[cfg(unix)]
    if !direct {
        use std::os::unix::process::ExitStatusExt as _;
        return status.signal().map(|sig| 128 + sig);
    }
    let _ = direct;
    None
}

/// A running script. Dropping it kills the whole process tree.
pub struct HostChild {
    host: Host,
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Line>,
    pgid: Arc<Mutex<Option<u32>>>,
    exit: Option<Option<i32>>,
    direct: bool,
}

impl std::fmt::Debug for HostChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostChild")
            .field("host", &self.host)
            .field("pid", &self.child.id())
            .finish()
    }
}

impl HostChild {
    /// `wsl` marks output that passes through `wsl.exe`, which may be UTF-16LE.
    fn start(
        host: Host,
        mut child: Child,
        stdin: Option<ChildStdin>,
        wsl: bool,
        initial_pgid: Option<u32>,
    ) -> HostChild {
        let (tx, rx) = mpsc::channel();
        let pgid = Arc::new(Mutex::new(initial_pgid));
        if let Some(out) = child.stdout.take() {
            spawn_reader(out, Stream::Stdout, wsl, tx.clone(), pgid.clone());
        }
        if let Some(err) = child.stderr.take() {
            spawn_reader(err, Stream::Stderr, wsl, tx, pgid.clone());
        }
        HostChild {
            host,
            child,
            stdin,
            lines: rx,
            pgid,
            exit: None,
            direct: false,
        }
    }

    /// Waits up to `timeout` for the next output line. `Err(Disconnected)`
    /// means both streams are closed.
    pub fn recv_line(&self, timeout: Duration) -> std::result::Result<Line, RecvTimeoutError> {
        self.lines.recv_timeout(timeout)
    }

    /// Writes to stdin (only with [`StdinMode::Pipe`]).
    pub fn write_stdin(&mut self, data: &[u8]) -> Result<()> {
        match self.stdin.as_mut() {
            Some(pipe) => {
                pipe.write_all(data)?;
                pipe.flush()?;
                Ok(())
            }
            None => Err(Error::new(ErrorKind::Io).detail("stdin is not a pipe")),
        }
    }

    /// Closes stdin (EOF for the script).
    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    /// Takes ownership of the stdin pipe (only with [`StdinMode::Pipe`]).
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.stdin.take()
    }

    /// Returns the exit code if the process has exited (`Some(None)` = signal).
    pub fn try_wait(&mut self) -> Option<Option<i32>> {
        if self.exit.is_none()
            && let Ok(Some(status)) = self.child.try_wait()
        {
            self.exit = Some(exit_status_code(status, self.direct));
        }
        self.exit
    }

    pub fn wait(&mut self) -> Option<i32> {
        if let Some(code) = self.exit {
            return code;
        }
        let code = self
            .child
            .wait()
            .ok()
            .and_then(|s| exit_status_code(s, self.direct));
        self.exit = Some(code);
        code
    }

    /// The job's process group id, waiting up to `limit` for the wrapper to report it. The job
    /// runs in a group of its own, so a kill that came before the report would miss it.
    fn await_pgid(&mut self, limit: Duration) -> Option<u32> {
        let deadline = Instant::now() + limit;
        loop {
            if let Some(id) = *self.pgid.lock().unwrap_or_else(|e| e.into_inner()) {
                return Some(id);
            }
            if Instant::now() >= deadline || self.try_wait().is_some() {
                return None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Kills the process tree (idempotent).
    pub fn kill(&mut self) {
        if self.try_wait().is_some() {
            return;
        }
        let pgid = if self.direct {
            None
        } else {
            self.await_pgid(Duration::from_secs(5))
        };
        if let Some(pgid) = pgid {
            let req = ScriptRequest::new(KILL_SCRIPT).arg(pgid.to_string());
            if let Ok(inv) = self.host.invocation(&req, false)
                && let Ok(mut killer) = spawn_invocation(&inv, Stdio::null())
            {
                let deadline = Instant::now() + Duration::from_secs(10);
                while Instant::now() < deadline {
                    // Reap a local process-group leader as soon as SIGTERM ends it,
                    // so `kill -0 -- "-$pgid"` does not wait on a zombie.
                    let _ = self.try_wait();
                    if let Ok(Some(_)) = killer.try_wait() {
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                let _ = killer.kill();
                let _ = killer.wait();
            }
        }
        if self.exit.is_none() {
            let _ = self.child.kill();
            let code = self
                .child
                .wait()
                .ok()
                .and_then(|s| exit_status_code(s, self.direct));
            self.exit = Some(code);
        }
    }
}

impl Drop for HostChild {
    fn drop(&mut self) {
        self.stdin = None;
        self.kill();
    }
}

/// `wsl.exe` writes its own messages (usage, errors, `-l`) in UTF-16LE whenever it
/// ignores `WSL_UTF8`: the inbox stub on Windows without WSL and older WSL builds do.
/// Linux programs behind it write UTF-8, which never contains NUL, so a NUL in a
/// high-byte position of the first bytes marks a UTF-16LE stream.
struct LineDecoder {
    utf16: Option<bool>,
    pending: Vec<u8>,
}

impl LineDecoder {
    fn new(detect_utf16: bool) -> Self {
        LineDecoder {
            utf16: if detect_utf16 { None } else { Some(false) },
            pending: Vec::new(),
        }
    }

    fn push(&mut self, bytes: &[u8], out: &mut Vec<String>) {
        self.pending.extend_from_slice(bytes);
        if self.utf16.is_none() {
            self.utf16 = detect_utf16(&self.pending);
        }
        match self.utf16 {
            Some(false) => {
                while let Some(pos) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=pos).collect();
                    out.push(decode_line(&line[..line.len() - 1], false));
                }
            }
            Some(true) => {
                while let Some(unit) = self
                    .pending
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .position(|u| *u == [b'\n', 0])
                {
                    let line: Vec<u8> = self.pending.drain(..unit * 2 + 2).collect();
                    out.push(decode_line(&line[..line.len() - 2], true));
                }
            }
            None => {}
        }
    }

    fn finish(self) -> Option<String> {
        if self.pending.is_empty() {
            return None;
        }
        Some(decode_line(&self.pending, self.utf16.unwrap_or(false)))
    }
}

/// `None` until the first line break. wsl.exe's UTF-16LE messages contain ASCII (or end
/// in `0D 00 0A 00`), so a NUL in a high-byte position shows up by then.
fn detect_utf16(p: &[u8]) -> Option<bool> {
    if p.starts_with(&[0xff, 0xfe]) || p.iter().skip(1).step_by(2).any(|&b| b == 0) {
        return Some(true);
    }
    p.contains(&b'\n').then_some(false)
}

fn decode_line(bytes: &[u8], utf16: bool) -> String {
    let mut text = if utf16 {
        let units: Vec<u16> = bytes
            .chunks(2)
            .map(|u| u16::from_le_bytes([u[0], u.get(1).copied().unwrap_or(0)]))
            .collect();
        let units = units.strip_prefix(&[0xfeff]).unwrap_or(&units);
        String::from_utf16_lossy(units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    if text.ends_with('\r') {
        text.pop();
    }
    text
}

/// `$1`: how long to wait for the session bus socket, in tenths of a second.
const KEEPALIVE_SCRIPT: &str = r#"case ${DBUS_SESSION_BUS_ADDRESS-} in
unix:path=*)
  sock=${DBUS_SESSION_BUS_ADDRESS#unix:path=}
  sock=${sock%%[,;]*}
  i=0
  while [ ! -S "$sock" ] && [ "$i" -lt "$1" ]; do sleep 0.1; i=$((i + 1)); done
  ;;
esac
printf '%s\n' __CPG_KEEPALIVE_READY__
cat >/dev/null"#;

/// Also printed when the wait for the bus runs out: a missing bus must not block the app.
const KEEPALIVE_READY: &str = "__CPG_KEEPALIVE_READY__";

const KEEPALIVE_BUS_WAIT_TENTHS: u32 = 100;

/// The bus wait plus starting WSL itself.
const KEEPALIVE_READY_TIMEOUT: Duration = Duration::from_secs(20);

/// Keeps a WSL distribution running while it is held.
///
/// WSL stops a distribution shortly after its last command ends, and the user's
/// keyring daemon stops with it. The next command starts a new daemon whose
/// keyring is locked again, so background polls would ask for the keyring
/// password again and again. One idle process, open between commands,
/// keeps the distribution (and the unlocked keyring) up. It reads stdin until
/// EOF: dropping the keepalive closes that pipe, and so does the app exiting
/// for any reason, so it never outlives the app.
///
/// A freshly started distribution also brings its D-Bus session bus up a moment
/// after the first command runs, and the keyring is reached through that bus: a
/// command started before it finds no keyring at all. So each start of the idle
/// process first waits for the bus, and [`HostKeepalive::ensure`] returns only
/// then.
///
/// A no-op on [`Host::Local`], which nothing stops between commands.
#[derive(Debug)]
pub struct HostKeepalive {
    host: Host,
    child: Mutex<Option<HostChild>>,
}

impl HostKeepalive {
    /// Spawns nothing until [`HostKeepalive::ensure`].
    pub fn new(host: Host) -> HostKeepalive {
        HostKeepalive {
            host,
            child: Mutex::new(None),
        }
    }

    /// Restarts the process if it ended (after `wsl --shutdown`, for example). After
    /// a start it returns only once the session bus is up, and callers that arrive
    /// meanwhile wait for the same start.
    pub fn ensure(&self) {
        if !matches!(self.host, Host::Wsl { .. }) {
            return;
        }
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(child) = slot.as_mut()
            && child.try_wait().is_none()
        {
            return;
        }
        *slot = self
            .host
            .spawn(keepalive_request(KEEPALIVE_BUS_WAIT_TENTHS))
            .ok();
        if let Some(child) = slot.as_ref() {
            wait_until_ready(child, KEEPALIVE_READY_TIMEOUT);
        }
    }

    pub fn is_running(&self) -> bool {
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_mut()
            .is_some_and(|child| child.try_wait().is_none())
    }
}

impl Drop for HostKeepalive {
    fn drop(&mut self) {
        let slot = self.child.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(mut child) = slot.take() {
            // EOF ends it. Wait off the caller's thread, and only kill the process
            // group (through another `wsl.exe`) if it is still there after that.
            child.close_stdin();
            thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while child.try_wait().is_none() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(50));
                }
            });
        }
    }
}

fn keepalive_request(bus_wait_tenths: u32) -> ScriptRequest {
    ScriptRequest::new(KEEPALIVE_SCRIPT)
        .arg(bus_wait_tenths.to_string())
        .stdin_pipe()
}

fn wait_until_ready(child: &HostChild, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match child.recv_line(left) {
            Ok(line) if line.stream == Stream::Stdout && line.text == KEEPALIVE_READY => {
                return true;
            }
            Ok(_) => {}
            Err(_) => return false,
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(
    mut r: R,
    stream: Stream,
    wsl: bool,
    tx: Sender<Line>,
    pgid: Arc<Mutex<Option<u32>>>,
) {
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut decoder = LineDecoder::new(wsl);
        let mut lines = Vec::new();
        let emit = |text: String| -> bool {
            if stream == Stream::Stderr
                && let Some(id) = text.strip_prefix(PGID_MARKER)
            {
                if let Ok(id) = id.trim().parse::<u32>() {
                    *pgid.lock().unwrap_or_else(|e| e.into_inner()) = Some(id);
                }
                return true;
            }
            tx.send(Line { stream, text }).is_ok()
        };
        loop {
            match r.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    decoder.push(&buf[..n], &mut lines);
                    for text in lines.drain(..) {
                        if !emit(text) {
                            return;
                        }
                    }
                }
            }
        }
        if let Some(text) = decoder.finish() {
            emit(text);
        }
    });
}

fn collect(
    child: &mut HostChild,
    timeout: Option<Duration>,
    cancel: &CancelToken,
    on_line: &mut dyn FnMut(&Line) -> LineAction,
) -> Result<ScriptOutput> {
    let start = Instant::now();
    let mut out = ScriptOutput::default();
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut drain_deadline: Option<Instant> = None;
    loop {
        match child.recv_line(Duration::from_millis(50)) {
            Ok(line) => {
                let action = if out.killed {
                    LineAction::Continue
                } else {
                    on_line(&line)
                };
                match line.stream {
                    Stream::Stdout => stdout.push(line.text),
                    Stream::Stderr => stderr.push(line.text),
                }
                if action == LineAction::Kill {
                    out.killed = true;
                    child.kill();
                    drain_deadline = Some(Instant::now() + Duration::from_secs(2));
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if let Some(d) = drain_deadline {
            if Instant::now() > d {
                break;
            }
            continue;
        }
        if cancel.is_cancelled() {
            child.kill();
            return Err(Error::cancelled());
        }
        if let Some(t) = timeout
            && start.elapsed() > t
        {
            child.kill();
            return Err(Error::new(ErrorKind::Timeout).detail(tail(&stderr.join("\n"), 400)));
        }
    }
    out.code = if out.killed {
        child.try_wait().flatten()
    } else {
        child.wait()
    };
    out.stdout = stdout.join("\n");
    out.stderr = stderr.join("\n");
    Ok(out)
}

/// Last `max` bytes of `s` (on a char boundary), for error details.
pub fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.trim().to_owned();
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].trim().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode(s: &str) -> String {
        String::from_utf8(B64.decode(s).unwrap()).unwrap()
    }

    #[test]
    fn wsl_invocation_is_base64_only_after_the_bootstrap() {
        let host = Host::Wsl {
            distro: Some("Ubuntu-24.04".into()),
        };
        let req = ScriptRequest::new("printf '%s' \"$1\"")
            .arg("héllo \"world\" $(rm -rf /)")
            .env("COLAB_X", "a b\nc");
        let inv = host.invocation(&req, true).unwrap();
        assert_eq!(inv.program, "wsl.exe");
        assert!(inv.no_window);
        assert_eq!(inv.env, vec![("WSL_UTF8".to_owned(), "1".to_owned())]);
        assert_eq!(
            &inv.args[..7],
            &[
                "-d",
                "Ubuntu-24.04",
                "-e",
                "bash",
                "-lc",
                BOOTSTRAP,
                SCRIPT_NAME
            ]
        );
        let rest = &inv.args[7..];
        let b64ish = |s: &str| {
            s.chars()
                .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
        };
        assert!(rest.iter().all(|a| b64ish(a)), "{rest:?}");
        assert_eq!(decode(&rest[0]), BOOT_BODY);
        assert_eq!(decode(&rest[1]), req.script);
        assert_eq!(rest[2], "1");
        assert_eq!(rest[3], "1");
        assert_eq!(decode(&rest[4]), "COLAB_X=a b\nc");
        assert_eq!(decode(&rest[5]), "héllo \"world\" $(rm -rf /)");
    }

    #[test]
    fn default_distro_omits_dash_d() {
        let inv = Host::Wsl { distro: None }
            .invocation(&ScriptRequest::new("true"), false)
            .unwrap();
        assert_eq!(&inv.args[..3], &["-e", "bash", "-lc"]);
        assert_eq!(inv.args[7], "0");
    }

    #[test]
    fn bad_distro_and_env_key_are_rejected() {
        let host = Host::Wsl {
            distro: Some("-x".into()),
        };
        assert!(
            host.invocation(&ScriptRequest::new("true"), true)
                .unwrap_err()
                .is(ErrorKind::InvalidInput)
        );
        let host = Host::Wsl { distro: None };
        let req = ScriptRequest::new("true").env("BAD-KEY", "x");
        assert!(
            host.invocation(&req, true)
                .unwrap_err()
                .is(ErrorKind::InvalidInput)
        );
    }

    #[test]
    fn oversized_wsl_command_line_is_refused() {
        let req = ScriptRequest::new("true").arg("x".repeat(40_000));
        let err = Host::Wsl { distro: None }
            .invocation(&req, true)
            .unwrap_err();
        assert!(err.is(ErrorKind::CommandTooLong));
    }

    #[cfg(unix)]
    #[test]
    fn local_invocation_runs_bash_directly_with_process_env() {
        let req = ScriptRequest::new("true").env("HOME", "/tmp/x").arg("a");
        let inv = Host::Local.invocation(&req, true).unwrap();
        assert_eq!(inv.program, "bash");
        assert_eq!(inv.env, vec![("HOME".to_owned(), "/tmp/x".to_owned())]);
        assert_eq!(inv.args, vec!["-c", "true", SCRIPT_NAME, "a"]);
        assert!(inv.process_group);

        let login = Host::Local
            .invocation(&ScriptRequest::new("true").login_shell(), false)
            .unwrap();
        assert_eq!(login.args, vec!["-lc", "true", SCRIPT_NAME]);
        assert!(!login.process_group);

        let bad = ScriptRequest::new("true").env("BAD-KEY", "x");
        assert!(
            Host::Local
                .invocation(&bad, true)
                .unwrap_err()
                .is(ErrorKind::InvalidInput)
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_direct_round_trips_args_env_stdin_and_exit_code() {
        let req = ScriptRequest::new(
            "shopt -q login_shell && echo login=1 || echo login=0; printf 'a1=[%s] a2=[%s] n=%s\\n' \"$1\" \"$2\" \"$#\"; printf 'env=[%s]\\n' \"$CPG_T\"; cat; exit 7",
        )
        .arg("héllo 'q' \"d\" $(x) `y`")
        .arg("line1\nline2\n")
        .env("CPG_T", "v=1 ñ\n")
        .stdin_bytes("from stdin ✓\n");
        let out = Host::Local.run_quiet(req, &CancelToken::new()).unwrap();
        assert_eq!(out.code, Some(7));
        assert!(out.stdout.contains("login=0"), "{}", out.stdout);
        assert!(
            out.stdout.contains("a1=[héllo 'q' \"d\" $(x) `y`]"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("a2=[line1\nline2\n] n=2"),
            "{}",
            out.stdout
        );
        assert!(out.stdout.contains("env=[v=1 ñ\n]"), "{}", out.stdout);
        assert!(out.stdout.contains("from stdin ✓"));
        assert!(out.stderr.is_empty(), "{}", out.stderr);
    }

    #[test]
    fn login_env_delta_skips_noise_and_shell_internals() {
        let mut base = std::collections::HashMap::new();
        base.insert("PATH".to_owned(), "/usr/bin".to_owned());
        base.insert("UNCHANGED".to_owned(), "1".to_owned());
        base.insert("REMOVED_BY_PROFILE".to_owned(), "old".to_owned());
        base.insert("SHLVL".to_owned(), "1".to_owned());
        let mut raw = b"profile banner\n".to_vec();
        raw.extend_from_slice(LOGIN_ENV_MARKER);
        raw.extend_from_slice(
            b"PATH=/opt/homebrew/bin:/usr/bin\0UNCHANGED=1\0XDG_DATA_HOME=/data\0SHLVL=2\0_=/usr/bin/env\0PWD=/tmp\0",
        );
        raw.extend_from_slice(LOGIN_ENV_END);
        raw.extend_from_slice(b"TRAILING=ignored\0");
        assert_eq!(
            parse_login_env_delta(&raw, &base),
            LoginEnvDelta {
                set: vec![
                    ("PATH".to_owned(), "/opt/homebrew/bin:/usr/bin".to_owned()),
                    ("XDG_DATA_HOME".to_owned(), "/data".to_owned()),
                ],
                unset: vec!["REMOVED_BY_PROFILE".to_owned()],
            }
        );

        let mut empty = LOGIN_ENV_MARKER.to_vec();
        empty.extend_from_slice(LOGIN_ENV_END);
        assert_eq!(
            parse_login_env_delta(&empty, &base),
            LoginEnvDelta::default()
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_invocation_removes_env_before_applying_overrides() {
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        let inv = Invocation {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "printf 'manifest=[%s] home=[%s]' \"${CARGO_MANIFEST_DIR-unset}\" \"${HOME-unset}\""
                    .into(),
            ],
            env: vec![("HOME".into(), "/override".into())],
            env_remove: vec!["CARGO_MANIFEST_DIR".into(), "HOME".into()],
            no_window: false,
            process_group: false,
        };
        let child = spawn_invocation(&inv, Stdio::null()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "manifest=[unset] home=[/override]"
        );
    }

    #[cfg(windows)]
    #[test]
    fn local_scripts_are_unsupported_on_windows() {
        let err = Host::Local
            .invocation(&ScriptRequest::new("true"), true)
            .unwrap_err();
        assert!(err.is(ErrorKind::Unsupported));
    }

    #[test]
    fn env_keys_and_quoting() {
        assert!(is_env_key("PLUGIN_INPUT_REPO"));
        assert!(is_env_key("_x1"));
        assert!(!is_env_key("1x"));
        assert!(!is_env_key("a-b"));
        assert!(!is_env_key(""));
        assert_eq!(shell_quote("/usr/bin/colab"), "/usr/bin/colab");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
    }

    #[test]
    fn probe_output_parsing() {
        let mut r = ProbeReport::default();
        r.apply_probe_output(
            "motd noise\nCPG colab=/home/u/.local/bin/colab\nCPG helper_python=/home/u/.local/share/uv/tools/google-colab-cli/bin/python\nCPG keyring=ok\nCPG colab_version=0.4.1\n",
        );
        assert_eq!(r.colab_version.as_deref(), Some("0.4.1"));
        assert!(r.keyring_ok);
        let tc = r.toolchain().unwrap();
        assert!(tc.helper_python.ends_with("/bin/python"));

        let ver = parse_probe_version_output(
            "CPG colab_version_code=0\nCPG colab_version_out=Version: 0.8.0\n",
        );
        assert_eq!(ver.code, Some(0));
        assert_eq!(ver.stdout, "Version: 0.8.0");
    }

    #[test]
    fn colab_path_override_resolution() {
        let t = Toolchain::from_colab_path("/opt/colab");
        assert!(t.needs_resolution());
        let ok =
            parse_resolution("/opt/colab", "noise\nCPG helper_python=/venv/bin/python\n").unwrap();
        assert_eq!(ok.helper_python, "/venv/bin/python");
        assert!(!ok.needs_resolution());
        let e = parse_resolution(
            "/opt/colab",
            "CPG interpreter=/gone/python\nCPG reason=interpreter_missing\n",
        )
        .unwrap_err();
        assert!(e.is(ErrorKind::InvalidInput));
        assert_eq!(e.param("field"), Some("colab_path"));
        assert_eq!(e.param("reason"), Some("interpreter_missing"));
        assert_eq!(e.param("interpreter"), Some("/gone/python"));
        assert_eq!(
            parse_resolution("/x", "CPG reason=not_found")
                .unwrap_err()
                .param("reason"),
            Some("not_found")
        );
        assert!(
            parse_resolution("/x", "garbage")
                .unwrap_err()
                .is(ErrorKind::Parse)
        );
        // Relative paths are refused before anything runs.
        let e = Toolchain::from_colab_path("colab")
            .resolve(&Host::Wsl { distro: None }, &[], &CancelToken::new())
            .unwrap_err();
        assert_eq!(e.param("reason"), Some("not_absolute"));
        // An already complete toolchain resolves to itself without spawning.
        let full = Toolchain {
            colab: "/c".into(),
            helper_python: "/p".into(),
        };
        assert_eq!(
            full.resolve(&Host::Wsl { distro: None }, &[], &CancelToken::new())
                .unwrap(),
            full
        );
    }

    fn utf16le(s: &str) -> Vec<u8> {
        s.encode_utf16().flat_map(u16::to_le_bytes).collect()
    }

    fn decode_all(detect_utf16: bool, bytes: &[u8], chunk: usize) -> Vec<String> {
        let mut decoder = LineDecoder::new(detect_utf16);
        let mut lines = Vec::new();
        for part in bytes.chunks(chunk) {
            decoder.push(part, &mut lines);
        }
        lines.extend(decoder.finish());
        lines
    }

    #[test]
    fn wsl_utf16_output_is_decoded() {
        let text = "版权所有(c) Microsoft Corporation。保留所有权利。\r\n用法: wsl.exe [Argument]\r\n\r\n    --install <Options>";
        let want = [
            "版权所有(c) Microsoft Corporation。保留所有权利。",
            "用法: wsl.exe [Argument]",
            "",
            "    --install <Options>",
        ];
        for chunk in [1, 2, 3, 7, 4096] {
            assert_eq!(
                decode_all(true, &utf16le(text), chunk),
                want,
                "chunk {chunk}"
            );
        }
        let mut with_bom = vec![0xff, 0xfe];
        with_bom.extend(utf16le("Ubuntu\r\n"));
        assert_eq!(decode_all(true, &with_bom, 4096), ["Ubuntu"]);
    }

    #[test]
    fn wsl_utf8_lines_are_split_as_soon_as_they_end() {
        let mut decoder = LineDecoder::new(true);
        let mut lines = Vec::new();
        decoder.push(b"\x1eCPG-PGID 1234\nerr", &mut lines);
        assert_eq!(lines, ["\x1eCPG-PGID 1234"]);
        assert_eq!(decoder.finish().as_deref(), Some("err"));
    }

    #[test]
    fn utf8_output_is_unchanged() {
        let text = "中文 ✓ héllo\r\nsecond\nlast";
        let want = ["中文 ✓ héllo", "second", "last"];
        for detect in [true, false] {
            for chunk in [1, 5, 4096] {
                assert_eq!(decode_all(detect, text.as_bytes(), chunk), want);
            }
        }
        // Local output is never treated as UTF-16, whatever it contains.
        assert!(decode_all(false, &utf16le("ab\n"), 4096)[0].contains('\0'));
    }

    #[test]
    fn wsl_distro_list_parsing() {
        assert_eq!(
            parse_wsl_distros("\u{feff}Ubuntu-24.04\n  Debian \n\n"),
            ["Ubuntu-24.04", "Debian"]
        );
    }

    #[test]
    fn tail_respects_char_boundaries() {
        assert_eq!(tail("abc", 10), "abc");
        assert_eq!(tail("ééé", 3), "é");
    }

    /// Runs the exact WSL encoding (positional env) through a local bash.
    #[cfg(unix)]
    #[test]
    fn bootstrap_round_trips_args_env_stdin_and_exit_code() {
        let req = ScriptRequest::new(
            "printf 'a1=[%s] a2=[%s] n=%s\\n' \"$1\" \"$2\" \"$#\"; printf 'env=[%s]\\n' \"$CPG_T\"; cat; exit 7",
        )
        .arg("héllo 'q' \"d\" $(x) `y`")
        .arg("line1\nline2\n")
        .env("CPG_T", "v=1 ñ\n")
        .stdin_bytes("from stdin ✓\n");
        let args = encode_bash_args(&req, true, true).unwrap();
        let inv = Invocation {
            program: "bash".into(),
            args,
            env: vec![],
            env_remove: vec![],
            no_window: false,
            process_group: false,
        };
        let child = spawn_invocation(&inv, Stdio::piped()).unwrap();
        let mut child = HostChild::start(Host::Local, child, None, false, None);
        let mut pipe = child.child.stdin.take().unwrap();
        pipe.write_all("from stdin ✓\n".as_bytes()).unwrap();
        drop(pipe);
        let out = collect(
            &mut child,
            Some(Duration::from_secs(20)),
            &CancelToken::new(),
            &mut |_| LineAction::Continue,
        )
        .unwrap();
        assert_eq!(out.code, Some(7));
        assert!(
            out.stdout.contains("a1=[héllo 'q' \"d\" $(x) `y`]"),
            "{}",
            out.stdout
        );
        assert!(
            out.stdout.contains("a2=[line1\nline2\n] n=2"),
            "{}",
            out.stdout
        );
        assert!(out.stdout.contains("env=[v=1 ñ\n]"), "{}", out.stdout);
        assert!(out.stdout.contains("from stdin ✓"));
        assert!(!out.stderr.contains("CPG-PGID"));
        // bash reports the finished job as `[1]+  Exit 7  ( eval "$__cpg_s" )`.
        assert!(!out.stderr.contains("__cpg"), "{}", out.stderr);
    }

    /// A job ended by a signal leaves only its exit status (128 + the signal), with no report
    /// from bash about it.
    #[cfg(unix)]
    #[test]
    fn a_job_killed_by_a_signal_leaves_only_its_exit_status() {
        let req = ScriptRequest::new("exec sh -c 'kill -KILL $$'");
        let out = Host::Local.run_quiet(req, &CancelToken::new()).unwrap();
        assert_eq!(out.code, Some(128 + 9));
        assert!(!out.stderr.contains("__cpg"), "{}", out.stderr);
    }

    /// Bash's own messages reach error details, so they must not start with
    /// the encoded decoder.
    #[cfg(unix)]
    #[test]
    fn a_missing_command_is_reported_under_a_short_name() {
        let out = Host::Local
            .run_quiet(
                ScriptRequest::new("cpg_no_such_command"),
                &CancelToken::new(),
            )
            .unwrap();
        assert_eq!(out.code, Some(127), "{}", out.stderr);
        let line = out
            .stderr
            .lines()
            .find(|l| l.contains("cpg_no_such_command"))
            .unwrap_or_else(|| panic!("no message about the command: {}", out.stderr));
        assert!(line.starts_with(&format!("{SCRIPT_NAME}: ")), "{line}");
        assert!(
            !out.stderr.contains(&B64.encode(BOOT_BODY)),
            "{}",
            out.stderr
        );
    }

    #[test]
    fn keepalive_runs_only_under_wsl_and_holds_stdin() {
        let local = HostKeepalive::new(Host::Local);
        local.ensure();
        assert!(!local.is_running());
        // Spawns nothing: tests never start `wsl.exe` (DESIGN.md, hard safety rules).
        let wsl = HostKeepalive::new(Host::Wsl { distro: None });
        assert!(!wsl.is_running());
        let req = keepalive_request(KEEPALIVE_BUS_WAIT_TENTHS);
        assert_eq!(req.stdin, StdinMode::Pipe);
        assert_eq!(req.args, vec![KEEPALIVE_BUS_WAIT_TENTHS.to_string()]);
        assert!(req.timeout.is_none());
        let inv = Host::Wsl {
            distro: Some("Ubuntu".into()),
        }
        .invocation(&req, true)
        .unwrap();
        assert_eq!(inv.program, "wsl.exe");
        assert!(inv.no_window);
    }

    /// The keepalive script through the real bootstrap: ready at once without a
    /// bus address, then up until stdin closes.
    #[cfg(unix)]
    #[test]
    fn keepalive_script_ends_at_stdin_eof() {
        let req = keepalive_request(100).env("DBUS_SESSION_BUS_ADDRESS", "");
        let mut child = Host::Local.spawn(req).unwrap();
        assert!(wait_until_ready(&child, Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(300));
        assert!(child.try_wait().is_none(), "ended before stdin closed");
        child.close_stdin();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(child.try_wait(), Some(Some(0)));
    }

    #[cfg(unix)]
    #[test]
    fn keepalive_is_ready_once_the_session_bus_socket_exists() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("bus");
        let addr = format!("unix:path={},guid=0123", sock.display());
        let req = keepalive_request(100).env("DBUS_SESSION_BUS_ADDRESS", addr);
        let child = Host::Local.spawn(req).unwrap();
        assert!(
            !wait_until_ready(&child, Duration::from_millis(600)),
            "ready before the bus socket existed"
        );
        let _bus = std::os::unix::net::UnixListener::bind(&sock).unwrap();
        assert!(wait_until_ready(&child, Duration::from_secs(5)));
    }

    #[cfg(unix)]
    #[test]
    fn keepalive_stops_waiting_for_a_bus_that_never_comes() {
        let dir = tempfile::tempdir().unwrap();
        let addr = format!("unix:path={}", dir.path().join("never").display());
        let req = keepalive_request(3).env("DBUS_SESSION_BUS_ADDRESS", addr);
        let mut child = Host::Local.spawn(req).unwrap();
        assert!(wait_until_ready(&child, Duration::from_secs(5)));
        assert!(
            child.try_wait().is_none(),
            "the keepalive ended after the wait"
        );
    }

    #[cfg(unix)]
    #[test]
    fn kill_takes_down_the_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("survived");
        let req = ScriptRequest::new("(sleep 3; touch \"$1\") & echo started; wait")
            .arg(marker.to_string_lossy().to_string())
            .stdin_pipe();
        let mut child = Host::Local.spawn(req).unwrap();
        let line = child.recv_line(Duration::from_secs(10)).unwrap();
        assert_eq!(line.text, "started");
        // Give the reader a moment to record the group id.
        std::thread::sleep(Duration::from_millis(200));
        child.kill();
        std::thread::sleep(Duration::from_secs(4));
        assert!(!marker.exists(), "background grandchild survived the kill");
    }

    #[cfg(unix)]
    #[test]
    fn a_kill_right_after_the_spawn_waits_for_the_group_id() {
        let mut child = Host::Local
            .spawn(ScriptRequest::new("sleep 30").stdin_pipe())
            .unwrap();
        assert!(child.await_pgid(Duration::from_secs(5)).is_some());
        child.kill();
        assert!(child.try_wait().is_some());
    }

    #[cfg(unix)]
    #[test]
    fn line_callback_can_kill_and_cancel_works() {
        let req = ScriptRequest::new("echo prompt >&2; sleep 30");
        let out = Host::Local
            .run(req, &CancelToken::new(), &mut |l| {
                if l.text == "prompt" {
                    LineAction::Kill
                } else {
                    LineAction::Continue
                }
            })
            .unwrap();
        assert!(out.killed);
        let cancel = CancelToken::new();
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c2.cancel();
        });
        let err = Host::Local
            .run_quiet(ScriptRequest::new("sleep 30"), &cancel)
            .unwrap_err();
        assert!(err.is(ErrorKind::Cancelled));
        let err = Host::Local
            .run_quiet(
                ScriptRequest::new("sleep 30").timeout(Duration::from_millis(300)),
                &CancelToken::new(),
            )
            .unwrap_err();
        assert!(err.is(ErrorKind::Timeout));
    }
}
