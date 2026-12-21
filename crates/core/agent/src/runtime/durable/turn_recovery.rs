//! Exact-open closure and local terminal recovery.

mod abandonment;
mod abandonment_rows;
pub(in crate::runtime) mod controls;
mod in_turn_compaction;
mod live_cancel;
mod relay;
mod replay;
#[cfg(test)]
#[path = "turn_recovery_review_tests.rs"]
pub(in crate::runtime::durable) mod review_tests;
mod terminal;
mod terminal_siblings;
mod verdict;

pub(in crate::runtime) use relay::recover_relay_round;

use terminal::{local_terminal_from_ledger, terminal_evidence_fold, terminal_turn_usage};

pub(in crate::runtime) use abandonment::{abandoned_turn_claim, abandonment_cause};
use abandonment::{
    abandoned_turn_note, abandoned_turn_segment, abandoned_turn_segment_with_note,
    abandonment_evidence_fold, abandonment_fold, close_as_unobserved, finalize_not_started,
    root_is_only_turn_operation, root_turn_command,
};
#[cfg(test)]
pub(in crate::runtime) use live_cancel::live_cancel_report;
pub(in crate::runtime) use live_cancel::observe_live_abandonment;

use abandonment_rows::{ClosureFacts, TurnFoldFacts, TurnRow};
pub use verdict::{CheckpointRecoveryVerdict, checkpoint_recovery_verdict};
pub(in crate::runtime) use verdict::{RecoveryVerdict, recovery_verdict};

use crate::runtime::LedgerOperation;
use crate::runtime::checkpoint::candidate::SuccessorFacts;
use crate::runtime::checkpoint::identity::history_segment_kind;
use crate::runtime::checkpoint::io::DurabilityCommitTelemetry;
use crate::runtime::checkpoint::owner::{CheckpointOwner, root_closure_report};
use crate::runtime::continuation::{runtime_manifest_error, terminal_record_for_command};
use crate::runtime::durable::{
    AbandonedRoot, AbandonedTurnRecoveryFold, LocalTerminalRecoveryFold,
};
use crate::runtime::observation::budget::ObservationBudget;
use crate::runtime::operation_record::typed::{CommandPhase, CommandReport, Operation, Phase};
use crate::runtime::operation_record::{OperationClass, fold_phase};
use crate::runtime::operation_record::{
    RoundDecision, is_accepted_root, pending_steering, provider_outcome, working_lifecycle,
};
use crate::runtime::terminal::{
    DurableAgentError, DurableTerminalOutcome, PendingTerminalResultRecord,
    TERMINAL_RESULT_RECORD_VERSION, finalized_operation_evidence,
};
use crate::runtime::{AbandonedTurnClaim, AbandonmentCause, OperationId};
use crate::{
    AgentError, AgentErrorKind, CheckpointId, CommandId, DriverState, DurableCommandDisposition,
    DurableCommandRecord, DurableOperationKind, RecoveryAction, RecoveryObligation,
    RecoveryObligationKind, RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot,
    SessionStoreError, TelemetryContext, TelemetryEmitter, TurnUsage, WorkingRecoveryPhase,
};
use plakous_model::{
    Actor, ContentBlock, ConversationItem, Digest, DigestDomain, DriverInstanceId, EntryId,
    HistorySegment, HistorySegmentKind, ModelOperationRoot, Provenance, ProviderState, RunId,
    SystemClock, TextBlock, TurnId,
};
use std::sync::Arc;

/// Recovery outside a live driver has no telemetry subscriber.
pub(super) fn recovery_telemetry(
    source: &DriverState,
) -> Result<DurabilityCommitTelemetry, AgentError> {
    let topology = source.topology();
    let id = source.id().as_uuid();
    Ok(DurabilityCommitTelemetry {
        emitter: Arc::new(TelemetryEmitter::disabled()),
        clock: Arc::new(SystemClock),
        context: TelemetryContext::new(
            DriverInstanceId::try_from(id).map_err(|error| AgentError::from_identity(&error))?,
            topology.session_id,
            topology.branch_id,
            RunId::try_from(id).map_err(|error| AgentError::from_identity(&error))?,
        ),
    })
}

pub(in crate::runtime) fn checkpoint_requires_closed_recovery(checkpoint: &DriverState) -> bool {
    matches!(checkpoint.lifecycle(), RuntimeLifecycle::Working { .. })
}

/// What an open does with a head whose turn waits at an effect decision.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum DecisionBarrier {
    /// Restore the turn at its barrier, to be decided.
    #[default]
    Restore,
    /// Close the turn as abandoned with the cause the caller asserts: the
    /// decision was never made, so the effect it guarded never started.
    Close(AbandonmentCause),
}

pub(in crate::runtime) enum RootClosure {
    FinalizeRecorded {
        terminal: LocalTerminalRecoveryFold,
    },
    Complete(LocalTerminalRecoveryFold),
    Abandon {
        fold: AbandonedTurnRecoveryFold,
        claim: AbandonedTurnClaim,
    },
}

impl RootClosure {
    pub(in crate::runtime) fn command_id(&self) -> &CommandId {
        match self {
            Self::FinalizeRecorded { terminal, .. } | Self::Complete(terminal) => {
                &terminal.command_id
            }
            Self::Abandon { fold, .. } => &fold.command_id,
        }
    }
}

/// Pure decision over the exact durable cut. The guards retain the current
/// closure scope; the classifier is not authority to widen that scope.
fn newest_root_turn_closure(
    checkpoint: &DriverState,
    barrier: DecisionBarrier,
) -> Result<Option<RootClosure>, AgentError> {
    if !checkpoint_requires_closed_recovery(checkpoint) {
        return Ok(None);
    }
    let refusal = match terminal_evidence_fold(checkpoint) {
        Ok(terminal) => {
            return Ok(Some(if terminal.synthesized.is_some() {
                RootClosure::Complete(terminal)
            } else {
                RootClosure::FinalizeRecorded { terminal }
            }));
        }
        Err(error) if error.kind() == AgentErrorKind::OutcomeUnknown => error,
        Err(error) => return Err(error),
    };
    match abandonment_evidence_fold(checkpoint, barrier) {
        Ok(fold) => Ok(Some(RootClosure::Abandon {
            claim: abandoned_turn_claim(&fold),
            fold,
        })),
        Err(error) if error.kind() == AgentErrorKind::OutcomeUnknown => {
            // Retain every existing closure (including its abandonment report)
            // before widening a previously refused recorded-terminal cut.
            match local_terminal_from_ledger(
                checkpoint,
                checkpoint.ledger(),
                checkpoint.lifecycle(),
                true,
            ) {
                Ok(terminal) => Ok(Some(RootClosure::FinalizeRecorded { terminal })),
                Err(error) if error.kind() == AgentErrorKind::OutcomeUnknown => Err(refusal),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
pub(in crate::runtime) fn local_terminal_recovery_fold(
    checkpoint: &DriverState,
) -> Result<LocalTerminalRecoveryFold, AgentError> {
    match newest_root_turn_closure(checkpoint, DecisionBarrier::Restore)? {
        Some(RootClosure::FinalizeRecorded { terminal, .. } | RootClosure::Complete(terminal)) => {
            Ok(terminal)
        }
        _ => Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "not a terminal closure",
        )),
    }
}

#[cfg(test)]
pub(in crate::runtime) fn abandoned_turn_recovery_fold(
    checkpoint: &DriverState,
) -> Result<AbandonedTurnRecoveryFold, AgentError> {
    match newest_root_turn_closure(checkpoint, DecisionBarrier::Restore) {
        Ok(Some(RootClosure::Abandon { fold, .. })) => Ok(fold),
        _ => abandonment_evidence_fold(checkpoint, DecisionBarrier::Restore),
    }
}

/// The closure a test cut's open would publish, read through the predicate.
#[cfg(test)]
pub(in crate::runtime) fn root_turn_closure_for_test(
    checkpoint: &DriverState,
) -> Result<Option<RootClosure>, AgentError> {
    newest_root_turn_closure(checkpoint, DecisionBarrier::Restore)
}

#[cfg(test)]
pub(in crate::runtime::durable) fn close_root_turn_for_test(
    checkpoint: &DriverState,
) -> Result<(plakous_model::CanonicalHistory, RuntimeOperationLedger), AgentError> {
    let Some(RootClosure::Abandon { fold, claim }) =
        newest_root_turn_closure(checkpoint, DecisionBarrier::Restore)?
    else {
        return Err(AgentError::new(
            AgentErrorKind::Session,
            "test cut is not an abandoned root",
        ));
    };
    let target = CheckpointId::try_from(uuid::Uuid::from_u128(0xA2_FFFF))
        .map_err(|error| AgentError::from_identity(&error))?;
    let closed = abandonment_closure_state(checkpoint, fold, claim, target)?;
    Ok((closed.history, closed.ledger))
}

/// The history and abandonment report the closure an open publishes at this
/// cut carries, as `recover_root_turn_publication` builds them, without a
/// store.
#[cfg(test)]
pub(in crate::runtime::durable) fn closure_for_test(
    checkpoint: &DriverState,
) -> Result<
    (
        plakous_model::CanonicalHistory,
        Option<crate::runtime::AbandonedTurnReport>,
    ),
    AgentError,
> {
    let closure = newest_root_turn_closure(checkpoint, DecisionBarrier::Restore)?
        .ok_or_else(|| AgentError::new(AgentErrorKind::Session, "test cut has no closure"))?;
    let report = root_closure_report(checkpoint, &closure)?;
    let target = CheckpointId::try_from(uuid::Uuid::from_u128(0xA2_FFFE))
        .map_err(|error| AgentError::from_identity(&error))?;
    let closed = match closure {
        RootClosure::Abandon { fold, claim } => {
            abandonment_closure_state(checkpoint, fold, claim, target)?
        }
        RootClosure::FinalizeRecorded { terminal } | RootClosure::Complete(terminal) => {
            terminal_closure_state(checkpoint, terminal, target)?
        }
    };
    Ok((closed.history, report))
}

/// Whether a newly opened owner closes this working head itself. Such a head
/// is not recovery-only; opening it is how it recovers.
pub(crate) fn reopen_closes_working_turn(checkpoint: &DriverState) -> bool {
    reopen_closes_working_turn_at(checkpoint, DecisionBarrier::Restore)
}

/// [`reopen_closes_working_turn`] for an open that treats an effect-decision
/// barrier as `barrier` says.
pub(crate) fn reopen_closes_working_turn_at(
    checkpoint: &DriverState,
    barrier: DecisionBarrier,
) -> bool {
    recovery_verdict(checkpoint.open_root(), checkpoint, barrier).closes()
}

pub(in crate::runtime) fn verdict_closure_at(
    checkpoint: &DriverState,
    barrier: DecisionBarrier,
) -> Result<Option<RootClosure>, AgentError> {
    recovery_verdict(checkpoint.open_root(), checkpoint, barrier).into_closure()
}

/// Whether the one predicate refuses this head as typed integrity.
pub(crate) fn recovery_verdict_refuses(checkpoint: &DriverState) -> bool {
    recovery_verdict(checkpoint.open_root(), checkpoint, DecisionBarrier::Restore).refuses()
}

/// Whether a newly opened owner abandons this head's unfinished turn, which
/// carries no definite result a record could have missed.
#[cfg(test)]
pub(in crate::runtime) fn reopen_abandons_working_turn(checkpoint: &DriverState) -> bool {
    match recovery_verdict(checkpoint.open_root(), checkpoint, DecisionBarrier::Restore) {
        RecoveryVerdict::Close(closure) => matches!(*closure, RootClosure::Abandon { .. }),
        _ => false,
    }
}

/// Whether the turn's dispatched root rests on a promoted assistant
/// continuation (`Continue`), for the model-round wording.
pub(in crate::runtime) fn model_round_boundary(
    checkpoint: &DriverState,
    fold: &AbandonedTurnRecoveryFold,
) -> bool {
    replay::closing_round_boundary(checkpoint.ledger(), fold.turn_id, fold.root_operation)
        == Some(replay::RoundBoundary::Model)
}

/// The decided retry or overflow fold the turn's dispatched root rests on,
/// for the note that says it was not sent.
fn unsent_decision(
    checkpoint: &DriverState,
    turn_id: TurnId,
    root: OperationId,
) -> Option<replay::UnsentDecision> {
    replay::unsent_decision(checkpoint.ledger(), turn_id, root)
}

/// A process session whose outcome no record establishes: recovery closes it
/// as outcome unknown and never signals its orphan.
fn last_root_turn(ledger: &RuntimeOperationLedger) -> Result<TurnId, AgentError> {
    ledger
        .commands()
        .into_iter()
        .filter(|command| is_accepted_root(command))
        .filter_map(DurableCommandRecord::turn_id)
        .next_back()
        .ok_or_else(|| {
            AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "an idle workflow has no turn to abandon",
            )
        })
}

fn abandoned_turn_entry_id(turn_id: TurnId) -> Result<EntryId, AgentError> {
    recovery_entry_id(&[
        b"plakous-agent/abandoned-turn-entry-v1",
        turn_id.as_uuid().as_bytes(),
    ])
}

fn recovery_entry_id(parts: &[&[u8]]) -> Result<EntryId, AgentError> {
    let digest = Digest::sha256(DigestDomain::ProviderOperation, 2, parts).map_err(|_| {
        AgentError::new(
            AgentErrorKind::Identity,
            "abandoned turn entry identity failed",
        )
    })?;
    let bytes = crate::derived_id::bytes(digest);
    EntryId::try_from(uuid::Uuid::from_bytes(bytes)).map_err(|_| {
        AgentError::new(
            AgentErrorKind::Identity,
            "abandoned turn entry identity is invalid",
        )
    })
}

fn uncertain_process_state(record: &LedgerOperation) -> bool {
    matches!(
        record.class(),
        OperationClass::Prepared
            | OperationClass::Claimed
            | OperationClass::Dispatched
            | OperationClass::Unresolved
    )
}

/// What the abandonment note of `fold` under `claim` and `cause` reads: the
/// note a recovery closure writes, and the one a live abandonment's
/// cancelled terminal writes after the prompt.
fn closure_facts<'a>(
    source: &'a DriverState,
    fold: &'a AbandonedTurnRecoveryFold,
    claim: AbandonedTurnClaim,
    cause: AbandonmentCause,
) -> ClosureFacts<'a> {
    ClosureFacts {
        source,
        fold,
        claim,
        cause,
        compacted: matches!(
            claim,
            AbandonedTurnClaim::NothingStarted | AbandonedTurnClaim::ToolRoundCompleted
        ) && in_turn_compaction::committed_since_round(
            source.ledger(),
            fold.turn_id,
            fold.root_operation,
        ),
        completed_effect_only: !fold.uncommitted_effect_operations.is_empty()
            && fold.effect_operations.is_empty()
            && fold.process_operations.is_empty(),
    }
}

/// Only the newest, still-unfolded round can owe history. Its response orders
/// the calls, including those for which the driver never wrote an intent.
fn abandoned_round(
    source: &DriverState,
    turn: TurnId,
) -> Result<Option<HistorySegment>, AgentError> {
    let ledger = source.ledger();
    let Some((provider, outcome)) = replay::newest_decision(ledger, turn) else {
        return Ok(None);
    };
    let batch = outcome.decision.tool_batch_budget();
    if !provider.completed() || (batch.is_none() && outcome.decision != RoundDecision::Continue) {
        return Ok(None);
    }
    let corrupt = || AgentError::from_store(SessionStoreError::corrupt());
    let response = outcome.response().ok_or_else(corrupt)?;
    if response.output().is_empty() {
        return Ok(None);
    }
    let mut items = response.output().to_vec();
    if let Some(starting_budget) = batch {
        use crate::runtime::continuation::{ContinuationToolSlot, decision_frame};

        let DurableOperationKind::Provider { attempt_id, .. } = provider.kind() else {
            return Err(corrupt());
        };
        let calls = crate::runtime::operation_record::collect_local_calls(
            response,
            &source.canonical().projection(),
        )
        .map_err(|_| corrupt())?;
        let mut effects = vec![None; calls.len()];
        let mut latest_decision = None;
        for record in ledger.operations() {
            if matches!(record.kind(), DurableOperationKind::EffectDecision {
                turn_id, attempt_id: attempt, ..
            } if *turn_id == turn && attempt == attempt_id)
            {
                latest_decision = Some(record);
            }
            if let DurableOperationKind::Effect {
                turn_id,
                attempt_id: attempt,
                call_id,
                source_index,
            } = record.kind()
                && *turn_id == turn
                && attempt == attempt_id
            {
                let index = *source_index as usize;
                if calls
                    .get(index)
                    .is_none_or(|call| call.call_id() != *call_id)
                    || effects[index].replace(record).is_some()
                {
                    return Err(corrupt());
                }
            }
        }
        // Resolving a decision ends the pause, but its prefix has already
        // spent part of the round's budget. Only later calls owe results.
        let frame = latest_decision
            .map(|record| decision_frame(source, &turn, record))
            .transpose()?;
        if frame.is_some_and(|frame| frame.provider_operation.0 != provider.operation_id()) {
            return Err(corrupt());
        }
        let mut budget = frame.map_or(starting_budget, |frame| frame.observation_budget);
        for (index, (call, effect)) in calls.into_iter().zip(effects).enumerate() {
            let slot = frame.map(|frame| &frame.slots[index]);
            items.push(match slot {
                Some(ContinuationToolSlot::Completed { item, .. }) => item.clone(),
                _ => recovered_tool_result(
                    turn,
                    call,
                    effect,
                    slot.map(ContinuationToolSlot::result_entry_id),
                    &mut budget,
                )?,
            });
        }
    }
    HistorySegment::new(history_segment_kind(&items), items)
        .map(Some)
        .map_err(|_| corrupt())
}

fn abandoned_call_entry_id(
    turn: TurnId,
    call: plakous_model::CallId,
) -> Result<EntryId, AgentError> {
    recovery_entry_id(&[
        b"plakous-agent/abandoned-call-entry-v1",
        turn.as_uuid().as_bytes(),
        call.as_uuid().as_bytes(),
    ])
}

fn recovered_tool_result(
    turn: TurnId,
    call: &plakous_model::ToolCallBlock,
    effect: Option<&LedgerOperation>,
    reserved_entry: Option<EntryId>,
    budget: &mut ObservationBudget,
) -> Result<ConversationItem, AgentError> {
    use crate::runtime::driver::execution::canonicalize_tool_execution;
    use crate::runtime::observation::{
        canonical_tool_result_item, clip_tool_result, normalized_tool_failure,
    };
    use crate::runtime::operation_record::typed::{CallOp, CallReport, PhaseKind};
    use plakous_tools::{ToolRuntimeError, ToolRuntimeErrorKind};

    let report = effect
        .and_then(|record| record.operation().as_call())
        .and_then(CallOp::report);
    match report {
        Some(CallReport::Effect {
            result_entry,
            result: Ok(execution),
        }) => canonicalize_tool_execution(*result_entry, *execution.clone(), budget),
        Some(CallReport::Effect {
            result_entry,
            result: Err(error),
        }) => {
            let error = ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                error.clone().into_error()?.message(),
            );
            let (result, _) = clip_tool_result(normalized_tool_failure(call, &error)?, budget)?;
            canonical_tool_result_item(*result_entry, result)
        }
        None => {
            // A dispatch warning must survive even when tool output exhausted the round.
            let entry = match (reserved_entry, effect) {
                (Some(entry), None) => entry,
                _ => abandoned_call_entry_id(turn, call.call_id())?,
            };
            let name = call.exposed_name().as_str();
            let message = if effect
                .is_some_and(|record| record.phase_kinds().contains(&PhaseKind::Dispatched))
            {
                format!("{name} was interrupted; it may have acted and was not retried")
            } else {
                format!("{name} was not started")
            };
            let error = ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, message);
            canonical_tool_result_item(entry, normalized_tool_failure(call, &error)?)
        }
        Some(_) => Err(AgentError::from_store(SessionStoreError::corrupt())),
    }
}

fn abandonment_closure_state(
    source: &DriverState,
    fold: AbandonedTurnRecoveryFold,
    claim: AbandonedTurnClaim,
    checkpoint_id: CheckpointId,
) -> Result<RootClosureState, AgentError> {
    let mut ledger = source.ledger().clone();
    for operation in &fold.settled_operations {
        let record = ledger
            .operation(operation.0)
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        if controls::same_turn_control(&ledger, record, fold.turn_id) {
            ledger = controls::settle_control(&ledger, record)?;
        }
    }
    let facts = closure_facts(source, &fold, claim, abandonment_cause(&fold));
    let mut history = source.canonical().history().clone();
    if let Some(round) = abandoned_round(source, fold.turn_id)? {
        history = history
            .append(round)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    }
    let history = history
        .append(abandonment_note(&facts, &ledger)?)
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    let ledger = abandonment_rows::close_uncertain_operations(ledger, &fold)?;
    let ledger = abandonment_rows::finalize_retained_operations(
        ledger,
        source,
        &fold,
        checkpoint_id,
        history.identity(),
    )?;
    let ledger = abandonment_rows::close_root(ledger, &facts, checkpoint_id, history.identity())?;
    Ok(RootClosureState {
        history,
        ledger,
        turn_id: fold.turn_id,
        command_id: fold.command_id,
        provider_state: None,
    })
}

/// The closure's one note, which names queued steering the closed turn never
/// applied. `ledger` has the turn's controls settled.
fn abandonment_note(
    facts: &ClosureFacts<'_>,
    ledger: &RuntimeOperationLedger,
) -> Result<HistorySegment, AgentError> {
    let segment = abandonment_rows::abandonment_segment(facts)?;
    if !controls::has_unapplied_steering(ledger, facts.fold.turn_id) {
        return Ok(segment);
    }
    let [ContentBlock::Text(text)] = segment.items()[0].blocks() else {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    };
    abandoned_turn_segment_with_note(
        facts.fold.turn_id,
        &format!(
            "{} Queued steering was not applied and is not retried.",
            text.text()
        ),
    )
}

/// The `Finalized RecoveryRequired` fold a finish carries (spec 01 §5.5).
///
/// A finish whose recorded failure is outcome-unknown commits a
/// `RecoveryRequired` terminal. Live, that consequence finalizes only the root
/// and its controls and leaves the turn's other records to the next owner's
/// `Finalized RecoveryRequired` row. A finish closes those records in its own
/// commit, so it applies that row too: the same note, claim and report a reopen
/// of the live consequence commit publishes.
pub(in crate::runtime) fn recovery_required_fold(
    source: &DriverState,
    terminal: &LocalTerminalRecoveryFold,
) -> Result<Option<AbandonedTurnRecoveryFold>, AgentError> {
    let Some((root, pending)) = &terminal.synthesized else {
        return Ok(None);
    };
    if !matches!(pending.outcome, DurableTerminalOutcome::RecoveryRequired(_)) {
        return Ok(None);
    }
    let ledger = source.ledger();
    let mut provider_operations = Vec::new();
    let mut process_operations = Vec::new();
    let mut settled_operations = Vec::new();
    for operation in terminal
        .operations
        .iter()
        .filter(|operation| *operation != root)
    {
        let record = ledger
            .operation(operation.0)
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        // Controls are Command records, so only the kinds below can be
        // uncertain work; a control falls through to settled.
        let uncertain = uncertain_process_state(record);
        match record.kind() {
            DurableOperationKind::Provider { .. } if uncertain => {
                provider_operations.push(*operation);
            }
            DurableOperationKind::ProcessSession { .. } if uncertain => {
                process_operations.push(*operation);
            }
            _ => settled_operations.push(*operation),
        }
    }
    Ok(Some(AbandonedTurnRecoveryFold {
        turn_id: terminal.turn_id,
        command_id: terminal.command_id.clone(),
        root_operation: *root,
        provider_operations,
        settled_operations,
        uncommitted_effect_operations: Vec::new(),
        effect_operations: Vec::new(),
        unrun_effect_operations: Vec::new(),
        process_operations,
        compaction_operations: Vec::new(),
        root: AbandonedRoot::AlreadyTerminal,
        tool_round_completed: false,
        barrier_cause: None,
    }))
}

/// The note a finish's `Finalized RecoveryRequired` fold appends, worded as
/// the abandonment closure words it over a ledger whose controls settled.
fn recovery_required_note(
    source: &DriverState,
    ledger: &RuntimeOperationLedger,
    fold: &AbandonedTurnRecoveryFold,
) -> Result<HistorySegment, AgentError> {
    let facts = closure_facts(
        source,
        fold,
        abandoned_turn_claim(fold),
        abandonment_cause(fold),
    );
    abandonment_note(&facts, ledger)
}

fn terminal_closure_state(
    source: &DriverState,
    fold: LocalTerminalRecoveryFold,
    checkpoint_id: CheckpointId,
) -> Result<RootClosureState, AgentError> {
    let abandoned = recovery_required_fold(source, &fold)?;
    let mut history = source.canonical().history().clone();
    let ledger = source.ledger().clone();
    if fold.withhold_prompt {
        let mut retained = history.segments().to_vec();
        retained.pop();
        history = plakous_model::CanonicalHistory::new(retained)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    }
    if !fold.output.is_empty() {
        history = history
            .append(
                HistorySegment::new(history_segment_kind(&fold.output), fold.output)
                    .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?,
            )
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    }
    if let Some(tail) = fold.tail {
        history = history
            .append(tail)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    }
    let (mut ledger, operations) = settle_turn_controls(ledger, &fold.operations, fold.turn_id)?;
    if let Some(abandoned) = &abandoned {
        history = history
            .append(recovery_required_note(source, &ledger, abandoned)?)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    }
    for operation in &operations {
        if let Some(record) = ledger.operation(operation.0)
            && matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
            && uncertain_process_state(record)
        {
            ledger = close_as_unobserved(&ledger, *operation, true)?;
            continue;
        }
        if let Some(settled) = terminal_siblings::settle_uncertain(source, &ledger, *operation)? {
            ledger = settled;
            continue;
        }
        if let Some((root, pending)) = &fold.synthesized
            && root == operation
        {
            ledger = ledger
                .advance_staged(
                    operation.0,
                    [Phase::Command(CommandPhase::Settled {
                        not_dispatched: false,
                        report: CommandReport::PendingTerminal(pending.clone()),
                    })],
                )
                .map_err(runtime_manifest_error)?;
        }
        let fold = ledger
            .operation(operation.0)
            .filter(|record| record.class() == OperationClass::Settled)
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))
            .and_then(|record| fold_phase(record, checkpoint_id, history.identity(), None))?;
        ledger = ledger
            .advance_staged(operation.0, [fold])
            .map_err(runtime_manifest_error)?;
    }
    Ok(RootClosureState {
        history,
        ledger,
        turn_id: fold.turn_id,
        command_id: fold.command_id,
        provider_state: fold.provider_state,
    })
}

/// Settles the turn's controls among `operations`, returning the others.
fn settle_turn_controls(
    mut ledger: RuntimeOperationLedger,
    operations: &[OperationId],
    turn_id: TurnId,
) -> Result<(RuntimeOperationLedger, Vec<OperationId>), AgentError> {
    let mut others = Vec::with_capacity(operations.len());
    for operation in operations {
        match ledger.operation(operation.0) {
            Some(record) if controls::same_turn_control(&ledger, record, turn_id) => {
                ledger = controls::settle_control(&ledger, record)?;
            }
            _ => others.push(*operation),
        }
    }
    Ok((ledger, others))
}

struct RootClosureState {
    history: plakous_model::CanonicalHistory,
    ledger: RuntimeOperationLedger,
    turn_id: TurnId,
    command_id: CommandId,
    provider_state: Option<ProviderState>,
}

fn close_queued_roots(
    source: &DriverState,
    turn: TurnId,
    mut ledger: RuntimeOperationLedger,
    id: CheckpointId,
    history: Digest,
) -> Result<RuntimeOperationLedger, AgentError> {
    for record in source.ledger().iter_operations() {
        if crate::runtime::operation_record::queued_root(source, record, turn) {
            ledger = finalize_not_started(ledger, record.operation_id(), id, history)?;
        }
    }
    Ok(ledger)
}

pub(in crate::runtime) async fn settle_restore_queue(
    owner: &mut CheckpointOwner,
    telemetry: &DurabilityCommitTelemetry,
) -> Result<(), AgentError> {
    let source = owner.checkpoint();
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::Turn { turn_id, .. },
        ..
    } = source.lifecycle()
    else {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    };
    if !source
        .ledger()
        .iter_operations()
        .any(|op| crate::runtime::operation_record::queued_root(&source, op, *turn_id))
    {
        return Ok(());
    }
    let checkpoint_id = owner.recovery_id()?;
    let history = source.canonical().history().clone();
    let ledger = close_queued_roots(
        &source,
        *turn_id,
        source.ledger().clone(),
        checkpoint_id,
        history.identity(),
    )?;
    owner
        .publish(
            SuccessorFacts {
                checkpoint_id,
                lifecycle: working_lifecycle(*turn_id, &ledger)?,
                history,
                ledger,
                jobs: source.jobs().clone(),
                named_state: source.named_state().clone(),
                context: source.canonical().context().retained_for_exact_resume(),
                family: source.provider_state().cloned(),
            },
            telemetry,
        )
        .await?;
    Ok(())
}

pub(in crate::runtime) async fn recover_root_turn_publication(
    owner: &mut CheckpointOwner,
    closure: RootClosure,
    checkpoint_id: CheckpointId,
    telemetry: &DurabilityCommitTelemetry,
) -> Result<(), AgentError> {
    let source = owner.checkpoint();
    let report = root_closure_report(&source, &closure)?;
    let RootClosureState {
        history,
        mut ledger,
        turn_id,
        command_id,
        provider_state,
    } = match closure {
        RootClosure::Abandon { fold, claim } => {
            abandonment_closure_state(&source, fold, claim, checkpoint_id)?
        }
        RootClosure::FinalizeRecorded { terminal } | RootClosure::Complete(terminal) => {
            terminal_closure_state(&source, terminal, checkpoint_id)?
        }
    };
    let command = root_turn_command(&ledger, turn_id)?;
    if command.command_id() != command_id.as_str() {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let mut terminal = terminal_record_for_command(&ledger, command)?;
    if let Some(report) = report {
        // Attach the report to the one terminal, including when its outcome
        // was already delivered and only sibling work remained outstanding.
        terminal.abandonment = Some(report);
        let record = ledger
            .operation(terminal.operation_id.0)
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        let Operation::Command(mut command) = record.operation().clone() else {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        };
        // A root this commit closed carries the report in that close; a root
        // closed earlier is enriched by a second close.
        let closed_here = source
            .ledger()
            .operation(terminal.operation_id.0)
            .is_none_or(|before| before.phase_count() < command.phases.len());
        if closed_here {
            command.phases.pop();
        }
        command
            .phases
            .push(CommandPhase::Closed(CommandReport::Terminal(Box::new(
                terminal,
            ))));
        let operation = LedgerOperation::new(Operation::Command(command));
        ledger = if closed_here {
            ledger.rewrite_newest_phase(operation)
        } else {
            ledger.replace_operation(operation)
        }
        .map_err(runtime_manifest_error)?;
    }
    let ledger = close_queued_roots(&source, turn_id, ledger, checkpoint_id, history.identity())?;
    let lifecycle = working_lifecycle(turn_id, &ledger)?;
    if !matches!(lifecycle, RuntimeLifecycle::Quiescent) {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    owner
        .publish(
            SuccessorFacts {
                checkpoint_id,
                lifecycle,
                history,
                ledger,
                jobs: source.jobs().clone(),
                named_state: source.named_state().clone(),
                context: source.canonical().context().retained_for_exact_resume(),
                family: provider_state,
            },
            telemetry,
        )
        .await?;
    Ok(())
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit test assertions, matching the sibling durable tests"
)]
mod abandoned_turn_note_tests;

#[cfg(test)]
mod abandoned_turn_position_tests;
