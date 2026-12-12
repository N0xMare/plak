//! Commands that prompt sessions and read their turns.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read as _};
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use plak_client::session::{self, End, Mode, NewSession, Row, Until, View};
use plak_client::{Connection, Error};
use plakd_wire_types::intent::DraftImage;
use plakd_wire_types::observation::TurnPhase;
use plakd_wire_types::views::transcript::{Lane, RowKey, TranscriptRow};
use plakd_wire_types::wire::{self, AccountChoice, CreationModel, FramedTranscriptRow};
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::{Exit, Failure, Out, Target};

/// The largest image the host admits.
const MAX_IMAGE_BYTES: u64 = 3_932_160;

#[derive(Args)]
pub struct NewArgs {
    /// The paired machine (runner) to run on.
    #[arg(long, short)]
    pub machine: Option<String>,
    /// The absolute workspace path on that machine.
    #[arg(long, short)]
    pub workspace: Option<String>,
    /// The profile to run as.
    #[arg(long, conflicts_with_all = ["template", "model"])]
    pub profile: Option<String>,
    /// An inline root template instead of a profile.
    #[arg(long)]
    pub template: Option<String>,
    /// The template's model on a named account.
    #[arg(long, requires = "template", value_name = "ACCOUNT=MODEL")]
    pub model: Option<String>,
    /// The account for one provider kind.
    #[arg(long, value_name = "KIND=ACCOUNT")]
    pub account: Vec<String>,
    /// Creation is idempotent on this UUID.
    #[arg(long, value_name = "UUID")]
    pub request_id: Option<String>,
}

#[derive(Args)]
pub struct RunArgs {
    /// The prompt; `-` or nothing reads it from stdin.
    pub prompt: Option<String>,
    #[command(flatten)]
    pub new: NewArgs,
    /// Attach an image (PNG, JPEG, GIF or WebP).
    #[arg(long, value_name = "FILE")]
    pub image: Vec<PathBuf>,
    /// The session's title.
    #[arg(long)]
    pub title: Option<String>,
    /// Stop waiting after this long; the session keeps running.
    #[arg(long, value_parser = crate::duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
    /// Return once the host accepts the prompt.
    #[arg(long, conflicts_with = "rm")]
    pub detach: bool,
    /// Delete the session after the turn ends.
    #[arg(long)]
    pub rm: bool,
}

#[derive(Args)]
#[allow(clippy::struct_excessive_bools, reason = "command line flags")]
pub struct SendArgs {
    /// Session ID or a unique prefix of one.
    #[arg(value_name = "SESSION")]
    pub session: Option<String>,
    /// The prompt; `-` or nothing reads it from stdin.
    pub prompt: Option<String>,
    /// The most recently active session.
    #[arg(long)]
    pub last: bool,
    /// Queue a follow-up behind the running turn.
    #[arg(long, conflicts_with = "steer")]
    pub queue: bool,
    /// Steer the running turn.
    #[arg(long)]
    pub steer: bool,
    /// Attach an image (PNG, JPEG, GIF or WebP).
    #[arg(long, value_name = "FILE")]
    pub image: Vec<PathBuf>,
    /// Stop waiting after this long; the session keeps running.
    #[arg(long, value_parser = crate::duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
    /// Return once the host accepts the prompt.
    #[arg(long)]
    pub detach: bool,
}

#[derive(Args)]
pub struct WaitArgs {
    #[command(flatten)]
    pub target: Target,
    /// Stop waiting after this long.
    #[arg(long, value_parser = crate::duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
}

#[derive(Args)]
pub struct LogArgs {
    #[command(flatten)]
    pub target: Target,
    /// Every turn, with tool details and whole rows.
    #[arg(long)]
    pub full: bool,
    /// Only rows after this row key (from --json output).
    #[arg(long, value_name = "ROW")]
    pub since: Option<String>,
    /// Print at most the last N bytes.
    #[arg(long, value_name = "N")]
    pub max_bytes: Option<usize>,
    /// A subagent's transcript instead of the root's.
    #[arg(long, value_name = "NODE")]
    pub agent: Option<String>,
    /// Keep printing as the session works.
    #[arg(long, short)]
    pub follow: bool,
}

/// The prompt argument, or stdin for `-` or none.
fn prompt_text(prompt: Option<&str>) -> Result<String, Failure> {
    let text = match prompt {
        Some("-") | None => {
            if prompt.is_none() && std::io::stdin().is_terminal() {
                return Err(Failure::usage("give a PROMPT, or - to read it from stdin"));
            }
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|error| Failure::usage(format!("stdin: {error}")))?;
            text
        }
        Some(text) => text.to_owned(),
    };
    if text.trim().is_empty() {
        return Err(Failure::usage("the prompt is empty"));
    }
    Ok(text)
}

fn images(paths: &[PathBuf]) -> Result<Vec<DraftImage>, Failure> {
    paths
        .iter()
        .map(|path| {
            let media_type = match path
                .extension()
                .and_then(|extension| extension.to_str())
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("png") => "image/png",
                Some("jpg" | "jpeg") => "image/jpeg",
                Some("gif") => "image/gif",
                Some("webp") => "image/webp",
                _ => {
                    return Err(Failure::usage(format!(
                        "{}: an image must be PNG, JPEG, GIF or WebP",
                        path.display()
                    )));
                }
            };
            let failed =
                |error: std::io::Error| Failure::usage(format!("{}: {error}", path.display()));
            if std::fs::metadata(path).map_err(failed)?.len() > MAX_IMAGE_BYTES {
                return Err(Failure::usage(format!(
                    "{}: an image is at most {MAX_IMAGE_BYTES} bytes",
                    path.display()
                )));
            }
            Ok(DraftImage {
                name: path
                    .file_name()
                    .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
                media_type: media_type.to_owned(),
                bytes: std::fs::read(path).map_err(failed)?,
                source_dimensions: None,
            })
        })
        .collect()
}

fn pair<'a>(text: &'a str, what: &str) -> Result<(&'a str, &'a str), Failure> {
    text.split_once('=')
        .filter(|(left, right)| !left.is_empty() && !right.is_empty())
        .ok_or_else(|| Failure::usage(format!("{text} is not {what}")))
}

/// Creates a session from the arguments and the host's defaults.
pub async fn create(
    connection: &mut Connection,
    args: &NewArgs,
) -> Result<(String, wire::NodeAddress, String), Failure> {
    let defaults = connection.host().config.clone();
    let machine = args.machine.clone().or(defaults.machine).ok_or_else(|| {
        Failure::usage("no machine given").hint("--machine NAME, or set one with plak host add")
    })?;
    let workspace = args
        .workspace
        .clone()
        .or(defaults.workspace)
        .ok_or_else(|| {
            Failure::usage("no workspace given")
                .hint("--workspace PATH, or set one with plak host add")
        })?;
    if !workspace.starts_with('/') {
        return Err(Failure::usage(format!(
            "{workspace} is not an absolute path"
        )));
    }
    let model = args
        .model
        .as_deref()
        .map(|text| {
            pair(text, "ACCOUNT=MODEL").map(|(account, model)| CreationModel {
                account: account.to_owned(),
                model: model.to_owned(),
            })
        })
        .transpose()?;
    let accounts = args
        .account
        .iter()
        .map(|text| {
            pair(text, "KIND=ACCOUNT").map(|(kind, account)| AccountChoice {
                kind: kind.to_owned(),
                account: account.to_owned(),
            })
        })
        .collect::<Result<_, _>>()?;
    let request_id = match &args.request_id {
        Some(id) => uuid::Uuid::parse_str(id)
            .map(|id| id.to_string())
            .map_err(|_| Failure::usage(format!("{id} is not a UUID")))?,
        None => uuid::Uuid::new_v4().to_string(),
    };
    let profile = if args.template.is_some() {
        None
    } else {
        args.profile.clone().or(defaults.profile)
    };
    let runner = connection
        .runner(&machine)
        .await
        .map_err(|error| Failure::from_error("find the machine", &error))?;
    let (session, node) = connection
        .create(NewSession {
            request_id,
            runner,
            workspace,
            profile: profile.clone(),
            template: args.template.clone(),
            model,
            accounts,
        })
        .await
        .map_err(|error| Failure::from_error("create the session", &error))?;
    Ok((session, node, machine))
}

pub async fn run(out: &Out, host: Option<&str>, args: RunArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let text = prompt_text(args.prompt.as_deref())?;
    let images = images(&args.image)?;
    let mut connection = crate::connect(&host).await?;
    let (session, node, machine) = create(&mut connection, &args.new).await?;
    if out.json {
        out.object(
            &json!({"type": "session", "session": session, "machine": machine,
            "profile": args.new.profile.as_deref().or(host.config.profile.as_deref())}),
        );
    } else {
        out.note(&format!("session {session}"));
    }
    if let Some(title) = &args.title {
        connection
            .call(wire::Op::RenameSession {
                session: session.clone(),
                title: Some(title.clone()),
            })
            .await
            .map_err(|error| Failure::from_error("set the title", &error))?;
    }
    let started = Instant::now();
    let mut view = connection
        .attach(&node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))?;
    connection
        .submit(&mut view, Mode::Prompt, text.clone(), images)
        .await
        .map_err(|error| Failure::from_error("send the prompt", &error))?;
    if args.detach {
        return Ok(detached(out, &session));
    }
    let exit = finish(
        out,
        &mut connection,
        &mut view,
        &session,
        &text,
        Until::Turn,
        args.timeout,
        started,
    )
    .await?;
    if args.rm && exit != Exit::Timeout {
        crate::directory::delete(&mut connection, &session, Some(Duration::from_secs(30)))
            .await
            .map_err(|error| Failure::from_error("delete the session", &error))?;
        out.note(&format!("deleted {session}"));
    }
    connection.close().await;
    Ok(exit)
}

pub async fn send(out: &Out, host: Option<&str>, mut args: SendArgs) -> Result<Exit, Failure> {
    if args.last && args.prompt.is_none() {
        args.prompt = args.session.take();
    }
    let target = Target {
        session: args.session.clone(),
        last: args.last,
    };
    let host = crate::host(host)?;
    let text = prompt_text(args.prompt.as_deref())?;
    let images = images(&args.image)?;
    let mut connection = crate::connect(&host).await?;
    let row = resolve(&mut connection, &target).await?;
    let started = Instant::now();
    let mut view = connection
        .attach(&row.node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))?;
    let (mode, until) = match (args.queue, args.steer) {
        (true, _) => (Mode::FollowUp, Until::Idle),
        (_, true) => (Mode::Steer, Until::Turn),
        _ => (Mode::Prompt, Until::Turn),
    };
    connection
        .submit(&mut view, mode, text.clone(), images)
        .await
        .map_err(|error| Failure::from_error("send the prompt", &error))?;
    if args.detach {
        return Ok(detached(out, &row.session));
    }
    let exit = finish(
        out,
        &mut connection,
        &mut view,
        &row.session,
        &text,
        until,
        args.timeout,
        started,
    )
    .await?;
    connection.close().await;
    Ok(exit)
}

pub async fn wait(out: &Out, host: Option<&str>, args: WaitArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let row = resolve(&mut connection, &args.target).await?;
    let started = Instant::now();
    let mut view = connection
        .attach(&row.node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))?;
    let exit = if view.busy == Some(false) {
        let rows = view.last_turn();
        report(out, &row.session, &rows, &view, "idle", started);
        Exit::Completed
    } else {
        finish(
            out,
            &mut connection,
            &mut view,
            &row.session,
            "",
            Until::Idle,
            args.timeout,
            started,
        )
        .await?
    };
    connection.close().await;
    Ok(exit)
}

fn detached(out: &Out, session: &str) -> Exit {
    if out.json {
        out.object(&json!({"type": "accepted", "session": session}));
    } else {
        out.answer(session);
    }
    Exit::Completed
}

/// The session the target names.
pub async fn resolve(
    connection: &mut Connection,
    target: &Target,
) -> Result<plakd_wire_types::v14::SessionRow, Failure> {
    connection
        .resolve(target.name()?)
        .await
        .map_err(|error| Failure::from_error("find the session", &error))
}

/// Waits for the turn or idle, then prints the answer and maps the outcome.
#[allow(clippy::too_many_arguments, reason = "one call site per command")]
async fn finish(
    out: &Out,
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    prompt: &str,
    until: Until,
    timeout: Option<Duration>,
    started: Instant,
) -> Result<Exit, Failure> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let mut shown = HashSet::new();
    let mut progress = |view: &View| {
        if out.progress && !out.json {
            for row in turn_rows(view, prompt) {
                if let Some(line) = progress_line(&row.row, &mut shown) {
                    out.note(&line);
                }
            }
        }
    };
    let end: End = match connection
        .follow(view, until, deadline, &mut progress)
        .await
    {
        Ok(end) => end,
        Err(Error::Timeout(_)) => {
            let waited = timeout.unwrap_or_default().as_secs();
            if out.json {
                out.object(
                    &json!({"type": "result", "session": session, "outcome": "timeout",
                    "duration_ms": duration_ms(started)}),
                );
            }
            return Err(Failure::new(
                Exit::Timeout,
                format!("timed out after {waited}s; session {session} keeps running"),
            )
            .hint(format!("plak wait {session}")));
        }
        Err(error) => return Err(Failure::from_error("wait for the turn", &error)),
    };
    let (outcome, exit) = match end.phase() {
        Some(TurnPhase::Completed) => ("completed", Exit::Completed),
        Some(TurnPhase::Cancelled) => ("cancelled", Exit::Interrupted),
        Some(TurnPhase::Refused) => ("refused", Exit::Refused),
        Some(TurnPhase::Failed) => ("failed", Exit::TurnError),
        Some(TurnPhase::RecoveryRequired) => ("recovery_required", Exit::TurnError),
        Some(TurnPhase::Unresolved | TurnPhase::Admitted) => ("unresolved", Exit::TurnError),
        // An idle wait ended without a terminal: the session was already
        // past its turn. A dropped connection never infers the outcome.
        None if end.reconnected => ("unknown", Exit::TurnError),
        None => ("idle", Exit::Completed),
    };
    let rows = turn_rows(view, prompt);
    report(out, session, &rows, view, outcome, started);
    if exit == Exit::Completed {
        return Ok(exit);
    }
    let mut message = if end.lifecycle.is_none() {
        format!("the connection dropped and the turn's outcome was lost; session {session} is idle")
    } else {
        format!("the turn ended {outcome}")
    };
    if let Some(kind) = end
        .lifecycle
        .as_ref()
        .and_then(|lifecycle| lifecycle.model_error_kind.as_ref())
    {
        let _ = write!(message, " ({kind})");
    }
    Err(Failure {
        refusal: (exit == Exit::Refused).then(|| "refused".to_owned()),
        ..Failure::new(exit, message).hint(format!("plak log {session}"))
    })
}

fn turn_rows<'a>(view: &'a View, prompt: &str) -> Vec<&'a Row> {
    if prompt.is_empty() {
        view.last_turn()
    } else {
        view.turn_of(prompt)
    }
}

fn duration_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// Prints the answer, and in JSON mode the turn's rows and its result.
fn report(out: &Out, session: &str, rows: &[&Row], view: &View, outcome: &str, started: Instant) {
    let text = session::final_text(rows);
    if out.json {
        for row in rows {
            out.object(&row_object(row));
        }
        out.object(
            &json!({"type": "result", "session": session, "outcome": outcome,
            "text": text, "usage": view.usage, "duration_ms": duration_ms(started)}),
        );
        return;
    }
    if let Some(text) = &text {
        out.answer(text);
    }
    let mut closing = format!(
        "session {session} {outcome} in {:.1}s",
        started.elapsed().as_secs_f64()
    );
    if let Some(usage) = view.usage {
        let _ = write!(
            closing,
            ", {} in / {} out tokens",
            usage.input_tokens, usage.output_tokens
        );
    }
    out.note(&closing);
}

/// A row key as `anchor:lane:ordinal`.
pub fn key_text(key: RowKey) -> String {
    let lane = match key.lane {
        Lane::Runtime => "runtime",
        Lane::Product => "product",
    };
    format!("{}:{lane}:{}", key.anchor, key.ordinal)
}

fn parse_key(text: &str) -> Result<RowKey, Failure> {
    let bad = || Failure::usage(format!("{text} is not a row key such as 12:runtime:0"));
    let mut parts = text.split(':');
    let (Some(anchor), Some(lane), Some(ordinal), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(bad());
    };
    let lane = match lane {
        "runtime" => Lane::Runtime,
        "product" => Lane::Product,
        _ => return Err(bad()),
    };
    Ok(RowKey::new(
        anchor.parse().map_err(|_| bad())?,
        lane,
        ordinal.parse().map_err(|_| bad())?,
    ))
}

fn row_object(row: &Row) -> Value {
    let mut object = json!({"type": "row", "key": key_text(row.key),
        "row": serde_json::to_value(FramedTranscriptRow(row.row.clone())).unwrap_or_default()});
    if let Some(bytes) = row.truncated {
        object["truncated_bytes"] = bytes.into();
    }
    object
}

/// The tool or subagent event a progress line shows once.
fn progress_line(row: &TranscriptRow, shown: &mut HashSet<String>) -> Option<String> {
    match row {
        TranscriptRow::Tool(tool) if shown.insert(tool.call_id.clone()) => {
            Some(format!("· {}", tool_summary(tool)))
        }
        TranscriptRow::Milestone(milestone) => {
            let line = format!(
                "· agent {} {}",
                milestone.agent_id,
                tag(serde_json::to_value(milestone.event).unwrap_or_default())
            );
            shown.insert(line.clone()).then_some(line)
        }
        _ => None,
    }
}

/// An enum's wire name: a bare string, or a tagged object's first key.
pub fn tag(value: Value) -> String {
    match value {
        Value::String(text) => text,
        Value::Object(fields) => fields.keys().next().cloned().unwrap_or_default(),
        other => other.to_string(),
    }
}

fn tool_summary(tool: &plakd_wire_types::views::transcript::ToolItem) -> String {
    // The name the model called, not the canonical operation.
    let mut line = tool
        .exposed_name
        .clone()
        .unwrap_or_else(|| tool.name.clone());
    if let Some(subject) = &tool.subject {
        line.push(' ');
        line.push_str(&one_line(subject, 120));
    }
    let _ = write!(line, " [{}]", tool.state);
    line
}

pub fn one_line(text: &str, max: usize) -> String {
    let line = text.lines().next().unwrap_or_default();
    let mut cut: String = line.chars().take(max).collect();
    if cut.len() < line.len() || text.lines().nth(1).is_some() {
        cut.push('…');
    }
    cut
}

/// One row as log text; `None` hides it.
fn row_text(row: &TranscriptRow, full: bool) -> Option<String> {
    Some(match row {
        TranscriptRow::User { text, .. } => format!("> {}", text.trim_end()),
        TranscriptRow::Steer { text, .. } => format!(">> {}", text.trim_end()),
        TranscriptRow::Assistant { text } => text.trim_end().to_owned(),
        TranscriptRow::Thinking(thinking) if full => format!("~ {}", thinking.text.trim_end()),
        TranscriptRow::Thinking(_) | TranscriptRow::SessionHeader { .. } => return None,
        TranscriptRow::Tool(tool) => {
            let mut line = format!("· {}", tool_summary(tool));
            if full && let Some(detail) = &tool.detail {
                for detail in detail.lines() {
                    line.push_str("\n    ");
                    line.push_str(detail);
                }
            }
            line
        }
        TranscriptRow::Process(process) => {
            format!(
                "· process {} {}",
                process.job_id,
                tag(serde_json::to_value(&process.outcome).unwrap_or_default())
            )
        }
        TranscriptRow::Retry(retry) => format!(
            "· retry {}/{}: {}",
            retry.attempt,
            retry.max_attempts,
            one_line(&retry.cause, 160)
        ),
        TranscriptRow::Milestone(milestone) => {
            format!(
                "· agent {} {}",
                milestone.agent_id,
                tag(serde_json::to_value(milestone.event).unwrap_or_default())
            )
        }
        TranscriptRow::AutoContinue(_) => "· continued after background work".to_owned(),
        TranscriptRow::Notice(notice) => format!("! {}", notice.text.trim_end()),
        TranscriptRow::Interrupted => "· interrupted".to_owned(),
        TranscriptRow::Truncated => "· (older rows omitted)".to_owned(),
    })
}

pub async fn log(out: &Out, host: Option<&str>, args: LogArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let since = args.since.as_deref().map(parse_key).transpose()?;
    let mut connection = crate::connect(&host).await?;
    let row = resolve(&mut connection, &args.target).await?;
    let node = match &args.agent {
        Some(agent) => wire::NodeAddress {
            tree_id: row.node.tree_id.clone(),
            agent_id: agent.clone(),
        },
        None => row.node.clone(),
    };
    let mut view = connection
        .attach(&node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))?;
    if args.full || since.is_some() {
        let reached = |view: &View| {
            since.is_some_and(|since| view.rows().next().is_some_and(|row| row.key <= since))
        };
        connection
            .older(&mut view, &reached)
            .await
            .map_err(|error| Failure::from_error("read older history", &error))?;
    }
    let rows: Vec<Row> = match since {
        Some(since) => view.rows().filter(|row| row.key > since).cloned().collect(),
        None if args.full => view.rows().cloned().collect(),
        None => view.last_turn().into_iter().cloned().collect(),
    };
    let mut lines = Vec::new();
    let mut printed = HashSet::new();
    for mut row in rows {
        if args.full
            && row.truncated.is_some()
            && let Ok(text) = connection.row_text(&view, row.key).await
        {
            replace_body(&mut row.row, text);
            row.truncated = None;
        }
        printed.insert(key_text(row.key));
        if out.json {
            lines.push(row_object(&row).to_string());
        } else if let Some(text) = row_text(&row.row, args.full) {
            lines.push(text);
        }
    }
    print_capped(out, &lines, args.max_bytes);
    if !args.follow {
        connection.close().await;
        return Ok(Exit::Completed);
    }
    follow(out, &mut connection, &mut view, printed, args.full).await
}

/// `log -f`: tool lines as they appear, the other rows of each turn once
/// the session goes idle. Runs until the connection ends.
async fn follow(
    out: &Out,
    connection: &mut Connection,
    view: &mut View,
    mut printed: HashSet<String>,
    full: bool,
) -> Result<Exit, Failure> {
    let mut calls: HashSet<String> = view
        .rows()
        .filter_map(|row| match &row.row {
            TranscriptRow::Tool(tool) => Some(tool.call_id.clone()),
            _ => None,
        })
        .collect();
    loop {
        let mut live = |view: &View| {
            for row in view.last_turn() {
                if let TranscriptRow::Tool(tool) = &row.row
                    && calls.insert(tool.call_id.clone())
                {
                    printed.insert(key_text(row.key));
                    if out.json {
                        out.object(&row_object(row));
                    } else {
                        out.line(&format!("· {}", tool_summary(tool)));
                    }
                }
            }
        };
        connection
            .follow(view, Until::Idle, None, &mut live)
            .await
            .map_err(|error| Failure::from_error("follow the session", &error))?;
        for row in view.rows() {
            if matches!(row.row, TranscriptRow::Tool(_)) || !printed.insert(key_text(row.key)) {
                continue;
            }
            if out.json {
                out.object(&row_object(row));
            } else if let Some(text) = row_text(&row.row, full) {
                out.line(&text);
            }
        }
    }
}

fn replace_body(row: &mut TranscriptRow, text: String) {
    match row {
        TranscriptRow::User { text: body, .. }
        | TranscriptRow::Steer { text: body, .. }
        | TranscriptRow::Assistant { text: body } => *body = text,
        TranscriptRow::Thinking(thinking) => thinking.text = text,
        TranscriptRow::Tool(tool) => tool.detail = Some(text),
        TranscriptRow::Notice(notice) => notice.text = text,
        _ => {}
    }
}

/// Prints `lines`, keeping only the last `max` bytes at a line boundary.
fn print_capped(out: &Out, lines: &[String], max: Option<usize>) {
    let total: usize = lines.iter().map(|line| line.len() + 1).sum();
    let Some(max) = max.filter(|max| total > *max) else {
        for line in lines {
            out.line(line);
        }
        return;
    };
    let mut kept = 0;
    let start = lines
        .iter()
        .rposition(|line| {
            kept += line.len() + 1;
            kept > max
        })
        .map_or(0, |at| at + 1);
    let omitted: usize = lines[..start].iter().map(|line| line.len() + 1).sum();
    if out.json {
        out.object(&json!({"type": "omitted", "bytes": omitted}));
    } else {
        out.line(&format!(
            "· ({omitted} earlier bytes omitted; raise --max-bytes)"
        ));
    }
    for line in &lines[start..] {
        out.line(line);
    }
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::views::transcript::{Lane, RowKey};

    use super::{key_text, parse_key};

    #[test]
    fn row_keys_round_trip_exactly_above_2_pow_53() {
        let key = RowKey::new((1 << 63) + 1, Lane::Product, 7);
        assert_eq!(key_text(key), "9223372036854775809:product:7");
        assert!(matches!(parse_key(&key_text(key)), Ok(parsed) if parsed == key));
        for bad in ["1:runtime", "1:other:0", "x:runtime:0", "1:runtime:0:0"] {
            assert!(parse_key(bad).is_err(), "{bad}");
        }
    }
}
