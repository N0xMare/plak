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

/// Reopen links every control's receipt to the operation its admission
/// allocated, read from the stored column, so a steer and a cancel of one
/// turn are never cross-wired.
#[tokio::test]
async fn reopened_receipts_name_the_operations_their_controls_admitted() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let model = artifact_test_model(0, 48_400)?;
    // Hold the turn's only round open while both controls are admitted.
    let release = Arc::new(Notify::new());
    *lock_mutex(&model.held_call_release) = Some(release.clone());
    model.unknown_round_outcome.store(true, Ordering::Release);
    model.held_call.store(0, Ordering::Release);
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let runtime = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = runtime
        .create(
            "create:control-ops",
            durable_artifact_test_builder(workspace, Arc::clone(&model)),
        )
        .await?;
    let turn = agent.prompt("hold the round").await?;
    model.held_call_started.notified().await;
    turn.control().steer("queued steer").await?;
    // The ack answers at admission; `TurnControl::cancel` would wait for the
    // held round to join.
    let cancel = agent
        .command(TurnCommand::Cancel {
            command_id: CommandId::new("cancel:control-ops")?,
            turn_id: turn.id(),
        })
        .await?;
    assert_eq!(
        cancel.acknowledgement().disposition(),
        CommandAckDisposition::Accepted
    );
    release.notify_one();
    let _ = turn.result().await;
    let live = agent.checkpoint();
    let admitted = |state: &DriverState| -> Vec<(String, Option<u64>)> {
        state
            .ledger()
            .commands()
            .iter()
            .map(|command| (command.command_id().to_owned(), command.op()))
            .collect()
    };
    let live_ops = admitted(&live);
    assert_eq!(live_ops.len(), 3, "the root, the steer and the cancel");
    // The commit that admitted the cancel, read back as a reopen reads it.
    let reopened = lock_mutex(&store.accepted_commits)
        .iter()
        .map(|(state, _)| Arc::clone(state))
        .find(|state| state.ledger().command_count() == 3)
        .ok_or("the cancel's admission commit")?;
    assert_eq!(admitted(&reopened), live_ops);
    let mut ops = BTreeSet::new();
    for command in reopened.ledger().commands() {
        let operation = reopened
            .ledger()
            .command_operation(command)
            .ok_or("every control keeps its operation while its turn is open")?;
        assert_eq!(
            operation.request().bytes(),
            command.command_component().bytes()
        );
        ops.insert(operation.operation_id());
    }
    assert_eq!(ops.len(), 3);
    agent.abort_driver_for_test();
    Ok(())
}

/// Parks its first call until the turn cancels it; every later call
/// succeeds at once.
#[cfg(feature = "test-hooks")]
#[derive(Default)]
struct ParkFirstProbe {
    calls: AtomicUsize,
    first_started: Notify,
}

#[cfg(feature = "test-hooks")]
impl plakous_tools::ToolExecutor for ParkFirstProbe {
    fn execute(
        self: Arc<Self>,
        _invocation: ToolInvocation,
        context: plakous_tools::ToolContext,
    ) -> plakous_tools::ToolFuture {
        Box::pin(async move {
            if self.calls.fetch_add(1, Ordering::AcqRel) == 0 {
                self.first_started.notify_one();
                context.cancellation().cancelled().await;
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Cancelled,
                    "probe joined cancellation",
                ));
            }
            ToolOutcome::success_text("ok")
        })
    }
}

/// A cancel's receipt is kept, and a resubmission of it is a duplicate,
/// while it is inside the recent command window. Once later commands push
/// it out of the window, live retirement drops its operation and its
/// receipt together and the store forgets the id. A late duplicate (same
/// id, same bytes) is then admitted as a new command: its target turn is
/// long settled, so it is recorded as a fresh `Stale` rejection under a new
/// sequence, not recognized as a duplicate and not applied.
#[cfg(feature = "test-hooks")]
#[tokio::test]
async fn a_late_duplicate_of_a_retired_cancel_is_a_fresh_stale_rejection() -> TestResult {
    // The lowered retirement high water is process-wide, so the body runs
    // in a child.
    if std::env::var_os("PLAK_TEST_RETIRED_CONTROL_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::a_late_duplicate_of_a_retired_cancel_is_a_fresh_stale_rejection"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_RETIRED_CONTROL_CHILD", "1")
            .env("PLAK_TEST_LEDGER_RETIREMENT_HIGH_WATER", "16")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    // The cancelled turn's one call, then the later turn's batches.
    let model = ledger_retirement::batch_model_for_calls(
        &descriptor,
        &authority,
        std::iter::once(1)
            .chain(std::iter::repeat_n(6, 4))
            .map(|count| vec![("probe".to_owned(), "{}".to_owned()); count]),
    )?;
    let probe = Arc::new(ParkFirstProbe::default());
    let registry = ledger_retirement::probe_registry(
        probe.clone(),
        ToolConcurrency::Parallel,
        ToolEffect::ReadOnly,
    )?;
    let configured = configured_test_model(
        model.clone(),
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
        ContextAdmissionRequirement::AnyBounded,
    )?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:retired-control",
            AgentBuilder::new(configured, registry, workspace)
                .tool_policy(Arc::new(AlwaysAllowPolicy))
                .request_policy(AgentRequestPolicy::new(
                    GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
                    ReasoningPolicy::Disabled,
                ))
                .identity_sources(
                    Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
                    Arc::new(SystemIdGenerator),
                ),
        )
        .await?;
    let turn = agent.prompt("park the probe").await?;
    let cancelled_turn = turn.id();
    probe.first_started.notified().await;
    let cancel_id = CommandId::new("cancel:retired-control")?;
    let cancel = || TurnCommand::Cancel {
        command_id: cancel_id.clone(),
        turn_id: cancelled_turn,
    };
    let original = agent.command(cancel()).await?.acknowledgement().clone();
    assert_eq!(original.disposition(), CommandAckDisposition::Accepted);
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Cancelled(_)));
    let receipt = |state: &DriverState| {
        state
            .ledger()
            .commands()
            .into_iter()
            .find(|command| command.command_id() == cancel_id.as_str())
            .cloned()
    };
    let cancel_op = receipt(result.checkpoint())
        .and_then(|command| command.op())
        .ok_or("the cancel's receipt names its operation")?;
    // Inside the window a resubmission is the recorded duplicate.
    let early = agent.command(cancel()).await?.acknowledgement().clone();
    assert_eq!(early.disposition(), CommandAckDisposition::Duplicate);
    assert_eq!(early.sequence(), original.sequence());
    assert_eq!(early.feed_seq(), original.feed_seq());
    // Push the cancel out of the 256-command window.
    for index in 0..256 {
        let filler = agent
            .command(TurnCommand::Steer {
                command_id: CommandId::new(format!("steer:filler-{index}"))?,
                turn_id: cancelled_turn,
                input: "too late".into(),
            })
            .await?;
        assert_eq!(
            filler.acknowledgement().disposition(),
            CommandAckDisposition::Rejected
        );
    }
    let receipt_kept = receipt(&agent.checkpoint()).is_some();
    assert!(receipt_kept, "only live retirement drops the receipt");
    // A later turn whose rounds cross the lowered high water retires the
    // settled cancel's operation and, with it, its receipt.
    let later = agent.prompt("run the batches").await?.result().await?;
    assert!(matches!(later.outcome(), TurnResultOutcome::Completed(_)));
    let checkpoint = agent.checkpoint();
    assert!(
        checkpoint.ledger().operation(cancel_op).is_none(),
        "retirement dropped the cancel's operation"
    );
    assert!(
        receipt(&checkpoint).is_none(),
        "retirement dropped the cancel's receipt"
    );
    assert!(
        store
            .open(checkpoint.topology().session_id)
            .await?
            .commands
            .iter()
            .all(|row| row.command != cancel_id.as_str()),
        "the store forgot the retired id"
    );
    let commands_before = checkpoint.ledger().command_count();
    let late = agent.command(cancel()).await?;
    assert!(late.turn().is_none());
    let late = late.acknowledgement().clone();
    assert_eq!(late.disposition(), CommandAckDisposition::Rejected);
    assert_eq!(
        late.rejection().map(ControlError::kind),
        Some(ControlErrorKind::Stale)
    );
    assert!(late.sequence() > original.sequence(), "a new admission");
    assert_ne!(late.feed_seq(), original.feed_seq());
    let checkpoint = agent.checkpoint();
    assert_eq!(checkpoint.ledger().command_count(), commands_before + 1);
    let recorded = receipt(&checkpoint).ok_or("the late cancel is recorded")?;
    assert_eq!(recorded.disposition(), DurableCommandDisposition::Rejected);
    assert_eq!(recorded.op(), None, "the rejection admitted no operation");
    assert!(matches!(
        checkpoint.lifecycle(),
        RuntimeLifecycle::Quiescent
    ));
    agent.shutdown().await?;
    Ok(())
}
