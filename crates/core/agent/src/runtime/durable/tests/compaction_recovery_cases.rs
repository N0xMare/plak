use super::*;

#[tokio::test]
async fn compaction_recovery_from_completed_checkpoint_is_exact_receipted_and_not_redispatched()
-> TestResult {
    for large in [false, true] {
        Box::pin(completed_compaction_recovery_case(large)).await?;
    }
    Ok(())
}

async fn completed_compaction_recovery_case(large: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let semantic_store: Arc<dyn SessionStore> = store.clone();
    let sessions = DurableSessionRuntime::current(
        semantic_store,
        RuntimeDurability::Required,
        NonZeroU64::new(30).ok_or("nonzero lease")?,
    )?;
    let prompts = if large {
        // Just over the former 4 MiB component limit, in five distinct intents.
        let mut prompts = (0..5)
            .map(|index| format!("closed intent {index}: {}", "x".repeat(850_000)))
            .collect::<Vec<_>>();
        prompts.push("latest protected intent".to_owned());
        prompts
    } else {
        vec![
            "older replaceable intent".to_owned(),
            "latest protected intent".to_owned(),
        ]
    };
    let (agent, source) = seeded_compaction_source_with_prompts(
        &sessions,
        Arc::clone(&workspace),
        "create:compaction-completed-cut",
        90_000,
        &prompts,
    )
    .await?;
    let operation_id = "compact:completed-cut";
    let identity = DurableCompactionIdentity::new(operation_id, source)?;
    let recovery = plakous_test_support::ScriptedRecoveryState::new();
    let (builder, live_model) = recovery_compaction_fixture(
        Arc::clone(&workspace),
        recovery.clone(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    store.halt_after_checkpoint(identity.completed_checkpoint);
    let outcome = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            operation_id.to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Manual,
            builder,
        ))
        .await
        .map_err(|_| "compaction endpoint rejected exact source")?;
    assert!(matches!(
        outcome,
        AgentCompactSessionOutcome::RecoveryRequired { checkpoint, .. }
            if checkpoint == identity.completed_checkpoint
    ));
    let completed = {
        let state = lock_mutex(&store.state);
        state
            .stored_commits
            .get(&identity.completed_checkpoint)
            .cloned()
            .ok_or("completed checkpoint was not durably published")?
    };
    let operations = decode_paid_compaction_operations(completed.checkpoint(), identity)?;
    if large {
        let request = completed
            .checkpoint()
            .manifest()
            .ledger()
            .operations()
            .into_iter()
            .find(|record| record.operation_id() == operations.compaction.0)
            .ok_or("large compaction request missing")?;
        assert!(request.request().bytes().len() > 4 * 1024 * 1024);
        assert_eq!(
            serde_json::to_vec(&operations.request)?,
            request.request().bytes()
        );
        // Cold graph reconstruction must preserve the complete paid input,
        // rather than silently truncating it to the former component limit.
        let bundle = RuntimeCheckpointCodec::bundle(completed.checkpoint(), None)?;
        let cold = crate::CheckpointObjectBundle::from_store(
            bundle.checkpoint_id(),
            bundle.checkpoint_integrity(),
            bundle.root(),
            bundle.objects().to_vec(),
        )?;
        assert_eq!(
            cold.validated_checkpoint()?.as_ref(),
            completed.checkpoint().as_ref()
        );
    }
    let response = completed
        .checkpoint()
        .manifest()
        .ledger()
        .operations()
        .into_iter()
        .find(|record| record.operation_id() == operations.provider.0)
        .and_then(|record| match record.state() {
            DurableOperationState::Completed(evidence) => {
                serde_json::from_slice::<ModelResponse>(evidence.bytes()).ok()
            }
            _ => None,
        })
        .ok_or("completed checkpoint omitted exact provider response")?;
    let recovery_request = operations.prepared.recovery_request()?;
    assert_eq!(recovery.start_count(&recovery_request), 1);
    assert_eq!(live_model.starts.load(Ordering::Acquire), 1);
    assert_eq!(live_model.recover_calls.load(Ordering::Acquire), 0);

    let live_fold = build_compaction_success_fold(
        completed.checkpoint().manifest(),
        identity,
        operations.compaction,
        operations.provider,
        &operations.request,
        &operations.prepared,
        &response,
        live_model.clone(),
        &operations.request.provider_configuration,
        &FixedClock::new(Timestamp::new(10, 0)?),
        Duration::from_secs(1),
    )
    .await;
    let Ok(CompactionSuccessFold {
        history: live_history,
        ledger: live_ledger,
        context: live_context,
        ..
    }) = live_fold
    else {
        return Err("live success fold was unavailable".into());
    };
    let source_affinity = completed
        .checkpoint()
        .manifest()
        .canonical()
        .context()
        .affinity();
    assert_eq!(live_context.affinity(), source_affinity);
    let restart_state =
        plakous_test_support::ScriptedRecoveryState::from_snapshot(&recovery.snapshot()?)?;
    let (restart_builder, restart_model) = recovery_compaction_fixture(
        Arc::clone(&workspace),
        restart_state.clone(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let restart_fold = build_compaction_success_fold(
        completed.checkpoint().manifest(),
        identity,
        operations.compaction,
        operations.provider,
        &operations.request,
        &operations.prepared,
        &response,
        restart_model.clone(),
        &operations.request.provider_configuration,
        &FixedClock::new(Timestamp::new(10, 0)?),
        Duration::from_secs(1),
    )
    .await;
    let Ok(CompactionSuccessFold {
        history: restart_history,
        ledger: restart_ledger,
        context: restart_context,
        ..
    }) = restart_fold
    else {
        return Err("restart success fold was unavailable".into());
    };
    assert_eq!(
        serde_json::to_vec(&live_history)?,
        serde_json::to_vec(&restart_history)?,
        "live and restart history bytes must be identical",
    );
    let live_ledger_bytes = live_ledger
        .operations()
        .into_iter()
        .map(crate::manifest::encode_bundle_operation_record)
        .collect::<Result<Vec<_>, _>>()?;
    let restart_ledger_bytes = restart_ledger
        .operations()
        .into_iter()
        .map(crate::manifest::encode_bundle_operation_record)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        live_ledger_bytes, restart_ledger_bytes,
        "live and restart ledger/evidence bytes must be identical",
    );
    assert_eq!(
        live_context.encode()?,
        restart_context.encode()?,
        "live and restart context bytes must be identical",
    );

    agent.shutdown().await?;
    store.resume_commits();
    store.expire_active_lease();
    let commits_before = store.commit_calls.load(Ordering::Acquire);
    let recovered =
        Box::pin(sessions.recover_compaction(operation_id, source, restart_builder)).await?;
    assert_eq!(
        recovered,
        DurableCompactionRecoveryOutcome::Compacted {
            source,
            target: DurableSessionAddress::new(
                source.session_id,
                source.branch_id,
                identity.success_checkpoint,
            ),
        }
    );
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before.saturating_add(1),
        "completed phase was published twice during restart",
    );
    assert_eq!(restart_model.recover_calls.load(Ordering::Acquire), 0);
    assert_eq!(restart_model.starts.load(Ordering::Acquire), 0);
    assert_eq!(restart_state.start_count(&recovery_request), 1);
    let success = {
        let state = lock_mutex(&store.state);
        state
            .stored_commits
            .get(&identity.success_checkpoint)
            .cloned()
            .ok_or("success checkpoint was not published")?
    };
    assert_eq!(
        success.checkpoint().manifest().canonical().history(),
        &live_history
    );
    assert_eq!(success.checkpoint().manifest().ledger(), &live_ledger);
    assert_eq!(
        success.checkpoint().manifest().canonical().context(),
        &live_context
    );
    // A recovered successor starts unanchored, like a live one: the driver
    // that next opens it seeds its anchor from this state.
    assert_eq!(
        success
            .checkpoint()
            .manifest()
            .canonical()
            .context()
            .occupancy_anchor(),
        None
    );
    assert_eq!(
        success
            .checkpoint()
            .manifest()
            .topology()
            .parent_checkpoint_id,
        Some(identity.completed_checkpoint),
    );

    let commits_before_repeat = store.commit_calls.load(Ordering::Acquire);
    let (repeat_builder, repeat_model) = recovery_compaction_fixture(
        workspace,
        restart_state.clone(),
        CompactionFixtureOutcome::Summary,
        None,
    )?;
    let repeated =
        Box::pin(sessions.recover_compaction(operation_id, source, repeat_builder)).await?;
    assert_eq!(repeated, recovered);
    assert_eq!(
        sessions.abandon_compaction(operation_id, source).await?,
        recovered,
        "quiescent success winner was not returned exactly to abandonment",
    );
    assert_eq!(
        store.commit_calls.load(Ordering::Acquire),
        commits_before_repeat,
    );
    assert_eq!(repeat_model.starts.load(Ordering::Acquire), 0);
    assert_eq!(repeat_model.recover_calls.load(Ordering::Acquire), 0);
    assert_eq!(restart_state.start_count(&recovery_request), 1);
    Ok(())
}

#[tokio::test]
async fn a_definite_provider_failure_fails_the_compaction_without_fencing_the_session() -> TestResult
{
    for (kind, message) in [
        (
            ModelErrorKind::Timeout,
            "Responses operation deadline elapsed; no authoritative completion received; \
             observed_phase=Unknown observed_events=4 elapsed_ms=33895",
        ),
        (
            ModelErrorKind::RateLimited,
            "provider rate limited the compaction",
        ),
        (ModelErrorKind::Unavailable, "provider was overloaded"),
        (
            ModelErrorKind::ContextLimit,
            "provider refused the dispatched fold because its input exceeded context capacity",
        ),
    ] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let store = Arc::new(TestCreateStore::default());
        let semantic_store: Arc<dyn SessionStore> = store.clone();
        let sessions = DurableSessionRuntime::current(
            semantic_store,
            RuntimeDurability::Required,
            NonZeroU64::new(30).ok_or("nonzero lease")?,
        )?
        .with_store_timeouts(Duration::from_millis(100), Duration::from_millis(25))?;
        let (agent, source) = seeded_compaction_source(
            &sessions,
            Arc::clone(&workspace),
            "create:definite-provider-failure",
            90_500,
        )
        .await?;
        let source_checkpoint = store.load_checkpoint(source.checkpoint_id).await?;
        let operation_id = "compact:definite-provider-failure";
        let identity = DurableCompactionIdentity::new(operation_id, source)?;
        let (builder, model) = recovery_compaction_fixture(
            Arc::clone(&workspace),
            plakous_test_support::ScriptedRecoveryState::new(),
            CompactionFixtureOutcome::AmbiguousFailure(ModelError::new(kind, message)),
            None,
        )?;
        let outcome = agent
            .session_endpoint()
            .compact_session(AgentCompactSessionRequest::new(
                operation_id.to_owned(),
                source.session_id,
                source.branch_id,
                source.checkpoint_id,
                AgentCompactionReason::Manual,
                builder,
            ))
            .await
            .map_err(|_| "compaction endpoint rejected its exact source")?;

        assert!(
            matches!(
                outcome,
                AgentCompactSessionOutcome::Failed { usage: None, .. }
            ),
            "{kind:?} fenced the session instead of failing the compaction: {outcome:?}"
        );
        assert_eq!(model.starts.load(Ordering::Acquire), 1);
        assert_eq!(model.recover_calls.load(Ordering::Acquire), 0);
        // The canonical history is exactly what it was: nothing was replaced,
        // so there is nothing to recover and the session continues on it.
        let working = agent.checkpoint();
        assert_eq!(
            working.manifest().canonical().history(),
            source_checkpoint
                .checkpoint()
                .manifest()
                .canonical()
                .history()
        );
        let operations = decode_paid_compaction_operations(&working, identity)?;
        for operation in [operations.compaction, operations.provider] {
            assert!(
                !matches!(
                    working
                        .manifest()
                        .ledger()
                        .operations()
                        .into_iter()
                        .find(|record| record.operation_id() == operation.0)
                        .map(DurableOperationRecord::state),
                    Some(DurableOperationState::OutcomeUnknown(_))
                ),
                "{kind:?} left an operation unresolved"
            );
        }
        agent.shutdown().await?;
    }
    Ok(())
}
