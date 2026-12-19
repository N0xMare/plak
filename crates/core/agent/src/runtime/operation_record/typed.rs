//! Operation payloads as typed values, and their one byte encoding.
//!
//! Every operation request, evidence and relay body is written by a
//! `to_component` encoder here and read by the decoder beside it. A decoder
//! accepts exactly the bytes its encoder writes and refuses anything else as
//! corrupt. Readers outside the row codec decode the one payload they need
//! through the accessors below. With the test hooks, `phases` also decodes a
//! whole record into its typed phases.

use super::relay_locator_component;
use crate::manifest::decode_exact;
use crate::runtime::compaction::record::compaction_operation_component;
use crate::runtime::compaction::residency::record::{ResidencyEvidence, ResidencyRequest};
use crate::runtime::compaction::{
    DurableCompactionPublicationEvidence, DurableCompactionRequestRecord,
    DurablePlaceholderEvidence, DurablePlaceholderRequestRecord,
};
use crate::runtime::continuation::{RuntimeContinuation, runtime_component};
use crate::runtime::driver::DurableEffectIntentEnvelope;
use crate::runtime::terminal::{
    DurableAgentError, DurableTerminalResultRecord, PendingTerminalResultRecord,
    TERMINAL_RESULT_RECORD_VERSION, TerminalRecordRejection, describe_round_trip_difference,
};
use crate::runtime::{DurableActorCommandEffect, ToolExecutionResult};
use crate::{
    AgentError, AgentErrorKind, DurableOperationKind, DurableOperationRecord,
    DurableOperationState, EffectDecisionResolution, ReconstructiveComponent, RuntimeComponentKind,
    SessionStoreError, SessionWorkflowId,
};
use plakous_model::{
    Digest, EntryId, ModelJournalLocator, ModelOperationRoot, ModelResponse, PreparedCallRecord,
    PreparedRoundRecord, ToolCallBlock, TurnId,
};

use super::provider_outcome::{ProviderOutcome, TurnBudgets};

#[cfg(any(test, feature = "test-hooks"))]
mod phases;
#[cfg(any(test, feature = "test-hooks"))]
pub(in crate::runtime) use phases::*;

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

#[derive(Clone)]
pub(in crate::runtime) enum CommandReport {
    PendingTerminal(Box<PendingTerminalResultRecord>),
    Terminal(Box<DurableTerminalResultRecord>),
    /// A control's applied effect.
    Control(DurableActorCommandEffect),
    SteeringApplied,
    NotApplied(NotApplied),
}

#[derive(Clone)]
pub(in crate::runtime) enum NotApplied {
    /// A control the turn ended before applying.
    TurnEnded,
    /// A steer the turn ended before applying.
    SteerUnapplied,
    /// The live terminal closed this pending command.
    ClosedByTerminal,
}

#[derive(Clone)]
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
    Process(Vec<u8>),
}

#[derive(Clone)]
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
        session: [u8; crate::manifest::PROCESS_SESSION_ID_BYTES],
        generation: u64,
    },
    /// A Code Cell decision proven never dispatched.
    NotStarted,
}

#[derive(Clone)]
pub(in crate::runtime) enum AttemptRequest {
    Prepared(Box<PreparedCallRecord>),
    /// Only the round projection was kept.
    Projection(Box<PreparedRoundRecord>),
}

#[derive(Clone)]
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

#[derive(Clone)]
pub(in crate::runtime) enum AttemptEvidence {
    Round(Box<ProviderOutcome>),
    Summary(Box<ModelResponse>),
    Failure(DurableAgentError),
    RelayUnclaimed,
}

#[derive(Clone)]
pub(in crate::runtime) enum CompactionRequest {
    Paid(Box<DurableCompactionRequestRecord>),
    Placeholders(Box<DurablePlaceholderRequestRecord>),
    Residency(Box<ResidencyRequest>),
}

#[derive(Clone)]
pub(in crate::runtime) enum CompactionClose {
    Published(Publication),
    /// The settled summary, closed as it was.
    Summary(Box<ModelResponse>),
    Failed(DurableAgentError),
    Abandoned,
}

#[derive(Clone)]
pub(in crate::runtime) enum Publication {
    Summary(DurableCompactionPublicationEvidence),
    Placeholders(DurablePlaceholderEvidence),
    Residency(Box<ResidencyEvidence>),
}

/// Abandonment closures: the tag and fixed prose each kind's closure records.
pub(in crate::runtime) const ABANDONED_EFFECT: (&str, &str) = (
    "plakous-agent/abandoned-tool-effect-v1",
    "the process was lost while this tool was running; the command may have \
     run to completion and changed the workspace, its result was never \
     observed or kept in the conversation, any workspace changes remain \
     for review, and it is never replayed",
);
pub(in crate::runtime) const ABANDONED_PROCESS: (&str, &str) = (
    "plakous-agent/abandoned-process-session-v1",
    "this process session's teardown was never proven; its command may have run to \
     completion and changed the workspace, it may still be running, its result was \
     not kept in the conversation, any workspace changes remain for review, \
     and it is never replayed",
);
pub(in crate::runtime) const ABANDONED_COMPACTION: (&str, &str) = (
    "plakous-agent/abandoned-compaction-v1",
    "this compaction's response was never applied; the history is unchanged, the \
     request may have been billed, and it is never replayed",
);
pub(in crate::runtime) const ABANDONED_PROVIDER: (&str, &str) = (
    "plakous-agent/abandoned-provider-attempt-v1",
    "the process was lost before this attempt's outcome was observed; it may \
     have been dispatched and billed, no response was kept, and it is never \
     replayed",
);
pub(in crate::runtime) const NOT_STARTED_DECISION: (&str, &str) = (
    "plakous-agent/abandoned-tool-effect-v1",
    "this Code Cell operation was proven not dispatched and is never replayed",
);
pub(in crate::runtime) const STEERING_APPLIED: &[u8] = b"steering-applied";
pub(in crate::runtime) const STEERING_NOT_APPLIED: &[u8] = b"steering-not-applied-turn-ended";
pub(in crate::runtime) const CONTROL_NOT_APPLIED: &[u8] = b"control-not-applied-turn-ended";
pub(in crate::runtime) const RELAY_UNCLAIMED: &[u8] =
    br#"["plakous-agent/relay-consumed-unclaimed-v1",null]"#;
pub(super) const PROVIDER_OUTCOME: &str = "provider-outcome-v2";
const TERMINAL_RESULT: &str = "plakous-terminal-result";
const TERMINAL_RESULT_PENDING: &str = "plakous-terminal-result-pending";

/// Every evidence tag other than `provider-outcome-v2` that a live driver or
/// a recovery closure of this build writes onto an operation record (spec 01
/// §5.5). A round provider record's evidence carrying any other tag is
/// corrupt.
pub(in crate::runtime) const CLOSURE_TAGS: [&str; 14] = [
    // Live operation and tool dispositions.
    "completed",
    FAILED,
    COMPLETED_TOOL_OUTCOME,
    "completed-tool-outcome-v2",
    FAILED_TOOL_OUTCOME,
    UNDISPATCHED_TOOL,
    JOINED_PROCESS,
    // Recovery closures: abandonment evidence and the not-started terminal
    // `finalize_not_started` records.
    ABANDONED_PROVIDER.0,
    "plakous-agent/relay-consumed-unclaimed-v1",
    ABANDONED_COMPACTION.0,
    ABANDONED_EFFECT.0,
    ABANDONED_PROCESS.0,
    TERMINAL_RESULT_PENDING,
    TERMINAL_RESULT,
];
const COMMAND_TERMINAL_CLOSURE: &str = "command-terminal-closure-v1";
const DECISION_OUTCOME: &str = "plakous-agent/decision-outcome-v2";
const COMPLETED_TOOL_OUTCOME: &str = "completed-tool-outcome-v1";
const FAILED_TOOL_OUTCOME: &str = "failed-tool-outcome-v1";
const UNDISPATCHED_TOOL: &str = "proven-not-dispatched-tool-v1";
const JOINED_PROCESS: &str = "joined-process-session-v1";
const FAILED: &str = "failed";

fn is_prose(bytes: &[u8], prose: (&str, &str)) -> bool {
    decode_exact::<(String, String)>(bytes)
        .is_some_and(|(tag, detail)| tag == prose.0 && detail == prose.1)
}

/// A tagged tuple `(tag, payload)` whose bytes are exactly canonical.
fn tagged<T>(bytes: &[u8], tag: &str) -> Option<T>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    decode_exact::<(String, T)>(bytes).and_then(|(found, value)| (found == tag).then_some(value))
}

/// A flat tagged tuple `(tag, a, b)` whose bytes are exactly canonical.
fn tagged2<A, B>(bytes: &[u8], tag: &str) -> Option<(A, B)>
where
    A: serde::de::DeserializeOwned + serde::Serialize,
    B: serde::de::DeserializeOwned + serde::Serialize,
{
    decode_exact::<(String, A, B)>(bytes).and_then(|(found, a, b)| (found == tag).then_some((a, b)))
}

pub(in crate::runtime) fn command_report(
    record: &DurableOperationRecord,
    bytes: &[u8],
) -> Result<CommandReport, AgentError> {
    if bytes == STEERING_APPLIED {
        return Ok(CommandReport::SteeringApplied);
    }
    if bytes == STEERING_NOT_APPLIED {
        return Ok(CommandReport::NotApplied(NotApplied::SteerUnapplied));
    }
    if bytes == CONTROL_NOT_APPLIED {
        return Ok(CommandReport::NotApplied(NotApplied::TurnEnded));
    }
    if let Some(pending) = decode_pending_terminal_record(bytes) {
        return Ok(CommandReport::PendingTerminal(Box::new(pending)));
    }
    if let Ok(terminal) = read_terminal_result_record(bytes) {
        return Ok(CommandReport::Terminal(Box::new(terminal)));
    }
    if tagged2::<u64, Vec<u8>>(bytes, COMMAND_TERMINAL_CLOSURE).is_some_and(
        |(operation, request)| {
            operation == record.operation_id() && request == record.request().bytes()
        },
    ) {
        return Ok(CommandReport::NotApplied(NotApplied::ClosedByTerminal));
    }
    decode_exact::<DurableActorCommandEffect>(bytes)
        .map(CommandReport::Control)
        .ok_or_else(corrupt)
}

pub(in crate::runtime) fn effect_request(bytes: &[u8]) -> Result<CallRequest, AgentError> {
    if let Some(envelope) = decode_exact::<DurableEffectIntentEnvelope>(bytes) {
        return Ok(CallRequest::Mutating(Box::new(envelope)));
    }
    if let Some((binding, call)) = decode_exact::<(Digest, ToolCallBlock)>(bytes) {
        return Ok(CallRequest::Read {
            binding,
            call: Box::new(call),
        });
    }
    decode_exact::<(String, Digest, ToolCallBlock, EntryId, ToolExecutionResult)>(bytes)
        .filter(|(tag, ..)| tag == UNDISPATCHED_TOOL)
        .map(
            |(_, binding, call, result_entry, execution)| CallRequest::Undispatched {
                binding,
                call: Box::new(call),
                result_entry,
                execution: Box::new(execution),
            },
        )
        .ok_or_else(corrupt)
}

pub(in crate::runtime) fn effect_report(bytes: &[u8]) -> Option<CallReport> {
    if let Some((result_entry, execution)) =
        tagged2::<EntryId, ToolExecutionResult>(bytes, COMPLETED_TOOL_OUTCOME)
    {
        return Some(CallReport::Effect {
            result_entry,
            result: Ok(Box::new(execution)),
        });
    }
    tagged2::<EntryId, DurableAgentError>(bytes, FAILED_TOOL_OUTCOME).map(
        |(result_entry, error)| CallReport::Effect {
            result_entry,
            result: Err(error),
        },
    )
}

pub(in crate::runtime) fn relay(
    transmission: Option<&ReconstructiveComponent>,
) -> Result<Relay, AgentError> {
    let Some(transmission) = transmission else {
        return Ok(Relay::Direct);
    };
    if transmission.bytes() == b"null" {
        return Ok(Relay::Unlocated);
    }
    // A locator the writer would refuse is not one it wrote.
    decode_exact::<(ModelJournalLocator, TurnBudgets, bool)>(transmission.bytes())
        .filter(|(locator, budgets, over_budget)| {
            relay_locator_component(locator, *budgets, *over_budget).is_ok()
        })
        .map(|(locator, budgets, over_budget)| Relay::Located {
            locator: Box::new(locator),
            budgets,
            over_budget,
        })
        .ok_or_else(corrupt)
}

pub(in crate::runtime) fn attempt_evidence(
    root: ModelOperationRoot,
    evidence: &ReconstructiveComponent,
) -> Result<AttemptEvidence, AgentError> {
    let bytes = evidence.bytes();
    match root {
        ModelOperationRoot::Turn(_) => {
            if bytes == RELAY_UNCLAIMED {
                return Ok(AttemptEvidence::RelayUnclaimed);
            }
            ProviderOutcome::decode(evidence)?
                .map(|outcome| AttemptEvidence::Round(Box::new(outcome)))
                .ok_or_else(corrupt)
        }
        ModelOperationRoot::SessionWorkflow(_) => {
            if let Some(response) = decode_exact::<ModelResponse>(bytes) {
                return Ok(AttemptEvidence::Summary(Box::new(response)));
            }
            tagged::<DurableAgentError>(bytes, FAILED)
                .map(AttemptEvidence::Failure)
                .ok_or_else(corrupt)
        }
    }
}

pub(in crate::runtime) fn compaction_request(
    bytes: &[u8],
    workflow: SessionWorkflowId,
) -> Result<CompactionRequest, AgentError> {
    if let Some(placeholders) = decode_exact::<DurablePlaceholderRequestRecord>(bytes) {
        return Ok(CompactionRequest::Placeholders(Box::new(placeholders)));
    }
    if let Some(residency) = ResidencyRequest::decode(bytes, workflow) {
        return Ok(CompactionRequest::Residency(Box::new(residency)));
    }
    decode_exact::<DurableCompactionRequestRecord>(bytes)
        .map(|paid| CompactionRequest::Paid(Box::new(paid)))
        .ok_or_else(corrupt)
}

pub(in crate::runtime) fn summary_or_failure(
    bytes: &[u8],
) -> Option<Result<Box<ModelResponse>, DurableAgentError>> {
    if let Some(response) = decode_exact::<ModelResponse>(bytes) {
        return Some(Ok(Box::new(response)));
    }
    tagged::<DurableAgentError>(bytes, FAILED).map(Err)
}

pub(in crate::runtime) fn compaction_close(
    bytes: &[u8],
    workflow: SessionWorkflowId,
) -> Result<CompactionClose, AgentError> {
    if is_prose(bytes, ABANDONED_COMPACTION) {
        return Ok(CompactionClose::Abandoned);
    }
    if let Some(publication) = decode_exact::<DurableCompactionPublicationEvidence>(bytes) {
        return Ok(CompactionClose::Published(Publication::Summary(
            publication,
        )));
    }
    if let Some(placeholders) = DurablePlaceholderEvidence::decode_publication(bytes, workflow) {
        return Ok(CompactionClose::Published(Publication::Placeholders(
            placeholders,
        )));
    }
    if let Some(residency) = ResidencyEvidence::decode(bytes, workflow) {
        return Ok(CompactionClose::Published(Publication::Residency(
            Box::new(residency),
        )));
    }
    match summary_or_failure(bytes) {
        Some(Ok(response)) => Ok(CompactionClose::Summary(response)),
        Some(Err(error)) => Ok(CompactionClose::Failed(error)),
        None => Err(corrupt()),
    }
}

// Payload decoders and the narrow accessors readers use. Each reader maps a
// refusal to the outcome it had on bytes this build does not write.

impl ProviderOutcome {
    /// Decodes evidence carrying this record. Evidence tagged with one of
    /// [`CLOSURE_TAGS`] is `None`; untagged bytes, any other tag, or a record
    /// that does not decode to its exact canonical bytes, are corrupt.
    pub(in crate::runtime) fn decode(
        evidence: &ReconstructiveComponent,
    ) -> Result<Option<Self>, AgentError> {
        let (tag, _) = serde_json::from_slice::<(String, serde::de::IgnoredAny)>(evidence.bytes())
            .map_err(|_| corrupt())?;
        if tag != PROVIDER_OUTCOME {
            return if CLOSURE_TAGS.contains(&tag.as_str()) {
                Ok(None)
            } else {
                Err(corrupt())
            };
        }
        tagged::<Self>(evidence.bytes(), PROVIDER_OUTCOME)
            .filter(Self::coherent)
            .map(Some)
            .ok_or_else(corrupt)
    }
}

pub(in crate::runtime) fn encode_pending_terminal_record(
    record: PendingTerminalResultRecord,
) -> Result<Vec<u8>, serde_json::Error> {
    serde_json::to_vec(&(TERMINAL_RESULT_PENDING, record))
}

/// The pending terminal record `bytes` carry, if that is what they are.
pub(in crate::runtime) fn decode_pending_terminal_record(
    bytes: &[u8],
) -> Option<PendingTerminalResultRecord> {
    tagged::<PendingTerminalResultRecord>(bytes, TERMINAL_RESULT_PENDING)
        .filter(|record| record.version == TERMINAL_RESULT_RECORD_VERSION)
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

impl ResidencyRequest {
    pub(in crate::runtime) fn decode(bytes: &[u8], workflow: SessionWorkflowId) -> Option<Self> {
        decode_exact::<Self>(bytes).filter(|request| request.admits(workflow))
    }
}

impl ResidencyEvidence {
    pub(in crate::runtime) fn decode(bytes: &[u8], workflow: SessionWorkflowId) -> Option<Self> {
        decode_exact::<Self>(bytes).filter(|evidence| evidence.admits(workflow))
    }
}

impl DurablePlaceholderEvidence {
    pub(in crate::runtime) fn decode_publication(
        bytes: &[u8],
        workflow_id: SessionWorkflowId,
    ) -> Option<Self> {
        let publication: Self = decode_exact(bytes)?;
        (matches!(publication.version, 1 | 2) && publication.workflow_id == workflow_id)
            .then_some(publication)
    }
}

/// A runtime continuation request: an effect decision's or a hosted frame's.
pub(in crate::runtime) fn runtime_continuation(bytes: &[u8]) -> Option<RuntimeContinuation> {
    decode_exact(bytes)
}

/// A provider attempt's request: the prepared call, or only its projection.
pub(in crate::runtime) fn attempt_request(bytes: &[u8]) -> Result<AttemptRequest, AgentError> {
    if let Some(prepared) = decode_exact::<PreparedCallRecord>(bytes) {
        return Ok(AttemptRequest::Prepared(Box::new(prepared)));
    }
    decode_exact::<PreparedRoundRecord>(bytes)
        .map(|round| AttemptRequest::Projection(Box::new(round)))
        .ok_or_else(corrupt)
}

impl AttemptRequest {
    pub(in crate::runtime) fn into_prepared(self) -> Option<PreparedCallRecord> {
        match self {
            Self::Prepared(prepared) => Some(*prepared),
            Self::Projection(_) => None,
        }
    }

    pub(in crate::runtime) fn projection(&self) -> PreparedRoundRecord {
        match self {
            Self::Prepared(prepared) => prepared.round_record(),
            Self::Projection(round) => PreparedRoundRecord::clone(round),
        }
    }
}

/// Whether a provider attempt's `evidence` is the unclaimed relay closure.
pub(in crate::runtime) fn relay_unclaimed(
    record: &DurableOperationRecord,
    evidence: &ReconstructiveComponent,
) -> bool {
    matches!(record.kind(), DurableOperationKind::Provider { root, .. }
        if matches!(attempt_evidence(*root, evidence), Ok(AttemptEvidence::RelayUnclaimed)))
}

/// The digest of a claimed phase, the claimed component's integrity.
pub(in crate::runtime) fn claim_digest(state: &DurableOperationState) -> Option<Digest> {
    match state {
        DurableOperationState::Claimed(claim) => Some(claim.integrity()),
        _ => None,
    }
}

// Encoders: the exact inverse of the decoders above, writing today's bytes.
// Each keeps the error its writer raised when the encoding fails.

fn internal(message: &'static str) -> AgentError {
    AgentError::new(AgentErrorKind::Internal, message)
}

fn operation_component(bytes: Vec<u8>) -> Result<ReconstructiveComponent, AgentError> {
    runtime_component(RuntimeComponentKind::Operation, bytes)
}

/// Plain JSON of `value`; `failure` names what could not be encoded.
fn json_component(
    value: &impl serde::Serialize,
    failure: &'static str,
) -> Result<ReconstructiveComponent, AgentError> {
    operation_component(serde_json::to_vec(value).map_err(|_| internal(failure))?)
}

/// The abandonment closure `prose` records, both as an operation's
/// unobserved outcome and as its fold.
pub(in crate::runtime) fn abandonment(
    prose: (&'static str, &'static str),
) -> Result<ReconstructiveComponent, AgentError> {
    json_component(&prose, "abandonment evidence could not be encoded")
}

pub(in crate::runtime) fn failure_component(
    error: &DurableAgentError,
) -> Result<ReconstructiveComponent, AgentError> {
    json_component(
        &(FAILED, error),
        "operation failure could not be canonicalized",
    )
}

fn effect_outcome(
    result_entry: EntryId,
    result: &Result<Box<ToolExecutionResult>, DurableAgentError>,
) -> Result<ReconstructiveComponent, AgentError> {
    let failure = "completed tool outcome could not be canonicalized";
    match result {
        Ok(execution) => {
            json_component(&(COMPLETED_TOOL_OUTCOME, result_entry, execution), failure)
        }
        Err(error) => json_component(&(FAILED_TOOL_OUTCOME, result_entry, error), failure),
    }
}

impl CommandReport {
    /// `command` is the settled command operation as its op and request;
    /// only the terminal's closure of a pending command records them.
    pub(in crate::runtime) fn to_component(
        &self,
        command: Option<(u64, &ReconstructiveComponent)>,
    ) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::PendingTerminal(record) => operation_component(
                encode_pending_terminal_record(PendingTerminalResultRecord::clone(record))
                    .map_err(|_| internal("terminal turn result could not be canonicalized"))?,
            ),
            Self::Terminal(record) => operation_component(
                encode_terminal_result_record(record)
                    .map_err(|_| internal("terminal result record could not be canonicalized"))?,
            ),
            Self::Control(effect) => {
                json_component(effect, "command effect evidence could not be encoded")
            }
            Self::SteeringApplied => operation_component(STEERING_APPLIED.to_vec()),
            Self::NotApplied(NotApplied::TurnEnded) => {
                operation_component(CONTROL_NOT_APPLIED.to_vec())
            }
            Self::NotApplied(NotApplied::SteerUnapplied) => {
                operation_component(STEERING_NOT_APPLIED.to_vec())
            }
            Self::NotApplied(NotApplied::ClosedByTerminal) => {
                let failure = "unapplied command evidence could not be encoded";
                let (op, request) = command.ok_or_else(|| internal(failure))?;
                json_component(&(COMMAND_TERMINAL_CLOSURE, op, request.bytes()), failure)
            }
        }
    }
}

impl CallRequest {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Read { binding, call } => json_component(
                &(binding, call),
                "tool operation input could not be captured",
            ),
            Self::Mutating(envelope) => {
                json_component(envelope, "mutating effect intent could not be captured")
            }
            Self::Undispatched {
                binding,
                call,
                result_entry,
                execution,
            } => json_component(
                &(UNDISPATCHED_TOOL, binding, call, result_entry, execution),
                "rejected tool outcome could not be captured",
            ),
            Self::Decision(continuation) => continuation.to_component(),
            Self::Process(binding) => operation_component(binding.clone()),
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

    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Effect {
                result_entry,
                result,
            } => effect_outcome(*result_entry, result),
            Self::Decision {
                binding,
                resolution,
            } => json_component(
                &(DECISION_OUTCOME, binding, resolution),
                "decision outcome evidence could not be canonicalized",
            ),
            Self::ProcessJoined {
                turn,
                session,
                generation,
            } => json_component(
                &(JOINED_PROCESS, turn, session, generation),
                "joined process proof could not be encoded",
            ),
            Self::NotStarted => abandonment(NOT_STARTED_DECISION),
        }
    }
}

impl AttemptRequest {
    /// A round's prepared call is plain JSON; a compaction's is bounded.
    pub(in crate::runtime) fn to_component(
        &self,
        root: ModelOperationRoot,
    ) -> Result<ReconstructiveComponent, AgentError> {
        match (self, root) {
            (Self::Prepared(prepared), ModelOperationRoot::Turn(_)) => json_component(
                prepared,
                "prepared provider call record could not be captured",
            ),
            (Self::Prepared(prepared), ModelOperationRoot::SessionWorkflow(_)) => {
                compaction_operation_component(prepared)
            }
            (Self::Projection(round), _) => {
                json_component(round, "prepared round record could not be captured")
            }
        }
    }
}

impl Relay {
    /// The dispatch transition's relay transmission; a direct dispatch has none.
    pub(in crate::runtime) fn to_component(
        &self,
    ) -> Result<Option<ReconstructiveComponent>, AgentError> {
        match self {
            Self::Direct => Ok(None),
            Self::Unlocated => operation_component(b"null".to_vec()).map(Some),
            Self::Located {
                locator,
                budgets,
                over_budget,
            } => relay_locator_component(locator, *budgets, *over_budget).map(Some),
        }
    }
}

impl AttemptEvidence {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Round(outcome) => outcome.component(),
            Self::Summary(response) => compaction_operation_component(response),
            Self::Failure(error) => failure_component(error),
            Self::RelayUnclaimed => operation_component(RELAY_UNCLAIMED.to_vec()),
        }
    }
}

impl CompactionRequest {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Paid(request) => compaction_operation_component(request),
            Self::Placeholders(request) => compaction_operation_component(request),
            Self::Residency(request) => compaction_operation_component(request),
        }
    }
}

/// A settled workflow's evidence, its summary or its failure; its provider
/// attempt records the same bytes.
pub(in crate::runtime) fn settled_workflow_component(
    result: &Result<Box<ModelResponse>, DurableAgentError>,
) -> Result<ReconstructiveComponent, AgentError> {
    match result {
        Ok(response) => compaction_operation_component(response),
        Err(error) => failure_component(error),
    }
}

impl CompactionClose {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Published(publication) => publication.to_component(),
            Self::Summary(response) => compaction_operation_component(response),
            Self::Failed(error) => failure_component(error),
            Self::Abandoned => abandonment(ABANDONED_COMPACTION),
        }
    }
}

impl Publication {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Summary(publication) => json_component(
                publication,
                "compaction publication evidence could not be encoded",
            ),
            Self::Placeholders(publication) => compaction_operation_component(publication),
            Self::Residency(publication) => compaction_operation_component(publication),
        }
    }
}

impl RuntimeContinuation {
    /// A decision's request or a hosted frame's request and evidence.
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        json_component(
            self,
            match self {
                Self::AwaitEffectDecisionV1(_) => {
                    "runtime continuation could not be canonically encoded"
                }
                Self::AwaitServerPauseV1(_) => {
                    "hosted round continuation could not be canonically encoded"
                }
            },
        )
    }
}

/// An offline placeholders request from its JSON fields, written through its
/// typed encoder, for fixtures outside the runtime.
#[cfg(test)]
pub(crate) fn placeholder_request_fixture(
    fields: serde_json::Value,
) -> Result<ReconstructiveComponent, AgentError> {
    let request = serde_json::from_value::<DurablePlaceholderRequestRecord>(fields)
        .map_err(|_| internal("placeholder request fixture does not decode"))?;
    CompactionRequest::Placeholders(Box::new(request)).to_component()
}

#[cfg(test)]
mod tests;
