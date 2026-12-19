//! Immutable operation evidence, lifecycle folding and tool bindings.

use crate::runtime::{
    DurableActorCommandEffect, OperationId, ToolExecutionResult, TurnRecoveryOperationId,
};
use crate::{
    AgentError, AgentErrorKind, DriverState, DurableCommandDisposition, DurableCommandRecord,
    DurableOperationKind, RecoveryAction, RecoveryHandlerSignature, RecoveryObligation,
    RecoveryObligationKind, RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot,
    WorkingRecoveryPhase,
};
use plakous_model::{
    AttemptId, ContentBlock, ConversationView, Digest, DigestDomain, EntryId, ModelError,
    ModelErrorKind, ModelOperationRoot, ModelResponse, ToolCallBlock, ToolCallState,
    ToolExecutionOwner, TurnId,
};
use plakous_tools::ToolInvocation;
use std::collections::BTreeSet;

mod headroom;
mod provider_outcome;
mod reader;
mod rows;
pub(in crate::runtime) mod typed;
pub(super) use headroom::{
    BATCH_HEADROOM_REFUSAL, TOOL_REQUEST_RECORD_RESERVATION, has_operation_headroom,
};
pub(crate) use reader::OperationClass;
#[cfg(test)]
pub(in crate::runtime) use rows::call_rows_at;
pub(crate) use rows::operation_rows;
#[cfg(test)]
pub(in crate::runtime) use rows::{attempt_rows_of, close_bodies_of, command_row, progress_row_of};
use typed::LedgerOperation;
mod retirement;

/// The relay transmission a round's newest dispatch recorded, when located.
pub(in crate::runtime) fn recorded_relay_locator(
    record: &LedgerOperation,
) -> Option<(ModelJournalLocator, TurnBudgets, bool)> {
    let attempt = record.operation().as_attempt()?;
    match attempt.transmissions().last()?.0 {
        typed::Relay::Located {
            locator,
            budgets,
            over_budget,
        } => Some((ModelJournalLocator::clone(locator), *budgets, *over_budget)),
        typed::Relay::Direct | typed::Relay::Unlocated => None,
    }
}
use plakous_model::ModelJournalLocator;
pub(crate) use provider_outcome::ResponseProvenance;
#[cfg(test)]
pub(in crate::runtime) use provider_outcome::test_support;
pub(in crate::runtime) use provider_outcome::{
    DecidedRemedy, FailTurnShape, ProviderAttemptResult, ProviderOutcome, RoundDecision,
    TurnBudgets, provider_outcome, recorded_provider_response,
};
pub(super) use retirement::{
    has_retirement_boundary, retire_live_ledger, validate_live_retirement,
};

impl TurnRecoveryOperationId {
    /// Returns the durable operation sequence within its session runtime.
    #[must_use]
    pub const fn sequence(self) -> u64 {
        self.0
    }
}

impl From<OperationId> for TurnRecoveryOperationId {
    fn from(value: OperationId) -> Self {
        Self(value.0)
    }
}

/// The phase a round's provider attempt ends in, carrying `outcome`.
pub(super) fn provider_terminal_phase(
    attempt: Result<&ModelResponse, &AgentError>,
    outcome: &ProviderOutcome,
    dispatched: bool,
    expected_provider_dispatch: Option<(Digest, AttemptId)>,
) -> typed::Phase {
    let evidence = typed::AttemptEvidence::Round(Box::new(outcome.clone()));
    let settled = |not_dispatched| {
        typed::Phase::Attempt(typed::AttemptPhase::Settled {
            not_dispatched,
            evidence: evidence.clone(),
        })
    };
    let unresolved = || {
        typed::Phase::Attempt(typed::AttemptPhase::Unresolved(
            typed::AttemptUnobserved::Reported(evidence.clone()),
        ))
    };
    if !dispatched {
        settled(true)
    } else if let Some((prepared_call, attempt_id)) = expected_provider_dispatch
        && attempt.is_err_and(|error| {
            error
                .model_error()
                .and_then(ModelError::dispatch_rejection)
                .is_some_and(|proof| proof.matches(prepared_call, attempt_id))
        })
    {
        settled(true)
    } else if expected_provider_dispatch.is_some()
        && attempt.is_err_and(|error| {
            error
                .model_error()
                .and_then(ModelError::dispatch_rejection)
                .is_some()
        })
    {
        // A rejection claim bound to another call/attempt is not evidence for
        // this durable operation and cannot be downgraded to an ordinary
        // terminal provider failure.
        unresolved()
    } else if attempt.is_err_and(|error| error.kind() == AgentErrorKind::OutcomeUnknown) {
        unresolved()
    } else {
        settled(false)
    }
}

/// The phase that folds a settled operation into the commit `checkpoint_id`
/// publishes over `conversation_identity`: a command closes with its report,
/// a pending terminal made final with `abandonment` when it was cancelled;
/// every other operation keeps its settlement.
pub(in crate::runtime) fn fold_phase(
    record: &LedgerOperation,
    checkpoint_id: crate::CheckpointId,
    conversation_identity: Digest,
    abandonment: Option<crate::runtime::AbandonedTurnReport>,
) -> Result<typed::Phase, AgentError> {
    let lost = || {
        AgentError::new(
            AgentErrorKind::Internal,
            "finalized operation lost its proven terminal evidence",
        )
    };
    if record.class() != OperationClass::Settled {
        return Err(lost());
    }
    match record.operation() {
        typed::Operation::Command(command) => {
            let report = command.report().ok_or_else(lost)?;
            Ok(typed::Phase::Command(typed::CommandPhase::Closed(
                super::terminal::finalized_operation_evidence_with(
                    report,
                    checkpoint_id,
                    conversation_identity,
                    abandonment,
                )?,
            )))
        }
        _ => kept_fold(record),
    }
}

/// The phase that folds a settled operation keeping its settlement as it
/// is: a command closes with its report unchanged.
pub(in crate::runtime) fn kept_fold(record: &LedgerOperation) -> Result<typed::Phase, AgentError> {
    let lost = || {
        AgentError::new(
            AgentErrorKind::Internal,
            "finalized operation lost its proven terminal evidence",
        )
    };
    if record.class() != OperationClass::Settled {
        return Err(lost());
    }
    Ok(match record.operation() {
        typed::Operation::Command(command) => typed::Phase::Command(typed::CommandPhase::Closed(
            command.report().ok_or_else(lost)?.clone(),
        )),
        typed::Operation::Call(_) => {
            typed::Phase::Call(typed::CallPhase::Folded(typed::Fold::Kept))
        }
        typed::Operation::Attempt(_) => {
            typed::Phase::Attempt(typed::AttemptPhase::Folded(typed::AttemptFold::Kept))
        }
        typed::Operation::Workflow(workflow) => typed::Phase::Workflow(
            typed::WorkflowPhase::Closed(match workflow.settlement().ok_or_else(lost)?.1 {
                None => typed::CompactionClose::Kept,
                Some(error) => typed::CompactionClose::Failed(error.clone()),
            }),
        ),
    })
}

/// The phase a tool effect ends in, carrying the executor's `result`.
pub(super) fn tool_operation_terminal_phase(
    result: &Result<ToolExecutionResult, AgentError>,
    dispatched: bool,
    result_entry_id: EntryId,
) -> Result<typed::Phase, AgentError> {
    Ok(typed::Phase::Call(
        if dispatched
            && result
                .as_ref()
                .is_err_and(|error| error.kind() == AgentErrorKind::OutcomeUnknown)
        {
            typed::CallPhase::Unresolved(typed::CallUnobserved::reported(result_entry_id, result)?)
        } else {
            typed::CallPhase::settled(
                typed::CallReport::effect(result_entry_id, result)?,
                !dispatched,
            )
        },
    ))
}

pub(super) fn working_lifecycle(
    turn_id: TurnId,
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    working_lifecycle_for_root(ModelOperationRoot::Turn(turn_id), ledger)
}

pub(super) fn compaction_success_lifecycle(
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    let turn_id =
        ledger
            .operations()
            .into_iter()
            .find_map(|record| match (record.kind(), record.class()) {
                (
                    DurableOperationKind::Command {
                        turn_id: Some(turn_id),
                    },
                    OperationClass::Prepared | OperationClass::Dispatched,
                ) => Some(*turn_id),
                _ => None,
            });
    match turn_id {
        Some(turn_id) => working_lifecycle(turn_id, ledger),
        None => Ok(RuntimeLifecycle::Quiescent),
    }
}

/// Prefer the turn root when a Dispatched Command shares the ledger with a
/// compaction `SessionWorkflow` (tool-group boundary). Idle compact remains
/// `SessionWorkflow`-only.
fn coalesce_working_roots(
    current: ModelOperationRoot,
    incoming: ModelOperationRoot,
) -> Result<ModelOperationRoot, AgentError> {
    if current == incoming {
        return Ok(current);
    }
    match (current, incoming) {
        (ModelOperationRoot::Turn(turn_id), ModelOperationRoot::SessionWorkflow(_))
        | (ModelOperationRoot::SessionWorkflow(_), ModelOperationRoot::Turn(turn_id)) => {
            Ok(ModelOperationRoot::Turn(turn_id))
        }
        _ => Err(AgentError::new(
            AgentErrorKind::Internal,
            "durable working set mixes logical operation roots",
        )),
    }
}

pub(crate) fn working_lifecycle_for_root(
    default_root: ModelOperationRoot,
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    let operations = ledger.operations();
    let mut active_root = None;
    for record in operations
        .iter()
        .filter(|record| record.class() != OperationClass::Folded)
    {
        if record.is_command() && record.class() == OperationClass::Prepared {
            continue;
        }
        let Some(record_root) = record.root() else {
            continue;
        };
        active_root = Some(match active_root {
            Some(existing) => coalesce_working_roots(existing, record_root)?,
            None => record_root,
        });
    }
    // When the dispatched turn has just finished, a queued root becomes
    // the next open turn. A prepared control is never a turn admission.
    // A predecessor's retired attempts stay bound until the next dispatch
    // clears that counter, so defer the handoff in that case.
    let operation_root = active_root
        .or_else(|| {
            ledger
                .retired_counter()
                .map(|(turn, _)| ModelOperationRoot::Turn(turn))
        })
        .or_else(|| {
            // Match the driver's queue: follow-ups first, FIFO within each
            // class. Once admitted, the store cannot swap an unfinished root.
            operations
                .iter()
                .filter_map(|record| {
                    let DurableOperationKind::Command {
                        turn_id: Some(turn),
                    } = *record.kind()
                    else {
                        return None;
                    };
                    if record.class() != OperationClass::Prepared {
                        return None;
                    }
                    let command = ledger.operation_command(record)?;
                    if command.turn_id() != Some(turn) || !is_accepted_root(command) {
                        return None;
                    }
                    let follow_up = command.kind() == super::DurableCommandKind::FollowUp;
                    Some((follow_up, ModelOperationRoot::Turn(turn)))
                })
                .min_by_key(|(follow_up, _)| !follow_up)
                .map(|(_, root)| root)
        })
        .unwrap_or(default_root);
    let mut obligations = Vec::new();
    let mut phase = WorkingRecoveryPhase::Finalization;
    for record in &operations {
        use OperationClass as C;
        use RecoveryObligationKind as K;
        let (kind, action) = match (record.kind().obligation_kind(), record.class()) {
            (_, C::Folded) => continue,
            (K::ProviderAttempt, C::Prepared | C::Dispatched | C::Unresolved) => {
                (K::ProviderAttempt, RecoveryAction::ProviderEvidenceRequired)
            }
            (K::Compaction, C::Prepared | C::Dispatched | C::Unresolved) => {
                (K::Compaction, RecoveryAction::ProviderEvidenceRequired)
            }
            (K::Effect, C::Prepared | C::Claimed | C::Dispatched | C::Unresolved) => {
                (K::Effect, RecoveryAction::EffectEvidenceRequired)
            }
            (K::ProcessSession, C::Prepared | C::Dispatched) => {
                (K::ProcessSession, RecoveryAction::EffectEvidenceRequired)
            }
            (K::Command, C::Prepared) => (K::Command, RecoveryAction::ProvenNotDispatched),
            (K::Command, C::Dispatched) => (K::Command, RecoveryAction::FinalizationRequired),
            (K::EffectDecision, C::DecisionRequired) => {
                (K::EffectDecision, RecoveryAction::RestoreEffectDecision)
            }
            (K::EffectDecision, C::Prepared) => {
                (K::EffectDecision, RecoveryAction::ProvenNotDispatched)
            }
            (kind, C::Settled) => (kind, RecoveryAction::FinalizationRequired),
            (_, C::Unresolved) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation state has no certified recovery action",
                ));
            }
            (_, C::Claimed) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "non-effect operation retained a tool dispatch claim",
                ));
            }
            _ => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation kind retained an impossible durable state",
                ));
            }
        };
        phase = match action {
            RecoveryAction::RestoreEffectDecision
                if phase != WorkingRecoveryPhase::EffectReconciliation =>
            {
                WorkingRecoveryPhase::EffectDecision
            }
            RecoveryAction::EffectEvidenceRequired => WorkingRecoveryPhase::EffectReconciliation,
            RecoveryAction::ProviderEvidenceRequired | RecoveryAction::ProvenNotDispatched
                if !matches!(
                    phase,
                    WorkingRecoveryPhase::EffectReconciliation
                        | WorkingRecoveryPhase::EffectDecision
                ) =>
            {
                WorkingRecoveryPhase::DispatchEvidence
            }
            RecoveryAction::RestoreEffectDecision
            | RecoveryAction::ProviderEvidenceRequired
            | RecoveryAction::ProvenNotDispatched
            | RecoveryAction::FinalizationRequired => phase,
        };
        let signature = RecoveryHandlerSignature::new(kind, action);
        obligations.push(RecoveryObligation::new(record.operation_id(), signature));
    }
    if obligations.is_empty() {
        Ok(RuntimeLifecycle::Quiescent)
    } else {
        let root = match operation_root {
            ModelOperationRoot::Turn(turn_id) => RuntimeWorkingRoot::Turn {
                turn_id,
                next_round: 1,
            },
            ModelOperationRoot::SessionWorkflow(workflow_id) => {
                RuntimeWorkingRoot::SessionWorkflow(workflow_id)
            }
        };
        Ok(RuntimeLifecycle::Working {
            root,
            recovery_phase: phase,
            obligations,
        })
    }
}

/// Records a quiescent ledger holds before a checkpoint drops finalized
/// evidence. Below this, keeping everything is cheaper than rebuilding.
pub(super) const LEDGER_RETENTION_HIGH_WATER: usize = 2_048;

/// Commands kept for idempotent retry, oldest first to go.
pub(in crate::runtime) const COMMAND_RETENTION_WINDOW: usize = 256;

/// Whether the ledger has grown enough to drop finalized evidence.
pub(super) fn ledger_needs_retention(ledger: &RuntimeOperationLedger) -> bool {
    ledger
        .command_count()
        .saturating_add(ledger.operation_count())
        >= LEDGER_RETENTION_HIGH_WATER
}

/// Drops the finalized evidence of earlier turns from a quiescent ledger.
///
/// Kept: every operation that is not `Finalized`; the last
/// [`COMMAND_RETENTION_WINDOW`] commands (the idempotency window), commands
/// for still-owned or unsettled roots and, for
/// each accepted root among them, its root operation, which is what a reopen
/// rebuilds that turn's result from; the last accepted root turn and
/// everything after its root operation; the latest completed provider
/// response, which carries the
/// previous-response metadata of the next request; the newest finalized
/// provider record, which the paid-fold guard reads (a failed fold before a
/// refused turn would otherwise be dropped and paid for again); and every
/// composition group any kept record belongs to, since a group is only valid
/// whole. The newest finalized harness fold carrying a completed response and
/// its provider record also stay, so response-free errors, ordinary rounds and
/// reopen do not erase the next summary instruction.
pub(super) fn retain_quiescent_ledger(
    ledger: &RuntimeOperationLedger,
    owned_turns: &BTreeSet<TurnId>,
) -> Result<RuntimeOperationLedger, AgentError> {
    retain_quiescent_ledger_with_anchor(
        ledger,
        owned_turns,
        crate::manifest::RetentionAnchor::ExistingHighest,
    )
}

pub(super) fn retain_quiescent_ledger_with_anchor(
    ledger: &RuntimeOperationLedger,
    owned_turns: &BTreeSet<TurnId>,
    anchor: crate::manifest::RetentionAnchor,
) -> Result<RuntimeOperationLedger, AgentError> {
    let commands = ledger.commands();
    let window_start = commands.len().saturating_sub(COMMAND_RETENTION_WINDOW);
    let last_root = commands
        .iter()
        .rposition(|command| is_accepted_root(command));
    let operations = ledger.operations();
    let last_turn = last_root.and_then(|index| commands[index].turn_id());
    let last_turn_start = operations
        .iter()
        .find(|record| last_turn.is_some() && command_kind_turn_id(record) == last_turn)
        .map_or(u64::MAX, |record| record.operation_id());
    let mut unsettled_turns = operations
        .iter()
        .filter_map(|record| {
            if record.is_folded() {
                return None;
            }
            match record.kind() {
                DurableOperationKind::Command { turn_id } => *turn_id,
                _ => None,
            }
        })
        .collect::<BTreeSet<_>>();
    unsettled_turns.extend(owned_turns.iter().copied());
    let first_sequence = commands
        .get(window_start)
        .map_or(u64::MAX, |command| command.sequence());
    let kept_roots = commands
        .iter()
        .filter(|command| {
            command.sequence() >= first_sequence
                || command
                    .turn_id()
                    .is_some_and(|turn_id| unsettled_turns.contains(&turn_id))
        })
        .filter(|command| is_accepted_root(command))
        .filter_map(|command| command.turn_id())
        .chain(ledger.retired_counter().map(|(root, _)| root))
        .collect::<BTreeSet<_>>();
    // Keep the whole group of an existing anchor. New-root admission supplies
    // its pending operation instead, atomically replacing that sequence anchor.
    let last_operation = matches!(&anchor, crate::manifest::RetentionAnchor::ExistingHighest)
        .then(|| operations.last().map(|record| record.operation_id()))
        .flatten();
    let latest_response = operations
        .iter()
        .rev()
        .find(|record| completed_provider_response(record))
        .map(|record| record.operation_id());
    let latest_provider = operations
        .iter()
        .rev()
        .find(|record| {
            record.is_folded() && matches!(record.kind(), DurableOperationKind::Provider { .. })
        })
        .map(|record| record.operation_id());
    let latest_harness = crate::runtime::compaction::instruction::latest_harness_fold(ledger)
        .map(|(compaction, provider, _)| [compaction.operation_id(), provider.operation_id()]);
    let base = |record: &LedgerOperation| {
        !record.is_folded()
            || Some(record.operation_id()) == last_operation
            || record.operation_id() >= last_turn_start
            || Some(record.operation_id()) == latest_response
            || Some(record.operation_id()) == latest_provider
            || latest_harness.is_some_and(|pair| pair.contains(&record.operation_id()))
            || command_kind_turn_id(record).is_some_and(|turn_id| kept_roots.contains(&turn_id))
    };
    ledger
        .retained(
            anchor,
            |command| {
                command.sequence() >= first_sequence
                    || command
                        .turn_id()
                        .is_some_and(|turn_id| unsettled_turns.contains(&turn_id))
                    || last_root
                        .is_some_and(|index| command.sequence() == commands[index].sequence())
            },
            base,
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "operation ledger retention produced an invalid ledger",
            )
        })
}

fn command_kind_turn_id(record: &LedgerOperation) -> Option<TurnId> {
    match record.kind() {
        DurableOperationKind::Command { turn_id } => *turn_id,
        _ => None,
    }
}

fn completed_provider_response(record: &LedgerOperation) -> bool {
    matches!(
        record.phase_kinds().last(),
        Some(
            typed::PhaseKind::Settled {
                not_dispatched: false
            } | typed::PhaseKind::Folded
        )
    ) && record
        .operation()
        .as_attempt()
        .and_then(typed::AttemptOp::outcome)
        .and_then(ProviderOutcome::response)
        .is_some_and(|response| !response.output().is_empty())
}

/// Whether a command admitted a root turn.
pub(in crate::runtime) fn is_accepted_root(command: &DurableCommandRecord) -> bool {
    command.disposition() == DurableCommandDisposition::Accepted
        && matches!(command.effect(), DurableActorCommandEffect::Root)
}

/// Whether an operation is the accepted steer queued for `turn_id`.
pub(in crate::runtime) fn pending_steering(
    checkpoint: &DriverState,
    record: &LedgerOperation,
    turn_id: TurnId,
) -> bool {
    record.turn() == Some(turn_id)
        && checkpoint
            .ledger()
            .operation_command(record)
            .is_some_and(|command| {
                command.turn_id() == Some(turn_id)
                    && command.disposition() == DurableCommandDisposition::Accepted
                    && matches!(
                        command.effect(),
                        DurableActorCommandEffect::SteerQueued { .. }
                    )
            })
}

/// Whether a prepared command operation is a root queued behind `active_turn`.
pub(in crate::runtime) fn queued_root(
    checkpoint: &DriverState,
    record: &LedgerOperation,
    active_turn: TurnId,
) -> bool {
    let DurableOperationKind::Command {
        turn_id: Some(turn_id),
    } = record.kind()
    else {
        return false;
    };
    *turn_id != active_turn
        && record.class() == OperationClass::Prepared
        && checkpoint
            .ledger()
            .operation_command(record)
            .is_some_and(|command| command.turn_id() == Some(*turn_id) && is_accepted_root(command))
}

pub(super) fn effect_operation_intent_digest(
    checkpoint: &DriverState,
    operation_id: OperationId,
) -> Result<Digest, AgentError> {
    let record = checkpoint
        .ledger()
        .operation(operation_id.0)
        .ok_or_else(|| {
            AgentError::new(
                AgentErrorKind::Internal,
                "effect claim referenced an unknown operation",
            )
        })?;
    match record.operation().as_call().map(|call| &call.request) {
        Some(typed::CallRequest::Mutating(envelope)) => Ok(envelope.intent_digest),
        _ => Err(AgentError::new(
            AgentErrorKind::Session,
            "durable effect intent could not be reconstructed",
        )),
    }
}

pub(super) fn tool_operation_binding(
    turn_id: TurnId,
    attempt_id: AttemptId,
    source_index: usize,
    call: &ToolCallBlock,
) -> Result<Digest, AgentError> {
    let call_bytes = serde_json::to_vec(call).map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "tool operation input could not be canonicalized",
        )
    })?;
    Digest::sha256(
        DigestDomain::ProviderOperation,
        2,
        &[
            b"tool",
            turn_id.as_uuid().as_bytes(),
            attempt_id.as_uuid().as_bytes(),
            &source_index.to_be_bytes(),
            &call_bytes,
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "tool operation identity could not be constructed",
        )
    })
}

pub(super) fn canonical_tool_operation_binding(
    source_index: usize,
    invocation: &ToolInvocation,
) -> Result<Digest, AgentError> {
    let identity = invocation.identity();
    let canonical = serde_json::to_vec(&(
        identity.tool_id().as_str(),
        identity.name(),
        identity.semantic_version(),
        identity.definition_digest(),
        identity.executor_id().as_str(),
        invocation.call_id(),
        invocation.correlation(),
        invocation.arguments().digest(),
    ))
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "canonical tool operation input could not be encoded",
        )
    })?;
    Digest::sha256(
        DigestDomain::ProviderOperation,
        3,
        &[
            b"canonical-tool",
            invocation.turn_id().as_uuid().as_bytes(),
            invocation.attempt_id().as_uuid().as_bytes(),
            &source_index.to_be_bytes(),
            &canonical,
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "canonical tool operation identity could not be constructed",
        )
    })
}

pub(super) fn collect_local_calls<'a>(
    response: &'a ModelResponse,
    history: &ConversationView,
) -> Result<Vec<&'a ToolCallBlock>, ModelError> {
    let mut calls = Vec::new();
    let mut identities = BTreeSet::new();
    for item in history.items() {
        for block in item.blocks() {
            if let ContentBlock::ToolCall(call) = block {
                identities.insert(call.call_id());
            }
        }
    }
    for item in response.output() {
        for block in item.blocks() {
            let ContentBlock::ToolCall(call) = block else {
                continue;
            };
            if !identities.insert(call.call_id()) {
                return Err(ModelError::new(
                    ModelErrorKind::InvalidEvent,
                    "model response contains a duplicate tool-call identity",
                ));
            }
            match call.owner() {
                ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. }
                    if matches!(
                        call.state(),
                        ToolCallState::Requested | ToolCallState::Pending
                    ) =>
                {
                    calls.push(call);
                }
                ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. } => {
                    return Err(ModelError::new(
                        ModelErrorKind::InvalidEvent,
                        "model requested local dispatch with a terminal tool-call state",
                    ));
                }
                ToolExecutionOwner::ProviderHosted { .. } => {}
                _ => {
                    return Err(ModelError::new(
                        ModelErrorKind::InvalidEvent,
                        "model response contains an unsupported tool execution owner",
                    ));
                }
            }
        }
    }
    Ok(calls)
}

#[cfg(test)]
mod row_pins;
#[cfg(test)]
mod tests;
