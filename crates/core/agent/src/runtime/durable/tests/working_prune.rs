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
        matches!(record.kind(), DurableOperationKind::Compaction { .. }) && !record.is_folded()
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
    // The live ledger is what a reopen rebuilds: the closed turn keeps only
    // the rounds its close retained, and none of its calls.
    let live = agent.checkpoint();
    let reopened = DriverState::from_rows(&lock_mutex(&store.state).live.clone().ok_or("rows")?)?;
    let closed_turn = |state: &DriverState| -> (Vec<LedgerOperation>, Vec<LedgerOperation>) {
        state
            .ledger()
            .operations()
            .into_iter()
            .filter(|record| {
                record.operation().as_attempt().is_some() || record.operation().as_call().is_some()
            })
            .cloned()
            .partition(|record| record.operation().as_attempt().is_some())
    };
    let ids = |records: &[LedgerOperation]| {
        records
            .iter()
            .map(LedgerOperation::operation_id)
            .collect::<Vec<_>>()
    };
    assert!(
        lock_mutex(&store.accepted_commits)
            .iter()
            .any(|(driver, _)| !closed_turn(driver).1.is_empty()),
        "the long turn recorded no calls"
    );
    let (live_attempts, live_calls) = closed_turn(&live);
    let (reopened_attempts, reopened_calls) = closed_turn(&reopened);
    assert!(
        (1..TOOL_ROUNDS).contains(&live_attempts.len()),
        "the close kept {} attempts",
        live_attempts.len()
    );
    assert!(
        live_attempts == reopened_attempts,
        "live attempts {:?} differ from reopened {:?}",
        ids(&live_attempts),
        ids(&reopened_attempts)
    );
    assert!(
        live_calls.is_empty() && reopened_calls.is_empty(),
        "the close kept calls: live {:?}, reopened {:?}",
        ids(&live_calls),
        ids(&reopened_calls)
    );
    let (live_all, reopened_all) = (live.ledger().operations(), reopened.ledger().operations());
    assert!(
        live_all == reopened_all,
        "live operations {:?} differ from reopened {:?}",
        live_all
            .iter()
            .map(|record| record.operation_id())
            .collect::<Vec<_>>(),
        reopened_all
            .iter()
            .map(|record| record.operation_id())
            .collect::<Vec<_>>()
    );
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
