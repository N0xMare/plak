use super::*;

// The first sweep leaves a recency margin and needs a full batch below it.
const FIRST_SWEEP: u64 = 64 + 64;

#[tokio::test]
async fn ready_start_is_admitted_before_blocked_idle_retention() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    store
        .block_terminal_at_seq
        .store(FIRST_SWEEP, Ordering::Release);
    store.block_prune.store(true, Ordering::Release);
    let agent = telemetry_durability_test_agent(
        store.clone(),
        Arc::new(TelemetryEmitter::disabled()),
        workspace,
    )
    .await?;
    let terminal = loop {
        let turn = agent.prompt("reach the retention horizon").await?;
        tokio::select! {
            result = turn.result.clone().result() => {
                assert!(matches!(result?.outcome(), TurnResultOutcome::Completed(_)));
            }
            () = store.terminal_started.notified() => break turn,
        }
    };
    let (reply, receiver) = tokio::sync::oneshot::channel();
    agent
        .inner
        .controls
        .try_send(crate::ActorControl::Command {
            command: TurnCommand::Start {
                command_id: CommandId::new("retention:ready-start")?,
                input: "start before idle maintenance".into(),
            },
            reply,
        })?;
    store.terminal_release.notify_one();
    assert!(matches!(
        terminal.result().await?.outcome(),
        TurnResultOutcome::Completed(_)
    ));
    let admitted = tokio::select! {
        biased;
        admitted = receiver => admitted?,
        () = store.prune_started.notified() => panic!("prune dispatched before the ready admission commit"),
    };
    assert_eq!(
        admitted.acknowledgement.disposition(),
        CommandAckDisposition::Accepted
    );
    let result = admitted.result.ok_or("result handle")?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    store.prune_started.notified().await;
    assert_eq!(store.prune_calls.load(Ordering::Acquire), 1);
    store.block_prune.store(false, Ordering::Release);
    store.prune_release.notify_one();
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn queued_roots_settle_before_blocked_idle_retention() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    store.block_prune.store(true, Ordering::Release);
    let model = artifact_test_model(0, 99_020)?;
    let release = Arc::new(Notify::new());
    *lock_mutex(&model.held_call_release) = Some(release.clone());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:idle-retention",
            durable_artifact_test_builder(workspace, model.clone()),
        )
        .await?;
    while agent.checkpoint().topology().branch_revision < FIRST_SWEEP / 2 {
        let result = agent
            .prompt("build a retained prefix")
            .await?
            .result()
            .await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    model
        .held_call
        .store(model.calls.load(Ordering::Acquire), Ordering::Release);
    let mut turns = vec![agent.prompt("hold the first turn").await?];
    model.held_call_started.notified().await;
    for round in 0..16 {
        let submission = agent
            .start(CommandId::new(format!("queued:{round}"))?, "next turn")
            .await?;
        assert_eq!(
            submission.acknowledgement().disposition(),
            CommandAckDisposition::Accepted
        );
        turns.push(submission.into_turn().ok_or("turn")?);
    }
    release.notify_one();
    for turn in turns {
        let result = tokio::select! {
            biased;
            result = turn.result() => result?,
            () = store.prune_started.notified() => panic!("retention ran ahead of admitted roots"),
        };
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    store.prune_started.notified().await;
    assert_eq!(store.prune_calls.load(Ordering::Acquire), 1);
    store.block_prune.store(false, Ordering::Release);
    store.prune_release.notify_one();
    assert!(matches!(
        agent
            .prompt("after retention")
            .await?
            .result()
            .await?
            .outcome(),
        TurnResultOutcome::Completed(_)
    ));
    agent.shutdown().await?;
    Ok(())
}

/// A stop that lands while the terminal commit is in flight, before the
/// driver is idle again, still gets the retention that terminal makes due.
#[tokio::test]
async fn stop_during_the_terminal_commit_still_runs_due_retention() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    store
        .block_terminal_at_seq
        .store(FIRST_SWEEP, Ordering::Release);
    let agent = telemetry_durability_test_agent(
        store.clone(),
        Arc::new(TelemetryEmitter::disabled()),
        workspace,
    )
    .await?;
    let terminal = loop {
        let turn = agent.prompt("reach the retention horizon").await?;
        tokio::select! {
            result = turn.result.clone().result() => {
                assert!(matches!(result?.outcome(), TurnResultOutcome::Completed(_)));
            }
            () = store.terminal_started.notified() => break turn,
        }
    };
    agent.inner.shutdown.cancel();
    store.terminal_release.notify_one();
    assert!(matches!(
        terminal.result().await?.outcome(),
        TurnResultOutcome::Completed(_)
    ));
    agent.shutdown().await?;
    assert_eq!(
        store.prune_calls.load(Ordering::Acquire),
        1,
        "the stop skipped the retention the last terminal made due"
    );
    Ok(())
}

/// A stop whose queue settlement gates recovery (a queued root's cancel
/// commit fails) writes nothing more: it skips the due retention.
#[tokio::test]
async fn stop_gated_while_settling_the_queue_skips_due_retention() -> TestResult {
    // Enough history that the Working head's prune would reach the store.
    const PRE_TURNS: usize = 12;
    // The 15th queued root holds at its model call when the stop lands.
    const HELD_CALL: usize = 14;
    // Commits halt after the active turn's cancel terminal.
    const HALT_AFTER: usize = 2;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let model = artifact_test_model(0, 99_020)?;
    let release = Arc::new(Notify::new());
    *lock_mutex(&model.held_call_release) = Some(release.clone());
    model.held_call.store(PRE_TURNS, Ordering::Release);
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:idle-retention",
            durable_artifact_test_builder(workspace, model.clone()),
        )
        .await?;
    store.fail_prune.store(true, Ordering::Release);
    for _ in 0..PRE_TURNS {
        let result = agent.prompt("lengthen history").await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let mut turns = vec![agent.prompt("hold the first turn").await?];
    model.held_call_started.notified().await;
    for round in 0..16 {
        let submission = agent
            .start(CommandId::new(format!("queued:{round}"))?, "next turn")
            .await?;
        turns.push(submission.into_turn().ok_or("turn")?);
    }
    model
        .held_call
        .store(PRE_TURNS + HELD_CALL, Ordering::Release);
    store.fail_prune.store(false, Ordering::Release);
    release.notify_one();
    tokio::time::timeout(Duration::from_secs(30), model.held_call_started.notified())
        .await
        .map_err(|_| "no later call held")?;
    let accepted = lock_mutex(&store.state).changes.len();
    let prunes_before = store.prune_calls.load(Ordering::Acquire);
    store
        .halt_after_accepted_commit
        .store(accepted + HALT_AFTER, Ordering::Release);
    agent.inner.shutdown.cancel();
    release.notify_one();
    let mut outcomes = Vec::new();
    for turn in turns {
        outcomes.push(turn.result().await?.outcome().clone());
    }
    let _ = agent.shutdown().await;
    // The active turn, the first that did not complete, must settle as
    // Cancelled, so the gate came from a queued root's cancel inside
    // `cancel_queued`, not from the active turn's own terminal.
    let stopped = outcomes
        .iter()
        .position(|outcome| !matches!(outcome, TurnResultOutcome::Completed(_)))
        .ok_or("no turn was stopped")?;
    assert!(
        matches!(outcomes[stopped], TurnResultOutcome::Cancelled(_)),
        "the active turn did not settle as Cancelled"
    );
    assert!(
        outcomes[stopped + 1..]
            .iter()
            .any(|outcome| matches!(outcome, TurnResultOutcome::RecoveryRequired(_))),
        "no queued root gated recovery after the active turn"
    );
    assert_eq!(
        store.prune_calls.load(Ordering::Acquire),
        prunes_before,
        "a recovery-gated stop pruned"
    );
    Ok(())
}
