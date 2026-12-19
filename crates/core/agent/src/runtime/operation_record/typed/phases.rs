//! Whole-record operations: an operation's identity and every phase it
//! has recorded, decoded from its record and encoded back into it. Only
//! the record round-trip check and its tests read them, so they are
//! compiled only with the test hooks.

use super::{
    ABANDONED_COMPACTION, ABANDONED_EFFECT, ABANDONED_PROCESS, ABANDONED_PROVIDER, AgentError,
    AttemptEvidence, AttemptRequest, CallReport, CallRequest, CommandReport, CompactionClose,
    CompactionRequest, DECISION_OUTCOME, Digest, DurableAgentError, DurableOperationKind,
    DurableOperationRecord, DurableOperationState, EffectDecisionResolution, EntryId, FAILED,
    JOINED_PROCESS, ModelOperationRoot, ModelResponse, NOT_STARTED_DECISION,
    ReconstructiveComponent, Relay, RuntimeContinuation, SessionWorkflowId, ToolExecutionResult,
    TurnId, abandonment, attempt_evidence, attempt_request, command_report, compaction_close,
    compaction_request, corrupt, decode_exact, effect_outcome, effect_report, effect_request,
    failure_component, internal, is_prose, operation_component, relay, runtime_continuation,
    settled_workflow_component, summary_or_failure, tagged, tagged2,
};
use crate::CheckpointId;
use crate::manifest::{ProcessSessionId, ProcessSessionOwnerGeneration};
use crate::runtime::operation_record::reader::OperationClass;
use crate::{DurableOperationTransition, PendingEffectDecisionState};
use plakous_model::{AttemptId, CallId, ModelDispatchRetry};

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
pub(in crate::runtime) struct WorkflowOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) workflow: SessionWorkflowId,
    pub(in crate::runtime) request: CompactionRequest,
    pub(in crate::runtime) phases: Vec<WorkflowPhase>,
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
pub(in crate::runtime) struct FrameOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: TurnId,
    pub(in crate::runtime) attempt: AttemptId,
    pub(in crate::runtime) continuation: Box<RuntimeContinuation>,
    pub(in crate::runtime) closed: bool,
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
pub(super) fn fold(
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
                let continuation = runtime_continuation(record.request().bytes())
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

pub(super) fn call_report(intent: &CallIntent, bytes: &[u8]) -> Result<CallReport, AgentError> {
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

pub(super) fn call_unobserved(
    intent: &CallIntent,
    bytes: &[u8],
) -> Result<CallUnobserved, AgentError> {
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

fn attempt_phases(
    record: &DurableOperationRecord,
    root: ModelOperationRoot,
) -> Result<Vec<AttemptPhase>, AgentError> {
    let abandoned = match root {
        ModelOperationRoot::Turn(_) => ABANDONED_PROVIDER,
        ModelOperationRoot::SessionWorkflow(_) => ABANDONED_COMPACTION,
    };
    let mut request = Some(attempt_request(record.request().bytes())?);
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

fn frame(
    record: &DurableOperationRecord,
    turn: TurnId,
    attempt: AttemptId,
) -> Result<FrameOp, AgentError> {
    let continuation = runtime_continuation(record.request().bytes())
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

impl CallUnobserved {
    /// `intent` names the family whose abandonment closure applies. Writers
    /// encode the report or the fold and choose the phase after, so only
    /// `Operation::to_record` calls this.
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

impl AttemptUnobserved {
    /// `root` names the family whose abandonment closure applies. Writers
    /// encode the evidence or the fold and choose the phase after, so only
    /// `Operation::to_record` calls this.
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

impl Operation {
    /// Encodes this operation back into a record, taking only what the typed
    /// value does not hold from `like`: each transition's checkpoint and a
    /// command's request, which is its receipt envelope. A decoder that drops
    /// or alters a field yields a record unequal to the one it read.
    pub(in crate::runtime) fn to_record(
        &self,
        like: &DurableOperationRecord,
    ) -> Result<DurableOperationRecord, AgentError> {
        let checkpoint = |index: usize| {
            like.transitions()
                .get(index)
                .map(DurableOperationTransition::checkpoint_id)
                .ok_or_else(corrupt)
        };
        let (kind, request, transitions) = match self {
            Self::Command(command) => {
                let request = like.request().clone();
                let report =
                    |report: &CommandReport| report.to_component(Some((command.op, &request)));
                let mut transitions = Vec::with_capacity(command.phases.len());
                for (index, phase) in command.phases.iter().enumerate() {
                    let state = match phase {
                        CommandPhase::Prepared => DurableOperationState::Prepared,
                        CommandPhase::Dispatched => DurableOperationState::Dispatched,
                        CommandPhase::Settled {
                            not_dispatched: true,
                            report: settled,
                        } => DurableOperationState::ProvenNotDispatched(report(settled)?),
                        CommandPhase::Settled {
                            not_dispatched: false,
                            report: settled,
                        } => DurableOperationState::Completed(report(settled)?),
                        CommandPhase::Closed(closed) => {
                            DurableOperationState::Finalized(report(closed)?)
                        }
                    };
                    transitions.push(DurableOperationTransition::new(checkpoint(index)?, state));
                }
                (
                    DurableOperationKind::Command {
                        turn_id: command.turn,
                    },
                    request,
                    transitions,
                )
            }
            Self::Call(call) => call_record(call, checkpoint)?,
            Self::Attempt(attempt) => attempt_record(attempt, checkpoint)?,
            Self::Workflow(workflow) => {
                let mut transitions = Vec::with_capacity(workflow.phases.len());
                for (index, phase) in workflow.phases.iter().enumerate() {
                    let state = match phase {
                        WorkflowPhase::Prepared => DurableOperationState::Prepared,
                        WorkflowPhase::Dispatched => DurableOperationState::Dispatched,
                        WorkflowPhase::Unresolved(unobserved) => {
                            DurableOperationState::OutcomeUnknown(unobserved.to_component()?)
                        }
                        WorkflowPhase::Settled {
                            not_dispatched,
                            result,
                        } => {
                            let evidence = settled_workflow_component(result)?;
                            if *not_dispatched {
                                DurableOperationState::ProvenNotDispatched(evidence)
                            } else {
                                DurableOperationState::Completed(evidence)
                            }
                        }
                        WorkflowPhase::Closed(close) => {
                            DurableOperationState::Finalized(close.to_component()?)
                        }
                    };
                    transitions.push(DurableOperationTransition::new(checkpoint(index)?, state));
                }
                (
                    DurableOperationKind::Compaction {
                        workflow_id: workflow.workflow,
                    },
                    workflow.request.to_component()?,
                    transitions,
                )
            }
            Self::Frame(frame) => {
                let request = frame.continuation.to_component()?;
                let mut transitions = vec![DurableOperationTransition::new(
                    checkpoint(0)?,
                    DurableOperationState::ContinuationRequired(request.clone()),
                )];
                if frame.closed {
                    transitions.push(DurableOperationTransition::new(
                        checkpoint(1)?,
                        DurableOperationState::Finalized(request.clone()),
                    ));
                }
                (
                    DurableOperationKind::ServerPauseContinuation {
                        turn_id: frame.turn,
                        attempt_id: frame.attempt,
                    },
                    request,
                    transitions,
                )
            }
        };
        DurableOperationRecord::new(self.op(), kind, request, transitions).map_err(|_| corrupt())
    }
}

type RecordParts = (
    DurableOperationKind,
    ReconstructiveComponent,
    Vec<DurableOperationTransition>,
);

fn call_record(
    call: &CallOp,
    checkpoint: impl Fn(usize) -> Result<CheckpointId, AgentError>,
) -> Result<RecordParts, AgentError> {
    let Some(CallPhase::Prepared { intent, request }) = call.phases.first() else {
        return Err(corrupt());
    };
    let request_component = request.to_component()?;
    let (kind, abandoned) = match *intent {
        CallIntent::Effect {
            attempt,
            call: call_id,
            source_index,
            mutating,
        } => {
            if mutating != matches!(request, CallRequest::Mutating(_)) {
                return Err(corrupt());
            }
            (
                DurableOperationKind::Effect {
                    turn_id: call.turn,
                    attempt_id: attempt,
                    call_id,
                    source_index,
                },
                ABANDONED_EFFECT,
            )
        }
        CallIntent::Decision {
            attempt,
            call: call_id,
        } => (
            DurableOperationKind::EffectDecision {
                turn_id: call.turn,
                attempt_id: attempt,
                call_id,
            },
            ABANDONED_EFFECT,
        ),
        CallIntent::Process {
            session,
            owner_generation,
        } => (
            DurableOperationKind::ProcessSession {
                turn_id: call.turn,
                session_id: session,
                owner_generation,
            },
            ABANDONED_PROCESS,
        ),
    };
    let mut transitions = Vec::with_capacity(call.phases.len());
    let mut previous: Option<ReconstructiveComponent> = None;
    for (index, phase) in call.phases.iter().enumerate() {
        let state = match phase {
            CallPhase::Prepared { .. } if index == 0 => DurableOperationState::Prepared,
            CallPhase::Prepared { .. } => return Err(corrupt()),
            CallPhase::DecisionRequired => DurableOperationState::DecisionRequired(
                PendingEffectDecisionState::new(request_component.clone())
                    .map_err(|_| corrupt())?,
            ),
            CallPhase::Claimed { claim, digest } => {
                let component = operation_component(claim.clone())?;
                if component.integrity() != *digest {
                    return Err(corrupt());
                }
                DurableOperationState::Claimed(component)
            }
            CallPhase::Dispatched => DurableOperationState::Dispatched,
            CallPhase::Unresolved(unobserved) => {
                DurableOperationState::OutcomeUnknown(unobserved.to_component(intent)?)
            }
            CallPhase::Settled { outcome, report } => {
                let evidence = report.to_component()?;
                match outcome {
                    CallOutcome::NotRun => DurableOperationState::ProvenNotDispatched(evidence),
                    CallOutcome::Completed | CallOutcome::Failed => {
                        DurableOperationState::Completed(evidence)
                    }
                }
            }
            CallPhase::Folded(fold) => {
                DurableOperationState::Finalized(fold.to_component(previous.as_ref(), abandoned)?)
            }
        };
        previous = evidence_of(&state).cloned();
        transitions.push(DurableOperationTransition::new(checkpoint(index)?, state));
    }
    Ok((kind, request_component, transitions))
}

fn attempt_record(
    attempt: &AttemptOp,
    checkpoint: impl Fn(usize) -> Result<CheckpointId, AgentError>,
) -> Result<RecordParts, AgentError> {
    let abandoned = match attempt.root {
        ModelOperationRoot::Turn(_) => ABANDONED_PROVIDER,
        ModelOperationRoot::SessionWorkflow(_) => ABANDONED_COMPACTION,
    };
    let Some(AttemptPhase::Prepared(request)) = attempt.phases.first() else {
        return Err(corrupt());
    };
    let request = request.to_component(attempt.root)?;
    let dispatch = |index: usize, relay: &Relay| -> Result<_, AgentError> {
        Ok(match relay.to_component()? {
            Some(transmission) => {
                DurableOperationTransition::relay_dispatch(checkpoint(index)?, transmission)
            }
            None => DurableOperationTransition::new(
                checkpoint(index)?,
                DurableOperationState::Dispatched,
            ),
        })
    };
    let mut transitions = Vec::with_capacity(attempt.phases.len());
    let mut previous: Option<ReconstructiveComponent> = None;
    for (index, phase) in attempt.phases.iter().enumerate() {
        let state = match phase {
            AttemptPhase::Prepared(_) if index == 0 => DurableOperationState::Prepared,
            AttemptPhase::Prepared(_) => return Err(corrupt()),
            AttemptPhase::Dispatched(relay) => {
                transitions.push(dispatch(index, relay)?);
                previous = None;
                continue;
            }
            AttemptPhase::RelayRetry { retry, relay } => {
                transitions.push(dispatch(index, relay)?.with_relay_retry(*retry));
                previous = None;
                continue;
            }
            AttemptPhase::Unresolved(unobserved) => {
                DurableOperationState::OutcomeUnknown(unobserved.to_component(attempt.root)?)
            }
            AttemptPhase::Settled {
                not_dispatched,
                evidence,
            } => {
                let evidence = evidence.to_component()?;
                if *not_dispatched {
                    DurableOperationState::ProvenNotDispatched(evidence)
                } else {
                    DurableOperationState::Completed(evidence)
                }
            }
            AttemptPhase::Folded(fold) => {
                DurableOperationState::Finalized(fold.to_component(previous.as_ref(), abandoned)?)
            }
        };
        previous = evidence_of(&state).cloned();
        transitions.push(DurableOperationTransition::new(checkpoint(index)?, state));
    }
    Ok((
        DurableOperationKind::Provider {
            root: attempt.root,
            attempt_id: attempt.attempt,
        },
        request,
        transitions,
    ))
}

impl WorkflowUnobserved {
    pub(in crate::runtime) fn to_component(&self) -> Result<ReconstructiveComponent, AgentError> {
        match self {
            Self::Reported(error) => failure_component(error),
            Self::Abandoned => abandonment(ABANDONED_COMPACTION),
        }
    }
}
