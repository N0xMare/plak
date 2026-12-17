use super::*;

#[tokio::test]
async fn facade_open_closes_finalization_debt_after_provider_settlement() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Probe::new(memory_store()?, Cut::Settled);
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:finalized-debt")?,
            completing_runtime_binding_for(workspace.clone(), descriptor()?, b"account-alpha")?,
        ))
        .await?;
    let (source, _) = interrupt_prompt(session, &store).await?;
    let checkpoint_id = source.checkpoint_id();
    let prior = DriverState::from_rows(&store.open(source.session_id()).await?)?;
    assert!(prior.open_root().is_some());
    {
        let before = store.usage().await?;
        let report = rehearsal::inspect_exact(&sessions.load_exact(source, "test").await?);
        assert_eq!(
            report.outcome,
            rehearsal::OfflineReopenOutcome::RecoversSavedTerminal
        );
        assert_eq!(store.usage().await?, before);
    }
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:finalized-debt")?,
            source,
            completing_runtime_binding_for(workspace.clone(), descriptor()?, b"account-alpha")?,
        ))
        .await?
    else {
        return Err("facade refused exact local debt".into());
    };
    let head = agent_checkpoint(session.agent());
    assert!(matches!(head.lifecycle(), RuntimeLifecycle::Quiescent));
    assert!(session.agent().abandoned_turn().is_none());
    let history = head.canonical().history();
    let previous = prior.canonical().history();
    assert_eq!(
        history.segment_prefix_identity(previous.segments().len())?,
        previous.identity()
    );
    assert_eq!(history.item_count(), previous.item_count() + 1);
    let segments = history.segments();
    let [reply] = segments[previous.segments().len()].items() else {
        return Err("settlement did not publish one reply".into());
    };
    assert_eq!(reply.actor(), Actor::Assistant);
    assert!(matches!(reply.blocks(), [ContentBlock::Text(text)] if text.text() == "completed"));
    let closed = session.release().await?;
    assert_ne!(closed.checkpoint_id(), checkpoint_id);
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:closed-finalized-debt")?,
            closed,
            completing_runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await?
    else {
        return Err("facade refused the closed head".into());
    };
    assert_eq!(session.locator(), closed);
    assert!(session.agent().abandoned_turn().is_none());
    assert_eq!(
        agent_checkpoint(session.agent())
            .canonical()
            .history()
            .identity(),
        history.identity()
    );
    assert_eq!(
        agent_checkpoint(session.agent()).topology().checkpoint_id,
        closed.checkpoint_id()
    );
    assert_eq!(session.release().await?, closed);
    Ok(())
}
