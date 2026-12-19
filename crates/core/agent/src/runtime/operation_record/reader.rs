//! The reader API every consumer outside the row codec uses.
//!
//! These answers are what a typed operation will hold directly; today they
//! are derived from the transition history and its checkpoint stamps.

use super::command_operation_turn_id;
use crate::runtime::compaction::record::compaction_checkpoint_id;
use crate::{
    AgentError, DurableOperationKind, DurableOperationRecord, DurableOperationState,
    ReconstructiveComponent, SessionStoreError,
};
use plakous_model::{
    Digest, ModelDispatchRetry, ModelOperationRoot, PreparedCallRecord, PreparedRoundRecord, TurnId,
};

/// Where an operation stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OperationClass {
    Prepared,
    DecisionRequired,
    ContinuationRequired,
    Claimed,
    Dispatched,
    /// It may have run; its outcome is not known.
    Unresolved,
    /// One definite outcome is recorded, completed or proven not dispatched.
    Settled,
    /// The outcome is folded into checkpoint authority.
    Folded,
}

/// How a provider attempt's fold closed it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OperationFold {
    Round,
    CompactionApplied,
    CompactionFailed,
    CompactionAbandoned,
}

/// One crossing of the dispatch fence, in order.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Dispatch<'a> {
    /// The relay transmission; `None` for a direct dispatch.
    pub(crate) transmission: Option<&'a ReconstructiveComponent>,
    pub(crate) retry: Option<ModelDispatchRetry>,
}

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

impl DurableOperationRecord {
    pub(crate) fn class(&self) -> OperationClass {
        match self.state() {
            DurableOperationState::Prepared => OperationClass::Prepared,
            DurableOperationState::DecisionRequired(_) => OperationClass::DecisionRequired,
            DurableOperationState::ContinuationRequired(_) => OperationClass::ContinuationRequired,
            DurableOperationState::Claimed(_) => OperationClass::Claimed,
            DurableOperationState::Dispatched => OperationClass::Dispatched,
            DurableOperationState::OutcomeUnknown(_) => OperationClass::Unresolved,
            DurableOperationState::Completed(_) | DurableOperationState::ProvenNotDispatched(_) => {
                OperationClass::Settled
            }
            DurableOperationState::Finalized(_) => OperationClass::Folded,
        }
    }

    /// The logical root, including the turn a root command's request names.
    pub(crate) fn root(&self) -> Option<ModelOperationRoot> {
        self.kind()
            .operation_root()
            .or_else(|| command_operation_turn_id(self).map(ModelOperationRoot::Turn))
    }

    pub(crate) fn turn(&self) -> Option<TurnId> {
        self.root().and_then(ModelOperationRoot::turn_id)
    }

    pub(crate) fn is_folded(&self) -> bool {
        self.class() == OperationClass::Folded
    }

    /// Whether its settlement proved that it never dispatched.
    pub(crate) fn proven_not_dispatched(&self) -> bool {
        self.transitions().iter().any(|transition| {
            matches!(
                transition.state(),
                DurableOperationState::ProvenNotDispatched(_)
            )
        })
    }

    pub(crate) fn dispatches(&self) -> impl Iterator<Item = Dispatch<'_>> {
        self.transitions()
            .iter()
            .filter(|transition| matches!(transition.state(), DurableOperationState::Dispatched))
            .map(|transition| Dispatch {
                transmission: transition.relay_transmission(),
                retry: transition.relay_retry(),
            })
    }

    /// The fold of a provider attempt; `None` until it is folded and for
    /// every other kind.
    pub(crate) fn fold(&self) -> Result<Option<OperationFold>, AgentError> {
        let DurableOperationKind::Provider { root, .. } = self.kind() else {
            return Ok(None);
        };
        let Some(last) = self.transitions().last().filter(|_| self.is_folded()) else {
            return Ok(None);
        };
        let ModelOperationRoot::SessionWorkflow(workflow) = root else {
            return Ok(Some(OperationFold::Round));
        };
        let checkpoint = last.checkpoint_id();
        Ok(Some(
            if checkpoint == compaction_checkpoint_id(*workflow, b"success")? {
                OperationFold::CompactionApplied
            } else if checkpoint == compaction_checkpoint_id(*workflow, b"failed")? {
                OperationFold::CompactionFailed
            } else {
                OperationFold::CompactionAbandoned
            },
        ))
    }

    /// The digest of the newest mutating-effect claim.
    pub(crate) fn claim_digest(&self) -> Option<Digest> {
        self.transitions().iter().rev().find_map(|transition| {
            if let DurableOperationState::Claimed(claim) = transition.state() {
                Some(claim.integrity())
            } else {
                None
            }
        })
    }

    /// A provider attempt's full prepared call, when the ledger kept it.
    pub(crate) fn prepared(&self) -> Option<PreparedCallRecord> {
        matches!(self.kind(), DurableOperationKind::Provider { .. })
            .then(|| serde_json::from_slice(self.request().bytes()).ok())
            .flatten()
    }

    /// A provider attempt's round projection, kept for every attempt.
    pub(crate) fn projection(&self) -> Result<PreparedRoundRecord, AgentError> {
        if !matches!(self.kind(), DurableOperationKind::Provider { .. }) {
            return Err(corrupt());
        }
        match self.prepared() {
            Some(prepared) => Ok(prepared.round_record()),
            None => serde_json::from_slice(self.request().bytes()).map_err(|_| corrupt()),
        }
    }
}
