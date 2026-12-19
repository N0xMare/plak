use super::*;
use crate::runtime::terminal::encode_terminal_result_record;

#[tokio::test]
async fn outcome_unknown_recycle_preserves_high_water_and_admits_a_new_root() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let model = artifact_test_model(0, 0xF2_0000)?;
    model.unknown_outcome_from_call.store(0, Ordering::Release);
    let (registry, _) = session_update_registry(SessionUpdateFixtureMode::Active)?;
    let make = || session_update_builder(workspace.clone(), model.clone(), registry.clone());
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions.create("create:saturated-retask", make()?).await?;
    seed_expiring_command_receipts(&agent).await?;
    let original_command = CommandId::new("root:original")?;
    let result = agent
        .start(original_command.clone(), "unknown request")
        .await?
        .into_turn()
        .ok_or("original turn")?
        .result()
        .await?;
    assert!(matches!(
        result.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    let source = agent.checkpoint();
    let _ = agent.shutdown().await;
    let cut = source;
    let address = install_cut(&store, &cut)?;
    model
        .unknown_outcome_from_call
        .store(usize::MAX, Ordering::Release);
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:saturated-retask", address, make()?)
        .await
        .map_err(|error| format!("recycle open: {}", error.message()))?
    else {
        return Err("recycle did not reopen".into());
    };
    assert!(reopened.abandoned_turn().is_some());
    assert_eq!(
        reopened.checkpoint().lifecycle(),
        &RuntimeLifecycle::Quiescent
    );
    assert!(reopened.checkpoint().ledger().next_op() >= cut.ledger().next_op());
    assert_eq!(
        model.calls.load(Ordering::Acquire),
        1,
        "no recovery dispatch"
    );
    let original_terminal = terminal_evidence_bytes(&reopened.checkpoint(), &original_command)?;
    let before_retask = reopened.checkpoint();
    assert_refused_admission_is_atomic(&reopened, &store).await?;
    let next = reopened
        .start(CommandId::new("root:retask")?, "new task")
        .await
        .map_err(|error| format!("retask admission: {}", error.message()))?;
    assert!(
        next.acknowledgement().is_accepted(),
        "{:?}",
        next.acknowledgement()
    );
    let result = next.into_turn().ok_or("new turn")?.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(model.calls.load(Ordering::Acquire), 2);
    assert_expired_command_identity_is_reusable(&reopened).await?;
    assert_eq!(model.calls.load(Ordering::Acquire), 3);
    let reopened =
        assert_admission_crash_cuts(reopened, before_retask, &sessions, &store, make).await?;
    assert_eq!(
        model.calls.load(Ordering::Acquire),
        3,
        "cuts never dispatch"
    );
    assert_eq!(
        terminal_evidence_bytes(&reopened.checkpoint(), &original_command)?,
        original_terminal,
        "retention preserves the original terminal evidence"
    );
    reopened.shutdown().await?;
    Ok(())
}

async fn seed_expiring_command_receipts(agent: &Agent) -> TestResult {
    for sequence in 0..300 {
        let refused = agent
            .command(TurnCommand::Start {
                command_id: CommandId::new(format!("expired:{sequence}"))?,
                input: "".into(),
            })
            .await
            .map_err(|error| error.to_string())?;
        assert_eq!(
            refused
                .acknowledgement()
                .rejection()
                .ok_or("empty input refusal")?
                .kind(),
            ControlErrorKind::InvalidInput
        );
    }
    Ok(())
}

async fn assert_expired_command_identity_is_reusable(agent: &Agent) -> TestResult {
    let result = agent
        .start(
            CommandId::new("expired:0")?,
            "reuse pruned command identity",
        )
        .await
        .map_err(|error| format!("actor retained an expired command: {}", error.message()))?
        .into_turn()
        .ok_or("fresh command identity")?
        .result()
        .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    Ok(())
}

fn terminal_evidence_bytes(checkpoint: &DriverState, command: &CommandId) -> TestResult<Vec<u8>> {
    let terminal = terminal_record_at_checkpoint(checkpoint, command)?;
    let record = checkpoint
        .ledger()
        .operation(terminal.operation_id.0)
        .ok_or("terminal operation")?;
    let (true, Some(CommandReport::Terminal(evidence))) = (
        record.is_folded(),
        record.operation().as_command().and_then(CommandOp::report),
    ) else {
        return Err("terminal evidence is not finalized".into());
    };
    Ok(encode_terminal_result_record(evidence)?)
}

fn install_cut(store: &TestCreateStore, cut: &DriverState) -> TestResult<DurableSessionAddress> {
    store.rewind(cut.id())?;
    let address = DurableSessionAddress::new(
        cut.topology().session_id,
        cut.topology().branch_id,
        cut.id(),
    );
    Ok(address)
}

async fn assert_refused_admission_is_atomic(
    reopened: &Agent,
    store: &TestCreateStore,
) -> TestResult {
    let recovered = reopened.checkpoint();
    *lock_mutex(&store.reject_next_commit) = Some(SessionStoreError::admission_capacity(
        StoreCapacityBound::Checkpoints,
        57,
        64,
        StoreAdmission::Ordinary,
    ));
    let refused = reopened
        .command(TurnCommand::Start {
            command_id: CommandId::new("root:refused-retask")?,
            input: "new task".into(),
        })
        .await
        .map_err(|error| format!("refused admission: {error}"))?;
    let rejection = refused.acknowledgement().rejection().ok_or("refusal")?;
    assert_eq!(
        rejection.kind(),
        ControlErrorKind::StoragePressure,
        "{rejection}"
    );
    assert_eq!(reopened.checkpoint().id(), recovered.id());
    assert_eq!(reopened.checkpoint().ledger(), recovered.ledger());
    Ok(())
}

async fn assert_admission_crash_cuts(
    reopened: Agent,
    old: Arc<DriverState>,
    sessions: &DurableSessionRuntime,
    store: &TestCreateStore,
    make: impl Fn() -> TestResult<AgentBuilder>,
) -> TestResult<Agent> {
    // A cut before the admission CAS sees exactly the old high-water mark and no
    // new root. Reopen that cut, not an in-memory pruned intermediate.
    reopened.abort_driver_for_test();
    tokio::task::yield_now().await;
    let address = install_cut(store, &old)?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:before-admission-cut", address, make()?)
        .await?
    else {
        return Err("before-admission cut did not reopen".into());
    };
    assert_eq!(reopened.checkpoint().id(), old.id());
    assert_eq!(
        reopened.checkpoint().ledger().next_op(),
        old.ledger().next_op()
    );

    // Accept only the next commit, then halt the store as if the process
    // died immediately after admission and before root dispatch.
    let accepted = lock_mutex(&store.state).changes.len();
    store
        .halt_after_accepted_commit
        .store(accepted + 1, Ordering::Release);
    let command = CommandId::new("root:admission-cut")?;
    let turn = reopened
        .start(command.clone(), "cut task")
        .await?
        .into_turn()
        .ok_or("cut turn admitted")?;
    let _ = tokio::time::timeout(Duration::from_secs(30), turn.result()).await?;
    reopened.abort_driver_for_test();
    tokio::task::yield_now().await;
    let admission = {
        let state = lock_mutex(&store.state);
        assert_eq!(
            state.changes.len(),
            accepted + 1,
            "one atomic admission commit"
        );
        DriverState::from_rows(state.live.as_ref().ok_or("admission checkpoint")?)?
    };
    let ledger = admission.ledger();
    assert!(
        ledger
            .commands()
            .iter()
            .any(|record| record.command_id() == command.as_str())
    );
    assert_eq!(
        ledger.operations().last().ok_or("root operation")?.class(),
        OperationClass::Prepared
    );
    assert!(
        ledger
            .operations()
            .last()
            .ok_or("new sequence")?
            .operation_id()
            >= old.ledger().next_op()
    );
    store.commits_halted.store(false, Ordering::Release);
    let address = install_cut(store, &admission)?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:after-admission-cut", address, make()?)
        .await?
    else {
        return Err("after-admission cut did not reopen".into());
    };
    let duplicate = reopened
        .start(command, "cut task")
        .await?
        .into_result()
        .ok_or("admitted root survives cut")?
        .result()
        .await?;
    assert!(matches!(
        duplicate.outcome(),
        TurnResultOutcome::Cancelled(_)
    ));
    Ok(reopened)
}
