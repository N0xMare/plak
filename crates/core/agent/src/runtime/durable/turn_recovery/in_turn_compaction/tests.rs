use super::super::*;
use crate::runtime::durable::tests::SessionUpdateFixtureMode;
use crate::runtime::durable::tests::landed_round_abandonment::completed_tool_round_cut;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn compaction_cut(source: &DriverState, completed: bool) -> TestResult<(DriverState, u64)> {
    use crate::runtime::operation_record::typed::{
        AttemptEvidence, AttemptPhase, AttemptRequest, CompactionRequest, Operation, Phase,
        Request, WorkflowPhase,
    };
    let mut records = source
        .ledger()
        .operations()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let workflow_id = plakous_model::SessionWorkflowRootId::new([0xa2; 32])?;
    let next = records
        .iter()
        .map(LedgerOperation::operation_id)
        .max()
        .ok_or("records")?
        + 1;
    let root = ModelOperationRoot::SessionWorkflow(workflow_id);
    let attempt = plakous_model::AttemptId::try_from(uuid::Uuid::from_u128(0xA2_02))?;
    let projection = crate::runtime::ledger_fixtures::round_projection(root, attempt)?;
    let summary = plakous_model::ModelResponse::new(
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(0xA2_03))?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new(
                "completed summary",
                None,
            )?)],
            Provenance::ModelOutput,
        )?],
        plakous_model::FinishDetails::new(plakous_model::FinishReason::Stop, None),
        None,
        None,
        projection.plan(),
    );
    let mut workflow = vec![Phase::Workflow(WorkflowPhase::Prepared), Phase::Dispatched];
    let mut provider = vec![Phase::Attempt(AttemptPhase::Prepared), Phase::Dispatched];
    if completed {
        workflow.push(Phase::Workflow(WorkflowPhase::Settled {
            not_dispatched: false,
            failure: None,
        }));
        provider.push(Phase::Attempt(AttemptPhase::Settled {
            not_dispatched: false,
            evidence: AttemptEvidence::Summary(Box::new(summary)),
        }));
    }
    records.push(LedgerOperation::new(Operation::new(
        next,
        &DurableOperationKind::Compaction { workflow_id },
        Request::Workflow(CompactionRequest::Placeholders(Box::new(
            crate::runtime::ledger_fixtures::placeholder_request(workflow_id)?,
        ))),
        workflow,
    )?));
    records.push(LedgerOperation::new(Operation::new(
        next + 1,
        &DurableOperationKind::Provider {
            root,
            attempt_id: attempt,
        },
        Request::Attempt(AttemptRequest::Projection(Box::new(projection))),
        provider,
    )?));
    let cut = review_tests::checkpoint_with_review_state(
        source,
        records,
        source.canonical().history().clone(),
        true,
    )?;
    Ok((cut, next))
}

#[tokio::test]
async fn completed_in_turn_compaction_abandons_without_applying_or_replaying() -> TestResult {
    let source =
        completed_tool_round_cut(SessionUpdateFixtureMode::JoinedForeground, false, false).await?;
    let (cut, next) = compaction_cut(&source, true)?;
    let fold = abandoned_turn_recovery_fold(&cut)?;
    assert_eq!(
        abandoned_turn_claim(&fold),
        AbandonedTurnClaim::CompactionNotApplied
    );
    let closed = abandonment_closure_state(
        &cut,
        fold,
        AbandonedTurnClaim::CompactionNotApplied,
        source.id(),
    )?;
    let note = serde_json::to_string(closed.history.segments().iter().last().ok_or("note")?)?;
    assert!(
        note.contains("Earlier completed rounds of this turn remain in this history"),
        "{note}"
    );
    assert!(!note.contains("No response from this turn"), "{note}");
    let [ContentBlock::Text(text)] = closed
        .history
        .segments()
        .iter()
        .last()
        .ok_or("note")?
        .items()[0]
        .blocks()
    else {
        return Err("note text".into());
    };
    assert_eq!(
        text.text(),
        "this turn was abandoned after the process was lost while the conversation was being compacted. Compaction was not applied and may have been billed. Earlier completed rounds of this turn remain in this history; the history before this point is unchanged."
    );
    // Each is closed keeping what it recorded.
    for operation in [next, next + 1] {
        let recorded = cut.ledger().operation(operation).ok_or("recorded")?;
        let closed = closed.ledger.operation(operation).ok_or("closed")?;
        assert!(closed.is_folded() && closed.extends(recorded));
    }
    assert_eq!(
        closed.history.segments().len(),
        cut.canonical().history().segments().len() + 1
    );
    Ok(())
}
