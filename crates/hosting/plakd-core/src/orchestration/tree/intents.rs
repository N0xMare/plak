//! The hosted tree's VCS stage intents (spec 03 §14.4): one
//! `agent_operations` row of kind `vcs_stage` per effect the tree asks its
//! runner to run, written before the effect is sent and removed in the
//! revision that records its answer.
//!
//! The canonical request is the payload below, encoded and decoded only
//! here. It refuses unknown fields: a later field is a tree schema change.

use plakd_wire_types::vcs::VcsCall;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{AttemptId, CandidateId, OperationRecord, TopologyError, TopologyErrorCode};
use crate::orchestration::protocol::{MessageAgentRequest, WorkspaceStatus};

pub(super) fn encode_call(call: &VcsCall) -> Result<Value, TopologyError> {
    serde_json::to_value(call).map_err(|_| {
        TopologyError::new(
            TopologyErrorCode::OperationRecoveryRequired,
            "vcs call is not encodable",
        )
    })
}

/// One VCS stage the tree asks its runner to run.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VcsStageKind {
    /// Minting a forked child's copy before its line is created.
    Mint,
    /// Sealing a copy into a candidate pin.
    Seal,
    /// Landing a candidate onto the adopter's checkout.
    Adopt,
    /// Removing a discarded copy.
    Unmint,
    /// Dropping a relinquished or empty candidate's pin.
    Unpin,
    /// Removing an idle copy once its coverage is proved.
    Reclaim,
    /// Merging a parent's current state into its child's copy before a
    /// followup.
    Refresh,
}

/// How recovery treats a stage whose step outcome it cannot learn.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VcsStageClass {
    /// Rerun under the next step key: running it twice leaves one result.
    Reproducible,
    /// Not provable either way: the stage faults to `recovery_required`.
    Ambiguous,
}

/// The runner process a step was first sent to, recorded before the send.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VcsDispatch {
    /// The runner's Hello instance on the dispatching connection.
    pub instance: String,
    /// Tree clock, in Unix milliseconds, when the step was recorded sent.
    pub at_ms: i64,
}

/// One VCS stage intent. Its step key is `<operation_id>/<step>`; a step
/// the runner proved never ran is retried under the next step.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VcsStageIntent {
    /// Which stage.
    pub stage: VcsStageKind,
    /// How an unlearnable step settles.
    pub class: VcsStageClass,
    /// The node the stage serves: the child whose copy it touches, or the
    /// adopter.
    pub agent_id: String,
    /// The attempt a mint or seal serves.
    pub attempt_id: Option<AttemptId>,
    /// The candidate it seals, lands or unpins.
    pub candidate_id: Option<CandidateId>,
    /// The workspace row it touches.
    pub workspace_id: Option<String>,
    /// The paired runner name the stage runs on.
    pub runner: String,
    /// The exact `vcs.effect` payload, so every resend carries one digest.
    pub call: Value,
    /// A `vcs.read` asked before the first step is sent; its answer may
    /// settle the stage without the effect.
    pub probe: Option<Value>,
    /// The current step number.
    pub step: u32,
    /// Where the current step was sent, once it was.
    pub dispatched: Option<VcsDispatch>,
    /// Consecutive steps that could not reach the runner, for backoff.
    pub retries: u32,
    /// The workspace status an adopt or seal restores.
    pub resume: Option<WorkspaceStatus>,
    /// Always empty. Review evidence was retired; stored intents still
    /// carry the field.
    pub evidence: Vec<String>,
    /// A seal taken for an idle reclamation reclaims again once recorded.
    pub reclaim: bool,
    /// The parked topology call an adopt, discard or refresh answers once
    /// settled.
    pub parked: Option<ParkedCall>,
    /// The re-task a refresh sends once it settles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mail: Option<HeldMessage>,
}

/// The re-task message a refresh holds until it settles. Unknown fields are
/// ignored so an intent stored with the retired `send_agent_message`
/// arguments still decodes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HeldMessage {
    /// The re-tasked child.
    pub agent_id: String,
    /// The parent's message.
    pub message: String,
}

impl HeldMessage {
    /// The message as `message_agent` arguments.
    #[must_use]
    pub fn request(&self) -> MessageAgentRequest {
        MessageAgentRequest {
            agent_id: self.agent_id.clone(),
            message: self.message.clone(),
            purpose: None,
            in_reply_to: None,
            refresh: Some(false),
        }
    }
}

/// A model's topology call held open until its stage settles.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParkedCall {
    /// The topology receipt that records the call's reply.
    pub receipt: String,
    /// The caller's line object identity.
    pub line: String,
    /// The call identity the line waits on.
    pub call: String,
    /// The caller's attempt, which fences the reply.
    pub attempt: Option<AttemptId>,
}

impl VcsStageIntent {
    /// The operation kind.
    pub const KIND: &'static str = "vcs_stage";

    /// A fresh stage of `stage` for `agent_id` on `runner`, at step zero.
    #[must_use]
    pub fn new(stage: VcsStageKind, agent_id: &str, runner: &str, call: Value) -> Self {
        Self {
            stage,
            class: if stage == VcsStageKind::Adopt {
                VcsStageClass::Ambiguous
            } else {
                VcsStageClass::Reproducible
            },
            agent_id: agent_id.to_owned(),
            attempt_id: None,
            candidate_id: None,
            workspace_id: None,
            runner: runner.to_owned(),
            call,
            probe: None,
            step: 0,
            dispatched: None,
            retries: 0,
            resume: None,
            evidence: Vec::new(),
            reclaim: false,
            parked: None,
            mail: None,
        }
    }

    /// The runner key of the current step.
    #[must_use]
    pub fn step_key(&self, operation_id: &str) -> String {
        format!("{operation_id}/{}", self.step)
    }

    /// This intent as its operation row.
    ///
    /// # Errors
    /// Refuses an intent that cannot be encoded.
    pub fn to_operation(&self, operation_id: &str) -> Result<OperationRecord, TopologyError> {
        let canonical = serde_json::to_string(self).map_err(|_| invalid())?;
        Ok(OperationRecord::intent(
            operation_id.to_owned(),
            &self.agent_id,
            Self::KIND,
            canonical,
        ))
    }

    /// The intent an operation row carries, or `None` for another kind.
    ///
    /// # Errors
    /// Refuses a stage row whose digest or payload does not match.
    pub fn from_operation(operation: &OperationRecord) -> Result<Option<Self>, TopologyError> {
        if operation.tool_name != Self::KIND {
            return Ok(None);
        }
        if operation.request_digest
            != plakous::model::sha256_hex(&[operation.canonical_request.as_bytes()])
        {
            return Err(invalid());
        }
        let intent: Self =
            serde_json::from_str(&operation.canonical_request).map_err(|_| invalid())?;
        if intent.agent_id != operation.caller_agent_id {
            return Err(invalid());
        }
        Ok(Some(intent))
    }
}

fn invalid() -> TopologyError {
    TopologyError::new(
        TopologyErrorCode::OperationRecoveryRequired,
        "vcs_stage intent is invalid",
    )
}
