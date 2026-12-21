use super::*;

/// A second capacity check can replace an entire multi-call exchange after the
/// per-result observation budget has already clipped one result. The two
/// accounting stages must stay distinct and the replacement is announced only
/// after its canonical batch commits.
fn replacement_fixture(
    workspace: Arc<WorkspacePolicy>,
    entry_base: u128,
) -> TestResult<(AgentBuilder, Arc<ArtifactModel>)> {
    // At two bytes per token the clipped batch needs about 24,770 tokens.
    // Leave an excess of about 1,400: after the shrink margin the 1,000-byte
    // result fits and the larger result falls below the 2 KiB retention floor.
    let descriptor = placeholder_test_descriptor(23_500, false)?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            entry_base,
            false,
        )
        .with_scripted_tool_calls([(0, "probe", format!("{}{{}}", " ".repeat(43_000)))])
        .with_second_direct_tool()?
        .with_history_meter(plakous_test_support::semantic_history_tokens),
    );
    model.context_token_multiplier.store(2, Ordering::Release);
    let registry = oversized_tool_registry(&[1_000, 15_000])?;
    let configured = configured_test_model(
        model.clone(),
        descriptor.clone(),
        model.authority.clone(),
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let builder = AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .tool_policy(Arc::new(AlwaysAllowPolicy))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        )
        .config(AgentConfig::default().with_observation_budget_cap_bytes(Some(5_000)))
        .with_scheduled_compaction_enabled(false);
    Ok((builder, model))
}

#[tokio::test]
async fn durable_multi_result_capacity_shrink_reports_each_committed_replacement() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = replacement_fixture(Arc::clone(&workspace), 86_000)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let agent = sessions
        .create("create:observation-replacement", builder)
        .await?;
    let mut turn = agent
        .start(
            CommandId::new("observation:replacement")?,
            "read both values",
        )
        .await?
        .into_turn()
        .ok_or("replacement turn was not admitted")?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    let mut started = Vec::new();
    let mut clipped = Vec::new();
    let mut replaced = Vec::new();
    loop {
        let event = events.recv().await?;
        match event.kind() {
            AgentEventKind::ToolStarted { .. } => {
                started.push((event.turn_id(), event.attempt_id(), event.call_id()));
            }
            AgentEventKind::ObservationClipped { bytes_dropped, .. } => {
                clipped.push((
                    event.turn_id(),
                    event.attempt_id(),
                    event.call_id(),
                    *bytes_dropped,
                ));
            }
            AgentEventKind::ObservationReplaced {
                bytes_before,
                bytes_after,
            } => replaced.push((
                event.turn_id(),
                event.attempt_id(),
                event.call_id(),
                *bytes_before,
                *bytes_after,
            )),
            AgentEventKind::TurnCompleted { .. } | AgentEventKind::TurnFailed { .. } => break,
            _ => {}
        }
    }
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected outcome: {:?}",
        result.outcome()
    );
    assert_eq!(started.len(), 2);
    assert_eq!(clipped.len(), 1, "only the second raw result was clipped");
    assert!(clipped[0].3 > 0);
    assert_eq!(replaced.len(), 1, "the small result remains intact");
    assert!(replaced.iter().all(|(turn, attempt, call, before, after)| {
        started.contains(&(*turn, *attempt, *call)) && *before > *after
    }));
    assert!(clipped.iter().all(|(turn, attempt, call, _)| {
        replaced.iter().any(|(r_turn, r_attempt, r_call, _, _)| {
            (turn, attempt, call) == (r_turn, r_attempt, r_call)
        })
    }));
    assert_eq!(model.calls.load(Ordering::Acquire), 2);
    let history = agent.checkpoint().canonical().history().clone();
    let results = history
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => result.parts().first(),
            _ => None,
        })
        .filter_map(|part| match part {
            ToolResultPart::Text(text) => Some(text.text()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        [
            "x".repeat(1_000).as_str(),
            crate::runtime::prompts::PLAKOUS_RUNTIME_OBSERVATION_EXHAUSTED
        ]
    );
    let address = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    agent.shutdown().await?;
    let (reopen_builder, reopened_model) = replacement_fixture(workspace, 86_500)?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:observation-replacement", address, reopen_builder)
        .await?
    else {
        return Err("committed replacement head should reopen quiescent".into());
    };
    assert_eq!(reopened_model.calls.load(Ordering::Acquire), 0);
    reopened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn failed_tool_exchange_promotion_emits_no_replacement_observation() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, _) = replacement_fixture(workspace, 87_500)?;
    let store = Arc::new(TestCreateStore::default());
    store
        .fail_tool_exchange_promotion
        .store(true, Ordering::Release);
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let agent = sessions
        .create("create:observation-replacement-rejected", builder)
        .await?;
    let mut turn = agent
        .start(
            CommandId::new("observation:replacement-rejected")?,
            "read both values",
        )
        .await?
        .into_turn()
        .ok_or("replacement rejection turn was not admitted")?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    let mut replacements = 0;
    loop {
        let event = events.recv().await?;
        match event.kind() {
            AgentEventKind::ObservationReplaced { .. } => replacements += 1,
            AgentEventKind::TurnCompleted { .. } | AgentEventKind::TurnFailed { .. } => break,
            _ => {}
        }
    }
    assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
    assert_eq!(
        replacements, 0,
        "rejected projection was never authoritative"
    );
    agent.shutdown().await?;
    Ok(())
}
