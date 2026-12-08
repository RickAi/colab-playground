//! Small file operations on the host side (inside WSL on Windows).
//!
//! All paths and contents travel as positional arguments or stdin, never in
//! script text.

use std::time::Duration;

use crate::clock::CancelToken;
use crate::error::{Error, ErrorKind, Result};
use crate::host::{Host, ScriptRequest, tail};
use crate::paths::HostPath;

#[derive(Debug, Clone, Copy)]
pub struct HostFs<'a> {
    host: &'a Host,
    env: &'a [(String, String)],
}

// Base64 behind a marker, so noise printed by login-shell profiles cannot
// corrupt the content.
const READ: &str = r#"[ -f "$1" ] || exit 3
printf '__CPG_FILE__ '
base64 < "$1" | tr -d '\n'
printf '\n'"#;

const WRITE: &str = r#"umask 077
d=$(dirname -- "$1")
mkdir -p -- "$d" || exit 1
t="$1.cpg.$$"
cat > "$t" && mv -f -- "$t" "$1""#;

const REMOVE: &str = r#"rm -f -- "$1""#;

impl<'a> HostFs<'a> {
    pub fn new(host: &'a Host, env: &'a [(String, String)]) -> Self {
        HostFs { host, env }
    }

    fn req(&self, script: &str) -> ScriptRequest {
        let mut r = ScriptRequest::new(script).timeout(Duration::from_secs(60));
        r.env = self.env.to_vec();
        r
    }

    /// Reads a text file; `None` if it does not exist.
    pub fn read(&self, path: &HostPath, cancel: &CancelToken) -> Result<Option<String>> {
        if self.host.is_local_posix() {
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            // Match `[ -f "$1" ]` before opening so directories, FIFOs, and
            // device files return `None` without blocking or reading devices.
            match std::fs::metadata(path.as_str()) {
                Ok(meta) if meta.is_file() => {}
                Ok(_) => return Ok(None),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None);
                }
                Err(e) => return Err(Error::new(ErrorKind::Io).detail(e.to_string())),
            }
            return match std::fs::read(path.as_str()) {
                Ok(bytes) => Ok(Some(String::from_utf8_lossy(&bytes).into_owned())),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::IsADirectory
                            | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    Ok(None)
                }
                Err(e) => Err(Error::new(ErrorKind::Io).detail(e.to_string())),
            };
        }
        let out = self
            .host
            .run_quiet(self.req(READ).arg(path.as_str()), cancel)?;
        match out.code {
            Some(0) => {
                use base64::Engine as _;
                let b64 = out
                    .stdout
                    .lines()
                    .find_map(|l| l.strip_prefix("__CPG_FILE__ "))
                    .ok_or_else(|| Error::new(ErrorKind::Parse).detail("missing file marker"))?;
                let bytes = base64::engine::general_purpose::STANDARD
                    .decode(b64.trim())
                    .map_err(|e| Error::new(ErrorKind::Parse).detail(e.to_string()))?;
                Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
            }
            Some(3) => Ok(None),
            _ => Err(Error::new(ErrorKind::Io).detail(tail(&out.stderr, 300))),
        }
    }

    /// Atomically writes a file (owner-only), creating parent directories.
    pub fn write(&self, path: &HostPath, content: &[u8], cancel: &CancelToken) -> Result<()> {
        if self.host.is_local_posix() {
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            return crate::paths::write_atomic(std::path::Path::new(path.as_str()), content)
                .map_err(|e| Error::new(ErrorKind::Io).detail(e.to_string()));
        }
        let out = self.host.run_quiet(
            self.req(WRITE)
                .arg(path.as_str())
                .stdin_bytes(content.to_vec()),
            cancel,
        )?;
        if out.success() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::Io).detail(tail(&out.stderr, 300)))
        }
    }

    /// Removes a file (missing is fine).
    pub fn remove(&self, path: &HostPath, cancel: &CancelToken) -> Result<()> {
        if self.host.is_local_posix() {
            if cancel.is_cancelled() {
                return Err(Error::cancelled());
            }
            return match std::fs::remove_file(path.as_str()) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(Error::new(ErrorKind::Io).detail(e.to_string())),
            };
        }
        let out = self
            .host
            .run_quiet(self.req(REMOVE).arg(path.as_str()), cancel)?;
        if out.success() {
            Ok(())
        } else {
            Err(Error::new(ErrorKind::Io).detail(tail(&out.stderr, 300)))
        }
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn local_fs_round_trips_missing_dirs_lossy_utf8_and_cancel() {
        let dir = tempfile::tempdir().unwrap();
        // A failing login profile ensures this test fails if HostFs spawns `bash -lc`.
        std::fs::write(dir.path().join(".bash_profile"), "exit 99\n").unwrap();
        let env = vec![("HOME".to_owned(), dir.path().to_string_lossy().into_owned())];
        let host = Host::Local;
        let fs = HostFs::new(&host, &env);
        let cancel = CancelToken::new();

        let file = HostPath::new(
            dir.path()
                .join("nested")
                .join("state.json")
                .to_string_lossy()
                .as_ref(),
        );
        assert_eq!(fs.read(&file, &cancel).unwrap(), None);

        fs.write(&file, b"hello", &cancel).unwrap();
        assert_eq!(fs.read(&file, &cancel).unwrap().as_deref(), Some("hello"));

        fs.write(&file, b"hi \xff there", &cancel).unwrap();
        assert_eq!(
            fs.read(&file, &cancel).unwrap().as_deref(),
            Some("hi \u{fffd} there")
        );

        let dir_path = HostPath::new(dir.path().to_string_lossy().as_ref());
        assert_eq!(fs.read(&dir_path, &cancel).unwrap(), None);
        assert_eq!(fs.read(&HostPath::new("/dev/null"), &cancel).unwrap(), None);

        let under_file = file.join("child");
        assert_eq!(fs.read(&under_file, &cancel).unwrap(), None);

        fs.remove(&file, &cancel).unwrap();
        assert_eq!(fs.read(&file, &cancel).unwrap(), None);
        fs.remove(&file, &cancel).unwrap();

        let cancelled = CancelToken::new();
        cancelled.cancel();
        assert!(
            fs.read(&file, &cancelled)
                .unwrap_err()
                .is(ErrorKind::Cancelled)
        );
        assert!(
            fs.write(&file, b"x", &cancelled)
                .unwrap_err()
                .is(ErrorKind::Cancelled)
        );
        assert!(
            fs.remove(&file, &cancelled)
                .unwrap_err()
                .is(ErrorKind::Cancelled)
        );
    }
}
