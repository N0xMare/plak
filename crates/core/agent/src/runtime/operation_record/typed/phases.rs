//! The stored operation model: one identity and its ordered typed phases.
//!
//! A stored row holds one phase and the ledger is the fold of its rows, so
//! a commit writes exactly the phases an operation gained. The phase grammar
//! here is the one rule every phase sequence obeys, live and reopened; the
//! one-phase-per-commit rule sits beside it in [`Operation::commits_together`].

use super::{
    AttemptEvidence, AttemptRequest, CallReport, CallRequest, CommandReport, CompactionClose,
    CompactionRequest, Relay,
};
use crate::manifest::{ProcessSessionId, ProcessSessionOwnerGeneration, StateError};
use crate::runtime::ToolExecutionResult;
use crate::runtime::operation_record::provider_outcome::{ProviderOutcome, ResponseProvenance};
use crate::runtime::operation_record::reader::OperationClass;
use crate::runtime::terminal::DurableAgentError;
use crate::{DurableOperationKind, SessionWorkflowId};
use plakous_model::{
    AttemptId, CallId, Digest, EntryId, ModelDispatchRetry, ModelOperationRoot, PreparedCallRecord,
    PreparedRoundRecord, TurnId,
};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

/// Phases an operation without a relay retry may hold.
const MAX_ORDINARY_PHASES: usize = 8;
/// Phases a relayed round may hold: each physical retry may bind again.
const MAX_RELAYED_PHASES: usize = 192;

/// One operation as its identity and ordered typed phases.
#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum Operation {
    Command(CommandOp),
    Call(CallOp),
    Attempt(AttemptOp),
    Workflow(WorkflowOp),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct CommandOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: Option<TurnId>,
    pub(in crate::runtime) phases: Vec<CommandPhase>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CommandPhase {
    Prepared,
    Dispatched,
    Settled {
        not_dispatched: bool,
        report: CommandReport,
    },
    Closed(CommandReport),
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct CallOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) turn: TurnId,
    pub(in crate::runtime) intent: CallIntent,
    pub(in crate::runtime) request: CallRequest,
    pub(in crate::runtime) phases: Vec<CallPhase>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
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
        #[serde(with = "super::stored_bytes::fixed")]
        session: ProcessSessionId,
        owner_generation: ProcessSessionOwnerGeneration,
    },
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CallPhase {
    /// The intent and request are recorded; the executor was not reached.
    Prepared,
    DecisionRequired,
    /// The effect was claimed. The digest binds its prepared intent bytes.
    Claimed {
        digest: Digest,
    },
    /// The dispatch fence: the executor may have started; never run again.
    Dispatched,
    Unresolved(CallUnobserved),
    /// The report, from the executor or an operator; `not_dispatched` when
    /// the call never crossed its dispatch fence.
    Settled {
        not_dispatched: bool,
        report: CallReport,
    },
    Folded(Fold),
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum CallUnobserved {
    /// The executor's report, which may be a full execution result the
    /// executor flagged as uncertain.
    Reported {
        result_entry: EntryId,
        result: Result<Box<ToolExecutionResult>, DurableAgentError>,
    },
    Abandoned,
}

/// What a fold closed: the outcome before it, or an abandonment that hides
/// any earlier report.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::runtime) enum Fold {
    Kept,
    Abandoned,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct AttemptOp {
    pub(in crate::runtime) op: u64,
    pub(in crate::runtime) attempt: AttemptId,
    pub(in crate::runtime) root: ModelOperationRoot,
    pub(in crate::runtime) request: AttemptRequest,
    pub(in crate::runtime) phases: Vec<AttemptPhase>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum AttemptPhase {
    Prepared,
    /// The dispatch fence.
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
    Folded(AttemptFold),
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum AttemptUnobserved {
    Reported(AttemptEvidence),
    Abandoned,
}

/// How a fold closed a provider attempt. A compaction attempt's fold says
/// whether its epoch was published, recorded as a failure, or neither.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(in crate::runtime) enum AttemptFold {
    /// The outcome before it is kept. For a compaction attempt this is a
    /// fold that neither applied nor failed the compaction.
    Kept,
    /// An abandonment that hides any earlier report.
    Abandoned,
    CompactionApplied,
    CompactionFailed,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::runtime) struct WorkflowOp {
    pub(in crate::runtime) op: u64,
    #[serde(with = "super::stored_bytes::fixed")]
    pub(in crate::runtime) workflow: SessionWorkflowId,
    pub(in crate::runtime) request: CompactionRequest,
    pub(in crate::runtime) phases: Vec<WorkflowPhase>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum WorkflowPhase {
    Prepared,
    Dispatched,
    Unresolved(WorkflowUnobserved),
    /// The summary arrived when there is no failure; its attempt holds it.
    Settled {
        not_dispatched: bool,
        failure: Option<DurableAgentError>,
    },
    Closed(CompactionClose),
}

#[derive(Clone, Serialize, Deserialize)]
pub(in crate::runtime) enum WorkflowUnobserved {
    Reported(DurableAgentError),
    Abandoned,
}

/// The request an operation is prepared with.
pub(in crate::runtime) enum Request {
    /// A command operation's request is its receipt.
    Command,
    Call(CallRequest),
    Attempt(AttemptRequest),
    Workflow(CompactionRequest),
}

/// One phase a writer appends. `Dispatched` crosses the dispatch fence of
/// any family; an attempt crosses it directly.
pub(in crate::runtime) enum Phase {
    Dispatched,
    Command(CommandPhase),
    Call(CallPhase),
    Attempt(AttemptPhase),
    Workflow(WorkflowPhase),
}

/// The family-independent shape of one phase.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PhaseKind {
    Prepared,
    DecisionRequired,
    Claimed,
    Dispatched,
    RelayRetry,
    Unresolved,
    Settled { not_dispatched: bool },
    Folded,
}

fn invalid() -> StateError {
    StateError::InvalidLedger
}

impl CallPhase {
    /// A settlement of `report`.
    pub(in crate::runtime) const fn settled(report: CallReport, not_dispatched: bool) -> Self {
        Self::Settled {
            not_dispatched,
            report,
        }
    }

    const fn kind(&self) -> PhaseKind {
        match self {
            Self::Prepared => PhaseKind::Prepared,
            Self::DecisionRequired => PhaseKind::DecisionRequired,
            Self::Claimed { .. } => PhaseKind::Claimed,
            Self::Dispatched => PhaseKind::Dispatched,
            Self::Unresolved(_) => PhaseKind::Unresolved,
            Self::Settled { not_dispatched, .. } => PhaseKind::Settled {
                not_dispatched: *not_dispatched,
            },
            Self::Folded(_) => PhaseKind::Folded,
        }
    }
}

impl AttemptPhase {
    const fn kind(&self) -> PhaseKind {
        match self {
            Self::Prepared => PhaseKind::Prepared,
            Self::Dispatched(_) => PhaseKind::Dispatched,
            Self::RelayRetry { .. } => PhaseKind::RelayRetry,
            Self::Unresolved(_) => PhaseKind::Unresolved,
            Self::Settled { not_dispatched, .. } => PhaseKind::Settled {
                not_dispatched: *not_dispatched,
            },
            Self::Folded(_) => PhaseKind::Folded,
        }
    }
}

impl CommandPhase {
    const fn kind(&self) -> PhaseKind {
        match self {
            Self::Prepared => PhaseKind::Prepared,
            Self::Dispatched => PhaseKind::Dispatched,
            Self::Settled { not_dispatched, .. } => PhaseKind::Settled {
                not_dispatched: *not_dispatched,
            },
            Self::Closed(_) => PhaseKind::Folded,
        }
    }
}

impl WorkflowPhase {
    const fn kind(&self) -> PhaseKind {
        match self {
            Self::Prepared => PhaseKind::Prepared,
            Self::Dispatched => PhaseKind::Dispatched,
            Self::Unresolved(_) => PhaseKind::Unresolved,
            Self::Settled { not_dispatched, .. } => PhaseKind::Settled {
                not_dispatched: *not_dispatched,
            },
            Self::Closed(_) => PhaseKind::Folded,
        }
    }
}

/// Whether `next` may follow `previous`; the pairs every family shares.
const fn follows(previous: PhaseKind, next: PhaseKind) -> bool {
    use PhaseKind as P;
    matches!(
        (previous, next),
        (
            P::Prepared,
            P::DecisionRequired
                | P::Claimed
                | P::Dispatched
                | P::Settled {
                    not_dispatched: true
                }
                | P::Unresolved
        ) | (P::DecisionRequired | P::Unresolved, P::Settled { .. })
            | (
                P::Claimed,
                P::Dispatched
                    | P::Settled {
                        not_dispatched: true
                    }
                    | P::Unresolved
            )
            | (
                P::Dispatched | P::RelayRetry,
                P::Settled { .. } | P::Unresolved
            )
            | (P::Settled { .. } | P::Unresolved, P::Folded)
    )
}

impl Operation {
    /// A new operation from its identity, request and first phases.
    pub(in crate::runtime) fn new(
        op: u64,
        kind: &DurableOperationKind,
        request: Request,
        phases: Vec<Phase>,
    ) -> Result<Self, StateError> {
        let mut operation = match (*kind, request) {
            (DurableOperationKind::Command { turn_id }, Request::Command) => {
                Self::Command(CommandOp {
                    op,
                    turn: turn_id,
                    phases: Vec::new(),
                })
            }
            (
                DurableOperationKind::Effect {
                    turn_id,
                    attempt_id,
                    call_id,
                    source_index,
                },
                Request::Call(request),
            ) => Self::Call(CallOp {
                op,
                turn: turn_id,
                intent: CallIntent::Effect {
                    attempt: attempt_id,
                    call: call_id,
                    source_index,
                    mutating: matches!(request, CallRequest::Mutating(_)),
                },
                request,
                phases: Vec::new(),
            }),
            (
                DurableOperationKind::EffectDecision {
                    turn_id,
                    attempt_id,
                    call_id,
                },
                Request::Call(request @ CallRequest::Decision(_)),
            ) => Self::Call(CallOp {
                op,
                turn: turn_id,
                intent: CallIntent::Decision {
                    attempt: attempt_id,
                    call: call_id,
                },
                request,
                phases: Vec::new(),
            }),
            (
                DurableOperationKind::ProcessSession {
                    turn_id,
                    session_id,
                    owner_generation,
                },
                Request::Call(request @ CallRequest::Process(_)),
            ) => Self::Call(CallOp {
                op,
                turn: turn_id,
                intent: CallIntent::Process {
                    session: session_id,
                    owner_generation,
                },
                request,
                phases: Vec::new(),
            }),
            (DurableOperationKind::Provider { root, attempt_id }, Request::Attempt(request)) => {
                Self::Attempt(AttemptOp {
                    op,
                    attempt: attempt_id,
                    root,
                    request,
                    phases: Vec::new(),
                })
            }
            (DurableOperationKind::Compaction { workflow_id }, Request::Workflow(request)) => {
                Self::Workflow(WorkflowOp {
                    op,
                    workflow: workflow_id,
                    request,
                    phases: Vec::new(),
                })
            }
            _ => return Err(invalid()),
        };
        if op == 0 || phases.is_empty() {
            return Err(invalid());
        }
        operation.push(phases)?;
        operation.check()?;
        Ok(operation)
    }

    /// A new operation whose only phase is `Prepared`.
    pub(in crate::runtime) fn prepared(
        op: u64,
        kind: &DurableOperationKind,
        request: Request,
    ) -> Result<Self, StateError> {
        let phase = match kind {
            DurableOperationKind::Command { .. } => Phase::Command(CommandPhase::Prepared),
            DurableOperationKind::Provider { .. } => Phase::Attempt(AttemptPhase::Prepared),
            DurableOperationKind::Compaction { .. } => Phase::Workflow(WorkflowPhase::Prepared),
            DurableOperationKind::Effect { .. }
            | DurableOperationKind::EffectDecision { .. }
            | DurableOperationKind::ProcessSession { .. } => Phase::Call(CallPhase::Prepared),
        };
        Self::new(op, kind, request, vec![phase])
    }

    /// This operation with `phases` appended, checked against the grammar.
    pub(in crate::runtime) fn append(
        &self,
        phases: impl IntoIterator<Item = Phase>,
    ) -> Result<Self, StateError> {
        let mut next = self.clone();
        let before = next.phase_count();
        next.push(phases)?;
        if next.phase_count() == before {
            return Err(invalid());
        }
        next.check()?;
        Ok(next)
    }

    fn push(&mut self, phases: impl IntoIterator<Item = Phase>) -> Result<(), StateError> {
        for phase in phases {
            match (&mut *self, phase) {
                (Self::Command(command), Phase::Dispatched) => {
                    command.phases.push(CommandPhase::Dispatched);
                }
                (Self::Command(command), Phase::Command(phase)) => command.phases.push(phase),
                (Self::Call(call), Phase::Dispatched) => call.phases.push(CallPhase::Dispatched),
                (Self::Call(call), Phase::Call(phase)) => call.phases.push(phase),
                (Self::Attempt(attempt), Phase::Dispatched) => {
                    attempt.phases.push(AttemptPhase::Dispatched(Relay::Direct));
                }
                (Self::Attempt(attempt), Phase::Attempt(phase)) => attempt.phases.push(phase),
                (Self::Workflow(workflow), Phase::Dispatched) => {
                    workflow.phases.push(WorkflowPhase::Dispatched);
                }
                (Self::Workflow(workflow), Phase::Workflow(phase)) => workflow.phases.push(phase),
                _ => return Err(invalid()),
            }
        }
        Ok(())
    }

    pub(in crate::runtime) const fn op(&self) -> u64 {
        match self {
            Self::Command(command) => command.op,
            Self::Call(call) => call.op,
            Self::Attempt(attempt) => attempt.op,
            Self::Workflow(workflow) => workflow.op,
        }
    }

    /// The identity this operation was prepared with.
    pub(in crate::runtime) const fn kind(&self) -> DurableOperationKind {
        match self {
            Self::Command(command) => DurableOperationKind::Command {
                turn_id: command.turn,
            },
            Self::Call(call) => match call.intent {
                CallIntent::Effect {
                    attempt,
                    call: call_id,
                    source_index,
                    ..
                } => DurableOperationKind::Effect {
                    turn_id: call.turn,
                    attempt_id: attempt,
                    call_id,
                    source_index,
                },
                CallIntent::Decision {
                    attempt,
                    call: call_id,
                } => DurableOperationKind::EffectDecision {
                    turn_id: call.turn,
                    attempt_id: attempt,
                    call_id,
                },
                CallIntent::Process {
                    session,
                    owner_generation,
                } => DurableOperationKind::ProcessSession {
                    turn_id: call.turn,
                    session_id: session,
                    owner_generation,
                },
            },
            Self::Attempt(attempt) => DurableOperationKind::Provider {
                root: attempt.root,
                attempt_id: attempt.attempt,
            },
            Self::Workflow(workflow) => DurableOperationKind::Compaction {
                workflow_id: workflow.workflow,
            },
        }
    }

    pub(in crate::runtime) fn phase_count(&self) -> usize {
        match self {
            Self::Command(command) => command.phases.len(),
            Self::Call(call) => call.phases.len(),
            Self::Attempt(attempt) => attempt.phases.len(),
            Self::Workflow(workflow) => workflow.phases.len(),
        }
    }

    /// The shape of every phase, in order.
    pub(crate) fn phase_kinds(&self) -> Vec<PhaseKind> {
        match self {
            Self::Command(command) => command.phases.iter().map(CommandPhase::kind).collect(),
            Self::Call(call) => call.phases.iter().map(CallPhase::kind).collect(),
            Self::Attempt(attempt) => attempt.phases.iter().map(AttemptPhase::kind).collect(),
            Self::Workflow(workflow) => workflow.phases.iter().map(WorkflowPhase::kind).collect(),
        }
    }

    /// The shape of its newest phase.
    pub(in crate::runtime) fn last_kind(&self) -> Option<PhaseKind> {
        match self {
            Self::Command(command) => command.phases.last().map(CommandPhase::kind),
            Self::Call(call) => call.phases.last().map(CallPhase::kind),
            Self::Attempt(attempt) => attempt.phases.last().map(AttemptPhase::kind),
            Self::Workflow(workflow) => workflow.phases.last().map(WorkflowPhase::kind),
        }
    }

    pub(crate) fn class(&self) -> OperationClass {
        match self.last_kind() {
            None | Some(PhaseKind::Prepared) => OperationClass::Prepared,
            Some(PhaseKind::DecisionRequired) => OperationClass::DecisionRequired,
            Some(PhaseKind::Claimed) => OperationClass::Claimed,
            Some(PhaseKind::Dispatched | PhaseKind::RelayRetry) => OperationClass::Dispatched,
            Some(PhaseKind::Unresolved) => OperationClass::Unresolved,
            Some(PhaseKind::Settled { .. }) => OperationClass::Settled,
            Some(PhaseKind::Folded) => OperationClass::Folded,
        }
    }

    /// Checks the whole phase sequence against the grammar.
    pub(in crate::runtime) fn check(&self) -> Result<(), StateError> {
        let kinds = self.phase_kinds();
        let relayed = kinds.contains(&PhaseKind::RelayRetry);
        let limit = if relayed {
            MAX_RELAYED_PHASES
        } else {
            MAX_ORDINARY_PHASES
        };
        if self.op() == 0 || kinds.is_empty() || kinds.len() > limit {
            return Err(invalid());
        }
        match self {
            Self::Command(command) => check_command(command),
            Self::Call(call) => check_call(call, &kinds),
            Self::Attempt(attempt) => check_attempt(attempt, &kinds),
            Self::Workflow(workflow) => check_workflow(workflow, &kinds),
        }
    }

    /// Whether the phases from `start` on may be committed together. Each
    /// pair of them must be one the dispatch fence and the evidence rules
    /// allow in one commit: a command's or a recovered effect claim's
    /// dispatch with its completion, a settlement with the fold that keeps
    /// it, or an unobserved outcome with the fold that closes it. Every
    /// other phase needs its own commit, so a mutating call's dispatch is
    /// durable before its executor starts. Only a commit of
    /// `operator_evidence` may land a mutating effect's dispatch with its
    /// settlement.
    pub(in crate::runtime) fn commits_together(
        &self,
        start: usize,
        operator_evidence: bool,
    ) -> bool {
        let together = |index: usize| -> bool {
            match self {
                Self::Command(command) => matches!(
                    (&command.phases[index - 1], &command.phases[index]),
                    (
                        CommandPhase::Dispatched,
                        CommandPhase::Settled {
                            not_dispatched: false,
                            ..
                        }
                    ) | (CommandPhase::Settled { .. }, CommandPhase::Closed(_))
                ),
                Self::Call(call) => match (&call.phases[index - 1], &call.phases[index]) {
                    (
                        CallPhase::Dispatched,
                        CallPhase::Settled {
                            not_dispatched: false,
                            ..
                        },
                    ) => match call.intent {
                        CallIntent::Effect {
                            mutating: false, ..
                        } => true,
                        // A live executor runs between a mutating effect's
                        // dispatch and its settlement. Only an operator's
                        // recovered evidence, folded in the commit that
                        // records it, crosses the fence with its settlement.
                        CallIntent::Effect { mutating: true, .. } => {
                            operator_evidence
                                && matches!(
                                    call.phases.get(index + 1),
                                    Some(CallPhase::Folded(Fold::Kept))
                                )
                        }
                        _ => false,
                    },
                    (
                        CallPhase::Settled { .. }
                        | CallPhase::Unresolved(CallUnobserved::Reported { .. }),
                        CallPhase::Folded(Fold::Kept),
                    )
                    | (
                        CallPhase::Unresolved(CallUnobserved::Abandoned),
                        CallPhase::Folded(Fold::Abandoned),
                    ) => true,
                    _ => false,
                },
                Self::Attempt(attempt) => matches!(
                    (&attempt.phases[index - 1], &attempt.phases[index]),
                    (
                        AttemptPhase::Settled { .. }
                            | AttemptPhase::Unresolved(AttemptUnobserved::Reported(_)),
                        AttemptPhase::Folded(
                            AttemptFold::Kept
                                | AttemptFold::CompactionApplied
                                | AttemptFold::CompactionFailed
                        )
                    ) | (
                        AttemptPhase::Unresolved(AttemptUnobserved::Abandoned),
                        AttemptPhase::Folded(AttemptFold::Abandoned)
                    )
                ),
                Self::Workflow(workflow) => matches!(
                    (&workflow.phases[index - 1], &workflow.phases[index]),
                    (
                        WorkflowPhase::Settled { failure: None, .. },
                        WorkflowPhase::Closed(CompactionClose::Kept)
                    ) | (
                        WorkflowPhase::Settled {
                            failure: Some(_),
                            ..
                        } | WorkflowPhase::Unresolved(WorkflowUnobserved::Reported(_)),
                        WorkflowPhase::Closed(CompactionClose::Failed(_))
                    ) | (
                        WorkflowPhase::Unresolved(WorkflowUnobserved::Abandoned)
                            | WorkflowPhase::Settled {
                                failure: Some(_),
                                ..
                            },
                        WorkflowPhase::Closed(CompactionClose::Abandoned)
                    )
                ),
            }
        };
        (start.saturating_add(1)..self.phase_count()).all(together)
    }

    pub(in crate::runtime) const fn as_call(&self) -> Option<&CallOp> {
        match self {
            Self::Call(call) => Some(call),
            _ => None,
        }
    }

    pub(in crate::runtime) const fn as_attempt(&self) -> Option<&AttemptOp> {
        match self {
            Self::Attempt(attempt) => Some(attempt),
            _ => None,
        }
    }

    pub(in crate::runtime) const fn as_command(&self) -> Option<&CommandOp> {
        match self {
            Self::Command(command) => Some(command),
            _ => None,
        }
    }

    pub(in crate::runtime) const fn as_workflow(&self) -> Option<&WorkflowOp> {
        match self {
            Self::Workflow(workflow) => Some(workflow),
            _ => None,
        }
    }
}

fn check_pairs(kinds: &[PhaseKind]) -> Result<(), StateError> {
    if kinds
        .windows(2)
        .all(|pair| follows(pair[0], pair[1]) || pair[1] == PhaseKind::RelayRetry)
    {
        Ok(())
    } else {
        Err(invalid())
    }
}

fn check_command(command: &CommandOp) -> Result<(), StateError> {
    // A command decided and published in the same commit starts closed; a
    // root's closed terminal may be enriched once more afterwards.
    let first_ok = match command.phases.first() {
        Some(CommandPhase::Prepared) => true,
        Some(CommandPhase::Closed(_)) => command.phases.len() == 1 || command.turn.is_some(),
        _ => false,
    };
    if !first_ok {
        return Err(invalid());
    }
    for pair in command.phases.windows(2) {
        let valid = match (&pair[0], &pair[1]) {
            (
                CommandPhase::Closed(CommandReport::Terminal(before)),
                CommandPhase::Closed(CommandReport::Terminal(after)),
            ) => command.turn.is_some_and(|turn| {
                crate::runtime::terminal::valid_terminal_enrichment(turn, before, after)
            }),
            // A turn's own command closes as cancelled when its model request
            // is abandoned, straight from where it stood.
            (CommandPhase::Prepared | CommandPhase::Dispatched, CommandPhase::Closed(_)) => true,
            (before, after) => follows(before.kind(), after.kind()),
        };
        if !valid {
            return Err(invalid());
        }
    }
    Ok(())
}

fn check_call(call: &CallOp, kinds: &[PhaseKind]) -> Result<(), StateError> {
    if kinds.first() != Some(&PhaseKind::Prepared)
        || kinds[1..].contains(&PhaseKind::Prepared)
        || kinds.contains(&PhaseKind::RelayRetry)
    {
        return Err(invalid());
    }
    // A decision only waits for its answer. The effect it decides is
    // dispatched by its own operation, never by the decision's.
    if matches!(call.intent, CallIntent::Decision { .. }) && kinds.contains(&PhaseKind::Dispatched)
    {
        return Err(invalid());
    }
    let request_matches = match (&call.intent, &call.request) {
        (CallIntent::Effect { mutating, .. }, request) => {
            *mutating == matches!(request, CallRequest::Mutating(_))
                && matches!(
                    request,
                    CallRequest::Read { .. }
                        | CallRequest::Mutating(_)
                        | CallRequest::Undispatched { .. }
                )
        }
        (CallIntent::Decision { .. }, CallRequest::Decision(_))
        | (CallIntent::Process { .. }, CallRequest::Process(_)) => true,
        _ => false,
    };
    if !request_matches {
        return Err(invalid());
    }
    for phase in &call.phases {
        let valid = match (phase, &call.intent) {
            (CallPhase::DecisionRequired, intent) => {
                matches!(intent, CallIntent::Decision { .. })
            }
            (CallPhase::Claimed { digest }, intent) => {
                matches!(intent, CallIntent::Effect { mutating: true, .. })
                    && matches!(&call.request, CallRequest::Mutating(envelope)
                        if claim_digest(envelope.intent()).is_ok_and(|expected| expected == *digest))
            }
            (CallPhase::Unresolved(CallUnobserved::Reported { .. }), intent) => {
                matches!(intent, CallIntent::Effect { .. })
            }
            (CallPhase::Unresolved(CallUnobserved::Abandoned), intent) => {
                !matches!(intent, CallIntent::Decision { .. })
            }
            (CallPhase::Settled { report, .. }, intent) => matches!(
                (intent, report),
                (CallIntent::Effect { .. }, CallReport::Effect { .. })
                    | (CallIntent::Process { .. }, CallReport::ProcessJoined { .. })
                    | (
                        CallIntent::Decision { .. },
                        CallReport::Decision { .. } | CallReport::NotStarted,
                    )
            ),
            (CallPhase::Folded(Fold::Abandoned), intent) => {
                !matches!(intent, CallIntent::Decision { .. })
            }
            _ => true,
        };
        if !valid {
            return Err(invalid());
        }
    }
    check_pairs(kinds)?;
    if matches!(call.intent, CallIntent::Process { .. }) {
        use PhaseKind as P;
        let completed = P::Settled {
            not_dispatched: false,
        };
        let not_run = P::Settled {
            not_dispatched: true,
        };
        // A process is unobserved only when a newly opened owner abandons
        // it, which closes it in the same commit. No shape stops there.
        let valid = matches!(kinds, [P::Prepared] | [P::Prepared, P::Dispatched])
            || kinds == [P::Prepared, not_run]
            || kinds == [P::Prepared, P::Dispatched, completed]
            || kinds == [P::Prepared, P::Dispatched, completed, P::Folded]
            || kinds == [P::Prepared, P::Dispatched, P::Unresolved, P::Folded]
            || kinds == [P::Prepared, not_run, P::Folded]
            || kinds == [P::Prepared, P::Unresolved, P::Folded];
        if !valid {
            return Err(invalid());
        }
    }
    Ok(())
}

fn check_attempt(attempt: &AttemptOp, kinds: &[PhaseKind]) -> Result<(), StateError> {
    if kinds.first() != Some(&PhaseKind::Prepared) || kinds[1..].contains(&PhaseKind::Prepared) {
        return Err(invalid());
    }
    let turn = matches!(attempt.root, ModelOperationRoot::Turn(_));
    let mut previous: Option<&Relay> = None;
    for phase in &attempt.phases {
        match phase {
            AttemptPhase::Dispatched(relay) => {
                // A relay transmission is only a round's.
                if previous.is_some() || (!turn && !matches!(relay, Relay::Direct)) {
                    return Err(invalid());
                }
                relay.check()?;
                previous = Some(relay);
            }
            AttemptPhase::RelayRetry { relay, .. } => {
                // A retry always records the transmission it made, and a
                // located one differs from the one before it.
                let Some(before) = previous else {
                    return Err(invalid());
                };
                if !turn
                    || matches!(relay, Relay::Direct)
                    || (matches!(relay, Relay::Located { .. }) && relay == before)
                {
                    return Err(invalid());
                }
                relay.check()?;
                previous = Some(relay);
            }
            AttemptPhase::Unresolved(AttemptUnobserved::Reported(evidence))
            | AttemptPhase::Settled { evidence, .. } => {
                if !evidence.belongs_to(attempt.root) {
                    return Err(invalid());
                }
            }
            AttemptPhase::Folded(
                AttemptFold::CompactionApplied | AttemptFold::CompactionFailed,
            ) if turn => return Err(invalid()),
            _ => {}
        }
    }
    if let Some(last) = attempt.phases.iter().rposition(|phase| {
        matches!(
            phase,
            AttemptPhase::Dispatched(_) | AttemptPhase::RelayRetry { .. }
        )
    }) && attempt.phases[..last].iter().any(|phase| {
        !matches!(
            phase,
            AttemptPhase::Prepared | AttemptPhase::Dispatched(_) | AttemptPhase::RelayRetry { .. }
        )
    }) {
        return Err(invalid());
    }
    check_pairs(kinds)
}

fn check_workflow(workflow: &WorkflowOp, kinds: &[PhaseKind]) -> Result<(), StateError> {
    // The offline rung decides and publishes in one commit with no dispatch.
    let first_ok = kinds.first() == Some(&PhaseKind::Prepared)
        || (kinds == [PhaseKind::Folded]
            && matches!(
                workflow.phases.first(),
                Some(WorkflowPhase::Closed(CompactionClose::Published(_)))
            ));
    if !first_ok
        || kinds[1..].contains(&PhaseKind::Prepared)
        || kinds.contains(&PhaseKind::RelayRetry)
        || kinds.contains(&PhaseKind::DecisionRequired)
        || kinds.contains(&PhaseKind::Claimed)
    {
        return Err(invalid());
    }
    check_pairs(kinds)
}

/// The digest a mutating effect's claim is bound by.
pub(in crate::runtime) fn claim_digest(claim: &[u8]) -> Result<Digest, StateError> {
    Digest::sha256(
        plakous_model::DigestDomain::ProviderOperation,
        1,
        &[b"plakous-agent/effect-claim-v1", claim],
    )
    .map_err(|_| StateError::InvalidDigest)
}

impl CallOp {
    /// The report its current phase carries: the settlement's, through a
    /// fold that kept it. An abandonment hides it.
    pub(in crate::runtime) fn report(&self) -> Option<&CallReport> {
        for phase in self.phases.iter().rev() {
            match phase {
                CallPhase::Folded(Fold::Kept) => {}
                CallPhase::Settled { report, .. } => return Some(report),
                _ => return None,
            }
        }
        None
    }

    /// The digest its claim recorded, once it was claimed.
    pub(in crate::runtime) fn claim_digest(&self) -> Option<Digest> {
        self.phases.iter().find_map(|phase| match phase {
            CallPhase::Claimed { digest } => Some(*digest),
            _ => None,
        })
    }
}

impl AttemptOp {
    /// The evidence the attempt's current phase carries, as the old
    /// state did: the settlement's, else the reported unobserved outcome's.
    /// An abandonment hides both, so a round abandoned after its provider
    /// reported an unknown outcome bills no usage.
    pub(in crate::runtime) fn evidence(&self) -> Option<&AttemptEvidence> {
        for phase in self.phases.iter().rev() {
            match phase {
                AttemptPhase::Folded(fold) if *fold != AttemptFold::Abandoned => {}
                AttemptPhase::Settled { evidence, .. }
                | AttemptPhase::Unresolved(AttemptUnobserved::Reported(evidence)) => {
                    return Some(evidence);
                }
                _ => return None,
            }
        }
        None
    }

    pub(in crate::runtime) fn settlement(&self) -> Option<(bool, &AttemptEvidence)> {
        self.phases.iter().find_map(|phase| match phase {
            AttemptPhase::Settled {
                not_dispatched,
                evidence,
            } => Some((*not_dispatched, evidence)),
            _ => None,
        })
    }

    /// The provider outcome a round recorded. `None` for an attempt that
    /// was folded without a settlement, so an abandoned round reports no
    /// outcome even when its provider reported an unknown one.
    pub(in crate::runtime) fn outcome(&self) -> Option<&ProviderOutcome> {
        match self.evidence()? {
            AttemptEvidence::Round(outcome) => Some(outcome),
            _ => None,
        }
    }

    pub(in crate::runtime) fn fold(&self) -> Option<AttemptFold> {
        self.phases.iter().find_map(|phase| match phase {
            AttemptPhase::Folded(fold) => Some(*fold),
            _ => None,
        })
    }

    pub(in crate::runtime) fn dispatched(&self) -> bool {
        self.phases
            .iter()
            .any(|phase| matches!(phase, AttemptPhase::Dispatched(_)))
    }

    /// Every transmission, the first dispatch's and then each retry's.
    pub(in crate::runtime) fn transmissions(
        &self,
    ) -> impl Iterator<Item = (&Relay, Option<ModelDispatchRetry>)> {
        self.phases.iter().filter_map(|phase| match phase {
            AttemptPhase::Dispatched(relay) => Some((relay, None)),
            AttemptPhase::RelayRetry { retry, relay } => Some((relay, Some(*retry))),
            _ => None,
        })
    }

    /// The full prepared call, when the ledger kept it.
    pub(in crate::runtime) fn prepared(&self) -> Option<&PreparedCallRecord> {
        match &self.request {
            AttemptRequest::Prepared(prepared) => Some(prepared),
            AttemptRequest::Projection(_) => None,
        }
    }

    pub(in crate::runtime) fn projection(&self) -> PreparedRoundRecord {
        self.request.projection()
    }
}

impl WorkflowOp {
    /// Whether it settled without dispatching, and its failure when the
    /// summary did not arrive.
    pub(in crate::runtime) fn settlement(&self) -> Option<(bool, Option<&DurableAgentError>)> {
        self.phases.iter().find_map(|phase| match phase {
            WorkflowPhase::Settled {
                not_dispatched,
                failure,
            } => Some((*not_dispatched, failure.as_ref())),
            _ => None,
        })
    }

    pub(in crate::runtime) fn close(&self) -> Option<&CompactionClose> {
        self.phases.iter().rev().find_map(|phase| match phase {
            WorkflowPhase::Closed(close) => Some(close),
            _ => None,
        })
    }

    pub(in crate::runtime) fn unresolved(&self) -> Option<&WorkflowUnobserved> {
        self.phases.iter().find_map(|phase| match phase {
            WorkflowPhase::Unresolved(unobserved) => Some(unobserved),
            _ => None,
        })
    }

    pub(in crate::runtime) fn abandoned(&self) -> bool {
        matches!(self.close(), Some(CompactionClose::Abandoned))
            || matches!(self.unresolved(), Some(WorkflowUnobserved::Abandoned))
    }
}

impl CommandOp {
    /// The report of its newest settled or closed phase.
    pub(in crate::runtime) fn report(&self) -> Option<&CommandReport> {
        self.phases.iter().rev().find_map(|phase| match phase {
            CommandPhase::Settled { report, .. } | CommandPhase::Closed(report) => Some(report),
            _ => None,
        })
    }
}

/// One operation in the ledger: its typed phases and the identity readers
/// match on, with the provenance of the response it records decoded on
/// first read. Ledgers share unchanged entries, so a driver asking every
/// round decodes each operation once.
///
/// Repository-only: published for the session store and crash harness, not
/// supported public API.
#[doc(hidden)]
pub struct LedgerOperation {
    kind: DurableOperationKind,
    operation: Operation,
    response: OnceLock<Option<ResponseProvenance>>,
    encoded: OnceLock<Vec<u8>>,
}

impl LedgerOperation {
    pub(in crate::runtime) fn new(operation: Operation) -> Self {
        Self {
            kind: operation.kind(),
            operation,
            response: OnceLock::new(),
            encoded: OnceLock::new(),
        }
    }

    /// Returns the operation identity.
    #[must_use]
    pub const fn operation_id(&self) -> u64 {
        self.operation.op()
    }

    /// Returns the operation kind.
    #[must_use]
    pub const fn kind(&self) -> &DurableOperationKind {
        &self.kind
    }

    pub(in crate::runtime) const fn operation(&self) -> &Operation {
        &self.operation
    }

    /// The kind of the newest phase, for read-only inspection outside the
    /// runtime.
    #[doc(hidden)]
    #[must_use]
    pub fn newest_phase_name(&self) -> &'static str {
        match self.operation.last_kind() {
            None | Some(PhaseKind::Prepared) => "prepared",
            Some(PhaseKind::DecisionRequired) => "decision_required",
            Some(PhaseKind::Claimed) => "claimed",
            Some(PhaseKind::Dispatched | PhaseKind::RelayRetry) => "dispatched",
            Some(PhaseKind::Unresolved) => "unresolved",
            Some(PhaseKind::Settled {
                not_dispatched: true,
            }) => "settled_not_dispatched",
            Some(PhaseKind::Settled { .. }) => "settled",
            Some(PhaseKind::Folded) => "folded",
        }
    }

    /// A provider attempt's settled evidence, through a fold that kept it.
    fn settled_evidence(&self) -> Option<&AttemptEvidence> {
        let attempt = self.operation.as_attempt()?;
        for phase in attempt.phases.iter().rev() {
            match phase {
                AttemptPhase::Folded(fold) if *fold != AttemptFold::Abandoned => {}
                AttemptPhase::Settled { evidence, .. } => return Some(evidence),
                _ => return None,
            }
        }
        None
    }

    /// The decision a provider round's settled outcome record names, for
    /// read-only inspection outside the runtime.
    #[doc(hidden)]
    #[must_use]
    pub fn settled_round_decision(&self) -> Option<&'static str> {
        match self.settled_evidence()? {
            AttemptEvidence::Round(outcome) => Some(outcome.decision.name()),
            _ => None,
        }
    }

    /// The response a provider attempt settled with: a round's response or
    /// a compaction's summary, for read-only inspection outside the runtime.
    #[doc(hidden)]
    #[must_use]
    pub fn settled_response(&self) -> Option<&plakous_model::ModelResponse> {
        match self.settled_evidence()? {
            AttemptEvidence::Round(outcome) => outcome.response(),
            AttemptEvidence::Summary(response) => Some(response),
            AttemptEvidence::Failure(_) | AttemptEvidence::RelayUnclaimed => None,
        }
    }

    /// When a provider attempt's newest phase carries evidence (its
    /// settlement or a reported unknown outcome), the decision that evidence
    /// names: `Some(None)` for evidence that is not a round's outcome
    /// record. For read-only inspection outside the runtime.
    #[doc(hidden)]
    #[must_use]
    pub fn newest_evidence_decision(&self) -> Option<Option<&'static str>> {
        let (AttemptPhase::Settled { evidence, .. }
        | AttemptPhase::Unresolved(AttemptUnobserved::Reported(evidence))) =
            self.operation.as_attempt()?.phases.last()?
        else {
            return None;
        };
        Some(match evidence {
            AttemptEvidence::Round(outcome) => Some(outcome.decision.name()),
            _ => None,
        })
    }

    /// A root command closed with a completed terminal: its command, root
    /// operation, turn and answer. For read-only inspection outside the
    /// runtime.
    #[doc(hidden)]
    #[must_use]
    pub fn completed_terminal(&self) -> Option<(&str, u64, TurnId, &plakous_model::ModelResponse)> {
        let Some(CommandPhase::Closed(CommandReport::Terminal(terminal))) =
            self.operation.as_command()?.phases.last()
        else {
            return None;
        };
        match &terminal.outcome {
            crate::runtime::terminal::DurableTerminalOutcome::Completed(response) => Some((
                terminal.command_id.as_str(),
                terminal.operation_id.0,
                terminal.turn_id,
                response,
            )),
            _ => None,
        }
    }

    pub(crate) fn class(&self) -> OperationClass {
        self.operation.class()
    }

    pub(crate) fn phase_count(&self) -> usize {
        self.operation.phase_count()
    }

    pub(crate) fn phase_kinds(&self) -> Vec<PhaseKind> {
        self.operation.phase_kinds()
    }

    /// The logical root the operation belongs to.
    pub(crate) fn root(&self) -> Option<ModelOperationRoot> {
        self.kind.operation_root()
    }

    pub(crate) fn turn(&self) -> Option<TurnId> {
        self.root().and_then(ModelOperationRoot::turn_id)
    }

    pub(crate) fn is_folded(&self) -> bool {
        self.class() == OperationClass::Folded
    }

    /// Whether this is a command operation.
    pub(crate) const fn is_command(&self) -> bool {
        matches!(self.kind, DurableOperationKind::Command { .. })
    }

    /// The provenance of the response it records.
    pub(crate) fn response_provenance(&self) -> Option<&ResponseProvenance> {
        self.response
            .get_or_init(|| ResponseProvenance::of_operation(&self.operation))
            .as_ref()
    }

    /// The exact encoding equality compares.
    fn encoded(&self) -> &[u8] {
        self.encoded
            .get_or_init(|| serde_json::to_vec(&self.operation).unwrap_or_default())
    }

    /// Whether its first `phases` equal `other`'s, which must be the same
    /// operation.
    pub(crate) fn extends(&self, other: &Self) -> bool {
        if self.operation_id() != other.operation_id() || self.kind != other.kind {
            return false;
        }
        if self.phase_count() < other.phase_count() {
            return false;
        }
        let mut prefix = self.operation.clone();
        let keep = other.phase_count();
        match &mut prefix {
            Operation::Command(command) => command.phases.truncate(keep),
            Operation::Call(call) => call.phases.truncate(keep),
            Operation::Attempt(attempt) => {
                attempt.phases.truncate(keep);
                // A reopened attempt may hold only its projection.
                attempt.request = other
                    .operation
                    .as_attempt()
                    .map_or_else(|| attempt.request.clone(), |old| old.request.clone());
            }
            Operation::Workflow(workflow) => workflow.phases.truncate(keep),
        }
        serde_json::to_vec(&prefix).is_ok_and(|bytes| bytes == other.encoded())
    }
}

impl Clone for LedgerOperation {
    fn clone(&self) -> Self {
        Self::new(self.operation.clone())
    }
}

impl PartialEq for LedgerOperation {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
            || (self.kind == other.kind
                && self.phase_count() == other.phase_count()
                && self.encoded() == other.encoded())
    }
}

impl Eq for LedgerOperation {}

impl std::fmt::Debug for LedgerOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LedgerOperation")
            .field("operation_id", &self.operation_id())
            .field("kind", &self.kind)
            .field("phases", &self.phase_kinds())
            .finish_non_exhaustive()
    }
}

impl crate::RuntimeOperationLedger {
    /// This ledger with `phases` appended to operation `id`.
    pub(in crate::runtime) fn advance(
        &self,
        id: u64,
        phases: impl IntoIterator<Item = Phase>,
    ) -> Result<Self, StateError> {
        let operation = self
            .operation(id)
            .ok_or(StateError::InvalidLedger)?
            .operation()
            .append(phases)?;
        self.replace_operation(LedgerOperation::new(operation))
    }

    /// This ledger with a newly allocated `operation` appended.
    pub(in crate::runtime) fn append_new(&self, operation: Operation) -> Result<Self, StateError> {
        self.append_operation(LedgerOperation::new(operation))
    }
}

impl Phase {
    /// The shape of the phase this appends.
    pub(in crate::runtime) const fn kind(&self) -> PhaseKind {
        match self {
            Self::Dispatched => PhaseKind::Dispatched,
            Self::Command(phase) => phase.kind(),
            Self::Call(phase) => phase.kind(),
            Self::Attempt(phase) => phase.kind(),
            Self::Workflow(phase) => phase.kind(),
        }
    }
}
