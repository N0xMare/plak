//! Commands that read or change one session: its state, its controls, its
//! queue and its agent tree.

use std::fmt::Write as _;
use std::time::Duration;

use clap::{Args, Subcommand};
use plak_client::Connection;
use plak_client::session::{Outcome, View};
use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::observation::QueueItem;
use plakd_wire_types::v14::{SessionRow, TimingPhase, TurnTiming, UsageTotals};
use plakd_wire_types::views::TreeView;
use plakd_wire_types::wire;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::turn::{NewArgs, one_line, tag};
use crate::{Exit, Failure, Out, Target};

/// How long `queue` waits for the queue snapshot the host sends with an
/// attach when the attach itself did not carry it.
const QUEUE_WAIT: Duration = Duration::from_secs(10);

/// How long `interrupt` waits for the interrupted root turn to end.
const INTERRUPT_WAIT: Duration = Duration::from_secs(30);

#[derive(Args)]
pub struct ShowArgs {
    #[command(flatten)]
    pub target: Target,
    /// Print when each phase of each agent's last finished turn happened.
    #[arg(long)]
    pub timing: bool,
}

#[derive(Args)]
pub struct RenameArgs {
    #[command(flatten)]
    pub target: Target,
    /// The new title; none clears it.
    #[arg(long, short)]
    pub title: Option<String>,
}

#[derive(Args)]
pub struct ArchiveArgs {
    #[command(flatten)]
    pub target: Target,
    /// Restore an archived session.
    #[arg(long)]
    pub undo: bool,
}

#[derive(Args)]
pub struct QueueArgs {
    #[command(flatten)]
    pub target: Target,
    #[command(subcommand)]
    pub action: Option<QueueAction>,
}

#[derive(Subcommand)]
pub enum QueueAction {
    /// List queued prompts (the default).
    Ls,
    /// Replace a queued prompt's text.
    Edit { id: String, text: String },
    /// Move a queued prompt to a position, counting from 1.
    Mv { id: String, position: usize },
    /// Remove a queued prompt.
    Rm { id: String },
    /// Send a queued prompt now.
    SendNow { id: String },
}

#[derive(Args)]
pub struct AgentsArgs {
    #[command(flatten)]
    pub target: Target,
    #[command(subcommand)]
    pub action: Option<AgentAction>,
}

#[derive(Subcommand)]
pub enum AgentAction {
    /// Interrupt an agent's turn.
    Interrupt { node: String },
    /// Close an agent and its subtree.
    Close { node: String },
    /// Send a message; the hosted host delivers mail only to the root.
    Mail {
        node: String,
        message: String,
        /// Steer the running turn instead of queueing.
        #[arg(long)]
        urgent: bool,
    },
}

/// Connects, finds the target session and attaches its root.
async fn attached(
    host: Option<&str>,
    target: &Target,
) -> Result<(Connection, SessionRow, View), Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let row = crate::turn::resolve(&mut connection, target).await?;
    let view = connection
        .attach(&row.node)
        .await
        .map_err(|error| Failure::from_error("attach the session", &error))?;
    Ok((connection, row, view))
}

/// Prints `{"type": kind, "session": session}` or the line `verb session`.
fn done(out: &Out, kind: &str, verb: &str, session: &str) -> Exit {
    if out.json {
        out.object(&json!({"type": kind, "session": session}));
    } else {
        out.line(&format!("{verb} {session}"));
    }
    Exit::Completed
}

/// Sends the target session the operation `op` builds; returns its ID.
async fn session_op(
    host: Option<&str>,
    target: &Target,
    what: &str,
    op: impl FnOnce(String) -> wire::Op,
) -> Result<String, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let row = crate::turn::resolve(&mut connection, target).await?;
    connection
        .call(op(row.session.clone()))
        .await
        .map_err(|error| Failure::from_error(what, &error))?;
    Ok(row.session)
}

/// Sends the target session's root `intent`; returns the session's ID.
async fn session_intent(
    host: Option<&str>,
    target: &Target,
    what: &str,
    intent: SessionIntent,
) -> Result<String, Failure> {
    let (mut connection, row, view) = attached(host, target).await?;
    connection
        .control(&view, intent)
        .await
        .map_err(|error| Failure::from_error(what, &error))?;
    Ok(row.session)
}

pub async fn new(out: &Out, host: Option<&str>, args: NewArgs) -> Result<Exit, Failure> {
    let host = crate::host(host)?;
    let mut connection = crate::connect(&host).await?;
    let created = crate::turn::create(&mut connection, &args).await?;
    if out.json {
        out.object(&json!({"type": "session", "session": created.session,
            "machine": created.machine, "profile": created.profile}));
    } else {
        out.answer(&created.session);
    }
    Ok(Exit::Completed)
}

pub async fn show(out: &Out, host: Option<&str>, args: ShowArgs) -> Result<Exit, Failure> {
    let (mut connection, row, mut view) = attached(host, &args.target).await?;
    if args.timing {
        timing(out, &row.session, &view);
        return Ok(Exit::Completed);
    }
    let tree = connection
        .topology(&mut view)
        .await
        .map_err(|error| Failure::from_error("read the agent tree", &error))?;
    // An idle session has nothing queued; a busy one's queue arrives only
    // with its next commit, so it may be unknown.
    let queue = match (&view.queue, view.busy) {
        (Some((items, _)), _) => Some(items.as_slice()),
        (None, Some(false)) => Some(&[][..]),
        (None, _) => None,
    };
    if out.json {
        let mut object = crate::directory::row_object(&row);
        object["type"] = "session".into();
        object["busy"] = view.busy.into();
        object["waiting_for_slot"] = view.queued.is_some().into();
        object["usage"] = json!(view.session_usage.as_ref().map(|usage| usage.total));
        object["queue"] =
            json!(queue.map(|items| items.iter().map(queue_object).collect::<Vec<_>>()));
        object["agents"] = tree
            .nodes
            .iter()
            .map(|node| agent_object(node, agent_usage(&view, &node.agent_id)))
            .collect();
        out.object(&object);
        return Ok(Exit::Completed);
    }
    let state = match (view.busy, &view.queued) {
        (Some(true), Some(_)) => "busy, waiting for an account slot",
        (Some(true), None) => "busy",
        _ => "idle",
    };
    out.line(&format!(
        "session {}  {state}{}",
        row.session,
        row.title
            .as_ref()
            .map_or_else(String::new, |title| format!("  {title}"))
    ));
    out.line(&format!(
        "machine {}  workspace {}  profile {}",
        row.runner.name,
        row.workspace,
        row.profile.as_deref().unwrap_or("-")
    ));
    if let Some(usage) = &view.session_usage {
        out.line(&format!("usage {}", usage_text(&usage.total)));
    }
    if let Some(items) = queue.filter(|items| !items.is_empty()) {
        out.line(&format!("queue {}", items.len()));
        for (at, item) in items.iter().enumerate() {
            out.line(&format!("  {}", queue_line(at, item)));
        }
    }
    out.line(&format!("agents {}", tree.nodes.len()));
    for node in &tree.nodes {
        out.line(&format!(
            "  {}",
            agent_line(node, agent_usage(&view, &node.agent_id))
        ));
    }
    Ok(Exit::Completed)
}

pub async fn interrupt(out: &Out, host: Option<&str>, target: Target) -> Result<Exit, Failure> {
    let (mut connection, row, mut view) = attached(host, &target).await?;
    connection
        .control(&view, SessionIntent::Interrupt)
        .await
        .map_err(|error| Failure::from_error("interrupt the turn", &error))?;
    until_idle(&mut connection, &mut view, &row.session, "interrupt").await?;
    Ok(done(out, "interrupted", "interrupted", &row.session))
}

/// Waits up to [`INTERRUPT_WAIT`] for a root sent an interrupt or a stop to
/// read idle. The host answers once the tree queued the control, before
/// the line has stopped the turn's runner work.
pub async fn until_idle(
    connection: &mut Connection,
    view: &mut View,
    session: &str,
    control: &str,
) -> Result<(), Failure> {
    if view.busy != Some(true) {
        return Ok(());
    }
    let deadline = Instant::now() + INTERRUPT_WAIT;
    let finished = connection
        .wait_idle(view, Some(deadline), &mut |_| {})
        .await
        .map_err(|error| Failure::from_error("wait for the turn to end", &error))?;
    if finished.outcome == Outcome::Deadline {
        return Err(Failure::new(
            Exit::Timeout,
            format!(
                "{control} sent; session {session} is still busy after {}s",
                INTERRUPT_WAIT.as_secs()
            ),
        )
        .hint(format!("plak wait {session}")));
    }
    Ok(())
}

pub async fn stop(out: &Out, host: Option<&str>, target: Target) -> Result<Exit, Failure> {
    let session = session_op(host, &target, "stop the session", |session| {
        wire::Op::StopSession { session }
    })
    .await?;
    Ok(done(out, "stopped", "stopped", &session))
}

pub async fn compact(out: &Out, host: Option<&str>, target: Target) -> Result<Exit, Failure> {
    let session =
        session_intent(host, &target, "compact the session", SessionIntent::Compact).await?;
    Ok(done(out, "compacting", "compacting", &session))
}

pub async fn fork(out: &Out, host: Option<&str>, target: Target) -> Result<Exit, Failure> {
    let (mut connection, row, view) = attached(host, &target).await?;
    let node = connection
        .fork(&view)
        .await
        .map_err(|error| Failure::from_error("fork the session", &error))?;
    // The fork answers its node; the directory names its session.
    let fork = connection
        .sessions(true)
        .await
        .map_err(|error| Failure::from_error("list sessions", &error))?
        .into_iter()
        .find(|row| row.node.tree_id == node.tree_id)
        .map_or(node.tree_id, |row| row.session);
    if out.json {
        out.object(&json!({"type": "forked", "session": row.session, "fork": fork}));
    } else {
        out.answer(&fork);
    }
    Ok(Exit::Completed)
}

pub async fn rename(out: &Out, host: Option<&str>, args: RenameArgs) -> Result<Exit, Failure> {
    let title = args.title;
    let session = session_op(host, &args.target, "rename the session", |session| {
        wire::Op::RenameSession { session, title }
    })
    .await?;
    Ok(done(out, "renamed", "renamed", &session))
}

pub async fn archive(out: &Out, host: Option<&str>, args: ArchiveArgs) -> Result<Exit, Failure> {
    let archived = !args.undo;
    let session = session_op(host, &args.target, "archive the session", |session| {
        wire::Op::ArchiveSession { session, archived }
    })
    .await?;
    Ok(if archived {
        done(out, "archived", "archived", &session)
    } else {
        done(out, "unarchived", "restored", &session)
    })
}

fn queue_object(item: &QueueItem) -> Value {
    json!({"id": item.id, "revision": item.revision, "text": item.text,
        "images": item.images.len(), "rejected": item.rejected})
}

fn queue_line(at: usize, item: &QueueItem) -> String {
    let rejected = if item.rejected { " rejected" } else { "" };
    format!(
        "{}  {}{rejected}  {}",
        at + 1,
        item.id,
        one_line(&item.text, 100)
    )
}

/// The queued item `id` names: an exact ID or a unique prefix.
fn queued<'a>(items: &'a [QueueItem], id: &str, session: &str) -> Result<&'a QueueItem, Failure> {
    let matches: Vec<&QueueItem> = items
        .iter()
        .filter(|item| item.id.starts_with(id))
        .collect();
    if let Some(exact) = matches.iter().find(|item| item.id == id) {
        return Ok(exact);
    }
    match matches.as_slice() {
        [item] => Ok(item),
        [] => Err(Failure::usage(format!("no queued prompt matches {id}"))
            .hint(format!("plak queue {session}"))),
        _ => Err(Failure::usage(format!(
            "{} queued prompts match {id}; give more of the ID",
            matches.len()
        ))),
    }
}

pub async fn queue(out: &Out, host: Option<&str>, args: QueueArgs) -> Result<Exit, Failure> {
    let (mut connection, row, mut view) = attached(host, &args.target).await?;
    // The host sends the session's queue, empty or not, with the attach.
    if view.queue.is_none() {
        connection
            .observe(
                &mut view,
                Instant::now() + QUEUE_WAIT,
                "the queue",
                &mut |observed| {
                    matches!(observed, SessionObservation::QueueSnapshot { .. }).then_some(())
                },
            )
            .await
            .map_err(|error| Failure::from_error("read the queue", &error))?;
    }
    let items = view
        .queue
        .as_ref()
        .map_or_default(|(items, _)| items.clone());
    let (intent, id, verb) = match args.action.unwrap_or(QueueAction::Ls) {
        QueueAction::Ls => {
            for (at, item) in items.iter().enumerate() {
                if out.json {
                    out.object(&queue_object(item));
                } else {
                    out.line(&queue_line(at, item));
                }
            }
            return Ok(Exit::Completed);
        }
        QueueAction::Edit { id, text } => {
            let item = queued(&items, &id, &row.session)?;
            (
                SessionIntent::EditQueued {
                    id: item.id.clone(),
                    revision: item.revision,
                    text,
                },
                item.id.clone(),
                "edited",
            )
        }
        QueueAction::Mv { id, position } => {
            let item = queued(&items, &id, &row.session)?;
            let new_index = position
                .checked_sub(1)
                .filter(|index| *index < items.len())
                .ok_or_else(|| {
                    Failure::usage(format!(
                        "position {position} is outside the queue of {}",
                        items.len()
                    ))
                })?;
            (
                SessionIntent::MoveQueued {
                    id: item.id.clone(),
                    revision: item.revision,
                    new_index,
                },
                item.id.clone(),
                "moved",
            )
        }
        QueueAction::Rm { id } => {
            let item = queued(&items, &id, &row.session)?;
            (
                SessionIntent::DeleteQueued {
                    id: item.id.clone(),
                    revision: item.revision,
                },
                item.id.clone(),
                "removed",
            )
        }
        QueueAction::SendNow { id } => {
            let item = queued(&items, &id, &row.session)?;
            (
                SessionIntent::SendQueuedNow {
                    id: item.id.clone(),
                    revision: item.revision,
                },
                item.id.clone(),
                "sent",
            )
        }
    };
    let applied = connection
        .edit_queue(&mut view, intent, &id)
        .await
        .map_err(|error| Failure::from_error("edit the queue", &error))?;
    if !applied {
        return Err(Failure {
            refusal: Some("queue_edit_refused".to_owned()),
            ..Failure::new(
                Exit::Refused,
                format!("the host refused the queue edit of {id}: it changed or started"),
            )
            .hint(format!("plak queue {}", row.session))
        });
    }
    if out.json {
        out.object(&json!({"type": "queue_edit", "session": row.session, "id": id, "edit": verb}));
    } else {
        out.line(&format!("{verb} {id}"));
    }
    Ok(Exit::Completed)
}

fn agent_object(node: &plakd_wire_types::views::NodeView, usage: Option<&UsageTotals>) -> Value {
    json!({"type": "agent", "agent": node.agent_id, "parent": node.parent_agent_id,
        "state": tag(serde_json::to_value(node.status).unwrap_or_default()),
        "active_turn": node.active_turn, "description": node.description,
        "model": node.model_tuple, "turns": node.turns,
        "unread_mail": node.unread_mail, "fault": node.fault, "usage": usage})
}

/// The recorded usage of agent `id`, as the host sent it with the attach.
fn agent_usage<'a>(view: &'a View, id: &str) -> Option<&'a UsageTotals> {
    view.session_usage
        .as_ref()?
        .agents
        .iter()
        .find(|agent| agent.agent_id == id)
        .map(|agent| &agent.usage)
}

/// Each agent's last finished turn, as the host sent it with the attach:
/// every phase's offset from the first, and how long each wait, request
/// and tool call took. `--json` prints the recorded marks.
fn timing(out: &Out, session: &str, view: &View) {
    let agents = view
        .session_usage
        .as_ref()
        .map_or(&[][..], |usage| usage.agents.as_slice());
    if out.json {
        out.object(&json!({"type": "timing", "session": session,
            "agents": agents.iter().map(|agent| json!({"agent": agent.agent_id,
                "last_turn": agent.last_turn})).collect::<Vec<_>>()}));
        return;
    }
    for agent in agents {
        let Some(turn) = agent
            .last_turn
            .as_ref()
            .filter(|turn| !turn.marks.is_empty())
        else {
            out.line(&format!("agent {}  no timed turn", agent.agent_id));
            continue;
        };
        out.line(&format!("agent {}", agent.agent_id));
        let start = turn.marks[0].at_ms;
        for (at, mark) in turn.marks.iter().enumerate() {
            if at == TurnTiming::KEPT_HEAD && turn.elided > 0 {
                out.line(&format!("  … {} marks elided", turn.elided));
            }
            let mut line = format!(
                "  +{:>6} ms  {}",
                mark.at_ms.saturating_sub(start),
                tag(serde_json::to_value(mark.phase).unwrap_or_default())
            );
            if let Some(detail) = &mark.detail {
                line.push(' ');
                line.push_str(detail);
            }
            // A mark that ends a span names its length: the latest opener
            // before it, of the same tool for a tool call.
            let opener = match mark.phase {
                TimingPhase::Configured | TimingPhase::TurnEnded => Some(TimingPhase::Admitted),
                TimingPhase::ModelDispatched => Some(TimingPhase::ModelQueued),
                TimingPhase::FirstToken | TimingPhase::ModelEnded => {
                    Some(TimingPhase::ModelStarted)
                }
                TimingPhase::ToolEnded => Some(TimingPhase::ToolStarted),
                _ => None,
            };
            if let Some(opened) = opener.and_then(|opener| {
                turn.marks[..at].iter().rfind(|open| {
                    open.phase == opener
                        && (opener != TimingPhase::ToolStarted || open.detail == mark.detail)
                })
            }) {
                let _ = write!(line, "  ({} ms)", mark.at_ms.saturating_sub(opened.at_ms));
            }
            out.line(&line);
        }
    }
}

/// Tokens and cost of finished turns. A cost some turns did not report is
/// a lower bound; none reported is said so, never `$0`.
fn usage_text(usage: &UsageTotals) -> String {
    let cost = match usage.cost_micros {
        None => "cost not reported".to_owned(),
        Some(micros) if usage.costed_turns < usage.turns => format!("at least {}", usd(micros)),
        Some(micros) => usd(micros),
    };
    format!(
        "{} turns, {} in / {} out tokens, {cost}",
        usage.turns, usage.input_tokens, usage.output_tokens
    )
}

/// Micro-USD as dollars, to the cent and below it when it is not whole.
fn usd(micros: u64) -> String {
    let fraction = format!("{:06}", micros % 1_000_000);
    let fraction = fraction.trim_end_matches('0');
    let fraction = format!("{fraction:0<2}");
    format!("${}.{fraction}", micros / 1_000_000)
}

fn agent_line(node: &plakd_wire_types::views::NodeView, usage: Option<&UsageTotals>) -> String {
    // The root's lifecycle status reads `running` for as long as its tree is
    // open; what it is doing is whether it holds a turn.
    let state = match (&node.parent_agent_id, node.active_turn) {
        (None, true) => "busy".to_owned(),
        (None, false) => "idle".to_owned(),
        (Some(_), _) => tag(serde_json::to_value(node.status).unwrap_or_default()),
    };
    let mut line = format!(
        "{}{}  {state}  {}",
        "  ".repeat(usize::from(node.depth)),
        node.agent_id,
        one_line(&node.description, 80)
    );
    if let Some(usage) = usage.filter(|usage| usage.turns > 0) {
        line.push_str("  · ");
        line.push_str(&usage_text(usage));
    }
    line
}

/// The agent `node` names: `root`, an exact ID or a unique prefix.
fn agent(tree: &TreeView, node: &str) -> Result<String, Failure> {
    if node == "root" {
        return Ok(tree.tree_id.clone());
    }
    let matches: Vec<&str> = tree
        .nodes
        .iter()
        .map(|view| view.agent_id.as_str())
        .filter(|id| id.starts_with(node))
        .collect();
    if matches.contains(&node) {
        return Ok(node.to_owned());
    }
    match matches.as_slice() {
        [id] => Ok((*id).to_owned()),
        [] => Err(Failure::usage(format!("no agent matches {node}")).hint("plak agents SESSION")),
        _ => Err(Failure::usage(format!(
            "{} agents match {node}; give more of the ID",
            matches.len()
        ))),
    }
}

pub async fn agents(out: &Out, host: Option<&str>, args: AgentsArgs) -> Result<Exit, Failure> {
    let (mut connection, row, mut view) = attached(host, &args.target).await?;
    let tree = connection
        .topology(&mut view)
        .await
        .map_err(|error| Failure::from_error("read the agent tree", &error))?;
    let Some(action) = args.action else {
        for node in &tree.nodes {
            let usage = agent_usage(&view, &node.agent_id);
            if out.json {
                out.object(&agent_object(node, usage));
            } else {
                out.line(&agent_line(node, usage));
            }
        }
        return Ok(Exit::Completed);
    };
    let (intent, target, verb) = match action {
        AgentAction::Interrupt { node } => {
            let agent_id = agent(&tree, &node)?;
            (
                SessionIntent::InterruptTopologyNode {
                    agent_id: agent_id.clone(),
                },
                agent_id,
                "interrupted",
            )
        }
        AgentAction::Close { node } => {
            let agent_id = agent(&tree, &node)?;
            (
                SessionIntent::CloseTopologyNode {
                    agent_id: agent_id.clone(),
                },
                agent_id,
                "closed",
            )
        }
        AgentAction::Mail {
            node,
            message,
            urgent,
        } => {
            let agent_id = agent(&tree, &node)?;
            (
                SessionIntent::MailTopologyNode {
                    agent_id: agent_id.clone(),
                    message,
                    urgent,
                },
                agent_id,
                "mailed",
            )
        }
    };
    connection
        .control(&view, intent)
        .await
        .map_err(|error| Failure::from_error(&format!("control agent {target}"), &error))?;
    if out.json {
        out.object(&json!({"type": "agent_control", "session": row.session, "agent": target, "control": verb}));
    } else {
        out.line(&format!("{verb} {target}"));
    }
    Ok(Exit::Completed)
}
