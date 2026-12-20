//! Operation payloads as typed values: what a phase of a command, call,
//! provider attempt or compaction workflow records.
//!
//! The values are stored as they are, in the typed row bodies of `phases`,
//! so no tag or prose stands for one of them. The turn terminal is the one
//! payload that also leaves the ledger, in the turn's terminal column, and
//! its encoding lives here too.

use crate::runtime::compaction::residency::record::{ResidencyEvidence, ResidencyRequest};
use crate::runtime::compaction::{
    DurableCompactionPublicationEvidence, DurableCompactionRequestRecord,
    DurablePlaceholderEvidence, DurablePlaceholderRequestRecord,
};
use crate::runtime::continuation::RuntimeContinuation;
use crate::runtime::driver::DurableEffectIntentEnvelope;
use crate::runtime::terminal::{
    DurableAgentError, DurableTerminalResultRecord, PendingTerminalResultRecord,
    TERMINAL_RESULT_RECORD_VERSION, TerminalRecordRejection, describe_round_trip_difference,
};
use crate::runtime::{DurableActorCommandEffect, ToolExecutionResult};
use crate::{AgentError, AgentErrorKind, EffectDecisionResolution, SessionWorkflowId, StateError};
use plakous_model::{
    Digest, EntryId, ModelJournalLocator, ModelOperationRoot, ModelResponse, PreparedCallRecord,
    PreparedRoundRecord, ToolCallBlock, TurnId,
};
use serde::{Deserialize, Serialize};

use super::provider_outcome::{ProviderOutcome, TurnBudgets};

#[cfg(test)]
pub(crate) mod fixtures;
mod phases;
pub(in crate::runtime) mod stored_bytes;
#[cfg(test)]
mod tests;
pub use phases::LedgerOperation;
pub(crate) use phases::PhaseKind;
pub(in crate::runtime) use phases::*;

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CommandReport {
    PendingTerminal(Box<PendingTerminalResultRecord>),
    Terminal(Box<DurableTerminalResultRecord>),
    /// A control's applied effect.
    Control(DurableActorCommandEffect),
    SteeringApplied,
    NotApplied(NotApplied),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::runtime) enum NotApplied {
    /// A control the turn ended before applying.
    TurnEnded,
    /// A steer the turn ended before applying.
    SteerUnapplied,
    /// The live terminal closed this pending command.
    ClosedByTerminal,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CallRequest {
    Read {
        binding: Digest,
        call: Box<ToolCallBlock>,
    },
    Mutating(Box<DurableEffectIntentEnvelope>),
    Undispatched {
        binding: Digest,
        call: Box<ToolCallBlock>,
        result_entry: EntryId,
        execution: Box<ToolExecutionResult>,
    },
    Decision(Box<RuntimeContinuation>),
    /// The process session's lifetime binding.
    Process(#[serde(with = "stored_bytes::vec")] Vec<u8>),
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CallReport {
    Effect {
        result_entry: EntryId,
        result: Result<Box<ToolExecutionResult>, DurableAgentError>,
    },
    Decision {
        binding: Digest,
        resolution: EffectDecisionResolution,
    },
    ProcessJoined {
        turn: TurnId,
        #[serde(with = "stored_bytes::fixed")]
        session: [u8; crate::manifest::PROCESS_SESSION_ID_BYTES],
        generation: u64,
    },
    /// An effect decision proven never dispatched.
    NotStarted,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum AttemptRequest {
    Prepared(Box<PreparedCallRecord>),
    /// Only the round projection was kept.
    Projection(Box<PreparedRoundRecord>),
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::runtime) enum Relay {
    Direct,
    /// A relayed dispatch with no locator yet.
    Unlocated,
    Located {
        locator: Box<ModelJournalLocator>,
        budgets: TurnBudgets,
        over_budget: bool,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum AttemptEvidence {
    Round(Box<ProviderOutcome>),
    Summary(Box<ModelResponse>),
    Failure(DurableAgentError),
    /// A relay journal consumed without claiming the request.
    RelayUnclaimed,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CompactionRequest {
    Paid(Box<DurableCompactionRequestRecord>),
    Placeholders(Box<DurablePlaceholderRequestRecord>),
    Residency(Box<ResidencyRequest>),
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CompactionClose {
    Published(Publication),
    /// A settled summary closed without being published; its attempt holds
    /// the summary.
    Kept,
    Failed(DurableAgentError),
    Abandoned,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum Publication {
    Summary(DurableCompactionPublicationEvidence),
    Placeholders(DurablePlaceholderEvidence),
    Residency(Box<ResidencyEvidence>),
}

const TERMINAL_RESULT: &str = "plakous-terminal-result";

fn internal(message: &'static str) -> AgentError {
    AgentError::new(AgentErrorKind::Internal, message)
}

/// Refuses a request whose stored encoding exceeds the operation request
/// bound; `failure` names what could not be encoded.
fn bound_json(value: &impl Serialize, failure: &'static str) -> Result<(), AgentError> {
    let bytes = serde_json::to_vec(value).map_err(|_| internal(failure))?;
    if bytes.is_empty() || bytes.len() > crate::manifest::MAX_RUNTIME_OPERATION_COMPONENT_BYTES {
        return Err(crate::runtime::continuation::runtime_manifest_error(
            StateError::ComponentSize,
        ));
    }
    Ok(())
}

impl CallRequest {
    /// The request to prepare a call with, refused when its stored
    /// encoding exceeds the operation request bound.
    pub(in crate::runtime) fn bounded(self) -> Result<Request, AgentError> {
        self.check_bound()?;
        Ok(Request::Call(self))
    }

    pub(super) fn check_bound(&self) -> Result<(), AgentError> {
        let failure = match self {
            Self::Read { .. } => "tool operation input could not be captured",
            Self::Mutating(_) => "mutating effect intent could not be captured",
            Self::Undispatched { .. } => "rejected tool outcome could not be captured",
            Self::Decision(_) => "runtime continuation could not be canonically encoded",
            Self::Process(_) => "process session binding could not be captured",
        };
        bound_json(self, failure)
    }
}

impl AttemptRequest {
    /// The request to prepare an attempt of `root` with. A compaction's
    /// prepared call is held to the compaction operation budget. A turn's
    /// prepared call is already sealed within the 4 MiB prepared-record
    /// bound, and a projection is a few fixed fields, so neither can reach
    /// the operation request bound.
    pub(in crate::runtime) fn bounded(
        self,
        root: ModelOperationRoot,
    ) -> Result<Request, AgentError> {
        self.check_bound(root)?;
        Ok(Request::Attempt(self))
    }

    pub(super) fn check_bound(&self, root: ModelOperationRoot) -> Result<(), AgentError> {
        if let (Self::Prepared(prepared), ModelOperationRoot::SessionWorkflow(_)) = (self, root) {
            crate::runtime::compaction::record::compaction_operation_bound(prepared)?;
        }
        Ok(())
    }
}

impl CompactionRequest {
    /// The request to prepare a compaction workflow with, held to the
    /// compaction operation budget.
    pub(in crate::runtime) fn bounded(self) -> Result<Request, AgentError> {
        self.check_bound()?;
        Ok(Request::Workflow(self))
    }

    pub(super) fn check_bound(&self) -> Result<(), AgentError> {
        use crate::runtime::compaction::record::compaction_operation_bound;
        match self {
            Self::Paid(request) => compaction_operation_bound(request),
            Self::Placeholders(request) => compaction_operation_bound(request),
            Self::Residency(request) => compaction_operation_bound(request),
        }
    }
}

impl CallReport {
    /// An effect's report of the executor's `result`.
    pub(in crate::runtime) fn effect(
        result_entry: EntryId,
        result: &Result<ToolExecutionResult, AgentError>,
    ) -> Result<Self, AgentError> {
        Ok(Self::Effect {
            result_entry,
            result: match result {
                Ok(execution) => Ok(Box::new(execution.clone())),
                Err(error) => Err(DurableAgentError::from_error(error)?),
            },
        })
    }
}

impl CallUnobserved {
    /// An effect's unknown outcome as its executor reported it.
    pub(in crate::runtime) fn reported(
        result_entry: EntryId,
        result: &Result<ToolExecutionResult, AgentError>,
    ) -> Result<Self, AgentError> {
        let CallReport::Effect {
            result_entry,
            result,
        } = CallReport::effect(result_entry, result)?
        else {
            return Err(internal("an effect report is not an effect's"));
        };
        Ok(Self::Reported {
            result_entry,
            result,
        })
    }
}

impl AttemptRequest {
    pub(in crate::runtime) fn projection(&self) -> PreparedRoundRecord {
        match self {
            Self::Prepared(prepared) => prepared.round_record(),
            Self::Projection(round) => PreparedRoundRecord::clone(round),
        }
    }
}

impl Relay {
    /// A located relay's locator is one a relay could reattach.
    pub(in crate::runtime) fn check(&self) -> Result<(), StateError> {
        match self {
            Self::Located { locator, .. } if !locator_admissible(locator) => {
                Err(StateError::InvalidLedger)
            }
            _ => Ok(()),
        }
    }

    pub(in crate::runtime) fn located(
        locator: &ModelJournalLocator,
        budgets: TurnBudgets,
        over_budget: bool,
    ) -> Result<Self, AgentError> {
        if !locator_admissible(locator) {
            return Err(internal("invalid response journal locator"));
        }
        Ok(Self::Located {
            locator: Box::new(locator.clone()),
            budgets,
            over_budget,
        })
    }
}

fn locator_admissible(locator: &ModelJournalLocator) -> bool {
    locator.deadline_unix_ms != 0
        && !locator.reference.is_empty()
        && locator.reference.len() <= plakous_model::MAX_JOURNAL_REFERENCE_BYTES
        && !locator.decoder.is_empty()
        && locator.decoder.len() <= plakous_model::MAX_JOURNAL_DECODER_BYTES
}

impl AttemptEvidence {
    /// Whether this evidence is one an attempt of `root` records.
    pub(in crate::runtime) fn belongs_to(&self, root: ModelOperationRoot) -> bool {
        match (self, root) {
            (Self::Round(outcome), ModelOperationRoot::Turn(_)) => outcome.coherent(),
            (Self::RelayUnclaimed, ModelOperationRoot::Turn(_))
            | (Self::Summary(_) | Self::Failure(_), ModelOperationRoot::SessionWorkflow(_)) => true,
            _ => false,
        }
    }
}

impl CompactionRequest {
    /// Whether the request belongs to `workflow`.
    pub(in crate::runtime) fn admits(&self, workflow: SessionWorkflowId) -> bool {
        match self {
            Self::Residency(request) => request.admits(workflow),
            Self::Paid(_) | Self::Placeholders(_) => true,
        }
    }
}

impl Publication {
    /// Whether the publication belongs to `workflow`.
    pub(in crate::runtime) fn admits(&self, workflow: SessionWorkflowId) -> bool {
        match self {
            Self::Summary(_) => true,
            Self::Placeholders(publication) => {
                matches!(publication.version, 1 | 2) && publication.workflow_id == workflow
            }
            Self::Residency(publication) => publication.admits(workflow),
        }
    }
}

pub(in crate::runtime) fn encode_terminal_result_record(
    record: &DurableTerminalResultRecord,
) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&(TERMINAL_RESULT, record))
}

/// Reads a terminal result record, saying which way it failed.
pub(in crate::runtime) fn read_terminal_result_record(
    bytes: &[u8],
) -> Result<DurableTerminalResultRecord, TerminalRecordRejection> {
    let (tag, record): (String, DurableTerminalResultRecord) =
        serde_json::from_slice(bytes).map_err(|_| TerminalRecordRejection::Absent)?;
    if tag != TERMINAL_RESULT || record.version != TERMINAL_RESULT_RECORD_VERSION {
        return Err(TerminalRecordRejection::Absent);
    }
    let reencoded =
        encode_terminal_result_record(&record).map_err(|_| TerminalRecordRejection::Absent)?;
    if reencoded.as_slice() != bytes {
        return Err(TerminalRecordRejection::RoundTrip(
            describe_round_trip_difference(bytes, &reencoded),
        ));
    }
    Ok(record)
}
