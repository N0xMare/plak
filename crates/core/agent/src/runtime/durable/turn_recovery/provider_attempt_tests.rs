use super::super::super::tests::landed_round_abandonment::{ExtraCall, cut_text_turn};
use super::*;
use crate::runtime::operation_record::ProviderOutcome;
use crate::runtime::operation_record::test_support::{outcome_record, with_response};
use crate::runtime::operation_record::typed::{
    AttemptEvidence, AttemptFold, AttemptOp, AttemptPhase, AttemptRequest, AttemptUnobserved,
    CommandOp, PhaseKind, Request,
};
use plakous_model::{AttemptId, ModelError, ModelErrorKind, ModelResponse, Usage};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn records(source: &DriverState) -> Vec<LedgerOperation> {
    source.ledger().operations().into_iter().cloned().collect()
}

/// The round's recorded outcome, its response now reporting usage.
fn reported_outcome(provider: &LedgerOperation) -> TestResult<ProviderOutcome> {
    let outcome = provider
        .operation()
        .as_attempt()
        .and_then(AttemptOp::outcome)
        .ok_or("completed")?
        .clone();
    let response = outcome.response().ok_or("response")?;
    let reported = Usage::new(17, 5, 0, 0, 0);
    let response = ModelResponse::new(
        response.output().to_vec(),
        response.finish().clone(),
        Some(reported),
        response.response_id().map(str::to_owned),
        response.plan_digest(),
    );
    Ok(with_response(outcome, response))
}

/// `provider` as operation `op` whose newest phase is `phase` instead.
fn with_newest_phase(
    provider: &LedgerOperation,
    op: u64,
    phase: AttemptPhase,
) -> TestResult<LedgerOperation> {
    let Operation::Attempt(mut attempt) = provider.operation().clone() else {
        return Err("attempt".into());
    };
    attempt.op = op;
    *attempt.phases.last_mut().ok_or("last")? = phase;
    let operation = Operation::Attempt(attempt);
    operation.check()?;
    Ok(LedgerOperation::new(operation))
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
    let response_outcome = reported_outcome(provider)?;
    // The earlier attempt hit the output limit and the driver decided its
    // retry; the retry is the newest round and landed the answer.
    {
        for control_transition_count in 0..=4 {
            let mut failure = outcome_record(Err(&AgentError::from_model(ModelError::new(
                ModelErrorKind::OutputLimit,
                "earlier attempt failed",
            ))))?;
            failure.decision = RoundDecision::RetryOutputLimit;
            let root = ModelOperationRoot::Turn(turn_id);
            let attempt = AttemptId::try_from(uuid::Uuid::from_u128(0xE8C_971))?;
            let failed = LedgerOperation::new(Operation::new(
                provider.operation_id(),
                &DurableOperationKind::Provider {
                    root,
                    attempt_id: attempt,
                },
                Request::Attempt(AttemptRequest::Projection(Box::new(
                    crate::runtime::ledger_fixtures::round_projection(root, attempt)?,
                ))),
                vec![
                    Phase::Attempt(AttemptPhase::Prepared),
                    Phase::Dispatched,
                    Phase::Attempt(AttemptPhase::Settled {
                        not_dispatched: false,
                        evidence: AttemptEvidence::Round(Box::new(failure)),
                    }),
                    Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept)),
                ],
            )?);
            let newest = with_newest_phase(
                provider,
                provider.operation_id() + 1,
                AttemptPhase::Settled {
                    not_dispatched: false,
                    evidence: AttemptEvidence::Round(Box::new(response_outcome.clone())),
                },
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
            let (_, terminal) = fold.synthesized.clone().ok_or("terminal")?;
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
            let (true, Some(CommandReport::Terminal(finalized))) = (
                root.is_folded(),
                root.operation().as_command().and_then(CommandOp::report),
            ) else {
                return Err("root not finalized".into());
            };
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
    let unknown = with_newest_phase(
        provider,
        provider.operation_id(),
        AttemptPhase::Unresolved(AttemptUnobserved::Reported(AttemptEvidence::Round(
            Box::new(reported_outcome(provider)?),
        ))),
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
        false,
    )?;
    let round = closed
        .operation(provider.operation_id())
        .ok_or("closed round")?;
    let phases = round.phase_kinds();
    assert_eq!(phases[phases.len() - 2], PhaseKind::Unresolved);
    assert!(round.is_folded());
    let usage = terminal_turn_usage(&closed, turn_id)?;
    assert_eq!(usage.model_operations(), 1);
    assert_eq!(usage.model_operations_reporting_usage(), 0);
    assert_eq!(usage.model().input_tokens(), 0);
    assert_eq!(usage.model().output_tokens(), 0);
    Ok(())
}
