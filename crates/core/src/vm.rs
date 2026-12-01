//! Python snippets executed on the VM with `colab exec`.
//!
//! Each snippet prints one `__CPG_RESULT__ <json>` line. Values reach the
//! snippets through `--env` (quoted by the CLI); only base64 text and crate
//! constants are interpolated into code. Snippets pop their `CPG_*` and
//! `PLUGIN_*` variables from the kernel environment so that inputs (secrets in
//! particular) do not linger in the long-lived kernel process.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

use crate::error::{Error, ErrorKind, Result};
use crate::provision::Hardware;
use crate::watchdog::{HEARTBEAT_PATH, VM_BASE};

/// Probes the GPU name and total memory with `nvidia-smi`.
pub const PROBE_HARDWARE: &str = r#"import json, subprocess
_r = {"gpu": None, "vram_mib": None}
try:
    _o = subprocess.run(["nvidia-smi", "--query-gpu=name,memory.total", "--format=csv,noheader,nounits"],
                        capture_output=True, text=True, timeout=60).stdout.strip().splitlines()
    if _o:
        _n, _m = [x.strip() for x in _o[0].split(",")[:2]]
        _r = {"gpu": _n, "vram_mib": int(float(_m))}
except Exception as _e:
    _r["error"] = type(_e).__name__
print("__CPG_RESULT__ " + json.dumps(_r))
"#;

pub fn parse_hardware(v: &serde_json::Value) -> Hardware {
    Hardware {
        gpu: v.get("gpu").and_then(|g| g.as_str()).map(str::to_owned),
        vram_mib: v
            .get("vram_mib")
            .and_then(|m| m.as_u64())
            .map(|m| m.min(u64::from(u32::MAX)) as u32),
    }
}

pub const ENV_RUN_ID: &str = "CPG_RUN_ID";
pub const ENV_SCRIPT_NAME: &str = "CPG_SCRIPT_NAME";
/// Env var with the log byte offset for [`plugin_poll_snippet`].
pub const ENV_LOG_OFFSET: &str = "CPG_LOG_OFFSET";
/// Env var naming (comma-separated) the `PLUGIN_*` variables that hold
/// secrets. The launcher keeps those values in kernel memory only, so that
/// [`plugin_poll_snippet`] can scrub them from what it prints (and therefore
/// from the CLI's local history of executed cells).
pub const ENV_SECRET_KEYS: &str = "CPG_SECRET_KEYS";
/// Env var set to `1` for [`plugin_poll_snippet`] when the run was given secrets. If the
/// kernel no longer holds them (it restarted since the launch), the poll cannot scrub what it
/// prints, so it prints nothing the script wrote: no log and no status text, only the state.
pub const ENV_SCRUB_REQUIRED: &str = "CPG_SCRUB_REQUIRED";

pub fn run_dir(run_id: &str) -> String {
    format!("{VM_BASE}/runs/{run_id}")
}

/// Code that writes the plugin script into its run directory and starts it
/// detached (own session), passing `PLUGIN_*` variables only to the child.
pub fn plugin_launch_snippet(script: &[u8]) -> String {
    let b64 = B64.encode(script);
    format!(
        r#"import base64, json, os, subprocess, sys
_rid = os.environ.pop("{ENV_RUN_ID}")
_name = os.environ.pop("{ENV_SCRIPT_NAME}")
_d = "{VM_BASE}/runs/" + _rid
os.makedirs(_d, exist_ok=True)
_path = _d + "/" + _name
with open(_path, "wb") as _fh:
    _fh.write(base64.b64decode("{b64}"))
_keys = [k for k in os.environ if k.startswith("PLUGIN_")]
_seckeys = [k for k in os.environ.pop("{ENV_SECRET_KEYS}", "").split(",") if k]
globals().setdefault("_cpg_redact", {{}})[_rid] = sorted(
    {{os.environ[k] for k in _seckeys if len(os.environ.get(k, "")) >= 4}}, key=len, reverse=True)
_env = dict(os.environ)
_env.update({{"PLUGIN_RUN_DIR": _d, "PLUGIN_STATUS_FILE": _d + "/status.json",
             "PLUGIN_HEARTBEAT": "{HEARTBEAT_PATH}", "PYTHONUNBUFFERED": "1"}})
for _k in _keys:
    os.environ.pop(_k, None)
_cmd = [sys.executable, "-u", _path] if _name.endswith(".py") else ["bash", _path]
_log = open(_d + "/run.log", "ab")
_p = subprocess.Popen(_cmd, cwd=_d, env=_env, stdin=subprocess.DEVNULL, stdout=_log,
                      stderr=subprocess.STDOUT, start_new_session=True, close_fds=True)
del _env
with open(_d + "/pid", "w") as _fh:
    _fh.write(str(_p.pid))
print("__CPG_RESULT__ " + json.dumps({{"pid": _p.pid, "run_dir": _d}}))
"#
    )
}

/// Log bytes one poll returns at most: what a poll prints comes back through one `colab exec`
/// and is recorded in the CLI's history.
const LOG_CHUNK: u64 = 16 * 1024;
/// The furthest the shown log may be behind the file. A script that writes faster than the
/// polls read is shown from this far back, so the end of the log is always within reach.
const LOG_BACKLOG: u64 = 16 * LOG_CHUNK;
/// Polls that read the whole backlog. A chunk cut short at a line end and the one after it
/// hold more than one chunk together, so twice the chunks in the backlog are enough.
pub const LOG_BACKLOG_READS: u32 = (2 * LOG_BACKLOG / LOG_CHUNK) as u32;

/// Code that reads `status.json`, whether the script is alive, and the log
/// from byte offset `CPG_LOG_OFFSET`.
pub fn plugin_poll_snippet() -> String {
    format!(
        r#"import json, os
_rid = os.environ.pop("{ENV_RUN_ID}")
_d = "{VM_BASE}/runs/" + _rid
_off = int(os.environ.pop("{ENV_LOG_OFFSET}", "0") or 0)
_required = os.environ.pop("{ENV_SCRUB_REQUIRED}", "") == "1"
try:
    with open(_d + "/status.json") as _fh:
        _st = json.load(_fh)
except FileNotFoundError:
    _st = None
except Exception as _e:
    _st = {{"_unreadable": type(_e).__name__}}
_alive = False
try:
    _pid = int(open(_d + "/pid").read().strip())
    with open("/proc/%d/stat" % _pid) as _fh:
        _alive = _fh.read().split(") ", 1)[1][:1] not in ("Z", "X")
except Exception:
    _alive = False
_log, _new, _size, _skip = "", _off, 0, 0
try:
    with open(_d + "/run.log", "rb") as _fh:
        _size = os.fstat(_fh.fileno()).st_size
        if _off > _size:
            _off = 0
        if _size - _off > {LOG_BACKLOG}:
            _skip = _size - {LOG_BACKLOG} - _off
        _fh.seek(_off + _skip)
        _chunk = _fh.read({LOG_CHUNK})
        _size = max(_size, os.fstat(_fh.fileno()).st_size)
        _new = _off + _skip + len(_chunk)
        # Whole lines only where the chunk is cut out of the middle of the file.
        if _skip:
            _head = _chunk.find(b"\n") + 1
            _skip += _head
            _chunk = _chunk[_head:]
        _tail = _chunk.rfind(b"\n") + 1
        if _new < _size and _tail:
            _new -= len(_chunk) - _tail
            _chunk = _chunk[:_tail]
        _log = _chunk.decode("utf-8", "replace")
except FileNotFoundError:
    pass
# Scrub the run's secrets (kept in kernel memory by the launcher) before
# printing: printed output is recorded in the CLI's local history.
_sec = globals().get("_cpg_redact", {{}}).get(_rid)
_withheld = _sec is None and _required
if _withheld:
    _log, _new, _skip = "", _size, 0
    _st = {{"state": _st["state"]}} if isinstance(_st, dict) and _st.get("state") in ("running", "ready", "failed") else None
_sec = _sec or []
def _cpg_scrub(v):
    if isinstance(v, str):
        for _s in _sec:
            v = v.replace(_s, "***")
        return v
    if isinstance(v, list):
        return [_cpg_scrub(x) for x in v]
    if isinstance(v, dict):
        return {{k: _cpg_scrub(x) for k, x in v.items()}}
    return v
print("__CPG_RESULT__ " + json.dumps({{"status": _cpg_scrub(_st), "alive": _alive, "log": _cpg_scrub(_log), "offset": _new, "size": _size, "skipped": _skip, "withheld": _withheld}}))
"#
    )
}

/// Code that sends `SIGTERM` to the run's process group.
pub fn plugin_kill_snippet() -> String {
    format!(
        r#"import json, os, signal
_d = "{VM_BASE}/runs/" + os.environ.pop("{ENV_RUN_ID}")
_ok = False
try:
    os.killpg(int(open(_d + "/pid").read().strip()), signal.SIGTERM)
    _ok = True
except Exception:
    pass
print("__CPG_RESULT__ " + json.dumps({{"signalled": _ok}}))
"#
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RunState {
    /// No `status.json` yet.
    #[default]
    Starting,
    Running,
    /// Done; endpoints may be tunnelled.
    Ready,
    Failed,
}

/// Parsed `status.json` (all text is untrusted plugin output; display only).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RunStatus {
    pub state: RunState,
    /// Current stage id (should match a manifest stage).
    #[serde(default)]
    pub stage: Option<String>,
    /// Progress of the stage, 0.0–1.0.
    #[serde(default)]
    pub progress: Option<f64>,
    /// Human-readable message (from the plugin, not localised).
    #[serde(default)]
    pub message: Option<String>,
    /// Arbitrary outputs (e.g. `model_id`).
    #[serde(default)]
    pub outputs: serde_json::Map<String, serde_json::Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RunPoll {
    /// `status.json` content, if present and valid.
    pub status: Option<RunStatus>,
    pub alive: bool,
    /// New log text since the previous offset.
    pub log: String,
    /// Offset to send next time.
    pub offset: u64,
    /// Size of the log file; more than `offset` while there is more to read.
    pub size: u64,
    /// Bytes left out before `log`, because the log grew faster than it was read.
    pub skipped: u64,
    /// The kernel no longer holds the run's secrets, so the log and the status text were not
    /// printed ([`ENV_SCRUB_REQUIRED`]).
    pub withheld: bool,
}

pub fn parse_poll(v: &serde_json::Value) -> Result<RunPoll> {
    let status = match v.get("status") {
        None | Some(serde_json::Value::Null) => None,
        Some(s) if s.get("_unreadable").is_some() => None,
        Some(s) => Some(parse_status(s)?),
    };
    let number = |key: &str| v.get(key).and_then(|n| n.as_u64()).unwrap_or(0);
    Ok(RunPoll {
        status,
        alive: v.get("alive").and_then(|a| a.as_bool()).unwrap_or(false),
        log: v
            .get("log")
            .and_then(|l| l.as_str())
            .unwrap_or_default()
            .to_owned(),
        offset: number("offset"),
        size: number("size"),
        skipped: number("skipped"),
        withheld: v.get("withheld").and_then(|w| w.as_bool()).unwrap_or(false),
    })
}

/// Parses a `status.json` object strictly enough to render it safely.
pub fn parse_status(v: &serde_json::Value) -> Result<RunStatus> {
    let mut s: RunStatus = serde_json::from_value(v.clone())
        .map_err(|e| Error::new(ErrorKind::Parse).detail(format!("status.json: {e}")))?;
    s.progress = s
        .progress
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 1.0));
    if let Some(m) = s.message.as_mut() {
        truncate(m, 2000);
    }
    Ok(s)
}

fn truncate(s: &mut String, max: usize) {
    if s.len() > max {
        let mut cut = max;
        while !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
}

// ---- code run on a runtime ([`crate::backend::Backend::start_code`])
//
// The code runs as a process of its own, never in the kernel: `colab exec` cells run one at a
// time in one kernel, so code in a cell would hold up every snippet after it (the watchdog's,
// a plugin run's polls), and a cell that times out keeps running with nothing left to stop it.
// A shell around the code writes its exit code to a file, so it is known after the fact, even
// when the kernel is gone.

/// The folder of code started on the VM: the code, its output and its exit code.
pub fn code_dir(run_id: &str) -> String {
    format!("{VM_BASE}/code/{run_id}")
}

/// The code's output in its folder: standard output and error together, as written.
pub const CODE_OUTPUT: &str = "output.log";

/// Where code runs, when the folder is there: Colab's own, as for notebook cells.
pub const CODE_WORKDIR: &str = "/content";

/// Output bytes one poll returns at most: it comes back through one `colab exec` and is
/// recorded in the CLI's history.
const CODE_CHUNK: u64 = 16 * 1024;
/// The furthest a poll lets the output it returns be behind the file: code that writes faster
/// than it is read is shown from this far back, so its last output is always within reach.
pub const CODE_BACKLOG: u64 = 4 * CODE_CHUNK;

/// Python functions over `/proc`: whether process `pid` still runs, and is the one that started
/// at `start` (field 22 of its `stat`) rather than a later process given the same number.
const PROC_HELPERS: &str = r#"def _cpg_stat(pid):
    try:
        with open("/proc/%d/stat" % pid) as fh:
            return fh.read().rsplit(")", 1)[1].split()
    except Exception:
        return None
def _cpg_alive(pid, start):
    f = _cpg_stat(pid)
    return f is not None and f[0] not in ("Z", "X") and (not start or f[19] == start)
def _cpg_pid(d):
    try:
        with open(d + "/pid") as fh:
            pid, start = (fh.read().split() + [""])[:2]
        return int(pid), start
    except Exception:
        return None, ""
"#;

/// Code that writes `code` into its own folder and starts it detached, in a session of its
/// own (so that stopping it reaches what it started too), under a shell that writes its exit
/// code to a file when it ends. It gets the kernel's environment, without the `CPG_*`
/// variables.
pub fn code_launch_snippet(language: crate::backend::CodeLanguage, code: &[u8]) -> String {
    use crate::backend::CodeLanguage;
    let b64 = B64.encode(code);
    let (file, command) = match language {
        CodeLanguage::Python => ("code.py", r#"[sys.executable, "-u", _path]"#),
        CodeLanguage::Bash => ("code.sh", r#"["bash", _path]"#),
    };
    format!(
        r#"import base64, json, os, shlex, subprocess, sys
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_RUN_ID}")
os.makedirs(_d, exist_ok=True)
_path = _d + "/{file}"
with open(_path, "wb") as _fh:
    _fh.write(base64.b64decode("{b64}"))
_x = shlex.quote(_d + "/exit")
_wrap = '"$@"; echo $? > %s.tmp && mv %s.tmp %s' % (_x, _x, _x)
_env = {{k: v for k, v in os.environ.items() if not k.startswith("CPG_")}}
_env["PYTHONUNBUFFERED"] = "1"
_cwd = "{CODE_WORKDIR}" if os.path.isdir("{CODE_WORKDIR}") else _d
with open(_d + "/{CODE_OUTPUT}", "ab") as _log:
    _p = subprocess.Popen(["/bin/sh", "-c", _wrap, "sh"] + {command}, cwd=_cwd, env=_env,
                          stdin=subprocess.DEVNULL, stdout=_log, stderr=subprocess.STDOUT,
                          start_new_session=True, close_fds=True)
del _env
try:
    with open("/proc/%d/stat" % _p.pid) as _fh:
        _start = _fh.read().rsplit(")", 1)[1].split()[19]
except Exception:
    _start = ""
with open(_d + "/pid", "w") as _fh:
    _fh.write("%d %s" % (_p.pid, _start))
print("__CPG_RESULT__ " + json.dumps({{"dir": _d, "pid": _p.pid}}))
"#
    )
}

/// Code that tells whether the code still runs, its exit code once it has exited, and its
/// output from byte offset `CPG_LOG_OFFSET`. The output stops short of a character that is not
/// whole yet, unless the file ends there once the code has ended.
pub fn code_poll_snippet() -> String {
    format!(
        r#"import json, os
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_RUN_ID}")
_off = int(os.environ.pop("{ENV_LOG_OFFSET}", "0") or 0)
{PROC_HELPERS}
_found = os.path.isdir(_d)
_pid, _start = _cpg_pid(_d)
_running = _pid is not None and _cpg_alive(_pid, _start)
_code = None
if not _running:
    try:
        with open(_d + "/exit") as _fh:
            _code = int(_fh.read().strip())
    except Exception:
        _code = None
_out, _new, _size, _skip = "", _off, 0, 0
try:
    with open(_d + "/{CODE_OUTPUT}", "rb") as _fh:
        _size = os.fstat(_fh.fileno()).st_size
        if _off > _size:
            _off = 0
        if _size - _off > {CODE_BACKLOG}:
            _skip = _size - {CODE_BACKLOG} - _off
        _fh.seek(_off + _skip)
        _chunk = _fh.read({CODE_CHUNK})
        _size = max(_size, os.fstat(_fh.fileno()).st_size)
        _new = _off + _skip + len(_chunk)
        # Whole lines only where the chunk is cut out of the middle of the output, and whole
        # characters where a line is longer than the chunk.
        if _skip:
            _head = _chunk.find(b"\n") + 1
            if not _head:
                while _head < min(3, len(_chunk)) and _chunk[_head] & 0xC0 == 0x80:
                    _head += 1
            _skip += _head
            _chunk = _chunk[_head:]
        _tail = _chunk.rfind(b"\n") + 1
        if _new < _size and _tail:
            _new -= len(_chunk) - _tail
            _chunk = _chunk[:_tail]
        elif _new < _size or _running:
            _cut = len(_chunk)
            for _i in range(1, min(4, len(_chunk)) + 1):
                _b = _chunk[-_i]
                if _b & 0xC0 != 0x80:
                    if (1 if _b < 0x80 else 2 if _b < 0xE0 else 3 if _b < 0xF0 else 4) > _i:
                        _cut -= _i
                    break
            _new -= len(_chunk) - _cut
            _chunk = _chunk[:_cut]
        _out = _chunk.decode("utf-8", "replace")
except FileNotFoundError:
    pass
print("__CPG_RESULT__ " + json.dumps({{"found": _found, "running": _running, "exit_code": _code, "output": _out, "offset": _new, "size": _size, "skipped": _skip}}))
"#
    )
}

/// How long stopping code waits after `SIGTERM` before it sends `SIGKILL` to what is left.
pub const CODE_STOP_GRACE_SECS: u32 = 5;

/// Code that ends the code, if it still runs, and what it started in its process group:
/// `SIGTERM`, then `SIGKILL` for what is left after [`CODE_STOP_GRACE_SECS`]. A process that
/// left the group (a daemon) is not reached. The wait holds the kernel, and so every other
/// snippet on that runtime, for at most that long.
pub fn code_stop_snippet() -> String {
    format!(
        r#"import json, os, signal, time
_d = "{VM_BASE}/code/" + os.environ.pop("{ENV_RUN_ID}")
{PROC_HELPERS}
def _cpg_group_left(pgid):
    for n in os.listdir("/proc"):
        f = _cpg_stat(int(n)) if n.isdigit() else None
        if f is not None and f[2] == str(pgid) and f[0] not in ("Z", "X"):
            return True
    return False
_signalled = False
_pid, _start = _cpg_pid(_d)
if _pid is not None and _cpg_alive(_pid, _start):
    try:
        os.killpg(_pid, signal.SIGTERM)
        _signalled = True
        _end = time.time() + {CODE_STOP_GRACE_SECS}
        while _cpg_group_left(_pid) and time.time() < _end:
            time.sleep(0.2)
        if _cpg_group_left(_pid):
            os.killpg(_pid, signal.SIGKILL)
    except OSError:
        pass
print("__CPG_RESULT__ " + json.dumps({{"signalled": _signalled}}))
"#
    )
}

/// The folder [`code_launch_snippet`] reports.
pub fn parse_code_launch(v: &serde_json::Value) -> Result<String> {
    v.get("dir")
        .and_then(|dir| dir.as_str())
        .map(str::to_owned)
        .ok_or_else(|| Error::new(ErrorKind::Parse).detail("the code's start named no folder"))
}

/// What [`code_poll_snippet`] reports. A folder that is gone is an error: nothing is left to
/// read, and whatever ran there is not known.
pub fn parse_code_poll(v: &serde_json::Value) -> Result<crate::backend::CodePoll> {
    if v.get("found").and_then(|found| found.as_bool()) == Some(false) {
        return Err(Error::new(ErrorKind::CodeFailed).detail("its folder on the runtime is gone"));
    }
    let number = |key: &str| v.get(key).and_then(|n| n.as_u64()).unwrap_or(0);
    Ok(crate::backend::CodePoll {
        output: v
            .get("output")
            .and_then(|output| output.as_str())
            .unwrap_or_default()
            .to_owned(),
        offset: number("offset"),
        size: number("size"),
        skipped: number("skipped"),
        running: v.get("running").and_then(|r| r.as_bool()).unwrap_or(false),
        exit_code: v
            .get("exit_code")
            .and_then(|code| code.as_i64())
            .and_then(|code| i32::try_from(code).ok()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_parsing() {
        let hw =
            parse_hardware(&serde_json::json!({"gpu": "NVIDIA A100-SXM4-80GB", "vram_mib": 81920}));
        assert_eq!(hw.vram_mib, Some(81920));
        assert_eq!(
            parse_hardware(&serde_json::json!({"gpu": null, "vram_mib": null})),
            Hardware::default()
        );
    }

    #[test]
    fn launch_snippet_embeds_base64_only() {
        let s = plugin_launch_snippet(b"print('\"; import os; os.system(\"x\")')");
        assert!(!s.contains("os.system"));
        assert!(s.contains("start_new_session=True"));
        assert!(s.contains("os.environ.pop(_k, None)"));
        assert!(s.contains(ENV_SECRET_KEYS) && s.contains("_cpg_redact"));
        let p = plugin_poll_snippet();
        assert!(p.contains("_cpg_scrub(_log)") && p.contains("_cpg_scrub(_st)"));
        assert!(p.contains(ENV_SCRUB_REQUIRED) && p.contains("_withheld"));
    }

    #[test]
    fn poll_parsing_and_status_sanitising() {
        let v = serde_json::json!({
            "status": {"state": "running", "stage": "download", "progress": 3.0, "message": "x",
                       "outputs": {"model_id": "m"}},
            "alive": true, "log": "line\n", "offset": 5
        });
        let p = parse_poll(&v).unwrap();
        let s = p.status.unwrap();
        assert_eq!(s.state, RunState::Running);
        assert_eq!(s.progress, Some(1.0));
        assert_eq!(s.outputs["model_id"], "m");
        assert_eq!((p.offset, p.size, p.skipped), (5, 0, 0));
        let p =
            parse_poll(&serde_json::json!({"alive": true, "offset": 5, "size": 9, "skipped": 2}))
                .unwrap();
        assert_eq!((p.offset, p.size, p.skipped), (5, 9, 2));
        assert!(!p.withheld);
        let p = parse_poll(&serde_json::json!({"status": {"state": "ready"}, "withheld": true}))
            .unwrap();
        assert!(p.withheld && p.status.unwrap().state == RunState::Ready);
        let p = parse_poll(&serde_json::json!({"status": null, "alive": false})).unwrap();
        assert!(p.status.is_none() && !p.alive);
        assert!(parse_poll(&serde_json::json!({"status": {"state": "bogus"}})).is_err());
    }

    #[test]
    fn code_runs_apart_from_the_kernel_and_is_never_pasted_into_a_snippet() {
        use crate::backend::CodeLanguage;
        let launch = code_launch_snippet(
            CodeLanguage::Python,
            b"print('\"; import os; os.system(\"x\")')",
        );
        assert!(!launch.contains("os.system"), "only base64 is interpolated");
        assert!(launch.contains("start_new_session=True") && launch.contains("code.py"));
        assert!(launch.contains("/exit"), "the exit code is kept in a file");
        assert!(code_launch_snippet(CodeLanguage::Bash, b"ls").contains("code.sh"));
        assert!(code_poll_snippet().contains(ENV_LOG_OFFSET));
        let stop = code_stop_snippet();
        assert!(stop.contains("SIGTERM") && stop.contains("SIGKILL"));
        assert_eq!(code_dir("code-1"), format!("{VM_BASE}/code/code-1"));
    }

    #[test]
    fn code_poll_parsing() {
        let v = serde_json::json!({"found": true, "running": false, "exit_code": 2,
                                   "output": "x\n", "offset": 9, "size": 12, "skipped": 3});
        let p = parse_code_poll(&v).unwrap();
        assert_eq!(
            (p.output.as_str(), p.offset, p.size, p.skipped),
            ("x\n", 9, 12, 3)
        );
        assert!(!p.running);
        assert_eq!(p.exit_code, Some(2));
        let p = parse_code_poll(&serde_json::json!({"found": true, "running": true,
                                                    "exit_code": null}))
        .unwrap();
        assert!(p.running && p.exit_code.is_none());
        let gone = parse_code_poll(&serde_json::json!({"found": false})).unwrap_err();
        assert_eq!(gone.kind, ErrorKind::CodeFailed);
        assert_eq!(
            parse_code_launch(&serde_json::json!({"dir": "/d"})).unwrap(),
            "/d"
        );
        assert!(parse_code_launch(&serde_json::json!({})).is_err());
    }
}
