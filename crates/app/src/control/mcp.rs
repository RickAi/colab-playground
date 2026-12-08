//! `colab-playground mcp`: the commands of `ctl` as the tools of a Model Context Protocol server,
//! for agents that speak MCP. A tool call is one `ctl` request to the copy of the app that owns
//! the state, so it reads and changes what the window shows, under the same two permissions, and
//! the server never builds a backend, starts the app or keeps anything between calls.
//!
//! The transport is MCP's stdio one: JSON-RPC 2.0, one message per line each way, with the log on
//! standard error. Clients of both eras of the protocol are in use, so both are served: legacy
//! versions agree on a version with `initialize` first, modern ones name it on every request.

use std::{
    collections::VecDeque,
    ffi::OsString,
    io::{self, BufRead, Write},
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread,
    time::Duration,
};

use colab_playground_core::backend::{BackendKind as Flavor, CodeLanguage};
use serde_json::{Map, Value, json};

use super::{
    CancelArgs, CloseForwardArgs, Code, Command, ExecArgs, ExtendArgs, ForwardArgs, OperationArgs,
    RefreshArgs, Response, SetAutoStopArgs, StartArgs, StopArgs, SwitchAccountArgs,
    ctl::{self, CtlError, FAILED, MISUSED},
    kind_name, state_dir,
};
use crate::{
    backend::{Build, resolve_flavor},
    state::FORWARD_START_PORT,
};

/// Versions that name themselves on every request, newest first.
const MODERN_VERSIONS: [&str; 1] = ["2026-07-28"];
/// Versions that agree on a version with `initialize`, newest first. Clients of 2025-03-26 may
/// send batches, which the server takes in every version.
const LEGACY_VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const VERSION_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPABILITIES_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_KEY: &str = "io.modelcontextprotocol/serverInfo";

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
/// MCP's own code: the request names a version this server does not speak.
const UNSUPPORTED_VERSION: i64 = -32022;

/// The longest `get_operation` waits in one call. MCP clients commonly give up on a call after a
/// minute, and the last request of a wait can take as long as `ctl`'s reply timeout on top.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// How long a modern client may keep the tool list and the discovery answer. Both change only
/// with the program, and a client starts the server again to get a new one.
const LIST_TTL_MS: u64 = 60 * 60 * 1000;

/// What a model is told about the server as a whole; each tool says the rest.
const INSTRUCTIONS: &str = "Colab Playground is a desktop app that runs Google Colab runtimes. \
These tools act through the copy that is open on this computer, and its window shows what they \
do. They answer not_running while it is closed, control_off until the user allows control from \
the command line in its Settings, and changes_off for a change until the user also allows changes \
there. A tool that changes something only previews it unless yes is true: the preview says what \
the change would cost or end. A runtime bills the user's compute units until it stops, and the \
limits set in the app apply to every runtime started here. A change answers at once with an \
operation to follow with get_operation.";

const RUNTIME: &str = "A session name, a name in the Colab CLI or an endpoint (id.name, the label \
of a runtime started with the Colab CLI, or id.endpoint in list_runtimes). A runtime opened in the \
browser has no name: name it by its endpoint";
const ACCOUNT: &str =
    "The email or id of the runtime's account, for a name that more than one account has";
const ACCOUNT_LEFT_OUT: &str = "the runtime is looked for on every saved account, and a name that \
more than one runtime has is refused";
const OPERATION_ID: &str = "The operation's id, as the tool that began it answered";
const YES: &str = "true to do it, false to change nothing and answer with a preview";

/// How to call `mcp`, printed with an argument error and for `--help`.
pub fn usage() -> String {
    let backends = if Build::CURRENT.mock {
        "[--real | --mock]"
    } else {
        "[--real]"
    };
    format!(
        "usage: colab-playground mcp {backends}
Serves the commands of ctl as the tools of an MCP server on standard input and output, for an
MCP client to start. Each tool asks the running Colab Playground, which must allow control from
the command line (Settings); the tools that take yes need it to allow changes too."
    )
}

/// Checks `mcp`'s arguments, the backend flags alone, before anything is read: `Ok(None)` asks
/// for the usage. The backend is chosen as `ctl` chooses it.
pub fn parse_args<S: AsRef<str>>(
    args: &[S],
    env: Option<&str>,
    build: Build,
) -> Result<Option<Flavor>, CtlError> {
    let mut backends = Vec::new();
    let mut help = false;
    for arg in args.iter().map(AsRef::as_ref) {
        match arg {
            "--mock" | "--real" => backends.push(arg),
            "--help" | "-h" => help = true,
            _ => return Err(CtlError::UnknownArgument(arg.to_owned())),
        }
    }
    if help {
        return Ok(None);
    }
    resolve_flavor(&backends, env, build)
        .map(Some)
        .map_err(CtlError::Backend)
}

/// Runs `mcp` with `args` (after `mcp`) until the client closes standard input, and returns the
/// exit code. `backend_env` and `config_override` are the values of `COLAB_PLAYGROUND_BACKEND`
/// and `COLAB_PLAYGROUND_CONFIG_DIR`.
pub fn run<S: AsRef<str>>(
    args: &[S],
    backend_env: Option<&str>,
    config_override: Option<OsString>,
) -> i32 {
    let flavor = match parse_args(args, backend_env, Build::CURRENT) {
        Ok(Some(flavor)) => flavor,
        Ok(None) => {
            // A reader that closed the pipe early has what it wanted.
            let _ = writeln!(io::stdout().lock(), "{}", usage());
            return 0;
        }
        Err(error) => {
            let _ = writeln!(
                io::stderr().lock(),
                "colab-playground mcp: {error}\n{}",
                usage()
            );
            return MISUSED;
        }
    };
    let dir = state_dir(flavor, config_override);
    let mut server = Server {
        ask: |command: &Command, wait| ctl::ask(dir.as_deref(), flavor, command, wait),
    };
    log::info!("mcp: serving the app on the {} backend", kind_name(flavor));
    match serve(
        &mut server,
        io::BufReader::new(io::stdin()),
        io::stdout().lock(),
    ) {
        Ok(()) => 0,
        Err(error) => {
            log::warn!("mcp: the connection to the client broke: {error}");
            FAILED
        }
    }
}

/// Answers each line of `input` on `output` until the client closes `input`. Calls are answered
/// one at a time, in order, while a thread of its own reads `input`: a client can send more while
/// a call runs, and cancel what it sent, and a request whose client stopped waiting before it
/// reached the app is left undone (DESIGN.md).
fn serve<A>(
    server: &mut Server<A>,
    input: impl BufRead + Send + 'static,
    mut output: impl Write,
) -> io::Result<()>
where
    A: FnMut(&Command, Option<Duration>) -> Value,
{
    let inbox = Arc::new(Inbox::default());
    let filling = Arc::clone(&inbox);
    thread::Builder::new()
        .name("mcp-input".into())
        .spawn(move || filling.fill(input))?;
    while let Some(message) = inbox.next()? {
        if let Some(answer) = server.answer_read(message) {
            serde_json::to_writer(&mut output, &answer)?;
            output.write_all(b"\n")?;
            output.flush()?;
        }
    }
    Ok(())
}

/// What the client sent that no call has taken yet, in the order it came.
#[derive(Default)]
struct Inbox {
    waiting: Mutex<Waiting>,
    changed: Condvar,
}

#[derive(Default)]
struct Waiting {
    messages: VecDeque<Result<Value, RpcError>>,
    /// How the input ended, once it has: at its end, or with the error that reading it gave.
    ended: Option<io::Result<()>>,
}

impl Inbox {
    /// Reads `input` to its end, keeping each message for a call to take. A cancellation takes
    /// the request it names out of what waits, as MCP lets a server stop a cancelled request;
    /// one that a call has taken already goes on as before.
    fn fill(&self, mut input: impl BufRead) {
        let mut line = Vec::new();
        let ended = loop {
            line.clear();
            match input.read_until(b'\n', &mut line) {
                Ok(0) => break Ok(()),
                Ok(_) => {}
                Err(error) => break Err(error),
            }
            let Some(message) = read(&line) else {
                continue;
            };
            let mut waiting = self.lock();
            if let Ok(message) = &message {
                for id in cancelled(message) {
                    waiting.cancel(id);
                }
            }
            waiting.messages.push_back(message);
            self.changed.notify_one();
        };
        self.lock().ended = Some(ended);
        self.changed.notify_one();
    }

    /// The next message, once there is one; `None` after the last one, once the input ended.
    fn next(&self) -> io::Result<Option<Result<Value, RpcError>>> {
        let mut waiting = self.lock();
        loop {
            if let Some(message) = waiting.messages.pop_front() {
                return Ok(Some(message));
            }
            if let Some(ended) = waiting.ended.take() {
                return ended.map(|()| None);
            }
            waiting = self
                .changed
                .wait(waiting)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Waiting {
    /// Leaves undone the waiting request with `id`, in a batch too.
    fn cancel(&mut self, id: &Value) {
        let named =
            |message: &Value| message.get("method").is_some() && message.get("id") == Some(id);
        let mut left_undone = false;
        self.messages.retain_mut(|message| match message {
            Ok(Value::Array(batch)) => {
                let size = batch.len();
                batch.retain(|message| !named(message));
                left_undone |= batch.len() < size;
                !batch.is_empty()
            }
            Ok(message) => {
                let cancelled = named(message);
                left_undone |= cancelled;
                !cancelled
            }
            Err(_) => true,
        });
        if left_undone {
            log::info!("mcp: request {id} was cancelled before its turn, so it is left undone");
        }
    }
}

/// One line from the client, as JSON; `None` for a blank line.
fn read(line: &[u8]) -> Option<Result<Value, RpcError>> {
    match std::str::from_utf8(line) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(
            serde_json::from_str(text)
                .map_err(|error| RpcError::new(PARSE_ERROR, format!("not JSON: {error}"))),
        ),
        // MCP's messages are UTF-8. Replacing the bytes that are not could change an id and
        // run a request under it, so the line gets the parse error instead.
        Err(_) => Some(Err(RpcError::new(PARSE_ERROR, "not UTF-8"))),
    }
}

/// The ids of the requests that a message, or a batch, cancels.
fn cancelled(message: &Value) -> Vec<&Value> {
    fn one(message: &Value) -> Option<&Value> {
        let cancels = message.get("method").and_then(Value::as_str)
            == Some("notifications/cancelled")
            && message.get("id").is_none();
        cancels
            .then(|| message.get("params")?.get("requestId"))
            .flatten()
    }
    match message {
        Value::Array(batch) => batch.iter().filter_map(one).collect(),
        message => one(message).into_iter().collect(),
    }
}

/// Answers one client. `ask` sends a command to the app, follows its operation for the given
/// time, and returns what `ctl` prints.
struct Server<A> {
    ask: A,
}

impl<A> Server<A>
where
    A: FnMut(&Command, Option<Duration>) -> Value,
{
    /// The answer to one line, as tests send it.
    #[cfg(test)]
    fn answer_line(&mut self, line: &str) -> Option<Value> {
        self.answer_read(read(line.as_bytes())?)
    }

    /// The answer to one message as it was read, if it needs one: a response, or a batch of
    /// them.
    fn answer_read(&mut self, message: Result<Value, RpcError>) -> Option<Value> {
        match message {
            Err(error) => Some(failed(Value::Null, error)),
            Ok(Value::Array(batch)) if batch.is_empty() => Some(failed(
                Value::Null,
                RpcError::new(INVALID_REQUEST, "an empty batch"),
            )),
            Ok(Value::Array(batch)) => {
                let answers: Vec<Value> = batch
                    .into_iter()
                    .filter_map(|message| self.answer(message))
                    .collect();
                (!answers.is_empty()).then_some(Value::Array(answers))
            }
            Ok(message) => self.answer(message),
        }
    }

    fn answer(&mut self, message: Value) -> Option<Value> {
        let Value::Object(mut message) = message else {
            return Some(failed(
                Value::Null,
                RpcError::new(INVALID_REQUEST, "not a JSON-RPC message"),
            ));
        };
        let id = message.remove("id");
        let Some(method) = message.get("method").and_then(Value::as_str) else {
            // A response: this server asks the client nothing, so nothing waits for one.
            if message.contains_key("result") || message.contains_key("error") {
                return None;
            }
            return Some(failed(
                id.unwrap_or(Value::Null),
                RpcError::new(INVALID_REQUEST, "a request names its method"),
            ));
        };
        // A notification (initialized, cancelled, progress) needs no answer. A cancellation has
        // done what it does where the input is read (`Inbox::fill`).
        let id = id?;
        // Checked before anything runs, so an answer always carries the id it answers. 1.0 is
        // an integer too, as JSON Schema counts them, but only below 2^52: from there on a
        // fraction no longer shows in the number it is read as.
        let good_id = id.is_string()
            || id.is_i64()
            || id.is_u64()
            || id
                .as_f64()
                .is_some_and(|value| value.fract() == 0.0 && value.abs() < 2_f64.powi(52));
        if !good_id || message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Some(failed(
                if good_id { id } else { Value::Null },
                RpcError::new(
                    INVALID_REQUEST,
                    "a request is JSON-RPC 2.0, with a string or integer id",
                ),
            ));
        }
        let outcome = match message.get("params") {
            None | Some(Value::Null) => self.request(method, &Map::new()),
            Some(Value::Object(params)) => self.request(method, params),
            Some(_) => Err(RpcError::new(INVALID_PARAMS, "params is an object")),
        };
        Some(match outcome {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(error) => failed(id, error),
        })
    }

    fn request(&mut self, method: &str, params: &Map<String, Value>) -> Result<Value, RpcError> {
        // Discovery is modern whoever asks: a client asks it to learn the era.
        let modern = is_modern(params)? || method == "server/discover";
        let mut result = match method {
            "initialize" => initialize(params),
            "server/discover" => discover(),
            "ping" => json!({}),
            "tools/list" => tools_list(modern),
            "tools/call" => self.call(params)?,
            _ => {
                return Err(RpcError::new(
                    METHOD_NOT_FOUND,
                    format!("no method {method:?}"),
                ));
            }
        };
        if modern && let Some(result) = result.as_object_mut() {
            result.insert("resultType".into(), "complete".into());
            let meta = result
                .entry("_meta")
                .or_insert_with(|| Value::Object(Map::new()));
            if let Some(meta) = meta.as_object_mut() {
                meta.insert(SERVER_INFO_KEY.into(), server_info());
            }
        }
        Ok(result)
    }

    fn call(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let name = params
            .get("name")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, "tools/call names a tool"))?;
        let tool = TOOLS
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| RpcError::new(INVALID_PARAMS, format!("Unknown tool: {name}")))?;
        let given = match params.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(arguments)) => arguments.clone(),
            Some(_) => {
                return Err(RpcError::new(
                    INVALID_PARAMS,
                    "the arguments of a tool are an object",
                ));
            }
        };
        log::debug!("mcp: called {name}");
        // A wrong argument is the tool's answer, not a protocol error, so the model sees it and
        // can try again; nothing reaches the app.
        let answer = match tool.call(given) {
            Ok(Call { command, wait }) => (self.ask)(&command, wait),
            Err(message) => serde_json::to_value(Response::failure(
                None,
                Code::InvalidArguments,
                Some(message),
            ))
            .unwrap_or_default(),
        };
        let failed = answer.get("ok") != Some(&Value::Bool(true));
        Ok(json!({
            "content": [{ "type": "text", "text": answer.to_string() }],
            "structuredContent": answer,
            "isError": failed,
        }))
    }
}

/// Whether a request is a modern one: only those name their version, in `_meta`. A legacy
/// client agreed on its version with `initialize`, and an answer to it carries nothing modern.
fn is_modern(params: &Map<String, Value>) -> Result<bool, RpcError> {
    let meta = params.get("_meta").and_then(Value::as_object);
    let Some(version) = meta.and_then(|meta| meta.get(VERSION_KEY)) else {
        return Ok(false);
    };
    let Some(version) = version.as_str() else {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!("{VERSION_KEY} is a string"),
        ));
    };
    if LEGACY_VERSIONS.contains(&version) {
        return Ok(false);
    }
    if !MODERN_VERSIONS.contains(&version) {
        return Err(RpcError {
            code: UNSUPPORTED_VERSION,
            message: "Unsupported protocol version".into(),
            data: Some(json!({ "supported": supported_versions(), "requested": version })),
        });
    }
    let capabilities = meta.and_then(|meta| meta.get(CLIENT_CAPABILITIES_KEY));
    if !capabilities.is_some_and(Value::is_object) {
        return Err(RpcError::new(
            INVALID_PARAMS,
            format!(
                "a request of version {version} carries {CLIENT_CAPABILITIES_KEY} in _meta, \
an object"
            ),
        ));
    }
    Ok(true)
}

fn supported_versions() -> Vec<&'static str> {
    MODERN_VERSIONS.into_iter().chain(LEGACY_VERSIONS).collect()
}

fn server_info() -> Value {
    json!({
        "name": "colab-playground",
        "title": "Colab Playground",
        "version": env!("CARGO_PKG_VERSION"),
    })
}

fn capabilities() -> Value {
    json!({ "tools": {} })
}

/// The legacy handshake: the version the client asked for when the server speaks it, else the
/// newest legacy one, which the client may refuse.
fn initialize(params: &Map<String, Value>) -> Value {
    let asked = params.get("protocolVersion").and_then(Value::as_str);
    let version = LEGACY_VERSIONS
        .into_iter()
        .find(|version| Some(*version) == asked)
        .unwrap_or(LEGACY_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": capabilities(),
        "serverInfo": server_info(),
        "instructions": INSTRUCTIONS,
    })
}

/// Lists the legacy versions too, as a server that speaks both eras does: a client that
/// supports one of those agrees on it with `initialize`.
fn discover() -> Value {
    json!({
        "supportedVersions": supported_versions(),
        "capabilities": capabilities(),
        "instructions": INSTRUCTIONS,
        "ttlMs": LIST_TTL_MS,
        "cacheScope": "public",
    })
}

fn tools_list(modern: bool) -> Value {
    let mut result = json!({ "tools": TOOLS.iter().map(Tool::describe).collect::<Vec<_>>() });
    if modern {
        result["ttlMs"] = LIST_TTL_MS.into();
        result["cacheScope"] = "public".into();
    }
    result
}

/// A JSON-RPC error.
#[derive(Debug, PartialEq)]
struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        RpcError {
            code,
            message: message.into(),
            data: None,
        }
    }
}

fn failed(id: Value, error: RpcError) -> Value {
    let mut body = json!({ "code": error.code, "message": error.message });
    if let Some(data) = error.data {
        body["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": body })
}

/// What a tool call asks the app.
#[derive(Debug, PartialEq)]
struct Call {
    command: Command,
    /// How long to follow the operation in the answer.
    wait: Option<Duration>,
}

impl From<Command> for Call {
    fn from(command: Command) -> Self {
        Call {
            command,
            wait: None,
        }
    }
}

/// What a tool can do, for the hints a client shows or decides on before a call.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Effect {
    /// Reads what the app shows.
    Reads,
    /// With `yes`, adds something: a runtime, time before an auto-stop, a forward, an auto-stop
    /// where there was none.
    Adds,
    /// With `yes`, can end something: a runtime and what is on it, a forward, a start; a refresh
    /// through its cost-guard round, a switch through the forwards it closes.
    Ends,
    /// With `yes`, runs code, which can change or delete anything on its runtime.
    Runs,
}

/// The kind of value an argument takes: its schema, and the values it takes in the words of the
/// check that refuses the others (`ctl`'s, where `ctl` takes the argument too), so what a tool
/// says of an argument is what it checks.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Text,
    Hardware,
    /// A session name.
    Name,
    /// A port on this computer.
    Port,
    /// A port on the runtime, where a forward goes: never Colab's own, and by default the one
    /// the app's dialog starts with.
    RuntimePort,
    /// A path the app checks through a forward.
    HealthPath,
    /// Seconds to wait, up to [`MAX_WAIT`].
    Wait,
    /// Code to run.
    Code,
    /// What code is written in.
    Language,
    Yes,
}

impl Kind {
    fn rule(self) -> Option<String> {
        match self {
            Kind::Text | Kind::Yes => None,
            Kind::Hardware => Some(ctl::hardware_rule()),
            Kind::Name => Some(ctl::NAME_RULE.to_owned()),
            Kind::Port => Some(ctl::PORT_RULE.to_owned()),
            Kind::RuntimePort => Some(ctl::runtime_port_rule()),
            Kind::HealthPath => Some(ctl::HEALTH_RULE.to_owned()),
            Kind::Wait => Some(wait_rule()),
            Kind::Code => Some(ctl::code_rule()),
            Kind::Language => Some(language_rule()),
        }
    }

    /// What the app takes when the argument is left out, where that is one value.
    fn default(self) -> Option<Value> {
        match self {
            Kind::RuntimePort => Some(FORWARD_START_PORT.into()),
            Kind::Language => Some(CodeLanguage::default().as_str().into()),
            Kind::Yes => Some(false.into()),
            _ => None,
        }
    }
}

/// `get_operation` waits less than `ctl operation --wait` may.
fn wait_rule() -> String {
    format!("a number of seconds up to {}", MAX_WAIT.as_secs())
}

/// `ctl exec` picks Bash with a flag of its own, where `run_code` takes a name.
fn language_rule() -> String {
    let names: Vec<&str> = CodeLanguage::ALL.map(CodeLanguage::as_str).to_vec();
    names.join(" or ")
}

struct Param {
    name: &'static str,
    kind: Kind,
    required: bool,
    /// What it is. Its description goes on with the values its kind takes and what it is when
    /// left out.
    about: &'static str,
    /// What it is when left out, for a kind without a default.
    left_out: Option<&'static str>,
}

/// One tool: what a client is told about it, and how its arguments become a command.
struct Tool {
    name: &'static str,
    title: &'static str,
    description: &'static str,
    effect: Effect,
    params: &'static [Param],
    build: fn(&mut Arguments) -> Result<Call, String>,
}

impl Tool {
    /// Checks every argument before anything is asked: one the tool does not take is refused,
    /// never ignored, so a misspelt one cannot pass for left out.
    fn call(&self, given: Map<String, Value>) -> Result<Call, String> {
        let mut arguments = Arguments {
            tool: self.name,
            given,
        };
        let call = (self.build)(&mut arguments)?;
        match arguments.given.keys().next() {
            Some(extra) => Err(format!("{} does not take {extra}", self.name)),
            None => Ok(call),
        }
    }

    fn describe(&self) -> Value {
        let properties: Map<String, Value> = self
            .params
            .iter()
            .map(|param| (param.name.to_owned(), param.schema()))
            .collect();
        let required: Vec<&str> = self
            .params
            .iter()
            .filter(|param| param.required)
            .map(|param| param.name)
            .collect();
        let annotations = match self.effect {
            Effect::Reads => json!({ "readOnlyHint": true, "openWorldHint": false }),
            // Not idempotent, not even a stop or a close: a runtime or a forward started since
            // can have the name or port that a repeated call names.
            Effect::Adds | Effect::Ends | Effect::Runs => json!({
                "readOnlyHint": false,
                "destructiveHint": self.effect != Effect::Adds,
                "idempotentHint": false,
                "openWorldHint": true,
            }),
        };
        let mut annotations = annotations;
        // Where clients of 2025-03-26 look for the title; later ones read the tool's own.
        annotations["title"] = self.title.into();
        json!({
            "name": self.name,
            "title": self.title,
            "description": self.description,
            "inputSchema": {
                "type": "object",
                "properties": properties,
                "required": required,
                "additionalProperties": false,
            },
            "annotations": annotations,
        })
    }
}

impl Param {
    fn schema(&self) -> Value {
        let mut schema = match self.kind {
            Kind::Text | Kind::Name | Kind::HealthPath | Kind::Code => json!({ "type": "string" }),
            Kind::Hardware => json!({
                "type": "string",
                "enum": ctl::hardware_labels().collect::<Vec<_>>(),
            }),
            Kind::Port | Kind::RuntimePort => {
                json!({ "type": "integer", "minimum": 1, "maximum": u16::MAX })
            }
            Kind::Wait => json!({ "type": "number", "minimum": 0, "maximum": MAX_WAIT.as_secs() }),
            Kind::Language => json!({
                "type": "string",
                "enum": CodeLanguage::ALL.map(CodeLanguage::as_str),
            }),
            Kind::Yes => json!({ "type": "boolean" }),
        };
        if let Some(default) = self.kind.default() {
            schema["default"] = default;
        }
        schema["description"] = self.description().into();
        schema
    }

    fn description(&self) -> String {
        let mut text = self.about.to_owned();
        if let Some(rule) = self.kind.rule() {
            text = format!("{text}: {rule}");
        }
        text.push('.');
        let left_out = match (self.left_out, self.kind.default()) {
            (Some(left_out), _) => Some(left_out.to_owned()),
            (None, Some(Value::String(default))) => Some(default),
            (None, Some(default)) => Some(default.to_string()),
            (None, None) => None,
        };
        if let Some(left_out) = left_out {
            text = format!("{text} Left out: {left_out}.");
        }
        text
    }
}

/// A call's arguments, taken one by one; what is left over afterwards was not the tool's. A
/// `null` counts as left out.
struct Arguments {
    tool: &'static str,
    given: Map<String, Value>,
}

impl Arguments {
    fn take(&mut self, name: &str) -> Option<Value> {
        self.given.remove(name).filter(|value| !value.is_null())
    }

    fn text(&mut self, name: &'static str) -> Result<Option<String>, String> {
        match self.take(name) {
            None => Ok(None),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(other) => Err(format!("{name} {other} is not a string")),
        }
    }

    fn required_text(&mut self, name: &'static str) -> Result<String, String> {
        self.text(name)?.ok_or_else(|| self.missing(name))
    }

    /// A number, as text for `ctl`'s check of the same value, which also takes it in a string.
    fn number(&mut self, name: &'static str) -> Result<Option<String>, String> {
        match self.take(name) {
            None => Ok(None),
            // 8000.0 is an integer to JSON Schema, and is 8000 to the check.
            Some(Value::Number(number)) => Ok(Some(match number.as_f64() {
                Some(value)
                    if number.is_f64()
                        && value.fract() == 0.0
                        && value.abs() <= f64::from(u32::MAX) =>
                {
                    format!("{value:.0}")
                }
                _ => number.to_string(),
            })),
            Some(Value::String(text)) => Ok(Some(text)),
            Some(other) => Err(format!("{name} {other} is not a number")),
        }
    }

    fn required_number(&mut self, name: &'static str) -> Result<String, String> {
        self.number(name)?.ok_or_else(|| self.missing(name))
    }

    /// Only `true` and `false`: nothing else counts as a yes.
    fn yes(&mut self) -> Result<bool, String> {
        match self.take("yes") {
            None => Ok(false),
            Some(Value::Bool(yes)) => Ok(yes),
            Some(other) => Err(format!("yes {other} is not true or false")),
        }
    }

    fn missing(&self, name: &str) -> String {
        format!("{} needs {name}", self.tool)
    }
}

fn shown(error: CtlError) -> String {
    error.to_string()
}

const fn required(name: &'static str, kind: Kind, about: &'static str) -> Param {
    Param {
        name,
        kind,
        required: true,
        about,
        left_out: None,
    }
}

const fn optional(
    name: &'static str,
    kind: Kind,
    about: &'static str,
    left_out: Option<&'static str>,
) -> Param {
    Param {
        name,
        kind,
        required: false,
        about,
        left_out,
    }
}

const YES_PARAM: Param = optional("yes", Kind::Yes, YES, None);
const RUNTIME_PARAM: Param = required("runtime", Kind::Text, RUNTIME);
const ACCOUNT_PARAM: Param = optional("account", Kind::Text, ACCOUNT, Some(ACCOUNT_LEFT_OUT));
const ID_PARAM: Param = required("id", Kind::Text, OPERATION_ID);

/// The tools, one for each command `ctl` offers, in the order its usage lists them.
const TOOLS: [Tool; 15] = [
    Tool {
        name: "get_status",
        title: "Status",
        description: "Colab Playground at a glance: the Colab CLI, the saved and active \
accounts, how many runtimes run, the compute units left in total, and what the app is busy with.",
        effect: Effect::Reads,
        params: &[],
        build: |_| Ok(Command::Status.into()),
    },
    Tool {
        name: "list_accounts",
        title: "Accounts",
        description: "The Google accounts saved in Colab Playground, the active one, and each \
one's last usage reading.",
        effect: Effect::Reads,
        params: &[],
        build: |_| Ok(Command::Accounts.into()),
    },
    Tool {
        name: "list_runtimes",
        title: "Runtimes",
        description: "The Colab runtimes on every saved account: hardware, estimated rate and \
spend, auto-stop, limits and port forwards. Also the accounts whose runtimes could not be listed \
(unknown, not absent) and the runtimes that ended while the app watched.",
        effect: Effect::Reads,
        params: &[],
        build: |_| Ok(Command::Sessions.into()),
    },
    Tool {
        name: "get_usage",
        title: "Usage",
        description: "Compute units per saved account and in total: balance, burn rate, time \
left at that rate and recent balances. A total says how many accounts whose usage is unknown it \
leaves out.",
        effect: Effect::Reads,
        params: &[],
        build: |_| Ok(Command::Usage.into()),
    },
    Tool {
        name: "start_runtime",
        title: "Start a runtime",
        description: "Starts a Colab runtime on the active account. It bills compute units until \
it stops. The app's Defaults fill in everything not given here, including the auto-stop, \
spending cap and other limits, which no argument changes. Without yes: true it starts nothing \
and answers with a preview: the hardware, the estimated rate of each card it can get and when it \
would stop on its own. \
With yes: true it answers at once with an operation; follow it with get_operation.",
        effect: Effect::Adds,
        params: &[
            optional(
                "hardware",
                Kind::Hardware,
                "The hardware to ask Colab for",
                Some("the hardware in the app's Defaults"),
            ),
            optional(
                "name",
                Kind::Name,
                "The session name",
                Some("a name is made up, and a start after a preview uses the one it showed"),
            ),
            YES_PARAM,
        ],
        build: |arguments| {
            let accelerator = arguments
                .text("hardware")?
                .map(|value| ctl::check_hardware("hardware", &value))
                .transpose()
                .map_err(shown)?;
            let name = arguments.text("name")?;
            if let Some(name) = &name {
                ctl::check_name("name", name).map_err(shown)?;
            }
            Ok(Command::Start(StartArgs {
                accelerator,
                name,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "stop_runtime",
        title: "Stop and end billing",
        description: "Stops a runtime on any saved account and ends its billing. Everything on \
the runtime is wiped. Without yes: true it stops nothing and answers with a preview of what \
would end. With yes: true it answers at once with an operation; follow it with get_operation.",
        effect: Effect::Ends,
        params: &[RUNTIME_PARAM, ACCOUNT_PARAM, YES_PARAM],
        build: |arguments| {
            Ok(Command::Stop(StopArgs {
                runtime: arguments.required_text("runtime")?,
                account: arguments.text("account")?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "extend_auto_stop",
        title: "Extend the auto-stop",
        description: "Moves the auto-stop of a runtime on the active account later by what the \
app's Extend adds: the runtime limit in its Defaults, or two hours without one. Refused for a \
runtime without an auto-stop (set_auto_stop gives one to a runtime this app started), and while \
more time is left than one extension adds. Without yes: true it changes nothing and answers with \
a preview.",
        effect: Effect::Adds,
        params: &[RUNTIME_PARAM, ACCOUNT_PARAM, YES_PARAM],
        build: |arguments| {
            Ok(Command::Extend(ExtendArgs {
                runtime: arguments.required_text("runtime")?,
                account: arguments.text("account")?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "forward_port",
        title: "Forward a port",
        description: "Forwards a port of a runtime on the active account to this computer, \
where it answers on 127.0.0.1. A runtime without a session name, such as one opened in the \
browser, cannot be forwarded. Without yes: true it opens nothing and answers with a preview that \
includes the local URL. With yes: true it answers with an operation that ends once the forward is \
up or has failed, or as cancelled when the forward is closed before that.",
        effect: Effect::Adds,
        params: &[
            RUNTIME_PARAM,
            optional("port", Kind::RuntimePort, "The port on the runtime", None),
            optional(
                "local_port",
                Kind::Port,
                "The port on this computer",
                Some("the same number as on the runtime"),
            ),
            optional(
                "health",
                Kind::HealthPath,
                "The path the app checks through the forward",
                Some("no path is checked"),
            ),
            ACCOUNT_PARAM,
            YES_PARAM,
        ],
        build: |arguments| {
            let runtime = arguments.required_text("runtime")?;
            let remote_port = arguments
                .number("port")?
                .map(|value| ctl::check_runtime_port("port", &value))
                .transpose()
                .map_err(shown)?;
            let local_port = arguments
                .number("local_port")?
                .map(|value| ctl::check_port("local_port", &value))
                .transpose()
                .map_err(shown)?;
            let health_path = arguments.text("health")?;
            if let Some(path) = &health_path {
                ctl::check_health("health", path).map_err(shown)?;
            }
            Ok(Command::Forward(ForwardArgs {
                runtime,
                account: arguments.text("account")?,
                remote_port,
                local_port,
                health_path,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "close_forward",
        title: "Close forward",
        description: "Closes the port forward that listens on a port of this computer, or \
clears one there that failed. Its runtime keeps running and billing. Without yes: true it closes \
nothing and answers with a preview.",
        effect: Effect::Ends,
        params: &[
            required(
                "local_port",
                Kind::Port,
                "The port on this computer that the forward listens on",
            ),
            YES_PARAM,
        ],
        build: |arguments| {
            let local_port = arguments.required_number("local_port")?;
            Ok(Command::CloseForward(CloseForwardArgs {
                local_port: ctl::check_port("local_port", &local_port).map_err(shown)?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "set_auto_stop",
        title: "Set an auto-stop",
        description: "Gives a runtime on the active account an auto-stop when it has none, as \
the app's \"Set auto-stop\" does: the runtime limit in its Defaults from now, or two hours \
without one. Only for a runtime this app started; an auto-stop that is there is moved with \
extend_auto_stop. Without yes: true it changes nothing and answers with a preview.",
        effect: Effect::Adds,
        params: &[RUNTIME_PARAM, ACCOUNT_PARAM, YES_PARAM],
        build: |arguments| {
            Ok(Command::SetAutoStop(SetAutoStopArgs {
                runtime: arguments.required_text("runtime")?,
                account: arguments.text("account")?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "refresh",
        title: "Refresh usage and runtimes",
        description: "Fetches the usage of every saved account and lists their runtimes again, \
as the app's refresh does. While the app manages runtimes, the cost-guard round that comes with \
it stops any that crossed one of their limits. Without yes: true it fetches nothing and answers \
with a preview that says whether a round comes with it. With yes: true it answers with an \
operation that ends once list_runtimes and get_usage show what it found.",
        effect: Effect::Ends,
        params: &[YES_PARAM],
        build: |arguments| {
            Ok(Command::Refresh(RefreshArgs {
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "switch_account",
        title: "Switch account",
        description: "Makes a saved account the active one, as the app's switch does. It closes \
the active account's port forwards; that account's runtimes keep running and billing, and code \
that run_code runs there keeps running but is no longer followed. Without yes: true it switches \
nothing and answers with a preview of what closes and what keeps running.",
        effect: Effect::Ends,
        params: &[
            required(
                "account",
                Kind::Text,
                "The email or id of a saved account, as list_accounts lists them",
            ),
            YES_PARAM,
        ],
        build: |arguments| {
            Ok(Command::SwitchAccount(SwitchAccountArgs {
                account: arguments.required_text("account")?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "get_operation",
        title: "Follow an operation",
        description: "How a change begun by another tool is going: running, succeeded, failed \
or cancelled, with a start's progress, the outcome of a start, an extension or a new auto-stop, \
and the output and exit code of code that run_code runs. With wait, it first waits up to that \
many seconds for the operation to end; still running after the wait is not a failure.",
        effect: Effect::Reads,
        params: &[
            ID_PARAM,
            optional(
                "wait",
                Kind::Wait,
                "How long to wait for the operation to end",
                Some("answer at once"),
            ),
        ],
        build: |arguments| {
            let id = arguments.required_text("id")?;
            let wait = arguments
                .number("wait")?
                .map(|value| match ctl::check_seconds("wait", &value) {
                    Ok(wait) if wait <= MAX_WAIT => Ok(wait),
                    _ => Err(CtlError::InvalidValue {
                        flag: "wait",
                        value,
                        expected: wait_rule(),
                    }),
                })
                .transpose()
                .map_err(shown)?;
            Ok(Call {
                command: Command::Operation(OperationArgs { id }),
                wait,
            })
        },
    },
    Tool {
        name: "cancel_operation",
        title: "Cancel a start or stop code",
        description: "Cancels a runtime start that is still under way and gives back anything \
it got, or stops code that run_code runs. Only a start or code can be cancelled; a forward that \
is still coming up ends when close_forward closes it. Without yes: true it cancels nothing and \
answers with a preview. With yes: true it answers at once; follow it with get_operation: a start \
ends cancelled once nothing it got is left billing, or failed with orphan_suspected if a runtime \
could not be given back. That runtime may still bill: find it with list_runtimes and stop it \
with stop_runtime.",
        effect: Effect::Ends,
        params: &[ID_PARAM, YES_PARAM],
        build: |arguments| {
            Ok(Command::Cancel(CancelArgs {
                id: arguments.required_text("id")?,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
    Tool {
        name: "run_code",
        title: "Run code on a runtime",
        description: "Runs Python or a Bash script on a runtime of the active account, as a \
program of its own in /content that keeps running until it ends, is cancelled or the runtime \
stops. It can change anything on the runtime. Without yes: true it runs nothing and answers with \
a preview. With yes: true it answers at once with an operation: get_operation shows the output \
read so far and, once the code ends, its exit code; cancel_operation stops it.",
        effect: Effect::Runs,
        params: &[
            RUNTIME_PARAM,
            required("code", Kind::Code, "The code to run"),
            optional(
                "language",
                Kind::Language,
                "What the code is written in",
                None,
            ),
            ACCOUNT_PARAM,
            YES_PARAM,
        ],
        build: |arguments| {
            let runtime = arguments.required_text("runtime")?;
            let code = arguments.required_text("code")?;
            let code = ctl::check_code("code", code.into_bytes()).map_err(shown)?;
            let language = match arguments.text("language")? {
                None => CodeLanguage::default(),
                Some(name) => CodeLanguage::ALL
                    .into_iter()
                    .find(|language| language.as_str() == name)
                    .ok_or_else(|| format!("language {name:?} is not {}", language_rule()))?,
            };
            Ok(Command::Exec(ExecArgs {
                runtime,
                account: arguments.text("account")?,
                language,
                code,
                yes: arguments.yes()?,
            })
            .into())
        },
    },
];

#[cfg(test)]
mod tests {
    use std::{
        cell::RefCell,
        io::{self, BufReader, Read},
        iter,
        rc::Rc,
        sync::mpsc,
        time::Duration,
    };

    use colab_playground_core::{
        backend::{BackendKind as Flavor, CodeLanguage},
        sessions::Accelerator,
    };
    use serde_json::{Map, Value, json};

    use super::{
        Call, Command, Effect, FORWARD_START_PORT, Kind, LEGACY_VERSIONS, MAX_WAIT,
        MODERN_VERSIONS, Server, TOOLS, Tool, parse_args, serve,
    };
    use crate::{
        backend::{BackendError, Build},
        control::{
            CancelArgs, CloseForwardArgs, CtlError, ExecArgs, ExtendArgs, ForwardArgs,
            MAX_CODE_BYTES, OperationArgs, RefreshArgs, Response, SetAutoStopArgs, StartArgs,
            StopArgs, SwitchAccountArgs, ctl, listen,
        },
    };

    const DEBUG: Build = Build {
        mock: true,
        debug: true,
    };
    /// A release download: no demo data.
    const DOWNLOAD: Build = Build {
        mock: false,
        debug: false,
    };

    type Asked = Rc<RefCell<Vec<(Command, Option<Duration>)>>>;

    /// A server whose app answers every command with `answer`, and what it was asked.
    fn server(
        answer: Value,
    ) -> (
        Server<impl FnMut(&Command, Option<Duration>) -> Value>,
        Asked,
    ) {
        let asked = Asked::default();
        let seen = asked.clone();
        let server = Server {
            ask: move |command: &Command, wait| {
                seen.borrow_mut().push((command.clone(), wait));
                answer.clone()
            },
        };
        (server, asked)
    }

    fn ok() -> Value {
        json!({ "ok": true, "backend": "mock", "data": { "now": 1 } })
    }

    fn request(
        server: &mut Server<impl FnMut(&Command, Option<Duration>) -> Value>,
        method: &str,
        params: Value,
    ) -> Value {
        let line = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        server.answer_line(&line.to_string()).expect("an answer")
    }

    fn result(answer: Value) -> Value {
        assert_eq!(answer["jsonrpc"], "2.0");
        assert_eq!(answer["id"], 7);
        assert!(answer.get("error").is_none(), "{answer}");
        answer["result"].clone()
    }

    fn error(answer: &Value) -> i64 {
        answer["error"]["code"].as_i64().expect("an error")
    }

    fn modern() -> Value {
        json!({
            "io.modelcontextprotocol/protocolVersion": MODERN_VERSIONS[0],
            "io.modelcontextprotocol/clientCapabilities": {},
        })
    }

    fn call(
        server: &mut Server<impl FnMut(&Command, Option<Duration>) -> Value>,
        tool: &str,
        arguments: Value,
    ) -> Value {
        result(request(
            server,
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        ))
    }

    /// The tool that runs `command`. A command `ctl` gains stops this from compiling until it is
    /// given a tool here and in `TOOLS`, so an agent on MCP can do what a script can.
    fn tool_for(command: &Command) -> Option<&'static str> {
        Some(match command {
            // The second launch's, never a client's.
            Command::Activate => return None,
            Command::Status => "get_status",
            Command::Accounts => "list_accounts",
            Command::Sessions => "list_runtimes",
            Command::Usage => "get_usage",
            Command::Start(_) => "start_runtime",
            Command::Stop(_) => "stop_runtime",
            Command::Extend(_) => "extend_auto_stop",
            Command::Forward(_) => "forward_port",
            Command::CloseForward(_) => "close_forward",
            Command::SetAutoStop(_) => "set_auto_stop",
            Command::Refresh(_) => "refresh",
            Command::SwitchAccount(_) => "switch_account",
            Command::Operation(_) => "get_operation",
            Command::Cancel(_) => "cancel_operation",
            Command::Exec(_) => "run_code",
        })
    }

    /// A call of every tool, with the call it makes.
    fn calls() -> Vec<(&'static str, Value, Call)> {
        vec![
            ("get_status", json!({}), Command::Status.into()),
            ("list_accounts", json!({}), Command::Accounts.into()),
            ("list_runtimes", json!(null), Command::Sessions.into()),
            ("get_usage", json!({}), Command::Usage.into()),
            (
                "start_runtime",
                json!({}),
                Command::Start(StartArgs::default()).into(),
            ),
            (
                "start_runtime",
                json!({ "hardware": "t4", "name": "train-1", "yes": true }),
                Command::Start(StartArgs {
                    accelerator: Some(Accelerator::T4),
                    name: Some("train-1".into()),
                    yes: true,
                })
                .into(),
            ),
            (
                "start_runtime",
                json!({ "hardware": "CPU", "name": null, "yes": false }),
                Command::Start(StartArgs {
                    accelerator: Some(Accelerator::None),
                    ..StartArgs::default()
                })
                .into(),
            ),
            (
                "stop_runtime",
                json!({ "runtime": "m-mock-1f2e", "account": "lin@example.com" }),
                Command::Stop(StopArgs {
                    runtime: "m-mock-1f2e".into(),
                    account: Some("lin@example.com".into()),
                    yes: false,
                })
                .into(),
            ),
            (
                // A name the Colab CLI took can start with `-`: `ctl` needs `--` before it, a
                // tool call does not.
                "stop_runtime",
                json!({ "runtime": "-train", "yes": true }),
                Command::Stop(StopArgs {
                    runtime: "-train".into(),
                    account: None,
                    yes: true,
                })
                .into(),
            ),
            (
                "extend_auto_stop",
                json!({ "runtime": "a100-7f3a", "yes": true }),
                Command::Extend(ExtendArgs {
                    runtime: "a100-7f3a".into(),
                    account: None,
                    yes: true,
                })
                .into(),
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2" }),
                Command::Forward(ForwardArgs {
                    runtime: "t4-91c2".into(),
                    account: None,
                    remote_port: None,
                    local_port: None,
                    health_path: None,
                    yes: false,
                })
                .into(),
            ),
            (
                "forward_port",
                json!({
                    "runtime": "t4-91c2",
                    "port": 7860,
                    "local_port": "17860",
                    "health": "/health",
                    "account": "ada@example.com",
                    "yes": true,
                }),
                Command::Forward(ForwardArgs {
                    runtime: "t4-91c2".into(),
                    account: Some("ada@example.com".into()),
                    remote_port: Some(7860),
                    local_port: Some(17860),
                    health_path: Some("/health".into()),
                    yes: true,
                })
                .into(),
            ),
            (
                "close_forward",
                json!({ "local_port": 8000, "yes": true }),
                Command::CloseForward(CloseForwardArgs {
                    local_port: 8000,
                    yes: true,
                })
                .into(),
            ),
            (
                "close_forward",
                json!({ "local_port": 8000.0 }),
                Command::CloseForward(CloseForwardArgs {
                    local_port: 8000,
                    yes: false,
                })
                .into(),
            ),
            (
                "set_auto_stop",
                json!({ "runtime": "t4-91c2", "account": "ada@example.com" }),
                Command::SetAutoStop(SetAutoStopArgs {
                    runtime: "t4-91c2".into(),
                    account: Some("ada@example.com".into()),
                    yes: false,
                })
                .into(),
            ),
            (
                "refresh",
                json!({}),
                Command::Refresh(RefreshArgs { yes: false }).into(),
            ),
            (
                "refresh",
                json!({ "yes": true }),
                Command::Refresh(RefreshArgs { yes: true }).into(),
            ),
            (
                "switch_account",
                json!({ "account": "lin@example.com", "yes": true }),
                Command::SwitchAccount(SwitchAccountArgs {
                    account: "lin@example.com".into(),
                    yes: true,
                })
                .into(),
            ),
            (
                "get_operation",
                json!({ "id": "1a2b3c4d-1" }),
                Command::Operation(OperationArgs {
                    id: "1a2b3c4d-1".into(),
                })
                .into(),
            ),
            (
                "get_operation",
                json!({ "id": "1a2b3c4d-1", "wait": 2.5 }),
                Call {
                    command: Command::Operation(OperationArgs {
                        id: "1a2b3c4d-1".into(),
                    }),
                    wait: Some(Duration::from_millis(2500)),
                },
            ),
            (
                "cancel_operation",
                json!({ "id": "1a2b3c4d-1", "yes": true }),
                Command::Cancel(CancelArgs {
                    id: "1a2b3c4d-1".into(),
                    yes: true,
                })
                .into(),
            ),
            (
                "run_code",
                json!({ "runtime": "t4-91c2", "code": "print(1)" }),
                Command::Exec(ExecArgs {
                    runtime: "t4-91c2".into(),
                    account: None,
                    language: CodeLanguage::Python,
                    code: "print(1)".into(),
                    yes: false,
                })
                .into(),
            ),
            (
                "run_code",
                json!({
                    "runtime": "t4-91c2",
                    "code": "nvidia-smi",
                    "language": "bash",
                    "account": "ada@example.com",
                    "yes": true,
                }),
                Command::Exec(ExecArgs {
                    runtime: "t4-91c2".into(),
                    account: Some("ada@example.com".into()),
                    language: CodeLanguage::Bash,
                    code: "nvidia-smi".into(),
                    yes: true,
                })
                .into(),
            ),
        ]
    }

    #[test]
    fn every_tool_runs_its_command_and_answers_what_ctl_prints() {
        let mut covered = Vec::new();
        let mut commands = Vec::new();
        for (tool, arguments, expected) in calls() {
            let (mut server, asked) = server(ok());
            let answer = call(&mut server, tool, arguments.clone());
            assert_eq!(
                asked.borrow().as_slice(),
                [(expected.command.clone(), expected.wait)],
                "{tool} {arguments}"
            );
            assert_eq!(answer["isError"], false, "{answer}");
            assert_eq!(answer["structuredContent"], ok());
            let text = answer["content"][0]["text"].as_str().expect("text");
            assert_eq!(answer["content"][0]["type"], "text");
            assert_eq!(serde_json::from_str::<Value>(text).expect("JSON"), ok());
            assert_eq!(tool_for(&expected.command), Some(tool));
            covered.push(tool);
            commands.push(expected.command.name());
        }
        let mut tools: Vec<&str> = TOOLS.iter().map(|tool| tool.name).collect();
        tools.sort_unstable();
        covered.sort_unstable();
        covered.dedup();
        assert_eq!(covered, tools, "every tool is called");
        let mut offered = ctl::commands().to_vec();
        offered.sort_unstable();
        commands.sort_unstable();
        commands.dedup();
        assert_eq!(commands, offered, "every command of ctl has a tool");
    }

    /// Each tool, with the `ctl` command it runs.
    fn tools_and_commands() -> Vec<(&'static Tool, &'static str)> {
        let calls = calls();
        TOOLS
            .iter()
            .map(|tool| {
                let (.., call) = calls
                    .iter()
                    .find(|(name, ..)| *name == tool.name)
                    .expect("a call of every tool");
                (tool, call.command.name())
            })
            .collect()
    }

    /// The argument of a tool that a flag of its `ctl` command gives.
    fn tool_argument(command: &str, flag: &str) -> String {
        match (command, flag) {
            // `ctl exec` takes code from a file too, and picks Bash with a flag of its own.
            ("exec", "--file") => "code".to_owned(),
            ("exec", "--bash") => "language".to_owned(),
            _ => flag.trim_start_matches("--").replace('-', "_"),
        }
    }

    #[test]
    fn every_tool_takes_the_arguments_of_its_command_under_the_same_names() {
        for (tool, command) in tools_and_commands() {
            let takes = ctl::takes(command);
            let mut expected: Vec<String> = takes
                .target
                .map(|(name, _)| name.replace('-', "_"))
                .into_iter()
                .collect();
            for flag in takes.flags {
                let argument = tool_argument(command, flag);
                if expected.last() != Some(&argument) {
                    expected.push(argument);
                }
            }
            let params: Vec<&str> = tool.params.iter().map(|param| param.name).collect();
            assert_eq!(params, expected, "{} runs ctl {command}", tool.name);
        }
    }

    /// The `ctl` command line that asks what a call of the tool of `command` with `arguments`
    /// asks; `None` when no command line can.
    fn ctl_line(command: &str, arguments: &Map<String, Value>) -> Option<Vec<String>> {
        let target = ctl::takes(command)
            .target
            .map(|(name, _)| name.replace('-', "_"));
        let mut line = vec![command.to_owned()];
        for (name, value) in arguments {
            if Some(name) != target.as_ref() {
                line.extend(ctl_words(name, value)?);
            }
        }
        line.extend(target.and_then(|target| arguments.get(&target)).map(word));
        Some(line)
    }

    /// The flags of a `ctl` command line that give the tool's argument `name` a `value`; `None`
    /// for a value that no command line gives.
    fn ctl_words(name: &str, value: &Value) -> Option<Vec<String>> {
        match (name, value) {
            ("yes", Value::Bool(yes)) => {
                Some(yes.then(|| "--yes".to_owned()).into_iter().collect())
            }
            ("language", Value::String(name)) => {
                let language = CodeLanguage::ALL
                    .into_iter()
                    .find(|language| language.as_str() == name)?;
                // So every language a tool offers can be asked for on the command line too.
                Some(match language {
                    CodeLanguage::Python => vec![],
                    CodeLanguage::Bash => vec!["--bash".to_owned()],
                })
            }
            (_, value) => Some(vec![format!("--{}", name.replace('_', "-")), word(value)]),
        }
    }

    /// A value as `ctl` is given it.
    fn word(value: &Value) -> String {
        value
            .as_str()
            .map_or_else(|| value.to_string(), str::to_owned)
    }

    #[test]
    fn a_tool_takes_and_refuses_what_its_command_takes_and_refuses() {
        // Values on both sides of each check's edges, a good one first. No wait longer than
        // MAX_WAIT: only a tool call refuses one.
        let tries = |kind: Kind| -> Vec<Value> {
            match kind {
                Kind::Text => vec![json!("t4-91c2")],
                Kind::Hardware => vec![json!("T4"), json!("cpu"), json!("B200"), json!("")],
                Kind::Name => vec![
                    json!("train-1"),
                    json!("x".repeat(63)),
                    json!("x".repeat(64)),
                    json!("-train"),
                    json!("has space"),
                ],
                Kind::Port | Kind::RuntimePort => vec![
                    json!(8000),
                    json!(1),
                    json!(8080),
                    json!(65535),
                    json!(0),
                    json!(65536),
                    json!(80.5),
                    json!("http"),
                ],
                Kind::HealthPath => vec![json!("/health"), json!("health"), json!("/a b")],
                Kind::Wait => vec![
                    json!(2.5),
                    json!(0),
                    json!(MAX_WAIT.as_secs()),
                    json!(-1),
                    json!("soon"),
                ],
                Kind::Code => vec![
                    json!("print(1)"),
                    json!(" \n"),
                    json!("#".repeat(MAX_CODE_BYTES)),
                    json!("#".repeat(MAX_CODE_BYTES + 1)),
                ],
                Kind::Language => CodeLanguage::ALL
                    .iter()
                    .map(|language| json!(language.as_str()))
                    .chain([json!("ruby")])
                    .collect(),
                Kind::Yes => vec![json!(true), json!(false)],
            }
        };
        for (tool, command) in tools_and_commands() {
            for param in tool.params {
                let left_out = None;
                for value in iter::once(left_out).chain(tries(param.kind).into_iter().map(Some)) {
                    let mut arguments: Map<String, Value> = tool
                        .params
                        .iter()
                        .filter(|other| other.required && other.name != param.name)
                        .map(|other| (other.name.to_owned(), tries(other.kind)[0].clone()))
                        .collect();
                    if let Some(value) = &value {
                        arguments.insert(param.name.to_owned(), value.clone());
                    }
                    let by_tool = tool
                        .call(arguments.clone())
                        .map(|call| (call.command, call.wait));
                    let Some(line) = ctl_line(command, &arguments) else {
                        assert!(by_tool.is_err(), "{} {arguments:?}", tool.name);
                        continue;
                    };
                    let by_ctl = ctl::parse_args(&line, None, DEBUG).map(|parsed| {
                        let parsed = parsed.expect("not --help");
                        (parsed.command, parsed.wait)
                    });
                    match (&by_tool, &by_ctl) {
                        (Ok(asked), Ok(as_ctl)) => {
                            assert_eq!(asked, as_ctl, "{} {arguments:?}", tool.name);
                        }
                        (Err(_), Err(_)) => {}
                        _ => panic!(
                            "{} {arguments:?}: {by_tool:?}, but ctl {line:?}: {by_ctl:?}",
                            tool.name
                        ),
                    }
                }
            }
        }
    }

    #[test]
    fn arguments_are_checked_as_ctl_checks_them_and_nothing_is_asked_otherwise() {
        for (tool, arguments, says) in [
            (
                "start_runtime",
                json!({ "hardware": "B200" }),
                "hardware \"B200\" is not one of CPU, T4",
            ),
            (
                "start_runtime",
                json!({ "name": "has space" }),
                "name \"has space\" is not a session name",
            ),
            (
                "start_runtime",
                json!({ "name": "-dash-first" }),
                "is not a session name",
            ),
            (
                "start_runtime",
                json!({ "yes": "true" }),
                "yes \"true\" is not true or false",
            ),
            (
                "start_runtime",
                json!({ "yes": 1 }),
                "yes 1 is not true or false",
            ),
            (
                "start_runtime",
                json!({ "yse": true }),
                "start_runtime does not take yse",
            ),
            (
                "start_runtime",
                json!({ "hardware": "T4", "max_runtime": 0 }),
                "does not take max_runtime",
            ),
            (
                "stop_runtime",
                json!({ "yes": true }),
                "stop_runtime needs runtime",
            ),
            (
                "stop_runtime",
                json!({ "runtime": 5 }),
                "runtime 5 is not a string",
            ),
            (
                "extend_auto_stop",
                json!({ "runtime": "a100-7f3a", "by": 86400 }),
                "does not take by",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "port": 8080 }),
                "other than 8080, which Colab keeps",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "port": 0 }),
                "port \"0\" is not a port number",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "port": 70000 }),
                "is not a port number",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "port": 80.5 }),
                "is not a port number",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "port": true }),
                "port true is not a number",
            ),
            (
                "run_code",
                json!({ "code": "print(1)" }),
                "run_code needs runtime",
            ),
            (
                "run_code",
                json!({ "runtime": "t4-91c2", "code": " \n" }),
                "code: no code to run",
            ),
            (
                "run_code",
                json!({ "runtime": "t4-91c2", "code": "#".repeat(MAX_CODE_BYTES + 1) }),
                "code: more than the 262144 bytes",
            ),
            (
                "run_code",
                json!({ "runtime": "t4-91c2", "code": "puts 1", "language": "ruby" }),
                "language \"ruby\" is not python or bash",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "local_port": "http" }),
                "local_port \"http\" is not a port number",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "health": "health" }),
                "health \"health\" is not a path",
            ),
            (
                "forward_port",
                json!({ "runtime": "t4-91c2", "health": "/a b" }),
                "is not a path",
            ),
            (
                "close_forward",
                json!({ "yes": true }),
                "close_forward needs local_port",
            ),
            (
                "close_forward",
                json!({ "local_port": 8000, "account": "lin" }),
                "does not take account",
            ),
            (
                "get_operation",
                json!({ "id": "x-1", "wait": 31 }),
                "wait \"31\" is not a number of seconds up to 30",
            ),
            (
                "get_operation",
                json!({ "id": "x-1", "wait": -1 }),
                "is not a number of seconds",
            ),
            (
                "get_operation",
                json!({ "id": "x-1", "yes": true }),
                "get_operation does not take yes",
            ),
            ("cancel_operation", json!({}), "cancel_operation needs id"),
            (
                "get_status",
                json!({ "account": "lin" }),
                "get_status does not take account",
            ),
        ] {
            let (mut server, asked) = server(ok());
            let answer = call(&mut server, tool, arguments.clone());
            assert!(
                asked.borrow().is_empty(),
                "{tool} {arguments} asked the app"
            );
            assert_eq!(answer["isError"], true, "{tool} {arguments}");
            let content = &answer["structuredContent"];
            assert_eq!(content["ok"], false);
            assert_eq!(content["error"]["code"], "invalid_arguments");
            assert!(
                content.get("backend").is_none(),
                "as for a wrong command line"
            );
            let message = content["error"]["message"].as_str().expect("a message");
            assert!(message.contains(says), "{tool} {arguments}: {message}");
        }
    }

    #[test]
    fn the_longest_wait_is_allowed() {
        let (mut server, asked) = server(ok());
        call(
            &mut server,
            "get_operation",
            json!({ "id": "x-1", "wait": MAX_WAIT.as_secs() }),
        );
        assert_eq!(asked.borrow()[0].1, Some(MAX_WAIT));
    }

    #[test]
    fn an_answer_that_is_not_ok_is_a_tool_error_the_model_can_read() {
        let refused = json!({
            "ok": false,
            "backend": "mock",
            "error": { "code": "control_off", "message": "Turn it on in Settings." },
        });
        let (mut server, _) = server(refused.clone());
        let answer = call(&mut server, "get_status", json!({}));
        assert_eq!(answer["isError"], true);
        assert_eq!(answer["structuredContent"], refused);
        let text = answer["content"][0]["text"].as_str().expect("text");
        assert_eq!(serde_json::from_str::<Value>(text).expect("JSON"), refused);
    }

    #[test]
    fn the_tool_list_tells_what_each_tool_takes_and_may_do() {
        let (mut server, _) = server(ok());
        let listed = result(request(&mut server, "tools/list", json!({})));
        let tools = listed["tools"].as_array().expect("tools");
        assert_eq!(tools.len(), TOOLS.len());
        for (tool, listed) in TOOLS.iter().zip(tools) {
            let name = listed["name"].as_str().expect("a name");
            assert_eq!(name, tool.name);
            assert!(
                !name.is_empty()
                    && name.len() <= 64
                    && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "{name} is a name every client takes"
            );
            assert!(
                !listed["description"]
                    .as_str()
                    .expect("described")
                    .is_empty()
            );
            assert_eq!(listed["title"], tool.title);
            assert_eq!(listed["annotations"]["title"], tool.title);
            let schema = &listed["inputSchema"];
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
            let properties = schema["properties"].as_object().expect("properties");
            let params: Vec<&str> = tool.params.iter().map(|param| param.name).collect();
            assert_eq!(properties.keys().collect::<Vec<_>>(), params, "{name}");
            for required in schema["required"].as_array().expect("required") {
                assert!(properties.contains_key(required.as_str().expect("a name")));
            }
            let reads = tool.effect == Effect::Reads;
            assert_eq!(listed["annotations"]["readOnlyHint"], reads, "{name}");
            assert_eq!(
                properties.contains_key("yes"),
                !reads,
                "{name}: a tool that can change something previews unless told yes"
            );
            if let Some(yes) = properties.get("yes") {
                assert_eq!(yes["type"], "boolean");
                assert_eq!(yes["default"], false);
            }
        }
        let tool = |name: &str| {
            tools
                .iter()
                .find(|listed| listed["name"] == name)
                .unwrap_or_else(|| panic!("{name} is listed"))
        };
        let stop = tool("stop_runtime");
        assert_eq!(stop["annotations"]["destructiveHint"], true);
        assert_eq!(stop["inputSchema"]["required"], json!(["runtime"]));
        let start = tool("start_runtime");
        assert_eq!(start["annotations"]["destructiveHint"], false);
        for (name, destructive) in [
            ("set_auto_stop", false),
            ("refresh", true),
            ("switch_account", true),
            ("run_code", true),
        ] {
            assert_eq!(
                tool(name)["annotations"]["destructiveHint"],
                destructive,
                "{name}: a refresh's cost-guard round can stop a runtime, a switch closes \
                 forwards, code can delete anything on its runtime"
            );
        }
        assert_eq!(
            start["inputSchema"]["properties"]["hardware"]["enum"],
            json!(["CPU", "T4", "L4", "G4", "A100", "H100", "V5E1", "V6E1"])
        );
        assert_eq!(
            tool("get_operation")["inputSchema"]["properties"]["wait"]["maximum"],
            MAX_WAIT.as_secs()
        );
        assert!(
            listed.get("resultType").is_none() && listed.get("ttlMs").is_none(),
            "a legacy answer carries nothing modern"
        );
    }

    #[test]
    fn an_argument_is_described_with_what_its_check_takes_and_what_the_app_uses_without_it() {
        let listed = TOOLS.map(|tool| tool.describe());
        let argument = |tool: &str, name: &str| {
            listed
                .iter()
                .find(|listed| listed["name"] == tool)
                .map(|listed| listed["inputSchema"]["properties"][name].clone())
                .unwrap_or_else(|| panic!("{tool} is listed"))
        };
        let described = |argument: &Value| {
            argument["description"]
                .as_str()
                .expect("described")
                .to_owned()
        };

        let port = argument("forward_port", "port");
        assert_eq!(
            port["default"], FORWARD_START_PORT,
            "where the app's dialog starts"
        );
        assert_eq!(
            described(&port),
            format!(
                "The port on the runtime: a port number from 1 to 65535 other than 8080, which \
                 Colab keeps. Left out: {FORWARD_START_PORT}."
            )
        );
        let name = described(&argument("start_runtime", "name"));
        assert!(
            name.starts_with(&format!("The session name: {}. Left out: ", ctl::NAME_RULE)),
            "{name}"
        );
        let wait = described(&argument("get_operation", "wait"));
        assert!(
            wait.contains(&format!("up to {}.", MAX_WAIT.as_secs())),
            "{wait}"
        );
        let code = described(&argument("run_code", "code"));
        assert!(
            code.contains(&format!("at most {MAX_CODE_BYTES} bytes")),
            "{code}"
        );
        assert!(
            !code.contains("Left out"),
            "a required argument is never left out"
        );
        let language = argument("run_code", "language");
        assert_eq!(language["enum"], json!(["python", "bash"]));
        assert_eq!(language["default"], "python");
        assert_eq!(
            described(&language),
            "What the code is written in: python or bash. Left out: python."
        );
        let yes = described(&argument("stop_runtime", "yes"));
        assert!(yes.ends_with("Left out: false."), "{yes}");

        for tool in &TOOLS {
            for param in tool.params.iter().filter(|param| !param.required) {
                let text = param.description();
                assert!(
                    text.contains(" Left out: "),
                    "{}.{}: {text}",
                    tool.name,
                    param.name
                );
            }
        }
    }

    #[test]
    fn a_legacy_client_agrees_on_a_version_with_initialize() {
        let (mut server, _) = server(ok());
        let answer = result(request(
            &mut server,
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "1" },
            }),
        ));
        assert_eq!(answer["protocolVersion"], "2025-06-18");
        assert_eq!(answer["capabilities"], json!({ "tools": {} }));
        assert_eq!(answer["serverInfo"]["name"], "colab-playground");
        assert_eq!(answer["serverInfo"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(
            answer["instructions"]
                .as_str()
                .is_some_and(|text| text.contains("yes"))
        );
        assert!(answer.get("resultType").is_none());
        for version in LEGACY_VERSIONS {
            let answer = result(request(
                &mut server,
                "initialize",
                json!({ "protocolVersion": version }),
            ));
            assert_eq!(answer["protocolVersion"], version);
        }
        let newer = result(request(
            &mut server,
            "initialize",
            json!({ "protocolVersion": "2099-01-01" }),
        ));
        assert_eq!(
            newer["protocolVersion"], LEGACY_VERSIONS[0],
            "the newest one the server speaks, for the client to accept or refuse"
        );
        let initialized = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        assert_eq!(server.answer_line(&initialized.to_string()), None);
        assert_eq!(result(request(&mut server, "ping", json!(null))), json!({}));
    }

    #[test]
    fn a_modern_client_is_answered_in_kind_on_every_request() {
        let (mut server, asked) = server(ok());
        let meta = modern();
        let discovered = result(request(
            &mut server,
            "server/discover",
            json!({ "_meta": meta }),
        ));
        assert_eq!(discovered["resultType"], "complete");
        let supported = discovered["supportedVersions"]
            .as_array()
            .expect("versions");
        for version in MODERN_VERSIONS.iter().chain(&LEGACY_VERSIONS) {
            assert!(supported.contains(&json!(version)), "{version}");
        }
        assert_eq!(supported[0], MODERN_VERSIONS[0], "newest first");
        assert_eq!(discovered["capabilities"], json!({ "tools": {} }));
        assert!(discovered["ttlMs"].as_u64().is_some_and(|ttl| ttl > 0));
        assert_eq!(discovered["cacheScope"], "public");
        assert!(discovered["instructions"].is_string());
        assert_eq!(
            discovered["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
            "colab-playground"
        );
        let probe = result(request(&mut server, "server/discover", json!({})));
        assert_eq!(
            probe["resultType"], "complete",
            "a probe without a version still learns the era"
        );

        let listed = result(request(&mut server, "tools/list", json!({ "_meta": meta })));
        assert_eq!(listed["resultType"], "complete");
        assert_eq!(listed["cacheScope"], "public");
        assert!(listed["ttlMs"].is_u64());
        assert_eq!(listed["tools"].as_array().map(Vec::len), Some(TOOLS.len()));
        assert!(listed["_meta"]["io.modelcontextprotocol/serverInfo"].is_object());

        let answer = result(request(
            &mut server,
            "tools/call",
            json!({ "name": "get_usage", "arguments": {}, "_meta": meta }),
        ));
        assert_eq!(answer["resultType"], "complete");
        assert_eq!(answer["structuredContent"], ok());
        assert_eq!(asked.borrow()[0].0, Command::Usage);
        let pong = result(request(&mut server, "ping", json!({ "_meta": meta })));
        assert_eq!(pong["resultType"], "complete");
    }

    #[test]
    fn a_version_the_server_does_not_speak_is_refused_with_those_it_does() {
        let (mut server, asked) = server(ok());
        let answer = request(
            &mut server,
            "tools/call",
            json!({
                "name": "start_runtime",
                "arguments": { "yes": true },
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2099-01-01",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            }),
        );
        assert_eq!(error(&answer), -32022);
        assert_eq!(answer["id"], 7);
        assert_eq!(answer["error"]["data"]["requested"], "2099-01-01");
        let supported = answer["error"]["data"]["supported"]
            .as_array()
            .expect("versions");
        assert!(supported.contains(&json!(MODERN_VERSIONS[0])));
        assert!(asked.borrow().is_empty(), "nothing was started");

        let malformed = request(
            &mut server,
            "tools/list",
            json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": MODERN_VERSIONS[0] } }),
        );
        assert_eq!(
            error(&malformed),
            -32602,
            "a modern request names its capabilities"
        );
        let not_capabilities = request(
            &mut server,
            "tools/list",
            json!({
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": MODERN_VERSIONS[0],
                    "io.modelcontextprotocol/clientCapabilities": [],
                },
            }),
        );
        assert_eq!(
            error(&not_capabilities),
            -32602,
            "capabilities are an object"
        );
        let not_text = request(
            &mut server,
            "tools/list",
            json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": 2026 } }),
        );
        assert_eq!(error(&not_text), -32602);
        let legacy = result(request(
            &mut server,
            "tools/list",
            json!({ "_meta": { "io.modelcontextprotocol/protocolVersion": LEGACY_VERSIONS[0] } }),
        ));
        assert!(
            legacy.get("resultType").is_none(),
            "answered as a legacy request"
        );
    }

    #[test]
    fn what_is_not_a_good_request_gets_a_json_rpc_error() {
        let (mut server, asked) = server(ok());
        let mut answer = |line: &str| server.answer_line(line);
        let parse = answer("{ not json").expect("an answer");
        assert_eq!(error(&parse), -32700);
        assert_eq!(parse["id"], Value::Null);
        assert_eq!(error(&answer("[]").expect("an answer")), -32600);
        assert_eq!(error(&answer("5").expect("an answer")), -32600);
        let no_method = answer(r#"{"jsonrpc":"2.0","id":4}"#).expect("an answer");
        assert_eq!(
            (error(&no_method), no_method["id"].clone()),
            (-32600, json!(4))
        );
        assert_eq!(
            answer(r#"{"jsonrpc":"2.0","id":9,"result":{}}"#),
            None,
            "a response from the client answers nothing this server asked"
        );
        let unknown =
            answer(r#"{"jsonrpc":"2.0","id":"a","method":"resources/list"}"#).expect("an answer");
        assert_eq!(
            (error(&unknown), unknown["id"].clone()),
            (-32601, json!("a"))
        );
        for (params, code) in [
            (json!({ "name": "nope" }), -32602),
            (json!({}), -32602),
            (json!({ "name": "get_status", "arguments": [1] }), -32602),
            (json!("get_status"), -32602),
        ] {
            let line =
                json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": params });
            let refused = answer(&line.to_string()).expect("an answer");
            assert_eq!(error(&refused), code, "{params}");
        }
        let unknown_tool = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": { "name": "nope" } });
        assert_eq!(
            answer(&unknown_tool.to_string()).expect("an answer")["error"]["message"],
            "Unknown tool: nope"
        );
        let get_status = json!({ "name": "get_status" });
        for (line, id) in [
            (
                json!({ "jsonrpc": "2.0", "id": true, "method": "tools/call", "params": get_status }),
                Value::Null,
            ),
            (
                json!({ "jsonrpc": "2.0", "id": null, "method": "tools/call", "params": get_status }),
                Value::Null,
            ),
            (
                json!({ "jsonrpc": "2.0", "id": 1.5, "method": "tools/call", "params": get_status }),
                Value::Null,
            ),
            (
                json!({ "jsonrpc": "1.0", "id": 5, "method": "tools/call", "params": get_status }),
                json!(5),
            ),
            (
                json!({ "id": "b", "method": "tools/call", "params": get_status }),
                json!("b"),
            ),
            // JSON-RPC's own example of an invalid request: no id, and a method that is not a
            // string, so it is not a notification either.
            (
                json!({ "jsonrpc": "2.0", "method": 1, "params": "bar" }),
                Value::Null,
            ),
        ] {
            let refused = answer(&line.to_string()).expect("an answer");
            assert_eq!((error(&refused), &refused["id"]), (-32600, &id), "{line}");
        }
        for line in [
            r#"{"jsonrpc":"2.0","id":4503599627370496.5,"method":"ping"}"#,
            r#"{"jsonrpc":"2.0","id":9007199254740993.0,"method":"ping"}"#,
        ] {
            let refused = answer(line).expect("an answer");
            assert_eq!(
                (error(&refused), &refused["id"]),
                (-32600, &Value::Null),
                "{line}: too large to tell from a fraction"
            );
        }
        let whole = answer(r#"{"jsonrpc":"2.0","id":2.0,"method":"ping"}"#).expect("an answer");
        assert_eq!(whole["result"], json!({}), "{whole}");
        assert_eq!(whole["id"], json!(2.0), "the id goes back as it came");
        let large = answer(r#"{"jsonrpc":"2.0","id":9007199254740993,"method":"ping"}"#)
            .expect("an answer");
        assert_eq!(large["id"], json!(9_007_199_254_740_993_u64), "{large}");
        assert!(asked.borrow().is_empty());
    }

    #[test]
    fn a_batch_is_answered_as_one() {
        let (mut server, _) = server(ok());
        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "ping" },
            { "jsonrpc": "2.0", "method": "notifications/initialized" },
            { "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "get_status" } },
        ]);
        let answers = server.answer_line(&batch.to_string()).expect("answers");
        let ids: Vec<&Value> = answers
            .as_array()
            .expect("a batch")
            .iter()
            .map(|answer| &answer["id"])
            .collect();
        assert_eq!(ids, [&json!(1), &json!(2)]);
        let quiet = json!([{ "jsonrpc": "2.0", "method": "notifications/initialized" }]);
        assert_eq!(server.answer_line(&quiet.to_string()), None);
    }

    #[test]
    fn each_line_is_answered_on_a_line_of_its_own_until_the_input_ends() {
        let (mut server, asked) = server(ok());
        let mut input = Vec::new();
        for line in [
            json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": { "protocolVersion": "2025-11-25" } }),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": { "name": "list_runtimes", "arguments": {} } }),
        ] {
            input.extend_from_slice(line.to_string().as_bytes());
            input.extend_from_slice(b"\n\n");
        }
        input.extend_from_slice(b"\xff\xfe\n");
        input
            .extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":\"a\xff\",\"method\":\"tools/call\",");
        input.extend_from_slice(b"\"params\":{\"name\":\"get_usage\"}}\n");
        input.extend_from_slice(br#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
        let mut output = Vec::new();
        serve(&mut server, io::Cursor::new(input), &mut output).expect("served to the end");
        let text = String::from_utf8(output).expect("UTF-8");
        assert!(text.ends_with('\n'));
        let lines: Vec<Value> = text
            .lines()
            .map(|line| serde_json::from_str(line).expect("one message per line"))
            .collect();
        assert_eq!(lines.len(), 5, "{text}");
        assert_eq!(lines[0]["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(lines[1]["id"], 2);
        assert_eq!(lines[1]["result"]["isError"], false);
        assert_eq!(error(&lines[2]), -32700, "bytes that are not UTF-8");
        assert_eq!(
            (error(&lines[3]), &lines[3]["id"]),
            (-32700, &Value::Null),
            "not UTF-8 inside an id: nothing runs under an id it was not given"
        );
        assert_eq!(lines[4]["id"], 3, "a last line without a newline");
        assert_eq!(asked.borrow().as_slice(), [(Command::Sessions, None)]);
    }

    /// Input a test hands over one line at a time. The reader asks for more only once it has
    /// dealt with what it had, and drops `asking` once the input ended.
    struct Feed {
        lines: mpsc::Receiver<Vec<u8>>,
        asking: mpsc::Sender<()>,
        line: io::Cursor<Vec<u8>>,
    }

    impl Read for Feed {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            if self.line.position() as usize == self.line.get_ref().len() {
                let _ = self.asking.send(());
                match self.lines.recv() {
                    Ok(line) => self.line = io::Cursor::new(line),
                    Err(_) => return Ok(0),
                }
            }
            self.line.read(into)
        }
    }

    #[test]
    fn a_request_cancelled_while_it_waits_its_turn_is_left_undone() {
        let line = |message: Value| format!("{message}\n").into_bytes();
        let cancel = |id: u32| {
            line(json!({
                "jsonrpc": "2.0",
                "method": "notifications/cancelled",
                "params": { "requestId": id, "reason": "the user pressed stop" },
            }))
        };
        let start = |id: u32| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": "start_runtime", "arguments": { "yes": true } },
            })
        };
        let ping = |id: u32| json!({ "jsonrpc": "2.0", "id": id, "method": "ping" });
        let (send, lines) = mpsc::channel();
        let (asking, asked_for_more) = mpsc::channel();
        send.send(line(json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "get_operation", "arguments": { "id": "1a2b3c4d-1", "wait": 30 } },
        })))
        .expect("sent");
        // Sent while the first call waits: two starts, one of them in a batch, that the client
        // cancels before their turn, a cancellation of a request nobody sent, and a ping.
        let mut meanwhile = Some((
            send,
            vec![
                line(start(2)),
                line(json!([start(4), ping(5)])),
                cancel(2),
                cancel(4),
                cancel(99),
                line(ping(3)),
            ],
        ));
        let asked = Asked::default();
        let seen = asked.clone();
        let mut server = Server {
            ask: move |command: &Command, wait| {
                seen.borrow_mut().push((command.clone(), wait));
                if let Some((send, more)) = meanwhile.take() {
                    for line in more {
                        send.send(line).expect("sent");
                    }
                    drop(send);
                    // Until the reader has read it all, cancellations included.
                    while asked_for_more.recv().is_ok() {}
                }
                ok()
            },
        };
        let feed = Feed {
            lines,
            asking,
            line: io::Cursor::new(Vec::new()),
        };
        let mut output = Vec::new();
        serve(&mut server, BufReader::new(feed), &mut output).expect("served to the end");
        let answers: Vec<Value> = String::from_utf8(output)
            .expect("UTF-8")
            .lines()
            .map(|line| serde_json::from_str(line).expect("one message per line"))
            .collect();
        let ids: Vec<Value> = answers
            .iter()
            .map(|answer| match answer {
                Value::Array(batch) => batch.iter().map(|answer| answer["id"].clone()).collect(),
                answer => answer["id"].clone(),
            })
            .collect();
        assert_eq!(ids, [json!(1), json!([5]), json!(3)], "{answers:?}");
        assert_eq!(
            asked.borrow().as_slice(),
            [(
                Command::Operation(OperationArgs {
                    id: "1a2b3c4d-1".into()
                }),
                Some(Duration::from_secs(30))
            )],
            "no start reached the app"
        );
    }

    #[test]
    fn only_the_backend_flags_are_taken() {
        assert_eq!(parse_args(&["--mock"], None, DEBUG), Ok(Some(Flavor::Mock)));
        assert_eq!(parse_args::<&str>(&[], None, DEBUG), Ok(Some(Flavor::Mock)));
        assert_eq!(
            parse_args::<&str>(&[], None, DOWNLOAD),
            Ok(Some(Flavor::Real))
        );
        assert_eq!(
            parse_args::<&str>(&[], Some("real"), DEBUG),
            Ok(Some(Flavor::Real))
        );
        assert_eq!(
            parse_args(&["--real"], Some("mock"), DEBUG),
            Ok(Some(Flavor::Real))
        );
        assert_eq!(parse_args(&["--help"], None, DOWNLOAD), Ok(None));
        assert_eq!(
            parse_args(&["--mock"], None, DOWNLOAD),
            Err(CtlError::Backend(BackendError::NoDemoData("--mock".into()))),
            "a build without demo data has no copy on it to ask"
        );
        assert_eq!(
            parse_args(&["--mock", "--real"], None, DEBUG),
            Err(CtlError::Backend(BackendError::ConflictingFlags))
        );
        assert_eq!(
            parse_args(&["status"], None, DEBUG),
            Err(CtlError::UnknownArgument("status".into())),
            "the commands are tools, not arguments"
        );
        assert_eq!(
            parse_args(&["--mock-scenario", "single"], None, DEBUG),
            Err(CtlError::UnknownArgument("--mock-scenario".into())),
            "it starts no simulation"
        );
    }

    #[test]
    fn a_tool_call_goes_to_the_owner_and_back() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let commands = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = commands.clone();
        listen(dir.path(), Flavor::Mock, move |command| {
            seen.lock().expect("not poisoned").push(command.clone());
            Response::success(Flavor::Mock, json!({ "asked": command.name() }))
        })
        .expect("listens");
        let mut server = Server {
            ask: |command: &Command, wait| ctl::ask(Some(dir.path()), Flavor::Mock, command, wait),
        };
        let status = call(&mut server, "get_status", json!({}));
        assert_eq!(status["isError"], false);
        assert_eq!(
            status["structuredContent"],
            json!({ "ok": true, "backend": "mock", "data": { "asked": "status" } })
        );
        let start = call(
            &mut server,
            "start_runtime",
            json!({ "hardware": "L4", "yes": true }),
        );
        assert_eq!(start["structuredContent"]["data"]["asked"], "start");
        assert_eq!(
            commands.lock().expect("not poisoned").as_slice(),
            [
                Command::Status,
                Command::Start(StartArgs {
                    accelerator: Some(Accelerator::L4),
                    name: None,
                    yes: true,
                }),
            ]
        );
    }

    // On demo data, which only a build with it can ask for: never the real backend's folder.
    #[cfg(feature = "mock")]
    #[test]
    fn with_no_app_a_tool_says_it_is_not_running() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut server = Server {
            ask: |command: &Command, wait| ctl::ask(Some(dir.path()), Flavor::Mock, command, wait),
        };
        let answer = call(&mut server, "list_accounts", json!({}));
        assert_eq!(answer["isError"], true);
        assert_eq!(answer["structuredContent"]["error"]["code"], "not_running");
        assert_eq!(answer["structuredContent"]["backend"], "mock");
        assert!(
            !dir.path().join("control-mock.lock").exists(),
            "the server takes no lock"
        );
    }

    #[test]
    fn arguments_left_out_or_null_are_the_same() {
        let (mut server, asked) = server(ok());
        let line = json!({ "jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": { "name": "get_usage" } });
        result(server.answer_line(&line.to_string()).expect("an answer"));
        call(&mut server, "get_usage", Value::Object(Map::new()));
        assert_eq!(asked.borrow().len(), 2);
    }
}
