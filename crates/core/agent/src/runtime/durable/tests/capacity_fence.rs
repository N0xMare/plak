use super::*;

#[tokio::test]
async fn abandon_and_release_stops_admission_without_a_receipt_or_flush() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store.clone(),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let agent = sessions
        .create(
            "create:abandon",
            durable_test_builder(
                workspace,
                ToolRegistryBuilder::default().freeze(),
                "test.route",
                b"alpha",
                false,
            )?,
        )
        .await?;
    let head = agent.checkpoint().id();
    let commits = store.commit_calls.load(Ordering::Acquire);
    let flushes = store.flushes.load(Ordering::Acquire);
    agent.begin_abandon();
    assert!(
        lock_mutex(&store.state).active_lease.is_some(),
        "handoff save retains the lease"
    );
    agent.abandon_and_release().await?;
    assert!(lock_mutex(&store.state).active_lease.is_none());
    assert!(
        agent
            .start(CommandId::new("abandoned:start")?, "must not dispatch")
            .await
            .is_err()
    );
    // A liveness bound only: generous, so load never trips it.
    let _ = tokio::time::timeout(Duration::from_secs(30), agent.shutdown()).await?;
    assert_eq!(agent.checkpoint().id(), head);
    assert_eq!(store.commit_calls.load(Ordering::Acquire), commits);
    assert_eq!(store.flushes.load(Ordering::Acquire), flushes);
    Ok(())
}

#[tokio::test]
async fn oversized_single_result_is_canonically_clipped_with_ample_token_headroom() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = placeholder_fixture(
        workspace,
        92_000,
        1_000_000,
        &[500_000],
        &[0],
        false,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    let agent = builder
        .build()
        .map_err(|error| error.message().to_owned())?;
    let result = agent
        .prompt("read one oversized observation")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    let checkpoint = agent.checkpoint();
    let text = checkpoint
        .manifest()
        .canonical()
        .projection()
        .items()
        .iter()
        .flat_map(ConversationItem::blocks)
        .find_map(|block| match block {
            ContentBlock::ToolResult(result) => result.parts().iter().find_map(|part| match part {
                ToolResultPart::Text(text) => Some(text.text().to_owned()),
                _ => None,
            }),
            _ => None,
        })
        .ok_or("missing committed tool result")?;
    assert!(text.len() <= crate::runtime::observation::budget::CANONICAL_RESULT_BYTES);
    assert!(
        text.contains("omitted"),
        "the omitted-bytes marker must remain model-visible"
    );
    assert_eq!(
        model.calls.load(Ordering::Acquire),
        2,
        "canonical clipping must not force a paid fold"
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn anchored_headroom_clips_between_one_and_four_times_before_next_admission() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = placeholder_fixture(
        workspace,
        93_000,
        60_000,
        &[40_000],
        &[0],
        false,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    model.item_context.store(true, Ordering::Release);
    model
        .item_provider_input_tokens
        .store(30_000, Ordering::Release);
    let agent = builder.with_scheduled_compaction_enabled(false).build()?;
    let result = agent
        .prompt("read between H and 4H bytes")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    let checkpoint = agent.checkpoint();
    let text = checkpoint
        .manifest()
        .canonical()
        .history()
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .find_map(|block| match block {
            ContentBlock::ToolResult(result) => result.parts().iter().find_map(|part| match part {
                ToolResultPart::Text(text) => Some(text.text()),
                _ => None,
            }),
            _ => None,
        })
        .ok_or("result")?;
    assert!(text.len() < 30_000);
    assert!(text.contains("omitted"));
    assert_eq!(model.calls.load(Ordering::Acquire), 2);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn native_compaction_admits_anchored_input_when_whole_wire_exceeds_ceiling() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store,
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let (builder, model) = placeholder_fixture(
        workspace.clone(),
        94_000,
        40_000,
        &[10_000],
        &[0],
        true,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    model.item_context.store(true, Ordering::Release);
    model.item_system_bytes.store(80_000, Ordering::Release);
    model
        .item_provider_input_tokens
        .store(12_000, Ordering::Release);
    let agent = sessions
        .create(
            "create:native-anchor-bound",
            builder.with_scheduled_compaction_enabled(false),
        )
        .await?;
    let result = agent
        .prompt("read tool observations")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert!(
        agent
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .request_anchor()
            .is_some()
    );
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    let (builder, compact_model) = placeholder_fixture(
        workspace,
        95_000,
        40_000,
        &[],
        &[],
        true,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    compact_model.item_context.store(true, Ordering::Release);
    compact_model
        .item_system_bytes
        .store(80_000, Ordering::Release);
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            "compact:native-anchor-bound".to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Manual,
            builder,
        ))
        .await
        .map_err(|error| format!("{error:?}"))?;
    assert!(
        matches!(outcome, AgentCompactSessionOutcome::Compacted { .. }),
        "{outcome:?}"
    );
    assert_eq!(
        agent
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .compaction_provenance()
            .ok_or("provenance")?
            .strategy(),
        RuntimeCompactionStrategy::NativeResponsesTriggerV1
    );
    assert_eq!(
        compact_model.calls.load(Ordering::Acquire),
        1,
        "one paid native dispatch"
    );
    assert_eq!(
        *lock_mutex(&compact_model.observed_compaction_anchors),
        vec![true]
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn restored_approval_after_steer_is_superseded() -> TestResult {
    Box::pin(reopen_pending_decision(true, false, true)).await
}

#[tokio::test]
async fn live_approval_after_steer_is_superseded() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            97_200,
            false,
        )
        .with_tool_first(),
    );
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("lease")?,
    )?;
    let agent = sessions
        .create(
            "create:steered-approval",
            durable_decision_builder(workspace, model, one_mutating_tool_registry()?)?,
        )
        .await?;
    let mut turn = agent.prompt("approve later").await?;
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
    turn.control().steer("supersede approved effect").await?;
    turn.control()
        .allow_effect(
            decision,
            EffectDecisionAuditId::new("test:steered-approval")?,
        )
        .await?;
    let result = turn.result().await?;
    agent.shutdown().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert!(result.conversation().items().iter().flat_map(ConversationItem::blocks).any(|block|
        matches!(block, ContentBlock::ToolResult(tool) if tool.parts().iter().any(|part|
            matches!(part, ToolResultPart::Text(text) if text.text() == "not run: superseded by your message")))));
    let effects = result
        .checkpoint()
        .manifest()
        .ledger()
        .operations()
        .into_iter()
        .filter(|op| matches!(op.kind(), DurableOperationKind::Effect { .. }))
        .collect::<Vec<_>>();
    assert_eq!(effects.len(), 1);
    assert!(
        !effects[0]
            .transitions()
            .iter()
            .any(|t| matches!(t.state(), DurableOperationState::Dispatched))
    );
    Ok(())
}
