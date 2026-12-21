use super::{
    AgentError, AgentErrorKind, CommandId, DriverState, DurableCommandRecord, DurableOperationKind,
    DurableTerminalOutcome, LocalTerminalRecoveryFold, ModelOperationRoot, OperationId,
    PendingTerminalResultRecord, RecoveryAction, RecoveryObligationKind, RoundDecision,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot, SessionStoreError,
    TERMINAL_RESULT_RECORD_VERSION, TurnId, TurnUsage, WorkingRecoveryPhase, controls,
    pending_steering, provider_outcome, replay, root_turn_command, terminal_record_for_command,
    terminal_siblings, uncertain_process_state,
};
use crate::runtime::LedgerOperation;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::CommandReport;
use crate::runtime::terminal::response_segment;
use plakous_model::ModelErrorKind;

pub(super) fn terminal_evidence_fold(
    checkpoint: &DriverState,
) -> Result<LocalTerminalRecoveryFold, AgentError> {
    local_terminal_from_ledger(
        checkpoint,
        checkpoint.ledger(),
        checkpoint.lifecycle(),
        false,
    )
}

pub(super) fn local_terminal_from_ledger(
    checkpoint: &DriverState,
    ledger: &RuntimeOperationLedger,
    lifecycle: &RuntimeLifecycle,
    allow_uncertain_siblings: bool,
) -> Result<LocalTerminalRecoveryFold, AgentError> {
    // Prepared controls leave DispatchEvidence even when the provider round landed.
    // The exact debt checks below still reject unfinished provider or tool work.
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::Turn { turn_id, .. },
        recovery_phase,
        obligations,
    } = lifecycle
    else {
        return Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "working checkpoint is outside local terminal finalization scope",
        ));
    };
    let root_command = root_turn_command(ledger, *turn_id)?;
    let root_operation = ledger
        .command_operation(root_command)
        .filter(|record| {
            matches!(
                record.kind(),
                DurableOperationKind::Command {
                    turn_id: Some(operation_turn)
                } if operation_turn == turn_id
            )
        })
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if !allow_uncertain_siblings && root_operation.class() == OperationClass::Dispatched {
        return landed_terminal_recovery_fold(checkpoint, root_command, root_operation, *turn_id);
    }
    if !allow_uncertain_siblings
        && !matches!(
            recovery_phase,
            WorkingRecoveryPhase::Finalization | WorkingRecoveryPhase::DispatchEvidence
        )
    {
        return Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "working checkpoint is outside local terminal finalization scope",
        ));
    }
    let root_finalized = root_operation.is_folded();
    let root_recorded = root_finalized || root_operation.class() == OperationClass::Settled;
    if allow_uncertain_siblings && !root_recorded {
        return Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "working checkpoint requires nonlocal recovery evidence",
        ));
    }
    if root_finalized {
        terminal_record_for_command(ledger, root_command)?;
    }
    let mut operations = Vec::with_capacity(obligations.len());
    for obligation in obligations {
        let record = ledger
            .operation(obligation.operation_id())
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        if crate::runtime::operation_record::queued_root(checkpoint, record, *turn_id) {
            continue;
        }
        if controls::same_turn_control(ledger, record, *turn_id)
            && obligation.kind() == RecoveryObligationKind::Command
            && matches!(
                (record.class(), obligation.action()),
                (
                    OperationClass::Prepared,
                    RecoveryAction::ProvenNotDispatched
                ) | (
                    OperationClass::Dispatched | OperationClass::Settled,
                    RecoveryAction::FinalizationRequired
                )
            )
        {
            operations.push(OperationId(record.operation_id()));
            continue;
        }
        if allow_uncertain_siblings
            && root_recorded
            && record.turn() == Some(*turn_id)
            && terminal_siblings::is_uncertain(record, obligation)
        {
            operations.push(OperationId(record.operation_id()));
            continue;
        }
        if obligation.action() != RecoveryAction::FinalizationRequired {
            return Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "working checkpoint requires nonlocal recovery evidence",
            ));
        }
        let local_kind = match (record.kind(), obligation.kind()) {
            (DurableOperationKind::Command { .. }, RecoveryObligationKind::Command) => {
                !root_finalized
            }
            (DurableOperationKind::Provider { .. }, RecoveryObligationKind::ProviderAttempt) => {
                true
            }
            (DurableOperationKind::Effect { .. }, RecoveryObligationKind::Effect)
            | (
                DurableOperationKind::ProcessSession { .. },
                RecoveryObligationKind::ProcessSession,
            ) => root_finalized,
            _ => false,
        };
        if record.turn() != Some(*turn_id)
            || record.class() != OperationClass::Settled
            || !local_kind
        {
            return Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "working checkpoint lacks exact local finalization evidence",
            ));
        }
        operations.push(OperationId(record.operation_id()));
    }
    if root_finalized {
        // The root already delivered its terminal. Only close exact sibling
        // debt, retaining every record's own evidence and the existing history.
        return Ok(LocalTerminalRecoveryFold {
            synthesized: None,
            turn_id: *turn_id,
            command_id: CommandId::new(root_command.command_id())
                .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?,
            operations,
            output: Vec::new(),
            withhold_prompt: false,
            tail: None,
            provider_state: checkpoint.provider_state().cloned(),
        });
    }
    if !operations.contains(&OperationId(root_operation.operation_id())) {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let Some(CommandReport::PendingTerminal(pending)) = root_operation
        .operation()
        .as_command()
        .filter(|_| root_operation.class() == OperationClass::Settled)
        .and_then(crate::runtime::operation_record::typed::CommandOp::report)
    else {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    };
    if pending.command_id != root_command.command_id()
        || pending.turn_id != *turn_id
        || pending.operation_id != OperationId(root_operation.operation_id())
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let mut provider_state = None;
    let output = match &pending.outcome {
        DurableTerminalOutcome::Completed(completed) => {
            // The history does not hold the output yet: it comes from the
            // one completed provider result the terminal names.
            let matching_responses = ledger
                .iter_operations()
                .filter(|record| operations.contains(&OperationId(record.operation_id())))
                .filter(|record| matches!(record.kind(), DurableOperationKind::Provider { .. }))
                // Every provider record of the turn decoded above.
                .filter(|record| record.completed())
                .filter_map(provider_outcome)
                .filter_map(|outcome| outcome.response().cloned())
                .filter(|response| {
                    crate::runtime::terminal::CompletedResponse::of(response) == *completed
                })
                .collect::<Vec<_>>();
            let [response] = matching_responses.as_slice() else {
                return Err(AgentError::new(
                    AgentErrorKind::OutcomeUnknown,
                    "terminal response lacks one exact completed provider result",
                ));
            };
            response
                .validate_for_commit()
                .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
            provider_state = response.provider_state().cloned();
            response.output().to_vec()
        }
        DurableTerminalOutcome::Cancelled(_)
        | DurableTerminalOutcome::Failed(_)
        | DurableTerminalOutcome::RecoveryRequired(_) => Vec::new(),
    };
    Ok(LocalTerminalRecoveryFold {
        synthesized: None,
        turn_id: *turn_id,
        command_id: CommandId::new(root_command.command_id())
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?,
        operations,
        output,
        withhold_prompt: false,
        tail: None,
        provider_state,
    })
}

/// The finish row (spec 01 §5.5): root R `Dispatched` and T's newest round
/// provider P carrying a recorded `Terminal` or `FailTurn` decision. Recovery
/// runs the consequence commit the live driver would have run over the
/// recorded response, decision and budgets; it measures and classifies
/// nothing. Every other same-turn record settles: with its own evidence, as
/// a control (pending steers unapplied), or, for an uncertain process
/// session, closed as outcome unknown.
fn landed_terminal_recovery_fold(
    checkpoint: &DriverState,
    command: &DurableCommandRecord,
    root: &LedgerOperation,
    turn_id: TurnId,
) -> Result<LocalTerminalRecoveryFold, AgentError> {
    let refusal = || {
        AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "landed response is outside exact local finalization scope",
        )
    };
    let ledger = checkpoint.ledger();
    let (provider, recorded) = replay::newest_decision(ledger, turn_id).ok_or_else(refusal)?;
    if !matches!(
        provider.class(),
        OperationClass::Settled | OperationClass::Unresolved
    ) || !matches!(
        recorded.decision,
        RoundDecision::Terminal | RoundDecision::FailTurn(_)
    ) {
        return Err(refusal());
    }
    let records = ledger.operations();
    let mut operations = vec![
        OperationId(root.operation_id()),
        OperationId(provider.operation_id()),
    ];
    for record in &records {
        if operations.contains(&OperationId(record.operation_id())) || record.is_folded() {
            continue;
        }
        if crate::runtime::operation_record::queued_root(checkpoint, record, turn_id) {
            continue;
        }
        if record.turn() != Some(turn_id) {
            return Err(refusal());
        }
        let settles = if controls::same_turn_control(ledger, record, turn_id) {
            pending_steering(checkpoint, record, turn_id)
                || record.class() == OperationClass::Settled
        } else {
            match (record.kind(), record.class()) {
                (DurableOperationKind::Command { .. }, OperationClass::Settled) => false,
                (_, OperationClass::Settled) => true,
                (DurableOperationKind::ProcessSession { .. }, _) => uncertain_process_state(record),
                _ => false,
            }
        };
        if !settles {
            return Err(refusal());
        }
        operations.push(OperationId(record.operation_id()));
    }
    let (outcome, response, tail, provider_state) = match &recorded.decision {
        RoundDecision::Terminal => {
            let response = recorded.response().cloned().ok_or_else(refusal)?;
            response
                .validate_for_commit()
                .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
            if let Err(error) = response_segment(&response)
                && error.model_kind() == Some(ModelErrorKind::OutputLimit)
            {
                // An earlier build could record Terminal before checking its segment.
                let trailing =
                    crate::runtime::driver::trailing_prompt(checkpoint.canonical().history(), None);
                let tail = crate::runtime::driver::failure_prompt_tail(
                    turn_id, &error, false, trailing, None,
                )?
                .into_commit()?;
                (
                    DurableTerminalOutcome::Failed(super::DurableAgentError::from_error(&error)?),
                    None,
                    tail,
                    None,
                )
            } else {
                let provider_state = response.provider_state().cloned();
                (
                    DurableTerminalOutcome::Completed(
                        crate::runtime::terminal::CompletedResponse::of(&response),
                    ),
                    Some(response),
                    (false, None),
                    provider_state,
                )
            }
        }
        RoundDecision::FailTurn(shape) => {
            let error = shape.failure.clone().into_error()?;
            let trailing =
                crate::runtime::driver::trailing_prompt(checkpoint.canonical().history(), None);
            let tail = crate::runtime::driver::failure_prompt_tail(
                turn_id,
                &error,
                shape.prompt_withheld,
                trailing,
                None,
            )?
            .into_commit()?;
            let provider_state = if crate::runtime::driver::failure_preserves_artifact(&error) {
                checkpoint.provider_state().cloned()
            } else {
                None
            };
            let failure = shape.failure.clone();
            let outcome = match failure.kind {
                AgentErrorKind::Cancelled => DurableTerminalOutcome::Cancelled(failure),
                AgentErrorKind::OutcomeUnknown => DurableTerminalOutcome::RecoveryRequired(failure),
                _ => DurableTerminalOutcome::Failed(failure),
            };
            (outcome, None, tail, provider_state)
        }
        _ => return Err(refusal()),
    };
    let usage = terminal_turn_usage(ledger, turn_id)?;
    let command_id = CommandId::new(command.command_id())
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    let operation = OperationId(root.operation_id());
    let evidence = Box::new(PendingTerminalResultRecord {
        remedy: match &recorded.decision {
            RoundDecision::FailTurn(shape) => shape.remedy,
            _ => None,
        },
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: command_id.as_str().to_owned(),
        turn_id,
        operation_id: operation,
        outcome,
        usage,
    });
    Ok(LocalTerminalRecoveryFold {
        synthesized: Some((operation, evidence)),
        command_id,
        turn_id,
        operations,
        output: response.map_or_default(|response| response.output().to_vec()),
        withhold_prompt: tail.0,
        tail: tail.1,
        provider_state,
    })
}

/// The exact usage sum over T's provider outcome records (spec 01 §5.5):
/// each round attempt counts once with its recorded usage, completed and
/// failed alike; a round record without an outcome counts with usage `None`.
/// A compaction's own provider attempt is not a round and is not counted,
/// as the live counters do not count it. Local tool attempts count each
/// effect, cell evaluation or continuation with a `Dispatched` transition, plus the
/// authenticated root-bound count of retired attempts.
pub(super) fn terminal_turn_usage(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> Result<TurnUsage, AgentError> {
    let overflow = || {
        AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "recovered turn usage overflows its counters",
        )
    };
    let dispatched = |record: &LedgerOperation| !record.dispatches().is_empty();
    let mut usage = TurnUsage::default();
    usage
        .record_retired_local_tool_attempts(ledger.retired_attempts(turn_id))
        .map_err(|_| overflow())?;
    for record in ledger
        .operations()
        .iter()
        .filter(|record| record.turn() == Some(turn_id))
    {
        match record.kind() {
            DurableOperationKind::Provider {
                root: ModelOperationRoot::Turn(_),
                ..
            } => {
                // Unclaimed relay evidence is never an outcome, so only a
                // round without one can be the unclaimed closure.
                let outcome = provider_outcome(record);
                if outcome.is_none() && (!dispatched(record) || record.relay_unclaimed()) {
                    continue;
                }
                let reported = outcome.and_then(|outcome| outcome.usage);
                usage
                    .record_model_operation(reported)
                    .map_err(|_| overflow())?;
            }
            DurableOperationKind::Effect { .. } if dispatched(record) => {
                usage.record_local_tool_attempt().map_err(|_| overflow())?;
            }
            _ => {}
        }
    }
    Ok(usage)
}
