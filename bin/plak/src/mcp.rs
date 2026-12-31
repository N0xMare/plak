//! `plak mcp`: eight tools for an agent, as MCP over stdio. Each line on
//! stdin is one JSON-RPC 2.0 message and each answer is one line on stdout.
//! A tool call opens its own connection and goes through the same paths as
//! the commands, so the server holds no session state, and calls run side
//! by side.
//!
//! An MCP call is one request and one response, and clients time a call out
//! after about 60 seconds, so no call waits longer than [`WAIT_CAP`]: a
//! longer turn returns `running`, and the caller polls with `plak_wait`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use plak_client::session::{Finished, Mode, Outcome, Sent, Until, View};
use plak_client::{Connection, Error, Host, routes};
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::projects::{Project, ProjectList};
use plakd_wire_types::v14::SessionRow;
use plakd_wire_types::views::transcript::RowKey;
use plakd_wire_types::wire::{self, InvalidTitleKind, SessionActivity, SessionResidency};
use serde_json::{Map, Value, json};
use tokio::io::AsyncBufReadExt as _;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;

use crate::turn::{self, NewArgs, Range};
use crate::{Exit, Failure, Target};

mod inspect;
#[cfg(test)]
mod tests;

/// The longest a call waits, counted from the call's start. The common
/// 60-second client timeout leaves 10 seconds to read and send the answer.
const WAIT_CAP: Duration = Duration::from_secs(50);
/// Margin inside [`WAIT_CAP`] so multi-session waits format their timeout
/// response before the outer call deadline fires.
const MULTI_WAIT_MARGIN: Duration = Duration::from_millis(500);
/// Cap for setup/poll when `plak_wait(sessions=..., timeout_seconds=0)` runs.
const ZERO_POLL_CAP: Duration = Duration::from_secs(10);
/// The most text or JSON payload one bounded result carries.
const MAX_BYTES: usize = 20_000;
/// The most sessions `plak_list` returns.
const MAX_SESSIONS: usize = 50;
/// The most sessions one `plak_wait` call watches together.
const MAX_WAIT_SESSIONS: usize = 10;
/// Wire limit for `SessionIntent::MailTopologyNode` message bodies.
const MAX_MAIL_BYTES: usize = 256 * 1024;
/// Longest JSON-RPC string `id` accepted on stdio.
const MAX_JSONRPC_ID_BYTES: usize = 256;
/// MCP revisions this server speaks, newest first. Every one of them has
/// the same initialize, tools/list and tools/call.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Plak runs agent turns in sessions on paired machines. \
plak_run starts a session (optionally with title or project) and sends a prompt; plak_send \
prompts an existing root session or mails a subagent (agent). Calls wait at most 50 s: a turn \
still going returns state \"running\", so poll plak_wait (one session or 1-10 sessions with \
wait_for any/all) until \"idle\" carries the outcome and text. Check outcome: incomplete turns \
can have cut text. Never resend after a timeout or error; check plak_wait or plak_list first. \
plak_read pages transcripts, plak_inspect reads agents, processes, changes and diffs, plak_stop \
interrupts, stops or archives, and plak_catalog lists defaults, machines, profiles, templates, \
accounts and projects. Errors are one line with refusal and next step. Delete, unarchive, \
rename and settings stay in the plak command line.";

const TOOLS: [&str; 8] = [
    "plak_run",
    "plak_send",
    "plak_wait",
    "plak_read",
    "plak_inspect",
    "plak_list",
    "plak_stop",
    "plak_catalog",
];

/// The tools/list result.
fn tools() -> Value {
    let session = json!({"type": "string", "description": "Session ID or a unique prefix"});
    let wait =
        |what: &str| json!({"type": "integer", "minimum": 0, "maximum": 50, "description": what});
    let tool = |name: &str, description: &str, properties: Value, required: &[&str]| {
        json!({"name": name, "description": description, "inputSchema": {"type": "object",
            "properties": properties, "required": required, "additionalProperties": false}})
    };
    json!({"tools": [
        tool("plak_run",
            "Start a session and send a prompt. Returns {session, state}; \"idle\" adds outcome \
    and text, \"running\" means poll plak_wait. Give workspace or project (not both) and \
    optional title (1-128 chars). A project's default profile wins over host default when \
    profile and template are omitted (plak_catalog).",
            json!({"prompt": {"type": "string"},
                "machine": {"type": "string", "description": "Paired machine"},
                "workspace": {"type": "string", "description": "Absolute path on the machine"},
                "project": {"type": "string", "description": "Project ID or unique name instead of workspace (plak_catalog)"},
                "title": {"type": "string", "minLength": 1, "maxLength": 128, "description": "Session title"},
                "profile": {"type": "string"},
                "template": {"type": "string", "description": "Root template instead of a profile"},
                "model": {"type": "string", "description": "ACCOUNT=MODEL for the template"},
                "accounts": {"description": "The account for each provider kind, as \
    [\"KIND=ACCOUNT\"] or {\"KIND\": \"ACCOUNT\"} (plak_catalog lists accounts)",
                    "anyOf": [{"type": "array", "items": {"type": "string"}},
                        {"type": "object", "additionalProperties": {"type": "string"}}]},
                "images": {"type": "array", "items": {"type": "string"},
                    "description": "Absolute paths of PNG, JPEG, GIF or WebP files"},
                "wait_seconds": wait("Integer 0-50 (default 50); 0 returns once the turn starts")}),
            &["prompt"]),
        tool("plak_send",
            "Prompt a root session or mail a subagent. Without agent: mode \"prompt\" (default) \
    needs idle, \"queue\" runs after, \"steer\" redirects; returns like plak_run. With agent \
    (subagent ID only; omit mode): steers a running subagent or starts a new turn when finished, \
    returning {session, agent, state: \"mailed\"}.",
            json!({"session": session, "prompt": {"type": "string"},
                "mode": {"type": "string", "enum": ["prompt", "queue", "steer"],
                    "description": "Root prompts only (omit when agent is set)"},
                "agent": {"type": "string", "description": "Subagent ID from plak_inspect (not root)"},
                "wait_seconds": wait("Integer 0-50 (default 50); 0 returns once admitted")}),
            &["session", "prompt"]),
        tool("plak_wait",
            "Wait for one session (session) or 1-10 sessions (sessions, wait_for \"any\" default \
    or \"all\") to go idle. Single returns {session, state, outcome?, text?, waiting?}; multi \
    returns {settled, running, timed_out, errors?, waiting?} within 20 KB.",
            json!({"session": session,
                "sessions": {"type": "array", "items": {"type": "string"},
                    "minItems": 1, "maxItems": MAX_WAIT_SESSIONS,
                    "description": "1-10 session IDs or unique prefixes"},
                "wait_for": {"type": "string", "enum": ["any", "all"],
                    "description": "With sessions: \"any\" (default) or \"all\""},
                "timeout_seconds": wait("Integer 0-50 (default 50)")}),
            &[]),
        tool("plak_read",
            "Read a transcript, one line per row; a tool call is one line unless detail is \
    \"full\". Without since, the last turn; since \"start\" or an earlier result's next pages \
    forward. agent picks a subagent. At most 20 KB.",
            json!({"session": session,
                "since": {"type": "string", "description": "\"start\" or a next key"},
                "agent": {"type": "string", "description": "Subagent ID"},
                "detail": {"type": "string", "enum": ["summary", "full"]}}),
            &["session"]),
        tool("plak_inspect",
            "Inspect a session's agent tree, background processes and workspace changes, or fetch \
    one changed file's unified diff via diff_path. Read-only; at most 20 KB.",
            json!({"session": session,
                "include": {"type": "array",
                    "items": {"type": "string", "enum": ["agents", "processes", "changes"]},
                    "description": "Sections to include (default: agents, processes, changes)"},
                "diff_path": {"type": "string",
                    "description": "Relative path from changes to fetch a unified diff for"}}),
            &["session"]),
        tool("plak_list",
            "List sessions, most recent first, with activity, machine, workspace, title and \
    directory live_work counts. active_only checks directory activity and live children (use \
    plak_inspect for live background processes).",
            json!({"include_archived": {"type": "boolean"},
                "machine": {"type": "string", "description": "Filter by machine name"},
                "active_only": {"type": "boolean", "description": "Only non-idle directory activity or live children"}}),
            &[]),
        tool("plak_stop",
            "Interrupt a turn (\"interrupt\", default), stop the session with its processes and \
    subagents (\"stop\"), or archive an idle session (\"archive\", after best-effort prechecks \
    for turns, children, waiting prompts and processes). Returns {session, state}.",
            json!({"session": session,
                "mode": {"type": "string", "enum": ["interrupt", "stop", "archive"]}}),
            &["session"]),
        tool("plak_catalog",
            "What plak_run can use: the host's defaults, machines with presence and workspace \
    roots, profiles, templates, account readiness and projects.",
            json!({}),
            &[]),
    ]})
}

/// Serves until stdin ends, then answers the calls still running.
pub async fn serve(host: Option<String>) -> Result<Exit, Failure> {
    tokio::task::LocalSet::new()
        .run_until(async move {
            let mut input = tokio::io::BufReader::new(tokio::io::stdin());
            let mut line = Vec::new();
            let mut calls: Vec<JoinHandle<()>> = Vec::new();
            loop {
                line.clear();
                let read = input
                    .read_until(b'\n', &mut line)
                    .await
                    .map_err(|error| Failure::new(Exit::TurnError, format!("stdin: {error}")))?;
                if read == 0 {
                    break;
                }
                if !line.iter().all(u8::is_ascii_whitespace) {
                    calls.retain(|call| !call.is_finished());
                    calls.extend(handle(host.as_ref(), &line));
                }
            }
            for call in calls {
                let _ = call.await;
            }
            Ok(Exit::Completed)
        })
        .await
}

/// Parsed JSON-RPC 2.0 request envelope validated before dispatch.
#[derive(Debug, PartialEq)]
enum ParsedEnvelope {
    /// Valid notification (no `id`): produces no reply.
    Notification,
    /// Valid request ready for method dispatch.
    Request {
        id: Value,
        method: String,
        params: Map<String, Value>,
    },
    /// Invalid frame or parameter envelope to answer immediately.
    Error {
        id: Value,
        code: i32,
        message: String,
    },
}

fn valid_id(id: &Value) -> bool {
    match id {
        Value::String(text) => text.len() <= MAX_JSONRPC_ID_BYTES,
        Value::Number(number) => number.is_i64() || number.is_u64(),
        _ => false,
    }
}

/// Validates a raw JSON-RPC 2.0 line strictly before dispatching it.
fn parse_envelope(line: &[u8]) -> ParsedEnvelope {
    let message = match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(message)) => message,
        Ok(_) => {
            return ParsedEnvelope::Error {
                id: Value::Null,
                code: -32600,
                message: "expected one JSON-RPC object".into(),
            };
        }
        Err(error) => {
            return ParsedEnvelope::Error {
                id: Value::Null,
                code: -32700,
                message: format!("parse error: {error}"),
            };
        }
    };
    let id = match message.get("id") {
        None => None,
        Some(raw) if valid_id(raw) => Some(raw.clone()),
        Some(_) => {
            return ParsedEnvelope::Error {
                id: Value::Null,
                code: -32600,
                message: format!(
                    "id must be an integer or a string of at most {MAX_JSONRPC_ID_BYTES} bytes"
                ),
            };
        }
    };
    if message.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return ParsedEnvelope::Error {
            id: id.unwrap_or(Value::Null),
            code: -32600,
            message: "expected jsonrpc \"2.0\"".into(),
        };
    }
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return ParsedEnvelope::Error {
            id: id.unwrap_or(Value::Null),
            code: -32600,
            message: "method must be a string".into(),
        };
    };
    let Some(id) = id else {
        return ParsedEnvelope::Notification;
    };
    let params = match message.get("params") {
        None => Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => {
            return ParsedEnvelope::Error {
                id,
                code: -32602,
                message: "params must be an object".into(),
            };
        }
    };
    ParsedEnvelope::Request {
        id,
        method: method.to_owned(),
        params,
    }
}

/// Answers one message, or starts the tool call it asks for.
fn handle(host: Option<&String>, line: &[u8]) -> Option<JoinHandle<()>> {
    let (id, method, params) = match parse_envelope(line) {
        ParsedEnvelope::Notification => return None,
        ParsedEnvelope::Error { id, code, message } => {
            reply_error(&id, code, &message);
            return None;
        }
        ParsedEnvelope::Request { id, method, params } => (id, method, params),
    };
    match method.as_str() {
        "initialize" => {
            let asked = match params.get("protocolVersion") {
                None => None,
                Some(Value::String(version)) => Some(version.as_str()),
                Some(_) => {
                    reply_error(&id, -32602, "protocolVersion must be a string");
                    return None;
                }
            };
            let version = PROTOCOLS
                .into_iter()
                .find(|version| Some(*version) == asked)
                .unwrap_or(PROTOCOLS[1]);
            reply(
                &id,
                &json!({"protocolVersion": version, "capabilities": {"tools": {}},
                    "serverInfo": {"name": "plak", "version": crate::BINARY_ID.trim_start_matches("plak/")},
                    "instructions": INSTRUCTIONS}),
            );
        }
        "ping" => reply(&id, &json!({})),
        "tools/list" => reply(&id, &tools()),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                reply_error(&id, -32602, "tool name must be a string");
                return None;
            };
            if !TOOLS.contains(&name) {
                reply_error(&id, -32602, &format!("unknown tool {name}"));
                return None;
            }
            let arguments = match params.get("arguments") {
                None => Map::new(),
                Some(Value::Object(arguments)) => arguments.clone(),
                Some(_) => {
                    reply_error(&id, -32602, "arguments must be an object");
                    return None;
                }
            };
            let name = name.to_owned();
            let host = host.cloned();
            return Some(tokio::task::spawn_local(async move {
                reply(&id, &call(host.as_deref(), &name, &arguments).await);
            }));
        }
        _ => reply_error(&id, -32601, &format!("method not found: {method}")),
    }
    None
}

fn send(message: &Value) {
    // Compact JSON escapes every newline, so a message is one line.
    let mut stdout = std::io::stdout().lock();
    let _ = writeln!(stdout, "{message}");
    let _ = stdout.flush();
}

fn reply(id: &Value, result: &Value) {
    send(&json!({"jsonrpc": "2.0", "id": id, "result": result}));
}

fn reply_error(id: &Value, code: i32, message: &str) {
    send(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}));
}

/// Runs a tool: compact JSON on success, one line with `isError` on failure.
async fn call(host: Option<&str>, name: &str, arguments: &Map<String, Value>) -> Value {
    let started = Instant::now();
    let args = Arguments(arguments);
    let mut phase = match arguments.get("session").and_then(Value::as_str) {
        Some(id) if name == "plak_send" => format!("session {id}: prompt not submitted"),
        Some(id) => format!("session {id}: setup"),
        None => String::from("setup"),
    };
    let dispatch = async {
        match name {
            "plak_run" => run(host, &args, started, &mut phase).await,
            "plak_send" => send_prompt(host, &args, started, &mut phase).await,
            "plak_wait" => wait(host, &args, started, &mut phase).await,
            "plak_read" => read(host, &args, &mut phase).await,
            "plak_inspect" => inspect::inspect(host, &args, &mut phase).await,
            "plak_list" => list(host, &args).await,
            "plak_stop" => stop(host, &args, &mut phase).await,
            _ => catalog(host, &args).await,
        }
    };
    let result = tokio::time::timeout_at(started + WAIT_CAP, dispatch)
        .await
        .unwrap_or_else(|_| {
            Err(Failure::new(
                Exit::Timeout,
                format!("{name} timed out after 50 seconds: {phase}"),
            ))
        });
    match result {
        Ok(value) => json!({"content": [{"type": "text", "text": value.to_string()}]}),
        Err(failure) => {
            json!({"content": [{"type": "text", "text": error_line(&failure)}], "isError": true})
        }
    }
}

/// A failure as one line: what failed, the refusal's name, what to try.
fn error_line(failure: &Failure) -> String {
    let mut line = failure.message.clone();
    if let Some(refusal) = &failure.refusal
        && !line.contains(refusal.as_str())
    {
        let _ = write!(line, " (refusal {refusal})");
    }
    if let Some(hint) = &failure.hint {
        let _ = write!(line, "; try: {}", tool_hint(hint));
    }
    line.replace('\n', " ")
}

/// The tool for a command line hint. A hint with no tool, such as
/// `plak status`, stays a command for a shell.
fn tool_hint(hint: &str) -> String {
    let word = |prefix: &str| hint.starts_with(prefix);
    if word("plak wait") {
        "plak_wait"
    } else if word("plak log") {
        "plak_read"
    } else if word("plak ls") {
        "plak_list"
    } else if word("plak agents") {
        "plak_inspect"
    } else if word("plak machines") || word("plak profiles") {
        "plak_catalog"
    } else if word("plak interrupt") {
        "plak_stop, or plak_wait"
    } else if word("plak send") {
        "plak_send with mode queue or steer, or plak_wait"
    } else if word("plak run --account") {
        "give accounts as KIND=ACCOUNT (see plak_catalog)"
    } else if word("plak run PROMPT") {
        "plak_run"
    } else if word("--machine") {
        "give machine (see plak_catalog), or set a default with plak host add"
    } else if word("--workspace") {
        "give workspace or project (see plak_catalog), or set a default with plak host add"
    } else if word("the same command") {
        "the same call again in a moment"
    } else {
        return hint.to_owned();
    }
    .to_owned()
}

/// A tool's arguments, checked against what it takes.
struct Arguments<'a>(&'a Map<String, Value>);

impl Arguments<'_> {
    fn check(&self, known: &[&str]) -> Result<(), Failure> {
        match self.0.keys().find(|key| !known.contains(&key.as_str())) {
            Some(key) => Err(Failure::usage(format!(
                "unknown argument {key}; this tool takes {}",
                known.join(", ")
            ))),
            None => Ok(()),
        }
    }

    fn text(&self, key: &str) -> Result<Option<String>, Failure> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.clone())),
            Some(_) => Err(Failure::usage(format!("{key} must be a string"))),
        }
    }

    fn non_blank(&self, key: &str) -> Result<Option<String>, Failure> {
        match self.text(key)? {
            None => Ok(None),
            Some(text) if text.trim().is_empty() => {
                Err(Failure::usage(format!("{key} cannot be empty")))
            }
            Some(text) => Ok(Some(text)),
        }
    }

    fn required(&self, key: &str) -> Result<String, Failure> {
        self.text(key)?
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| Failure::usage(format!("{key} is required")))
    }

    /// One of `choices`; none is the first.
    fn choice<'c>(&self, key: &str, choices: &[&'c str]) -> Result<&'c str, Failure> {
        let Some(text) = self.text(key)? else {
            return Ok(choices[0]);
        };
        choices
            .iter()
            .find(|choice| **choice == text)
            .copied()
            .ok_or_else(|| Failure::usage(format!("{key} must be {}", choices.join(" or "))))
    }

    /// Strict integer seconds in `0..=50`, defaulting to `50`.
    fn seconds(&self, key: &str) -> Result<Duration, Failure> {
        let cap = WAIT_CAP.as_secs();
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(WAIT_CAP),
            Some(value) => value
                .as_u64()
                .filter(|&seconds| seconds <= cap)
                .map(Duration::from_secs)
                .ok_or_else(|| Failure::usage(format!("{key} must be an integer from 0 to {cap}"))),
        }
    }

    fn flag(&self, key: &str) -> Result<bool, Failure> {
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(flag)) => Ok(*flag),
            Some(_) => Err(Failure::usage(format!("{key} must be true or false"))),
        }
    }

    /// `KIND=ACCOUNT` choices, as `plak run --account` takes them, from a
    /// list of those strings or an object of kind to account.
    fn accounts(&self, key: &str) -> Result<Vec<String>, Failure> {
        let bad = || {
            Failure::usage(format!(
                "{key} must be a list of KIND=ACCOUNT or an object of kind to account"
            ))
        };
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| item.as_str().map(str::to_owned).ok_or_else(bad))
                .collect(),
            Some(Value::Object(choices)) => choices
                .iter()
                .map(|(kind, account)| {
                    account
                        .as_str()
                        .map(|account| format!("{kind}={account}"))
                        .ok_or_else(bad)
                })
                .collect(),
            Some(_) => Err(bad()),
        }
    }

    fn paths(&self, key: &str) -> Result<Vec<PathBuf>, Failure> {
        let bad = || Failure::usage(format!("{key} must be a list of absolute paths"));
        match self.0.get(key) {
            None | Some(Value::Null) => Ok(Vec::new()),
            Some(Value::Array(items)) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map(PathBuf::from)
                        .filter(|path| path.is_absolute())
                        .ok_or_else(bad)
                })
                .collect(),
            Some(_) => Err(bad()),
        }
    }

    /// `1..=MAX_WAIT_SESSIONS` distinct non-empty session IDs or prefixes.
    fn sessions(&self, key: &str) -> Result<Option<Vec<String>>, Failure> {
        let Some(value) = self.0.get(key) else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let Value::Array(items) = value else {
            return Err(Failure::usage(format!(
                "{key} must be a list of 1 to {MAX_WAIT_SESSIONS} session IDs"
            )));
        };
        if items.is_empty() || items.len() > MAX_WAIT_SESSIONS {
            return Err(Failure::usage(format!(
                "{key} must have 1 to {MAX_WAIT_SESSIONS} session IDs"
            )));
        }
        let mut seen = HashSet::with_capacity(items.len());
        let mut ids = Vec::with_capacity(items.len());
        for item in items {
            let Some(id) = item.as_str().filter(|id| !id.trim().is_empty()) else {
                return Err(Failure::usage(format!(
                    "{key} must be a list of non-empty session IDs"
                )));
            };
            if !seen.insert(id.to_owned()) {
                return Err(Failure::usage(format!("duplicate session {id}")));
            }
            ids.push(id.to_owned());
        }
        Ok(Some(ids))
    }
}

/// Validates a session title against the host's rules before creating anything.
fn check_title(title: Option<String>) -> Result<Option<String>, Failure> {
    let Some(title) = title else {
        return Ok(None);
    };
    wire::validate_title(&title).map_err(|kind| match kind {
        InvalidTitleKind::Empty => Failure::usage("title cannot be empty"),
        InvalidTitleKind::TooLong => {
            Failure::usage("title must be at most 128 characters and 512 bytes")
        }
        InvalidTitleKind::ControlCharacter => {
            Failure::usage("title cannot contain control characters")
        }
    })?;
    Ok(Some(title))
}

/// Matches a project by exact ID, unique name (exact then case-insensitive),
/// or unique ID prefix.
fn match_project<'a>(projects: &'a [Project], query: &str) -> Result<&'a Project, Failure> {
    if let Some(exact) = projects.iter().find(|project| project.id == query) {
        return Ok(exact);
    }
    let exact_name: Vec<&Project> = projects
        .iter()
        .filter(|project| project.name == query)
        .collect();
    if exact_name.len() == 1 {
        return Ok(exact_name[0]);
    }
    if exact_name.len() > 1 {
        return Err(Failure::usage(format!(
            "{} projects are named {query}; give the project ID",
            exact_name.len()
        ))
        .hint("plak_catalog"));
    }
    let folded: Vec<&Project> = projects
        .iter()
        .filter(|project| project.name.eq_ignore_ascii_case(query))
        .collect();
    if folded.len() == 1 {
        return Ok(folded[0]);
    }
    if folded.len() > 1 {
        return Err(Failure::usage(format!(
            "{} projects match {query}; give the project ID",
            folded.len()
        ))
        .hint("plak_catalog"));
    }
    let prefix: Vec<&Project> = projects
        .iter()
        .filter(|project| project.id.starts_with(query))
        .collect();
    match prefix.as_slice() {
        [project] => Ok(project),
        [] => Err(Failure::usage(format!("no project matches {query}")).hint("plak_catalog")),
        many => Err(Failure::usage(format!(
            "{} projects match {query}; give more of the ID",
            many.len()
        ))
        .hint("plak_catalog")),
    }
}

/// Resolves one session ID, unique prefix, or `@last` from a single directory snapshot.
fn resolve_from_rows(rows: &[SessionRow], query: &str) -> Result<SessionRow, Failure> {
    if query == "@last" {
        return rows
            .iter()
            .filter(|row| !row.archived)
            .max_by_key(|row| (row.updated_at, row.created_at))
            .cloned()
            .ok_or_else(|| Failure::usage("there is no session").hint("plak_run"));
    }
    if let Some(exact) = rows.iter().find(|row| row.session == query) {
        return Ok(exact.clone());
    }
    let matches: Vec<&SessionRow> = rows
        .iter()
        .filter(|row| row.session.starts_with(query))
        .collect();
    match matches.as_slice() {
        [row] => Ok((*row).clone()),
        [] => Err(Failure::usage(format!("no session matches {query}")).hint("plak_list")),
        many => Err(Failure::usage(format!(
            "{} sessions match {query}; give more of the ID",
            many.len()
        ))
        .hint("plak_list")),
    }
}

/// Reads stored projects from `GET /api/projects`. Hosts without projects
/// return `404`/`405`/`501`, which `optional` treats as an empty list.
async fn fetch_projects(host: &Host, optional: bool) -> Result<Vec<Project>, Failure> {
    match routes::get(host, "/api/projects").await {
        Ok(value) => serde_json::from_value::<ProjectList>(value)
            .map(|list| list.projects)
            .map_err(|error| {
                Failure::new(Exit::Connect, format!("read the projects: {error}"))
                    .hint("plak status")
            }),
        Err(Error::Http {
            status: 404 | 405 | 501,
            ..
        }) if optional => Ok(Vec::new()),
        Err(error) => Err(Failure::from_error("read the projects", &error).hint("plak_catalog")),
    }
}

/// Connects and finds the session `args` names.
async fn session(
    host: Option<&str>,
    args: &Arguments<'_>,
) -> Result<(Connection, SessionRow), Failure> {
    let target = Target {
        session: Some(args.required("session")?),
        last: false,
    };
    crate::session(host, &target).await
}

/// `running` while the session works, or will start a prompt.
fn state(view: &View) -> &'static str {
    if view.idle() { "idle" } else { "running" }
}

/// Names the session and its state in a failure that does not.
fn located(mut failure: Failure, session: &str, view: Option<&View>) -> Failure {
    if !failure.message.contains(session) {
        let _ = write!(failure.message, "; session {session}");
        if let Some(view) = view {
            let _ = write!(failure.message, " {}", state(view));
        }
    }
    failure
}

async fn run(
    host: Option<&str>,
    args: &Arguments<'_>,
    started: Instant,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&[
        "prompt",
        "machine",
        "workspace",
        "project",
        "title",
        "profile",
        "template",
        "model",
        "accounts",
        "images",
        "wait_seconds",
    ])?;
    let prompt = args.required("prompt")?;
    let workspace = args.text("workspace")?;
    let project = args.non_blank("project")?;
    if workspace.is_some() && project.is_some() {
        return Err(Failure::usage("give workspace or project, not both"));
    }
    let title = check_title(args.text("title")?)?;
    let new = NewArgs {
        machine: args.text("machine")?,
        workspace,
        profile: args.text("profile")?,
        template: args.text("template")?,
        model: args.text("model")?,
        account: args.accounts("accounts")?,
        title,
        request_id: None,
    };
    if new.profile.is_some() && new.template.is_some() {
        return Err(Failure::usage("give profile or template, not both"));
    }
    if new.model.is_some() && new.template.is_none() {
        return Err(Failure::usage("model needs template"));
    }
    let paths = args.paths("images")?;
    let images = tokio::task::spawn_blocking(move || turn::images(&paths))
        .await
        .map_err(|_| Failure::usage("image read failed"))??;
    let wait = args.seconds("wait_seconds")?;
    let host = crate::host(host)?;
    let resolved_project = match project.as_deref() {
        Some(query) => {
            let projects = fetch_projects(&host, false).await?;
            let found = match_project(&projects, query)?;
            Some((found.id.clone(), found.profile.is_some()))
        }
        None => None,
    };
    let mut connection = crate::connect(&host).await?;
    *phase = "session creation outcome unknown; check plak_list before retrying".into();
    let created = match resolved_project {
        Some((project_id, has_profile)) => {
            turn::create_project(&mut connection, &new, project_id, has_profile).await?
        }
        None => turn::create(&mut connection, &new).await?,
    };
    let session = created.session;
    *phase = format!("session {session}: prompt not submitted");
    let mut view = crate::attach(&mut connection, &created.node)
        .await
        .map_err(|failure| located(failure, &session, None))?;
    *phase = format!("session {session}: submission outcome unknown; do not resend; use plak_read");
    let sent = turn::submit(
        &mut connection,
        &mut view,
        &session,
        Mode::Prompt,
        prompt,
        images,
    )
    .await
    .map_err(|failure| located(failure, &session, None))?;
    *phase = format!("session {session}: prompt delivered; do not resend; use plak_wait");
    follow(&mut connection, &mut view, &session, sent, wait, started).await
}

async fn send_prompt(
    host: Option<&str>,
    args: &Arguments<'_>,
    started: Instant,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "prompt", "mode", "agent", "wait_seconds"])?;
    let prompt = args.required("prompt")?;
    let mode_given = args.text("mode")?;
    let mode = match args.choice("mode", &["prompt", "queue", "steer"])? {
        "queue" => Mode::FollowUp,
        "steer" => Mode::Steer,
        _ => Mode::Prompt,
    };
    let agent = args.non_blank("agent")?;
    let wait = args.seconds("wait_seconds")?;
    if let Some(agent) = agent {
        if mode_given.is_some() {
            return Err(Failure::usage(
                "mode cannot be combined with agent; subagent mail always steers a running \
                 subagent or starts a new turn when finished",
            ));
        }
        if agent == "root" {
            return Err(Failure::usage(
                "agent must name a subagent, not root; omit agent for root prompt, queue or steer",
            ));
        }
        if prompt.len() > MAX_MAIL_BYTES {
            return Err(Failure::usage(format!(
                "prompt is over {MAX_MAIL_BYTES} bytes for agent mail"
            )));
        }
        let (mut connection, row) = session(host, args).await?;
        if agent == row.node.tree_id || agent == row.node.agent_id || agent == row.session {
            return Err(Failure::usage(
                "agent must name a subagent, not the root; omit agent for root prompt, queue or steer",
            ));
        }
        *phase = format!("session {}: mail to agent {agent} not sent", row.session);
        let view = crate::attach(&mut connection, &row.node).await?;
        *phase = format!(
            "session {}: mail to agent {agent} outcome unknown; do not resend; use plak_inspect",
            row.session
        );
        // The host delivers all child mail identically (steer if running, else
        // start a new turn); `urgent: true` matches `plak-ui-core`.
        let intent = SessionIntent::MailTopologyNode {
            agent_id: agent.clone(),
            message: prompt,
            urgent: true,
        };
        connection.control(&view, intent).await.map_err(|error| {
            let mut failure = Failure::after_send(&format!("mail agent {agent}"), &error);
            if matches!(
                failure.refusal.as_deref(),
                Some("unknown_node" | "out_of_reach")
            ) {
                failure.hint = Some("plak_inspect".to_owned());
            } else if failure.exit == Exit::Unknown {
                if !failure.message.contains("do not resend") {
                    failure.message.push_str("; do not resend");
                }
                failure.hint = Some("plak_inspect".to_owned());
            }
            located(failure, &row.session, Some(&view))
        })?;
        return Ok(json!({"session": row.session, "agent": agent, "state": "mailed"}));
    }
    let (mut connection, row) = session(host, args).await?;
    *phase = format!("session {}: prompt not submitted", row.session);
    let mut view = crate::attach(&mut connection, &row.node).await?;
    turn::refuse_busy(&view, mode, &row.session)?;
    *phase = format!(
        "session {}: submission outcome unknown; do not resend; use plak_read",
        row.session
    );
    let sent = turn::submit(
        &mut connection,
        &mut view,
        &row.session,
        mode,
        prompt,
        Vec::new(),
    )
    .await
    .map_err(|failure| located(failure, &row.session, Some(&view)))?;
    *phase = format!(
        "session {}: prompt delivered; do not resend; use plak_wait",
        row.session
    );
    follow(
        &mut connection,
        &mut view,
        &row.session,
        sent,
        wait,
        started,
    )
    .await
}

/// Waits for a sent prompt: until its turn ends within `wait`, or, for a
/// wait of zero, until it is admitted.
async fn follow(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    sent: Sent,
    wait: Duration,
    started: Instant,
) -> Result<Value, Failure> {
    let (until, deadline) = if wait.is_zero() {
        (Until::Admitted, started + WAIT_CAP)
    } else {
        (Until::Ended, started + wait)
    };
    let finished = turn::await_turn(
        connection,
        view,
        session,
        Some((sent, until)),
        Some(deadline),
        &mut |_| {},
    )
    .await
    .map_err(|failure| located(failure, session, None))?;
    Ok(report(connection, view, session, finished).await?.value)
}

async fn wait(
    host: Option<&str>,
    args: &Arguments<'_>,
    started: Instant,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "sessions", "wait_for", "timeout_seconds"])?;
    let single = args.text("session")?;
    let multi = args.sessions("sessions")?;
    let wait_for_given = args.text("wait_for")?;
    let wait_all = args.choice("wait_for", &["any", "all"])? == "all";
    let timeout = args.seconds("timeout_seconds")?;

    match (single, multi) {
        (Some(_), Some(_)) => Err(Failure::usage("give session or sessions, not both")),
        (None, None) => Err(Failure::usage("give session or sessions")),
        (Some(single), None) => {
            if single.trim().is_empty() {
                return Err(Failure::usage("session is required"));
            }
            if wait_for_given.is_some() {
                return Err(Failure::usage("wait_for is only used with sessions"));
            }
            let target = Target {
                session: Some(single),
                last: false,
            };
            let (mut connection, row) = crate::session(host, &target).await?;
            *phase = format!("waiting for session {}", row.session);
            Ok(wait_one(&mut connection, &row, started + timeout)
                .await?
                .value)
        }
        (None, Some(requested)) => {
            multi_wait(host, requested, wait_all, timeout, started, phase).await
        }
    }
}

/// One reported session turn together with the true pre-truncation byte length
/// of `text`, so multi-session budgeting never reports the capped length as the
/// original total.
struct Reported {
    value: Value,
    full_text_bytes: Option<usize>,
}

async fn wait_one(
    connection: &mut Connection,
    row: &SessionRow,
    deadline: Instant,
) -> Result<Reported, Failure> {
    let mut view = crate::attach(connection, &row.node).await?;
    if view.idle() {
        let finished = connection
            .last_turn(&mut view)
            .await
            .map_err(|error| Failure::from_error("read older history", &error))?;
        if finished.start.is_none() {
            return Ok(Reported {
                value: json!({"session": row.session, "state": "idle"}),
                full_text_bytes: None,
            });
        }
        return report(connection, &mut view, &row.session, finished).await;
    }
    let finished = turn::await_turn(
        connection,
        &mut view,
        &row.session,
        None,
        Some(deadline),
        &mut |_| {},
    )
    .await?;
    report(connection, &mut view, &row.session, finished).await
}

enum WatchOutcome {
    Settled(Reported),
    Running { waiting: Option<String> },
    Error(Failure),
}

async fn watch_session(
    host: Host,
    existing: Option<Connection>,
    row: SessionRow,
    deadline: Instant,
    outer_deadline: Instant,
) -> WatchOutcome {
    let run = async {
        let mut connection = match existing {
            Some(connection) => connection,
            None => crate::connect(&host).await?,
        };
        wait_one(&mut connection, &row, deadline).await
    };
    let result = tokio::time::timeout_at(outer_deadline, run)
        .await
        .unwrap_or_else(|_| {
            Ok(Reported {
                value: json!({"session": row.session, "state": "running"}),
                full_text_bytes: None,
            })
        });
    match result {
        Ok(reported) if reported.value["state"] == "running" => WatchOutcome::Running {
            waiting: reported.value["waiting"].as_str().map(str::to_owned),
        },
        Ok(reported) => WatchOutcome::Settled(reported),
        Err(failure) => WatchOutcome::Error(failure),
    }
}

async fn multi_wait(
    host: Option<&str>,
    requested: Vec<String>,
    wait_all: bool,
    timeout: Duration,
    started: Instant,
    phase: &mut String,
) -> Result<Value, Failure> {
    let effective_timeout = timeout.min(WAIT_CAP.saturating_sub(MULTI_WAIT_MARGIN));
    let deadline = started + effective_timeout;
    let outer_deadline = if timeout.is_zero() {
        (started + ZERO_POLL_CAP).min(started + WAIT_CAP.saturating_sub(MULTI_WAIT_MARGIN))
    } else {
        (deadline + Duration::from_millis(250))
            .min(started + WAIT_CAP.saturating_sub(Duration::from_millis(100)))
    };

    let host = crate::host(host)?;
    let (connection, directory) = tokio::time::timeout_at(outer_deadline, async {
        let mut connection = crate::connect(&host).await?;
        let directory = connection
            .sessions(true)
            .await
            .map_err(|error| Failure::from_error("list sessions", &error))?;
        Ok::<_, Failure>((connection, directory))
    })
    .await
    .map_err(|_| {
        Failure::new(
            Exit::Timeout,
            "plak_wait timed out listing sessions before watching".to_owned(),
        )
    })??;

    let mut rows = Vec::with_capacity(requested.len());
    let mut canonical = HashSet::with_capacity(requested.len());
    for id in requested {
        let row = resolve_from_rows(&directory, &id)?;
        if !canonical.insert(row.session.clone()) {
            return Err(Failure::usage(format!("duplicate session {}", row.session)));
        }
        rows.push(row);
    }
    *phase = format!("waiting for {} sessions", rows.len());

    let count = rows.len();
    let mut reused = Some(connection);
    // JoinSet aborts every remaining watcher automatically on drop/cancel.
    let mut tasks = JoinSet::new();
    for (index, row) in rows.iter().cloned().enumerate() {
        let host = host.clone();
        let existing = reused.take();
        tasks.spawn_local(async move {
            (
                index,
                watch_session(host, existing, row, deadline, outer_deadline).await,
            )
        });
    }

    let mut outcomes: Vec<Option<WatchOutcome>> = (0..count).map(|_| None).collect();
    let mut settled_any = false;
    while let Some(joined) = tasks.join_next().await {
        if let Ok((index, outcome)) = joined {
            settled_any |= matches!(outcome, WatchOutcome::Settled(_));
            outcomes[index] = Some(outcome);
            if !wait_all && settled_any {
                while let Some(ready) = tasks.try_join_next() {
                    if let Ok((index, outcome)) = ready {
                        outcomes[index] = Some(outcome);
                    }
                }
                tasks.abort_all();
                break;
            }
        }
    }

    let mut settled = Vec::new();
    let mut running = Vec::new();
    let mut errors = Vec::new();
    let mut waiting = Map::new();
    for (row, outcome) in rows.into_iter().zip(outcomes) {
        match outcome {
            Some(WatchOutcome::Settled(reported)) => settled.push(reported),
            Some(WatchOutcome::Error(failure)) => errors.push(json!({
                "session": row.session,
                "error": error_line(&failure),
            })),
            Some(WatchOutcome::Running { waiting: reason }) => {
                if let Some(reason) = reason {
                    waiting.insert(row.session.clone(), reason.into());
                }
                running.push(row.session);
            }
            None => running.push(row.session),
        }
    }
    let timed_out = if wait_all {
        !running.is_empty()
    } else {
        settled.is_empty() && !running.is_empty()
    };
    Ok(bound_multi_wait(
        settled, &running, errors, waiting, timed_out,
    ))
}

fn text_cut_note(shown: usize, total: usize, session: &str) -> String {
    format!("the first {shown} of {total} bytes; plak log {session} prints it whole")
}

/// Keeps a multi-session `plak_wait` response strictly within [`MAX_BYTES`],
/// water-filling settled `text` budgets fairly and preserving session IDs and
/// status fields even when errors or waiting notices are large.
fn bound_multi_wait(
    mut settled: Vec<Reported>,
    running: &[String],
    mut errors: Vec<Value>,
    mut waiting: Map<String, Value>,
    timed_out: bool,
) -> Value {
    let build = |settled: &[Reported], errors: &[Value], waiting: &Map<String, Value>| {
        let items: Vec<Value> = settled.iter().map(|item| item.value.clone()).collect();
        let mut object = json!({
            "settled": items,
            "running": running,
            "timed_out": timed_out,
        });
        if !errors.is_empty() {
            object["errors"] = Value::Array(errors.to_vec());
        }
        if !waiting.is_empty() {
            object["waiting"] = Value::Object(waiting.clone());
        }
        object
    };

    let initial = build(&settled, &errors, &waiting);
    if initial.to_string().len() <= MAX_BYTES {
        return initial;
    }

    // Phase 1: water-fill `settled[*]["text"]`, using true pre-truncation byte totals.
    let mut stripped: Vec<Reported> = settled
        .iter()
        .map(|item| Reported {
            value: item.value.clone(),
            full_text_bytes: item.full_text_bytes,
        })
        .collect();
    let mut text_entries: Vec<(usize, usize)> = Vec::new();
    let mut cut_overhead = 0usize;
    for (index, item) in stripped.iter_mut().enumerate() {
        if let Some(obj) = item.value.as_object_mut()
            && let Some(text) = obj.get("text").and_then(Value::as_str)
        {
            let full_bytes = item.full_text_bytes.unwrap_or(text.len());
            let json_len = serde_json::to_string(text).map_or(usize::MAX, |s| s.len());
            let session = obj
                .get("session")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let sample_note = text_cut_note(full_bytes, full_bytes, session);
            // `,"text":` (8) + `,"text_cut":"..."` (14 + note len)
            cut_overhead += 8 + 14 + sample_note.len();
            obj.remove("text");
            obj.remove("text_cut");
            text_entries.push((index, json_len));
        }
    }
    let baseline = build(&stripped, &errors, &waiting).to_string().len() + cut_overhead;
    let mut remaining = MAX_BYTES.saturating_sub(baseline);

    text_entries.sort_by_key(|&(_, json_len)| json_len);
    let mut left = text_entries.len();
    for (index, json_len) in text_entries {
        let share = remaining / left;
        if json_len <= share {
            remaining = remaining.saturating_sub(json_len);
        } else {
            let full_bytes = settled[index].full_text_bytes;
            if let Some(obj) = settled[index].value.as_object_mut() {
                let session = obj
                    .get("session")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let original = obj
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let total = full_bytes.unwrap_or(original.len());
                let (head, _) = cut_json_string(&original, share.max(2));
                let used = serde_json::to_string(head).map_or(2, |s| s.len());
                let head_len = head.len();
                obj.insert("text".into(), head.into());
                obj.insert(
                    "text_cut".into(),
                    text_cut_note(head_len, total, &session).into(),
                );
                remaining = remaining.saturating_sub(used);
            }
        }
        left -= 1;
    }

    // Phase 2: strict postcondition loop across `text`, then `error`/`answer_error`/`waiting`.
    let mut result = build(&settled, &errors, &waiting);
    while result.to_string().len() > MAX_BYTES {
        let excess = result.to_string().len() - MAX_BYTES;
        if trim_longest_text(&mut settled, excess) {
            result = build(&settled, &errors, &waiting);
            continue;
        }
        if trim_longest_note(&mut settled, &mut errors, &mut waiting, excess) {
            result = build(&settled, &errors, &waiting);
            continue;
        }
        break;
    }
    result
}

fn trim_longest_text(settled: &mut [Reported], excess: usize) -> bool {
    let longest = settled
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let text = item.value["text"].as_str()?;
            (!text.is_empty()).then_some((i, serde_json::to_string(text).ok()?.len()))
        })
        .max_by_key(|&(_, len)| len);
    let Some((index, len)) = longest else {
        return false;
    };
    let target = len.saturating_sub(excess + 16).max(2);
    let full_bytes = settled[index].full_text_bytes;
    let Some(obj) = settled[index].value.as_object_mut() else {
        return false;
    };
    let session = obj
        .get("session")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let original = obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let total = full_bytes.unwrap_or(original.len());
    let (head, _) = cut_json_string(&original, target);
    if head.len() == original.len() {
        obj.insert("text".into(), "".into());
        obj.insert("text_cut".into(), text_cut_note(0, total, &session).into());
    } else {
        let head_len = head.len();
        obj.insert("text".into(), head.into());
        obj.insert(
            "text_cut".into(),
            text_cut_note(head_len, total, &session).into(),
        );
    }
    true
}

enum NoteSlot {
    AnswerError(usize),
    Error(usize),
    Waiting(String),
}

fn trim_longest_note(
    settled: &mut [Reported],
    errors: &mut [Value],
    waiting: &mut Map<String, Value>,
    excess: usize,
) -> bool {
    let mut best: Option<(NoteSlot, usize)> = None;
    let mut consider = |slot: NoteSlot, text: &str| {
        if text.is_empty() {
            return;
        }
        let len = serde_json::to_string(text).map_or(0, |s| s.len());
        if len > 2 && best.as_ref().is_none_or(|&(_, cur)| len > cur) {
            best = Some((slot, len));
        }
    };
    for (i, item) in settled.iter().enumerate() {
        if let Some(text) = item.value["answer_error"].as_str() {
            consider(NoteSlot::AnswerError(i), text);
        }
    }
    for (i, item) in errors.iter().enumerate() {
        if let Some(text) = item["error"].as_str() {
            consider(NoteSlot::Error(i), text);
        }
    }
    for (key, value) in waiting.iter() {
        if let Some(text) = value.as_str() {
            consider(NoteSlot::Waiting(key.clone()), text);
        }
    }
    let Some((slot, len)) = best else {
        return false;
    };
    let target = len.saturating_sub(excess + 8).max(2);
    let shrink = |text: &str| {
        let (head, _) = cut_json_string(text, target);
        if head.len() == text.len() {
            String::new()
        } else {
            head.to_owned()
        }
    };
    match slot {
        NoteSlot::AnswerError(i) => {
            if let Some(text) = settled[i].value["answer_error"].as_str().map(shrink) {
                settled[i].value["answer_error"] = text.into();
            }
        }
        NoteSlot::Error(i) => {
            if let Some(text) = errors[i]["error"].as_str().map(shrink) {
                errors[i]["error"] = text.into();
            }
        }
        NoteSlot::Waiting(key) => {
            if let Some(text) = waiting.get(&key).and_then(Value::as_str).map(shrink) {
                waiting.insert(key, text.into());
            }
        }
    }
    true
}

/// A turn's result: `running`, or ended with its outcome and answer. `running`
/// means that the caller asks again: the wait can run out just after the last
/// turn ended, before that is certain. `waiting` says why a prompt has not
/// started. A prompt refused or withdrawn before it
/// started is a failure, and so is one whose outcome is unknown.
async fn report(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    finished: Finished,
) -> Result<Reported, Failure> {
    match &finished.outcome {
        Outcome::Admitted | Outcome::Deadline => {
            let mut object = json!({"session": session, "state": "running"});
            if let Some(notice) = view.waiting() {
                object["waiting"] = turn::waits(notice, session).into();
            }
            return Ok(Reported {
                value: object,
                full_text_bytes: None,
            });
        }
        Outcome::Rejected(_) | Outcome::Withdrawn | Outcome::Unknown(_) => {
            let failure = turn::failure(&finished.outcome, session, None);
            return Err(located(failure, session, Some(view)));
        }
        Outcome::Ended { .. } => {}
    }
    let (outcome, _) = turn::verdict(&finished.outcome);
    let settled = connection.settle(view, &finished).await;
    // The turn's terminal arrives before the session's idle: only a queued
    // prompt it starts next keeps it running.
    let state = if view.draining() { "running" } else { "idle" };
    let mut object = json!({"session": session, "state": state, "outcome": outcome});
    let mut full_text_bytes = None;
    if let Some(text) = &settled.text {
        let trimmed = text.trim_end();
        full_text_bytes = Some(trimmed.len());
        let (head, was_cut) = cut(trimmed, MAX_BYTES);
        object["text"] = head.into();
        if was_cut {
            object["text_cut"] = text_cut_note(head.len(), trimmed.len(), session).into();
        }
    }
    if let Some(unread) = settled.unread {
        object["answer_error"] = format!("{unread}; try: plak_read").into();
    }
    Ok(Reported {
        value: object,
        full_text_bytes,
    })
}

/// The head of `text` in at most `max` bytes, and whether it was cut.
fn cut(text: &str, max: usize) -> (&str, bool) {
    if text.len() <= max {
        return (text, false);
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (&text[..end], true)
}

/// The longest UTF-8 prefix of `text` whose JSON-encoded string (including
/// surrounding quotes) fits in `max_json_bytes`, and whether it was cut.
fn cut_json_string(text: &str, max_json_bytes: usize) -> (&str, bool) {
    if max_json_bytes < 2 {
        return ("", !text.is_empty());
    }
    let fits = |prefix: &str| {
        serde_json::to_string(prefix).is_ok_and(|encoded| encoded.len() <= max_json_bytes)
    };
    if fits(text) {
        return (text, false);
    }
    let mut low = 0usize;
    let mut high = text.len().min(max_json_bytes - 2);
    while high > 0 && !text.is_char_boundary(high) {
        high -= 1;
    }
    while low < high {
        let mut mid = low + (high - low).div_ceil(2);
        // Step up to the nearest char boundary (`<= high`, which is one) so a
        // valid multibyte prefix at `high` is never skipped.
        while !text.is_char_boundary(mid) {
            mid += 1;
        }
        if fits(&text[..mid]) {
            low = mid;
        } else {
            high = mid - 1;
            while high > low && !text.is_char_boundary(high) {
                high -= 1;
            }
        }
    }
    (&text[..low], true)
}

/// Keep the first row even when it alone needs the whole byte budget.
fn first_row(text: &str) -> Option<String> {
    (text.len() > MAX_BYTES).then(|| {
        let (head, _) = cut(text, MAX_BYTES - '…'.len_utf8());
        format!("{head}…")
    })
}

async fn read(
    host: Option<&str>,
    args: &Arguments<'_>,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "since", "agent", "detail"])?;
    let full = args.choice("detail", &["summary", "full"])? == "full";
    let range = match args.text("since")?.as_deref() {
        None => Range::Last,
        Some("start") => Range::All,
        Some(key) => Range::Since(turn::parse_key(key)?),
    };
    let agent = args.text("agent")?;
    let (mut connection, row) = session(host, args).await?;
    *phase = format!("reading session {}", row.session);
    let (mut view, rows) = turn::read(&mut connection, &row, agent.as_deref(), range).await?;
    // The last turn keeps its newest rows; a page forward keeps its oldest
    // and names where the next one starts.
    let forward = !matches!(range, Range::Last);
    let mut order: Vec<usize> = (0..rows.len()).collect();
    if !forward {
        order.reverse();
    }
    let mut lines: Vec<String> = Vec::new();
    let mut used = 0;
    let mut next: Option<RowKey> = rows.last().map(|row| row.key);
    let mut left = 0;
    let mut partial = None;
    for (taken, at) in order.iter().enumerate() {
        let whole = connection
            .whole(&mut view, &rows[*at])
            .await
            .map_err(|error| Failure::from_error("read a row", &error))?;
        let Some(text) = turn::row_text(&whole.row, full) else {
            continue;
        };
        if lines.is_empty()
            && let Some(head) = first_row(&text)
        {
            lines.push(head);
            partial = Some(whole.key);
            left = order.len() - taken - 1;
            if forward {
                next = Some(whole.key);
            }
            break;
        }
        let separator = usize::from(!lines.is_empty());
        if used + text.len() + separator > MAX_BYTES {
            left = order.len() - taken;
            if forward {
                next = taken.checked_sub(1).map(|before| rows[order[before]].key);
            }
            break;
        }
        used += text.len() + separator;
        lines.push(text);
    }
    if !forward {
        lines.reverse();
    }
    let mut object = json!({"session": row.session, "text": lines.join("\n")});
    if let Some(agent) = agent {
        object["agent"] = agent.into();
    }
    if let Some(next) = next {
        object["next"] = turn::key_text(next).into();
    }
    if let Some(key) = partial {
        object["partial_row"] = turn::key_text(key).into();
        object["text_cut"] =
            format!("row truncated; plak log {} prints it whole", row.session).into();
    }
    if left > 0 {
        object[if forward { "more" } else { "omitted_rows" }] = left.into();
    }
    Ok(object)
}

/// Whether a session is non-idle or holds directory-reported live work.
fn is_active_row(row: &SessionRow) -> bool {
    !matches!(
        row.activity,
        SessionActivity::Idle | SessionActivity::Stopped
    ) || row.live_work.children > 0
        || row.live_work.processes > 0
        || row.live_work.held_children > 0
}

/// Whether a directory row already shows active running work that archive refuses.
fn is_running_row(row: &SessionRow) -> bool {
    matches!(
        row.activity,
        SessionActivity::Busy | SessionActivity::Continuing
    ) || row.live_work.children > 0
        || row.live_work.processes > 0
}

/// Formats one directory row for `plak_list`.
fn list_row(row: &SessionRow) -> Value {
    let label = row.title.clone().or_else(|| {
        row.preview
            .as_ref()
            .map(|preview| preview.as_str().to_owned())
    });
    let mut object = json!({"session": row.session, "activity": row.activity,
        "machine": row.runner.name, "workspace": row.workspace});
    if let Some(label) = label {
        object["title"] = turn::one_line(&label, 80).into();
    }
    if row.archived {
        object["archived"] = true.into();
    }
    if row.live_work.children > 0 {
        object["children"] = row.live_work.children.into();
    }
    if row.live_work.processes > 0 {
        object["processes"] = row.live_work.processes.into();
    }
    if row.live_work.held_children > 0 {
        object["held_children"] = row.live_work.held_children.into();
    }
    if !row.attention.is_empty() {
        object["attention"] = json!(row.attention);
    }
    object
}

/// Filters and formats directory rows for `plak_list`.
fn build_list(rows: &[SessionRow], machine: Option<&str>, active_only: bool) -> Value {
    let filtered: Vec<&SessionRow> = rows
        .iter()
        .filter(|row| {
            machine.is_none_or(|name| row.runner.name == name || row.runner.runner_id == name)
        })
        .filter(|row| !active_only || is_active_row(row))
        .collect();
    let sessions: Vec<Value> = filtered
        .iter()
        .take(MAX_SESSIONS)
        .map(|row| list_row(row))
        .collect();
    let mut object = json!({"sessions": sessions});
    if filtered.len() > MAX_SESSIONS {
        object["more"] = (filtered.len() - MAX_SESSIONS).into();
    }
    object
}

async fn list(host: Option<&str>, args: &Arguments<'_>) -> Result<Value, Failure> {
    args.check(&["include_archived", "machine", "active_only"])?;
    let archived = args.flag("include_archived")?;
    let machine = args.non_blank("machine")?;
    let active_only = args.flag("active_only")?;
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let rows = connection
        .sessions(archived)
        .await
        .map_err(|error| Failure::from_error("list sessions", &error))?;
    Ok(build_list(&rows, machine.as_deref(), active_only))
}

async fn stop(
    host: Option<&str>,
    args: &Arguments<'_>,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "mode"])?;
    let mode = args.choice("mode", &["interrupt", "stop", "archive"])?;
    let (mut connection, row) = session(host, args).await?;
    if mode == "archive" {
        return archive(&mut connection, &row, phase).await;
    }
    *phase = format!("session {}: stop outcome unknown", row.session);
    let mut view = crate::attach(&mut connection, &row.node).await?;
    if mode == "stop" {
        connection
            .call(wire::Op::StopSession {
                session: row.session.clone(),
            })
            .await
            .map_err(|error| Failure::after_send("stop the session", &error))?;
    } else {
        connection
            .control(&view, SessionIntent::Interrupt)
            .await
            .map_err(|error| Failure::after_send("interrupt the turn", &error))?;
    }
    crate::control::until_idle(&mut connection, &mut view, &row.session, mode).await?;
    Ok(json!({"session": row.session, "state": state(&view)}))
}

/// Best-effort client precheck before `ArchiveSession { archived: true }`:
/// checks directory activity/children, runner background processes (failing
/// closed when unreadable), and attached idle/waiting state when resident.
/// This guards against hiding live work, though concurrent writes from another
/// client can still race with the host's unconditional archive flag.
async fn archive(
    connection: &mut Connection,
    row: &SessionRow,
    phase: &mut String,
) -> Result<Value, Failure> {
    let busy = |message: String, hint: &str| Failure {
        refusal: Some("busy".to_owned()),
        ..Failure::new(Exit::Refused, message).hint(hint)
    };
    if is_running_row(row) {
        return Err(busy(
            format!(
                "session {} still has active work; nothing was archived",
                row.session
            ),
            "plak_stop with mode stop, or plak_wait",
        ));
    }
    let host = connection.host().clone();
    let session_id = row.session.clone();
    let resident = row.residency != SessionResidency::Dormant;
    let (processes, view) = tokio::join!(inspect::fetch_processes(&host, &session_id), async {
        if resident {
            Some(crate::attach(connection, &row.node).await)
        } else {
            None
        }
    });
    match processes {
        Ok(list) if list.iter().any(|process| process.status.is_live()) => {
            return Err(busy(
                format!(
                    "session {} still has running background processes; nothing was archived",
                    row.session
                ),
                "plak_stop with mode stop, or plak_inspect",
            ));
        }
        Ok(_) => {}
        Err(reason) => {
            return Err(Failure::new(
                Exit::Refused,
                format!(
                    "could not verify background processes for session {} ({reason}); nothing was archived",
                    row.session
                ),
            )
            .hint("plak_stop with mode stop, or plak_inspect"));
        }
    }
    if let Some(attached) = view {
        let view = attached?;
        if !view.idle() {
            return Err(busy(
                format!(
                    "session {} still has active or waiting work; nothing was archived",
                    row.session
                ),
                "plak_stop with mode stop, or plak_wait",
            ));
        }
    }
    *phase = format!("session {}: archive outcome unknown", row.session);
    connection
        .call(wire::Op::ArchiveSession {
            session: row.session.clone(),
            archived: true,
        })
        .await
        .map_err(|error| Failure::after_send("archive the session", &error))?;
    Ok(json!({"session": row.session, "state": "archived", "archived": true}))
}

async fn catalog(host: Option<&str>, args: &Arguments<'_>) -> Result<Value, Failure> {
    args.check(&[])?;
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let (options, status, projects) = tokio::join!(
        async {
            connection
                .options()
                .await
                .map_err(|error| Failure::from_error("read the session options", &error))
        },
        async {
            routes::get(&host, "/api/runners/status")
                .await
                .map_err(|error| Failure::from_error("read the machines", &error))
        },
        fetch_projects(&host, true),
    );
    let options = options?;
    let status = status?;
    let machines: Vec<Value> = status["runners"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|runner| json!({"name": runner["name"], "online": runner["online"], "roots": runner["roots"]}))
        .collect();
    let current = options.profiles.current.as_deref();
    let profiles: Vec<Value> = options
        .profiles
        .rows
        .iter()
        .map(|profile| {
            let mut object = json!({"id": profile.id,
                "model": format!("{}={}", profile.root.account, profile.root.model)});
            if current == Some(profile.id.as_str()) {
                object["current"] = true.into();
            }
            object
        })
        .collect();
    let templates: Vec<Value> = options
        .templates
        .iter()
        .map(|template| {
            json!({"name": template.name,
                "model": format!("{}={}", template.account, template.model),
                "readiness": crate::catalog::readiness(&template.readiness)})
        })
        .collect();
    let accounts: Vec<Value> = options
        .accounts
        .iter()
        .flat_map(|kind| {
            kind.rows.iter().map(move |account| {
                json!({"kind": kind.kind, "account": account.account, "ready": account.ready})
            })
        })
        .collect();
    let config = &host.config;
    let mut defaults = Map::new();
    for (key, value) in [
        ("machine", &config.machine),
        ("workspace", &config.workspace),
        ("profile", &config.profile),
    ] {
        if let Some(value) = value {
            defaults.insert(key.to_owned(), value.clone().into());
        }
    }
    let mut object = json!({"defaults": defaults, "machines": machines, "profiles": profiles,
        "templates": templates, "accounts": accounts});
    match projects {
        Ok(list) if !list.is_empty() => {
            object["projects"] = list
                .iter()
                .map(|project| json!({"id": project.id, "name": project.name}))
                .collect();
        }
        Ok(_) => {}
        Err(failure) => {
            object["projects_error"] = error_line(&failure).into();
        }
    }
    Ok(object)
}
