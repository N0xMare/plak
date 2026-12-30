//! `plak mcp`: seven tools for an agent, as MCP over stdio. Each line on
//! stdin is one JSON-RPC 2.0 message and each answer is one line on stdout.
//! A tool call opens its own connection and goes through the same paths as
//! the commands, so the server holds no session state, and calls run side
//! by side.
//!
//! An MCP call is one request and one response, and clients time a call out
//! after about 60 seconds, so no call waits longer than [`WAIT_CAP`]: a
//! longer turn returns `running`, and the caller polls with `plak_wait`.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use plak_client::Connection;
use plak_client::routes;
use plak_client::session::{Finished, Mode, Outcome, Sent, Until, View};
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::views::transcript::RowKey;
use plakd_wire_types::wire;
use serde_json::{Map, Value, json};
use tokio::io::AsyncBufReadExt as _;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use crate::turn::{self, NewArgs, Range};
use crate::{Exit, Failure, Target};

/// The longest a call waits, counted from the call's start. The common
/// 60-second client timeout leaves 10 seconds to read and send the answer.
const WAIT_CAP: Duration = Duration::from_secs(50);
/// The most text one result carries.
const MAX_BYTES: usize = 20_000;
/// The most sessions `plak_list` returns.
const MAX_SESSIONS: usize = 50;
/// MCP revisions this server speaks, newest first. Every one of them has
/// the same initialize, tools/list and tools/call.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Plak runs agent turns in sessions on paired machines. \
plak_run starts a session with a prompt; plak_send prompts an existing one. A call returns \
within its wait (at most 50 s): a turn still going returns state \"running\", so call plak_wait \
until state is \"idle\", which carries the outcome and the last text. Check the outcome: the \
text of a turn that did not complete can be cut short. Never resend a prompt after \
a timeout or an error: the turn may be running, so check plak_wait or plak_list first. \
plak_read pages the transcript, plak_stop interrupts, plak_catalog lists machines, profiles \
and accounts. An error is one line naming the host's refusal and what to try next. Delete, \
archive, rename and settings are in the plak command line.";

const TOOLS: [&str; 7] = [
    "plak_run",
    "plak_send",
    "plak_wait",
    "plak_read",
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
            "Start a session and send it a prompt. Returns {session, state}; state \"idle\" adds \
    outcome and text, \"running\" means poll plak_wait. Omitted machine, workspace and \
    profile use the host's defaults (plak_catalog).",
            json!({"prompt": {"type": "string"},
                "machine": {"type": "string", "description": "Paired machine"},
                "workspace": {"type": "string", "description": "Absolute path on the machine"},
                "profile": {"type": "string"},
                "template": {"type": "string", "description": "Root template instead of a profile"},
                "model": {"type": "string", "description": "ACCOUNT=MODEL for the template"},
                "accounts": {"description": "The account for each provider kind, as \
    [\"KIND=ACCOUNT\"] or {\"KIND\": \"ACCOUNT\"} (plak_catalog lists accounts)",
                    "anyOf": [{"type": "array", "items": {"type": "string"}},
                        {"type": "object", "additionalProperties": {"type": "string"}}]},
                "images": {"type": "array", "items": {"type": "string"},
                    "description": "Absolute paths of PNG, JPEG, GIF or WebP files"},
                "wait_seconds": wait("Default 50; 0 returns once the turn starts")}),
            &["prompt"]),
        tool("plak_send",
            "Prompt a session. mode \"prompt\" (default) needs it idle, \"queue\" runs after the \
    current turn, \"steer\" redirects the current turn. Returns like plak_run; a refusal, such as \
    a busy session, is an error and nothing was sent.",
            json!({"session": session, "prompt": {"type": "string"},
                "mode": {"type": "string", "enum": ["prompt", "queue", "steer"]},
                "wait_seconds": wait("Default 50; 0 returns once the prompt is admitted")}),
            &["session", "prompt"]),
        tool("plak_wait",
            "Wait for a session to go idle. Returns {session, state}: \"running\" means ask \
    again, \"idle\" adds the last turn's outcome and text. waiting says why a prompt has not \
    started and what helps.",
            json!({"session": session, "timeout_seconds": wait("Default 50")}),
            &["session"]),
        tool("plak_read",
            "Read a transcript, one line per row; a tool call is one line unless detail is \
    \"full\". Without since, the last turn; since \"start\" or an earlier result's next pages \
    forward. agent picks a subagent. At most 20 KB.",
            json!({"session": session,
                "since": {"type": "string", "description": "\"start\" or a next key"},
                "agent": {"type": "string", "description": "Subagent ID"},
                "detail": {"type": "string", "enum": ["summary", "full"]}}),
            &["session"]),
        tool("plak_list",
            "List sessions, most recent first, with activity, machine, workspace and title.",
            json!({"include_archived": {"type": "boolean"}}),
            &[]),
        tool("plak_stop",
            "Interrupt a session's turn (mode \"interrupt\", default) or stop it with its \
    processes and subagents (\"stop\"). Waits up to 30 s; returns {session, state}.",
            json!({"session": session,
                "mode": {"type": "string", "enum": ["interrupt", "stop"]}}),
            &["session"]),
        tool("plak_catalog",
            "What plak_run can use: the host's defaults, machines with presence and workspace \
    roots, profiles, templates and account readiness.",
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

/// Answers one message, or starts the tool call it asks for.
fn handle(host: Option<&String>, line: &[u8]) -> Option<JoinHandle<()>> {
    let message = match serde_json::from_slice::<Value>(line) {
        Ok(Value::Object(message)) => message,
        Ok(_) => {
            reply_error(&Value::Null, -32600, "expected one JSON-RPC object");
            return None;
        }
        Err(error) => {
            reply_error(&Value::Null, -32700, &format!("parse error: {error}"));
            return None;
        }
    };
    // A notification needs no answer, and this server sends no requests a
    // response could answer.
    let (Some(id), Some(method)) = (
        message.get("id").cloned(),
        message.get("method").and_then(Value::as_str),
    ) else {
        return None;
    };
    let params = message.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str();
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
            let name = params["name"].as_str().unwrap_or_default().to_owned();
            if !TOOLS.contains(&name.as_str()) {
                reply_error(&id, -32602, &format!("unknown tool {name}"));
                return None;
            }
            let arguments = match params.get("arguments") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(arguments)) => arguments.clone(),
                Some(_) => {
                    reply_error(&id, -32602, "arguments must be an object");
                    return None;
                }
            };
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
        "give workspace, or set a default with plak host add"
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

    /// Seconds, at most [`WAIT_CAP`] and by default that.
    fn seconds(&self, key: &str) -> Result<Duration, Failure> {
        let seconds = match self.0.get(key) {
            None | Some(Value::Null) => return Ok(WAIT_CAP),
            Some(value) => value.as_f64().filter(|seconds| *seconds >= 0.0),
        };
        let seconds = seconds
            .ok_or_else(|| Failure::usage(format!("{key} must be a number of seconds from 0")))?;
        Ok(Duration::from_secs_f64(seconds.min(WAIT_CAP.as_secs_f64())))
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
}

/// Connects and finds the session `args` names.
async fn session(
    host: Option<&str>,
    args: &Arguments<'_>,
) -> Result<(Connection, plakd_wire_types::v14::SessionRow), Failure> {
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
        "profile",
        "template",
        "model",
        "accounts",
        "images",
        "wait_seconds",
    ])?;
    let prompt = args.required("prompt")?;
    let new = NewArgs {
        machine: args.text("machine")?,
        workspace: args.text("workspace")?,
        profile: args.text("profile")?,
        template: args.text("template")?,
        model: args.text("model")?,
        account: args.accounts("accounts")?,
        title: None,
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
    let mut connection = crate::connect(&host).await?;
    *phase = "session creation outcome unknown; check plak_list before retrying".into();
    let created = turn::create(&mut connection, &new).await?;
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
    args.check(&["session", "prompt", "mode", "wait_seconds"])?;
    let prompt = args.required("prompt")?;
    let mode = match args.choice("mode", &["prompt", "queue", "steer"])? {
        "queue" => Mode::FollowUp,
        "steer" => Mode::Steer,
        _ => Mode::Prompt,
    };
    let wait = args.seconds("wait_seconds")?;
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
    report(connection, view, session, finished).await
}

async fn wait(
    host: Option<&str>,
    args: &Arguments<'_>,
    started: Instant,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "timeout_seconds"])?;
    let timeout = args.seconds("timeout_seconds")?;
    let (mut connection, row) = session(host, args).await?;
    *phase = format!("waiting for session {}", row.session);
    let mut view = crate::attach(&mut connection, &row.node).await?;
    if view.idle() {
        let finished = connection
            .last_turn(&mut view)
            .await
            .map_err(|error| Failure::from_error("read older history", &error))?;
        if finished.start.is_none() {
            return Ok(json!({"session": row.session, "state": "idle"}));
        }
        return report(&mut connection, &mut view, &row.session, finished).await;
    }
    let finished = turn::await_turn(
        &mut connection,
        &mut view,
        &row.session,
        None,
        Some(started + timeout),
        &mut |_| {},
    )
    .await?;
    report(&mut connection, &mut view, &row.session, finished).await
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
) -> Result<Value, Failure> {
    match &finished.outcome {
        Outcome::Admitted | Outcome::Deadline => {
            let mut object = json!({"session": session, "state": "running"});
            if let Some(notice) = view.waiting() {
                object["waiting"] = turn::waits(notice, session).into();
            }
            return Ok(object);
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
    if let Some(text) = &settled.text {
        let (head, cut) = cut(text.trim_end(), MAX_BYTES);
        object["text"] = head.into();
        if cut {
            object["text_cut"] = format!(
                "the first {} of {} bytes; plak log {session} prints it whole",
                head.len(),
                text.trim_end().len()
            )
            .into();
        }
    }
    if let Some(unread) = settled.unread {
        object["answer_error"] = format!("{unread}; try: plak_read").into();
    }
    Ok(object)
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

async fn list(host: Option<&str>, args: &Arguments<'_>) -> Result<Value, Failure> {
    args.check(&["include_archived"])?;
    let archived = args.flag("include_archived")?;
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let rows = connection
        .sessions(archived)
        .await
        .map_err(|error| Failure::from_error("list sessions", &error))?;
    let sessions: Vec<Value> = rows
        .iter()
        .take(MAX_SESSIONS)
        .map(|row| {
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
            if !row.attention.is_empty() {
                object["attention"] = json!(row.attention);
            }
            object
        })
        .collect();
    let mut object = json!({"sessions": sessions});
    if rows.len() > MAX_SESSIONS {
        object["more"] = (rows.len() - MAX_SESSIONS).into();
    }
    Ok(object)
}

async fn stop(
    host: Option<&str>,
    args: &Arguments<'_>,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "mode"])?;
    let mode = args.choice("mode", &["interrupt", "stop"])?;
    let (mut connection, row) = session(host, args).await?;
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

async fn catalog(host: Option<&str>, args: &Arguments<'_>) -> Result<Value, Failure> {
    args.check(&[])?;
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let options = connection
        .options()
        .await
        .map_err(|error| Failure::from_error("read the session options", &error))?;
    let status = routes::get(&host, "/api/runners/status")
        .await
        .map_err(|error| Failure::from_error("read the machines", &error))?;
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
    Ok(
        json!({"defaults": defaults, "machines": machines, "profiles": profiles,
        "templates": templates, "accounts": accounts}),
    )
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{Arguments, cut, tool_hint};

    #[test]
    fn only_an_oversized_row_needs_a_partial_row_marker() {
        let exact = "é".repeat(10_000);
        assert_eq!(super::first_row(&exact), None);
        assert_eq!(
            super::first_row(&format!("{exact}x")),
            Some(format!("{}…", "é".repeat(9_998)))
        );
    }

    #[test]
    fn a_cut_keeps_whole_characters() {
        assert_eq!(cut("abc", 3), ("abc", false));
        assert_eq!(cut("aé", 2), ("a", true));
        assert_eq!(cut("aéb", 3), ("aé", true));
    }

    #[test]
    fn command_hints_become_tools() {
        assert_eq!(tool_hint("plak wait 9f2c"), "plak_wait");
        assert_eq!(tool_hint("plak log 9f2c"), "plak_read");
        assert_eq!(
            tool_hint("plak send 9f2c --queue PROMPT, or plak send 9f2c --steer PROMPT"),
            "plak_send with mode queue or steer, or plak_wait"
        );
        assert_eq!(tool_hint("plak status"), "plak status");
        assert_eq!(
            tool_hint("plak run --account KIND=ACCOUNT; see plak accounts"),
            "give accounts as KIND=ACCOUNT (see plak_catalog)"
        );
    }

    /// Both shapes give the same choices `plak run --account` takes.
    #[test]
    fn accounts_take_a_list_or_an_object() {
        let read = |value: serde_json::Value| {
            let mut map = serde_json::Map::new();
            map.insert("accounts".to_owned(), value);
            Arguments(&map).accounts("accounts")
        };
        assert_eq!(
            read(json!(["claude=work", "openai=personal"])).ok(),
            Some(vec!["claude=work".to_owned(), "openai=personal".to_owned()])
        );
        assert_eq!(
            read(json!({"claude": "work"})).ok(),
            Some(vec!["claude=work".to_owned()])
        );
        assert_eq!(read(json!(null)).ok(), Some(Vec::new()));
        assert!(read(json!("claude=work")).is_err());
        assert!(read(json!([1])).is_err());
        assert!(read(json!({"claude": 1})).is_err());
    }
}
