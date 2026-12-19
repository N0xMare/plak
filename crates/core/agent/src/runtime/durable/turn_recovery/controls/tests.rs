use super::super::*;
use super::has_unapplied_steering;
use crate::TurnCommand;
use crate::runtime::DurableActorCommandEffect;
use crate::runtime::durable::tests::landed_round_abandonment::{
    completed_text_round_cut, root_without_provider_cut,
};
use crate::runtime::operation_record::typed::{
    AttemptEvidence, AttemptFold, AttemptOp, AttemptPhase, CommandOp, NotApplied, Request,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(in crate::runtime::durable::turn_recovery) fn with_control(
    source: &DriverState,
    effect: DurableActorCommandEffect,
    transition_count: usize,
) -> TestResult<DriverState> {
    let turn_id = last_root_turn(source.ledger())?;
    let command = TurnCommand::Steer {
        command_id: CommandId::new("controls:steer")?,
        turn_id,
        input: "queued steering".into(),
    };
    let report = applied_report(&effect);
    let mut commands = source
        .ledger()
        .commands()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    commands.push(crate::runtime::control::command_receipt(
        &command,
        commands.len() as u64 + 1,
        Some(turn_id),
        effect,
        None,
    )?);
    let mut records = source
        .ledger()
        .operations()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let next = records
        .iter()
        .map(LedgerOperation::operation_id)
        .max()
        .ok_or("records")?
        + 1;
    let steer = commands.pop().ok_or("steer")?.with_op(next)?;
    commands.push(steer);
    let mut phases = vec![
        Phase::Command(CommandPhase::Prepared),
        Phase::Dispatched,
        Phase::Command(CommandPhase::Settled {
            not_dispatched: false,
            report: report.clone(),
        }),
        Phase::Command(CommandPhase::Closed(report)),
    ];
    phases.truncate(transition_count);
    records.push(LedgerOperation::new(Operation::new(
        next,
        &DurableOperationKind::Command {
            turn_id: Some(turn_id),
        },
        Request::Command,
        phases,
    )?));
    review_tests::checkpoint_with_review_commands(
        source,
        commands,
        records,
        source.canonical().history().clone(),
        false,
    )
}

/// What a control reports once the live driver applied it.
fn applied_report(effect: &DurableActorCommandEffect) -> CommandReport {
    match effect {
        DurableActorCommandEffect::SteerQueued { .. } => CommandReport::SteeringApplied,
        effect => CommandReport::Control(effect.clone()),
    }
}

/// The report a command operation closed with.
fn closed_report(record: &LedgerOperation) -> Option<&CommandReport> {
    record
        .is_folded()
        .then(|| record.operation().as_command().and_then(CommandOp::report))
        .flatten()
}

#[tokio::test]
async fn recovery_controls_do_not_block_root_only_abandonment() -> TestResult {
    for prepared in [false, true] {
        for effect in [
            DurableActorCommandEffect::SteerQueued { position: 1 },
            DurableActorCommandEffect::CancelRequested,
            DurableActorCommandEffect::CancelAlreadyRequested,
            DurableActorCommandEffect::CancelAlreadyTerminal,
            DurableActorCommandEffect::EffectDecisionAllowed,
            DurableActorCommandEffect::EffectDecisionDenied,
        ] {
            for transition_count in 1..=4 {
                let cut = with_control(
                    &root_without_provider_cut(prepared).await?,
                    effect.clone(),
                    transition_count,
                )?;
                let fold = abandoned_turn_recovery_fold(&cut)?;
                assert_eq!(
                    abandoned_turn_claim(&fold),
                    AbandonedTurnClaim::NothingStarted
                );
                let closed = abandonment_closure_state(
                    &cut,
                    fold,
                    AbandonedTurnClaim::NothingStarted,
                    cut.id(),
                )?;
                if transition_count == 3 {
                    let prior = cut
                        .ledger()
                        .operations()
                        .into_iter()
                        .max_by_key(|record| record.operation_id())
                        .ok_or("control")?;
                    assert!(prior.completed(), "completed control");
                    let control = closed
                        .ledger
                        .operation(prior.operation_id())
                        .ok_or("closed control")?;
                    let expected =
                        if matches!(effect, DurableActorCommandEffect::SteerQueued { .. }) {
                            CommandReport::NotApplied(NotApplied::SteerUnapplied)
                        } else {
                            applied_report(&effect)
                        };
                    assert_eq!(
                        closed_report(control).map(serde_json::to_vec).transpose()?,
                        Some(serde_json::to_vec(&expected)?)
                    );
                }
                assert!(matches!(
                    working_lifecycle(last_root_turn(&closed.ledger)?, &closed.ledger)?,
                    RuntimeLifecycle::Quiescent
                ));
                let note =
                    serde_json::to_string(closed.history.segments().iter().last().ok_or("note")?)?;
                assert!(
                    note.contains("before any model request or tool started"),
                    "{note}"
                );
                assert_eq!(
                    note.matches("Queued steering was not applied and is not retried")
                        .count(),
                    usize::from(
                        matches!(effect, DurableActorCommandEffect::SteerQueued { .. })
                            && transition_count <= 3
                    ),
                    "{note}"
                );
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn recovery_completed_newest_provider_settles_queued_steer_unapplied() -> TestResult {
    for transition_count in 1..=4 {
        let cut = with_control(
            &completed_text_round_cut().await?,
            DurableActorCommandEffect::SteerQueued { position: 1 },
            transition_count,
        )?;
        let fold = local_terminal_recovery_fold(&cut)?;
        let closed = terminal_closure_state(&cut, fold, cut.id())?;
        assert!(matches!(
            working_lifecycle(last_root_turn(&closed.ledger)?, &closed.ledger)?,
            RuntimeLifecycle::Quiescent
        ));
        let steer = closed
            .ledger
            .operations()
            .into_iter()
            .max_by_key(|record| record.operation_id())
            .ok_or("steer")?;
        assert!(matches!(
            (transition_count >= 4, closed_report(steer)),
            (true, Some(CommandReport::SteeringApplied))
                | (
                    false,
                    Some(CommandReport::NotApplied(NotApplied::SteerUnapplied))
                )
        ));
        let terminals = closed
            .ledger
            .operations()
            .into_iter()
            .filter_map(|record| match closed_report(record) {
                Some(CommandReport::Terminal(terminal)) => Some(terminal),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(terminals.len(), 1);
        assert!(matches!(
            terminals[0].outcome,
            DurableTerminalOutcome::Completed(_)
        ));
        assert_eq!(
            has_unapplied_steering(&closed.ledger, last_root_turn(&closed.ledger)?),
            transition_count <= 3
        );
        let checkpoint = review_tests::checkpoint_with_review_commands(
            &cut,
            closed.ledger.commands().into_iter().cloned().collect(),
            closed.ledger.operations().into_iter().cloned().collect(),
            closed.history,
            false,
        )?;
        let result = crate::runtime::terminal::checkpoint_root_terminal_result(
            &Arc::new(checkpoint),
            &closed.command_id,
        )?
        .ok_or("terminal result")?;
        assert_eq!(result.has_unapplied_steering(), transition_count <= 3);
    }
    Ok(())
}

#[tokio::test]
async fn recovery_finalized_model_round_with_steer_abandons_at_round_boundary() -> TestResult {
    for transition_count in 1..=4 {
        let source = completed_text_round_cut().await?;
        let response = source
            .ledger()
            .operations()
            .into_iter()
            .find_map(|record| {
                record
                    .operation()
                    .as_attempt()
                    .filter(|_| record.completed())
                    .and_then(AttemptOp::outcome)
                    .and_then(|outcome| outcome.response().cloned())
            })
            .ok_or("response")?;
        let history = source
            .canonical()
            .history()
            .clone()
            .append(HistorySegment::new(
                history_segment_kind(response.output()),
                response.output().to_vec(),
            )?)?;
        let records = source
            .ledger()
            .operations()
            .into_iter()
            .map(|record| {
                let Operation::Attempt(mut attempt) = record.operation().clone() else {
                    return Ok(record.clone());
                };
                let Some(AttemptPhase::Settled {
                    evidence: AttemptEvidence::Round(outcome),
                    ..
                }) = attempt.phases.last_mut()
                else {
                    return Err("completed provider".into());
                };
                // The live driver promotes an assistant continuation
                // under a `Continue` decision.
                outcome.decision = RoundDecision::Continue;
                attempt.phases.push(AttemptPhase::Folded(AttemptFold::Kept));
                let operation = Operation::Attempt(attempt);
                operation.check()?;
                Ok(LedgerOperation::new(operation))
            })
            .collect::<TestResult<Vec<_>>>()?;
        let source = review_tests::checkpoint_with_review_state(&source, records, history, false)?;
        let cut = with_control(
            &source,
            DurableActorCommandEffect::SteerQueued { position: 1 },
            transition_count,
        )?;
        let fold = abandoned_turn_recovery_fold(&cut)?;
        assert!(fold.tool_round_completed);
        assert_eq!(
            abandoned_turn_claim(&fold),
            AbandonedTurnClaim::ToolRoundCompleted
        );
        let closed = abandonment_closure_state(
            &cut,
            fold,
            AbandonedTurnClaim::ToolRoundCompleted,
            cut.id(),
        )?;
        let note = serde_json::to_string(closed.history.segments().iter().last().ok_or("note")?)?;
        assert!(note.contains("model round completed"), "{note}");
        assert!(!note.contains("tool results"), "{note}");
        if transition_count <= 3 {
            assert!(
                note.contains("Queued steering was not applied and is not retried"),
                "{note}"
            );
            assert!(has_unapplied_steering(
                &closed.ledger,
                last_root_turn(&closed.ledger)?
            ));
            assert_eq!(
                note.matches("Queued steering was not applied and is not retried")
                    .count(),
                1
            );
        } else {
            assert!(!note.contains("Queued steering was not applied"));
        }
    }
    Ok(())
}
