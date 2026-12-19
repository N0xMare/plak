//! Typed operations beside the records.
//!
//! `Operation::from_record` reads a record's request and every transition
//! into typed phases and refuses any encoding this build does not write.
//! The record stays the authority until the ledger stores these values; the
//! payload types are runtime-private, so they live here until then.
#![allow(
    dead_code,
    reason = "the decoder runs only under test hooks (oracle O2) until readers move onto these payloads in the next step"
)]

use super::reader::OperationClass;
use super::relay_locator_component;
use crate::manifest::decode_exact;
use crate::manifest::{ProcessSessionId, ProcessSessionOwnerGeneration};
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
    encode_pending_terminal_record, encode_terminal_result_record,
};
use crate::runtime::{DurableActorCommandEffect, ToolExecutionResult};
use crate::{
    AgentError, AgentErrorKind, DurableOperationKind, DurableOperationRecord,
    DurableOperationState, DurableOperationTransition, EffectDecisionResolution,
    ReconstructiveComponent, RuntimeComponentKind, SessionStoreError, SessionWorkflowId,
};
use plakous_model::{
    AttemptId, CallId, Digest, EntryId, ModelDispatchRetry, ModelJournalLocator,
    ModelOperationRoot, ModelResponse, PreparedCallRecord, PreparedRoundRecord, ToolCallBlock,
    TurnId,
};

use super::provider_outcome::{ProviderOutcome, TurnBudgets};

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

/// One operation as its identity and ordered typed phases.
#[derive(Clone)]
pub(in crate::runtime) enum Operation {
    Command(CommandOp),
    Call(CallOp),
    Attempt(AttemptOp),
    Workflow(WorkflowOp),
    Frame(FrameOp),
}

#[derive(Clone)]
pub(in crate::runtime) struct CommandOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: Option<TurnId>,
    pub(in crate::runtime) phases: Vec<CommandPhase>,
}

#[derive(Clone)]
pub(in crate::runtime) enum CommandPhase {
    Prepared,
    Dispatched,
    Settled {
        not_dispatched: bool,
        report: CommandReport,
    },
    Closed(CommandReport),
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
pub(in crate::runtime) struct CallOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: TurnId,
    pub(in crate::runtime) phases: Vec<CallPhase>,
}

#[derive(Clone)]
pub(in crate::runtime) enum CallIntent {
    Effect {
        attempt: AttemptId,
        call: CallId,
        source_index: u32,
        mutating: bool,
    },
    Decision {
        attempt: AttemptId,
        call: CallId,
    },
    Process {
        session: ProcessSessionId,
        owner_generation: ProcessSessionOwnerGeneration,
    },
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
pub(in crate::runtime) enum CallPhase {
    Prepared {
        intent: CallIntent,
        request: CallRequest,
    },
    DecisionRequired,
    Claimed {
        claim: Vec<u8>,
        digest: Digest,
    },
    Dispatched,
    Unresolved(CallUnobserved),
    Settled {
        outcome: CallOutcome,
        report: CallReport,
    },
    Folded(Fold),
}

#[derive(Clone)]
pub(in crate::runtime) enum CallUnobserved {
    /// The executor's report, which may be a full execution result the
    /// executor flagged as uncertain (`driver/effects.rs`, `driver/tools.rs`).
    Reported {
        result_entry: EntryId,
        result: Result<Box<ToolExecutionResult>, DurableAgentError>,
    },
    Abandoned,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum CallOutcome {
    Completed,
    Failed,
    NotRun,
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

/// What a fold carries: the evidence of the phase before it, or the
/// abandonment closure appended after an earlier reported outcome.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum Fold {
    Kept,
    Abandoned,
}

#[derive(Clone)]
pub(in crate::runtime) struct AttemptOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) attempt: AttemptId,
    pub(in crate::runtime) root: ModelOperationRoot,
    pub(in crate::runtime) phases: Vec<AttemptPhase>,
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
pub(in crate::runtime) enum AttemptPhase {
    Prepared(AttemptRequest),
    Dispatched(Relay),
    RelayRetry {
        retry: ModelDispatchRetry,
        relay: Relay,
    },
    Unresolved(AttemptUnobserved),
    Settled {
        not_dispatched: bool,
        evidence: AttemptEvidence,
    },
    Folded(Fold),
}

#[derive(Clone)]
pub(in crate::runtime) enum AttemptUnobserved {
    Reported(AttemptEvidence),
    Abandoned,
}

#[derive(Clone)]
pub(in crate::runtime) enum AttemptEvidence {
    Round(Box<ProviderOutcome>),
    Summary(Box<ModelResponse>),
    Failure(DurableAgentError),
    RelayUnclaimed,
}

#[derive(Clone)]
pub(in crate::runtime) struct WorkflowOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) workflow: SessionWorkflowId,
    pub(in crate::runtime) request: CompactionRequest,
    pub(in crate::runtime) phases: Vec<WorkflowPhase>,
}

#[derive(Clone)]
pub(in crate::runtime) enum CompactionRequest {
    Paid(Box<DurableCompactionRequestRecord>),
    Placeholders(Box<DurablePlaceholderRequestRecord>),
    Residency(Box<ResidencyRequest>),
}

#[derive(Clone)]
pub(in crate::runtime) enum WorkflowPhase {
    Prepared,
    Dispatched,
    Unresolved(WorkflowUnobserved),
    Settled {
        not_dispatched: bool,
        result: Result<Box<ModelResponse>, DurableAgentError>,
    },
    Closed(CompactionClose),
}

#[derive(Clone)]
pub(in crate::runtime) enum WorkflowUnobserved {
    Reported(DurableAgentError),
    Abandoned,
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

#[derive(Clone)]
pub(in crate::runtime) struct FrameOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: TurnId,
    pub(in crate::runtime) attempt: AttemptId,
    pub(in crate::runtime) continuation: Box<RuntimeContinuation>,
    pub(in crate::runtime) closed: bool,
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

/// A flat tagged tuple `(tag, a, b, c)` whose bytes are exactly canonical.
fn tagged3<A, B, C>(bytes: &[u8], tag: &str) -> Option<(A, B, C)>
where
    A: serde::de::DeserializeOwned + serde::Serialize,
    B: serde::de::DeserializeOwned + serde::Serialize,
    C: serde::de::DeserializeOwned + serde::Serialize,
{
    decode_exact::<(String, A, B, C)>(bytes)
        .and_then(|(found, a, b, c)| (found == tag).then_some((a, b, c)))
}

fn evidence_of(state: &DurableOperationState) -> Option<&ReconstructiveComponent> {
    match state {
        DurableOperationState::Claimed(evidence)
        | DurableOperationState::ContinuationRequired(evidence)
        | DurableOperationState::Completed(evidence)
        | DurableOperationState::ProvenNotDispatched(evidence)
        | DurableOperationState::OutcomeUnknown(evidence)
        | DurableOperationState::Finalized(evidence) => Some(evidence),
        DurableOperationState::Prepared
        | DurableOperationState::DecisionRequired(_)
        | DurableOperationState::Dispatched => None,
    }
}

/// A fold keeps the evidence before it, or closes an earlier reported
/// outcome as abandoned.
fn fold(
    transitions: &[DurableOperationTransition],
    index: usize,
    evidence: &ReconstructiveComponent,
    abandoned: (&str, &str),
) -> Result<Fold, AgentError> {
    let previous = index
        .checked_sub(1)
        .and_then(|before| transitions.get(before))
        .and_then(|transition| evidence_of(transition.state()));
    if previous.is_some_and(|previous| previous.bytes() == evidence.bytes()) {
        Ok(Fold::Kept)
    } else if is_prose(evidence.bytes(), abandoned) {
        Ok(Fold::Abandoned)
    } else {
        Err(corrupt())
    }
}

impl Operation {
    /// Reads one record into typed phases; any encoding this build does not
    /// write is corrupt.
    pub(in crate::runtime) fn from_record(
        record: &DurableOperationRecord,
    ) -> Result<Self, AgentError> {
        let op = record.operation_id();
        Ok(match record.kind() {
            DurableOperationKind::Command { turn_id } => Self::Command(CommandOp {
                op,
                turn: *turn_id,
                phases: command_phases(record)?,
            }),
            DurableOperationKind::Effect {
                turn_id,
                attempt_id,
                call_id,
                source_index,
            } => {
                let request = effect_request(record.request().bytes())?;
                let intent = CallIntent::Effect {
                    attempt: *attempt_id,
                    call: *call_id,
                    source_index: *source_index,
                    mutating: matches!(request, CallRequest::Mutating(_)),
                };
                Self::Call(CallOp {
                    op,
                    turn: *turn_id,
                    phases: call_phases(record, &intent, request)?,
                })
            }
            DurableOperationKind::EffectDecision {
                turn_id,
                attempt_id,
                call_id,
            } => {
                let continuation = decode_exact::<RuntimeContinuation>(record.request().bytes())
                    .filter(|frame| matches!(frame, RuntimeContinuation::AwaitEffectDecisionV1(_)))
                    .ok_or_else(corrupt)?;
                let intent = CallIntent::Decision {
                    attempt: *attempt_id,
                    call: *call_id,
                };
                let request = CallRequest::Decision(Box::new(continuation));
                Self::Call(CallOp {
                    op,
                    turn: *turn_id,
                    phases: call_phases(record, &intent, request)?,
                })
            }
            DurableOperationKind::ProcessSession {
                turn_id,
                session_id,
                owner_generation,
            } => {
                let intent = CallIntent::Process {
                    session: *session_id,
                    owner_generation: *owner_generation,
                };
                let request = CallRequest::Process(record.request().bytes().to_vec());
                Self::Call(CallOp {
                    op,
                    turn: *turn_id,
                    phases: call_phases(record, &intent, request)?,
                })
            }
            DurableOperationKind::Provider { root, attempt_id } => Self::Attempt(AttemptOp {
                op,
                attempt: *attempt_id,
                root: *root,
                phases: attempt_phases(record, *root)?,
            }),
            DurableOperationKind::Compaction { workflow_id } => {
                let (request, phases) = workflow_phases(record, *workflow_id)?;
                Self::Workflow(WorkflowOp {
                    op,
                    workflow: *workflow_id,
                    request,
                    phases,
                })
            }
            DurableOperationKind::ServerPauseContinuation {
                turn_id,
                attempt_id,
            } => Self::Frame(frame(record, *turn_id, *attempt_id)?),
            DurableOperationKind::Commit { .. } => return Err(corrupt()),
        })
    }

    pub(in crate::runtime) const fn op(&self) -> u64 {
        match self {
            Self::Command(command) => command.op,
            Self::Call(call) => call.op,
            Self::Attempt(attempt) => attempt.op,
            Self::Workflow(workflow) => workflow.op,
            Self::Frame(frame) => frame.op,
        }
    }

    pub(in crate::runtime) fn class(&self) -> OperationClass {
        match self {
            Self::Command(command) => match command.phases.last() {
                None | Some(CommandPhase::Prepared) => OperationClass::Prepared,
                Some(CommandPhase::Dispatched) => OperationClass::Dispatched,
                Some(CommandPhase::Settled { .. }) => OperationClass::Settled,
                Some(CommandPhase::Closed(_)) => OperationClass::Folded,
            },
            Self::Call(call) => match call.phases.last() {
                None | Some(CallPhase::Prepared { .. }) => OperationClass::Prepared,
                Some(CallPhase::DecisionRequired) => OperationClass::DecisionRequired,
                Some(CallPhase::Claimed { .. }) => OperationClass::Claimed,
                Some(CallPhase::Dispatched) => OperationClass::Dispatched,
                Some(CallPhase::Unresolved(_)) => OperationClass::Unresolved,
                Some(CallPhase::Settled { .. }) => OperationClass::Settled,
                Some(CallPhase::Folded(_)) => OperationClass::Folded,
            },
            Self::Attempt(attempt) => match attempt.phases.last() {
                None | Some(AttemptPhase::Prepared(_)) => OperationClass::Prepared,
                Some(AttemptPhase::Dispatched(_) | AttemptPhase::RelayRetry { .. }) => {
                    OperationClass::Dispatched
                }
                Some(AttemptPhase::Unresolved(_)) => OperationClass::Unresolved,
                Some(AttemptPhase::Settled { .. }) => OperationClass::Settled,
                Some(AttemptPhase::Folded(_)) => OperationClass::Folded,
            },
            Self::Workflow(workflow) => match workflow.phases.last() {
                None | Some(WorkflowPhase::Prepared) => OperationClass::Prepared,
                Some(WorkflowPhase::Dispatched) => OperationClass::Dispatched,
                Some(WorkflowPhase::Unresolved(_)) => OperationClass::Unresolved,
                Some(WorkflowPhase::Settled { .. }) => OperationClass::Settled,
                Some(WorkflowPhase::Closed(_)) => OperationClass::Folded,
            },
            Self::Frame(frame) if frame.closed => OperationClass::Folded,
            Self::Frame(_) => OperationClass::ContinuationRequired,
        }
    }
}

fn command_report(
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
    if let Some(pending) = crate::runtime::terminal::decode_pending_terminal_record(bytes) {
        return Ok(CommandReport::PendingTerminal(Box::new(pending)));
    }
    if let Ok(terminal) = crate::runtime::terminal::read_terminal_result_record(bytes) {
        return Ok(CommandReport::Terminal(Box::new(terminal)));
    }
    if let Some((operation, request)) = tagged2::<u64, Vec<u8>>(bytes, COMMAND_TERMINAL_CLOSURE)
        .filter(|(operation, request)| {
            *operation == record.operation_id() && request == record.request().bytes()
        })
    {
        let _ = (operation, request);
        return Ok(CommandReport::NotApplied(NotApplied::ClosedByTerminal));
    }
    decode_exact::<DurableActorCommandEffect>(bytes)
        .map(CommandReport::Control)
        .ok_or_else(corrupt)
}

fn command_phases(record: &DurableOperationRecord) -> Result<Vec<CommandPhase>, AgentError> {
    record
        .transitions()
        .iter()
        .map(|transition| {
            Ok(match transition.state() {
                DurableOperationState::Prepared => CommandPhase::Prepared,
                DurableOperationState::Dispatched => CommandPhase::Dispatched,
                DurableOperationState::Completed(evidence) => CommandPhase::Settled {
                    not_dispatched: false,
                    report: command_report(record, evidence.bytes())?,
                },
                DurableOperationState::ProvenNotDispatched(evidence) => CommandPhase::Settled {
                    not_dispatched: true,
                    report: command_report(record, evidence.bytes())?,
                },
                DurableOperationState::Finalized(evidence) => {
                    CommandPhase::Closed(command_report(record, evidence.bytes())?)
                }
                _ => return Err(corrupt()),
            })
        })
        .collect()
}

fn effect_request(bytes: &[u8]) -> Result<CallRequest, AgentError> {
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

fn effect_report(bytes: &[u8]) -> Option<CallReport> {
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

fn call_report(intent: &CallIntent, bytes: &[u8]) -> Result<CallReport, AgentError> {
    match intent {
        CallIntent::Effect { .. } => effect_report(bytes),
        CallIntent::Decision { .. } => {
            if is_prose(bytes, NOT_STARTED_DECISION) {
                Some(CallReport::NotStarted)
            } else {
                tagged2::<Digest, EffectDecisionResolution>(bytes, DECISION_OUTCOME).map(
                    |(binding, resolution)| CallReport::Decision {
                        binding,
                        resolution,
                    },
                )
            }
        }
        CallIntent::Process { .. } => tagged3::<
            TurnId,
            [u8; crate::manifest::PROCESS_SESSION_ID_BYTES],
            u64,
        >(bytes, JOINED_PROCESS)
        .map(|(turn, session, generation)| CallReport::ProcessJoined {
            turn,
            session,
            generation,
        }),
    }
    .ok_or_else(corrupt)
}

fn call_unobserved(intent: &CallIntent, bytes: &[u8]) -> Result<CallUnobserved, AgentError> {
    let abandoned = match intent {
        CallIntent::Effect { .. } => ABANDONED_EFFECT,
        CallIntent::Process { .. } => ABANDONED_PROCESS,
        CallIntent::Decision { .. } => return Err(corrupt()),
    };
    if is_prose(bytes, abandoned) {
        return Ok(CallUnobserved::Abandoned);
    }
    match effect_report(bytes) {
        Some(CallReport::Effect {
            result_entry,
            result,
        }) if matches!(intent, CallIntent::Effect { .. }) => Ok(CallUnobserved::Reported {
            result_entry,
            result,
        }),
        _ => Err(corrupt()),
    }
}

fn call_phases(
    record: &DurableOperationRecord,
    intent: &CallIntent,
    request: CallRequest,
) -> Result<Vec<CallPhase>, AgentError> {
    let abandoned = match intent {
        CallIntent::Effect { .. } | CallIntent::Decision { .. } => ABANDONED_EFFECT,
        CallIntent::Process { .. } => ABANDONED_PROCESS,
    };
    let transitions = record.transitions();
    let mut phases = Vec::with_capacity(transitions.len());
    let mut prepared = Some((intent.clone(), request));
    for (index, transition) in transitions.iter().enumerate() {
        phases.push(match transition.state() {
            DurableOperationState::Prepared => {
                let (intent, request) = prepared.take().ok_or_else(corrupt)?;
                CallPhase::Prepared { intent, request }
            }
            DurableOperationState::DecisionRequired(pending)
                if matches!(intent, CallIntent::Decision { .. })
                    && pending.request() == record.request() =>
            {
                CallPhase::DecisionRequired
            }
            DurableOperationState::Claimed(claim)
                if matches!(intent, CallIntent::Effect { mutating: true, .. }) =>
            {
                CallPhase::Claimed {
                    claim: claim.bytes().to_vec(),
                    digest: claim.integrity(),
                }
            }
            DurableOperationState::Dispatched => CallPhase::Dispatched,
            DurableOperationState::OutcomeUnknown(evidence) => {
                CallPhase::Unresolved(call_unobserved(intent, evidence.bytes())?)
            }
            DurableOperationState::Completed(evidence) => {
                let report = call_report(intent, evidence.bytes())?;
                let outcome = match &report {
                    CallReport::Effect { result: Err(_), .. } => CallOutcome::Failed,
                    _ => CallOutcome::Completed,
                };
                CallPhase::Settled { outcome, report }
            }
            DurableOperationState::ProvenNotDispatched(evidence) => CallPhase::Settled {
                outcome: CallOutcome::NotRun,
                report: call_report(intent, evidence.bytes())?,
            },
            DurableOperationState::Finalized(evidence) => {
                CallPhase::Folded(fold(transitions, index, evidence, abandoned)?)
            }
            _ => return Err(corrupt()),
        });
    }
    Ok(phases)
}

fn relay(transmission: Option<&ReconstructiveComponent>) -> Result<Relay, AgentError> {
    let Some(transmission) = transmission else {
        return Ok(Relay::Direct);
    };
    if transmission.bytes() == b"null" {
        return Ok(Relay::Unlocated);
    }
    decode_exact::<(ModelJournalLocator, TurnBudgets, bool)>(transmission.bytes())
        .map(|(locator, budgets, over_budget)| Relay::Located {
            locator: Box::new(locator),
            budgets,
            over_budget,
        })
        .ok_or_else(corrupt)
}

fn attempt_evidence(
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

fn attempt_phases(
    record: &DurableOperationRecord,
    root: ModelOperationRoot,
) -> Result<Vec<AttemptPhase>, AgentError> {
    let abandoned = match root {
        ModelOperationRoot::Turn(_) => ABANDONED_PROVIDER,
        ModelOperationRoot::SessionWorkflow(_) => ABANDONED_COMPACTION,
    };
    let bytes = record.request().bytes();
    let mut request = Some(
        if let Some(prepared) = decode_exact::<PreparedCallRecord>(bytes) {
            AttemptRequest::Prepared(Box::new(prepared))
        } else {
            AttemptRequest::Projection(Box::new(
                decode_exact::<PreparedRoundRecord>(bytes).ok_or_else(corrupt)?,
            ))
        },
    );
    let transitions = record.transitions();
    let mut phases = Vec::with_capacity(transitions.len());
    for (index, transition) in transitions.iter().enumerate() {
        phases.push(match transition.state() {
            DurableOperationState::Prepared => {
                AttemptPhase::Prepared(request.take().ok_or_else(corrupt)?)
            }
            DurableOperationState::Dispatched => {
                let relay = relay(transition.relay_transmission())?;
                match transition.relay_retry() {
                    Some(retry) => AttemptPhase::RelayRetry { retry, relay },
                    None => AttemptPhase::Dispatched(relay),
                }
            }
            DurableOperationState::OutcomeUnknown(evidence) => {
                AttemptPhase::Unresolved(if is_prose(evidence.bytes(), abandoned) {
                    AttemptUnobserved::Abandoned
                } else {
                    AttemptUnobserved::Reported(attempt_evidence(root, evidence)?)
                })
            }
            DurableOperationState::Completed(evidence) => AttemptPhase::Settled {
                not_dispatched: false,
                evidence: attempt_evidence(root, evidence)?,
            },
            DurableOperationState::ProvenNotDispatched(evidence) => AttemptPhase::Settled {
                not_dispatched: true,
                evidence: attempt_evidence(root, evidence)?,
            },
            DurableOperationState::Finalized(evidence) => {
                AttemptPhase::Folded(fold(transitions, index, evidence, abandoned)?)
            }
            _ => return Err(corrupt()),
        });
    }
    Ok(phases)
}

fn compaction_request(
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

fn summary_or_failure(bytes: &[u8]) -> Option<Result<Box<ModelResponse>, DurableAgentError>> {
    if let Some(response) = decode_exact::<ModelResponse>(bytes) {
        return Some(Ok(Box::new(response)));
    }
    tagged::<DurableAgentError>(bytes, FAILED).map(Err)
}

fn workflow_phases(
    record: &DurableOperationRecord,
    workflow: SessionWorkflowId,
) -> Result<(CompactionRequest, Vec<WorkflowPhase>), AgentError> {
    let request = compaction_request(record.request().bytes(), workflow)?;
    let phases = record
        .transitions()
        .iter()
        .map(|transition| {
            Ok(match transition.state() {
                DurableOperationState::Prepared => WorkflowPhase::Prepared,
                DurableOperationState::Dispatched => WorkflowPhase::Dispatched,
                DurableOperationState::OutcomeUnknown(evidence) => {
                    WorkflowPhase::Unresolved(if is_prose(evidence.bytes(), ABANDONED_COMPACTION) {
                        WorkflowUnobserved::Abandoned
                    } else {
                        WorkflowUnobserved::Reported(
                            tagged::<DurableAgentError>(evidence.bytes(), FAILED)
                                .ok_or_else(corrupt)?,
                        )
                    })
                }
                DurableOperationState::Completed(evidence) => WorkflowPhase::Settled {
                    not_dispatched: false,
                    result: summary_or_failure(evidence.bytes()).ok_or_else(corrupt)?,
                },
                DurableOperationState::ProvenNotDispatched(evidence) => WorkflowPhase::Settled {
                    not_dispatched: true,
                    result: summary_or_failure(evidence.bytes()).ok_or_else(corrupt)?,
                },
                DurableOperationState::Finalized(evidence) => {
                    WorkflowPhase::Closed(compaction_close(evidence.bytes(), workflow)?)
                }
                _ => return Err(corrupt()),
            })
        })
        .collect::<Result<_, AgentError>>()?;
    Ok((request, phases))
}

fn compaction_close(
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

fn frame(
    record: &DurableOperationRecord,
    turn: TurnId,
    attempt: AttemptId,
) -> Result<FrameOp, AgentError> {
    let continuation = decode_exact::<RuntimeContinuation>(record.request().bytes())
        .filter(|frame| matches!(frame, RuntimeContinuation::AwaitServerPauseV1(_)))
        .ok_or_else(corrupt)?;
    let same = |evidence: &ReconstructiveComponent| evidence == record.request();
    let closed = match record.transitions() {
        [only] => match only.state() {
            DurableOperationState::ContinuationRequired(evidence) if same(evidence) => false,
            _ => return Err(corrupt()),
        },
        [first, last] => match (first.state(), last.state()) {
            (
                DurableOperationState::ContinuationRequired(open),
                DurableOperationState::Finalized(closed),
            ) if same(open) && same(closed) => true,
            _ => return Err(corrupt()),
        },
        _ => return Err(corrupt()),
    };
    Ok(FrameOp {
        op: record.operation_id(),
        turn,
        attempt,
        continuation: Box::new(continuation),
        closed,
    })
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

/// The abandonment closure `prose` records.
fn abandonment(prose: (&'static str, &'static str)) -> Result<ReconstructiveComponent, AgentError> {
    json_component(
        &prose,
        if prose == ABANDONED_EFFECT {
            "effect abandonment evidence could not be encoded"
        } else {
            "abandonment evidence could not be encoded"
        },
    )
}

fn failure_component(error: &DurableAgentError) -> Result<ReconstructiveComponent, AgentError> {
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

impl CallUnobserved {
    /// `intent` names the family whose abandonment closure applies. Writers
    /// encode the report or the fold and choose the phase after, so only the
    /// round trip calls this.
    #[cfg(test)]
    pub(in crate::runtime) fn to_component(
        &self,
        intent: &CallIntent,
    ) -> Result<ReconstructiveComponent, AgentError> {
        match (self, intent) {
            (
                Self::Reported {
                    result_entry,
                    result,
                },
                _,
            ) => effect_outcome(*result_entry, result),
            (Self::Abandoned, CallIntent::Effect { .. }) => abandonment(ABANDONED_EFFECT),
            (Self::Abandoned, CallIntent::Process { .. }) => abandonment(ABANDONED_PROCESS),
            (Self::Abandoned, CallIntent::Decision { .. }) => {
                Err(internal("an effect decision has no abandonment closure"))
            }
        }
    }
}

impl Fold {
    /// A kept fold repeats `previous`; an abandoned one records the family's
    /// `abandoned` closure.
    pub(in crate::runtime) fn to_component(
        self,
        previous: Option<&ReconstructiveComponent>,
        abandoned: (&'static str, &'static str),
    ) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Kept => previous
                .cloned()
                .ok_or_else(|| internal("a kept fold has no evidence before it")),
            Self::Abandoned => abandonment(abandoned),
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

impl AttemptUnobserved {
    /// `root` names the family whose abandonment closure applies. Writers
    /// encode the evidence or the fold and choose the phase after, so only
    /// the round trip calls this.
    #[cfg(test)]
    pub(in crate::runtime) fn to_component(
        &self,
        root: ModelOperationRoot,
    ) -> Result<ReconstructiveComponent, AgentError> {
        match (self, root) {
            (Self::Reported(evidence), _) => evidence.to_component(),
            (Self::Abandoned, ModelOperationRoot::Turn(_)) => abandonment(ABANDONED_PROVIDER),
            (Self::Abandoned, ModelOperationRoot::SessionWorkflow(_)) => {
                abandonment(ABANDONED_COMPACTION)
            }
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

impl WorkflowUnobserved {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Reported(error) => failure_component(error),
            Self::Abandoned => abandonment(ABANDONED_COMPACTION),
        }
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

#[cfg(test)]
mod tests;
