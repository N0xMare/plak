//! A restored effect decision with calls after it. The fixtures use the
//! ledger-retirement batch model and the ledger headroom hook.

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
            ContextAdmissionRequirement::AnyBounded,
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
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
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
    let journaled = |checkpoint: &DriverState| {
        checkpoint
            .ledger()
            .operations()
            .into_iter()
            .filter_map(|op| match op.kind() {
                DurableOperationKind::Effect { call_id, .. } => Some(call_id.as_uuid().as_u128()),
                _ => None,
            })
            .collect::<BTreeSet<_>>()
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
        journaled(result.checkpoint()),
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
