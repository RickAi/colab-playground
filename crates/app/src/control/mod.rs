//! Control from the command line: `colab-playground ctl <command>` asks the copy of the app
//! that owns the state, so what a script or an AI agent reads and does is what the window shows.
//!
//! Only one process may own a state: core keeps the credential slot lock, the ledger, the
//! session cap and the tunnels in memory, so two processes on the same data would corrupt each
//! other. The owner holds a lock the OS drops with the process, so an owner that crashed never
//! blocks the next start. A state is the real backend's data folder, or the mock's config
//! folder (the screenshot script runs several mocks side by side, each with its own folder).
//! On Windows and macOS the real data folder is the default config folder too, so every file
//! name here carries the backend kind: a mock owner and a real owner may run side by side, and
//! a client looking for one can never reach the other.
//!
//! The owner listens on a loopback port the OS picks. Every local user can reach a loopback
//! port, so the boundary is a token, new at every start, kept in a file only this user can
//! read; the request carries it in the body, never on a command line. One JSON object per
//! line each way, one request per connection, answered at once: a long operation answers with
//! an id that the client follows with further requests, so no connection waits on one.

mod ctl;
mod mcp;
mod owner;

use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
};

use colab_playground_core::backend::CodeLanguage;
use colab_playground_core::{
    backend::BackendKind as Flavor, paths::default_local_data_dir, sessions::Accelerator,
};
use serde::{Deserialize, Serialize};

pub use ctl::{CtlArgs, CtlError, Outcome, parse_args, run as run_ctl, usage as ctl_usage};
pub use mcp::{run as run_mcp, usage as mcp_usage};
pub use owner::{Claim, Owner, Service, answer, claim, claim_within, listen, mark_quitting, serve};

/// The first argument that makes the program a client instead of the app. The same program,
/// because Windows ships one exe that self-update replaces whole.
pub const CTL_COMMAND: &str = "ctl";

/// The first argument that makes the program an MCP server over standard input and output, the
/// commands of `ctl` as its tools; a client like `ctl`, for the same reason.
pub const MCP_COMMAND: &str = "mcp";

/// Bumped when a request or a response changes in a way an older copy would misread. Not for a
/// new command: an older owner refuses a command it does not know as `invalid_request`, and a
/// bump would also keep a newer second launch from bringing an older owner's window forward.
pub const PROTOCOL_VERSION: u32 = 1;

/// The longest request line the owner reads: a few short fields, or code for `exec`.
pub const MAX_REQUEST_BYTES: u64 = 2 * 1024 * 1024;

/// The most code `exec` takes, in bytes. It travels in the request, and then to the runtime
/// through one `colab exec`, which the CLI keeps in its history.
pub const MAX_CODE_BYTES: usize = 256 * 1024;

// JSON writes a control character as six bytes, so the longest code fits a request with room
// for the other fields.
const _: () = assert!(6 * MAX_CODE_BYTES as u64 + 16 * 1024 <= MAX_REQUEST_BYTES);

/// What a client asks, with its arguments under `args` (left out for a command without any).
/// `Activate` is the second launch asking the owner to show its window; `ctl` offers the others.
/// The owner refuses an argument it does not know rather than ignore it, and a command that
/// changes something changes nothing unless its `yes` is true.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "command", content = "args", rename_all = "snake_case")]
pub enum Command {
    Activate,
    Status,
    Accounts,
    Sessions,
    Usage,
    Start(StartArgs),
    Stop(StopArgs),
    Extend(ExtendArgs),
    Forward(ForwardArgs),
    CloseForward(CloseForwardArgs),
    SetAutoStop(SetAutoStopArgs),
    Refresh(RefreshArgs),
    SwitchAccount(SwitchAccountArgs),
    Operation(OperationArgs),
    Cancel(CancelArgs),
    Exec(ExecArgs),
}

impl Command {
    /// The commands that read and take no arguments, in the order `ctl`'s usage lists them.
    pub const READ: [Command; 4] = [
        Command::Status,
        Command::Accounts,
        Command::Sessions,
        Command::Usage,
    ];

    pub fn name(&self) -> &'static str {
        match self {
            Command::Activate => "activate",
            Command::Status => "status",
            Command::Accounts => "accounts",
            Command::Sessions => "sessions",
            Command::Usage => "usage",
            Command::Start(_) => "start",
            Command::Stop(_) => "stop",
            Command::Extend(_) => "extend",
            Command::Forward(_) => "forward",
            Command::CloseForward(_) => "close-forward",
            Command::SetAutoStop(_) => "set-auto-stop",
            Command::Refresh(_) => "refresh",
            Command::SwitchAccount(_) => "switch-account",
            Command::Operation(_) => "operation",
            Command::Cancel(_) => "cancel",
            Command::Exec(_) => "exec",
        }
    }

    /// Whether the command can change something, so it needs the user's second permission.
    /// Its preview is included: it is the same command asked without `yes`. A refresh counts:
    /// it runs a cost-guard round, which stops a runtime that crossed a limit.
    pub fn changes(&self) -> bool {
        matches!(
            self,
            Command::Start(_)
                | Command::Stop(_)
                | Command::Extend(_)
                | Command::Forward(_)
                | Command::CloseForward(_)
                | Command::SetAutoStop(_)
                | Command::Refresh(_)
                | Command::SwitchAccount(_)
                | Command::Cancel(_)
                | Command::Exec(_)
        )
    }
}

/// Starts a runtime on the active account. Everything else comes from the Defaults, as the
/// New session dialog fills it in.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartArgs {
    /// `None`: the Defaults' hardware.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accelerator: Option<Accelerator>,
    /// `None`: a name made up for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default)]
    pub yes: bool,
}

/// Stops a runtime on any saved account and ends its billing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StopArgs {
    /// A session name, a name in the Colab CLI or an endpoint, as `sessions` lists them.
    pub runtime: String,
    /// An account's email or id, for a name that more than one account has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub yes: bool,
}

/// Moves a runtime's auto-stop later by what the window's Extend adds; the caller chooses no
/// amount, so no extension goes beyond what a click would. It is refused while more than that
/// is left, so extensions do not pile up: no caller puts an auto-stop more than two extensions
/// away.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtendArgs {
    /// A session name, a name in the Colab CLI or an endpoint, as `sessions` lists them.
    pub runtime: String,
    /// An account's email or id, for a name that more than one account has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub yes: bool,
}

/// Forwards a port of a runtime on the active account to this computer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForwardArgs {
    pub runtime: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The port on the runtime. `None`: the one the window's dialog starts with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_port: Option<u16>,
    /// The port on this computer. `None`: the same number as on the runtime.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_port: Option<u16>,
    /// A path the app checks through the forward, as the dialog's health check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_path: Option<String>,
    #[serde(default)]
    pub yes: bool,
}

/// Closes the forward that listens on a port of this computer. Its runtime keeps running and
/// billing.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CloseForwardArgs {
    pub local_port: u16,
    #[serde(default)]
    pub yes: bool,
}

/// Gives a runtime whose auto-stop is off one, as the card's "Set auto-stop in …" does: the
/// runtime limit from now. The caller chooses no time, and a runtime that has an auto-stop is
/// extended instead, so nothing here moves an auto-stop later than `extend` would.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetAutoStopArgs {
    /// A session name, a name in the Colab CLI or an endpoint, as `sessions` lists them.
    pub runtime: String,
    /// An account's email or id, for a name that more than one account has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub yes: bool,
}

/// Fetches the usage of every saved account and lists their runtimes again, as the window's
/// refresh does.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RefreshArgs {
    #[serde(default)]
    pub yes: bool,
}

/// Makes a saved account the active one, as the window's switch does.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchAccountArgs {
    /// The account's email or id, as `accounts` lists them.
    pub account: String,
    #[serde(default)]
    pub yes: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperationArgs {
    pub id: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelArgs {
    pub id: String,
    #[serde(default)]
    pub yes: bool,
}

/// Runs code on a runtime of the active account, as a process of its own that keeps running
/// until it ends or its operation is cancelled.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecArgs {
    /// A session name, a name in the Colab CLI or an endpoint, as `sessions` lists them.
    pub runtime: String,
    /// An account's email or id, for a name that more than one account has.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub language: CodeLanguage,
    /// At most [`MAX_CODE_BYTES`].
    pub code: String,
    #[serde(default)]
    pub yes: bool,
}

/// One request line.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub v: u32,
    pub token: Token,
    /// The backend the client looks for; an owner of the other kind refuses.
    pub backend: Flavor,
    #[serde(flatten)]
    pub command: Command,
}

/// Stable machine codes of a failed request. The `message` beside one is for people and may
/// change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Code {
    /// `ctl` was called wrongly (exit code 2).
    InvalidArguments,
    /// No copy of the app owns this state on this backend.
    NotRunning,
    /// The owner's port did not answer as expected.
    ConnectionFailed,
    /// The owner's answer was not a response.
    BadResponse,
    /// The request did not carry the owner's token.
    Unauthorized,
    /// The request was not one the owner understands.
    InvalidRequest,
    /// The client speaks another protocol version (an update replaced one of the two).
    UnsupportedVersion,
    /// The owner runs on the other backend.
    WrongBackend,
    /// The user has not allowed control from the command line.
    ControlOff,
    /// The user allows reading but not changing anything.
    ChangesOff,
    /// The owner is on its way out (closing, or restarting into an update).
    Quitting,
    /// The owner did not answer in time.
    Timeout,
    /// What the command needs is still loading, or could not be loaded.
    NotReady,
    NoActiveAccount,
    /// An account is being added, switched or removed.
    AccountChanging,
    /// A runtime is being started already.
    AlreadyStarting,
    /// The New session dialog is open in the window with what someone entered there.
    FormOpen,
    /// The active account has as many runtimes as this app starts per account.
    SessionLimitReached,
    /// No listed runtime has that name or endpoint.
    NoSuchRuntime,
    /// More than one listed runtime has that name or endpoint.
    AmbiguousRuntime,
    AlreadyStopping,
    /// Extending, setting an auto-stop, forwarding and running code need the runtime's account
    /// to be the active one.
    AccountNotActive,
    /// The runtime has no auto-stop to extend: it was opened elsewhere, or its auto-stop is off.
    NoAutoStop,
    /// The runtime's auto-stop is being extended, set or cancelled already.
    AutoStopChanging,
    /// More time is left before the runtime's auto-stop than an extension adds.
    ExtensionNotDue,
    /// The runtime has no session name to forward it or run code on it by (such as one opened
    /// in the browser).
    UnnamedRuntime,
    /// Another forward of the app listens on that port of this computer.
    PortInUse,
    /// That port of that runtime is being forwarded already.
    AlreadyForwarding,
    /// No forward listens on that port of this computer.
    NoSuchForward,
    /// More than one forward is listed on that port of this computer.
    AmbiguousForward,
    /// That forward is being closed already.
    AlreadyClosing,
    /// `set-auto-stop` named a runtime that has an auto-stop; `extend` moves it.
    HasAutoStop,
    /// `set-auto-stop` named a runtime this app did not start, so it has no watchdog to arm.
    NotManaged,
    /// A refresh of the usage is under way already, from the window, its timer or the command
    /// line.
    AlreadyRefreshing,
    /// No saved account has that email or id.
    NoSuchAccount,
    /// That account is the active one already.
    AlreadyActive,
    /// A runtime is being started or a plugin deployed, which the window lets end before it
    /// changes accounts.
    StartUnderWay,
    /// This run of the app has no operation with that id (it never had, forgot it, or the id
    /// is from before the app restarted).
    UnknownOperation,
    OperationEnded,
    /// Only a start, or code that runs, can be cancelled.
    NotCancellable,
    /// As much code runs as the app follows at once.
    CodeLimitReached,
}

/// Where an operation that a command that changes something began stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationState {
    Running,
    Succeeded,
    Failed,
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Failure {
    pub code: Code,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One response line. `backend` names the owner that answered; only an unauthorized request
/// is told nothing, not even that.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<Flavor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

impl Response {
    pub fn success(backend: Flavor, data: serde_json::Value) -> Self {
        Response {
            ok: true,
            backend: Some(backend),
            data: Some(data),
            error: None,
        }
    }

    pub fn failure(backend: Option<Flavor>, code: Code, message: Option<String>) -> Self {
        Response {
            ok: false,
            backend,
            data: None,
            error: Some(Failure { code, message }),
        }
    }

    pub fn code(&self) -> Option<Code> {
        self.error.as_ref().map(|failure| failure.code)
    }
}

/// The owner's secret. Never printed, logged or put on a command line.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Token(String);

/// Bytes of randomness in a token.
const TOKEN_BYTES: usize = 32;

impl Token {
    /// A fresh token from the OS's random source.
    pub fn generate() -> std::io::Result<Token> {
        let mut bytes = [0u8; TOKEN_BYTES];
        getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
        Ok(Token(
            bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        ))
    }

    /// Compares in time that does not depend on where the two differ, so a local process
    /// cannot find the token byte by byte from how fast the owner refuses.
    pub fn matches(&self, other: &str) -> bool {
        let (ours, theirs) = (self.0.as_bytes(), other.as_bytes());
        ours.len() == theirs.len()
            && ours
                .iter()
                .zip(theirs)
                .fold(0u8, |diff, (a, b)| diff | (a ^ b))
                == 0
    }

    #[cfg(test)]
    pub(crate) fn from_text(text: &str) -> Token {
        Token(text.to_owned())
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token(…)")
    }
}

/// What the owner writes for its clients: where it listens and the token.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Endpoint {
    pub port: u16,
    pub token: Token,
    pub backend: Flavor,
    pub pid: u32,
    pub version: String,
}

/// The folder that holds the state an owner owns: the real backend's data folder (core keeps
/// its files there whatever the config folder is), or the mock's config folder.
/// `config_override` is the value of `settings::CONFIG_DIR_ENV`.
pub fn state_dir(flavor: Flavor, config_override: Option<OsString>) -> Option<PathBuf> {
    match flavor {
        Flavor::Real => default_local_data_dir(),
        Flavor::Mock => crate::settings::config_dir(config_override),
    }
}

fn kind_name(flavor: Flavor) -> &'static str {
    match flavor {
        Flavor::Real => "real",
        Flavor::Mock => "mock",
    }
}

/// The file whose OS lock marks the owner. It is never deleted: on unix a lock on a deleted
/// file would not stop a process that creates the name again.
pub fn lock_file(dir: &Path, flavor: Flavor) -> PathBuf {
    dir.join(format!("control-{}.lock", kind_name(flavor)))
}

/// The owner's [`Endpoint`]. Apart from the lock, because Windows keeps other handles from
/// reading a locked file.
pub fn endpoint_file(dir: &Path, flavor: Flavor) -> PathBuf {
    dir.join(format!("control-{}.json", kind_name(flavor)))
}

#[cfg(test)]
mod tests {
    use colab_playground_core::{backend::BackendKind as Flavor, sessions::Accelerator};

    use super::{
        CloseForwardArgs, Code, Command, ForwardArgs, RefreshArgs, Request, Response, StartArgs,
        StopArgs, SwitchAccountArgs, Token, endpoint_file, lock_file,
    };

    #[test]
    fn a_request_and_a_response_round_trip_as_one_line() {
        let request = Request {
            v: super::PROTOCOL_VERSION,
            token: Token::from_text("abc"),
            backend: Flavor::Mock,
            command: Command::Sessions,
        };
        let line = serde_json::to_string(&request).expect("serialises");
        assert!(!line.contains('\n'));
        assert_eq!(
            line, r#"{"v":1,"token":"abc","backend":"mock","command":"sessions"}"#,
            "a read request is what an owner of the first version reads"
        );
        assert_eq!(
            serde_json::from_str::<Request>(&line).expect("parses"),
            request
        );

        let start = Request {
            command: Command::Start(StartArgs {
                accelerator: Some(Accelerator::T4),
                name: None,
                yes: true,
            }),
            ..request
        };
        let line = serde_json::to_string(&start).expect("serialises");
        assert_eq!(
            line,
            r#"{"v":1,"token":"abc","backend":"mock","command":"start","args":{"accelerator":"T4","yes":true}}"#
        );
        assert_eq!(
            serde_json::from_str::<Request>(&line).expect("parses"),
            start
        );
        let preview: Command =
            serde_json::from_str(r#"{"command":"stop","args":{"runtime":"t4-91c2"}}"#)
                .expect("parses");
        assert_eq!(
            preview,
            Command::Stop(StopArgs {
                runtime: "t4-91c2".into(),
                account: None,
                yes: false,
            }),
            "without yes it is a preview"
        );
        let forward: Command = serde_json::from_str(
            r#"{"command":"forward","args":{"runtime":"a100-7f3a","remote_port":8000}}"#,
        )
        .expect("parses");
        assert_eq!(
            forward,
            Command::Forward(ForwardArgs {
                runtime: "a100-7f3a".into(),
                account: None,
                remote_port: Some(8000),
                local_port: None,
                health_path: None,
                yes: false,
            })
        );
        let close: Command = serde_json::from_str(
            r#"{"command":"close_forward","args":{"local_port":8000,"yes":true}}"#,
        )
        .expect("parses");
        assert_eq!(
            close,
            Command::CloseForward(CloseForwardArgs {
                local_port: 8000,
                yes: true,
            })
        );
        let switch: Command = serde_json::from_str(
            r#"{"command":"switch_account","args":{"account":"lin@example.com","yes":true}}"#,
        )
        .expect("parses");
        assert_eq!(
            switch,
            Command::SwitchAccount(SwitchAccountArgs {
                account: "lin@example.com".into(),
                yes: true,
            })
        );
        let refresh: Command =
            serde_json::from_str(r#"{"command":"refresh","args":{}}"#).expect("parses");
        assert_eq!(refresh, Command::Refresh(RefreshArgs { yes: false }));
        for refused in [
            r#"{"command":"stop","args":{"runtime":"t4-91c2","force":true}}"#,
            r#"{"command":"set_auto_stop","args":{"runtime":"t4-91c2","in":600}}"#,
            r#"{"command":"refresh","args":{"account":"lin"}}"#,
            r#"{"command":"switch_account","args":{}}"#,
            r#"{"command":"stop"}"#,
            r#"{"command":"start","args":{"yes":"true"}}"#,
            r#"{"command":"status","args":{"account":"lin"}}"#,
            r#"{"command":"extend","args":{"runtime":"a100-7f3a","by":86400}}"#,
            r#"{"command":"forward","args":{"runtime":"a100-7f3a","remote_port":70000}}"#,
            r#"{"command":"close_forward","args":{"local_port":"8000"}}"#,
        ] {
            assert!(
                serde_json::from_str::<Command>(refused).is_err(),
                "{refused} is refused, not read as something else"
            );
        }

        let response = Response::failure(Some(Flavor::Real), Code::ControlOff, None);
        let line = serde_json::to_string(&response).expect("serialises");
        assert_eq!(
            line,
            r#"{"ok":false,"backend":"real","error":{"code":"control_off"}}"#
        );
        assert_eq!(
            serde_json::from_str::<Response>(&line).expect("parses"),
            response
        );
    }

    #[test]
    fn tokens_are_fresh_hex_and_never_shown() {
        let one = Token::generate().expect("random bytes");
        let two = Token::generate().expect("random bytes");
        assert_ne!(one, two);
        assert_eq!(one.0.len(), super::TOKEN_BYTES * 2);
        assert!(one.0.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(format!("{one:?}"), "Token(…)");
        assert!(one.matches(&one.0.clone()));
        assert!(!one.matches(&two.0));
        assert!(!one.matches(""));
        assert!(!one.matches(&one.0[1..]));
    }

    #[test]
    fn each_backend_has_its_own_files() {
        let dir = std::path::Path::new("state");
        assert_ne!(lock_file(dir, Flavor::Mock), lock_file(dir, Flavor::Real));
        assert_ne!(
            endpoint_file(dir, Flavor::Mock),
            endpoint_file(dir, Flavor::Real)
        );
        assert_ne!(
            lock_file(dir, Flavor::Mock),
            endpoint_file(dir, Flavor::Mock)
        );
    }

    #[test]
    fn code_to_run_travels_in_the_request() {
        use colab_playground_core::backend::CodeLanguage;

        use super::{ExecArgs, MAX_CODE_BYTES, MAX_REQUEST_BYTES};

        let exec: Command = serde_json::from_str(
            r#"{"command":"exec","args":{"runtime":"t4-91c2","code":"print(1)\n"}}"#,
        )
        .expect("parses");
        assert_eq!(
            exec,
            Command::Exec(ExecArgs {
                runtime: "t4-91c2".into(),
                account: None,
                language: CodeLanguage::Python,
                code: "print(1)\n".into(),
                yes: false,
            }),
            "Python unless it says otherwise, and without yes a preview"
        );
        assert!(exec.changes());
        let bash: Command = serde_json::from_str(
            r#"{"command":"exec","args":{"runtime":"t4-91c2","language":"bash","code":"ls","yes":true}}"#,
        )
        .expect("parses");
        assert!(
            matches!(bash, Command::Exec(args) if args.language == CodeLanguage::Bash && args.yes)
        );
        for refused in [
            r#"{"command":"exec","args":{"runtime":"t4-91c2"}}"#,
            r#"{"command":"exec","args":{"runtime":"t4-91c2","code":"ls","language":"ruby"}}"#,
            r#"{"command":"exec","args":{"runtime":"t4-91c2","code":"ls","cwd":"/tmp"}}"#,
            r#"{"command":"exec","args":{"runtime":"t4-91c2","code":"ls","timeout":5}}"#,
        ] {
            assert!(
                serde_json::from_str::<Command>(refused).is_err(),
                "{refused} is refused, not read as something else"
            );
        }

        // The longest code, written by JSON at its longest, still fits a request.
        let longest = Request {
            v: super::PROTOCOL_VERSION,
            token: Token::from_text(&"f".repeat(64)),
            backend: Flavor::Real,
            command: Command::Exec(ExecArgs {
                runtime: "a".repeat(63),
                account: Some("someone@example.com".into()),
                language: CodeLanguage::Bash,
                code: "\u{1}".repeat(MAX_CODE_BYTES),
                yes: true,
            }),
        };
        let line = serde_json::to_string(&longest).expect("serialises");
        assert!(
            line.len() as u64 <= MAX_REQUEST_BYTES,
            "{} bytes",
            line.len()
        );
    }
}
