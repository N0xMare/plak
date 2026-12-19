use super::*;

#[tokio::test]
async fn mutating_tool_uses_one_durable_operation_from_intent_through_finalization() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            1,
            9_250,
            false,
        )
        .with_tool_first(),
    );
    let authority = model.authority.clone();
    let runtime_model: Arc<dyn LanguageModel> = model;
    let registry = one_mutating_tool_registry()?;
    let configured = configured_test_model(
        runtime_model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
        ContextAdmissionRequirement::AnyBounded,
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
        );
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create("create:one-effect-operation", builder)
        .await?;
    let result = agent.prompt("mutate with probe").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected mutating outcome: {:?}",
        result.outcome()
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let effects = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
        .collect::<Vec<_>>();
    assert_eq!(
        effects.len(),
        1,
        "effect must not create a peer journal operation"
    );
    assert!(
        effects[0].phase_kinds().contains(&PhaseKind::Claimed),
        "effect phases omitted the durable claim: {:?}",
        effects[0].phase_kinds()
    );
    assert!(effects[0].is_folded());
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn process_session_active_is_working_then_terminal_cleanup_finalizes_and_quiesces()
-> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_600,
            false,
        )
        .with_tool_first(),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::Active)?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:process-session-cleanup",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let result = agent.prompt("start process").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected process-session cleanup outcome: {:?}",
        result.outcome()
    );
    assert!(matches!(
        result.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    // The closed turn's calls, from the phase rows that outlive its close.
    let lifetimes = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
        .collect::<Vec<_>>();
    assert_eq!(lifetimes.len(), 1);
    assert!(lifetimes[0].is_folded());
    assert!(
        lock_mutex(&tool.sessions)
            .as_ref()
            .is_some_and(plakous_tools::JoinedProcessSessions::is_drained)
    );
    let (effect_report_revision, active_sideband_revision) = {
        let stored = lock_mutex(&store.accepted_commits);
        let effect_report_revision = stored
            .iter()
            .filter_map(|(manifest, _)| {
                manifest
                    .ledger()
                    .operations()
                    .iter()
                    .any(|record| {
                        matches!(record.kind(), DurableOperationKind::Effect { .. })
                            && (record.class() == OperationClass::Settled)
                    })
                    .then_some(manifest.topology().branch_revision)
            })
            .min()
            .ok_or("definite effect report never became durable")?;
        let active_sideband_revision = stored
            .iter()
            .filter_map(|(manifest, _)| {
                manifest
                    .ledger()
                    .operations()
                    .iter()
                    .any(|record| {
                        matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                            && (record.class() == OperationClass::Dispatched)
                    })
                    .then_some(manifest.topology().branch_revision)
            })
            .min()
            .ok_or("active process-session sideband never became durable")?;
        (effect_report_revision, active_sideband_revision)
    };
    assert!(
        effect_report_revision < active_sideband_revision,
        "fallible process-session sideband preceded the definite effect report"
    );
    agent.shutdown().await?;
    Ok(())
}

/// The model issues more sequential commands than the backend's concurrent
/// child cap. Every child has already exited before the next tool call, while
/// its result remains available for a later poll. The full driver must settle
/// all durable process lifetimes and finish the turn without inventing an
/// unknown outcome when the backend reclaims old exited handles.
#[cfg(unix)]
#[tokio::test]
async fn sequential_process_sessions_cross_cap_without_losing_cleanup_proof() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let commands = plakous_tools::MAX_JOINED_PROCESS_SESSIONS * 2 + 8;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_650,
            false,
        )
        .with_scripted_tool_calls((0..commands).map(|index| (index, "probe", "{}".to_owned()))),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::ExitedRetained)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:sequential-process-sessions",
            session_update_builder(workspace, model, registry)?
                .config(AgentConfig::default().with_max_model_rounds(commands + 1)),
        )
        .await?;
    let result = agent
        .prompt("run sequential commands")
        .await?
        .result()
        .await?;
    assert_eq!(tool.dispatches.load(Ordering::Acquire), commands);
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected process-session cleanup outcome: {:?}",
        result.outcome()
    );
    assert!(matches!(
        result.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    // The closed turn's calls, from the phase rows that outlive its close.
    let lifetimes = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
        .collect::<Vec<_>>();
    assert_eq!(lifetimes.len(), commands);
    assert!(lifetimes.iter().all(LedgerOperation::is_folded));
    let next = agent
        .prompt("continue after cleanup")
        .await?
        .result()
        .await?;
    assert!(matches!(next.outcome(), TurnResultOutcome::Completed(_)));
    agent.shutdown().await?;
    Ok(())
}

/// A child can finish before its output is read. The backend joins its
/// supervisor on the first bounded poll, while the tool still reports Active
/// until the fourth page drains. Those later Active pages must not contradict
/// the already-finalized lifetime for the same child and owner generation.
#[cfg(unix)]
#[tokio::test]
async fn exited_process_with_four_output_pages_remains_correlatable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_675,
            false,
        )
        .with_scripted_tool_calls((0..4).map(|index| (index, "probe", "{}".to_owned()))),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::ExitedPaginated)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:exited-paginated-process-session",
            session_update_builder(workspace, model, registry)?
                .config(AgentConfig::default().with_max_model_rounds(5)),
        )
        .await?;
    let result = agent.prompt("drain four pages").await?.result().await?;
    assert_eq!(tool.dispatches.load(Ordering::Acquire), 4);
    assert_eq!(tool.page_cursor.load(Ordering::Acquire), 64);
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected paginated process outcome: {:?}",
        result.outcome()
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let lifetimes = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
        .collect::<Vec<_>>();
    assert_eq!(lifetimes.len(), 1);
    assert!(lifetimes[0].is_folded());
    assert!(
        lock_mutex(&tool.sessions)
            .as_ref()
            .is_some_and(plakous_tools::JoinedProcessSessions::is_drained)
    );
    agent.shutdown().await?;
    Ok(())
}

/// One exposed active lifetime exits while many later foreground commands
/// finish inside their own Effects. Those Joined updates must reconcile the
/// older lifetime before the backend evicts its bounded proof tombstone.
#[cfg(unix)]
#[tokio::test]
async fn foreground_joins_preserve_an_earlier_active_lifetime_past_the_cap() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let commands = plakous_tools::MAX_JOINED_PROCESS_SESSIONS * 2 + 8;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_680,
            false,
        )
        .with_scripted_tool_calls((0..commands).map(|index| (index, "probe", "{}".to_owned()))),
    );
    let (registry, tool) =
        session_update_registry(SessionUpdateFixtureMode::ActiveThenJoinedForeground)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:foreground-joins-after-active",
            session_update_builder(workspace, model, registry)?
                .config(AgentConfig::default().with_max_model_rounds(commands + 1)),
        )
        .await?;
    let result = agent
        .prompt("run one active then many foreground commands")
        .await?
        .result()
        .await?;
    assert_eq!(tool.dispatches.load(Ordering::Acquire), commands);
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected cleanup outcome: {:?}",
        result.outcome()
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let lifetimes = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
        .collect::<Vec<_>>();
    assert_eq!(lifetimes.len(), 1);
    assert!(lifetimes[0].is_folded());
    agent.shutdown().await?;
    Ok(())
}

/// A delayed Active sideband can arrive after the backend has evicted the
/// original child's bounded joined-proof tombstone. The durable Finalized
/// lifetime is still exact joined proof and must not be reopened or fenced.
#[cfg(unix)]
#[tokio::test]
async fn stale_active_after_joined_proof_eviction_keeps_lifetime_finalized() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let foreground = plakous_tools::MAX_JOINED_PROCESS_SESSIONS * 2 + 8;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_690,
            false,
        )
        .with_scripted_tool_calls((0..=foreground).map(|index| (index, "probe", "{}".to_owned()))),
    );
    let (registry, tool) =
        session_update_registry(SessionUpdateFixtureMode::ActiveThenJoinedForegroundStale)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:stale-active-after-proof-eviction",
            session_update_builder(workspace, model, registry)?
                .config(AgentConfig::default().with_max_model_rounds(foreground + 2)),
        )
        .await?;
    let result = agent
        .prompt("drain foreground wave then stale page")
        .await?
        .result()
        .await?;
    assert_eq!(tool.dispatches.load(Ordering::Acquire), foreground + 1);
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "unexpected stale Active outcome: {:?}",
        result.outcome()
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let lifetimes = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
        .collect::<Vec<_>>();
    assert_eq!(lifetimes.len(), 1);
    assert!(lifetimes[0].is_folded());
    agent.shutdown().await?;
    Ok(())
}

/// A closed turn's process lifetimes leave the live ledger with its calls.
/// No backend announces a session the close terminated as Active again; were
/// one to, the update would record a second lifetime owned by the turn that
/// reported it, as a reopened session always did, and the closed turn's
/// rows would stay as they were.
#[tokio::test]
async fn an_active_update_for_a_closed_turns_session_records_a_new_lifetime() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_710,
            false,
        )
        .with_scripted_tool_calls([0, 2].map(|round| (round, "probe", "{}".to_owned()))),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::ActiveAcrossTurns)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:active-across-turns",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let lifetimes = |checkpoint| -> TestResult<Vec<LedgerOperation>> {
        Ok(store
            .stored_calls(checkpoint)?
            .into_iter()
            .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
            .collect())
    };
    let first = agent.prompt("start a process").await?.result().await?;
    assert!(matches!(first.outcome(), TurnResultOutcome::Completed(_)));
    let [closed] = lifetimes(first.checkpoint().id())?
        .try_into()
        .map_err(|_| "one lifetime after the first turn")?;
    let second = agent.prompt("read it again").await?.result().await?;
    assert!(
        matches!(second.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        second.outcome()
    );
    assert_eq!(tool.dispatches.load(Ordering::Acquire), 2);
    let [kept, reported] = lifetimes(second.checkpoint().id())?
        .try_into()
        .map_err(|_| "two lifetimes after the second turn")?;
    assert!(kept == closed, "the closed turn's lifetime changed");
    let identity = |record: &LedgerOperation| match record.kind() {
        DurableOperationKind::ProcessSession {
            turn_id,
            session_id,
            owner_generation,
        } => Some((*turn_id, *session_id, *owner_generation)),
        _ => None,
    };
    let (closed_turn, session, generation) = identity(&kept).ok_or("a process lifetime")?;
    assert_eq!(
        identity(&reported),
        Some((second.turn_id(), session, generation))
    );
    assert_eq!(closed_turn, first.turn_id());
    assert!(reported.is_folded());
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn process_session_foreground_join_without_prior_lifetime_is_quiescent() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_700,
            false,
        )
        .with_tool_first(),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::JoinedForeground)?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = sessions
        .create(
            "create:foreground-process-session",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let result = agent
        .prompt("run foreground process")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert!(matches!(
        result.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    assert!(
        result
            .checkpoint()
            .ledger()
            .operations()
            .into_iter()
            .all(|record| !matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
    );
    assert_eq!(tool.dispatches.load(Ordering::Acquire), 1);
    assert!(
        lock_mutex(&tool.sessions)
            .as_ref()
            .is_some_and(plakous_tools::JoinedProcessSessions::is_drained)
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn process_session_sideband_is_committed_before_concurrent_boundary_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_725,
            false,
        )
        .with_tool_first(),
    );
    let (registry, tool) =
        session_update_registry(SessionUpdateFixtureMode::ActiveAfterCancellation)?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:process-session-boundary-race",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let turn = agent
        .prompt("race process update with cancellation boundary")
        .await?;
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while lock_mutex(&tool.sessions).is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert_eq!(
        turn.control().cancel().await?,
        CancellationStatus::Requested
    );
    let result = tokio::time::timeout(Duration::from_secs(30), turn.result()).await??;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    assert!(matches!(
        result.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    // The closed turn's calls, from the phase rows that outlive its close.
    assert!(
        store
            .stored_calls(result.checkpoint().id())?
            .into_iter()
            .any(|record| {
                matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                    && record.is_folded()
            })
    );
    let correlated = lock_mutex(&store.accepted_commits)
        .iter()
        .any(|(stored, _)| {
            stored.ledger().operations().into_iter().any(|record| {
                matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                    && (record.class() == OperationClass::Dispatched)
            })
        });
    assert!(
        correlated,
        "boundary race omitted the durable process correlation"
    );
    let effect_report_precedes_sideband =
        lock_mutex(&store.accepted_commits)
            .iter()
            .any(|(stored, _)| {
                let operations = stored.ledger().operations();
                operations.iter().any(|record| {
                    matches!(record.kind(), DurableOperationKind::Effect { .. })
                        && (record.class() == OperationClass::Settled)
                }) && operations.iter().any(|record| {
                    matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                        && (record.class() == OperationClass::Dispatched)
                })
            });
    assert!(
        effect_report_precedes_sideband,
        "definite effect report was not durable before fallible sideband publication"
    );
    assert_eq!(tool.dispatches.load(Ordering::Acquire), 1);
    assert!(
        lock_mutex(&tool.sessions)
            .as_ref()
            .is_some_and(plakous_tools::JoinedProcessSessions::is_drained)
    );
    let _ = agent.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn process_session_post_start_pre_sideband_error_drains_and_requires_recovery() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_750,
            false,
        )
        .with_tool_first(),
    );
    let (registry, tool) = session_update_registry(SessionUpdateFixtureMode::PostStartError)?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = sessions
        .create(
            "create:post-start-pre-sideband-cut",
            session_update_builder(workspace, model, registry)?,
        )
        .await?;
    let result = agent
        .prompt("start then fail before sideband")
        .await?
        .result()
        .await?;
    assert!(matches!(
        result.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    assert!(
        result
            .checkpoint()
            .ledger()
            .operations()
            .into_iter()
            .all(|record| !matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
    );
    assert_eq!(tool.dispatches.load(Ordering::Acquire), 1);
    assert!(
        lock_mutex(&tool.sessions)
            .as_ref()
            .is_some_and(plakous_tools::JoinedProcessSessions::is_drained)
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn process_session_working_reopen_abandons_and_never_redispatches() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            92_800,
            false,
        )
        .with_tool_first()
        .with_block_call_after(1),
    );
    let (registry, _) = session_update_registry(SessionUpdateFixtureMode::Active)?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:active-process-reopen",
            session_update_builder(Arc::clone(&workspace), Arc::clone(&model), registry.clone())?,
        )
        .await?;
    let turn = agent.prompt("start recoverable process cut").await?;
    let checkpoint = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let checkpoint = agent.checkpoint();
            if checkpoint.ledger().operations().into_iter().any(|record| {
                matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                    && (record.class() == OperationClass::Dispatched)
            }) && model.calls.load(Ordering::Acquire) >= 2
            {
                break checkpoint;
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(matches!(
        checkpoint.lifecycle(),
        RuntimeLifecycle::Working {
            recovery_phase: WorkingRecoveryPhase::EffectReconciliation,
            ..
        }
    ));
    let source = DurableSessionAddress::new(agent.session_id(), agent.branch_id(), checkpoint.id());
    let reopening_model = Arc::new(ArtifactModel::new(
        descriptor.clone(),
        artifact_authority(&descriptor, 1)?,
        0,
        92_900,
        false,
    ));
    let (reopening_registry, reopening_tool) =
        session_update_registry(SessionUpdateFixtureMode::Active)?;
    let opened = sessions
        .open(
            "open:active-process-reopen",
            source,
            session_update_builder(workspace, Arc::clone(&reopening_model), reopening_registry)?,
        )
        .await?;
    // A joined process whose teardown was never proven is abandoned, not
    // reconciled: the reopen closes it as a running tool and never signals,
    // replays or redispatches anything.
    let DurableRuntimeOpen::Opened(reopened) = opened else {
        return Err("a cut process session is abandoned by the reopen".into());
    };
    let report = reopened
        .abandoned_turn()
        .ok_or("the reopen reports the abandoned turn")?;
    assert_eq!(report.claim(), crate::AbandonedTurnClaim::RunningTool);
    assert_eq!(report.cause(), crate::AbandonmentCause::ProcessLost);
    assert!(matches!(
        reopened.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    assert!(
        reopened
            .checkpoint()
            .ledger()
            .operations()
            .into_iter()
            .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
            .all(LedgerOperation::is_folded)
    );
    assert_eq!(reopening_model.calls.load(Ordering::Acquire), 0);
    assert_eq!(reopening_tool.dispatches.load(Ordering::Acquire), 0);
    reopened.shutdown().await?;
    let _ = agent.shutdown().await;
    drop(turn);
    Ok(())
}

#[tokio::test]
async fn terminal_aggregate_survives_missing_observations_and_post_terminal_fails() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let terminal_only = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_300,
            false,
        )
        .with_terminal_only(false),
    );
    let agent =
        artifact_test_builder(Arc::clone(&workspace), Arc::clone(&terminal_only)).build()?;
    let result = agent.prompt("terminal only").await?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(terminal_only.calls.load(Ordering::Acquire), 1);
    agent.shutdown().await?;

    let duplicate = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_400,
            false,
        )
        .with_terminal_only(true),
    );
    let agent = artifact_test_builder(workspace, Arc::clone(&duplicate)).build()?;
    let result = agent.prompt("duplicate terminal").await?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
    assert_eq!(duplicate.calls.load(Ordering::Acquire), 1);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn cancellation_joins_the_single_started_prepared_call_exactly_once() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let joined = Arc::new(AtomicBool::new(false));
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_500,
            false,
        )
        .with_joined_cancellation(Arc::clone(&joined)),
    );
    let agent = artifact_test_builder(workspace, Arc::clone(&model))
        .build()
        .map_err(|error| error.message().to_owned())?;
    let turn = agent.prompt("cancel one prepared call").await?;
    let control = turn.control();
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while model.calls.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let checkpoint = agent.checkpoint();
    let topology = checkpoint.topology();
    let inspection = tokio::time::timeout(
        Duration::from_millis(100),
        agent.session_endpoint().context_status(
            topology.session_id,
            topology.branch_id,
            topology.checkpoint_id,
            None,
        ),
    )
    .await?;
    assert_eq!(inspection, Err(AgentSessionEndpointError::Busy));
    assert_eq!(control.cancel().await?, CancellationStatus::Requested);
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    assert!(joined.load(Ordering::Acquire));
    assert_eq!(model.prepares.load(Ordering::Acquire), 1);
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn request_cancel_returns_before_the_turn_settles() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let semantic_store: Arc<dyn RowStore> = store.clone();
    let sessions = DurableSessionRuntime::current(semantic_store, RuntimeDurability::Required)?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_600,
            false,
        )
        .with_tool_first()
        .with_block_call_after(1),
    );
    let agent = sessions
        .create(
            "create:request-cancel-before-settle",
            durable_artifact_test_builder(workspace, Arc::clone(&model))
                .config(AgentConfig::default()),
        )
        .await?;
    let turn = agent.prompt("hold on the second model call").await?;
    let control = turn.control();
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while model.calls.load(Ordering::Acquire) < 2 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    assert!(!control.is_cancelled());
    assert!(!control.is_settled());
    let status = control.request_cancel().await?;
    assert_eq!(status, CancellationStatus::Requested);
    assert!(control.is_cancelled());
    // Token-first: the request returns without joining settlement. The
    // drive loop may already have settled (token is visible), so this
    // only forbids the API from blocking until the terminal result.
    let result = tokio::time::timeout(Duration::from_secs(30), turn.result()).await??;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    assert!(control.is_settled());
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_cancel_is_one_atomic_publication_and_duplicate_safe() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let semantic_store: Arc<dyn RowStore> = store.clone();
    let sessions = DurableSessionRuntime::current(semantic_store, RuntimeDurability::Required)?;
    let descriptor = durable_test_descriptor("test.route")?;
    let joined = Arc::new(AtomicBool::new(false));
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_600,
            false,
        )
        .with_joined_cancellation(Arc::clone(&joined)),
    );
    let agent = sessions
        .create(
            "create:atomic-queued-cancel-success",
            durable_artifact_test_builder(workspace, Arc::clone(&model))
                .config(AgentConfig::default().with_prompt_queue_capacity(1)),
        )
        .await?;
    let active = agent
        .start(CommandId::new("atomic-cancel:active")?, "active")
        .await?
        .into_turn()
        .ok_or("active turn was not admitted")?;
    // A liveness bound only: generous, so load never trips it.
    tokio::time::timeout(Duration::from_secs(30), async {
        while model.calls.load(Ordering::Acquire) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await?;
    let queued_root_id = CommandId::new("atomic-cancel:queued")?;
    let queued = agent
        .start(queued_root_id.clone(), "queued")
        .await?
        .into_turn()
        .ok_or("queued turn was not admitted")?;
    let queued_turn_id = queued.id();
    let cancel_id = CommandId::new("atomic-cancel:command")?;
    let commits_before = store.commit_calls.load(Ordering::Acquire);
    let cancellation = agent
        .command(TurnCommand::Cancel {
            command_id: cancel_id.clone(),
            turn_id: queued_turn_id,
        })
        .await?;
    assert_eq!(
        cancellation.acknowledgement().disposition(),
        CommandAckDisposition::Accepted,
        "queued cancellation was rejected: {}",
        cancellation
            .acknowledgement()
            .rejection()
            .map_or("<missing>", ControlError::message)
    );
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before + 1,
        "queued cancellation must have one checkpoint publication"
    );
    let duplicate = agent
        .command(TurnCommand::Cancel {
            command_id: cancel_id.clone(),
            turn_id: queued_turn_id,
        })
        .await?;
    assert_eq!(
        duplicate.acknowledgement().disposition(),
        CommandAckDisposition::Duplicate
    );
    assert_eq!(
        duplicate.acknowledgement().sequence(),
        cancellation.acknowledgement().sequence()
    );
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before + 1,
        "duplicate cancel acknowledgement must not republish"
    );
    let result = queued.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    let checkpoint = result.checkpoint();
    let root = checkpoint
        .ledger()
        .operations()
        .into_iter()
        .find(|record| {
            matches!(
                record.kind(),
                DurableOperationKind::Command {
                    turn_id: Some(turn_id)
                } if *turn_id == queued_turn_id
            ) && record.phase_count() > 1
        })
        .ok_or("queued root operation was not retained")?;
    let terminal = match root
        .operation()
        .as_command()
        .map(|command| command.phases.last())
    {
        Some(Some(CommandPhase::Closed(CommandReport::Terminal(terminal)))) => Some(terminal),
        _ => None,
    }
    .ok_or("queued root omitted canonical cancellation evidence")?;
    assert_eq!(terminal.command_id, queued_root_id.as_str());
    assert_eq!(terminal.turn_id, queued_turn_id);
    assert!(matches!(
        terminal.outcome,
        DurableTerminalOutcome::Cancelled(_)
    ));
    let cancel_operation = checkpoint
        .ledger()
        .operations()
        .into_iter()
        .find(|record| {
            record.phase_count() == 1
                && record.is_folded()
                && checkpoint
                    .ledger()
                    .operation_command(record)
                    .map(DurableCommandRecord::effect)
                    .is_some_and(|effect| {
                        matches!(effect, DurableActorCommandEffect::CancelRequested)
                    })
        })
        .ok_or("atomic cancel operation was not finalized")?;
    assert!(matches!(
        cancel_operation.kind(),
        DurableOperationKind::Command {
            turn_id: Some(turn_id)
        } if *turn_id == queued_turn_id
    ));
    let replacement = agent
        .start(CommandId::new("atomic-cancel:replacement")?, "replacement")
        .await?;
    assert!(
        replacement.turn().is_some(),
        "cancelled slot was not reusable"
    );
    agent.shutdown().await?;
    let active_result = active.result().await?;
    assert!(matches!(
        active_result.outcome(),
        TurnResultOutcome::Cancelled(_)
    ));
    assert!(joined.load(Ordering::Acquire));
    Ok(())
}

#[tokio::test]
async fn terminal_checkpoint_failure_returns_exact_recovery_required_authority() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let semantic_store: Arc<dyn RowStore> = store.clone();
    let sessions = DurableSessionRuntime::current(semantic_store, RuntimeDurability::Required)?;
    let model = artifact_test_model(0, 9_800)?;
    let agent = sessions
        .create(
            "create:terminal-publication-failure",
            durable_artifact_test_builder(workspace, Arc::clone(&model)),
        )
        .await?;
    store.fail_quiescent_terminal();
    let turn = agent.prompt("terminal publication fails").await?;
    let shared = Arc::clone(&turn.control.shared);
    let result = turn.result().await?;
    assert!(matches!(
        result.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    assert!(result.recovery_operation().is_some());
    assert_eq!(shared.published_result_count(), 1);
    let checkpoint = agent.checkpoint();
    assert_eq!(result.checkpoint_id(), checkpoint.id());
    assert!(matches!(
        checkpoint.lifecycle(),
        RuntimeLifecycle::Working { .. }
    ));
    assert!(
        checkpoint
            .ledger()
            .operations()
            .into_iter()
            .any(LedgerOperation::completed)
    );
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    let _ = agent.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn required_durable_refusal_discards_proposed_tool_and_reopens_for_next_turn() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let mut model = artifact_test_model(0, 98_750)?;
    let fixture = Arc::get_mut(&mut model).ok_or("exclusive fixture")?;
    fixture.empty_refusal = true;
    fixture.response_provenance = true;
    fixture.tool_call_on = Some(0);
    let agent = sessions
        .create(
            "create:empty-refusal",
            durable_artifact_test_builder(workspace.clone(), model.clone()),
        )
        .await?;
    let command = CommandId::new("empty-refusal:root")?;
    let result = agent
        .start(command.clone(), "synthetic refusal request")
        .await?
        .into_turn()
        .ok_or("new turn")?
        .result()
        .await?;
    let TurnResultOutcome::Completed(response) = result.outcome() else {
        return Err("refusal did not complete".into());
    };
    assert_eq!(response.finish().reason(), FinishReason::Refusal);
    assert_eq!(response.output(), []);
    assert_eq!(result.tool_calls(), 0);
    assert_exact_terminal_result(&result, &command)?;
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    let source = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    assert_eq!(agent.checkpoint().canonical().history().item_count(), 1);
    assert!(
        agent
            .checkpoint()
            .canonical()
            .history()
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .all(|item| item.actor() == Actor::User)
    );
    agent.shutdown().await?;
    let reopened_model = provenance_test_model(98_800, false)?;
    let DurableRuntimeOpen::Opened(opened) = sessions
        .open(
            "open:empty-refusal",
            source,
            durable_artifact_test_builder(workspace, reopened_model.clone()),
        )
        .await?
    else {
        return Err("empty refusal should reopen normally".into());
    };
    let duplicate = opened
        .start(command.clone(), "synthetic refusal request")
        .await?;
    assert!(duplicate.turn().is_none());
    let restored = duplicate
        .into_result()
        .ok_or("restored terminal")?
        .result()
        .await?;
    let TurnResultOutcome::Completed(restored_response) = restored.outcome() else {
        return Err("refusal terminal was not restored".into());
    };
    assert_eq!(restored_response, response);
    assert_eq!(restored.turn_id(), result.turn_id());
    assert_exact_terminal_result(&restored, &command)?;
    assert_eq!(reopened_model.calls.load(Ordering::Acquire), 0);
    assert_eq!(
        opened.checkpoint().canonical().history(),
        result.checkpoint().canonical().history()
    );
    let next = opened
        .prompt("new explicit request")
        .await?
        .result()
        .await?;
    assert!(matches!(next.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(reopened_model.calls.load(Ordering::Acquire), 1);
    assert!(
        lock_mutex(&reopened_model.observed_provenance)
            .iter()
            .all(|(_, context)| context.previous_response_metadata().is_none())
    );
    assert!(
        next.checkpoint()
            .canonical()
            .history()
            .segments()
            .iter()
            .flat_map(HistorySegment::items)
            .flat_map(ConversationItem::blocks)
            .all(|block| {
                !matches!(
                    block,
                    ContentBlock::ToolCall(_) | ContentBlock::ToolResult(_)
                )
            })
    );
    opened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn terminal_publication_recovery_folds_once_recovers_lost_ack_and_restores_result()
-> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let semantic_store: Arc<dyn RowStore> = store.clone();
    let sink = Arc::new(RecordingTelemetrySink {
        observations: Mutex::new(Vec::new()),
    });
    let telemetry = Arc::new(TelemetryEmitter::enabled(sink.clone()));
    let sessions = DurableSessionRuntime::current(semantic_store, RuntimeDurability::Required)?;
    let command_id = CommandId::new("terminal-recovery:root")?;
    let model = artifact_test_model(0, 9_850)?;
    let agent = sessions
        .create(
            "create:terminal-recovery",
            durable_artifact_test_builder(Arc::clone(&workspace), Arc::clone(&model))
                .telemetry(Arc::clone(&telemetry)),
        )
        .await?;
    store.fail_quiescent_terminal();
    let turn = agent
        .start(command_id.clone(), "recover exact terminal")
        .await?
        .into_turn()
        .ok_or("new terminal-recovery command was treated as duplicate")?;
    let turn_id = turn.id();
    let recovery_required = turn.result().await?;
    assert!(matches!(
        recovery_required.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    assert!(recovery_required.recovery_operation().is_some());
    let checkpoint = agent.checkpoint();
    assert_eq!(recovery_required.checkpoint_id(), checkpoint.id());
    let source = DurableSessionAddress::new(agent.session_id(), agent.branch_id(), checkpoint.id());
    assert!(matches!(
        checkpoint.lifecycle(),
        RuntimeLifecycle::Working {
            recovery_phase: WorkingRecoveryPhase::Finalization,
            ..
        }
    ));
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    let _ = agent.shutdown().await;
    lock_mutex(&sink.observations).clear();

    let commits_before_recovery = store.commit_calls.load(Ordering::Acquire);
    let accepted_before_recovery = lock_mutex(&store.state).changes.len();
    let invalid = sessions
        .open(
            "open:terminal-recovery-invalid-runtime",
            source,
            durable_artifact_test_builder(Arc::clone(&workspace), artifact_test_model(0, 9_875)?)
                .config(AgentConfig::default().with_prompt_queue_capacity(0)),
        )
        .await
        .expect_err("invalid reconstructed runtime unexpectedly opened");
    assert_eq!(invalid.kind(), AgentErrorKind::InvalidInput);
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before_recovery,
        "failed runtime reconstruction must not publish terminal recovery"
    );
    store.lose_commit_ack_on(commits_before_recovery.saturating_add(1));
    let reopening_model = artifact_test_model(0, 9_900)?;
    let opened = sessions
        .open(
            "open:terminal-recovery",
            source,
            durable_artifact_test_builder(workspace, Arc::clone(&reopening_model))
                .telemetry(telemetry),
        )
        .await?;
    let DurableRuntimeOpen::Opened(opened) = opened else {
        return Err("checkpoint-contained terminal evidence was not recovered".into());
    };
    {
        let observations = lock_mutex(&sink.observations);
        assert!(
            observations.iter().any(|observation| {
                matches!(
                    observation.kind(),
                    TelemetryObservationKind::DurabilityAttemptFinished { .. }
                )
            }),
            "local terminal recovery missing DurabilityAttemptFinished"
        );
        assert!(
            observations.iter().any(|observation| {
                matches!(
                    observation.kind(),
                    TelemetryObservationKind::DurabilityFinished {
                        status: TelemetryTerminalStatus::Completed,
                        ..
                    }
                )
            }),
            "local terminal recovery missing DurabilityFinished"
        );
    }
    assert!(matches!(
        opened.checkpoint().lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    assert_eq!(
        opened.checkpoint().topology().parent_checkpoint_id,
        Some(source.checkpoint_id())
    );
    assert_eq!(store.lost_commit_acks.load(Ordering::Acquire), 1);
    assert_eq!(reopening_model.calls.load(Ordering::Acquire), 0);

    for _ in 0..2 {
        let duplicate = opened
            .start(command_id.clone(), "recover exact terminal")
            .await?;
        assert!(duplicate.turn().is_none());
        let restored = duplicate
            .into_result()
            .ok_or("duplicate omitted restored terminal authority")?
            .result()
            .await?;
        assert!(matches!(
            restored.outcome(),
            TurnResultOutcome::Completed(_)
        ));
        assert_eq!(restored.turn_id(), turn_id);
        assert_eq!(restored.checkpoint_id(), opened.checkpoint().id());
    }
    assert_eq!(reopening_model.calls.load(Ordering::Acquire), 0);
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before_recovery + 2,
        "the lost acknowledgement requires one idempotent retry"
    );
    assert_eq!(
        lock_mutex(&store.state).changes.len(),
        accepted_before_recovery + 1,
        "terminal restoration or duplicate lookup published more than one successor"
    );
    opened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn active_dependency_panic_without_terminal_commit_reports_error() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store: Arc<dyn RowStore> = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            9_810,
            false,
        )
        .with_panicking_call(),
    );
    let agent = sessions
        .create(
            "create:active-owner-panic",
            durable_artifact_test_builder(workspace, model),
        )
        .await?;
    let command_id = CommandId::new("active-owner-panic:root")?;
    let turn = agent
        .start(command_id.clone(), "panic while active")
        .await?
        .into_turn()
        .ok_or("panicking root was not admitted")?;
    let shared = Arc::clone(&turn.control.shared);
    let result = turn.result().await?;
    assert!(matches!(
        result.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    assert!(result.recovery_operation().is_some());
    assert_eq!(result.checkpoint_id(), agent.checkpoint().id());
    assert_eq!(shared.published_result_count(), 1);
    let _ = agent.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn shutdown_publication_faults_retry_the_exact_committed_terminal_once() -> TestResult {
    for fault in 1..=3 {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let store: Arc<dyn RowStore> = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
        let descriptor = durable_test_descriptor("test.route")?;
        let model = Arc::new(
            ArtifactModel::new(
                descriptor.clone(),
                artifact_authority(&descriptor, 1)?,
                0,
                9_830 + u128::from(fault),
                false,
            )
            .with_joined_cancellation(Arc::new(AtomicBool::new(false))),
        );
        let agent = sessions
            .create(
                "create:active-publication-fault",
                durable_artifact_test_builder(workspace, Arc::clone(&model)),
            )
            .await?;
        let command_id = CommandId::new(format!("shutdown-publication-fault:{fault}"))?;
        let turn = agent
            .start(
                command_id.clone(),
                format!("hold for publication fault {fault}"),
            )
            .await?
            .into_turn()
            .ok_or("publication-fault root was not admitted")?;
        let shared = Arc::clone(&turn.control.shared);
        // A liveness bound only: generous, so load never trips it.
        tokio::time::timeout(Duration::from_secs(30), async {
            while model.calls.load(Ordering::Acquire) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await?;
        shared.inject_terminal_fault(fault);
        let _ = agent.shutdown().await;
        let result = turn.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
        assert_exact_terminal_result(&result, &command_id)?;
        assert_eq!(shared.published_result_count(), 1);
        assert!(shared.has_published_result() && shared.is_terminal());
    }
    Ok(())
}
