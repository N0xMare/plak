use super::*;

#[tokio::test]
async fn unpaid_admission_refusal_can_fold_after_follow_up_intent_commits() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, model) = placeholder_fixture(
        workspace,
        336_000,
        40_000,
        &[],
        &[],
        false,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    let agent = builder.build()?;
    assert!(matches!(
        agent
            .prompt("protected intent ".repeat(1_000))
            .await?
            .result()
            .await?
            .outcome(),
        TurnResultOutcome::Completed(_)
    ));
    // The ordinary envelope grows, while the summary envelope remains small.
    // Before new intent commits the only turn is protected, so preflight is
    // unpaid and unavailable. The new intent makes the old turn foldable.
    model
        .ordinary_context_overhead
        .store(38_000, Ordering::Release);
    let result = agent
        .prompt("new intent creates a legal cut")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 1);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn long_turn_recurring_failed_paid_folds_have_a_per_turn_cost_cap() -> TestResult {
    recurring_failed_paid_fold_cost_case(false).await
}

#[tokio::test]
async fn long_turn_recurring_nonshrinking_paid_folds_have_a_per_turn_cost_cap() -> TestResult {
    recurring_failed_paid_fold_cost_case(true).await
}

async fn recurring_failed_paid_fold_cost_case(nonshrinking: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let mut bodies = vec![20_000];
    bodies.extend([60_000; 20]);
    bodies.push(2_000);
    let (builder, model) = placeholder_fixture(
        workspace,
        334_000,
        40_000,
        &bodies,
        &(0..bodies.len()).collect::<Vec<_>>(),
        true,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    model.script_tool_rounds_around_compactions();
    if nonshrinking {
        model.make_compaction_success_non_shrinking(100_000);
    } else {
        model.fail_compaction_call();
    }
    let agent = builder.build()?;
    let result = agent
        .prompt("keep reading despite failed summaries")
        .await?
        .result()
        .await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(result.tool_calls(), bodies.len());
    assert_eq!(*lock_mutex(&model.paid_compaction_rounds), [2, 4, 8]);
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 3);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn long_turn_rearms_pressure_after_committed_paid_folds() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let bodies = [20_000, 20_000, 60_000, 20_000, 20_000, 60_000, 2_000];
    let (builder, model) = placeholder_fixture(
        workspace,
        330_000,
        40_000,
        &bodies,
        &(0..bodies.len()).collect::<Vec<_>>(),
        true,
        LocalDurabilityDisposition::Ephemeral,
    )?;
    model.script_tool_rounds_around_compactions();
    let agent = builder.build()?;
    let result = agent
        .prompt("read both large files")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(result.tool_calls(), bodies.len());
    // The scaled tail lets the next round fit without a back-to-back fold.
    assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 3);
    assert_eq!(*lock_mutex(&model.paid_compaction_rounds), [3, 5, 6]);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn follow_up_admission_compacts_a_full_session_before_refusing() -> TestResult {
    for (enabled, fail_fold) in [(true, false), (false, false), (true, true)] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let (builder, model) = placeholder_fixture(
            workspace,
            332_000,
            40_000,
            &[],
            &[],
            false,
            LocalDurabilityDisposition::Ephemeral,
        )?;
        let agent = builder.with_scheduled_compaction_enabled(enabled).build()?;
        let older = "older intent ".repeat(1_000);
        assert!(matches!(
            agent.prompt(older).await?.result().await?.outcome(),
            TurnResultOutcome::Completed(_)
        ));
        assert!(matches!(
            agent
                .prompt("second intent ".repeat(1_000))
                .await?
                .result()
                .await?
                .outcome(),
            TurnResultOutcome::Completed(_)
        ));
        assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 0);
        // Reveal additional token cost in the retained history. Each old turn
        // still fits alone, but the committed source now exceeds the window.
        let source_tokens = agent
            .checkpoint()
            .manifest()
            .canonical()
            .history()
            .retained_bytes_upper_bound()
            .div_ceil(4);
        let multiplier = 40_000 / source_tokens + 1;
        assert!(multiplier > 1);
        model
            .context_token_multiplier
            .store(multiplier, Ordering::Release);
        model
            .fail_first_compaction_call
            .store(fail_fold, Ordering::Release);
        let dispatches_before = model.calls.load(Ordering::Acquire);
        let mut turn = agent.prompt("short follow-up").await?;
        let mut events = turn.take_events()?;
        let result = turn.result().await?;
        let mut compactions = Vec::new();
        loop {
            match events.recv().await?.kind() {
                AgentEventKind::CompactionFinished {
                    outcome, detail, ..
                } => compactions.push(format!("{outcome:?}: {detail:?}")),
                AgentEventKind::TurnCompleted { .. } | AgentEventKind::TurnFailed { .. } => break,
                _ => {}
            }
        }
        assert_eq!(compactions.len(), usize::from(enabled));
        if enabled && !fail_fold {
            assert!(
                matches!(result.outcome(), TurnResultOutcome::Completed(_)),
                "{:?}; compactions={compactions:?}, paid={}, estimates={:?}",
                result.outcome(),
                model.paid_compaction_calls.load(Ordering::Acquire),
                *lock_mutex(&model.compaction_wire_estimates)
            );
            assert_eq!(model.paid_compaction_calls.load(Ordering::Acquire), 1);
            assert_eq!(result.model_rounds(), 1);
        } else {
            assert!(
                matches!(result.outcome(), TurnResultOutcome::Failed(error) if error.model_kind() == Some(ModelErrorKind::ContextLimit))
            );
            assert_eq!(
                model.paid_compaction_calls.load(Ordering::Acquire),
                usize::from(fail_fold)
            );
            assert_eq!(
                model.calls.load(Ordering::Acquire),
                dispatches_before + usize::from(fail_fold),
                "an uncommitted admission fold neither dispatches ordinary input nor repeats its ladder"
            );
        }
        agent.shutdown().await?;
    }
    Ok(())
}
