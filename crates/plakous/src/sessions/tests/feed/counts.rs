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

    assert!(sessions.head_is_quiescent(locator).await?);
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
        .head_is_quiescent(stale)
        .await
        .expect_err("stale head");
    assert_eq!(error.kind(), AgentSessionsErrorKind::StaleLocator);
    assert_eq!(error.current_locator(), Some(locator));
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
async fn a_terminal_read_of_a_foreign_branch_is_refused() -> TestResult {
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
    let foreign = FeedTerminalRequest {
        branch: BranchId::try_from(Uuid::from_u128(0xdead))?,
        ..request
    };
    assert_eq!(
        sessions
            .feed_terminal(foreign)
            .await
            .err()
            .map(|error| error.kind()),
        Some(AgentSessionsErrorKind::InvalidInput)
    );
    assert!(matches!(
        sessions.feed_terminal(request).await?,
        FeedTerminalOutcome::Terminal(_)
    ));
    Ok(())
}

/// Every `HistoryAppended` record of `session` as an items read at the
/// record's own checkpoint, oldest first.
async fn appended_reads(
    sessions: &AgentSessions,
    head: SessionLocator,
) -> TestResult<Vec<FeedItemsRequest>> {
    let mut reads = Vec::new();
    for record in read_all(sessions, head.session_id()).await? {
        let Ok(checkpoint) = checkpoint_of(&record) else {
            continue;
        };
        reads.extend(record.facts().iter().filter_map(|fact| match fact {
            FeedFact::HistoryAppended {
                first_ordinal,
                count,
                first_entry,
                last_entry,
                ..
            } => Some(FeedItemsRequest {
                session: head.session_id(),
                branch: head.branch_id(),
                checkpoint,
                first_ordinal: *first_ordinal,
                count: *count,
                first_entry: Some(*first_entry),
                last_entry: Some(*last_entry),
            }),
            _ => None,
        }));
    }
    Ok(reads)
}

/// Reads at the attached driver's head, and at the branch's earlier
/// checkpoints, come from the driver's committed state without opening the
/// session, and match the reads a released session serves from the store.
#[tokio::test]
async fn feed_reads_on_an_attached_branch_open_no_store_and_match_one_that_does() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Observe);
    let sessions = AgentSessions::new(SessionBackend::from_store(
        store.clone(),
        RuntimeDurability::Disabled,
    ))?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:attached-head")?,
            completing_runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?;
    for turn in ["first turn", "second turn", "third turn"] {
        session.agent().prompt(turn).await?.result().await?;
    }
    let head = session.locator();
    let requests = appended_reads(&sessions, head).await?;
    assert!(
        requests
            .iter()
            .any(|request| request.checkpoint == head.checkpoint_id())
    );
    assert!(
        requests
            .iter()
            .filter(|request| request.checkpoint != head.checkpoint_id())
            .count()
            >= 2,
        "earlier checkpoints appended history"
    );
    store.reset();
    let mut attached = Vec::new();
    for request in &requests {
        attached.push(sessions.feed_items(*request).await?);
    }
    assert_eq!(store.opens.load(Ordering::SeqCst), 0);
    session.release().await?;
    for (request, attached) in requests.iter().zip(&attached) {
        assert!(matches!(attached, FeedItemsOutcome::Items { .. }));
        assert_eq!(&sessions.feed_items(*request).await?, attached);
    }
    assert_eq!(store.opens.load(Ordering::SeqCst), requests.len());
    Ok(())
}
