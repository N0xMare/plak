use super::*;

pub(super) fn compaction_workflow_count(checkpoint: &RuntimeCheckpoint) -> usize {
    checkpoint
        .manifest()
        .ledger()
        .operations()
        .iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::Compaction { .. }))
        .count()
}

async fn assert_scheduled_fence_compaction_chrome(
    events: &mut TurnEvents,
) -> TestResult<CompactionEventOutcome> {
    let mut started_workflow = None;
    let mut finished_outcome = None;
    while let Ok(event) = events.recv().await {
        match event.kind() {
            AgentEventKind::CompactionStarted {
                workflow_id,
                reason,
            } => {
                assert_eq!(*reason, CompactionEventReason::Scheduled);
                assert!(started_workflow.replace(*workflow_id).is_none());
            }
            AgentEventKind::CompactionFinished {
                workflow_id,
                outcome,
                ..
            } => {
                assert_eq!(Some(*workflow_id), started_workflow.take());
                finished_outcome = Some(*outcome);
                assert_eq!(
                    *outcome,
                    CompactionEventOutcome::Committed,
                    "fence-(b) must Compacted-commit on the live head before the next model round"
                );
            }
            AgentEventKind::TurnFailed { .. } => {
                return Err("scheduled fence compact must not TurnFailed".into());
            }
            AgentEventKind::TurnCompleted { .. } => break,
            _ => {}
        }
    }
    assert!(started_workflow.is_none(), "every start has a finish");
    Ok(finished_outcome.ok_or("fence-(b) must emit CompactionFinished")?)
}

fn scheduled_tool_group_fence_agent_with_context_tokens(
    workspace: Arc<WorkspacePolicy>,
    scheduled: bool,
    entry_base: u128,
    context_tokens: u64,
) -> TestResult<(Agent, Arc<ArtifactModel>)> {
    let (builder, model) = scheduled_tool_group_fence_builder(
        workspace,
        scheduled,
        entry_base,
        context_tokens,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    Ok((builder.build()?, model))
}

pub(super) fn scheduled_tool_group_fence_builder(
    workspace: Arc<WorkspacePolicy>,
    scheduled: bool,
    entry_base: u128,
    context_tokens: u64,
    durability: LocalDurabilityDisposition,
) -> TestResult<(AgentBuilder, Arc<ArtifactModel>)> {
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            4,
            entry_base,
            false,
        )
        .with_tool_call_on(2)
        // Prepare 3 is the third turn's admission measure; growth starts at
        // its request so only the tool-group fence sees it.
        .with_context_tokens_from_prepare(4, context_tokens),
    );
    let builder = scheduled_tool_group_fence_builder_with_model(
        workspace,
        scheduled,
        Arc::clone(&model),
        durability,
    )?;
    Ok((builder, model))
}

pub(super) fn scheduled_tool_group_fence_builder_with_model(
    workspace: Arc<WorkspacePolicy>,
    scheduled: bool,
    model: Arc<ArtifactModel>,
    durability: LocalDurabilityDisposition,
) -> TestResult<AgentBuilder> {
    let descriptor = model.descriptor.clone();
    let authority = model.authority.clone();
    let runtime_model: Arc<dyn LanguageModel> = model;
    let registry = one_tool_registry()?;
    let configured = configured_test_model(
        runtime_model,
        descriptor,
        authority,
        &registry,
        durability,
        ContextAdmissionRequirement::AnyBounded,
    )?;
    let mut builder = AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .tool_policy(Arc::new(AlwaysAllowPolicy))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        );
    if scheduled {
        builder = builder.with_scheduled_compaction_enabled(true);
    }
    Ok(builder)
}

fn scheduled_tool_group_fence_agent(
    workspace: Arc<WorkspacePolicy>,
    scheduled: bool,
    entry_base: u128,
) -> TestResult<(Agent, Arc<ArtifactModel>)> {
    scheduled_tool_group_fence_agent_with_context_tokens(workspace, scheduled, entry_base, 900_000)
}

#[tokio::test]
async fn compact_session_from_endpoint_during_in_flight_model_is_busy() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let joined = Arc::new(AtomicBool::new(false));
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_550,
            false,
        )
        .with_joined_cancellation(Arc::clone(&joined)),
    );
    let agent = artifact_test_builder(workspace.clone(), Arc::clone(&model))
        .build()
        .map_err(|error| error.message().to_owned())?;
    let turn = agent.prompt("compact while busy").await?;
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while model.calls.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let checkpoint = agent.checkpoint();
    let topology = checkpoint.manifest().topology();
    let (builder, _) = recovery_compaction_fixture(
        workspace,
        plakous_test_support::ScriptedRecoveryState::new(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let compact = tokio::time::timeout(
        Duration::from_millis(100),
        agent
            .session_endpoint()
            .compact_session(AgentCompactSessionRequest::new(
                "compact:busy-turn".to_owned(),
                topology.session_id,
                topology.branch_id,
                topology.checkpoint_id,
                AgentCompactionReason::Manual,
                builder,
            )),
    )
    .await?;
    assert_eq!(compact, Err(AgentSessionEndpointError::Busy));
    assert_eq!(
        turn.control().cancel().await?,
        CancellationStatus::Requested
    );
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    assert!(joined.load(Ordering::Acquire));
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scheduled_tool_group_fence_compacts_then_continues_turn() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = scheduled_tool_group_fence_agent(Arc::clone(&workspace), true, 9_600)?;
    for prompt in ["older replaceable intent", "latest protected intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let mut turn = agent
        .prompt("use the growing probe at the tool-group fence")
        .await?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    let compact_outcome = assert_scheduled_fence_compaction_chrome(&mut events).await?;
    assert_eq!(compact_outcome, CompactionEventOutcome::Committed);
    assert!(
        compaction_workflow_count(result.checkpoint()) >= 1,
        "fence-(b) must persist a compaction workflow on the live head"
    );
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(result.tool_calls(), 1);
    assert!(
        model.calls.load(Ordering::Acquire) >= 3,
        "tool turn continued after the scheduled-compaction fence path"
    );
    assert!(matches!(
        result.checkpoint().manifest().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    // The fold reset the anchor mid-turn, so the turn terminal records the
    // anchor of a round sent after it, never the pre-compaction one.
    let anchor = result
        .checkpoint()
        .manifest()
        .canonical()
        .context()
        .occupancy_anchor()
        .ok_or("the fenced turn's terminal must record an anchor")?;
    // Rounds before the fence report 64; only the round sent after the fold
    // reports the fixture's grown count.
    assert_eq!(anchor.provider_input_tokens(), 900_002);
    let estimates = lock_mutex(&model.prepared_estimates).clone();
    let fold = estimates
        .iter()
        .rposition(|(compaction, _)| *compaction)
        .ok_or("the fence must have prepared a fold")?;
    let anchored = Some(anchor.request_estimate_tokens().saturating_sub(2));
    assert!(
        estimates[fold + 1..]
            .iter()
            .any(|(compaction, estimate)| !compaction && *estimate == anchored),
        "the terminal anchor must be a post-compaction request: {anchor:?} {estimates:?}"
    );
    agent.shutdown().await?;
    Ok(())
}

pub(super) fn provider_overflow_agent(
    workspace: Arc<WorkspacePolicy>,
    entry_base: u128,
    overflow_calls: &[usize],
) -> TestResult<(Agent, Arc<ArtifactModel>)> {
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            4,
            entry_base,
            false,
        )
        .with_provider_overflows(overflow_calls.iter().copied()),
    );
    let authority = model.authority.clone();
    let runtime_model: Arc<dyn LanguageModel> = model.clone();
    let registry = one_tool_registry()?;
    let configured = configured_test_model(
        runtime_model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::Ephemeral,
        ContextAdmissionRequirement::AnyBounded,
    )?;
    let agent = AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .tool_policy(Arc::new(AlwaysAllowPolicy))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        )
        .with_scheduled_compaction_enabled(true)
        // Stands in for the plan pack: a note that names how much history
        // the compaction consumed, so a test can tell which pass wrote it.
        .post_compaction_note(Arc::new(|source, successor| {
            (successor.segments().len() < source.segments().len()).then(|| {
                format!(
                    "restored plan after folding {} segments",
                    source.segments().len()
                )
            })
        }))
        .build()?;
    Ok((agent, model))
}

fn steering_notes(checkpoint: &RuntimeCheckpoint) -> Vec<String> {
    checkpoint
        .manifest()
        .canonical()
        .history()
        .segments()
        .iter()
        .filter(|segment| segment.kind() == HistorySegmentKind::Steering)
        .flat_map(HistorySegment::items)
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::Text(text) if text.text().starts_with("restored plan") => {
                Some(text.text().to_owned())
            }
            _ => None,
        })
        .collect()
}

fn user_items_with_text(checkpoint: &RuntimeCheckpoint, text: &str) -> usize {
    checkpoint
        .manifest()
        .canonical()
        .history()
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .filter(|item| {
            item.actor() == Actor::User
                && item
                    .blocks()
                    .iter()
                    .any(|block| matches!(block, ContentBlock::Text(body) if body.text() == text))
        })
        .count()
}

/// A provider refusing a round's input as over its window is answered the
/// way the meter would have: compact, then send the round again as a new
/// operation. The prompt is history already and must not be appended twice.
#[tokio::test]
async fn a_provider_overflow_compacts_and_sends_the_round_again() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = provider_overflow_agent(Arc::clone(&workspace), 9_760, &[2])?;
    for prompt in ["older replaceable intent", "second older intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let prompt = "answer after the provider refuses the window";
    let mut turn = agent.prompt(prompt).await?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    let compact_outcome = assert_scheduled_fence_compaction_chrome(&mut events).await?;
    assert_eq!(compact_outcome, CompactionEventOutcome::Committed);
    assert_eq!(compaction_workflow_count(result.checkpoint()), 1);
    assert_eq!(user_items_with_text(result.checkpoint(), prompt), 1);
    // The note lands once, right after the commit, inside the same turn.
    assert_eq!(steering_notes(result.checkpoint()).len(), 1);
    // Two earlier turns, the refused round, the fold, and the resent round.
    assert_eq!(model.calls.load(Ordering::Acquire), 5);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_foreign_binding_overflow_does_not_spend_a_fold_or_resend() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = provider_overflow_agent(workspace, 9_790, &[2])?;
    model.foreign_overflow.store(true, Ordering::Release);
    for prompt in ["older replaceable intent", "second older intent"] {
        assert!(matches!(
            agent.prompt(prompt).await?.result().await?.outcome(),
            TurnResultOutcome::Completed(_)
        ));
    }
    let result = agent
        .prompt("current binding must ignore foreign overflow")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
    assert_eq!(compaction_workflow_count(result.checkpoint()), 0);
    assert_eq!(model.calls.load(Ordering::Acquire), 3);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn an_idle_compaction_note_opens_the_next_turn_once() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(
        store,
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("nonzero lease")?,
    )?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_800,
            false,
        )
        .with_report_usage(),
    );
    model.item_context.store(true, Ordering::Release);
    let agent = sessions
        .create(
            "create:idle-note",
            durable_artifact_test_builder(Arc::clone(&workspace), Arc::clone(&model))
                .post_compaction_note(Arc::new(|_, _| Some("restored plan: idle".to_owned()))),
        )
        .await?;
    for prompt in ["older replaceable intent", "latest protected intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    assert!(
        agent
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .request_anchor()
            .is_some()
    );
    let topology = agent.checkpoint().manifest().topology();
    let (builder, _) = recovery_compaction_fixture(
        Arc::clone(&workspace),
        plakous_test_support::ScriptedRecoveryState::new(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            "compact:idle-note".to_owned(),
            topology.session_id,
            topology.branch_id,
            topology.checkpoint_id,
            AgentCompactionReason::Manual,
            builder,
        ))
        .await
        .map_err(|_| "idle compaction rejected its exact source")?;
    assert!(matches!(
        outcome,
        AgentCompactSessionOutcome::Compacted { .. }
    ));
    assert_eq!(
        steering_notes(&agent.checkpoint()),
        vec!["restored plan: idle".to_owned()],
        "the compaction successor must durably hold its restoration note"
    );
    assert!(
        agent
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .request_anchor()
            .is_none()
    );
    assert!(
        agent
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .occupancy_anchor()
            .is_none()
    );
    let address = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    agent.shutdown().await?;
    let reopen_builder = durable_artifact_test_builder(Arc::clone(&workspace), Arc::clone(&model))
        .post_compaction_note(Arc::new(|_, _| Some("restored plan: idle".to_owned())));
    let DurableRuntimeOpen::Opened(agent) = sessions
        .open("open:idle-note", address, reopen_builder)
        .await?
    else {
        return Err("idle-compacted session did not reopen".into());
    };
    let status = agent
        .session_endpoint()
        .context_status(
            agent.session_id(),
            agent.branch_id(),
            agent.checkpoint().id(),
            Some("first prompt after compaction".to_owned().into()),
        )
        .await
        .map_err(|_| "reopened compaction status")?;
    assert_eq!(status.context_anchor(), None);
    assert!(status.wire_input().is_some());
    assert!(
        status.uses_unanchored_estimate() || status.local_input_upper_bound().is_some(),
        "reopened admission must be unanchored or byte-bounded"
    );
    let prepared_before_prompt = model.prepared_records().len();
    for prompt in [
        "first prompt after compaction",
        "second prompt after compaction",
    ] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "{:?}",
            result.outcome()
        );
    }
    let records = model.prepared_records();
    assert!(
        records[prepared_before_prompt]
            .projection()
            .token_projection()
            .request_anchor()
            .is_none(),
        "the first post-reopen request must not restore the pre-fold anchor"
    );
    let checkpoint = agent.checkpoint();
    assert_eq!(
        steering_notes(&checkpoint),
        vec!["restored plan: idle".to_owned()]
    );
    let texts = checkpoint
        .manifest()
        .canonical()
        .history()
        .segments()
        .iter()
        .flat_map(HistorySegment::items)
        .filter(|item| item.actor() == Actor::User)
        .filter_map(|item| match item.blocks().first() {
            Some(ContentBlock::Text(text)) => Some(text.text().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let note = texts.iter().position(|text| text == "restored plan: idle");
    let prompt = texts
        .iter()
        .position(|text| text == "first prompt after compaction");
    assert_eq!(note.map(|index| index + 1), prompt, "{texts:?}");
    agent.shutdown().await?;
    Ok(())
}

/// A plain reopen keeps the context-measure anchor the last turn terminal
/// recorded, so the reopened session's measure is the provider's count and
/// not the unanchored whole-request estimate; a committed compaction clears
/// it again.
#[tokio::test]
async fn a_second_provider_overflow_in_one_turn_fails_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = provider_overflow_agent(Arc::clone(&workspace), 9_780, &[2, 4])?;
    for prompt in ["older replaceable intent", "second older intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let result = agent
        .prompt("still too long after compaction")
        .await?
        .result()
        .await?;
    let TurnResultOutcome::Failed(error) = result.outcome() else {
        return Err(format!("expected a definite failure, got {:?}", result.outcome()).into());
    };
    assert!(
        error
            .model_error()
            .is_some_and(ModelError::is_provider_context_overflow),
        "{error:?}"
    );
    assert_eq!(compaction_workflow_count(result.checkpoint()), 1);
    assert_eq!(model.calls.load(Ordering::Acquire), 5);
    assert!(matches!(
        result.checkpoint().manifest().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scheduled_compaction_disabled_does_not_compact_at_tool_fence() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = scheduled_tool_group_fence_agent(Arc::clone(&workspace), false, 9_650)?;
    for prompt in ["older replaceable intent", "latest protected intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let compactions_before = compaction_workflow_count(&agent.checkpoint());
    let result = agent
        .prompt("use the growing probe without scheduled compact")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(result.tool_calls(), 1);
    assert_eq!(
        compaction_workflow_count(result.checkpoint()),
        compactions_before,
        "disabled scheduled compaction must not start fence-(b) workflows"
    );
    assert!(model.calls.load(Ordering::Acquire) >= 3);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn scheduled_compaction_skips_when_occupancy_below_threshold() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (agent, model) = scheduled_tool_group_fence_agent_with_context_tokens(
        Arc::clone(&workspace),
        true,
        9_700,
        1_000,
    )?;
    for prompt in ["older replaceable intent", "latest protected intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let compactions_before = compaction_workflow_count(&agent.checkpoint());
    let result = agent
        .prompt("use the growing probe below occupancy threshold")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(result.tool_calls(), 1);
    assert_eq!(
        compaction_workflow_count(result.checkpoint()),
        compactions_before,
        "Fits occupancy below the capacity-derived trigger must not start scheduled compaction"
    );
    assert!(model.calls.load(Ordering::Acquire) >= 3);
    assert!(matches!(
        result.checkpoint().manifest().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    agent.shutdown().await?;
    Ok(())
}
