//! Reopened command-ledger retention through the durable session workflow.

use super::*;
use crate::runtime::control::{command_binding, command_canonical_bytes, durable_rejection};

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
        let envelope = DurableCommandEnvelope {
            version: 1,
            canonical_input: command_canonical_bytes(&command),
            effect: DurableActorCommandEffect::Rejected,
            rejection: Some(durable_rejection(&ControlError::new(
                ControlErrorKind::InvalidInput,
                "empty prompt",
            ))),
        };
        commands.push(DurableCommandRecord::new(
            command.command_id().as_str(),
            next_sequence + index as u64,
            None,
            command_binding(&command)?,
            runtime_component(
                RuntimeComponentKind::Command,
                serde_json::to_vec(&envelope)?,
            )?,
            DurableCommandDisposition::Rejected,
            Some("InvalidInput".into()),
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

/// An earlier build accepted an idle shutdown and stored it in its receipt
/// row with its operation still prepared. This build submits no shutdown, but
/// reopen still reads the receipt: it keeps it, drops the unsettled control,
/// opens quiescent and never carries the shutdown out. A command reusing the
/// receipt's identity conflicts with it.
#[tokio::test]
async fn a_retained_idle_shutdown_reopens_quiescent() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:retained-shutdown",
            durable_artifact_test_builder(workspace.clone(), artifact_test_model(0, 96_002)?),
        )
        .await?;
    let root_turn = agent
        .start(CommandId::new("retained-shutdown-root")?, "root prompt")
        .await?
        .into_turn()
        .ok_or("root turn")?
        .result()
        .await?
        .turn_id();
    agent.shutdown().await?;
    let prior = agent.checkpoint();
    assert_eq!(prior.lifecycle(), &RuntimeLifecycle::Quiescent);

    // The canonical input an earlier build framed for its shutdown command.
    let mut canonical = 8_u64.to_be_bytes().to_vec();
    canonical.extend_from_slice(b"shutdown");
    let binding = Digest::sha256(DigestDomain::Blob, 1, &[&canonical])?;
    let (component, request) = crate::runtime::continuation::command_receipt_components(
        serde_json::to_vec(&DurableCommandEnvelope {
            version: 1,
            canonical_input: canonical,
            effect: DurableActorCommandEffect::Shutdown,
            rejection: None,
        })?,
    )?;
    let shutdown_id = CommandId::new("retained-shutdown")?;
    let op = prior.ledger().next_op();
    let sequence = prior
        .ledger()
        .commands()
        .into_iter()
        .map(DurableCommandRecord::sequence)
        .max()
        .unwrap_or(0)
        + 1;
    let receipt = DurableCommandRecord::new(
        shutdown_id.as_str(),
        sequence,
        None,
        binding,
        component,
        DurableCommandDisposition::Accepted,
        None,
    )?
    .with_op(op)?;
    let checkpoint_id = CheckpointId::try_from(uuid::Uuid::from_u128(0x96101))?;
    let control = DurableOperationRecord::new(
        op,
        DurableOperationKind::Command { turn_id: None },
        request,
        vec![DurableOperationTransition::new(
            checkpoint_id,
            DurableOperationState::Prepared,
        )],
    )?;
    let mut commands = prior
        .ledger()
        .commands()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    commands.push(receipt.clone());
    let mut operations = prior
        .ledger()
        .operations()
        .into_iter()
        .cloned()
        .collect::<Vec<_>>();
    operations.push(control);
    let ledger = RuntimeOperationLedger::new(commands, operations)?;
    // That build worked the control on the run's own turn until completion.
    let lifecycle = working_lifecycle_for_root(
        crate::manifest::RuntimeOperationRoot::Turn(TurnId::try_from(uuid::Uuid::from_u128(
            0x96102,
        ))?),
        &ledger,
    )?;
    let topology = prior.topology();
    let loaded = store.open(topology.session_id).await?;
    let checkpoint = DriverState::new(
        prior.provenance().clone(),
        RuntimeTopology {
            session_id: topology.session_id,
            branch_id: topology.branch_id,
            checkpoint_id,
            parent_checkpoint_id: Some(topology.checkpoint_id),
            branch_revision: topology.branch_revision + 1,
            fork: topology.fork,
            line: topology.line,
            line_generation: topology.line_generation,
        },
        lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        RuntimeCanonicalState::new(
            prior.canonical().stable_prefix().clone(),
            prior.canonical().history().clone(),
            WorkingProjection::default(),
            prior.canonical().context().retained_for_exact_resume(),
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
            head_kind: crate::feed::FeedHeadKind::Working,
            next_op: checkpoint.ledger().next_op(),
            rows,
            facts: Vec::new(),
        })
        .await?;

    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open(
            "open:retained-shutdown",
            DurableSessionAddress::new(topology.session_id, topology.branch_id, checkpoint_id),
            durable_artifact_test_builder(workspace, artifact_test_model(0, 96_003)?),
        )
        .await?
    else {
        return Err("a retained idle shutdown did not reopen quiescent".into());
    };
    let reopened_state = reopened.checkpoint();
    assert_eq!(reopened_state.lifecycle(), &RuntimeLifecycle::Quiescent);
    assert!(reopened_state.ledger().commands().contains(&&receipt));
    assert!(
        reopened_state
            .ledger()
            .operations()
            .into_iter()
            .all(|record| record.operation_id() != op),
        "the unsettled control was kept"
    );
    let (indexes, _, _) = crate::runtime::continuation::rehydrate_runtime_indexes(
        &reopened_state,
        &BTreeMap::new(),
        true,
    )?;
    assert!(matches!(
        indexes.get(&shutdown_id).map(|entry| entry.effect),
        Some(crate::ActorCommandEffect::Shutdown)
    ));
    assert!(matches!(
        crate::runtime::feed_views::command_view(&receipt)?.kind,
        crate::feed::FeedCommandKind::Shutdown
    ));

    let conflict = reopened
        .command(TurnCommand::Cancel {
            command_id: shutdown_id,
            turn_id: root_turn,
        })
        .await?;
    assert_eq!(
        conflict
            .acknowledgement()
            .rejection()
            .map(ControlError::kind),
        Some(ControlErrorKind::IdentityConflict)
    );
    // The runtime the receipt names is gone; this one keeps admitting.
    let next = reopened
        .start(CommandId::new("after-retained-shutdown")?, "next prompt")
        .await?;
    assert!(next.acknowledgement().is_accepted());
    next.into_turn().ok_or("next turn")?.result().await?;
    reopened.shutdown().await?;
    Ok(())
}
