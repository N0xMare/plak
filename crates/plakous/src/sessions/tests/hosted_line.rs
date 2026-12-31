use super::*;

#[tokio::test]
async fn native_hosted_line_export_and_seeded_create_enforce_commitment() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let workspace = Arc::new(WorkspacePolicy::host(&root, ".")?);
    let src_path = root.join("src.sqlite3");
    let dst_path = root.join("dst.sqlite3");

    let source_sessions = AgentSessions::new(SessionBackend::open_hosted_sqlite(&src_path)?)?;
    let CreateSessionOutcome::Created { session, .. } = source_sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:hosted-source")?,
            durable_completing_runtime_binding_for(
                workspace.clone(),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let genesis = session.locator();
    let result = session
        .agent()
        .prompt("seed prompt")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let head = session.release().await?;
    assert_ne!(head, genesis);

    // Exact-head export refuses stale locators and returns the line + history at head.
    let stale = source_sessions
        .export_hosted_line(genesis)
        .await
        .expect_err("stale head must be refused");
    assert_eq!(stale.kind(), AgentSessionsErrorKind::StaleLocator);

    let (source_line, history) = source_sessions.export_hosted_line(head).await?;
    assert_ne!(history.segments(), []);

    // Unseeded hosted store refuses seeded creation, and a non-empty store refuses adding a seed.
    let unseeded_seed = source_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:unseeded-store")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(history.clone()),
            source_line,
            head,
        )
        .await
        .expect_err("unseeded store must refuse seeded create");
    assert_eq!(
        unseeded_seed.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );
    drop(source_sessions);

    let digest = history.line_seed_digest(source_line, head)?;
    let add_seed_to_non_empty = SessionBackend::open_seeded_hosted_sqlite(&src_path, &digest)
        .expect_err("non-empty unseeded store must refuse late seed");
    assert_eq!(
        add_seed_to_non_empty.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Seeded destination store refuses unseeded create and every mismatched commitment.
    let dest_sessions = AgentSessions::new(SessionBackend::open_seeded_hosted_sqlite(
        &dst_path, &digest,
    )?)?;
    let plain_create = dest_sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:plain-on-seeded")?,
            durable_completing_runtime_binding_for(
                workspace.clone(),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await
        .expect_err("seeded store must refuse plain create");
    assert_eq!(
        plain_create.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Missing history.
    let no_history = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:no-history")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            ),
            source_line,
            head,
        )
        .await
        .expect_err("missing history must be refused");
    assert_eq!(no_history.kind(), AgentSessionsErrorKind::IdentityConflict);

    // Wrong source locator.
    let wrong_source = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:wrong-source")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(history.clone()),
            source_line,
            genesis,
        )
        .await
        .expect_err("mismatched source locator must be refused");
    assert_eq!(
        wrong_source.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Wrong source line.
    let other_line: plakous_model::LineId = "00000000-0000-4000-8000-00000000dead".parse()?;
    let wrong_line = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:wrong-line")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(history.clone()),
            other_line,
            head,
        )
        .await
        .expect_err("mismatched source line must be refused");
    assert_eq!(wrong_line.kind(), AgentSessionsErrorKind::IdentityConflict);

    // Mutated history (extra named state changes digest).
    let mutated = history
        .clone()
        .with_named_state(BTreeMap::from([("k".to_owned(), json!(1))]))?;
    let wrong_history = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:mutated-history")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(mutated),
            source_line,
            head,
        )
        .await
        .expect_err("mutated history must be refused");
    assert_eq!(
        wrong_history.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Replay validation flag is excluded from the commitment and refused on seeded create.
    let mut replay_checked = history.clone();
    replay_checked.validate_replay = true;
    let with_replay_validation = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:validate-replay")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(replay_checked),
            source_line,
            head,
        )
        .await
        .expect_err("validate_replay on seeded create must be refused");
    assert_eq!(
        with_replay_validation.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Caller-supplied provenance on seeded create is refused.
    let with_provenance = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:extra-provenance")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(history.clone())
            .with_line_provenance("forged"),
            source_line,
            head,
        )
        .await
        .expect_err("caller-supplied provenance must be refused");
    assert_eq!(
        with_provenance.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Exact matching commitment succeeds.
    let CreateSessionOutcome::Created { session, .. } = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:seeded-ok")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-alpha",
                )?,
            )
            .with_history(history.clone()),
            source_line,
            head,
        )
        .await?;
    let seeded_head = session.release().await?;
    let (_, exported_dest) = dest_sessions.export_hosted_line(seeded_head).await?;
    assert_eq!(exported_dest.segments().len(), history.segments().len());
    drop(dest_sessions);

    // Reopening with a conflicting digest is refused.
    let wrong_digest = "0".repeat(64);
    let conflict = SessionBackend::open_seeded_hosted_sqlite(&dst_path, &wrong_digest)
        .expect_err("reopening with different seed must fail");
    assert_eq!(conflict.kind(), AgentSessionsErrorKind::IdentityConflict);

    // Reopening with the exact digest succeeds and reads the seeded session.
    let reopened = AgentSessions::new(SessionBackend::open_seeded_hosted_sqlite(
        &dst_path, &digest,
    )?)?;
    let OpenSessionOutcome::Opened { session, .. } = reopened
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:seeded-reopen")?,
            seeded_head,
            durable_completing_runtime_binding_for(
                workspace.clone(),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?
    else {
        return Err("expected opened seeded session".into());
    };
    assert_eq!(session.release().await?, seeded_head);
    drop(reopened);

    // Opening a seeded store via the non-hosted SessionBackend::sqlite path is refused
    // without mutating the store or bypassing the seed commitment.
    let bytes_before = std::fs::read(&dst_path)?;
    let non_hosted_open = SessionBackend::sqlite(&dst_path)
        .expect_err("non-hosted sqlite open must refuse a seeded hosted store");
    assert_eq!(
        non_hosted_open.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );
    assert_eq!(std::fs::read(&dst_path)?, bytes_before);

    // Reopening via open_hosted_sqlite retains the recorded seed and refuses plain create.
    let reopened_unseeded_arg = AgentSessions::new(SessionBackend::open_hosted_sqlite(&dst_path)?)?;
    let still_seeded = reopened_unseeded_arg
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:plain-after-reopen")?,
            durable_completing_runtime_binding_for(workspace, descriptor()?, b"account-alpha")?,
        ))
        .await
        .expect_err("reopened seeded store must still refuse plain create");
    assert_eq!(
        still_seeded.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );
    Ok(())
}

#[tokio::test]
async fn carried_terminal_job_notices_round_trip_and_deliver_once_on_seeded_line() -> TestResult {
    use std::time::Duration;

    use crate::sessions::{PortableJobNotice, PortableJobOutcome};

    let dir = tempfile::tempdir()?;
    let root = dir.path().canonicalize()?;
    let workspace = Arc::new(WorkspacePolicy::host(&root, ".")?);
    let src_path = root.join("src.sqlite3");
    let dst_path = root.join("dst.sqlite3");

    let source_sessions = AgentSessions::new(SessionBackend::open_hosted_sqlite(&src_path)?)?;
    let CreateSessionOutcome::Created { session, .. } = source_sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("create:notice-source")?,
            durable_completing_runtime_binding_for(
                workspace.clone(),
                descriptor()?,
                b"account-alpha",
            )?,
        ))
        .await?;
    let result = session
        .agent()
        .prompt("first prompt")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let head = session.release().await?;
    let (source_line, history) = source_sessions.export_hosted_line(head).await?;

    let notice = PortableJobNotice {
        number: 3,
        command: "echo done".to_owned(),
        started_at: Timestamp::new(1_700_000_000, 0)?,
        outcome: PortableJobOutcome::Exited { exit_code: Some(0) },
        elapsed: Duration::from_secs(4),
        tail: "done output\n".to_owned(),
    };
    let carried = history.clone().with_job_notices(vec![notice.clone()])?;
    let digest = carried.line_seed_digest(source_line, head)?;

    let dest_sessions = AgentSessions::new(SessionBackend::open_seeded_hosted_sqlite(
        &dst_path, &digest,
    )?)?;
    // Stripping the carried job notice fails seed commitment verification.
    let stripped_err = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:stripped-notice")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-beta",
                )?,
            )
            .with_history(history),
            source_line,
            head,
        )
        .await
        .expect_err("stripping carried job notice must fail commitment");
    assert_eq!(
        stripped_err.kind(),
        AgentSessionsErrorKind::IdentityConflict
    );

    // Seed with the carried notice on a different account.
    let CreateSessionOutcome::Created { session, .. } = dest_sessions
        .create_seeded_hosted_line(
            CreateSessionRequest::new(
                SessionOperationId::new("create:seeded-with-notice")?,
                durable_completing_runtime_binding_for(
                    workspace.clone(),
                    descriptor()?,
                    b"account-beta",
                )?,
            )
            .with_history(carried),
            source_line,
            head,
        )
        .await?;
    // Genesis ledger preserves the carried notice and advances next_id past it.
    assert_eq!(agent_checkpoint(session.agent()).jobs().next_id(), 4);
    assert_eq!(agent_checkpoint(session.agent()).jobs().rows().len(), 1);
    let genesis_head = session.release().await?;
    let (_, reexported) = dest_sessions.export_hosted_line(genesis_head).await?;
    assert_eq!(reexported.job_notices(), &[notice]);

    // First turn on the destination delivers <process_notice> once and consumes the row.
    let OpenSessionOutcome::Opened { session, .. } = dest_sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:deliver-notice")?,
            genesis_head,
            durable_completing_runtime_binding_for(
                workspace.clone(),
                descriptor()?,
                b"account-beta",
            )?,
        ))
        .await?
    else {
        return Err("expected opened seeded session".into());
    };
    let result = session
        .agent()
        .prompt("continue on beta")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let after_turn = session.release().await?;
    let (_, exported_after) = dest_sessions.export_hosted_line(after_turn).await?;
    assert_eq!(exported_after.job_notices(), []);
    let first_json = serde_json::to_string(exported_after.segments())?;
    assert_eq!(
        first_json.matches("<process_notice ").count(),
        1,
        "{first_json}"
    );
    assert!(first_json.contains("id=\\\"p3\\\""), "{first_json}");
    assert!(first_json.contains("echo done"), "{first_json}");
    assert!(first_json.contains("done output"), "{first_json}");

    // A subsequent turn does not repeat the consumed process notice.
    let OpenSessionOutcome::Opened { session, .. } = dest_sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("open:second-turn")?,
            after_turn,
            durable_completing_runtime_binding_for(workspace, descriptor()?, b"account-beta")?,
        ))
        .await?
    else {
        return Err("expected opened session for second turn".into());
    };
    let result = session
        .agent()
        .prompt("second prompt")
        .await?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let after_second = session.release().await?;
    let (_, exported_second) = dest_sessions.export_hosted_line(after_second).await?;
    let second_json = serde_json::to_string(exported_second.segments())?;
    assert_eq!(
        second_json.matches("<process_notice ").count(),
        1,
        "{second_json}"
    );
    Ok(())
}
