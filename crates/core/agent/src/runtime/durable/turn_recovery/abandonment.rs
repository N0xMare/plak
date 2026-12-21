use super::{
    AbandonedRoot, AbandonedTurnClaim, AbandonedTurnRecoveryFold, AbandonmentCause, Actor,
    AgentError, AgentErrorKind, CheckpointId, CommandId, ContentBlock, ConversationItem, Digest,
    DriverState, DurableAgentError, DurableCommandRecord, DurableOperationKind,
    DurableTerminalOutcome, HistorySegment, HistorySegmentKind, ModelOperationRoot, OperationId,
    PendingTerminalResultRecord, Provenance, RecoveryAction, RecoveryObligationKind,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot, SessionStoreError,
    TERMINAL_RESULT_RECORD_VERSION, TextBlock, TurnFoldFacts, TurnId, TurnRow, TurnUsage,
    abandoned_turn_entry_id, abandonment_rows, controls, finalized_operation_evidence,
    in_turn_compaction, is_accepted_root, last_root_turn, replay, runtime_manifest_error,
    terminal_record_for_command,
};
use crate::runtime::continuation::decode_restored_continuation;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::{
    self, AttemptFold, AttemptPhase, AttemptUnobserved, CallPhase, CallUnobserved, CommandPhase,
    CompactionClose, Fold, Operation, Phase, PhaseKind, WorkflowPhase, WorkflowUnobserved,
};

/// Reads the one plan that abandons a working root turn.
///
/// Two things leave a turn unfinished. A process that dies mid-turn — a signal
/// past the graceful deadline, a `SIGKILL`, a crash — leaves the turn's command
/// dispatched with no result. A live owner that loses sight of one outcome
/// delivers `RecoveryRequired` and finalizes the command, but leaves the
/// operation it could not see outstanding. Nothing can establish those outcomes
/// afterwards without journal evidence. Only a newly opened owner runs this
/// fold to decide which operations it can close as uncertain before accepting work.
///
/// It accepts provider attempts, tool effects, joined process sessions and one
/// compaction. A pending effect decision is restored unless the caller
/// explicitly closes the barrier.
///
/// # Errors
///
/// Returns `OutcomeUnknown` when the checkpoint is anything but such a turn,
/// and a corrupt-store error when one of the turn's provider records does not
/// decode.
pub(super) fn abandonment_evidence_fold(
    checkpoint: &DriverState,
    barrier: super::DecisionBarrier,
) -> Result<AbandonedTurnRecoveryFold, AgentError> {
    abandonment_fold(checkpoint, barrier)
}

/// [`abandonment_evidence_fold`] as a live cancel reads it: the same rows
/// over the live head.
pub(super) fn abandonment_fold(
    checkpoint: &DriverState,
    barrier: super::DecisionBarrier,
) -> Result<AbandonedTurnRecoveryFold, AgentError> {
    let refuse = |message: &'static str| AgentError::new(AgentErrorKind::OutcomeUnknown, message);
    let RuntimeLifecycle::Working {
        root, obligations, ..
    } = checkpoint.lifecycle()
    else {
        return Err(refuse("abandoning a turn requires one recovery-only root"));
    };
    let ledger = checkpoint.ledger();
    let turn_id = match root {
        RuntimeWorkingRoot::Turn { turn_id, .. } => *turn_id,
        // A compaction fenced after its turn already delivered
        // recovery-required leaves only the compaction outstanding, so the
        // working root names the compaction's workflow. The turn it interrupted
        // is the last admitted root turn, and the root check below requires it
        // to be terminal as recovery-required.
        RuntimeWorkingRoot::SessionWorkflow(_) => last_root_turn(ledger)?,
    };
    let root_command = root_turn_command(ledger, turn_id)?;
    let root_dispatched = ledger
        .command_operation(root_command)
        .is_some_and(|record| {
            matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) }
            if *bound == turn_id)
                && record.class() == OperationClass::Dispatched
        });
    let mut provider_operations = Vec::with_capacity(obligations.len());
    let mut settled_operations = Vec::with_capacity(obligations.len());
    let mut uncommitted_effect_operations = Vec::new();
    let mut effect_operations = Vec::with_capacity(obligations.len());
    let mut unrun_effect_operations = Vec::with_capacity(obligations.len());
    let mut process_operations = Vec::new();
    let mut compaction_operations = Vec::new();
    let mut compaction_workflow = None;
    let mut compaction_records = 0_usize;
    let mut root_operation = None;
    // A barrier this open closes is the one decision its restorable frame
    // names; any other decision record keeps its own rule.
    let closed_decision = match barrier {
        super::DecisionBarrier::Close(_) => decode_restored_continuation(checkpoint)
            .ok()
            .map(|frame| frame.decision_operation.0),
        super::DecisionBarrier::Restore => None,
    };
    let facts = TurnFoldFacts {
        source: checkpoint,
        turn_id,
        tool_batch: replay::completed_tool_batch(ledger, turn_id),
        closed_decision,
    };
    let mut barrier_closed = false;
    for obligation in obligations {
        let record = ledger
            .operation(obligation.operation_id())
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        if crate::runtime::operation_record::queued_root(checkpoint, record, turn_id) {
            continue;
        }
        if controls::same_turn_control(ledger, record, turn_id)
            && obligation.kind() == RecoveryObligationKind::Command
            && match obligation.action() {
                RecoveryAction::ProvenNotDispatched => record.class() == OperationClass::Prepared,
                RecoveryAction::FinalizationRequired => {
                    record.class() == OperationClass::Dispatched || record.completed()
                }
                _ => false,
            }
        {
            settled_operations.push(OperationId(record.operation_id()));
            continue;
        }
        // A compaction and its provider attempt belong to the compaction's
        // workflow, not to the turn, and neither was applied: a compaction's
        // effect exists only through its own commit, which never happened.
        let workflow = match record.kind() {
            DurableOperationKind::Compaction { workflow_id }
            | DurableOperationKind::Provider {
                root: ModelOperationRoot::SessionWorkflow(workflow_id),
                ..
            } => Some(*workflow_id),
            _ => None,
        };
        if let Some(workflow) = workflow {
            if !match obligation.action() {
                RecoveryAction::ProviderEvidenceRequired => true,
                RecoveryAction::FinalizationRequired => record.completed(),
                _ => false,
            } || compaction_workflow
                .replace(workflow)
                .is_some_and(|seen| seen != workflow)
            {
                return Err(refuse(
                    "this checkpoint's compaction is outside abandonment scope",
                ));
            }
            if matches!(record.kind(), DurableOperationKind::Compaction { .. }) {
                compaction_records = compaction_records.saturating_add(1);
            }
            compaction_operations.push(OperationId(record.operation_id()));
            continue;
        }
        if record.turn() != Some(turn_id) {
            return Err(refuse(
                "abandoning a turn requires every obligation to be its own",
            ));
        }
        let operation = OperationId(record.operation_id());
        match abandonment_rows::turn_row(&facts, obligation, record, root_operation.is_none()) {
            Some(TurnRow::Root) => root_operation = Some(operation),
            Some(TurnRow::Settled) => settled_operations.push(operation),
            Some(TurnRow::CompletedUnadded) => {
                settled_operations.push(operation);
                uncommitted_effect_operations.push(operation);
            }
            Some(TurnRow::ProviderUncertain) => provider_operations.push(operation),
            Some(TurnRow::EffectUncertain) => effect_operations.push(operation),
            Some(TurnRow::EffectUnrun) => {
                barrier_closed |= closed_decision == Some(operation.0);
                unrun_effect_operations.push(operation);
            }
            Some(TurnRow::ProcessUncertain) => process_operations.push(operation),
            None => {
                return Err(refuse(
                    "this checkpoint is outstanding on more than work a turn can abandon",
                ));
            }
        }
    }
    if !compaction_operations.is_empty() && compaction_records != 1 {
        return Err(refuse("an abandoned compaction must be exactly one"));
    }
    // A root dispatched with no result whose last round landed asking the
    // harness for a tool is unfinished too: the process was lost before it
    // prepared that tool. Every tool, cell and nested call is durably prepared
    // before it dispatches (a Code Mode `exec` is shown as started first), so
    // the absence of one proves that tool never started. Completed tool or
    // process evidence owing finalization is not that shape: something ran. A
    // landed round that did not ask the harness for a tool — text only, or a
    // provider-hosted call the provider already ran — keeps its own recovery
    // rule.
    let asked_for_a_tool = facts.tool_batch.is_some();
    let root_without_work = root_operation.is_some_and(|operation| {
        root_is_only_turn_operation(ledger, turn_id, operation)
            && ledger.iter_operations().any(|record| {
                record.operation_id() == operation.0
                    && matches!(
                        record.class(),
                        OperationClass::Prepared | OperationClass::Dispatched
                    )
                    && root_turn_command(ledger, turn_id)
                        .is_ok_and(|command| command.op() == Some(record.operation_id()))
            })
    });
    let tool_round_completed = match root_operation {
        Some(operation) => replay::closing_round_boundary(ledger, turn_id, operation).is_some(),
        None => false,
    };
    let decision_unsent = match root_operation {
        Some(operation) => replay::unsent_decision(ledger, turn_id, operation).is_some(),
        _ => false,
    };
    let root_dispatched_without_result = asked_for_a_tool
        && settled_operations.iter().all(|operation| {
            ledger.iter_operations().any(|record| {
                record.operation_id() == operation.0
                    && (matches!(record.kind(), DurableOperationKind::Provider { .. })
                        || controls::same_turn_control(ledger, record, turn_id))
            })
        })
        && root_operation.is_some_and(|operation| {
            ledger.iter_operations().any(|record| {
                record.operation_id() == operation.0 && record.class() == OperationClass::Dispatched
            })
        });
    if provider_operations.is_empty()
        && effect_operations.is_empty()
        && uncommitted_effect_operations.is_empty()
        && unrun_effect_operations.is_empty()
        && process_operations.is_empty()
        && compaction_operations.is_empty()
        && !root_dispatched_without_result
        && !root_without_work
        && !tool_round_completed
        && !decision_unsent
        && !root_operation.is_some_and(|operation| {
            root_dispatched && in_turn_compaction::committed_since_round(ledger, turn_id, operation)
        })
    {
        return Err(refuse(
            "this checkpoint has no unfinished work for a turn to abandon",
        ));
    }
    let command_id = CommandId::new(root_command.command_id())
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    let (root_operation, root) = if let Some(operation) = root_operation {
        let prepared = ledger.iter_operations().any(|record| {
            record.operation_id() == operation.0 && record.class() == OperationClass::Prepared
        });
        (
            operation,
            if prepared {
                AbandonedRoot::Prepared
            } else {
                AbandonedRoot::Dispatched
            },
        )
    } else {
        let terminal = terminal_record_for_command(ledger, root_command)
            .map_err(|_| refuse("the turn's root command is neither running nor terminal"))?;
        if !matches!(
            terminal.outcome,
            DurableTerminalOutcome::RecoveryRequired(_)
        ) {
            return Err(refuse(
                "a turn that delivered a definite result has nothing to abandon",
            ));
        }
        (terminal.operation_id, AbandonedRoot::AlreadyTerminal)
    };
    Ok(AbandonedTurnRecoveryFold {
        turn_id,
        command_id,
        root_operation,
        provider_operations,
        settled_operations,
        uncommitted_effect_operations,
        effect_operations,
        unrun_effect_operations,
        process_operations,
        compaction_operations,
        root,
        tool_round_completed,
        barrier_cause: match barrier {
            super::DecisionBarrier::Close(cause) if barrier_closed => Some(cause),
            _ => None,
        },
    })
}

pub(super) fn root_is_only_turn_operation(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
    root: OperationId,
) -> bool {
    ledger.iter_operations().all(|record| {
        record.turn() != Some(turn_id)
            || record.operation_id() == root.0
            || controls::same_turn_control(ledger, record, turn_id)
    })
}

/// The accepted root command that admitted this turn.
pub(super) fn root_turn_command(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> Result<&DurableCommandRecord, AgentError> {
    ledger
        .iter_commands()
        .find(|command| command.turn_id() == Some(turn_id) && is_accepted_root(command))
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))
}

/// The strongest claim the cut supports, which is the one worth printing.
///
/// A running tool outranks an unobserved request, because it is the one that
/// can have changed something outside this session. An unobserved request
/// outranks an unapplied compaction because it is the turn's own work.
pub(in crate::runtime) fn abandoned_turn_claim(
    fold: &AbandonedTurnRecoveryFold,
) -> AbandonedTurnClaim {
    if !fold.effect_operations.is_empty()
        || !fold.process_operations.is_empty()
        || !fold.uncommitted_effect_operations.is_empty()
    {
        AbandonedTurnClaim::RunningTool
    } else if !fold.provider_operations.is_empty() {
        AbandonedTurnClaim::ModelRequest
    } else if !fold.compaction_operations.is_empty() {
        AbandonedTurnClaim::CompactionNotApplied
    } else if fold.tool_round_completed {
        AbandonedTurnClaim::ToolRoundCompleted
    } else {
        AbandonedTurnClaim::NothingStarted
    }
}

/// The one entry a turn abandoned with an unfinished model request leaves.
///
/// The reader of a later turn has to be able to see that the request happened
/// and that nothing came back, or the same prompt simply looks unanswered and
/// the next round repeats it as if nothing had been sent.
///
/// `User` with `Provenance::Instruction` is the product's harness-authored
/// spelling, not a claim that the operator typed this: the pair is what
/// `SessionHistoryItem::is_harness_authored` reads, so a transcript labels the
/// entry `harness` rather than `user`. It is spelled that way because it is the
/// only historical actor every wire format can carry. `System` was truthful and
/// unsendable: the Responses route renders it `role: "system"` inside `input`,
/// which the backend refuses outright with HTTP 400 and
/// `System messages are not allowed`; the Messages route refuses to translate a
/// historical instruction actor at all. A note the next request cannot carry is
/// worse than no note, because it takes the whole session down with it.
pub(super) fn abandoned_turn_segment(
    turn_id: TurnId,
    claim: AbandonedTurnClaim,
    cause: AbandonmentCause,
) -> Result<HistorySegment, AgentError> {
    abandoned_turn_segment_with_note(turn_id, abandoned_turn_note(claim, cause))
}

pub(super) fn abandoned_turn_segment_with_note(
    turn_id: TurnId,
    note: &str,
) -> Result<HistorySegment, AgentError> {
    let text = TextBlock::new(note.to_owned(), None)
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    let item = ConversationItem::new(
        abandoned_turn_entry_id(turn_id)?,
        Actor::User,
        vec![ContentBlock::Text(text)],
        Provenance::Instruction,
    )
    .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    HistorySegment::new(HistorySegmentKind::Conversation, vec![item])
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))
}

/// Settles an operation that never started as not dispatched and folds it,
/// in one checkpoint.
pub(super) fn finalize_not_started(
    ledger: RuntimeOperationLedger,
    operation_id: u64,
    checkpoint_id: CheckpointId,
    history_identity: Digest,
) -> Result<RuntimeOperationLedger, AgentError> {
    let record = ledger
        .operation(operation_id)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let phases = if let DurableOperationKind::Command {
        turn_id: Some(turn_id),
    } = record.kind()
    {
        let command = root_turn_command(&ledger, *turn_id)?;
        let evidence = typed::CommandReport::PendingTerminal(Box::new(
            PendingTerminalResultRecord {
                remedy: None,
                version: TERMINAL_RESULT_RECORD_VERSION,
                command_id: command.command_id().to_owned(),
                turn_id: *turn_id,
                operation_id: OperationId(record.operation_id()),
                outcome: DurableTerminalOutcome::Cancelled(DurableAgentError::from_error(
                    &AgentError::new(
                        AgentErrorKind::Session,
                        if root_is_only_turn_operation(
                            &ledger,
                            *turn_id,
                            OperationId(record.operation_id()),
                        ) {
                            "the turn was abandoned after the process was lost, before any work started"
                        } else {
                            "the accepted root was abandoned before dispatch"
                        },
                    ),
                )?),
                usage: TurnUsage::default(),
            },
        ));
        let finalized = finalized_operation_evidence(&evidence, checkpoint_id, history_identity)?;
        vec![
            Phase::Command(CommandPhase::Settled {
                not_dispatched: true,
                report: evidence,
            }),
            Phase::Command(CommandPhase::Closed(finalized)),
        ]
    } else {
        vec![
            Phase::Call(CallPhase::settled(typed::CallReport::NotStarted, true)),
            Phase::Call(CallPhase::Folded(Fold::Kept)),
        ]
    };
    ledger
        .advance_staged(operation_id, phases)
        .map_err(runtime_manifest_error)
}

/// Records that an operation's outcome was never observed and closes it as
/// abandoned, in that order and in one checkpoint, so a later reader sees
/// both facts and the operation is never replayed. Its family says what the
/// abandonment means: a lost tool may have changed something, a lost model
/// request may have cost money, and a lost compaction changed nothing.
///
/// With `keep_report`, an outcome its executor or provider already reported
/// as unknown keeps that report through the fold; a turn's abandonment hides
/// it, so an abandoned round bills nothing.
pub(super) fn close_as_unobserved(
    ledger: &RuntimeOperationLedger,
    operation: OperationId,
    keep_report: bool,
) -> Result<RuntimeOperationLedger, AgentError> {
    if let Some(ledger) = in_turn_compaction::finalize_completed_fold(ledger, operation)? {
        return Ok(ledger);
    }
    let record = ledger
        .operation(operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let already_unknown = record.operation().last_kind() == Some(PhaseKind::Unresolved);
    let (unknown, closed) = match record.operation() {
        Operation::Call(call) => (
            Phase::Call(CallPhase::Unresolved(CallUnobserved::Abandoned)),
            Phase::Call(CallPhase::Folded(
                if keep_report
                    && matches!(
                        call.phases.last(),
                        Some(CallPhase::Unresolved(CallUnobserved::Reported { .. }))
                    )
                {
                    Fold::Kept
                } else {
                    Fold::Abandoned
                },
            )),
        ),
        Operation::Attempt(attempt) => (
            Phase::Attempt(AttemptPhase::Unresolved(AttemptUnobserved::Abandoned)),
            Phase::Attempt(AttemptPhase::Folded(
                if keep_report
                    && matches!(
                        attempt.phases.last(),
                        Some(AttemptPhase::Unresolved(AttemptUnobserved::Reported(_)))
                    )
                {
                    AttemptFold::Kept
                } else {
                    AttemptFold::Abandoned
                },
            )),
        ),
        Operation::Workflow(_) => (
            Phase::Workflow(WorkflowPhase::Unresolved(WorkflowUnobserved::Abandoned)),
            Phase::Workflow(WorkflowPhase::Closed(CompactionClose::Abandoned)),
        ),
        Operation::Command(_) => {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        }
    };
    let phases = if already_unknown {
        vec![closed]
    } else {
        vec![unknown, closed]
    };
    ledger
        .advance(operation.0, phases)
        .map_err(runtime_manifest_error)
}

pub(in crate::runtime) const fn abandonment_cause(
    fold: &AbandonedTurnRecoveryFold,
) -> AbandonmentCause {
    if let Some(cause) = fold.barrier_cause {
        return cause;
    }
    match fold.root {
        AbandonedRoot::Prepared | AbandonedRoot::Dispatched => AbandonmentCause::ProcessLost,
        AbandonedRoot::AlreadyTerminal => AbandonmentCause::Interrupted,
    }
}

pub(in crate::runtime) const fn abandoned_turn_note(
    claim: AbandonedTurnClaim,
    cause: AbandonmentCause,
) -> &'static str {
    match (claim, cause) {
        (AbandonedTurnClaim::ToolRoundCompleted, _) => {
            "this turn was abandoned after its tool round completed. The turn was interrupted \
             before the next model request was prepared. The completed tool results remain \
             in this history; they are not retried."
        }
        (AbandonedTurnClaim::RunningTool, AbandonmentCause::ProcessLost) => {
            "this turn was abandoned after the process was lost while a tool was \
             running. The tool's command may have run to completion and changed the \
             workspace, and its result was never observed. It is not retried. Check the workspace before \
             relying on what came before this point."
        }
        (AbandonedTurnClaim::RunningTool, AbandonmentCause::Interrupted) => {
            "this turn stopped while a tool or process it started was still running, \
             and its completion could not be confirmed. The command may have run to \
             completion and changed the workspace; its result was never observed. It is not retried. Check the \
             workspace before relying on what came before this point."
        }
        (AbandonedTurnClaim::ModelRequest, AbandonmentCause::ProcessLost) => {
            "the model request for this turn was abandoned after its outcome became \
             uncertain: the process was lost before any response was observed. It may \
             have been dispatched and billed. No response from it is part of this \
             history."
        }
        (AbandonedTurnClaim::ModelRequest, AbandonmentCause::Interrupted) => {
            "the model request for this turn was interrupted before its outcome was \
             observed. It may have been processed and billed. No response from it is \
             part of this history, and it is not retried."
        }
        (AbandonedTurnClaim::CompactionNotApplied, AbandonmentCause::ProcessLost) => {
            "this turn was abandoned after the process was lost while the conversation \
             was being compacted. Compaction was not applied; the history before this \
             point is unchanged. The compaction request may have been billed. No \
             response from this turn is part of this history."
        }
        (AbandonedTurnClaim::CompactionNotApplied, AbandonmentCause::Interrupted) => {
            "this turn stopped while the conversation was being compacted. Compaction \
             was not applied; the history before this point is unchanged. The \
             compaction request may have been billed. No response from this turn is \
             part of this history."
        }
        (AbandonedTurnClaim::NothingStarted, AbandonmentCause::ProcessLost) => {
            "this turn was abandoned after the process was lost. Exact evidence \
             proves the tool its last round asked for never started; nothing after \
             that round ran. The tool is not retried."
        }
        (AbandonedTurnClaim::NothingStarted, AbandonmentCause::Interrupted) => {
            "this turn stopped before anything it asked for started, so nothing ran \
             and nothing was changed. Nothing is retried."
        }
    }
}
