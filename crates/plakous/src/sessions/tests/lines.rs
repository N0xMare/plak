//! Forked sessions own their history even after deleting the source.

use super::*;

#[tokio::test]
async fn deleting_the_source_leaves_the_fork_independently_writable() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = memory_store()?;
    let sessions = sessions_over(&store, RuntimeDurability::Disabled)?;
    let binding =
        || completing_runtime_binding_for(Arc::clone(&workspace), descriptor()?, b"account-alpha");
    let CreateSessionOutcome::Created {
        session: source, ..
    } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:fenced-source")?,
            binding()?,
        ))
        .await?;
    let outcome = source
        .agent()
        .prompt("before the fork")
        .await?
        .result()
        .await?;
    assert!(matches!(outcome.outcome(), TurnResultOutcome::Completed(_)));
    let source = source.release().await?;
    let history = sessions.export_history(source).await?;
    let ForkSessionOutcome::Forked { target, .. } = sessions
        .fork(ForkSessionRequest::new(
            SessionOperationId::new("fork:independent")?,
            source,
        ))
        .await?
    else {
        return Err("fork did not publish".into());
    };
    assert_ne!(target.session_id(), source.session_id());
    let before = store.open(target.session_id()).await?;
    let archived = sessions.archive(source).await?;
    for _ in 0..2 {
        sessions
            .delete(archived.session_id(), archived.archived_revision())
            .await?;
    }
    assert_eq!(
        sessions
            .export_history(source)
            .await
            .expect_err("deleted source")
            .kind(),
        AgentSessionsErrorKind::NotFound
    );
    assert_branch_unchanged(&store, target, &before).await?;
    assert_eq!(sessions.export_history(target).await?, history);
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:independent")?,
            target,
            binding()?,
        ))
        .await?
    else {
        return Err("fork needs its deleted source to reopen".into());
    };
    let next = session
        .agent()
        .prompt("after deletion")
        .await?
        .result()
        .await?;
    assert!(matches!(next.outcome(), TurnResultOutcome::Completed(_)));
    assert_ne!(session.release().await?, target);
    Ok(())
}
