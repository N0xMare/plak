//! The hosted topology navigator: the committed roster as the protocol's
//! `TreeView`, for an operator's explicit refresh.

use plakd_wire_types::views::{AttemptUsage, BlockedObservation, NodeView, TreeView};
use serde_json::{Value, json};

use crate::orchestration::protocol::{
    AttemptId, ListAgentsRequest, MAX_LIST_AGENTS_BYTES, NodeStatus, WorkspaceMode,
};
use crate::orchestration::tree::hosted::HostedRunners;
use crate::orchestration::tree::{MailDurableState, ProductAgentTree, TopologyError};

/// Maximum UTF-8 bytes carried per node prompt in a navigator snapshot so a
/// full tree stays well under the wire frame output cap.
const MAX_PROMPT_PREVIEW_BYTES: usize = 4_096;

fn truncate_utf8(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The tree in deterministic preorder. Rows carry only what the hosted
/// roster records: Home fills in live progress, which it hears from the
/// lines, and runner-local waits stay empty.
pub(super) fn tree_view(tree: &ProductAgentTree, runners: HostedRunners<'_>) -> TreeView {
    TreeView {
        tree_id: tree.tree_id.clone(),
        revision: tree.revision,
        state: tree.state,
        solicited: true,
        nodes: tree
            .preorder_ids()
            .iter()
            .filter_map(|id| node_view(tree, id, runners))
            .collect(),
    }
}

fn node_view(tree: &ProductAgentTree, id: &str, runners: HostedRunners<'_>) -> Option<NodeView> {
    let node = tree.node(id).ok()?;
    let workspace = tree.workspace(&node.workspace_id);
    let attempt = tree.attempt(id);
    let mut attempts: Vec<u32> = tree
        .attempts()
        .values()
        .filter(|attempt| attempt.agent_id == id)
        .filter_map(|attempt| attempt_sequence(id, &attempt.attempt_id))
        .collect();
    attempts.sort_unstable();
    Some(NodeView {
        runner: node.placement.runner_id.as_ref().map_or_else(
            plakd_wire_types::wire::RunnerLabel::local,
            |runner_id| plakd_wire_types::wire::RunnerLabel {
                name: tree
                    .hosted_machine(id, runners)
                    .unwrap_or(runner_id)
                    .to_owned(),
                runner_id: runner_id.clone(),
            },
        ),
        agent_id: node.agent_id.clone(),
        parent_agent_id: node.parent_agent_id.clone(),
        depth: node.depth,
        status: node.status,
        attempt_status: attempt.map(|attempt| attempt.status),
        attempt_seq: node
            .attempt_id
            .as_ref()
            .and_then(|attempt_id| attempt_sequence(id, attempt_id)),
        attempt_id: node
            .attempt_id
            .as_ref()
            .map(|attempt_id| attempt_id.as_str().to_owned()),
        attempts,
        tier: Some(node.tier),
        description: node.description.clone(),
        prompt: truncate_utf8(&node.prompt, MAX_PROMPT_PREVIEW_BYTES),
        // A forked child names its copy; every other node its own
        // directory, which a child on another machine or path does not
        // share with its parent.
        workspace_path: tree.own_copy(id).map_or_else(
            || node.path.display().to_string(),
            |copy| copy.path.display().to_string(),
        ),
        workspace_mode: if tree.own_copy(id).is_some() {
            WorkspaceMode::Fork
        } else {
            WorkspaceMode::Inherit
        },
        workspace_status: workspace.map(|workspace| workspace.status),
        candidate_id: attempt.and_then(|attempt| attempt.candidate_id.clone()),
        result: tree.result_state(id),
        blocked: attempt
            .and_then(|attempt| attempt.blocked.as_ref())
            .map(|blocked| BlockedObservation {
                quota: blocked.quota.clone(),
                account: blocked.account.clone(),
                resets_at_unix: blocked.resets_at,
            }),
        usage: attempt.map(|attempt| AttemptUsage {
            elapsed_ms: attempt.usage.elapsed_ms,
            turns: attempt.usage.turns,
            tool_calls: attempt.usage.tool_calls,
            input_tokens: attempt.usage.input_tokens,
            output_tokens: attempt.usage.output_tokens,
            compaction: None,
        }),
        active_turn: node.active_turn,
        live_progress: None,
        unread_mail: u32::try_from(
            tree.messages()
                .values()
                .filter(|mail| {
                    mail.to == id
                        && matches!(
                            mail.durable,
                            MailDurableState::Accepted | MailDurableState::Acknowledged
                        )
                })
                .count(),
        )
        .unwrap_or(u32::MAX),
        has_session: node.session_locator.is_some(),
        template: node
            .template
            .as_ref()
            .map(|template| template.as_str().to_owned()),
        model_account: node.account.clone(),
        model_tuple: node.tuple_id.clone(),
        model_effort: node.effort.clone(),
        turns: attempt.map(|attempt| attempt.usage.turns),
        started_at_unix: attempt
            .map(|attempt| attempt.started_at / 1_000)
            .filter(|seconds| *seconds > 0),
        ended_at_unix: attempt
            .and_then(|attempt| attempt.ended_at)
            .map(|ended_at| ended_at / 1_000)
            .filter(|seconds| *seconds > 0),
        recovery_abandoned: false,
        fault: tree.hosted_line_fault(id).map(str::to_owned),
        waiting_on: None,
        dormancy: plakd_wire_types::views::NodeDormancy {
            closed: node.parent_agent_id.is_some() && node.status == NodeStatus::Closed,
            ..Default::default()
        },
        interrupt_cause: None,
        continuation: None,
    })
}

/// Most bytes of a row's description or path in `list_agents`.
const MAX_LIST_FIELD_BYTES: usize = 256;
/// Most unread messages `list_agents` previews, and bytes of each preview.
const MAX_INBOX_PREVIEWS: usize = 16;
const MAX_INBOX_PREVIEW_BYTES: usize = 256;
/// Bytes a page keeps for its envelope around the rows.
const LIST_ENVELOPE_BYTES: usize = 512;

/// One bounded page of the agents `caller` can see: unfinished agents in
/// tree order, then finished ones, most recently ended first; closed ones
/// only with `include_closed`. Rows stop at the page limit or before the
/// page would reach [`MAX_LIST_AGENTS_BYTES`], whichever comes first.
pub(super) fn list_agents(
    tree: &ProductAgentTree,
    caller: &str,
    request: &ListAgentsRequest,
    runners: HostedRunners<'_>,
) -> Result<Value, TopologyError> {
    let grant = tree.grant(caller)?;
    let include_closed = request.include_closed == Some(true);
    let mut active = Vec::new();
    let mut finished = Vec::new();
    for id in tree.preorder_ids() {
        if id == caller || !grant.visible_ids.contains(&id) {
            continue;
        }
        let Some(node) = tree.nodes().get(&id) else {
            continue;
        };
        if node.status == NodeStatus::Closed && !include_closed {
            continue;
        }
        if node.status.is_finished() && !node.active_turn {
            let ended = tree.attempt(&id).and_then(|attempt| attempt.ended_at);
            finished.push((ended, id));
        } else {
            active.push(id);
        }
    }
    finished.sort_by_key(|(ended, _)| std::cmp::Reverse(*ended));
    let ordered: Vec<String> = active
        .into_iter()
        .chain(finished.into_iter().map(|(_, id)| id))
        .collect();
    let total = ordered.len();
    let offset = request
        .offset
        .map_or(0, |offset| offset as usize)
        .min(total);
    let limit = request.page_limit();
    let max_inbox_bytes = 8 * 1024;
    let mut inbox = Vec::new();
    let mut inbox_bytes = 2_usize; // "[]"
    for mail in tree
        .hosted_mail_ids(caller)
        .iter()
        .filter_map(|id| tree.mail(id))
        .take(MAX_INBOX_PREVIEWS)
    {
        let entry = json!({
            "message_id": mail.message_id,
            "from": mail.from,
            "purpose": mail.purpose,
            "preview": crate::orchestration::tree::bounded_text(&mail.body, MAX_INBOX_PREVIEW_BYTES),
        });
        let entry_bytes = entry.to_string().len() + 1;
        if inbox_bytes + entry_bytes > max_inbox_bytes {
            break;
        }
        inbox_bytes += entry_bytes;
        inbox.push(entry);
    }
    let mut used = LIST_ENVELOPE_BYTES + inbox_bytes;
    let mut agents = Vec::new();
    for id in ordered.iter().skip(offset).take(limit) {
        let row = list_row(tree, id, runners);
        let bytes = row.to_string().len() + 1;
        if !agents.is_empty() && used + bytes > MAX_LIST_AGENTS_BYTES {
            break;
        }
        used += bytes;
        agents.push(row);
    }
    let next = offset + agents.len();
    let mut page = json!({ "agents": agents, "total": total, "inbox": inbox });
    if next < total {
        page["next_offset"] = json!(next);
    }
    Ok(page)
}

fn list_row(tree: &ProductAgentTree, id: &str, runners: HostedRunners<'_>) -> Value {
    let Some(node) = tree.nodes().get(id) else {
        return Value::Null;
    };
    let attempt = tree.attempt(id);
    let candidate = attempt
        .and_then(|attempt| attempt.candidate_id.as_ref())
        .filter(|candidate| {
            tree.candidates()
                .get(*candidate)
                .is_some_and(|row| row.adopted_by.is_none())
        });
    let path = tree
        .own_copy(id)
        .map_or_else(|| node.path.clone(), |copy| copy.path.clone());
    let mut row = json!({
        "agent_id": node.agent_id,
        "status": node.status,
        "template": node.template.as_ref().map(crate::orchestration::protocol::TemplateName::as_str),
        "description": crate::orchestration::tree::bounded_text(&node.description, MAX_LIST_FIELD_BYTES),
        "tier": node.tier,
        "machine": tree.hosted_machine(id, runners).unwrap_or("local"),
        "workspace_path": crate::orchestration::tree::bounded_text(&path.to_string_lossy(), MAX_LIST_FIELD_BYTES),
    });
    if let Some(parent) = &node.parent_agent_id {
        row["parent_agent_id"] = json!(parent);
    }
    if let Some(attempt) = attempt {
        row["attempt_id"] = json!(attempt.attempt_id);
        row["attempt"] = json!(attempt.status);
        if let Some(failure) = &attempt.failure {
            row["failure"] = json!(failure.kind);
        }
    }
    if tree.hosted_forked(id) {
        row["workspace"] = json!("fork");
    }
    if let Some(candidate) = candidate {
        row["candidate"] = json!(candidate);
    }
    row
}

/// `agent-7-a2` on node `agent-7` is attempt `2`; any other id has none.
fn attempt_sequence(agent_id: &str, attempt_id: &AttemptId) -> Option<u32> {
    attempt_id
        .as_str()
        .strip_prefix(agent_id)?
        .strip_prefix("-a")?
        .parse()
        .ok()
}
