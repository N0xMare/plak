//! A restored effect decision: the calls after it, its cancel and abandon,
//! and a second crash before it is decided. The fixtures use the
//! ledger-retirement batch model and the ledger headroom hook.

use super::live_abandon::{history_text, terminal_records};
use super::*;

/// Asks for an effect decision only for the listed call ids.
struct DecideOnCalls(ToolPolicyRevision, Vec<u128>);

impl ToolPolicy for DecideOnCalls {
    fn revision(&self) -> ToolPolicyRevision {
        self.0.clone()
    }

    fn evaluate(&self, request: ToolPolicyRequest) -> ToolPolicyFuture {
        let decide = self
            .1
            .contains(&request.invocation().call_id().as_uuid().as_u128());
        Box::pin(async move {
            Ok(if decide {
                ToolPolicyDecision::DecisionRequired(EffectDecisionPrompt::new("approve one call"))
            } else {
                ToolPolicyDecision::Allowed
            })
        })
    }
}

/// One mutating batch of `probe` calls 0x6000.. whose `decide` calls need an
/// approval, over a tool that records what it ran.
struct DecisionBatch {
    workspace: Arc<WorkspacePolicy>,
    descriptor: ResolvedModelDescriptor,
    authority: RuntimeModelAuthority,
    model: Arc<plakous_test_support::ScriptedModel>,
    tool: Arc<plakous_test_support::ScriptedTool>,
    registry: FrozenToolRegistry,
    decide: Vec<u128>,
}

impl DecisionBatch {
    fn new(directory: &std::path::Path, calls: usize, decide: &[u128]) -> TestResult<Self> {
        let descriptor = durable_test_descriptor("test.route")?;
        let authority = artifact_authority(&descriptor, 1)?;
        let model = ledger_retirement::batch_model_for_calls(
            &descriptor,
            &authority,
            [vec![("probe".to_owned(), "{}".to_owned()); calls]],
        )?;
        let tool = Arc::new(plakous_test_support::ScriptedTool::new(
            (0..calls).map(|_| ToolOutcome::success_text("ok")),
        ));
        Ok(Self {
            workspace: Arc::new(WorkspacePolicy::host(directory, ".")?),
            descriptor,
            authority,
            model,
            registry: mutating_tool_registry_over(Arc::clone(&tool))?,
            tool,
            decide: decide.to_vec(),
        })
    }

    fn builder(&self) -> TestResult<AgentBuilder> {
        let configured = configured_test_model(
            self.model.clone(),
            self.descriptor.clone(),
            self.authority.clone(),
            &self.registry,
            LocalDurabilityDisposition::DurableRequired,
        )?;
        Ok(AgentBuilder::new(
            configured,
            self.registry.clone(),
            Arc::clone(&self.workspace),
        )
        .tool_policy(Arc::new(DecideOnCalls(
            ToolPolicyRevision::new("test.decide-on-calls", 1)?,
            self.decide.clone(),
        )))
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        ))
    }

    /// The call ids the tool ran, in order.
    fn ran(&self) -> Vec<u128> {
        self.tool
            .captured()
            .into_iter()
            .map(|invocation| invocation.call_id().as_uuid().as_u128())
            .collect()
    }
}

#[tokio::test]
async fn staged_reads_run_before_a_mutation_in_the_same_batch() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut batch = DecisionBatch::new(directory.path(), 2, &[])?;
    let mut registry = ToolRegistryBuilder::default();
    let mut calls = Vec::new();
    for (name, concurrency, effect) in [
        ("read", ToolConcurrency::Parallel, ToolEffect::ReadOnly),
        ("write", ToolConcurrency::Serial, ToolEffect::Mutating),
    ] {
        registry.register(ledger_retirement::probe_registration(
            name,
            batch.tool.clone(),
            concurrency,
            effect,
        )?)?;
        calls.push((name.to_owned(), "{}".to_owned()));
    }
    batch.registry = registry.freeze();
    batch.model =
        ledger_retirement::batch_model_for_calls(&batch.descriptor, &batch.authority, [calls])?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = sessions
        .create("create:read-write", batch.builder()?)
        .await?;
    let result = agent.prompt("read before writing").await?.result().await?;
    assert_eq!(batch.ran(), [0x6000, 0x6001], "{:?}", result.outcome());
    agent.shutdown().await?;
    Ok(())
}

/// Starts `command` and crashes its driver once the batch pauses for an
/// effect decision; returns that pause's address.
async fn crash_at_the_decision(
    sessions: &DurableSessionRuntime,
    batch: &DecisionBatch,
    name: &str,
    command: &CommandId,
) -> TestResult<DurableSessionAddress> {
    let original = sessions
        .create(&format!("create:{name}"), batch.builder()?)
        .await?;
    let _turn = original
        .start(command.clone(), "run the batch")
        .await?
        .into_turn()
        .ok_or("root unexpectedly duplicated")?;
    let address = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let checkpoint = original.checkpoint();
            if matches!(
                checkpoint.lifecycle(),
                RuntimeLifecycle::Working {
                    recovery_phase: WorkingRecoveryPhase::EffectDecision,
                    ..
                }
            ) {
                break DurableSessionAddress::new(
                    original.session_id(),
                    original.branch_id(),
                    checkpoint.id(),
                );
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    original.abort_driver_for_test();
    tokio::task::yield_now().await;
    Ok(address)
}

#[tokio::test]
async fn an_answer_at_the_advertised_expiry_cannot_start_the_tool() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
    let clock = reresolution_tests::SettableClock::at(10);
    let builder = batch
        .builder()?
        .identity_sources(clock.clone(), Arc::new(SystemIdGenerator));
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = sessions.create("create:live-expiry", builder).await?;
    let mut turn = agent.prompt("request approval").await?;
    let mut events = turn.take_events()?;
    let (decision, expiry) = loop {
        let event = events.recv().await?;
        if let AgentEventKind::EffectDecisionRequired {
            decision,
            expires_at,
            ..
        } = event.kind()
        {
            break (decision.clone(), *expires_at);
        }
    };
    clock.set(expiry.seconds());
    let error = turn
        .control()
        .allow_effect(decision, EffectDecisionAuditId::new("test:expired")?)
        .await
        .unwrap_err();
    assert_eq!(error.kind(), ControlErrorKind::Expired);
    tokio::time::timeout(Duration::from_secs(10), turn.result()).await??;
    assert_eq!(batch.ran(), [] as [u128; 0]);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn recovery_required_after_restore_drains_the_queued_turn() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
    batch.tool = Arc::new(plakous_test_support::ScriptedTool::new([
        ToolOutcome::outcome_unknown_text("uncertain write"),
    ]));
    batch.registry = mutating_tool_registry_over(batch.tool.clone())?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let address = crash_at_the_decision(
        &sessions,
        &batch,
        "unknown",
        &CommandId::new("root:unknown")?,
    )
    .await?;
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open("open:unknown", address, batch.builder()?)
        .await?
    else {
        return Err("expected decision".into());
    };
    let queued = agent.prompt("never run").await?;
    let decision = turn.pending_decision().ok_or("missing decision")?.clone();
    turn.control()
        .allow_effect(decision, EffectDecisionAuditId::new("test:unknown")?)
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(10), turn.result().result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::RecoveryRequired(_)),
        "{:?}",
        result.outcome()
    );
    let queued = tokio::time::timeout(Duration::from_secs(10), queued.result()).await??;
    assert!(
        matches!(
            queued.outcome(),
            TurnResultOutcome::Cancelled(_) | TurnResultOutcome::RecoveryRequired(_)
        ),
        "{:?}",
        queued.outcome()
    );
    assert_eq!(batch.ran(), [0x6000]);
    let _ = agent.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn accepted_controls_prevent_rearming_a_crashed_decision() -> TestResult {
    for action in ["steer", "cancel", "deny"] {
        let directory = tempfile::tempdir()?;
        let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
        let store = Arc::new(TestCreateStore::recording_snapshots());
        let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let mut address =
            crash_at_the_decision(&sessions, &batch, action, &CommandId::new("root:control")?)
                .await?;
        let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
            .open("open:before-control", address, batch.builder()?)
            .await?
        else {
            return Err("expected decision".into());
        };
        let decision = decode_restored_continuation(&agent.checkpoint())?.decision;
        match action {
            "steer" => {
                turn.control().steer("change course").await?;
            }
            "cancel" => {
                turn.control().cancel().await?;
            }
            _ => {
                turn.control()
                    .deny_tool(decision, ToolPolicyDenial::new("no"))
                    .await?;
            }
        }
        agent.abort_driver_for_test();
        tokio::task::yield_now().await;
        address.checkpoint_id = lock_mutex(&store.accepted_commits)
            .iter()
            .map(|(head, _)| head)
            .find(|head| {
                head.ledger().command_count() == 2 && decode_restored_continuation(head).is_ok()
            })
            .ok_or("missing control cut")?
            .id();
        store.rewind(address.checkpoint_id)?;
        let DurableRuntimeOpen::Opened(agent) = sessions
            .open("open:after-control", address, batch.builder()?)
            .await?
        else {
            return Err(format!("rearmed after {action}").into());
        };
        assert_eq!(batch.ran(), [] as [u128; 0]);
        assert!(
            agent
                .checkpoint()
                .ledger()
                .iter_operations()
                .all(LedgerOperation::is_folded)
        );
        assert!(committed_tool_result_texts(&agent.checkpoint())[0].contains("not started"));
        agent.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn restoring_a_decision_cancels_queued_roots_before_admission() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
    let sessions = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let mut address =
        crash_at_the_decision(&sessions, &batch, "queue", &CommandId::new("root:queue")?).await?;
    let DurableRuntimeOpen::RestoredWorking { agent, turn: _turn } = sessions
        .open("open:before-queue", address, batch.builder()?)
        .await?
    else {
        return Err("expected decision".into());
    };
    let id = CommandId::new("queued:root")?;
    let _queued = agent.start(id.clone(), "queued").await?;
    address.checkpoint_id = agent.checkpoint().id();
    agent.abort_driver_for_test();
    tokio::task::yield_now().await;
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open("open:after-queue", address, batch.builder()?)
        .await?
    else {
        return Err("lost decision".into());
    };
    let terminal = terminal_record_at_checkpoint(&agent.checkpoint(), &id)?;
    assert!(matches!(
        terminal.outcome,
        DurableTerminalOutcome::Cancelled(_)
    ));
    turn.control().cancel().await?;
    turn.result().result().await?;
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn an_unpublished_decision_reopens_as_not_started() -> TestResult {
    for close in [false, true] {
        let directory = tempfile::tempdir()?;
        let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
        let store = Arc::new(TestCreateStore::recording_snapshots());
        let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let command = CommandId::new("root:unpublished")?;
        let mut address = crash_at_the_decision(&sessions, &batch, "unpublished", &command).await?;
        address.checkpoint_id = lock_mutex(&store.accepted_commits)
            .iter()
            .map(|(head, _)| head)
            .find(|head| {
                head.ledger().operations().into_iter().any(|record| {
                    record.decision_continuation().is_some()
                        && record.class() == OperationClass::Prepared
                })
            })
            .ok_or("missing prepared decision")?
            .id();
        store.rewind(address.checkpoint_id)?;
        let mut builder = batch.builder()?;
        if close {
            builder =
                builder.closing_effect_decision_barriers(crate::AbandonmentCause::ProcessLost);
        }
        let DurableRuntimeOpen::Opened(agent) =
            sessions.open("open:unpublished", address, builder).await?
        else {
            return Err(format!("unpublished decision stranded the turn (close={close})").into());
        };
        assert!(
            agent
                .abandoned_turn()
                .is_some_and(crate::runtime::AbandonedTurnReport::nothing_started)
        );
        let results = committed_tool_result_texts(&agent.checkpoint());
        assert_eq!(results.len(), 1);
        assert!(results[0].contains("not started"));
        assert_eq!(batch.ran(), [] as [u128; 0]);
        agent.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn closing_a_decision_keeps_the_clipped_prefix_and_remaining_budget() -> TestResult {
    use crate::runtime::continuation::ContinuationToolSlot;

    let directory = tempfile::tempdir()?;
    let mut batch = DecisionBatch::new(directory.path(), 3, &[0x6001])?;
    batch.tool = Arc::new(plakous_test_support::ScriptedTool::new([
        ToolOutcome::success_text("x".repeat(16_000)),
        ToolOutcome::success_text("y".repeat(16_000)),
        ToolOutcome::outcome_unknown_text("uncertain write"),
    ]));
    batch.registry = mutating_tool_registry_over(batch.tool.clone())?;
    let builder = || -> TestResult<AgentBuilder> {
        Ok(batch
            .builder()?
            .config(AgentConfig::default().with_observation_budget_cap_bytes(Some(2_048))))
    };
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let original = sessions.create("create:clipped", builder()?).await?;
    let turn = original.prompt("run the batch").await?;
    let paused = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let head = original.checkpoint();
            if let Ok(frame) = decode_restored_continuation(&head) {
                break (head.id(), frame);
            }
            tokio::task::yield_now().await;
        }
    })
    .await?;
    turn.control()
        .allow_effect(
            paused.1.decision.clone(),
            EffectDecisionAuditId::new("test:clipped")?,
        )
        .await?;
    let terminal = turn.result().await?;
    assert!(matches!(
        terminal.outcome(),
        TurnResultOutcome::RecoveryRequired(_)
    ));
    let _ = original.shutdown().await;
    let ContinuationToolSlot::Completed { item, .. } = &paused.1.slots[0] else {
        return Err("missing completed prefix".into());
    };
    let interrupted =
        "tool invocation failed: probe was interrupted; it may have acted and was not retried";
    let unstarted = "tool invocation failed: probe was not started";
    for (cut, suffix) in [
        (
            terminal.checkpoint().id(),
            [
                crate::runtime::prompts::PLAKOUS_RUNTIME_OBSERVATION_EXHAUSTED,
                interrupted,
            ],
        ),
        (second_dispatch(&store)?, [interrupted, unstarted]),
        (paused.0, [unstarted, unstarted]),
    ] {
        store.rewind(cut)?;
        let address = DurableSessionAddress::new(original.session_id(), original.branch_id(), cut);
        let mut reopen = builder()?;
        if cut == paused.0 {
            reopen = reopen.closing_effect_decision_barriers(crate::AbandonmentCause::ProcessLost);
        }
        let DurableRuntimeOpen::Opened(agent) =
            sessions.open("open:clipped", address, reopen).await?
        else {
            return Err("decision was not closed".into());
        };
        let head = agent.checkpoint();
        let texts = committed_tool_result_texts(&head);
        assert_eq!(texts.len(), 3);
        assert!(
            texts[0].contains("omitted"),
            "recovered {} bytes",
            texts[0].len()
        );
        assert!(
            head.canonical()
                .projection()
                .items()
                .iter()
                .any(|result| result == item)
        );
        assert_eq!(texts[1..], suffix);
        assert_eq!(batch.ran(), [0x6000, 0x6001, 0x6002]);
        agent.shutdown().await?;
    }
    Ok(())
}

fn second_dispatch(store: &TestCreateStore) -> TestResult<CheckpointId> {
    Ok(lock_mutex(&store.accepted_commits)
        .iter()
        .map(|(head, _)| head)
        .find(|head| {
            head.ledger().operations().into_iter().any(|record| {
                matches!(
                    record.kind(),
                    DurableOperationKind::Effect {
                        source_index: 1,
                        ..
                    }
                ) && record.class() == OperationClass::Dispatched
            })
        })
        .ok_or("missing second dispatch")?
        .id())
}

#[tokio::test]
async fn crash_mid_batch_closes_calls_in_source_order_without_dispatch() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 3, &[0x6002])?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let command = CommandId::new("root:mid-batch")?;
    let mut address = crash_at_the_decision(&sessions, &batch, "mid-batch", &command).await?;
    address.checkpoint_id = second_dispatch(&store)?;
    store.rewind(address.checkpoint_id)?;
    let DurableRuntimeOpen::Opened(agent) = sessions
        .open("open:mid-batch", address, batch.builder()?)
        .await?
    else {
        return Err("interrupted batch did not close".into());
    };
    let results = committed_tool_result_texts(&agent.checkpoint());
    assert_eq!(results.len(), 3);
    assert_eq!(results[0], "ok");
    assert!(
        results[1].contains("probe")
            && results[1].contains("may have acted")
            && results[1].contains("not retried")
    );
    assert!(results[2].contains("not started"));
    assert_eq!(batch.ran(), [0x6000, 0x6001]);
    agent.shutdown().await?;
    Ok(())
}

/// A restored effect decision with calls after it runs the rest of the batch
/// in source order: the call before the pause is not run again, the approved
/// call runs once and the call after it runs once.
#[tokio::test]
async fn a_restored_decision_runs_the_calls_after_it_once_in_order() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 3, &[0x6001])?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let command = CommandId::new("root:decision-suffix")?;
    let address = crash_at_the_decision(&sessions, &batch, "decision-suffix", &command).await?;
    assert_eq!(batch.ran(), [0x6000]);
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open("open:decision-suffix", address, batch.builder()?)
        .await?
    else {
        return Err("pending decision did not restore as working".into());
    };
    let decision = turn
        .pending_decision()
        .ok_or("restored effect decision was absent")?
        .clone();
    turn.control()
        .allow_effect(
            decision,
            EffectDecisionAuditId::new("test:decision-suffix")?,
        )
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(10), turn.result().result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(batch.ran(), [0x6000, 0x6001, 0x6002]);
    agent.shutdown().await?;
    Ok(())
}

/// A paused frame's slots must be the calls its round's stored response
/// holds: an attempt whose response names other tools, with the same call
/// ids and plan, is not restored: the open leaves the checkpoint for
/// recovery and runs nothing more.
#[tokio::test]
async fn a_decision_whose_attempt_names_other_calls_refuses_restore() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 3, &[0x6001])?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let command = CommandId::new("root:decision-tampered")?;
    let address = crash_at_the_decision(&sessions, &batch, "decision-tampered", &command).await?;
    assert_eq!(batch.ran(), [0x6000]);
    let mut tampered = 0;
    {
        let mut state = lock_mutex(&store.state);
        let open = state
            .live
            .as_mut()
            .and_then(|rows| rows.open_root.as_mut())
            .ok_or("the paused root's rows")?;
        for body in open.attempts.iter_mut().filter_map(|row| row.body.as_mut()) {
            let text = std::str::from_utf8(body)?;
            if text.contains("ToolCalls") && text.contains("\"probe\"") {
                *body = text.replace("\"probe\"", "\"other\"").into_bytes();
                tampered += 1;
            }
        }
    }
    assert_eq!(tampered, 1, "one settled tool-call round");
    let opened = sessions
        .open("open:decision-tampered", address, batch.builder()?)
        .await?;
    let DurableRuntimeOpen::RecoveryRequired {
        address: unchanged, ..
    } = opened
    else {
        return Err("a frame whose calls differ from its attempt restored".into());
    };
    assert_eq!(unchanged, address);
    assert_eq!(batch.ran(), [0x6000]);
    Ok(())
}

/// The batch-headroom refusal applies to a restored batch's remaining calls:
/// once the ledger nears its bound, the rest of the batch is refused before
/// it is journaled, and a further reopen reads the same settled turn.
#[tokio::test]
async fn a_restored_decision_refuses_the_calls_past_the_batch_headroom() -> TestResult {
    // The lowered headroom is process-wide, so the body runs in a child.
    if std::env::var_os("PLAK_TEST_RESTORED_HEADROOM_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::a_restored_decision_refuses_the_calls_past_the_batch_headroom"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_RESTORED_HEADROOM_CHILD", "1")
            .env("PLAK_TEST_LEDGER_HEADROOM_LIMIT", "16")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let calls_in_batch = 16;
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), calls_in_batch, &[0x6000])?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let command = CommandId::new("root:restored-headroom")?;
    let address = crash_at_the_decision(&sessions, &batch, "restored-headroom", &command).await?;
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open("open:restored-headroom", address, batch.builder()?)
        .await?
    else {
        return Err("pending decision did not restore as working".into());
    };
    let decision = turn
        .pending_decision()
        .ok_or("restored effect decision was absent")?
        .clone();
    turn.control()
        .allow_effect(
            decision,
            EffectDecisionAuditId::new("test:restored-headroom")?,
        )
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(10), turn.result().result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    // Per call in source order: whether its result is the headroom refusal.
    let refusals = |result: &TurnResult| {
        result
            .conversation()
            .items()
            .iter()
            .flat_map(ConversationItem::blocks)
            .filter_map(|block| match block {
                ContentBlock::ToolResult(tool) => Some((
                    tool.call_id().as_uuid().as_u128(),
                    tool.parts().iter().any(|part| matches!(part, ToolResultPart::Text(text) if text.text().contains(crate::runtime::operation_record::BATCH_HEADROOM_REFUSAL))),
                )),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    // The closed turn's calls, from the phase rows that outlive its close.
    let journaled = |checkpoint: &DriverState| -> TestResult<BTreeSet<u128>> {
        Ok(store
            .stored_calls(checkpoint.id())?
            .into_iter()
            .filter_map(|op| match op.kind() {
                DurableOperationKind::Effect { call_id, .. } => Some(call_id.as_uuid().as_u128()),
                _ => None,
            })
            .collect())
    };
    let settled = refusals(&result);
    let ran = batch.ran();
    let calls = (0..calls_in_batch)
        .map(|index| 0x6000 + u128::try_from(index).unwrap_or(u128::MAX))
        .collect::<Vec<_>>();
    assert_eq!(
        settled.iter().map(|(call, _)| *call).collect::<Vec<_>>(),
        calls
    );
    // The calls before the bound ran once each, in order; every call after
    // it was refused and never journaled.
    assert!(!ran.is_empty() && ran.len() < calls_in_batch, "{ran:?}");
    assert_eq!(ran, calls[..ran.len()]);
    assert!(settled[..ran.len()].iter().all(|(_, refused)| !refused));
    assert!(settled[ran.len()..].iter().all(|(_, refused)| *refused));
    assert_eq!(
        journaled(result.checkpoint())?,
        ran.iter().copied().collect::<BTreeSet<_>>()
    );
    let address = DurableSessionAddress::new(
        agent.session_id(),
        agent.branch_id(),
        result.checkpoint().id(),
    );
    agent.shutdown().await?;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:restored-headroom-again", address, batch.builder()?)
        .await?
    else {
        return Err("the settled turn did not reopen quiescent".into());
    };
    let again = reopened
        .start(command, "run the batch")
        .await?
        .into_result()
        .ok_or("missing the settled turn's result")?
        .result()
        .await?;
    assert_eq!(again.turn_id(), result.turn_id());
    assert_eq!(again.checkpoint_id(), result.checkpoint_id());
    assert!(matches!(again.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(refusals(&again), settled);
    assert_eq!(batch.ran(), ran);
    reopened.shutdown().await?;
    Ok(())
}

/// The effect operation of the one pending decision in `checkpoint`.
fn pending_decision_operation(checkpoint: &DriverState) -> TestResult<u64> {
    let mut pending = checkpoint
        .ledger()
        .operations()
        .into_iter()
        .filter(|record| record.class() == OperationClass::DecisionRequired)
        .map(LedgerOperation::operation_id);
    let operation = pending.next().ok_or("no pending decision operation")?;
    if pending.next().is_some() {
        return Err("more than one pending decision operation".into());
    }
    Ok(operation)
}

/// Restores a one-call batch at its pending effect decision and ends the
/// turn with an abandon as process lost or with a plain cancel, while the
/// decision is still pending. Checks what both share: the turn is
/// cancelled, the session is quiescent, the decision's operation is
/// finalized, nothing ran or was replayed, and there is exactly one
/// terminal record.
async fn end_a_restored_decision(abandon: bool) -> TestResult<Arc<TurnResult>> {
    let name = if abandon {
        "restored-decision-abandon"
    } else {
        "restored-decision-cancel"
    };
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let command = CommandId::new(format!("root:{name}"))?;
    let address = crash_at_the_decision(&sessions, &batch, name, &command).await?;
    assert_eq!(batch.model.remaining_scenarios(), 1, "one model round ran");
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open(&format!("open:{name}"), address, batch.builder()?)
        .await?
    else {
        return Err("pending decision did not restore as working".into());
    };
    assert!(turn.pending_decision().is_some(), "the decision is pending");
    let decision = pending_decision_operation(&agent.checkpoint())?;
    if abandon {
        turn.control()
            .abandon(crate::AbandonmentCause::ProcessLost)
            .await?;
    } else {
        turn.control().cancel().await?;
    }
    let result = tokio::time::timeout(Duration::from_secs(30), turn.result().result()).await??;
    let TurnResultOutcome::Cancelled(_) = result.outcome() else {
        return Err(format!("expected a cancelled turn, got {:?}", result.outcome()).into());
    };
    assert!(
        matches!(result.checkpoint().lifecycle(), RuntimeLifecycle::Quiescent),
        "the ended restored turn left {:?}",
        result.checkpoint().lifecycle()
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let state = store
        .stored_calls(result.checkpoint().id())?
        .into_iter()
        .find(|record| record.operation_id() == decision)
        .map(|record| record.class())
        .ok_or("the restored decision's operation is gone")?;
    assert!(
        state == OperationClass::Folded,
        "the restored decision stays open: {state:?}"
    );
    assert!(batch.ran().is_empty(), "the decided tool never ran");
    assert_eq!(batch.model.remaining_scenarios(), 1, "no provider replay");
    assert_eq!(
        terminal_records(result.as_ref()).len(),
        1,
        "exactly one terminal record"
    );
    agent.shutdown().await?;
    Ok(result)
}

#[tokio::test]
async fn a_restored_decision_abandoned_as_process_lost_writes_the_abandonment_note() -> TestResult {
    let result = end_a_restored_decision(true).await?;
    let text = history_text(result.as_ref());
    assert!(
        !text.contains("the user cancelled"),
        "an owner loss must not say the operator cancelled: {text}"
    );
    // The decided call is an unrun effect, so nothing started.
    assert!(
        text.contains(
            "this turn was abandoned after the process was lost. Exact evidence proves the \
             tool its last round asked for never started"
        ),
        "{text}"
    );
    let records = terminal_records(result.as_ref());
    let report = records[0]
        .abandonment
        .as_ref()
        .ok_or("the cancelled terminal omitted its abandonment report")?;
    assert_eq!(report.cause(), crate::AbandonmentCause::ProcessLost);
    assert_eq!(report.claim(), crate::AbandonedTurnClaim::NothingStarted);
    Ok(())
}

#[tokio::test]
async fn a_restored_decision_plain_cancel_keeps_the_operator_note_and_null_report() -> TestResult {
    let result = end_a_restored_decision(false).await?;
    let text = history_text(result.as_ref());
    assert!(
        text.contains("the user cancelled the request above"),
        "a plain cancel keeps the operator note: {text}"
    );
    assert!(
        terminal_records(result.as_ref())[0].abandonment.is_none(),
        "a plain cancel must keep a null abandonment report"
    );
    Ok(())
}

/// A process cut while a reopened decision is still pending restores the
/// same decision again: nothing was dispatched or replayed in between, and
/// allowing it then runs the call once.
#[tokio::test]
async fn a_second_crash_at_the_reopened_decision_restores_it() -> TestResult {
    let directory = tempfile::tempdir()?;
    let batch = DecisionBatch::new(directory.path(), 1, &[0x6000])?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let command = CommandId::new("root:decision-crash-again")?;
    let address =
        crash_at_the_decision(&sessions, &batch, "decision-crash-again", &command).await?;
    let DurableRuntimeOpen::RestoredWorking {
        agent: reopened,
        turn,
    } = sessions
        .open("open:decision-crash-again", address, batch.builder()?)
        .await?
    else {
        return Err("pending decision did not restore as working".into());
    };
    let turn_id = turn.turn_id();
    let decision = turn
        .pending_decision()
        .ok_or("restored effect decision was absent")?
        .clone();
    // Cut only once the reopened driver is waiting on the decision again.
    let mut events = turn
        .take_turn()
        .ok_or("the restored turn was already taken")?
        .take_events()?;
    let republished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = events.recv().await?;
            if let AgentEventKind::EffectDecisionRequired { decision, .. } = event.kind() {
                break Ok::<_, Box<dyn std::error::Error>>(decision.clone());
            }
        }
    })
    .await??;
    assert_eq!(republished, decision);
    let checkpoint = reopened.checkpoint();
    let operation = pending_decision_operation(&checkpoint)?;
    let address =
        DurableSessionAddress::new(reopened.session_id(), reopened.branch_id(), checkpoint.id());
    // The second cut: the reopened driver ends without a decision.
    reopened.abort_driver_for_test();
    tokio::task::yield_now().await;
    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open("open:decision-crash-again-twice", address, batch.builder()?)
        .await?
    else {
        return Err("the decision did not restore after a second crash".into());
    };
    assert_eq!(turn.turn_id(), turn_id);
    assert_eq!(turn.pending_decision(), Some(&decision));
    let checkpoint = agent.checkpoint();
    assert_eq!(pending_decision_operation(&checkpoint)?, operation);
    assert!(
        checkpoint.ledger().operations().iter().all(|record| {
            !matches!(record.kind(), DurableOperationKind::Effect { .. })
                || !record.phase_kinds().contains(&PhaseKind::Dispatched)
        }),
        "nothing was dispatched across the two cuts"
    );
    assert!(batch.ran().is_empty(), "the decided tool never ran");
    assert_eq!(batch.model.remaining_scenarios(), 1, "no provider replay");
    turn.control()
        .allow_effect(
            decision,
            EffectDecisionAuditId::new("test:decision-crash-again")?,
        )
        .await?;
    let result = tokio::time::timeout(Duration::from_secs(10), turn.result().result()).await??;
    assert_eq!(result.turn_id(), turn_id);
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(batch.ran(), [0x6000], "the allowed call ran exactly once");
    assert_eq!(batch.model.remaining_scenarios(), 0);
    agent.shutdown().await?;
    let _ = reopened.shutdown().await;
    Ok(())
}
