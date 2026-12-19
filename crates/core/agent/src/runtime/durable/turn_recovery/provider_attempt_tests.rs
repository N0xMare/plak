use super::super::super::tests::landed_round_abandonment::{ExtraCall, cut_text_turn};
use super::*;
use crate::runtime::terminal::decode_terminal_result_record;
use plakous_model::{AttemptId, ModelError, ModelErrorKind, ModelResponse, Usage};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn records(source: &DriverState) -> Vec<DurableOperationRecord> {
    source.ledger().operations().into_iter().cloned().collect()
}

#[tokio::test]
async fn recovery_terminal_counts_failed_and_retried_attempts_once() -> TestResult {
    let cut = cut_text_turn(ExtraCall::None).await?;
    let original = records(&cut);
    let provider = original
        .iter()
        .find(|record| matches!(record.kind(), DurableOperationKind::Provider { .. }))
        .ok_or("provider")?;
    let turn_id = provider.turn().ok_or("turn")?;
    let DurableOperationState::Completed(evidence) = provider.state() else {
        return Err("completed".into());
    };
    let (tag, response) =
        crate::runtime::operation_record::test_support::recorded_response_parts(evidence)?;
    let reported = Usage::new(17, 5, 0, 0, 0);
    let response = ModelResponse::new(
        response.output().to_vec(),
        response.finish().clone(),
        Some(reported),
        response.response_id().map(str::to_owned),
        response.plan_digest(),
    );
    let response_evidence = runtime_component(
        RuntimeComponentKind::Operation,
        crate::runtime::operation_record::test_support::recorded_response_bytes(tag, response)?,
    )?;
    // The earlier attempt hit the output limit and the driver decided its
    // retry; the retry is the newest round and landed the answer.
    {
        for control_transition_count in 0..=4 {
            let failure = crate::runtime::operation_record::test_support::outcome_component(Err(
                &AgentError::from_model(ModelError::new(
                    ModelErrorKind::OutputLimit,
                    "earlier attempt failed",
                )),
            ))?;
            let failure = runtime_component(
                RuntimeComponentKind::Operation,
                crate::runtime::operation_record::test_support::recorded_decision_bytes(
                    &failure,
                    RoundDecision::RetryOutputLimit,
                )?,
            )?;
            let failed = DurableOperationRecord::new(
                provider.operation_id(),
                DurableOperationKind::Provider {
                    root: ModelOperationRoot::Turn(turn_id),
                    attempt_id: AttemptId::try_from(uuid::Uuid::from_u128(0xE8C_971))?,
                },
                provider.request().clone(),
                vec![
                    DurableOperationTransition::new(
                        CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_972))?,
                        DurableOperationState::Prepared,
                    ),
                    DurableOperationTransition::new(
                        CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_973))?,
                        DurableOperationState::Dispatched,
                    ),
                    DurableOperationTransition::new(
                        CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_974))?,
                        DurableOperationState::Completed(failure.clone()),
                    ),
                    DurableOperationTransition::new(
                        CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_975))?,
                        DurableOperationState::Finalized(failure),
                    ),
                ],
            )?;
            let mut transitions = provider.transitions().to_vec();
            let last = transitions.last_mut().ok_or("last")?;
            *last = DurableOperationTransition::new(
                last.checkpoint_id(),
                DurableOperationState::Completed(response_evidence.clone()),
            );
            let newest = DurableOperationRecord::new(
                provider.operation_id() + 1,
                provider.kind().clone(),
                provider.request().clone(),
                transitions,
            )?;
            let mut changed = original
                .iter()
                .filter(|record| record.operation_id() != provider.operation_id())
                .cloned()
                .collect::<Vec<_>>();
            changed.extend([failed, newest]);
            let changed = checkpoint_with_review_state(
                &cut,
                changed,
                cut.canonical().history().clone(),
                false,
            )?;
            let changed = if control_transition_count == 0 {
                changed
            } else {
                controls::tests::with_control(
                    &changed,
                    crate::runtime::DurableActorCommandEffect::SteerQueued { position: 1 },
                    control_transition_count,
                )?
            };
            let fold = local_terminal_recovery_fold(&changed)?;
            let (_, evidence) = fold.synthesized.as_ref().ok_or("terminal")?;
            let terminal = decode_pending_terminal_record(evidence.bytes()).ok_or("decode")?;
            assert!(matches!(
                terminal.outcome,
                DurableTerminalOutcome::Completed(_)
            ));
            assert_eq!(terminal.usage.model_operations(), 2);
            assert_eq!(terminal.usage.model_operations_reporting_usage(), 1);
            assert_eq!(terminal.usage.model().input_tokens(), 17);
            assert_eq!(terminal.usage.model().output_tokens(), 5);
            let closed = terminal_closure_state(
                &changed,
                fold,
                CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_976))?,
            )?;
            let root = closed
                .ledger
                .operations()
                .into_iter()
                .find(|record| matches!(record.kind(), DurableOperationKind::Command { .. }))
                .ok_or("closed root")?;
            let DurableOperationState::Finalized(evidence) = root.state() else {
                return Err("root not finalized".into());
            };
            let finalized =
                decode_terminal_result_record(evidence.bytes()).ok_or("closed terminal")?;
            assert_eq!(finalized.usage, terminal.usage);
        }
    }
    Ok(())
}

/// N3: once the abandonment closure folds a round whose provider had
/// reported an outcome it could not confirm, that round counts with no
/// usage. Billing it from the earlier `OutcomeUnknown` report would count a
/// round today's closed record does not.
#[tokio::test]
async fn an_abandoned_round_bills_no_usage_from_its_earlier_unknown_report() -> TestResult {
    let cut = cut_text_turn(ExtraCall::None).await?;
    let original = records(&cut);
    let provider = original
        .iter()
        .find(|record| matches!(record.kind(), DurableOperationKind::Provider { .. }))
        .ok_or("provider")?;
    let turn_id = provider.turn().ok_or("turn")?;
    let DurableOperationState::Completed(evidence) = provider.state() else {
        return Err("completed".into());
    };
    let (outcome, response) =
        crate::runtime::operation_record::test_support::recorded_response_parts(evidence)?;
    let reported = Usage::new(17, 5, 0, 0, 0);
    let response = ModelResponse::new(
        response.output().to_vec(),
        response.finish().clone(),
        Some(reported),
        response.response_id().map(str::to_owned),
        response.plan_digest(),
    );
    let report = runtime_component(
        RuntimeComponentKind::Operation,
        crate::runtime::operation_record::test_support::recorded_response_bytes(outcome, response)?,
    )?;
    let mut transitions = provider.transitions().to_vec();
    let last = transitions.last_mut().ok_or("last")?;
    *last = DurableOperationTransition::new(
        last.checkpoint_id(),
        DurableOperationState::OutcomeUnknown(report),
    );
    let unknown = DurableOperationRecord::new(
        provider.operation_id(),
        provider.kind().clone(),
        provider.request().clone(),
        transitions,
    )?;
    let changed = original
        .iter()
        .map(|record| {
            if record.operation_id() == provider.operation_id() {
                unknown.clone()
            } else {
                record.clone()
            }
        })
        .collect();
    let changed =
        checkpoint_with_review_state(&cut, changed, cut.canonical().history().clone(), false)?;
    // Control: before the closure the report is the round's outcome, so the
    // fixture really carries usage.
    let before = terminal_turn_usage(changed.ledger(), turn_id)?;
    assert_eq!(before.model_operations(), 1);
    assert_eq!(before.model_operations_reporting_usage(), 1);
    assert_eq!(before.model().input_tokens(), 17);

    let closed = close_as_unobserved(
        changed.ledger(),
        OperationId(provider.operation_id()),
        &abandoned_operation_evidence()?,
        CheckpointId::try_from(uuid::Uuid::from_u128(0xE8C_981))?,
    )?;
    let round = closed
        .operation(provider.operation_id())
        .ok_or("closed round")?;
    assert!(matches!(
        round.transitions()[round.transitions().len() - 2].state(),
        DurableOperationState::OutcomeUnknown(_)
    ));
    assert!(round.is_folded());
    let usage = terminal_turn_usage(&closed, turn_id)?;
    assert_eq!(usage.model_operations(), 1);
    assert_eq!(usage.model_operations_reporting_usage(), 0);
    assert_eq!(usage.model().input_tokens(), 0);
    assert_eq!(usage.model().output_tokens(), 0);
    Ok(())
}
