use super::*;
use crate::{CommandAckDisposition, ControlErrorKind};

async fn killed_owner_ack(trimmed: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let model = artifact_test_model(0, 48_000)?;
    let store = Arc::new(TestCreateStore::default());
    let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let original = runtime
        .create(
            "create:ack-reopen",
            durable_artifact_test_builder(Arc::clone(&workspace), Arc::clone(&model)),
        )
        .await?;
    let root = CommandId::new("root:ack-reopen")?;
    let submission = original.start(root.clone(), "accepted").await?;
    let root_seq = submission
        .acknowledgement()
        .feed_seq()
        .ok_or("root sequence")?;
    submission.into_turn().ok_or("root turn")?.result().await?;
    let rejected = CommandId::new("rejected:ack-reopen")?;
    let rejection = original
        .command(TurnCommand::Start {
            command_id: rejected.clone(),
            input: String::new().into(),
        })
        .await?;
    let rejected_seq = rejection
        .acknowledgement()
        .feed_seq()
        .ok_or("rejection sequence")?;
    let rejected_kind = rejection
        .acknowledgement()
        .rejection()
        .ok_or("recorded rejection")?
        .kind();
    // Move both admissions behind the head and its immediate parent.
    original.prompt("move head").await?.result().await?;
    let checkpoint = original.checkpoint();
    let address =
        DurableSessionAddress::new(original.session_id(), original.branch_id(), checkpoint.id());
    original.abort_driver_for_test();
    tokio::task::yield_now().await;
    if trimmed {
        let tail = lock_mutex(&store.feed_records)
            .last()
            .ok_or("feed tail")?
            .header()
            .seq
            .get();
        store.feed_retained_from.store(tail + 1, Ordering::Release);
    }
    // Both command rows survive independently of their feed records.
    let rows = store.open(address.session_id).await?;
    for command in [&root, &rejected] {
        assert!(
            rows.commands
                .iter()
                .any(|row| row.command == command.as_str())
        );
    }
    let DurableRuntimeOpen::Opened(reopened) = runtime
        .open(
            "open:ack-reopen",
            address,
            durable_artifact_test_builder(workspace, Arc::clone(&model)),
        )
        .await?
    else {
        return Err("quiescent reopen".into());
    };
    for (command, text, seq, rejection_kind) in [
        (root.clone(), "accepted", root_seq, None),
        (rejected, "", rejected_seq, Some(rejected_kind)),
    ] {
        let duplicate = reopened
            .command(TurnCommand::Start {
                command_id: command,
                input: text.into(),
            })
            .await?;
        let ack = duplicate.acknowledgement();
        assert!(duplicate.turn().is_none());
        if trimmed {
            assert_eq!(ack.disposition(), CommandAckDisposition::Rejected);
            assert_eq!(
                ack.rejection().map(ControlError::kind),
                Some(ControlErrorKind::Reclaimed)
            );
            assert_eq!(ack.feed_seq(), None);
        } else {
            assert_eq!(ack.disposition(), CommandAckDisposition::Duplicate);
            assert_eq!(
                ack.feed_seq(),
                Some(seq),
                "a rebuilt ack keeps its original admission sequence"
            );
            assert_eq!(ack.rejection().map(ControlError::kind), rejection_kind);
        }
    }
    let conflict = reopened
        .command(TurnCommand::Start {
            command_id: root,
            input: "different binding".into(),
        })
        .await?;
    assert_eq!(
        conflict
            .acknowledgement()
            .rejection()
            .map(ControlError::kind),
        Some(ControlErrorKind::IdentityConflict)
    );
    assert_eq!(
        reopened.checkpoint().id(),
        checkpoint.id(),
        "resubmissions do not publish another admission"
    );
    reopened.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn killed_owner_duplicate_ack_recovers_from_retained_feed() -> TestResult {
    killed_owner_ack(false).await
}

#[tokio::test]
async fn killed_owner_duplicate_ack_is_reclaimed_below_feed_retention_with_command_rows()
-> TestResult {
    killed_owner_ack(true).await
}

#[tokio::test]
async fn live_and_reopened_duplicates_below_feed_retention_are_reclaimed() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let model = artifact_test_model(0, 48_500)?;
    let agent = runtime
        .create(
            "create:live-trim",
            durable_artifact_test_builder(workspace.clone(), model.clone()),
        )
        .await?;
    let command = CommandId::new("root:live-trim")?;
    agent
        .start(command.clone(), "accepted")
        .await?
        .into_turn()
        .ok_or("turn")?
        .result()
        .await?;
    let tail = lock_mutex(&store.feed_records)
        .last()
        .ok_or("tail")?
        .header()
        .seq
        .get();
    store.feed_retained_from.store(tail + 1, Ordering::Release);
    let live = agent
        .command(TurnCommand::Start {
            command_id: command.clone(),
            input: "accepted".into(),
        })
        .await?;
    assert_eq!(
        live.acknowledgement().rejection().map(ControlError::kind),
        Some(ControlErrorKind::Reclaimed)
    );
    assert_eq!(live.acknowledgement().feed_seq(), None);
    let address = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        agent.checkpoint().id(),
    );
    agent.shutdown().await?;
    let DurableRuntimeOpen::Opened(reopened) = runtime
        .open(
            "open:live-trim",
            address,
            durable_artifact_test_builder(workspace, model),
        )
        .await?
    else {
        return Err("trimmed head did not reopen".into());
    };
    let duplicate = reopened
        .command(TurnCommand::Start {
            command_id: command,
            input: "accepted".into(),
        })
        .await?;
    assert_eq!(
        duplicate
            .acknowledgement()
            .rejection()
            .map(ControlError::kind),
        Some(ControlErrorKind::Reclaimed)
    );
    assert_eq!(duplicate.acknowledgement().feed_seq(), None);
    reopened.shutdown().await?;
    Ok(())
}
#[tokio::test]
async fn durable_open_reads_bounded_feed_pages_without_historical_rows() -> TestResult {
    for trimmed in [false, true] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let store = Arc::new(TestCreateStore::default());
        let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let model = artifact_test_model(0, 48_600)?;
        let agent = runtime
            .create(
                "create:open-budget",
                durable_artifact_test_builder(workspace.clone(), model.clone()),
            )
            .await?;
        for _ in 0..12 {
            agent.prompt("advance").await?.result().await?;
        }
        let checkpoint = agent.checkpoint();
        let address =
            DurableSessionAddress::new(agent.session_id(), agent.branch_id(), checkpoint.id());
        agent.shutdown().await?;
        let tail = store.feed_tail(address.session_id).await?.tail().get();
        if trimmed {
            store.feed_retained_from.store(tail + 1, Ordering::Release);
        }
        lock_mutex(&store.feed_read_budgets).clear();
        lock_mutex(&store.feed_read_ranges).clear();
        store.exact_reads.store(0, Ordering::Release);
        let DurableRuntimeOpen::Opened(reopened) = runtime
            .open(
                "open:budget",
                address,
                durable_artifact_test_builder(workspace, model),
            )
            .await?
        else {
            return Err("budget head did not reopen".into());
        };
        let budgets = lock_mutex(&store.feed_read_budgets).clone();
        assert_eq!(budgets.len(), usize::from(!trimmed));
        assert!(budgets.iter().all(|budget| *budget <= 256), "{budgets:?}");
        assert!(
            lock_mutex(&store.feed_read_ranges)
                .iter()
                .all(|(after, limit)| *after + u64::try_from(*limit).unwrap_or(u64::MAX) <= tail),
            "read beyond the session feed tail"
        );
        assert_eq!(store.exact_reads.load(Ordering::Acquire), 0);
        reopened.shutdown().await?;
    }
    Ok(())
}
