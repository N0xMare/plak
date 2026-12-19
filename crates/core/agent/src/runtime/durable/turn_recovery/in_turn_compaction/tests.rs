use super::super::*;
use crate::runtime::durable::tests::SessionUpdateFixtureMode;
use crate::runtime::durable::tests::landed_round_abandonment::completed_tool_round_cut;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn compaction_cut(
    source: &DriverState,
    completed: bool,
) -> TestResult<(DriverState, u64, ReconstructiveComponent)> {
    let mut records = source
        .ledger()
        .operations()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let workflow_id = plakous_model::SessionWorkflowRootId::new([0xa2; 32])?;
    let next = records
        .iter()
        .map(DurableOperationRecord::operation_id)
        .max()
        .ok_or("records")?
        + 1;
    let evidence = runtime_component(
        RuntimeComponentKind::Operation,
        b"completed summary".to_vec(),
    )?;
    for (operation, kind) in [
        (next, DurableOperationKind::Compaction { workflow_id }),
        (
            next + 1,
            DurableOperationKind::Provider {
                root: ModelOperationRoot::SessionWorkflow(workflow_id),
                attempt_id: plakous_model::AttemptId::try_from(uuid::Uuid::from_u128(0xA2_02))?,
            },
        ),
    ] {
        records.push(DurableOperationRecord::new(
            operation,
            kind,
            evidence.clone(),
            [
                Some(DurableOperationState::Prepared),
                Some(DurableOperationState::Dispatched),
                completed.then(|| DurableOperationState::Completed(evidence.clone())),
            ]
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(index, state)| {
                Ok(DurableOperationTransition::new(
                    CheckpointId::try_from(uuid::Uuid::from_u128(0xA2_10 + index as u128))?,
                    state,
                ))
            })
            .collect::<Result<Vec<_>, Box<dyn std::error::Error>>>()?,
        )?);
    }
    let cut = review_tests::checkpoint_with_review_state(
        source,
        records,
        source.canonical().history().clone(),
        true,
    )?;
    Ok((cut, next, evidence))
}

#[tokio::test]
async fn completed_in_turn_compaction_abandons_without_applying_or_replaying() -> TestResult {
    // Hand-built records carry bytes no writer emits.
    let _hand_built = crate::runtime::operation_record::o2::admit_hand_built_records();
    let source =
        completed_tool_round_cut(SessionUpdateFixtureMode::JoinedForeground, false, false).await?;
    let (cut, next, evidence) = compaction_cut(&source, true)?;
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
    for operation in [next, next + 1] {
        assert!(closed.ledger.operations().into_iter().any(|record| record.operation_id() == operation
            && matches!(record.state(), DurableOperationState::Finalized(actual) if actual == &evidence)));
    }
    assert_eq!(
        closed.history.segments().len(),
        cut.canonical().history().segments().len() + 1
    );
    Ok(())
}
