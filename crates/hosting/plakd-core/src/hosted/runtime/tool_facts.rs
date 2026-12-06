//! Typed facts the host reads from a wait or adopt call's own arguments and
//! result (spec 02 §5.4): a wait item's requested timeout, what woke it and
//! the actual wait, and the adopted and adopt-conflict milestones. A
//! `wait_agent` or `adopt_candidate` result is read whole from the facts the
//! topology tool left at its boundary, never from the bounded preview. The
//! same values are persisted on the transcript row and emitted live.

use crate::orchestration::call_facts::TopologyCallFacts;
use crate::hosted::projection_wait::await_receipt;
pub(crate) use crate::hosted::projection_wait::{wait_settled, wait_started};
use plakous_host_protocol::views::transcript::{AgentMilestone, MilestoneEvent, WaitFacts};
use serde_json::Value;

/// Conflict paths a milestone keeps.
const MAX_CONFLICT_PATHS: usize = 16;


/// The facts a bare pi `wait` that ran the tree's await starts with, in
/// place of the process wait's: its ceiling, 300000 ms when omitted.
pub(super) fn bare_await_started(started: Option<WaitFacts>) -> WaitFacts {
    WaitFacts {
        timeout_ms: Some(
            started
                .and_then(|facts| facts.timeout_ms)
                .unwrap_or(plakous_host_protocol::topology::DEFAULT_WAIT_TIMEOUT_MS)
                .min(plakous_host_protocol::topology::MAX_WAIT_TIMEOUT_MS),
        ),
        ..WaitFacts::default()
    }
}

/// The children an await receipt lists, as a row subject (`c1,c2`).
pub(super) fn await_children(result: &Value) -> Option<String> {
    let receipt = await_receipt(result);
    let ids = receipt
        .get("agents")?
        .as_array()?
        .iter()
        .filter_map(|row| row.get("agent_id").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join(",");
    (!ids.is_empty()).then_some(ids)
}

/// The milestone an `adopt_candidate` call earns from its recorded facts.
pub(super) fn adopt_milestone(
    candidate: &str,
    facts: TopologyCallFacts,
    producer: impl FnOnce(&str) -> Option<(String, Option<String>)>,
) -> Option<AgentMilestone> {
    let (event, files, paths, conflict_candidate) = match facts {
        TopologyCallFacts::Adopted { files_changed } => (
            MilestoneEvent::Adopted,
            Some(u64::from(files_changed)),
            Vec::new(),
            None,
        ),
        TopologyCallFacts::AdoptConflict {
            mut paths,
            candidate,
        } => {
            paths.truncate(MAX_CONFLICT_PATHS);
            (MilestoneEvent::AdoptConflict, None, paths, candidate)
        }
        TopologyCallFacts::Wait(_) => return None,
    };
    let (agent_id, template) = producer(candidate)
        .or_else(|| sealer_named_by(candidate).map(|agent| (agent, None)))
        .unwrap_or_default();
    Some(AgentMilestone {
        agent_id,
        event,
        template,
        text: None,
        duration_ms: None,
        candidate: Some(conflict_candidate.unwrap_or_else(|| candidate.to_owned())),
        files,
        paths,
    })
}

/// The agent a candidate id names when no tree is at hand: `cand-<agent>-a<n>`
/// for an attempt's candidate, `cand-<agent>` for a node without attempts.
fn sealer_named_by(candidate: &str) -> Option<String> {
    let named = candidate.strip_prefix("cand-")?;
    let agent = named
        .rsplit_once("-a")
        .filter(|(_, seq)| !seq.is_empty() && seq.bytes().all(|byte| byte.is_ascii_digit()))
        .map_or(named, |(agent, _)| agent);
    (!agent.is_empty()).then(|| agent.to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
