//! The live owner's mid-turn prune keep-rules.

use super::*;

#[tokio::test(start_paused = true)]
async fn the_owner_never_prunes_while_a_paid_fold_awaits_its_receipt() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = scheduled_tool_group_fence_builder(
        workspace,
        true,
        97_100,
        900_000,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = runtime.create("create:prune-window", builder).await?;
    for prompt in ["older replaceable intent", "latest protected intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    // Call 3 is the tool-group fence's paid fold: its workflow and provider
    // operations are durable, its receipt is not.
    let release = Arc::new(Notify::new());
    *lock_mutex(&model.held_call_release) = Some(Arc::clone(&release));
    model.held_call.store(3, Ordering::Release);
    let turn = agent.prompt("tool then scheduled compaction").await?;
    tokio::time::timeout(Duration::from_secs(5), model.held_call_started.notified()).await?;

    let head = agent.checkpoint();
    assert!(matches!(head.lifecycle(), RuntimeLifecycle::Working { .. }));
    assert!(head.ledger().operations().into_iter().any(|record| {
        matches!(record.kind(), DurableOperationKind::Compaction { .. })
            && !matches!(record.state(), DurableOperationState::Finalized(_))
    }));
    assert!(!crate::runtime::history_prunable_at(&head));
    let prunes = lock_mutex(&store.prune_log).len();

    release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(30), turn.result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    // Nothing was pruned inside the fold's window; with its receipt
    // committed, its turn's later heads are prunable again.
    let accepted = lock_mutex(&store.accepted_commits).clone();
    assert!(
        lock_mutex(&store.prune_log)[prunes..]
            .iter()
            .all(|prune| accepted
                .iter()
                .any(|(driver, _)| driver.id() == prune.expected.checkpoint
                    && crate::runtime::history_prunable_at(driver))),
        "a mid-turn prune ran while a session workflow was unfinalized"
    );
    assert!(crate::runtime::history_prunable_at(&agent.checkpoint()));
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn mid_turn_prunes_keep_exactly_the_four_latest_terminal_checkpoints() -> TestResult {
    const SHORT_TURNS: usize = 6;
    const TOOL_ROUNDS: usize = 24;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    // Calls 0-5 answer the short turns; the long turn's calls then probe.
    let rounds = (SHORT_TURNS..SHORT_TURNS + TOOL_ROUNDS).collect::<Vec<_>>();
    let (builder, _model) = placeholder_fixture(
        workspace,
        0x5702_0000,
        500_000_000,
        &[64; TOOL_ROUNDS],
        &rounds,
        false,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = runtime
        .create(
            "create:prune-terminal-window",
            builder.config(AgentConfig::default().with_max_model_rounds(TOOL_ROUNDS + 1)),
        )
        .await?;
    let mut terminals = Vec::new();
    for prompt in 0..SHORT_TURNS {
        let result = agent
            .prompt(format!("short turn {prompt}"))
            .await?
            .result()
            .await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
        terminals.push(result.checkpoint_id());
    }
    let window = crate::runtime::checkpoint_retained_history(&agent.checkpoint());
    assert_eq!(
        window,
        terminals[SHORT_TURNS - 4..]
            .iter()
            .copied()
            .collect::<BTreeSet<_>>(),
        "the terminal window is the four latest root results"
    );
    let result = agent.prompt("probe repeatedly").await?.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.model_rounds(), TOOL_ROUNDS + 1);
    let log = lock_mutex(&store.prune_log).clone();
    let accepted = lock_mutex(&store.accepted_commits).clone();
    assert!(
        log.iter().any(|prune| accepted
            .iter()
            .any(|(driver, _)| driver.id() == prune.expected.checkpoint
                && driver.open_root().is_some())),
        "the long turn pruned between rounds"
    );
    for id in window {
        let seq = lock_mutex(&store.state).commits[&id].seq;
        assert!(
            lock_mutex(&store.state)
                .changes
                .iter()
                .any(|(at, _, rows)| *at == seq
                    && rows.iter().any(|row| matches!(
                        row,
                        crate::session::rows::RowDelta::CloseRoot { .. }
                    )))
        );
    }
    agent.shutdown().await?;
    Ok(())
}
