use super::*;

#[tokio::test(start_paused = true)]
async fn all_writes_park_beyond_call_deadlines_then_complete_once() -> TestResult {
    for after_model_output in [false, true] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let store = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let model = provenance_test_model(943_000, false)?;
        let agent = sessions
            .create(
                "create:all-writes-full",
                provenance_test_builder(workspace, &model)?,
            )
            .await?;
        let started = tokio::time::Instant::now();
        if after_model_output {
            store
                .full_after_completed_round
                .store(true, Ordering::Release);
            store.remain_full_after_round.store(true, Ordering::Release);
        } else {
            *lock_mutex(&store.full_until) = Some(started + Duration::from_secs(45));
        }
        let turn = agent.prompt("wait for the authoritative writer").await?;
        let control = turn.control();
        if after_model_output {
            store.full_round_refused.notified().await;
            assert_eq!(model.calls.load(Ordering::Acquire), 1);
            *lock_mutex(&store.full_until) = Some(started + Duration::from_secs(45));
            store.full_writes.store(false, Ordering::Release);
            // The outage still holds: the round was refused and the result is
            // not published until the park ends. The pre-model iteration cannot
            // assert that here; prompt() returns only after the timed park, and
            // the terminal may already be published.
            assert_eq!(control.shared.published_result_count(), 0);
        }
        let result = turn.result().await?;
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "{:?}",
            result.outcome()
        );
        assert!(started.elapsed() >= Duration::from_secs(45));
        assert_eq!(control.shared.published_result_count(), 1);
        assert_eq!(model.calls.load(Ordering::Acquire), 1);
        assert_eq!(
            lock_mutex(&store.feed_facts)
                .iter()
                .flatten()
                .filter(|fact| matches!(fact, crate::feed::FeedFact::TurnTerminal { .. }))
                .count(),
            1
        );
        agent.shutdown().await?;
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn operator_cancel_exhausts_a_parked_root_without_fabricating_a_terminal() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let model = provenance_test_model(944_000, false)?;
    let agent = sessions
        .create(
            "create:cancel-full",
            provenance_test_builder(workspace, &model)?,
        )
        .await?;
    store
        .full_after_completed_round
        .store(true, Ordering::Release);
    store.remain_full_after_round.store(true, Ordering::Release);
    let turn = agent.prompt("retain this response").await?;
    store.full_round_refused.notified().await;
    let control = turn.control();
    assert!(agent.storage_unavailable());
    assert_eq!(control.shared.published_result_count(), 0);
    let _ = control.request_cancel().await;
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::RecoveryRequired(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    assert_eq!(control.shared.published_result_count(), 1);
    assert_eq!(
        lock_mutex(&store.feed_facts)
            .iter()
            .flatten()
            .filter(|fact| matches!(fact, crate::feed::FeedFact::TurnTerminal { .. }))
            .count(),
        0
    );
    store.full_writes.store(false, Ordering::Release);
    let _ = agent.shutdown().await;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn storage_full_retains_an_in_flight_tool_result_without_reexecuting_the_tool() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let model = provenance_test_model(941_000, true)?;
    let agent = sessions
        .create(
            "create:tool-storage-outage",
            provenance_test_builder(workspace, &model)?,
        )
        .await?;
    store.full_after_tool_result.store(true, Ordering::Release);
    let turn = agent.prompt("use the probe").await?;
    store.full_round_refused.notified().await;
    assert_eq!(model.calls.load(Ordering::Acquire), 1);
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.tool_calls(), 1);
    assert_eq!(model.calls.load(Ordering::Acquire), 2);
    assert_eq!(store.exact_reads.load(Ordering::Acquire), 0);
    assert_eq!(committed_tool_result_texts(result.checkpoint()).len(), 1);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn storage_full_after_model_output_retries_publication_without_paid_redispatch() -> TestResult
{
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let model = provenance_test_model(940_000, false)?;
    let agent = sessions
        .create(
            "create:storage-outage",
            provenance_test_builder(workspace, &model)?,
        )
        .await?;
    store
        .full_after_completed_round
        .store(true, Ordering::Release);
    let command_id = CommandId::new("root:storage-outage")?;
    let turn = agent
        .command(TurnCommand::Start {
            command_id: command_id.clone(),
            input: "retain the response".into(),
        })
        .await?
        .into_turn()
        .ok_or("admitted root turn")?;
    store.full_round_refused.notified().await;
    store.lose_commit_ack_on.store(
        store.commit_calls.load(Ordering::Acquire) + 1,
        Ordering::Release,
    );
    let requests = model.calls.load(Ordering::Acquire);
    assert_eq!(requests, 1);
    // The publication retry lands the already received model result. The turn
    // remains owned while parked; no reopen or terminal is manufactured.
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(model.calls.load(Ordering::Acquire), requests);
    assert_eq!(store.lost_commit_acks.load(Ordering::Acquire), 1);
    let terminal_count = lock_mutex(&store.feed_facts)
        .iter()
        .flatten()
        .filter(|fact| matches!(fact, crate::feed::FeedFact::TurnTerminal { .. }))
        .count();
    assert_eq!(terminal_count, 1);
    let duplicate = agent
        .command(TurnCommand::Start {
            command_id,
            input: "retain the response".into(),
        })
        .await?;
    assert!(duplicate.acknowledgement().is_accepted());
    assert!(
        duplicate.turn().is_none(),
        "a repeated accept receipt never creates another turn"
    );
    assert_eq!(model.calls.load(Ordering::Acquire), requests);
    agent.shutdown().await?;
    Ok(())
}
