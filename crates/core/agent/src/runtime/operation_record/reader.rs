//! The reader API every consumer outside the row codec uses: answers each
//! typed operation holds directly.

use super::typed::{AttemptFold, LedgerOperation, PhaseKind, Relay};
use crate::{AgentError, SessionStoreError};
use plakous_model::{Digest, ModelDispatchRetry, PreparedCallRecord, PreparedRoundRecord};

/// Where an operation stands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OperationClass {
    Prepared,
    DecisionRequired,
    Claimed,
    Dispatched,
    /// It may have run; its outcome is not known.
    Unresolved,
    /// One definite outcome is recorded, completed or proven not dispatched.
    Settled,
    /// The outcome is folded into checkpoint authority.
    Folded,
}

/// One crossing of the dispatch fence, in order.
#[derive(Clone, Copy)]
pub(in crate::runtime) struct Dispatch<'a> {
    /// The relay transmission an attempt recorded; `None` for any other
    /// operation's dispatch.
    pub(in crate::runtime) relay: Option<&'a Relay>,
    pub(in crate::runtime) retry: Option<ModelDispatchRetry>,
}

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

impl LedgerOperation {
    /// The continuation an effect decision was prepared with.
    pub(in crate::runtime) fn decision_continuation(
        &self,
    ) -> Option<&crate::runtime::continuation::RuntimeContinuation> {
        match &self.operation().as_call()?.request {
            super::typed::CallRequest::Decision(continuation) => Some(continuation),
            _ => None,
        }
    }

    /// Whether a provider attempt settled as a relay journal consumed
    /// without claiming its request.
    pub(crate) fn relay_unclaimed(&self) -> bool {
        matches!(
            self.class(),
            OperationClass::Settled | OperationClass::Folded
        ) && self
            .operation()
            .as_attempt()
            .and_then(super::typed::AttemptOp::evidence)
            .is_some_and(|evidence| {
                matches!(evidence, super::typed::AttemptEvidence::RelayUnclaimed)
            })
    }

    /// Whether its newest phase is a settlement it reached by dispatching.
    pub(crate) fn completed(&self) -> bool {
        self.operation().last_kind()
            == Some(PhaseKind::Settled {
                not_dispatched: false,
            })
    }

    /// Whether its settlement proved that it never dispatched.
    pub(crate) fn proven_not_dispatched(&self) -> bool {
        self.phase_kinds().contains(&PhaseKind::Settled {
            not_dispatched: true,
        })
    }

    pub(in crate::runtime) fn dispatches(&self) -> Vec<Dispatch<'_>> {
        if let Some(attempt) = self.operation().as_attempt() {
            return attempt
                .transmissions()
                .map(|(relay, retry)| Dispatch {
                    relay: Some(relay),
                    retry,
                })
                .collect();
        }
        self.phase_kinds()
            .into_iter()
            .filter(|kind| *kind == PhaseKind::Dispatched)
            .map(|_| Dispatch {
                relay: None,
                retry: None,
            })
            .collect()
    }

    /// The fold of a provider attempt; `None` until it is folded and for
    /// every other kind. Only a compaction attempt folds as applied or
    /// failed.
    pub(in crate::runtime) fn fold(&self) -> Option<AttemptFold> {
        self.operation().as_attempt()?.fold()
    }

    /// The digest of the mutating-effect claim.
    pub(crate) fn claim_digest(&self) -> Option<Digest> {
        self.operation()
            .as_call()
            .and_then(super::typed::CallOp::claim_digest)
    }

    /// A provider attempt's full prepared call, when the ledger kept it.
    pub(crate) fn prepared(&self) -> Option<PreparedCallRecord> {
        self.operation()
            .as_attempt()
            .and_then(super::typed::AttemptOp::prepared)
            .cloned()
    }

    /// A provider attempt's round projection, kept for every attempt.
    pub(crate) fn projection(&self) -> Result<PreparedRoundRecord, AgentError> {
        self.operation()
            .as_attempt()
            .map(super::typed::AttemptOp::projection)
            .ok_or_else(corrupt)
    }
}
