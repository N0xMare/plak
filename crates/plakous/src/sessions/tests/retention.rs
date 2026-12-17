//! Explicit pruning preserves live history, stale-locator diagnostics and command admissions.

use super::*;

fn retention_binding(workspace: &Arc<WorkspacePolicy>) -> TestResult<SessionRuntimeBinding> {
    Ok(completing_runtime_binding_with_capture_and_durability(
        Arc::clone(workspace),
        descriptor()?,
        b"retention",
        LocalDurabilityDisposition::DurableRequired,
    )?
    .0)
}

fn open_retention_store(path: &Path) -> TestResult<(Arc<SqliteRowStore>, AgentSessions)> {
    let store = Arc::new(SqliteRowStore::open(path, MemoryStoreLimits::default())?);
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    Ok((store, sessions))
}

#[tokio::test]
async fn sqlite_retention_keeps_history_exact() -> TestResult {
    const ROUNDS: u64 = 48;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("retention.sqlite3");
    let (store, sessions) = open_retention_store(&database)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("retention:create")?,
            retention_binding(&workspace)?,
        ))
        .await?;
    for round in 1..=ROUNDS {
        let result = session
            .agent()
            .prompt(format!("round {round}"))
            .await?
            .result()
            .await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let locator = session.release().await?;
    let exported = sessions.export_history(locator).await?;
    assert!(exported.segments().len() >= usize::try_from(ROUNDS)?);

    let PruneHistoryOutcome::Pruned(report) = sessions.prune_history(locator).await? else {
        return Err("a released quiescent head was not pruned".into());
    };
    assert_eq!(report.locator(), locator);
    sessions.reclaim().await?;
    let pruned = store.usage().await?;
    let PruneHistoryOutcome::Pruned(repeat) = sessions.prune_history(locator).await? else {
        return Err("a repeated prune changed outcome".into());
    };
    assert_eq!(repeat.pruned_rows(), 0);
    assert_eq!(store.usage().await?, pruned);
    assert_eq!(sessions.export_history(locator).await?, exported);
    drop(sessions);
    store.shutdown().await?;
    drop(store);

    let (store, sessions) = open_retention_store(&database)?;
    assert_eq!(sessions.export_history(locator).await?, exported);
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("retention:reopen")?,
            locator,
            retention_binding(&workspace)?,
        ))
        .await?
    else {
        return Err("the pruned session did not reopen quiescently".into());
    };
    let result = session
        .agent()
        .prompt("after pruning")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    session.release().await?;
    drop(sessions);
    store.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn prune_history_refuses_an_attached_session_and_names_a_moved_head() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("retention-ownership.sqlite3");
    let (store, sessions) = open_retention_store(&database)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("retention:attached")?,
            retention_binding(&workspace)?,
        ))
        .await?;
    let created = session.locator();
    let attached = sessions
        .prune_history(created)
        .await
        .expect_err("an attached session was pruned");
    assert_eq!(attached.kind(), AgentSessionsErrorKind::Ownership);
    let result = session.agent().prompt("move").await?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let head = session.release().await?;
    let stale = sessions
        .prune_history(created)
        .await
        .expect_err("a stale locator was pruned");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(head));
    assert!(matches!(
        sessions.prune_history(head).await?,
        PruneHistoryOutcome::Pruned(_)
    ));
    assert_eq!(
        sessions.archived_sessions().await?,
        [] as [ArchivedSessionReport; 0]
    );
    let archived = sessions.archive(head).await?;
    assert_eq!(
        sessions.archived_sessions().await?,
        vec![ArchivedSessionReport::new(
            archived.session_id(),
            archived.archived_revision()
        )]
    );
    sessions
        .delete(archived.session_id(), archived.archived_revision())
        .await?;
    assert_eq!(
        sessions.archived_sessions().await?,
        [] as [ArchivedSessionReport; 0]
    );
    drop(sessions);
    store.shutdown().await?;
    Ok(())
}

/// Duplicate command results retain their original admission sequence after pruning and restart.
#[cfg(feature = "test-support")]
#[tokio::test]
async fn duplicates_replay_within_the_retained_window_and_are_reclaimed_past_it() -> TestResult {
    use plakous_agent::{
        CommandAckDisposition, CommandId, ControlError, ControlErrorKind, TurnCommand,
    };

    const ROUNDS: usize = 24;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("retention-duplicates.sqlite3");
    let limits = MemoryStoreLimits::default().with_feed_limits(store::MemoryFeedLimits::new(
        64,
        u64::MAX,
        std::num::NonZeroUsize::MIN,
    ));
    let store = Arc::new(SqliteRowStore::open(&database, limits)?);
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("retention:duplicates")?,
            retention_binding(&workspace)?,
        ))
        .await?;
    let command = |round: usize| CommandId::new(format!("retention:duplicate:{round}"));
    let mut results = Vec::new();
    let mut admission_sequences = Vec::new();
    for round in 1..=ROUNDS {
        let submission = session
            .agent()
            .start(command(round)?, format!("round {round}"))
            .await?;
        admission_sequences.push(
            submission
                .acknowledgement()
                .feed_seq()
                .ok_or("missing admission sequence")?,
        );
        let turn = submission
            .into_turn()
            .ok_or("an accepted start omitted its turn")?;
        let result = turn.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
        results.push((result.turn_id(), result.checkpoint_id()));
    }
    let locator = session.release().await?;
    // Reclaim everything outside the retained window before reopening.
    let PruneHistoryOutcome::Pruned(_) = sessions.prune_history(locator).await? else {
        return Err("a released quiescent head was not pruned".into());
    };
    drop(sessions);
    store.shutdown().await?;
    drop(store);

    let store = Arc::new(SqliteRowStore::open(&database, limits)?);
    let sessions = sessions_over(&store, RuntimeDurability::Required)?;
    sessions.reclaim().await?;
    let floor = store.feed_tail(locator.session_id()).await?.retained_from();
    let reclaimed_round = admission_sequences.partition_point(|seq| *seq < floor);
    assert!((1..ROUNDS).contains(&reclaimed_round));
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("retention:duplicates:reopen")?,
            locator,
            retention_binding(&workspace)?,
        ))
        .await?
    else {
        return Err("the pruned session did not reopen quiescently".into());
    };

    // Exercise the admissions immediately on either side of the feed floor.
    let recent = reclaimed_round + 1;
    let replayed = session
        .agent()
        .command(TurnCommand::Start {
            command_id: command(recent)?,
            input: format!("round {recent}").into(),
        })
        .await?;
    assert_eq!(
        replayed.acknowledgement().disposition(),
        CommandAckDisposition::Duplicate
    );
    assert_eq!(
        replayed.acknowledgement().feed_seq(),
        Some(admission_sequences[recent - 1]),
        "reopen restores the admission sequence even after checkpoint pruning"
    );
    assert!(replayed.turn().is_none(), "a duplicate started a turn");
    let result = replayed
        .result()
        .ok_or("a retained duplicate carried no result")?
        .clone()
        .result()
        .await?;
    assert_eq!(
        (result.turn_id(), result.checkpoint_id()),
        results[recent - 1]
    );

    let reclaimed = session
        .agent()
        .command(TurnCommand::Start {
            command_id: command(reclaimed_round)?,
            input: format!("round {reclaimed_round}").into(),
        })
        .await?;
    assert!(
        reclaimed.turn().is_none(),
        "a reclaimed duplicate ran again"
    );
    assert!(reclaimed.result().is_none());
    assert_eq!(
        reclaimed
            .acknowledgement()
            .rejection()
            .map(ControlError::kind),
        Some(ControlErrorKind::Reclaimed)
    );
    assert_eq!(
        session.locator(),
        locator,
        "a refused duplicate moved the head"
    );
    session.release().await?;
    drop(sessions);
    store.shutdown().await?;
    Ok(())
}

/// Reads and open return the exact head on a stale locator after pruning.
#[tokio::test]
async fn stale_locator_after_pruning_names_the_retained_head() -> TestResult {
    const ROUNDS: usize = 72;
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let database = directory.path().join("retention-recovery.sqlite3");
    let (store, sessions) = open_retention_store(&database)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("retention:child:create")?,
            retention_binding(&workspace)?,
        ))
        .await?;
    let created = session.locator();
    let mut recorded = None;
    for round in 1..=ROUNDS {
        let result = session
            .agent()
            .prompt(format!("round {round}"))
            .await?
            .result()
            .await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
        recorded.get_or_insert(session.locator());
    }
    let recorded = recorded.ok_or("no round ran")?;
    let head = session.release().await?;
    let PruneHistoryOutcome::Pruned(_) = sessions.prune_history(head).await? else {
        return Err("a released quiescent head was not pruned".into());
    };

    let stale = sessions
        .created_request_output_bound(recorded)
        .await
        .expect_err("a reclaimed locator read its configuration");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(head));
    sessions.created_request_output_bound(head).await?;
    let stale = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("retention:child:reopen:0")?,
            recorded,
            retention_binding(&workspace)?,
        ))
        .await
        .expect_err("a reclaimed locator opened");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(stale.current_locator(), Some(head));
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("retention:child:reopen:1")?,
            head,
            retention_binding(&workspace)?,
        ))
        .await?
    else {
        return Err("the retained head did not reopen quiescently".into());
    };
    assert_eq!(session.release().await?, head);
    assert_ne!(head, created);
    drop(sessions);
    store.shutdown().await?;
    Ok(())
}
