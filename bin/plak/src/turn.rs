//! Commands that prompt sessions and read their turns.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::{IsTerminal as _, Read as _};
use std::path::PathBuf;
use std::time::Duration;

use clap::Args;
use plak_client::session::{
    Finished, Mode, NewProjectSession, NewSession, Outcome, Row, Sent, Settled, Until, View,
};
use plak_client::{Connection, Error};
use plakd_wire_types::intent::DraftImage;
use plakd_wire_types::notice_remedy::NoticeRemedy;
use plakd_wire_types::observation::TurnPhase;
use plakd_wire_types::views::transcript::{Lane, NoticeRow, PROMPT_WAITING, RowKey, TranscriptRow};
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
    /// The session's title.
    #[arg(long)]
    pub title: Option<String>,
    /// Creation is idempotent on this UUID.
    #[arg(long, value_name = "UUID")]
    pub request_id: Option<uuid::Uuid>,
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
    /// Stop waiting after this long, without asking the session to stop.
    #[arg(long, value_parser = crate::duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
    /// Return once the turn is admitted or the prompt refused.
    #[arg(long, conflicts_with = "rm")]
    pub detach: bool,
    /// Delete the session after the turn ends, however it ends.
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
    /// Queue a follow-up behind the running turn. Without it or --steer, a
    /// busy session is refused before anything is sent.
    #[arg(long, conflicts_with = "steer")]
    pub queue: bool,
    /// Steer the running turn.
    #[arg(long)]
    pub steer: bool,
    /// Attach an image (PNG, JPEG, GIF or WebP).
    #[arg(long, value_name = "FILE")]
    pub image: Vec<PathBuf>,
    /// Stop waiting after this long, without asking the session to stop.
    #[arg(long, value_parser = crate::duration, value_name = "DUR")]
    pub timeout: Option<Duration>,
    /// Return once the turn is admitted or the prompt refused.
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

pub fn images(paths: &[PathBuf]) -> Result<Vec<DraftImage>, Failure> {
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
pub async fn create(connection: &mut Connection, args: &NewArgs) -> Result<Created, Failure> {
    let defaults = connection.host().config.clone();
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
    create_with(connection, args, Placement::Workspace(workspace)).await
}

/// Creates a session of stored project `project_id` from the arguments and the
/// host's defaults. When `project_has_profile` is true and neither `profile`
/// nor `template` is given, the project's default profile wins over the host's.
pub async fn create_project(
    connection: &mut Connection,
    args: &NewArgs,
    project_id: String,
    project_has_profile: bool,
) -> Result<Created, Failure> {
    create_with(
        connection,
        args,
        Placement::Project {
            id: project_id,
            has_profile: project_has_profile,
        },
    )
    .await
}

enum Placement {
    Workspace(String),
    Project { id: String, has_profile: bool },
}

async fn create_with(
    connection: &mut Connection,
    args: &NewArgs,
    placement: Placement,
) -> Result<Created, Failure> {
    let defaults = connection.host().config.clone();
    let machine = args.machine.clone().or(defaults.machine).ok_or_else(|| {
        Failure::usage("no machine given").hint("--machine NAME, or set one with plak host add")
    })?;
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
    let request_id = args.request_id.unwrap_or_else(uuid::Uuid::new_v4);
    let project_profile = matches!(
        placement,
        Placement::Project {
            has_profile: true,
            ..
        }
    );
    let profile = if args.template.is_some() {
        None
    } else if args.profile.is_some() {
        args.profile.clone()
    } else if project_profile {
        None
    } else {
        defaults.profile
    };
    let runner = connection.runner(&machine).await.map_err(|error| {
        let failure = Failure::from_error("find the machine", &error);
        match error {
            Error::Config(_) => failure.hint("plak machines"),
            _ => failure,
        }
    })?;
    let created = match placement {
        Placement::Workspace(workspace) => {
            connection
                .create(NewSession {
                    request_id: request_id.to_string(),
                    runner,
                    workspace,
                    profile: profile.clone(),
                    template: args.template.clone(),
                    model,
                    accounts,
                })
                .await
        }
        Placement::Project { id: project, .. } => {
            connection
                .create_project(NewProjectSession {
                    request_id: request_id.to_string(),
                    runner,
                    project,
                    profile: profile.clone(),
                    template: args.template.clone(),
                    model,
                    accounts,
                })
                .await
        }
    };
    let (session, node) = created.map_err(|error| {
        Failure::after_send("create the session", &error).with_create_id(request_id)
    })?;
    // Creation takes no title; the session is renamed once it exists.
    if let Some(title) = &args.title {
        connection
            .call(wire::Op::RenameSession {
                session: session.clone(),
                title: Some(title.clone()),
            })
            .await
            .map_err(|error| {
                Failure::after_send(&format!("title session {session}"), &error)
                    .with_create_id(request_id)
            })?;
    }
    Ok(Created {
        session,
        node,
        machine,
        profile,
    })
}

/// A session `create` made.
pub struct Created {
    pub session: String,
    pub node: wire::NodeAddress,
    pub machine: String,
    /// The profile it runs as; none for an inline template.
    pub profile: Option<String>,
}

pub async fn run(out: &Out, host: Option<&str>, args: RunArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let text = prompt_text(args.prompt.as_deref())?;
    let images = images(&args.image)?;
    let mut connection = crate::connect(&host).await?;
    let created = create(&mut connection, &args.new).await?;
    let session = created.session;
    if out.json {
        out.object(&json!({"type": "session", "session": session,
            "machine": created.machine, "profile": created.profile}));
    } else {
        out.note(&format!("session {session}"));
    }
    let started = Instant::now();
    let mut view = crate::attach(&mut connection, &created.node).await?;
    let sent = submit(
        &mut connection,
        &mut view,
        &session,
        Mode::Prompt,
        text,
        images,
    )
    .await?;
    if args.detach {
        return detach(
            &mut connection,
            &mut view,
            &session,
            sent,
            args.timeout,
            out,
        )
        .await;
    }
    let finished = finish(
        out,
        &mut connection,
        &mut view,
        &session,
        Some(sent),
        args.timeout,
    )
    .await?;
    let ended = matches!(finished.outcome, Outcome::Ended { .. });
    let result = conclude(
        out,
        &mut connection,
        &mut view,
        &session,
        finished,
        args.timeout,
        started,
    )
    .await;
    if args.rm && ended {
        let deleted =
            crate::directory::delete(&mut connection, &session, Some(Duration::from_secs(30)))
                .await;
        match (deleted, result) {
            (Ok(()), result) => {
                out.note(&format!("deleted {session}"));
                return result;
            }
            (Err(error), Ok(_)) => return Err(Failure::after_send("delete the session", &error)),
            (Err(error), Err(mut failure)) => {
                let _ = write!(failure.message, "; deletion was not confirmed: {error}");
                return Err(failure);
            }
        }
    }
    result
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
    let mut view = crate::attach(&mut connection, &row.node).await?;
    let mode = match (args.queue, args.steer) {
        (true, _) => Mode::FollowUp,
        (_, true) => Mode::Steer,
        _ => Mode::Prompt,
    };
    refuse_busy(&view, mode, &row.session)?;
    let sent = submit(&mut connection, &mut view, &row.session, mode, text, images).await?;
    if args.detach {
        return detach(
            &mut connection,
            &mut view,
            &row.session,
            sent,
            args.timeout,
            out,
        )
        .await;
    }
    let finished = finish(
        out,
        &mut connection,
        &mut view,
        &row.session,
        Some(sent),
        args.timeout,
    )
    .await?;
    conclude(
        out,
        &mut connection,
        &mut view,
        &row.session,
        finished,
        args.timeout,
        started,
    )
    .await
}

pub async fn wait(out: &Out, host: Option<&str>, args: WaitArgs) -> Result<Exit, Failure> {
    let (mut connection, row) = crate::session(host, &args.target).await?;
    let started = Instant::now();
    let mut view = crate::attach(&mut connection, &row.node).await?;
    if view.idle() {
        let finished = connection
            .last_turn(&mut view)
            .await
            .map_err(|error| Failure::from_error("read older history", &error))?;
        return conclude(
            out,
            &mut connection,
            &mut view,
            &row.session,
            finished,
            None,
            started,
        )
        .await;
    }
    let finished = finish(
        out,
        &mut connection,
        &mut view,
        &row.session,
        None,
        args.timeout,
    )
    .await?;
    conclude(
        out,
        &mut connection,
        &mut view,
        &row.session,
        finished,
        args.timeout,
        started,
    )
    .await
}

/// A plain prompt starts a turn; the session refuses it while one runs, so
/// it is refused here before anything is sent.
pub fn refuse_busy(view: &View, mode: Mode, session: &str) -> Result<(), Failure> {
    if mode != Mode::Prompt || view.busy == Some(false) {
        return Ok(());
    }
    Err(Failure {
        refusal: Some("busy".to_owned()),
        ..Failure::new(
            Exit::Refused,
            format!("session {session} is busy; nothing was sent"),
        )
        .hint(format!(
            "plak send {session} --queue PROMPT, or plak send {session} --steer PROMPT"
        ))
    })
}

/// Sends the draft once. A connection lost once it may have left exits 7.
pub async fn submit(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    mode: Mode,
    text: String,
    images: Vec<DraftImage>,
) -> Result<Sent, Failure> {
    connection
        .submit(view, mode, text, images)
        .await
        .map_err(|error| unknown_hint(Failure::from_error("send the prompt", &error), session))
}

/// Points an outcome-unknown failure at the transcript.
fn unknown_hint(failure: Failure, session: &str) -> Failure {
    if failure.exit == Exit::Unknown {
        failure.hint(format!("plak log {session}"))
    } else {
        failure
    }
}

/// A connection lost while waiting on a delivered prompt: its outcome is
/// unknown, and it must not be sent again.
fn lost(error: &Error, session: &str, delivered: bool) -> Failure {
    let failure = Failure::from_error("wait for the turn", error);
    if delivered {
        return Failure::new(
            Exit::Unknown,
            format!(
                "{}; the prompt was delivered: do not resend it",
                failure.message
            ),
        )
        .hint(format!("plak log {session}"));
    }
    unknown_hint(failure, session)
}

/// `--detach`: returns once the prompt's turn is admitted, or refused.
async fn detach(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    sent: Sent,
    timeout: Option<Duration>,
    out: &Out,
) -> Result<Exit, Failure> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let finished = await_turn(
        connection,
        view,
        session,
        Some((sent, Until::Admitted)),
        deadline,
        &mut warns(out, session),
    )
    .await?;
    let (name, exit) = verdict(&finished.outcome);
    // A turn that already ended was admitted.
    if exit == Exit::Completed || matches!(finished.outcome, Outcome::Ended { .. }) {
        if out.json {
            out.object(&json!({"type": "accepted", "session": session}));
        } else {
            out.answer(session);
        }
        return Ok(Exit::Completed);
    }
    if out.json {
        out.object(&json!({"type": "result", "session": session, "outcome": name}));
    }
    Err(failure(&finished.outcome, session, timeout))
}

/// The session the target names.
pub async fn resolve(
    connection: &mut Connection,
    target: &Target,
) -> Result<plakd_wire_types::v14::SessionRow, Failure> {
    let name = target.name()?;
    connection.resolve(name).await.map_err(|error| {
        let failure = Failure::from_error("find the session", &error);
        match (error, name) {
            (Error::Config(_), "@last") => failure.hint("plak run PROMPT"),
            (Error::Config(_), _) => failure.hint("plak ls --all"),
            _ => failure,
        }
    })
}

/// An outcome's name and exit code.
pub fn verdict(outcome: &Outcome) -> (&'static str, Exit) {
    match outcome {
        Outcome::Admitted => ("admitted", Exit::Completed),
        Outcome::Ended { phase, .. } => match phase {
            TurnPhase::Completed => ("completed", Exit::Completed),
            TurnPhase::Cancelled => ("cancelled", Exit::Interrupted),
            TurnPhase::Refused => ("refused", Exit::Refused),
            TurnPhase::Failed => ("failed", Exit::TurnError),
            TurnPhase::RecoveryRequired => ("recovery_required", Exit::TurnError),
            TurnPhase::Unresolved | TurnPhase::Admitted => ("unresolved", Exit::TurnError),
        },
        Outcome::Rejected(_) => ("rejected", Exit::Refused),
        Outcome::Withdrawn => ("withdrawn", Exit::Interrupted),
        Outcome::Unknown(_) => ("unknown", Exit::Unknown),
        Outcome::Deadline => ("timeout", Exit::Timeout),
    }
}

/// The failure line for an outcome that did not complete.
pub fn failure(outcome: &Outcome, session: &str, timeout: Option<Duration>) -> Failure {
    let (name, exit) = verdict(outcome);
    let message = match outcome {
        Outcome::Deadline => {
            let waited = timeout.unwrap_or_default().as_secs();
            return Failure::new(
                exit,
                format!("timed out after {waited}s; session {session} was not asked to stop"),
            )
            .hint(format!("plak wait {session}"));
        }
        Outcome::Rejected(notice) => format!("the session refused the prompt: {notice}"),
        Outcome::Withdrawn => "the prompt was withdrawn before it started".to_owned(),
        Outcome::Unknown(why) => {
            format!("the prompt was delivered, but its outcome is unknown: {why}; do not resend it")
        }
        Outcome::Ended {
            phase,
            model_error_kind,
            seen,
        } => {
            let mut message = match phase {
                TurnPhase::Cancelled => "the turn was interrupted",
                TurnPhase::Refused => "the session refused the turn",
                TurnPhase::RecoveryRequired => "the turn ended needing recovery",
                TurnPhase::Failed => "the turn failed",
                TurnPhase::Completed | TurnPhase::Admitted | TurnPhase::Unresolved => {
                    "the turn's outcome is unresolved"
                }
            }
            .to_owned();
            if let Some(kind) = model_error_kind {
                let _ = write!(message, " ({kind})");
            }
            if !seen {
                message.push_str(", as its transcript shows");
            }
            message
        }
        Outcome::Admitted => String::new(),
    };
    let refusal = match outcome {
        Outcome::Rejected(_) => Some("prompt_not_admitted".to_owned()),
        _ => (exit == Exit::Refused).then(|| name.to_owned()),
    };
    Failure {
        refusal,
        ..Failure::new(exit, message).hint(format!("plak log {session}"))
    }
}

/// Waits for the prompt's turn to end, or for the session to go idle when
/// no prompt was sent, then reports it.
async fn finish(
    out: &Out,
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    sent: Option<Sent>,
    timeout: Option<Duration>,
) -> Result<Finished, Failure> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    // Progress shows only what appears after the wait begins: the rows
    // already held fill `shown` as printing them would.
    let mut shown = HashSet::new();
    for row in view.rows() {
        progress_line(&row.row, &mut shown);
    }
    let mut waiting = false;
    let mut warn = warns(out, session);
    let mut progress = |view: &View| {
        warn(view);
        if out.progress && !out.json {
            for row in view.rows() {
                if let Some(line) = progress_line(&row.row, &mut shown) {
                    out.note(&line);
                }
            }
            if view.queued.is_some() && !waiting {
                out.note("· waiting for an account slot");
            }
            waiting = view.queued.is_some();
        }
    };
    let sent = sent.map(|sent| (sent, Until::Ended));
    let finished = await_turn(connection, view, session, sent, deadline, &mut progress).await?;
    Ok(finished)
}

/// Tells why a prompt waits to start, once for each reason: nothing else
/// comes until somebody does something about it.
fn warns(out: &Out, session: &str) -> impl FnMut(&View) {
    let mut told = None;
    move |view| {
        let notice = view.waiting();
        if let Some(notice) = notice.filter(|notice| told.as_ref() != Some(*notice)) {
            out.warn(&waits(notice, session));
            told = Some(notice.clone());
        }
    }
}

/// Why the prompt that `notice` is about waits, and what ends that.
pub fn waits(notice: &NoticeRow, session: &str) -> String {
    let reason = notice.waiting().unwrap_or(&notice.text);
    let login = match &notice.remedy {
        Some(NoticeRemedy::Login { account }) => account.account(),
        _ => None,
    };
    let withdraw = format!("plak interrupt {session}");
    // The host hears of a sign-in from the app, but not of that command.
    let help = login.map(|account| {
        format!(
            "a sign-in from the app, or plak-gateway login {account} on the gateway's machine \
             and then {withdraw} and the prompt again"
        )
    });
    format!(
        "{PROMPT_WAITING}: {reason}; plak keeps retrying; try: {}",
        help.unwrap_or(withdraw)
    )
}

/// Waits until `sent` is admitted or its turn ends, as `until` says, or
/// for the session to go idle when no prompt was sent. A connection lost
/// for good after a prompt was delivered leaves its outcome unknown.
/// `progress` sees the view now and after each frame.
pub async fn await_turn(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    sent: Option<(Sent, Until)>,
    deadline: Option<Instant>,
    progress: &mut dyn FnMut(&View),
) -> Result<Finished, Failure> {
    let delivered = sent.is_some();
    progress(view);
    connection
        .wait(view, sent, deadline, progress)
        .await
        .map_err(|error| lost(&error, session, delivered))
}

/// Prints the turn's answer, and in JSON mode its rows and result, then
/// maps its outcome to an exit code.
async fn conclude(
    out: &Out,
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    finished: Finished,
    timeout: Option<Duration>,
    started: Instant,
) -> Result<Exit, Failure> {
    let (name, exit) = verdict(&finished.outcome);
    if finished.outcome == Outcome::Deadline {
        if out.json {
            out.object(
                &json!({"type": "result", "session": session, "outcome": name,
                "duration_ms": duration_ms(started)}),
            );
        }
        return Err(failure(&finished.outcome, session, timeout));
    }
    let Settled { rows, text, unread } = connection.settle(view, &finished).await;
    if out.json {
        for row in &rows {
            out.object(&row_object(row));
        }
        out.object(
            &json!({"type": "result", "session": session, "outcome": name,
            "text": text, "answer_error": unread,
            "duration_ms": duration_ms(started)}),
        );
    } else {
        if let Some(text) = &text {
            out.answer(text);
        }
        out.note(&format!(
            "session {session} {name} in {:.1}s",
            started.elapsed().as_secs_f64()
        ));
    }
    match (exit, unread) {
        (Exit::Completed, None) => Ok(exit),
        (Exit::Completed, Some(unread)) => {
            out.warn(&format!(
                "the turn completed, but {unread}; try: plak log {session}"
            ));
            Ok(exit)
        }
        (_, unread) => {
            let mut failure = failure(&finished.outcome, session, timeout);
            if let Some(unread) = unread {
                let _ = write!(failure.message, "; {unread}");
            }
            Err(failure)
        }
    }
}

fn duration_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// A row key as `anchor:lane:ordinal`.
pub fn key_text(key: RowKey) -> String {
    let lane = match key.lane {
        Lane::Runtime => "runtime",
        Lane::Product => "product",
    };
    format!("{}:{lane}:{}", key.anchor, key.ordinal)
}

pub fn parse_key(text: &str) -> Result<RowKey, Failure> {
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
pub fn row_text(row: &TranscriptRow, full: bool) -> Option<String> {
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

/// Which rows a transcript read takes.
#[derive(Clone, Copy)]
pub enum Range {
    /// The last turn.
    Last,
    /// Every row.
    All,
    /// The rows after a key.
    Since(RowKey),
}

/// Attaches the session's root, or its agent `agent`, and takes the rows
/// `range` names, older pages included. Rows the page cut stay cut; read
/// them with [`Connection::whole`].
pub async fn read(
    connection: &mut Connection,
    session: &plakd_wire_types::v14::SessionRow,
    agent: Option<&str>,
    range: Range,
) -> Result<(View, Vec<Row>), Failure> {
    let node = match agent {
        Some(agent) => wire::NodeAddress {
            tree_id: session.node.tree_id.clone(),
            agent_id: agent.to_owned(),
        },
        None => session.node.clone(),
    };
    let mut view = crate::attach(connection, &node).await?;
    {
        let reached = |view: &View| match range {
            Range::Last => view.last_prompt().is_some(),
            Range::Since(since) => view.rows().next().is_some_and(|row| row.key <= since),
            Range::All => false,
        };
        connection
            .older(&mut view, &reached)
            .await
            .map_err(|error| Failure::from_error("read older history", &error))?;
    }
    let rows: Vec<Row> = match range {
        Range::Since(since) => view.rows().filter(|row| row.key > since).cloned().collect(),
        Range::All => view.rows().cloned().collect(),
        Range::Last => view.turn(view.last_prompt()).into_iter().cloned().collect(),
    };
    Ok((view, rows))
}

pub async fn log(out: &Out, host: Option<&str>, args: LogArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let since = args.since.as_deref().map(parse_key).transpose()?;
    let mut connection = crate::connect(&host).await?;
    let row = resolve(&mut connection, &args.target).await?;
    let range = match since {
        Some(since) => Range::Since(since),
        None if args.full => Range::All,
        None => Range::Last,
    };
    let (mut view, rows) = read(&mut connection, &row, args.agent.as_deref(), range).await?;
    let mut lines = Vec::new();
    for row in rows {
        // A row the page cut is read whole before it is printed.
        let row = connection
            .whole(&mut view, &row)
            .await
            .map_err(|error| Failure::from_error("read a row", &error))?;
        if out.json {
            lines.push(row_object(&row).to_string());
        } else if let Some(text) = row_text(&row.row, args.full) {
            lines.push(text);
        }
    }
    print_capped(out, &lines, args.max_bytes);
    if !args.follow {
        return Ok(Exit::Completed);
    }
    follow(out, &mut connection, &mut view, args.full).await
}

/// `log -f`: tool lines as they appear and each time their state moves,
/// the other rows of each turn once the session goes idle. Runs until the
/// connection ends.
async fn follow(
    out: &Out,
    connection: &mut Connection,
    view: &mut View,
    full: bool,
) -> Result<Exit, Failure> {
    let print = |row: &Row| {
        if out.json {
            out.object(&row_object(row));
        } else if let Some(text) = row_text(&row.row, full) {
            out.line(&text);
        }
    };
    // `log` printed the rows its range asked for; the earlier ones stay
    // out of the follow.
    let mut shown = Shown::of(view.rows());
    loop {
        let mut live = |view: &View| {
            for row in view.turn(view.last_prompt()) {
                if matches!(row.row, TranscriptRow::Tool(_)) && shown.fresh(row) {
                    print(row);
                }
            }
        };
        connection
            .wait(view, None, None, &mut live)
            .await
            .map_err(|error| Failure::from_error("follow the session", &error))?;
        for row in view.rows() {
            if shown.fresh(row) {
                print(row);
            }
        }
    }
}

/// What `log -f` has shown: each row by key, and each tool call by the
/// state it showed last, so a call shows again when its state moves.
#[derive(Default)]
struct Shown {
    rows: HashSet<String>,
    calls: HashMap<String, String>,
}

impl Shown {
    /// `rows` counted as shown.
    fn of<'a>(rows: impl IntoIterator<Item = &'a Row>) -> Self {
        let mut shown = Self::default();
        for row in rows {
            shown.fresh(row);
        }
        shown
    }

    /// Whether `row` is new, or a tool call whose state moved since it
    /// showed; either way it counts as shown from now on.
    fn fresh(&mut self, row: &Row) -> bool {
        let new = self.rows.insert(key_text(row.key));
        match &row.row {
            TranscriptRow::Tool(tool) => {
                self.calls
                    .insert(tool.call_id.clone(), tool.state.clone())
                    .as_ref()
                    != Some(&tool.state)
            }
            _ => new,
        }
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
    use plak_client::session::Row;
    use plakd_wire_types::views::transcript::{Lane, RowKey, TranscriptRow};
    use serde_json::json;

    use plak_client::session::Outcome;
    use plakd_wire_types::observation::TurnPhase;

    use super::{Exit, Shown, failure, key_text, parse_key};

    fn row(anchor: u64, row: TranscriptRow) -> Row {
        Row {
            key: RowKey::new(anchor, Lane::Runtime, 0),
            row,
            truncated: None,
            origin: None,
            turn: None,
            caught_up: false,
        }
    }

    /// The rows still say so once the session was recovered.
    #[test]
    fn a_turn_that_needed_a_recovery_is_not_said_to_need_one_still() {
        let ended = Outcome::Ended {
            phase: TurnPhase::RecoveryRequired,
            model_error_kind: None,
            seen: false,
        };
        let failure = failure(&ended, "s", None);
        let said = "the turn ended needing recovery, as its transcript shows";
        assert_eq!(
            (failure.message.as_str(), failure.exit),
            (said, Exit::TurnError)
        );
    }

    fn prompt(anchor: u64, text: &str) -> Row {
        row(
            anchor,
            TranscriptRow::User {
                text: text.to_owned(),
                sent_at_ms: None,
            },
        )
    }

    fn call(anchor: u64, state: &str) -> Result<Row, serde_json::Error> {
        let tool = serde_json::from_value(json!({
            "call_id": "call-1", "name": "exec_command",
            "activity_kind": "process", "state": state,
        }))?;
        Ok(row(anchor, TranscriptRow::Tool(tool)))
    }

    /// `log -f` shows a call again when its state moves, and never a row
    /// it counted shown, an earlier turn's prompt among them.
    #[test]
    fn follow_shows_each_state_of_a_call_and_each_row_once() -> Result<(), serde_json::Error> {
        let mut shown = Shown::of(&[prompt(1, "earlier"), prompt(5, "now"), call(6, "running")?]);
        assert!(!shown.fresh(&prompt(1, "earlier")));
        assert!(!shown.fresh(&call(6, "running")?));
        assert!(shown.fresh(&call(6, "done:2s")?));
        assert!(!shown.fresh(&call(6, "done:2s")?));
        assert!(shown.fresh(&row(
            7,
            TranscriptRow::Assistant {
                text: "ok".to_owned()
            }
        )));
        assert!(!shown.fresh(&prompt(5, "now")));
        Ok(())
    }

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
