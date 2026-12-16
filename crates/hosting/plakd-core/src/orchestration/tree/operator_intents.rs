//! Captured tool and operator decisions, folded into agent-local views.

use super::{
    AttemptFailure, AttemptId, NodeStatus, OperationRecord, ProductAgentTree, TopologyError,
    TopologyErrorCode,
};

pub(super) const INTERRUPT_KIND: &str = "interrupt";
pub(super) const SUBMITTED_KIND: &str = "submitted";

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OperatorIntent {
    attempt_id: Option<AttemptId>,
    decision: Decision,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) enum Decision {
    Submitted {
        output_json: String,
    },
    Close {
        held_recovery_required: bool,
        terminal_refusal: Option<AttemptFailure>,
        retain_sealing: bool,
        defer_seal: bool,
        closed_at_ms: u64,
    },
    Interrupt {
        effective: bool,
        /// Why the turn was interrupted; `None` where the writer recorded no
        /// cause.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<InterruptCause>,
    },
    RecoveryAbandoned {
        abandoned_at_ms: u64,
        failure: AttemptFailure,
    },
}

/// Why an anchored interrupt intent interrupted its node's turn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterruptCause {
    /// The operator interrupted this node.
    Operator,
    /// A managing parent's `stop_agent`.
    Parent,
    /// The root's interrupt cascading to its descendants.
    Cascade,
    /// The turn's owner was lost (a crash, a fence, a lease loss).
    OwnerLost,
    /// A planned handoff released the node to another host.
    Handoff,
    /// An explicit stop.
    Stopped,
}

impl ProductAgentTree {
    /// Records `output` as the result of `agent_id`'s `attempt_id`, the
    /// intent a reopened tree restores the attempt's output from.
    pub(super) fn record_submitted(
        &mut self,
        agent_id: &str,
        attempt_id: &AttemptId,
        output: &str,
    ) {
        let intent = OperatorIntent {
            attempt_id: Some(attempt_id.clone()),
            decision: Decision::Submitted {
                output_json: output.to_owned(),
            },
        };
        let Ok(request) = serde_json::to_string(&intent) else {
            return;
        };
        let operation_id = format!("{SUBMITTED_KIND}:{attempt_id}");
        self.operations.insert(
            operation_id.clone(),
            OperationRecord {
                operation_id,
                caller_agent_id: agent_id.to_owned(),
                tool_name: SUBMITTED_KIND.to_owned(),
                request_digest: plakous::model::sha256_hex(&[request.as_bytes()]),
                canonical_request: request,
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.bump();
    }

    /// Child lines whose current attempts have a recorded stop, with the intent key.
    #[must_use]
    pub fn recorded_process_stops(&self) -> Vec<(String, String)> {
        self.nodes
            .values()
            .filter_map(|node| {
                if node.parent_agent_id.is_none() || node.status != NodeStatus::Interrupted {
                    return None;
                }
                let (intent, cause) =
                    self.latest_interrupt(&node.agent_id, node.attempt_id.as_ref()?)?;
                if cause != Some(InterruptCause::Stopped) {
                    return None;
                }
                Some((node.session_locator.clone()?, intent.to_owned()))
            })
            .collect()
    }

    /// Why an interrupted node stopped: the cause its current attempt's
    /// latest interrupt recorded. `None` for a node that is not interrupted
    /// or whose interrupt recorded no cause.
    #[must_use]
    pub fn interrupt_cause_of(&self, agent_id: &str) -> Option<InterruptCause> {
        let node = self.nodes.get(agent_id)?;
        if node.status != NodeStatus::Interrupted {
            return None;
        }
        self.latest_interrupt(agent_id, node.attempt_id.as_ref()?)?
            .1
    }

    /// The latest interrupt intent of `attempt_id` on `agent_id`, by fold
    /// position: its operation id and the cause it recorded (`None` for one
    /// that recorded no cause).
    pub(super) fn latest_interrupt(
        &self,
        agent_id: &str,
        attempt_id: &AttemptId,
    ) -> Option<(&str, Option<InterruptCause>)> {
        self.operations
            .values()
            .filter(|operation| {
                operation.tool_name == INTERRUPT_KIND && operation.caller_agent_id == agent_id
            })
            .filter_map(|operation| {
                let intent: OperatorIntent =
                    serde_json::from_str(&operation.canonical_request).ok()?;
                let Decision::Interrupt { cause, .. } = intent.decision else {
                    return None;
                };
                (intent.attempt_id.as_ref() == Some(attempt_id)).then_some((
                    operation.fold,
                    operation.operation_id.as_str(),
                    cause,
                ))
            })
            .max_by_key(|(fold, ..)| *fold)
            .map(|(_, id, cause)| (id, cause))
    }
}

/// The attempt and exact output carried by a submitted intent, without folding views.
///
/// # Errors
///
/// Refuses a malformed submitted intent or one without an attempt identity.
pub fn submitted_output(
    operation: &OperationRecord,
) -> Result<Option<(AttemptId, String)>, TopologyError> {
    if operation.tool_name != SUBMITTED_KIND {
        return Ok(None);
    }
    let invalid = || {
        TopologyError::new(
            TopologyErrorCode::OperationRecoveryRequired,
            "submitted intent is invalid",
        )
    };
    let intent: OperatorIntent =
        serde_json::from_str(&operation.canonical_request).map_err(|_| invalid())?;
    let Decision::Submitted { output_json } = intent.decision else {
        return Err(invalid());
    };
    Ok(Some((intent.attempt_id.ok_or_else(invalid)?, output_json)))
}
