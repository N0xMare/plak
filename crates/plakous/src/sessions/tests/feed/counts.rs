//! Count-based bounds for host read batches.
use super::*;
#[tokio::test]
async fn head_observations_require_exact_locators() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Observe);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let locator = completed_session(&sessions, &workspace, "head-metadata").await?;
    store.reset();

    assert_eq!(sessions.head_running_turn(locator).await?, None);
    let report = sessions
        .context_status(ContextStatusRequest::new(
            SessionOperationId::new("context:head-metadata")?,
            locator,
            ContextQuery::Current,
        ))
        .await?;
    assert!(matches!(
        report.kind(),
        SessionContextStatusKind::Unavailable(_)
    ));

    let stale = SessionLocator::new(
        locator.session_id(),
        locator.branch_id(),
        CheckpointId::try_from(Uuid::from_u128(1))?,
    );
    let error = sessions
        .head_running_turn(stale)
        .await
        .expect_err("stale head");
    assert_eq!(error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(error.current_locator(), Some(locator));
    assert!(sessions.head_is_quiescent(locator).await?);
    Ok(())
}

#[tokio::test]
async fn facade_placeholder_suffix_is_refused_before_any_receipt_read() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Observe);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let source = SessionLocator::new(
        SessionId::try_from(Uuid::from_u128(1))?,
        BranchId::try_from(Uuid::from_u128(2))?,
        CheckpointId::try_from(Uuid::from_u128(3))?,
    );
    for reason in [CompactReason::Manual, CompactReason::Scheduled] {
        let error = sessions
            .compact(CompactSessionRequest::new(
                SessionOperationId::new("x:placeholders")?,
                source,
                reason,
                runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"suffix-read-probe")?,
            ))
            .await
            .expect_err("the facade must refuse the reserved suffix itself");
        assert_eq!(error.kind(), AgentSessionsErrorKind::InvalidInput);
        assert!(error.to_string().contains(":placeholders"));
    }
    assert_eq!(store.opens.load(Ordering::SeqCst), 0);
    assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    Ok(())
}

#[tokio::test]
async fn terminal_batch_shares_identical_reads_and_isolates_foreign_branches() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Observe);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let locator = completed_session(&sessions, &workspace, "batch").await?;
    let records = read_all(&sessions, locator.session_id()).await?;
    let terminal = records
        .iter()
        .find_map(|record| {
            record.facts().iter().find_map(|fact| {
                if let FeedFact::TurnTerminal { turn_id, .. } = fact {
                    Some((record, *turn_id))
                } else {
                    None
                }
            })
        })
        .ok_or("terminal")?;
    let request = FeedTerminalRequest {
        session: locator.session_id(),
        branch: locator.branch_id(),
        checkpoint: checkpoint_of(terminal.0)?,
        turn_id: terminal.1,
    };
    store.reset();
    let outcomes = sessions.feed_terminals(vec![request; 20]).await;
    assert_eq!(outcomes.len(), 20);
    assert!(
        outcomes
            .iter()
            .all(|outcome| matches!(outcome, Ok(FeedTerminalOutcome::Terminal(_))))
    );
    assert_eq!(store.reads.load(Ordering::SeqCst), 1);
    store.reset();
    let foreign = FeedTerminalRequest {
        branch: BranchId::try_from(Uuid::from_u128(0xdead))?,
        ..request
    };
    let outcomes = sessions.feed_terminals(vec![foreign, request]).await;
    assert_eq!(
        outcomes[0].as_ref().err().map(AgentSessionsError::kind),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    assert!(matches!(outcomes[1], Ok(FeedTerminalOutcome::Terminal(_))));
    assert_eq!(store.reads.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn committed_call_batch_authenticates_one_exact_head_for_many_ids() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Observe);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let account = b"carry-account";
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(
            CreateSessionRequest::new(
                SessionOperationId::new("create:wait-batch")?,
                completing_runtime_binding_for(workspace, descriptor()?, account)?,
            )
            .with_history(PortableSessionHistory::new(
                carried_segments()?,
                account_reference(account)?,
                ModelId::new("test.model")?,
            )),
        )
        .await?;
    let locator = session.locator();
    let present = CallId::try_from(Uuid::from_u128(0xca11))?;
    let absent = CallId::try_from(Uuid::from_u128(0xdead))?;
    let mut ids = vec![present; 200];
    ids.push(absent);
    store.reset();
    let evidence = sessions.committed_calls(locator, ids).await?;
    assert_eq!(evidence.len(), 201);
    assert!(
        evidence[..200]
            .iter()
            .all(|entry| *entry == (present, true))
    );
    assert_eq!(evidence[200], (absent, false));
    assert_eq!(store.opens.load(Ordering::SeqCst), 1);
    assert_eq!(store.reads.load(Ordering::SeqCst), 0);
    store.reset();
    assert_eq!(
        sessions.committed_calls(locator, Vec::new()).await?,
        [] as [(CallId, bool); 0]
    );
    assert_eq!(store.opens.load(Ordering::SeqCst), 1);
    session
        .agent()
        .prompt("move the head")
        .await?
        .result()
        .await?;
    store.reset();
    assert_eq!(
        sessions
            .committed_calls(locator, vec![present])
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::StaleLocator)
    );
    assert_eq!(store.opens.load(Ordering::SeqCst), 1);
    session.release().await?;
    Ok(())
}
