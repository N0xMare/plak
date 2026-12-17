use super::*;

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
        let semantic_store: Arc<dyn RowStore> = store.clone();
        let sessions = DurableSessionRuntime::current(semantic_store, RuntimeDurability::Required)?
            .with_store_timeouts(Duration::from_millis(100), Duration::from_millis(25))?;
        let (agent, source) = seeded_compaction_source(
            &sessions,
            Arc::clone(&workspace),
            "create:definite-provider-failure",
            90_500,
        )
        .await?;
        let source_checkpoint = agent.checkpoint();
        let operation_id = "compact:definite-provider-failure";
        let (builder, model) = recovery_compaction_fixture(
            Arc::clone(&workspace),
            plakous_test_support::ScriptedRecoveryState::new(),
            CompactionFixtureOutcome::AmbiguousFailure(ModelError::new(kind, message)),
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
            working.canonical().history(),
            source_checkpoint.canonical().history()
        );
        assert!(store.open(source.session_id).await?.open_root.is_none());
        agent.shutdown().await?;
    }
    Ok(())
}
