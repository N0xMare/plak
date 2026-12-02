//! Host projection of the inert client tree navigator.
//!
//! The client never opens an Agent or store. This module snapshots `ProductAgentTree`
//! in deterministic preorder. Missing hub fails closed.

use crate::hosted::surface_protocol::{ContentEvent, UserAction};
use plakous::sessions::SessionLocator;
#[cfg(test)]
use plakous::sessions::{
    SESSION_HISTORY_VISIBILITY_REVISION, SessionHistoryDirection, SessionHistoryPageRequest,
    SessionHistoryVisibility,
};
use plakous_host_protocol::views::transcript::{
    RowKey, TranscriptItem as KeyedItem, TranscriptScope,
};
use plakous_host_protocol::views::{PresentationSnapshot, TreeView};
use std::fmt::Write as _;

use crate::hosted::agent_tree::ProductAgentTree;
use crate::hosted::sessions::SessionRecord;
use crate::hosted::sessions::{NoticeScope, TranscriptRow};
use crate::hosted::topology_runtime::ProductTopologyRuntime;
use crate::orchestration::protocol::AttemptScopedRequest;

#[cfg(test)]
const HISTORY_PAGE_MAX_ITEMS: u32 = 32;
#[cfg(test)]
const HISTORY_PAGE_MAX_BYTES: u32 = 4096;

/// Shell loops with no attached hub: fail closed, never `load_tree`.
pub(crate) fn emit_navigator_unavailable<P: plakous_host_protocol::ProtocolExtension>(
    send: impl Fn(ContentEvent<P>),
    reason: &str,
) {
    send(ContentEvent::TopologyNavigatorUnavailable {
        reason: reason.to_owned(),
    });
}

fn tree_id_for_session(
    rows: &dyn crate::hosted::runtime::TopologyRows,
    session: &SessionRecord,
) -> String {
    crate::hosted::runtime::durable_topology_tree_id(rows, session)
}

/// Dispatch one navigator intent against the process hub. Never `load_tree`.
pub(crate) async fn dispatch_topology_navigator_action<
    P: plakous_host_protocol::ProtocolExtension,
>(
    rows: &dyn crate::hosted::runtime::TopologyRows,
    session: &SessionRecord,
    events: &crate::hosted::runtime::Sender<P>,
    jobs: &crate::hosted::jobs::JobRegistry,
    action: &UserAction<P>,
) {
    let send = |event| {
        let _ = events.send(event);
    };
    // A node control's refusal is its requester's answer.
    let answers = events.answering();
    let answer = |event| {
        let _ = answers.send(event);
    };
    let tree_id = tree_id_for_session(rows, session);
    let Some(runtime) = crate::hosted::topology_runtime::lookup(&tree_id) else {
        match action {
            UserAction::OpenAgentTranscript { agent_id } => {
                events.replace_transcript(PresentationSnapshot {
                    scope: TranscriptScope::Agent(agent_id.clone()),
                    items: vec![KeyedItem {
                        key: RowKey::TRUNCATION,
                        row: TranscriptRow::info(
                            NoticeScope::Tree,
                            "no agent tree is attached to this session",
                        ),
                    }],
                    ..PresentationSnapshot::default()
                });
                return;
            }
            UserAction::CloseAgentTranscript => return,
            _ => {}
        }
        // A navigator intent is explicit operator input — never part of an
        // attach sequence — so a hub miss is reported, not swallowed, as
        // the intent's own answer.
        emit_navigator_unavailable(
            answer,
            "agent tree navigator unavailable: no topology hub is attached",
        );
        return;
    };
    match action {
        // A refresh re-emits the current revision even when it has not advanced,
        // so a dropped push is always recoverable by hand.
        UserAction::OpenTopologyNavigator | UserAction::RefreshTopologyTree => {
            emit_snapshot(&runtime, session, send, true);
        }
        UserAction::InterruptTopologyNode { agent_id } => {
            interrupt_node(session, &runtime, &send, &answer, agent_id).await;
        }
        UserAction::CloseTopologyNode { agent_id } => {
            close_node(session, &runtime, &send, &answer, agent_id).await;
        }
        UserAction::MailTopologyNode {
            agent_id,
            message,
            urgent,
        } => spawn_operator_mail(&runtime, &tree_id, events, agent_id, message, *urgent),
        UserAction::BackgroundTopologyNode { agent_id } => {
            if let Err(error) = background_node(&runtime, agent_id).await {
                answer(refusal("background failed", &error));
            }
        }
        UserAction::StopTopologyNodeProcesses { agent_id, id } => {
            if let Err(error) = jobs.stop_node(&tree_id, agent_id, id.as_deref()) {
                answer(refusal("stop failed", &error));
            }
        }
        UserAction::ReadTopologyNodeUsage { agent_id } => {
            match node_usage(&runtime, events, agent_id) {
                Ok(usage) => answer(ContentEvent::UsageLimits(usage)),
                Err(error) => answer(refusal("usage unavailable", &error)),
            }
        }
        UserAction::StopAllTopology => stop_all(session, &runtime, &send).await,
        UserAction::RecoverTopologyNode {
            tree_id,
            revision,
            agent_id,
            expected_attempt_id,
        } => {
            if tree_id != &tree_id_for_session(rows, session) {
                send(ContentEvent::Row(TranscriptRow::error(
                    NoticeScope::Tree,
                    "this session has a different tree",
                )));
                return;
            }
            spawn_operator_child_recover(
                &runtime,
                session,
                events,
                *revision,
                agent_id.clone(),
                expected_attempt_id.clone(),
                send,
            );
        }
        UserAction::ResumeLossContinuation { agent_id } => {
            spawn_loss_resume(&runtime, session, events, agent_id.clone(), send);
        }
        _ => {}
    }
}

fn refusal<P: plakous_host_protocol::ProtocolExtension>(
    what: &str,
    error: &str,
) -> ContentEvent<P> {
    ContentEvent::Row(TranscriptRow::error(
        NoticeScope::Tree,
        format!("{what}: {error}"),
    ))
}

/// Backgrounds the top-level process calls already in flight in the
/// node's running turn, through that turn's own control.
pub(crate) async fn background_node(
    runtime: &ProductTopologyRuntime,
    agent_id: &str,
) -> Result<(), String> {
    let control = {
        let live = runtime.live.lock().await;
        let Some(handle) = live.get(agent_id) else {
            return Err("the node has no running turn".to_owned());
        };
        handle.turn_control()
    };
    control
        .background()
        .await
        .map_err(|error| error.to_string())
}

/// The usage view with the node's own session ledger: the allowances are
/// its account's, as the session last read them.
pub(crate) fn node_usage<P: plakous_host_protocol::ProtocolExtension>(
    runtime: &ProductTopologyRuntime,
    events: &crate::hosted::runtime::Sender<P>,
    agent_id: &str,
) -> Result<plakous_host_protocol::views::presentation::UsageLimitsView, String> {
    let locator = runtime
        .read(|tree| tree.node(agent_id).map(|node| node.session_locator.clone()))
        .map_err(|error| error.message)?
        .map_err(|error| error.message)?
        .ok_or_else(|| "the node has no session yet".to_owned())?;
    let locator: SessionLocator = locator
        .parse()
        .map_err(|_| "the node's session locator is invalid".to_owned())?;
    let mut usage = events.usage().unwrap_or_else(|| {
        plakous_host_protocol::views::presentation::UsageLimitsView {
            verticals: Vec::new(),
            session: plakous_host_protocol::views::presentation::SessionLedgerView::default(),
            stale_age_seconds: None,
        }
    });
    usage.session = crate::hosted::node_usage::ledger(locator.session_id());
    Ok(usage)
}

/// Starts one operator mail on the tree's tasks and returns. The mail is
/// written first, as the root's send, and its intent is answered
/// `DraftAccepted` once that write is durable, or refused with an error row.
/// Its delivery is then the recorded send's: it may wait on its node (a turn
/// unwinding, a recovery owed, whose mail stays durable until that settles)
/// and is answered, in its intent's window, with a steer acknowledgement or
/// the send's refusal.
pub(crate) fn spawn_operator_mail<P: plakous_host_protocol::ProtocolExtension>(
    runtime: &std::sync::Arc<ProductTopologyRuntime>,
    tree_id: &str,
    events: &crate::hosted::runtime::Sender<P>,
    agent_id: &str,
    message: &str,
    urgent: bool,
) {
    let events = events.answering();
    if runtime.is_closed() {
        let _ = events.send(ContentEvent::Row(TranscriptRow::error(
            NoticeScope::Tree,
            "agent tree navigator unavailable: hub is shutting down",
        )));
        return;
    }
    let request = crate::orchestration::protocol::SendAgentMessageRequest {
        acknowledge_recovery: None,
        refresh: None,
        agent_id: agent_id.to_owned(),
        message: message.to_owned(),
        purpose: None,
        priority: Some(if urgent {
            crate::orchestration::protocol::MessagePriority::Urgent
        } else {
            crate::orchestration::protocol::MessagePriority::Deferred
        }),
        in_reply_to: None,
        output_schema_json: None,
    };
    let (runtime, tree_id) = (std::sync::Arc::clone(runtime), tree_id.to_owned());
    let accepted = UserAction::MailTopologyNode {
        agent_id: agent_id.to_owned(),
        message: message.to_owned(),
        urgent,
    };
    let tasks = runtime.driver().tasks();
    // Detached: the hub's shutdown ends it with the tree's other tasks.
    drop(tasks.spawn(async move {
        let refused = |error: String| {
            ContentEvent::Row(TranscriptRow::error(
                NoticeScope::Tree,
                format!("mail refused: {error}"),
            ))
        };
        let Ok(arguments) = serde_json::to_value(&request) else {
            let _ = events.send(refused("the mail could not be encoded".to_owned()));
            return;
        };
        let call_id = uuid::Uuid::new_v4().to_string();
        let written = runtime
            .mutate_then_emit(false, {
                let call_id = call_id.clone();
                move |tree| {
                    let root = tree.root_agent_id.clone();
                    tree.send_agent_message(&root, &request, Some(&call_id))
                        .map_err(|error| error.message)
                }
            })
            .await;
        if let Err(error) = written {
            let _ = events.send(refused(error));
            return;
        }
        let _ = events.send(ContentEvent::DraftAccepted(accepted));
        // The recorded send replays and delivers.
        let sent = crate::hosted::agent::invoke_topology_tool_on_hub(
            &tree_id,
            None,
            "send_agent_message",
            &arguments,
            &call_id,
        )
        .await;
        let answer = match sent {
            Ok(receipt) if receipt.succeeded => {
                let steered = serde_json::from_str::<serde_json::Value>(&receipt.detail)
                    .is_ok_and(|output| output["disposition"] == "steered");
                ContentEvent::SteerAck {
                    state: if steered { "applied" } else { "queued" }.to_owned(),
                    position: None,
                }
            }
            Ok(receipt) => {
                ContentEvent::Row(TranscriptRow::error(NoticeScope::Tree, receipt.detail))
            }
            Err(error) => ContentEvent::Row(TranscriptRow::error(NoticeScope::Tree, error)),
        };
        let _ = events.send(answer);
    }));
}

/// Starts the operator's Resume of a held continuation on the host
/// executor and returns. The hub tracks the task, and shutdown aborts it.
fn spawn_loss_resume<P: plakous_host_protocol::ProtocolExtension>(
    runtime: &std::sync::Arc<ProductTopologyRuntime>,
    session: &SessionRecord,
    events: &crate::hosted::runtime::Sender<P>,
    agent_id: Option<String>,
    send: impl Fn(ContentEvent<P>) + Copy,
) {
    if runtime.is_closed() {
        send(ContentEvent::Row(TranscriptRow::error(
            NoticeScope::Tree,
            "agent tree navigator unavailable: hub is shutting down",
        )));
        return;
    }
    let task_runtime = std::sync::Arc::clone(runtime);
    let task_session = session.clone();
    let task_events = events.clone();
    let task = runtime.driver().tasks().spawn(async move {
        let send = |event| {
            let _ = task_events.send(event);
        };
        let row = match crate::hosted::agent::children::operator_resume_after_loss(
            &task_runtime,
            agent_id.as_deref(),
        )
        .await
        {
            Ok(resumed) => loss_resume_note(agent_id.as_deref(), &resumed),
            Err(error) => TranscriptRow::error(NoticeScope::Tree, error),
        };
        send(ContentEvent::Row(row));
        emit_snapshot(&task_runtime, &task_session, send, true);
    });
    if !runtime.track_recovery(task) {
        send(ContentEvent::Row(TranscriptRow::error(
            NoticeScope::Tree,
            "agent tree navigator unavailable: hub is shutting down",
        )));
    }
}

/// One note for a Resume: what started, what was not held, what waits.
fn loss_resume_note(
    requested: Option<&str>,
    resumed: &[(String, crate::hosted::agent::children::LossResume)],
) -> TranscriptRow {
    use crate::hosted::agent::children::LossResume;
    if resumed.is_empty() {
        return TranscriptRow::info(NoticeScope::Tree, "no agent is held after a lost host");
    }
    let mut started = Vec::new();
    let mut parts = Vec::new();
    for (agent_id, outcome) in resumed {
        match outcome {
            LossResume::Started => started.push(short_agent(agent_id)),
            LossResume::AlreadyContinuing => {
                parts.push(format!("{} is already continuing", short_agent(agent_id)));
            }
            LossResume::NotHeld if requested.is_some() => parts.push(format!(
                "{} is not held after a lost host",
                short_agent(agent_id)
            )),
            LossResume::NotHeld => {}
            LossResume::Busy => parts.push(format!(
                "{} is busy; resume it again once it settles",
                short_agent(agent_id)
            )),
            LossResume::Deferred(reason) => parts.push(format!(
                "{} did not start ({reason}); its continuation is kept",
                short_agent(agent_id)
            )),
            LossResume::Ended(reason) => parts.push(format!(
                "{} did not start ({reason})",
                short_agent(agent_id)
            )),
        }
    }
    if !started.is_empty() {
        parts.insert(0, format!("resumed {}", started.join(", ")));
    }
    if parts.is_empty() {
        return TranscriptRow::info(NoticeScope::Tree, "no agent is held after a lost host");
    }
    TranscriptRow::info(NoticeScope::Tree, parts.join("; "))
}

/// Starts one child recover on the host executor and returns. The hub keeps
/// the task, and shutdown aborts it. The tree mutex is not held while the
/// lease wait runs.
fn spawn_operator_child_recover<P: plakous_host_protocol::ProtocolExtension>(
    runtime: &std::sync::Arc<ProductTopologyRuntime>,
    session: &SessionRecord,
    events: &crate::hosted::runtime::Sender<P>,
    revision: u64,
    agent_id: String,
    expected_attempt_id: String,
    send: impl Fn(ContentEvent<P>) + Copy,
) {
    if runtime.is_closed() {
        send(ContentEvent::Row(TranscriptRow::error(
            NoticeScope::Tree,
            "agent tree navigator unavailable: hub is shutting down",
        )));
        return;
    }
    let task_runtime = std::sync::Arc::clone(runtime);
    let task_session = session.clone();
    let task_events = events.clone();
    let task = runtime.driver().tasks().spawn(async move {
        let send = |event| {
            let _ = task_events.send(event);
        };
        match crate::hosted::agent::operator_child_recover(
            &task_runtime,
            revision,
            &agent_id,
            &expected_attempt_id,
        )
        .await
        {
            Ok(output) => {
                let note = if output.recovered {
                    format!("recovered {}", short_agent(&agent_id))
                } else {
                    format!("{} was not waiting on recovery", short_agent(&agent_id))
                };
                send(ContentEvent::Row(TranscriptRow::info(
                    NoticeScope::Tree,
                    note,
                )));
            }
            Err(error) => {
                send(ContentEvent::Row(TranscriptRow::error(
                    NoticeScope::Tree,
                    error,
                )));
            }
        }
        emit_snapshot(&task_runtime, &task_session, send, true);
    });
    if !runtime.track_recovery(task) {
        send(ContentEvent::Row(TranscriptRow::error(
            NoticeScope::Tree,
            "agent tree navigator unavailable: hub is shutting down",
        )));
    }
}

/// Repoints the canvas root's `Bind` line at the *attached session's* binding
///.
///
/// A durable tree is shared by every session in its lineage, and a rebind
/// rewrites the tree root's binding for its successor epoch. Resuming the
/// source session therefore found the canvas reading `claude-opus-5 · low`
/// while the header and composer read `codex · gpt-5.6-luna · low`. The tree
/// record is right about the tree; the canvas is showing *this* session, so the
/// session is bind authority for its own root row. Child rows are untouched:
/// their binding is the roster pin frozen when they spawned.
pub(crate) fn apply_session_root_binding(snapshot: &mut TreeView, session: &SessionRecord) {
    let (Some(account), Some(model)) = (session.account.as_deref(), session.model.as_deref())
    else {
        return;
    };
    let Some(root) = snapshot
        .nodes
        .iter_mut()
        .find(|node| node.parent_agent_id.is_none())
    else {
        return;
    };
    account.clone_into(&mut root.model_account);
    model.clone_into(&mut root.model_tuple);
    root.model_effort.clone_from(&session.effort);
}

/// The tree's own typed view. The JSONL wire and the client's canvas adapter are
/// the two readers, and each chooses its own spelling from these enums.
#[must_use]
pub fn project_snapshot(tree: &ProductAgentTree) -> TreeView {
    crate::hosted::agent_tree::view::project_tree_view(tree)
}

const HUB_POISONED: &str = "agent tree navigator unavailable: hub lock is poisoned";

/// Reads the tree for one navigator frame, reporting the hub as unavailable
/// rather than blocking or panicking when the mutex is poisoned.
fn read_tree<R, P: plakous_host_protocol::ProtocolExtension>(
    runtime: &ProductTopologyRuntime,
    send: impl Fn(ContentEvent<P>),
    work: impl FnOnce(&ProductAgentTree) -> R,
) -> Option<R> {
    let Ok(result) = runtime.read(work) else {
        emit_navigator_unavailable(send, HUB_POISONED);
        return None;
    };
    Some(result)
}

/// One navigator mutation: applied under the mutex, published, and whatever
/// it queued settled — the navigator never holds the tree itself, so it
/// cannot strand an effect.
async fn mutate_tree<R: Send + 'static, P: plakous_host_protocol::ProtocolExtension>(
    runtime: &ProductTopologyRuntime,
    send: impl Fn(ContentEvent<P>) + Copy,
    what: &str,
    work: impl FnOnce(&mut ProductAgentTree) -> Result<R, String> + Send + 'static,
) -> Option<R> {
    match runtime.mutate_then_emit(false, work).await {
        Ok(result) => Some(result),
        Err(error) => {
            send(ContentEvent::Row(TranscriptRow::error(
                NoticeScope::Tree,
                format!("{what}: {error}"),
            )));
            None
        }
    }
}

fn emit_snapshot<P: plakous_host_protocol::ProtocolExtension>(
    runtime: &ProductTopologyRuntime,
    session: &SessionRecord,
    send: impl Fn(ContentEvent<P>) + Copy,
    solicited: bool,
) {
    let Some(mut snapshot) = read_tree(runtime, send, project_snapshot) else {
        return;
    };
    apply_session_root_binding(&mut snapshot, session);
    snapshot.solicited = solicited;
    send(ContentEvent::TopologyNavigatorSnapshot(snapshot));
}

/// Purposes a host-authored mail envelope may carry. `result` is
/// host-authored and `followup` re-tasks a finished node; the other four are
/// the unchanged model-authored purposes.
const MAIL_PURPOSES: &[&str] = &[
    "result",
    "followup",
    "coordinate",
    "finding",
    "question",
    "reply",
];

/// Collapses one delivered mail envelope into a single transcript row.
///
/// A `result` push lands in the parent's session as an ordinary
/// entry whose text is the whole envelope — sender, attempt, candidate, and the
/// child's `output_json`. Printed line by line that is a raw mail dump that
/// buries the transcript; the operator needs *who, which attempt, which
/// candidate, and what it said*, which is one row. Every other purpose renders
/// the same way with its own name, so a `followup` reads as mail and not as a
/// user turn the root typed.
///
/// Returns `None` for anything that is not an envelope, which is every ordinary
/// entry: a body the host did not author is never reshaped.
pub(crate) fn mail_row(text: &str) -> Option<String> {
    let envelope: serde_json::Value = serde_json::from_str(text.trim()).ok()?;
    let object = envelope.as_object()?;
    let purpose = object.get("purpose")?.as_str()?;
    if !MAIL_PURPOSES.contains(&purpose) {
        return None;
    }
    let from = object.get("from")?.as_str()?;
    let mut row = format!("{purpose} · {}", short_agent(from));
    if let Some(seq) = object
        .get("attempt_id")
        .and_then(serde_json::Value::as_str)
        .and_then(|attempt| attempt.rsplit_once("-a").map(|(_, seq)| seq.to_owned()))
    {
        let _ = write!(row, " · a{seq}");
    }
    if let Some(candidate) = object
        .get("candidate")
        .and_then(serde_json::Value::as_str)
        .filter(|candidate| !candidate.is_empty())
    {
        let _ = write!(row, " · {}", short_agent(candidate));
    }
    let body = object
        .get("output")
        .or_else(|| object.get("output_json"))
        .or_else(|| object.get("body"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if let Some(body) = crate::hosted::runtime::bounded_notice_text(body, 2048) {
        let _ = write!(row, " · {body}");
    }
    Some(row)
}

/// Splits a root command that carries a child-mail batch back into the
/// operator's own text and one row per `<child_message>` block, each read like
/// [`mail_row`]: purpose, sender and the bounded body (the client folds its presentation).
///
/// The batch is appended after the operator's text as the fixed frame
/// sentence and escaped blocks (`result_mail::select`), so the boundary is the
/// last frame whose remainder parses as whole blocks to the end: operator text
/// may carry the frame and even an unterminated block before it, and an
/// escaped body cannot contain a `<child_message` opener. A loss notice the
/// host appended after the batch is not part of it and is left out (the
/// transcript renders it as its own row). Returns `None` for text that
/// carries no batch.
pub(crate) fn split_child_mail(text: &str) -> Option<(String, Vec<String>)> {
    let text =
        crate::hosted::agent_tree::split_loss_notice(text).map_or(text, |(before, _)| before);
    let frame = format!(
        "\n\n{}",
        crate::hosted::runtime::result_mail::CHILD_MAIL_FRAME
    );
    text.rmatch_indices(&frame).find_map(|(start, _)| {
        let rows = child_mail_rows(&text[start + frame.len()..])?;
        Some((text[..start].to_owned(), rows))
    })
}

fn child_mail_rows(mut rest: &str) -> Option<Vec<String>> {
    let mut rows = Vec::new();
    while !rest.is_empty() {
        let block = rest.strip_prefix("\n\n<child_message message_id=\"")?;
        let (_, block) = block.split_once("\" from=\"")?;
        let (from, block) = block.split_once("\" purpose=\"")?;
        let (purpose, block) = block.split_once("\">\n")?;
        // Bodies are escaped, so the first closing tag ends this block.
        let (body, after) = block.split_once("\n</child_message>")?;
        let mut row = format!("{purpose} · {}", short_agent(&unescape_mail(from)));
        if let Some(body) = crate::hosted::runtime::bounded_notice_text(&unescape_mail(body), 2048)
        {
            let _ = write!(row, " · {body}");
        }
        rows.push(row);
        rest = after;
    }
    (!rows.is_empty()).then_some(rows)
}

fn unescape_mail(text: &str) -> String {
    text.replace("&quot;", "\"")
        .replace("&gt;", ">")
        .replace("&lt;", "<")
        .replace("&amp;", "&")
}

/// Trailing segment of a durable id, matching what the canvas prints.
fn short_agent(id: &str) -> String {
    let tail = id.rsplit('-').next().unwrap_or(id);
    format!("#{}", if tail.is_empty() { id } else { tail })
}

async fn interrupt_node<P: plakous_host_protocol::ProtocolExtension>(
    session: &SessionRecord,
    runtime: &ProductTopologyRuntime,
    send: impl Fn(ContentEvent<P>) + Copy,
    answer: impl Fn(ContentEvent<P>) + Copy,
    agent_id: &str,
) {
    if let Err(error) = interrupt_child(runtime, agent_id).await {
        answer(refusal("interrupt failed", &error));
        return;
    }
    emit_snapshot(runtime, session, send, false);
}

/// The operator's interrupt of one node: the tree records it, with the
/// operator as its cause, and the node's own actor cancels its turn. A face
/// attached to the node runs it on the tree's executor, so it is taken
/// whatever the root session is doing.
pub(crate) async fn interrupt_child(
    runtime: &ProductTopologyRuntime,
    agent_id: &str,
) -> Result<(), String> {
    let operation_id = uuid::Uuid::new_v4().to_string();
    let agent = agent_id.to_owned();
    runtime
        .mutate_then_emit(false, move |tree| {
            operator_interrupt(tree, &agent, &operation_id).map(|_| ())
        })
        .await?;
    signal_retirement(runtime, &[agent_id.to_owned()]).await;
    Ok(())
}

/// The operator's interrupt of one node: the root's grant, the operator as
/// its cause.
pub(crate) fn operator_interrupt(
    tree: &mut ProductAgentTree,
    agent_id: &str,
    operation_id: &str,
) -> Result<crate::orchestration::protocol::NodeStatus, String> {
    let root = tree.root_agent_id.clone();
    tree.interrupt_agent_for(
        &root,
        &AttemptScopedRequest {
            agent_id: agent_id.to_owned(),
            expected_attempt_id: None,
        },
        Some(operation_id),
        Some(crate::hosted::agent_tree::InterruptCause::Operator),
    )
    .map_err(|error| error.message)
}

async fn close_node<P: plakous_host_protocol::ProtocolExtension>(
    session: &SessionRecord,
    runtime: &std::sync::Arc<ProductTopologyRuntime>,
    send: impl Fn(ContentEvent<P>) + Copy,
    answer: impl Fn(ContentEvent<P>) + Copy,
    agent_id: &str,
) {
    let operation_id = uuid::Uuid::new_v4().to_string();
    let request = AttemptScopedRequest {
        agent_id: agent_id.to_owned(),
        expected_attempt_id: None,
    };
    if let Err(error) =
        crate::hosted::agent::settle_uncreated_for_operator_close(runtime, &request).await
    {
        emit_navigator_unavailable(answer, &error.message);
        return;
    }
    let Some(closed) = mutate_tree(runtime, answer, "close failed", move |tree| {
        let root = tree.root_agent_id.clone();
        let closed = tree
            .close_agent(&root, &request, Some(&operation_id))
            .map_err(|error| error.message)?;
        Ok(closed)
    })
    .await
    else {
        return;
    };
    let closed_ids: Vec<String> = closed.into_iter().map(|(id, _)| id).collect();
    signal_retirement(runtime, &closed_ids).await;
    emit_snapshot(runtime, session, send, false);
}

async fn stop_all<P: plakous_host_protocol::ProtocolExtension>(
    session: &SessionRecord,
    runtime: &ProductTopologyRuntime,
    send: impl Fn(ContentEvent<P>) + Copy,
) {
    let operation_id = uuid::Uuid::new_v4().to_string();
    let Some(closed) = mutate_tree(runtime, send, "stop-all failed", move |tree| {
        let root = tree.root_agent_id.clone();
        let closed = tree
            .stop_all(&root, Some(&operation_id))
            .map_err(|error| error.message)?;
        Ok(closed)
    })
    .await
    else {
        return;
    };
    let closed_ids: Vec<String> = closed.into_iter().map(|(id, _)| id).collect();
    signal_retirement(runtime, &closed_ids).await;
    emit_snapshot(runtime, session, send, false);
}

async fn signal_retirement(runtime: &ProductTopologyRuntime, ids: &[String]) {
    {
        let live = runtime.live.lock().await;
        let detached: Vec<String> = ids
            .iter()
            .filter(|id| !live.contains_key(id))
            .cloned()
            .collect();
        let observer = runtime.observer();
        let _ = runtime
            .driver()
            .mutate(move |tree| {
                for id in &detached {
                    if let Some(status) = tree.node(id).ok().and_then(|node| {
                        crate::hosted::agent_tree::NodeDetach::from_node_status(node.status)
                    }) {
                        tree.try_emit_tree_node_detached(observer.as_ref(), id, status);
                    }
                }
            })
            .await;
    }
    let join = runtime.begin_cancel_live_many(ids).await;
    runtime.driver().tasks().spawn(async move {
        let report = join.await;
        if let Some(error) = report.first_failure {
            // The release owner persists and requests recovery for its fault.
            tracing::error!(target: "plak.topology", error, "navigator retirement failed");
        }
    });
}

/// The first committed page of a child's history, for the rehearsal's
/// offline read.
#[doc(hidden)]
#[must_use]
#[cfg(test)]
pub fn initial_history_page_request(locator: SessionLocator) -> SessionHistoryPageRequest {
    SessionHistoryPageRequest::new(
        locator,
        locator.checkpoint_id(),
        SessionHistoryVisibility::Content,
        SESSION_HISTORY_VISIBILITY_REVISION,
        SessionHistoryDirection::Forward,
        HISTORY_PAGE_MAX_ITEMS,
        HISTORY_PAGE_MAX_BYTES,
        None,
    )
}

#[cfg(test)]
mod tests;
