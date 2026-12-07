//! The hosted topology navigator: the committed roster as the protocol's
//! `TreeView`, for an operator's explicit refresh.

use plakous_host_protocol::views::{AttemptUsage, BlockedObservation, NodeView, TreeView};

use crate::orchestration::protocol::{AttemptId, WorkspaceMode};
use crate::orchestration::tree::{MailDurableState, ProductAgentTree};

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
/// roster records; live progress and runner-local waits stay empty.
pub(super) fn tree_view(tree: &ProductAgentTree) -> TreeView {
    TreeView {
        tree_id: tree.tree_id.clone(),
        revision: tree.revision,
        state: tree.state,
        solicited: true,
        nodes: tree
            .preorder_ids()
            .iter()
            .filter_map(|id| node_view(tree, id))
            .collect(),
    }
}

fn node_view(tree: &ProductAgentTree, id: &str) -> Option<NodeView> {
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
            plakous_host_protocol::wire::RunnerLabel::local,
            |runner_id| plakous_host_protocol::wire::RunnerLabel {
                name: runner_id.clone(),
                runner_id: runner_id.clone(),
            },
        ),
        agent_id: node.agent_id.clone(),
        parent_agent_id: node.parent_agent_id.clone(),
        depth: node.depth,
        status: node.presentation_status(tree.state),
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
        workspace_path: workspace.map_or_else(
            || node.path.display().to_string(),
            |workspace| workspace.path.display().to_string(),
        ),
        workspace_mode: workspace.map_or(WorkspaceMode::Inherit, |workspace| workspace.mode),
        workspace_status: workspace.map(|workspace| workspace.status),
        candidate_id: attempt.and_then(|attempt| attempt.candidate_id.clone()),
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
        turns: attempt.map(|attempt| u32::try_from(attempt.turn_token).unwrap_or(u32::MAX)),
        started_at_unix: attempt
            .map(|attempt| attempt.started_at / 1_000)
            .filter(|seconds| *seconds > 0),
        ended_at_unix: attempt
            .and_then(|attempt| attempt.ended_at)
            .map(|ended_at| ended_at / 1_000)
            .filter(|seconds| *seconds > 0),
        recovery_abandoned: false,
        fault: None,
        waiting_on: None,
        dormancy: plakous_host_protocol::views::NodeDormancy {
            closed: node.parent_agent_id.is_some()
                && node.presentation_status(tree.state)
                    == plakous_host_protocol::topology::NodeStatus::Closed,
            ..Default::default()
        },
        interrupt_cause: None,
        continuation: None,
    })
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
