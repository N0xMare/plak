//! Reopened command-ledger retention through the durable session workflow.

use super::*;
use crate::runtime::control::command_receipt;

#[tokio::test]
async fn a_live_duplicate_reloads_its_authority_without_caching_the_checkpoint() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:live-receipt",
            durable_artifact_test_builder(workspace, artifact_test_model(0, 96_001)?),
        )
        .await?;
    let first_id = CommandId::new("first-live-receipt")?;
    let first = agent.start(first_id.clone(), "first prompt").await?;
    let issued = first.result().cloned().ok_or("first result handle")?;
    let first = first.into_turn().ok_or("first turn")?.result().await?;
    let (turn, checkpoint, feed) = (first.turn_id(), first.checkpoint_id(), first.feed_seq());
    assert!(feed.is_some());
    drop(first);
    agent
        .start(CommandId::new("later-live-receipt")?, "later prompt")
        .await?
        .into_turn()
        .ok_or("later turn")?
        .result()
        .await?;
    let before = store.exact_reads.load(Ordering::Acquire);
    for count in 1..=2 {
        let duplicate = agent.start(first_id.clone(), "first prompt").await?;
        assert_eq!(
            duplicate.acknowledgement().disposition(),
            CommandAckDisposition::Duplicate
        );
        let result = duplicate
            .into_result()
            .ok_or("duplicate result")?
            .result()
            .await?;
        assert_eq!(
            (result.turn_id(), result.checkpoint_id(), result.feed_seq()),
            (turn, checkpoint, feed)
        );
        assert_eq!(store.exact_reads.load(Ordering::Acquire), before + count);
    }
    assert_eq!(issued.result().await?.checkpoint_id(), checkpoint);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn full_settled_ledger_reclaims_capacity_after_durable_reopen() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:full-ledger",
            durable_artifact_test_builder(workspace.clone(), artifact_test_model(0, 96_000)?),
        )
        .await?;
    let root_id = CommandId::new("retained-root")?;
    agent
        .start(root_id.clone(), "retained prompt")
        .await?
        .into_turn()
        .ok_or("root turn")?
        .result()
        .await?;
    agent.shutdown().await?;
    let prior = agent.checkpoint();
    assert_eq!(prior.lifecycle(), &RuntimeLifecycle::Quiescent);
    let mut commands = prior
        .ledger()
        .commands()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    let next_sequence = commands
        .iter()
        .map(DurableCommandRecord::sequence)
        .max()
        .unwrap_or(0)
        + 1;
    for index in 0..4_096 - commands.len() {
        let command = TurnCommand::Start {
            command_id: CommandId::new(format!("seeded-rejection:{index}"))?,
            input: String::new().into(),
        };
        commands.push(command_receipt(
            &command,
            next_sequence + index as u64,
            None,
            DurableActorCommandEffect::Rejected,
            Some(&ControlError::new(
                ControlErrorKind::InvalidInput,
                "empty prompt",
            )),
        )?);
    }
    let ledger = RuntimeOperationLedger::new(
        commands,
        prior.ledger().operations().into_iter().cloned().collect(),
    )?;
    assert_eq!(ledger.command_count(), 4_096);
    let topology = prior.topology();
    let loaded = store.open(topology.session_id).await?;
    let checkpoint_id = CheckpointId::try_from(uuid::Uuid::from_u128(0x96001))?;
    let branch_revision = topology.branch_revision + 1;
    let lifecycle = RuntimeLifecycle::Quiescent;
    let history = prior.canonical().history().clone();
    let context = prior.canonical().context().retained_for_exact_resume();
    let checkpoint = DriverState::new(
        prior.provenance().clone(),
        RuntimeTopology {
            session_id: topology.session_id,
            branch_id: topology.branch_id,
            checkpoint_id,
            parent_checkpoint_id: Some(topology.checkpoint_id),
            branch_revision,
            fork: topology.fork,
            line: topology.line,
            line_generation: topology.line_generation,
        },
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        RuntimeCanonicalState::new(
            prior.canonical().stable_prefix().clone(),
            history,
            WorkingProjection::default(),
            context,
        )?,
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        prior.provider_state().cloned(),
        prior.jobs().clone(),
        prior.named_state().clone(),
        prior.durability(),
    )?;
    let mut rows = crate::runtime::operation_record::operation_rows(&prior, &checkpoint)?;
    rows.push(crate::session::rows::RowDelta::Context(
        checkpoint.context_bytes()?,
    ));
    store
        .commit(crate::session::row_store::Commit {
            session: topology.session_id,
            expected: loaded.session.head,
            id: checkpoint_id,
            head_kind: crate::feed::FeedHeadKind::Quiescent,
            next_op: checkpoint.ledger().next_op(),
            rows,
            facts: Vec::new(),
        })
        .await?;
    assert_eq!(
        store
            .open(topology.session_id)
            .await?
            .commands
            .iter()
            .filter(|row| row.command.as_str().starts_with("seeded-rejection:"))
            .count(),
        4096 - prior.ledger().command_count()
    );
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open(
            "open:full-ledger",
            DurableSessionAddress::new(topology.session_id, topology.branch_id, checkpoint_id),
            durable_artifact_test_builder(workspace, artifact_test_model(0, 97_000)?),
        )
        .await?
    else {
        return Err("full quiescent ledger did not reopen".into());
    };
    assert_eq!(reopened.checkpoint().ledger().command_count(), 257);
    let fresh_id = CommandId::new("fresh-root")?;
    let fresh = reopened.start(fresh_id.clone(), "fresh prompt").await?;
    assert_eq!(
        fresh.acknowledgement().disposition(),
        CommandAckDisposition::Accepted
    );
    assert!(fresh.acknowledgement().is_accepted());
    let duplicate = reopened.start(root_id, "retained prompt").await?;
    assert_eq!(
        duplicate.acknowledgement().disposition(),
        CommandAckDisposition::Duplicate
    );
    assert!(duplicate.acknowledgement().is_accepted());
    duplicate
        .into_result()
        .ok_or("retained result")?
        .result()
        .await?;
    fresh.into_turn().ok_or("fresh turn")?.result().await?;
    reopened.shutdown().await?;
    Ok(())
}

#[test]
fn ledger_full_is_a_definite_session_refusal() {
    let error = crate::runtime::control::control_agent_error(ControlError::new(
        ControlErrorKind::LedgerFull,
        "bounded command ledger is full",
    ));
    assert_eq!(error.kind(), AgentErrorKind::Session);
}

/// N4: reopen keeps the receipt of a control whose operation is unsettled
/// outside any open root and drops the operation, so an idle control cannot
/// resurrect as a recovery obligation; the session goes on quiescent.
///
/// No writer of this build stores that shape: a cancel of a finished turn is
/// refused before any write, as the first half shows. The second half stores
/// the shape directly and reopens it through the store.
#[tokio::test]
async fn an_unsettled_control_outside_an_open_root_is_dropped_on_reopen() -> TestResult {
    use crate::runtime::operation_record::command_row;
    use crate::runtime::operation_record::typed::{CommandOp, CommandPhase};

    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:idle-control",
            durable_artifact_test_builder(Arc::clone(&workspace), artifact_test_model(0, 96_500)?),
        )
        .await?;
    let turn = agent.prompt("finished").await?;
    let turn_id = turn.id();
    let control = turn.control();
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let commits = lock_mutex(&store.state).changes.len();
    let refused = control
        .request_cancel()
        .await
        .expect_err("a finished turn was cancelled");
    assert_eq!(refused.kind(), ControlErrorKind::Stale);
    let head = agent.checkpoint();
    assert!(
        head.ledger()
            .operations()
            .into_iter()
            .all(LedgerOperation::is_folded),
        "the refused cancel left an operation"
    );
    agent.shutdown().await?;
    assert!(lock_mutex(&store.state).changes.len() <= commits + 1);

    // Store a cancel accepted for the finished turn with its operation only
    // prepared, as a process lost between its two commits would leave it.
    let command = TurnCommand::Cancel {
        command_id: CommandId::new("idle-cancel")?,
        turn_id,
    };
    let op = head.ledger().next_op();
    let receipt = command_receipt(
        &command,
        head.ledger()
            .commands()
            .last()
            .map_or(0, |receipt| receipt.sequence())
            + 1,
        Some(turn_id),
        DurableActorCommandEffect::CancelAlreadyTerminal,
        None,
    )?
    .with_op(op)?;
    let row = command_row(
        &receipt,
        Some(CommandOp {
            op,
            turn: Some(turn_id),
            phases: vec![CommandPhase::Prepared],
        }),
    )?;
    {
        let mut state = lock_mutex(&store.state);
        let live = state.live.as_mut().ok_or("live rows")?;
        assert!(live.open_root.is_none());
        live.commands.push(row);
        live.session.next_op = op + 1;
    }
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open(
            "open:idle-control",
            DurableSessionAddress::new(agent.session_id(), agent.branch_id(), head.id()),
            durable_artifact_test_builder(workspace, artifact_test_model(0, 96_510)?),
        )
        .await?
    else {
        return Err("the head with an idle control did not reopen".into());
    };
    let reopened_head = reopened.checkpoint();
    assert_eq!(reopened_head.lifecycle(), &RuntimeLifecycle::Quiescent);
    let kept = reopened_head
        .ledger()
        .commands()
        .into_iter()
        .find(|kept| kept.command_id() == "idle-cancel")
        .ok_or("reopen dropped the receipt")?;
    assert!(
        reopened_head.ledger().command_operation(kept).is_none()
            && reopened_head.ledger().operation(op).is_none(),
        "reopen restored the idle control's operation"
    );
    // A retry finds the kept receipt with its operation reclaimed, not the
    // `Stale` refusal an unknown cancel gets, and nothing runs it again.
    let retry = reopened.command(command).await?;
    assert_eq!(
        retry
            .acknowledgement()
            .rejection()
            .ok_or("the retry was admitted again")?
            .kind(),
        ControlErrorKind::Reclaimed
    );
    let next = reopened.prompt("after reopen").await?.result().await?;
    assert!(matches!(next.outcome(), TurnResultOutcome::Completed(_)));
    reopened.shutdown().await?;
    Ok(())
}
