//! Live driver paths that must settle without recovery.
use super::*;

#[tokio::test]
async fn top_level_no_effect_executor_error_completes_with_durable_completed_effect() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            94_001,
            false,
        )
        .with_scripted_tool_calls([(0, "probe", "{}".to_owned())]),
    );
    let registry = mutating_tool_registry_with_results([Err(ToolRuntimeError::new(
        ToolRuntimeErrorKind::InvalidArguments,
        "size is not available on this route; omit it",
    ))])?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:top-level-no-effect",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let command_id = CommandId::new("root:top-level-no-effect")?;
    let result = agent
        .start(command_id.clone(), "call the tool and continue")
        .await?
        .into_turn()
        .ok_or("not admitted")?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert!(result.recovery_operation().is_none());
    assert_exact_terminal_result(&result, &command_id)?;
    assert!(result.conversation().items().iter().flat_map(ConversationItem::blocks).any(|block| {
        matches!(block, ContentBlock::ToolResult(result) if result.kind() == ToolResultKind::Failure
            && result.parts().iter().any(|part| matches!(part, ToolResultPart::Text(text) if text.text().contains("size is not available"))))
    }));
    assert!(
        lock_mutex(&store.accepted_commits)
            .iter()
            .any(|(checkpoint, _)| {
                checkpoint.ledger().operations().iter().any(|record| {
                    matches!(record.kind(), DurableOperationKind::Effect { .. })
                        && matches!(record.state(), DurableOperationState::Completed(_))
                })
            })
    );
    agent.shutdown().await?;
    Ok(())
}

/// A definite settlement-admission refusal of an operator receipt leaves the
/// decision answerable: the retry is accepted and the effect runs, instead of
/// the retry being refused as stale and the turn waiting out its expiry.
#[tokio::test]
async fn live_decision_is_answerable_after_an_acceptance_write_fails() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            97_260,
            false,
        )
        .with_tool_first(),
    );
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:retried-approval",
            durable_decision_builder(workspace, model, one_mutating_tool_registry()?)?,
        )
        .await?;
    let mut turn = agent.prompt("approve after a failed write").await?;
    let mut events = turn.take_events()?;
    let decision = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let event = events.recv().await?;
            if let AgentEventKind::EffectDecisionRequired { decision, .. } = event.kind() {
                break Ok::<_, Box<dyn std::error::Error>>(decision.clone());
            }
        }
    })
    .await??;
    *lock_mutex(&store.reject_next_commit) = Some(SessionStoreError::admission_capacity(
        StoreCapacityBound::Objects,
        101,
        100,
        StoreAdmission::Settlement,
    ));
    let first = turn
        .control()
        .allow_effect(
            decision.clone(),
            EffectDecisionAuditId::new("test:retried-approval:1")?,
        )
        .await;
    assert_eq!(first.unwrap_err().kind(), ControlErrorKind::StoragePressure);
    let refused = lock_mutex(&store.rejected_checkpoint).ok_or("expected rejected checkpoint")?;
    let prior = agent.checkpoint().id();
    let retry = turn
        .control()
        .allow_effect(
            decision,
            EffectDecisionAuditId::new("test:retried-approval:2")?,
        )
        .await?;
    assert_eq!(retry, EffectDecisionStatus::Allowed);
    assert!(
        lock_mutex(&store.feed_records)
            .iter()
            .any(|record| matches!(
                record.header().change, crate::feed::FeedChange::Advanced {parent, checkpoint, ..}
                    if parent == prior && checkpoint == refused
            ))
    );
    // A liveness bound only: generous, so load never trips it.
    let result = tokio::time::timeout(Duration::from_secs(30), turn.result()).await??;
    agent.shutdown().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}\n{}",
        result.outcome(),
        describe_ledger(&result)
    );
    Ok(())
}

/// Recurring oversized output re-arms pressure after each committed fold, so
/// without a per-turn cap a turn could pay one summary per tool group up to its
/// round limit. Past the cap only the free placeholder rung acts.
#[tokio::test]
async fn recurring_oversized_output_caps_committed_paid_folds_per_turn() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let mut bodies = vec![20_000];
    bodies.extend([60_000; 20]);
    bodies.push(2_000);
    let (builder, model) = placeholder_fixture(
        workspace,
        338_000,
        40_000,
        &bodies,
        &(0..bodies.len()).collect::<Vec<_>>(),
        true,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    model.script_tool_rounds_around_compactions();
    let agent = builder.build()?;
    let result = agent
        .prompt("keep reading large files")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.tool_calls(), bodies.len());
    assert_eq!(
        model.paid_compaction_calls.load(Ordering::Acquire),
        3,
        "rounds={:?}",
        *lock_mutex(&model.paid_compaction_rounds)
    );
    agent.shutdown().await?;
    Ok(())
}
