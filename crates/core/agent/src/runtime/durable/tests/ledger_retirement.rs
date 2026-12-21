use super::*;
use crate::tool_runtime::{ToolRuntimeConfig, ToolScheduler};
use plakous_test_support::{ExpectedRequest, ModelScenario, ScenarioStart, ScenarioStep};

struct LastCallDecisionPolicy(Arc<AtomicUsize>);

impl ToolPolicy for LastCallDecisionPolicy {
    fn revision(&self) -> ToolPolicyRevision {
        ToolPolicyRevision::new("test.headroom-decision", 1).expect("fixed revision")
    }
    fn evaluate(&self, request: ToolPolicyRequest) -> ToolPolicyFuture {
        let decision = if request.invocation().call_id().as_uuid() == uuid::Uuid::from_u128(0x6017)
        {
            self.0.fetch_add(1, Ordering::AcqRel);
            ToolPolicyDecision::DecisionRequired(EffectDecisionPrompt::new(
                "last call requires approval",
            ))
        } else {
            ToolPolicyDecision::Allowed
        };
        Box::pin(async move { Ok(decision) })
    }
}

#[tokio::test]
async fn top_level_headroom_refusal_is_definite_source_ordered_and_prejournal() -> TestResult {
    if std::env::var_os("PLAK_TEST_HEADROOM_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::top_level_headroom_refusal_is_definite_source_ordered_and_prejournal"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        for (parallel, decision) in [("0", "0"), ("1", "0"), ("1", "1")] {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", name, "--nocapture"])
                .env("PLAK_TEST_HEADROOM_CHILD", "1")
                .env("PLAK_TEST_LEDGER_HEADROOM_LIMIT", "32")
                .env("PLAK_TEST_HEADROOM_PARALLEL", parallel)
                .env("PLAK_TEST_HEADROOM_LAST_DECISION", decision)
                .output()?;
            assert!(
                output.status.success(),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = batch_model(&descriptor, &authority, [24])?;
    let registry = headroom_registry()?;
    let configured = configured_test_model(
        model.clone(),
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let decisions = Arc::new(AtomicUsize::new(0));
    let policy: Arc<dyn ToolPolicy> =
        if std::env::var("PLAK_TEST_HEADROOM_LAST_DECISION").as_deref() == Ok("1") {
            Arc::new(LastCallDecisionPolicy(decisions.clone()))
        } else {
            Arc::new(AlwaysAllowPolicy)
        };
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:headroom",
            AgentBuilder::new(configured, registry, workspace)
                .tool_policy(policy)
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
    let result = agent.prompt("call the whole batch").await?.result().await?;
    assert_headroom_result(&result, &store)?;
    assert_eq!(
        decisions.load(Ordering::Acquire),
        0,
        "a refusal must not be followed by a decision barrier"
    );
    assert_eq!(model.captured_plans().len(), 2);
    agent.shutdown().await?;
    Ok(())
}

fn headroom_registry() -> TestResult<FrozenToolRegistry> {
    if std::env::var("PLAK_TEST_HEADROOM_PARALLEL").as_deref() != Ok("1") {
        return Ok(session_update_registry(SessionUpdateFixtureMode::Active)?.0);
    }
    probe_registry(
        Arc::new(CountingProbe::default()),
        ToolConcurrency::Parallel,
        ToolEffect::ReadOnly,
    )
}

#[derive(Default)]
struct CountingProbe(AtomicUsize);

impl plakous_tools::ToolExecutor for CountingProbe {
    fn execute(
        self: Arc<Self>,
        _invocation: ToolInvocation,
        _context: plakous_tools::ToolContext,
    ) -> plakous_tools::ToolFuture {
        self.0.fetch_add(1, Ordering::AcqRel);
        Box::pin(async { ToolOutcome::success_text("ok") })
    }
}

pub(super) fn probe_registry(
    probe: Arc<dyn plakous_tools::ToolExecutor>,
    concurrency: ToolConcurrency,
    effect: ToolEffect,
) -> TestResult<FrozenToolRegistry> {
    let mut registry = ToolRegistryBuilder::default();
    registry.register(probe_registration("probe", probe, concurrency, effect)?)?;
    Ok(registry.freeze())
}

pub(super) fn probe_registration(
    name: &str,
    probe: Arc<dyn plakous_tools::ToolExecutor>,
    concurrency: ToolConcurrency,
    effect: ToolEffect,
) -> TestResult<ToolRegistration> {
    let definition = ToolDefinition::new(
        ToolName::new(name)?,
        "1.0.0",
        "Parallel headroom probe.",
        ToolInputContract::structured(
            json!({"$schema":"https://json-schema.org/draft/2020-12/schema","type":"object","properties":{},"required":[],"additionalProperties":false}),
        )?,
        ToolOutputContract::model_content(128, 1_048_576)?,
        concurrency,
        effect,
    )?;
    Ok(ToolRegistration::new(
        RegisteredToolId::new(format!("{name}.registration"))?,
        ToolExecutorId::new(format!("{name}.executor"))?,
        plakous_tools::ToolExecutorBindingIdentity::new(1, &[b"probe.executor"])?,
        definition,
        probe,
    ))
}

#[derive(Default)]
struct OrderedDispatchProbe {
    started: AtomicUsize,
    second_finished: Notify,
    hold_first: bool,
    first_release: Notify,
    unknown_first: bool,
}

impl plakous_tools::ToolExecutor for OrderedDispatchProbe {
    fn dispatch_concurrency(
        &self,
        invocation: &ToolInvocation,
        _environment: &ExecutionEnvironment,
    ) -> Option<ToolConcurrency> {
        let id = invocation.call_id().as_uuid().as_u128();
        if self.hold_first && id == 0x6002 {
            return None;
        }
        let resource = plakous_model::ToolResourceKey::new(match id {
            0x6001 => "test:independent",
            0x6002 if self.unknown_first => "test:sibling",
            _ => "test:shared",
        })
        .ok()?;
        Some(ToolConcurrency::ResourceExclusive(vec![resource]))
    }

    fn execute(
        self: Arc<Self>,
        invocation: ToolInvocation,
        _context: plakous_tools::ToolContext,
    ) -> plakous_tools::ToolFuture {
        Box::pin(async move {
            let previous = self.started.fetch_add(1, Ordering::AcqRel);
            let id = invocation.call_id().as_uuid().as_u128();
            match id {
                0x6000 if self.hold_first => self.first_release.notified().await,
                0x6000 => self.second_finished.notified().await,
                0x6001 => self.second_finished.notify_one(),
                0x6002 if self.unknown_first || previous == 2 => {}
                _ => return ToolOutcome::failure_text("conflicting mutation started too early"),
            }
            if id == 0x6000 && self.unknown_first {
                return ToolOutcome::outcome_unknown_text("uncertain write");
            }
            ToolOutcome::success_text(format!("{id:x}"))
        })
    }
}

#[tokio::test]
async fn grouped_tool_preparation_and_mutation_settlement_keep_source_order() -> TestResult {
    const CALLS: usize = 3;
    for effect in [ToolEffect::ReadOnly, ToolEffect::Mutating] {
        let directory = tempfile::tempdir()?;
        let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
        let store = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let descriptor = durable_test_descriptor("test.route")?;
        let authority = artifact_authority(&descriptor, 1)?;
        let model = batch_model(&descriptor, &authority, [CALLS])?;
        let probe = Arc::new(OrderedDispatchProbe::default());
        let registry = probe_registry(probe.clone(), ToolConcurrency::Serial, effect)?;
        let old_executor = Arc::new(CountingProbe::default());
        let old_registry = probe_registry(old_executor.clone(), ToolConcurrency::Serial, effect)?;
        assert_eq!(
            registry.registry_identity_digest()?,
            old_registry.registry_identity_digest()?
        );
        let builder = |registry| -> TestResult<AgentBuilder> {
            let configured = configured_test_model(
                model.clone(),
                descriptor.clone(),
                authority.clone(),
                &registry,
                LocalDurabilityDisposition::DurableRequired,
            )?;
            Ok(
                AgentBuilder::new(configured, registry, Arc::clone(&workspace))
                    .tool_scheduler(ToolScheduler::new(2)?, ToolRuntimeConfig::new(2)?)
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
        };
        let agent = sessions
            .create("create:parallel-tool-group", builder(registry)?)
            .await?;
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            agent.prompt("run the tool batch").await?.result().await
        })
        .await??;
        assert!(
            matches!(result.outcome(), TurnResultOutcome::Completed(_)),
            "{:?}",
            result.outcome()
        );
        assert_eq!(probe.started.load(Ordering::Acquire), CALLS);
        let plans = model.captured_plans();
        let plan = plans.last().ok_or("next model request missing")?;
        let texts = plan
            .request()
            .input()
            .items()
            .iter()
            .flat_map(ConversationItem::blocks)
            .filter_map(|block| match block {
                ContentBlock::ToolResult(result) => Some(result),
                _ => None,
            })
            .map(|result| match result.parts() {
                [ToolResultPart::Text(text)] if result.kind() == ToolResultKind::Success => {
                    Ok(text.text())
                }
                _ => Err("invalid result"),
            })
            .collect::<Result<Vec<_>, _>>()?;
        assert_eq!(texts, ["6000", "6001", "6002"]);
        // The closed turn's calls, from the phase rows that outlive its close.
        let operations = store.stored_calls(result.checkpoint().id())?;
        let prepared = operations
            .iter()
            .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
            .map(|record| store.call_prepared_at(record.operation_id()))
            .collect::<Vec<_>>();
        assert_eq!(prepared.len(), CALLS);
        assert_eq!(prepared[0], prepared[1]);
        assert_eq!(prepared[1] == prepared[2], effect == ToolEffect::ReadOnly);
        let address = DurableSessionAddress::new(
            agent.session_id(),
            agent.branch_id(),
            agent.checkpoint().id(),
        );
        agent.shutdown().await?;
        let DurableRuntimeOpen::Opened(reopened) = sessions
            .open("open:parallel-tool-group", address, builder(old_registry)?)
            .await?
        else {
            return Err("settled tool group did not reopen exactly".into());
        };
        assert_eq!(
            reopened.checkpoint().canonical().history().identity(),
            result.checkpoint().canonical().history().identity(),
        );
        assert_eq!(old_executor.0.load(Ordering::Acquire), 0);
        reopened.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn steering_a_mutation_group_settles_running_work_and_proves_no_dispatch_for_queued_work()
-> TestResult {
    Box::pin(check_steered_mutation_group(false)).await
}

#[tokio::test]
async fn steering_before_mutation_group_flush_never_claims_the_staged_member() -> TestResult {
    Box::pin(check_steered_mutation_group(true)).await
}

#[derive(Default)]
struct HoldSecondPolicy {
    waiting: Arc<Notify>,
    release: Arc<Notify>,
}

impl ToolPolicy for HoldSecondPolicy {
    fn revision(&self) -> ToolPolicyRevision {
        ToolPolicyRevision::new("test.hold-second", 1).expect("fixed revision")
    }

    fn evaluate(&self, request: ToolPolicyRequest) -> ToolPolicyFuture {
        let second = request.invocation().call_id().as_uuid().as_u128() == 0x6001;
        if !second {
            return Box::pin(async { Ok(ToolPolicyDecision::Allowed) });
        }
        // The owned synchronization crosses the policy's static future.
        let waiting = self.waiting.clone();
        let release = self.release.clone();
        Box::pin(async move {
            waiting.notify_one();
            release.notified().await;
            Ok(ToolPolicyDecision::Allowed)
        })
    }
}

async fn check_steered_mutation_group(before_flush: bool) -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = batch_model(&descriptor, &authority, [3])?;
    let probe = Arc::new(OrderedDispatchProbe {
        hold_first: true,
        ..Default::default()
    });
    let hold = Arc::new(HoldSecondPolicy::default());
    let policy: Arc<dyn ToolPolicy> = if before_flush {
        hold.clone()
    } else {
        Arc::new(AlwaysAllowPolicy)
    };
    let sink = Arc::new(RecordingTelemetrySink {
        observations: Mutex::new(Vec::new()),
    });
    let registry = probe_registry(probe.clone(), ToolConcurrency::Serial, ToolEffect::Mutating)?;
    let configured = configured_test_model(
        model,
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let agent = sessions
        .create(
            "create:steer-mutation-group",
            AgentBuilder::new(configured, registry, workspace)
                .tool_scheduler(ToolScheduler::new(1)?, ToolRuntimeConfig::new(1)?)
                .tool_policy(policy)
                .telemetry(Arc::new(TelemetryEmitter::enabled(sink.clone())))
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
    let turn = agent.prompt("run the mutations").await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        if before_flush {
            hold.waiting.notified().await;
        } else {
            wait_for_scheduler_count(&probe.started, 1).await;
        }
    })
    .await?;
    turn.control().steer("do not start any more tools").await?;
    hold.release.notify_one();
    probe.first_release.notify_one();
    let result = tokio::time::timeout(Duration::from_secs(20), turn.result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(
        probe.started.load(Ordering::Acquire),
        usize::from(!before_flush)
    );
    // The closed turn's calls, from the phase rows that outlive its close.
    let operations = store.stored_calls(result.checkpoint().id())?;
    let effects = operations
        .iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
        .collect::<Vec<_>>();
    assert_eq!(effects.len(), 3);
    if before_flush {
        assert!(!effects[0].phase_kinds().contains(&PhaseKind::Claimed));
    } else {
        assert!(effects[0].phase_kinds().contains(&PhaseKind::Settled {
            not_dispatched: false
        }));
        assert!(lock_mutex(&sink.observations).iter().any(|observation| {
            observation
                .context()
                .call_id()
                .is_some_and(|call| call.as_uuid().as_u128() == 0x6001)
                && matches!(
                    observation.kind(),
                    TelemetryObservationKind::JobPreempted {
                        kind: crate::JobPreemption::Superseded
                    }
                )
        }));
    }
    for effect in &effects[usize::from(!before_flush)..] {
        assert!(effect.proven_not_dispatched());
    }
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn unknown_group_member_remains_uncertain_while_its_siblings_settle() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let probe = Arc::new(OrderedDispatchProbe {
        unknown_first: true,
        ..Default::default()
    });
    let registry = probe_registry(probe.clone(), ToolConcurrency::Serial, ToolEffect::Mutating)?;
    let builder = || -> TestResult<AgentBuilder> {
        let configured = configured_test_model(
            batch_model(&descriptor, &authority, [3])?,
            descriptor.clone(),
            authority.clone(),
            &registry,
            LocalDurabilityDisposition::DurableRequired,
        )?;
        Ok(
            AgentBuilder::new(configured, registry.clone(), Arc::clone(&workspace))
                .tool_scheduler(ToolScheduler::new(3)?, ToolRuntimeConfig::new(3)?)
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
    };
    let agent = sessions
        .create("create:unknown-mutation-group", builder()?)
        .await?;
    let command = CommandId::new("root:unknown-mutation-group")?;
    let input = "run three disjoint mutations";
    let turn = agent
        .start(command.clone(), input)
        .await?
        .into_turn()
        .ok_or("expected a new turn")?;
    let result = tokio::time::timeout(Duration::from_secs(20), turn.result()).await??;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::RecoveryRequired(error) if error.kind() == AgentErrorKind::OutcomeUnknown),
        "{:?}",
        result.outcome()
    );
    assert_eq!(probe.started.load(Ordering::Acquire), 3);
    let checkpoint = result.checkpoint();
    let operations = checkpoint.ledger().operations();
    let effects = operations
        .iter()
        .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
        .collect::<Vec<_>>();
    assert_eq!(effects.len(), 3);
    assert_eq!(effects[0].class(), OperationClass::Unresolved);
    for effect in &effects[1..] {
        assert!(effect.completed());
        assert_eq!(
            store.call_prepared_at(effects[0].operation_id()),
            store.call_prepared_at(effect.operation_id())
        );
    }
    let address =
        DurableSessionAddress::new(agent.session_id(), agent.branch_id(), checkpoint.id());
    let _ = agent.shutdown().await;
    let DurableRuntimeOpen::Opened(reopened) = sessions
        .open("open:unknown-mutation-group", address, builder()?)
        .await?
    else {
        return Err("uncertain group did not reopen to its exact recovery result".into());
    };
    let head = reopened.checkpoint();
    let results = committed_tool_result_texts(&head);
    assert_eq!(results.len(), 3);
    assert!(results[0].contains("may have acted") && results[0].contains("not retried"));
    assert_eq!(results[1..], ["6001", "6002"]);
    assert!(matches!(head.canonical().history().segments().iter().last()
        .and_then(|segment| segment.items().last()).map(ConversationItem::blocks),
        Some([ContentBlock::Text(note)]) if note.text().contains("Check the workspace")));
    let duplicate = reopened
        .start(command, input)
        .await?
        .into_result()
        .ok_or("missing exact historical result")?
        .result()
        .await?;
    assert!(
        matches!(duplicate.outcome(), TurnResultOutcome::RecoveryRequired(error) if error.kind() == AgentErrorKind::OutcomeUnknown)
    );
    assert_eq!(duplicate.turn_id(), result.turn_id());
    assert_eq!(duplicate.checkpoint_id(), checkpoint.id());
    assert_eq!(duplicate.checkpoint().id(), checkpoint.id());
    assert_eq!(
        probe.started.load(Ordering::Acquire),
        3,
        "reopen redispatched an effect"
    );
    reopened.shutdown().await?;
    Ok(())
}

fn batch_model(
    descriptor: &ResolvedModelDescriptor,
    authority: &RuntimeModelAuthority,
    batches: impl IntoIterator<Item = usize>,
) -> TestResult<Arc<plakous_test_support::ScriptedModel>> {
    batch_model_for_calls(
        descriptor,
        authority,
        batches
            .into_iter()
            .map(|count| vec![("probe".to_owned(), "{}".to_owned()); count]),
    )
}

pub(super) fn batch_model_for_calls(
    descriptor: &ResolvedModelDescriptor,
    authority: &RuntimeModelAuthority,
    batches: impl IntoIterator<Item = Vec<(String, String)>>,
) -> TestResult<Arc<plakous_test_support::ScriptedModel>> {
    let digest = Digest::sha256(DigestDomain::RequestPlan, 1, &[b"headroom batch"])?;
    let response = |index, blocks, finish| -> TestResult<ModelScenario> {
        let item = ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(index))?,
            Actor::Assistant,
            blocks,
            Provenance::ModelOutput,
        )?;
        Ok(ModelScenario::new(
            ExpectedRequest::Any,
            ScenarioStart::Immediate,
            vec![
                ScenarioStep::Emit(ModelEvent::ResponseStarted(ResponseStarted::new(
                    None, digest,
                ))),
                ScenarioStep::Emit(ModelEvent::ResponseCompleted(ModelResponse::new(
                    vec![item],
                    FinishDetails::new(finish, None),
                    None,
                    None,
                    digest,
                ))),
            ],
        ))
    };
    let mut scenarios = Vec::new();
    let mut ordinal = 0;
    for (round, batch) in batches.into_iter().enumerate() {
        let per_batch = batch.len();
        let calls = batch
            .into_iter()
            .enumerate()
            .map(|(index, (name, arguments))| {
                Ok(ContentBlock::ToolCall(ToolCallBlock::new(
                    CallId::try_from(uuid::Uuid::from_u128(
                        0x6000 + u128::try_from(ordinal + index)?,
                    ))?,
                    ToolName::new(name)?,
                    ToolExecutionOwner::Local,
                    ToolCallState::Requested,
                    ToolCorrelation::default(),
                    arguments,
                )?))
            })
            .collect::<TestResult<Vec<_>>>()?;
        scenarios.push(response(
            0x7000 + u128::try_from(round)?,
            calls,
            FinishReason::ToolCalls,
        )?);
        ordinal += per_batch;
    }
    scenarios.push(response(
        0x7000 + u128::try_from(scenarios.len())?,
        vec![ContentBlock::Text(TextBlock::new("done", None)?)],
        FinishReason::Stop,
    )?);
    Ok(Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), scenarios)
            .with_runtime_authority(authority.clone())
            .with_context_observation(CountObservation::new(
                "agent-scripted-counter",
                "agent-scripted-exact-v1",
                64,
            )?),
    ))
}

fn assert_headroom_result(result: &TurnResult, store: &TestCreateStore) -> TestResult {
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert!(result.recovery_operation().is_none());
    let results = result
        .conversation()
        .items()
        .iter()
        .flat_map(ConversationItem::blocks)
        .filter_map(|block| match block {
            ContentBlock::ToolResult(result) => Some(result),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results.len(), 24);
    let effects = lock_mutex(&store.accepted_commits)
        .iter()
        .flat_map(|(checkpoint, _)| {
            checkpoint
                .ledger()
                .operations()
                .into_iter()
                .filter_map(|record| match record.kind() {
                    DurableOperationKind::Effect { call_id, .. } => Some(*call_id),
                    _ => None,
                })
        })
        .collect::<BTreeSet<_>>();
    assert!(!effects.is_empty() && effects.len() < results.len());
    assert_eq!(
        result.usage().local_tool_attempts(),
        u64::try_from(effects.len())?
    );
    for (index, result) in results.iter().enumerate() {
        assert_eq!(
            result.call_id(),
            CallId::try_from(uuid::Uuid::from_u128(0x6000 + u128::try_from(index)?))?
        );
        if effects.contains(&result.call_id()) {
            continue;
        }
        assert_eq!(result.kind(), ToolResultKind::Failure);
        assert!(result.parts().iter().any(|part| matches!(part, ToolResultPart::Text(text) if text.text().contains(crate::runtime::operation_record::BATCH_HEADROOM_REFUSAL))));
    }
    Ok(())
}

#[tokio::test]
#[ignore = "long-turn evidence: just soak (also run by just full)"]
async fn ledger_retirement_5000_direct_batch_calls() -> TestResult {
    direct_batch_case(100, 50, None).await?;
    Ok(())
}

#[tokio::test]
async fn ledger_retirement_low_threshold_direct_batches() -> TestResult {
    if std::env::var_os("PLAK_TEST_LEDGER_BATCH_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::ledger_retirement_low_threshold_direct_batches"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_LEDGER_BATCH_CHILD", "1")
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
    direct_batch_case(6, 6, None).await?;
    Ok(())
}

enum DirectBatchFault {
    AckLoss(usize),
    BeforeCas(SessionStoreError),
}

async fn direct_batch_case(
    batches: usize,
    per_batch: usize,
    fault: Option<DirectBatchFault>,
) -> TestResult<Arc<TestCreateStore>> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = batch_model(
        &descriptor,
        &authority,
        std::iter::repeat_n(per_batch, batches),
    )?;
    let probe = Arc::new(CountingProbe::default());
    let registry = probe_registry(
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
    )?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let rejected = matches!(fault, Some(DirectBatchFault::BeforeCas(_)));
    match fault {
        Some(DirectBatchFault::AckLoss(call)) => store.lose_commit_ack_on(call),
        Some(DirectBatchFault::BeforeCas(error)) => {
            *lock_mutex(&store.reject_retirement_commit) = Some(error);
        }
        None => {}
    }
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:long-direct-batches",
            AgentBuilder::new(configured, registry, workspace)
                .config(AgentConfig::default().with_max_model_rounds(1_024))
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
    let result = agent
        .prompt("complete every direct batch")
        .await?
        .result()
        .await;
    if rejected {
        assert!(
            result.is_err()
                || result.as_ref().is_ok_and(|result| !matches!(
                    result.outcome(),
                    TurnResultOutcome::Completed(_)
                ))
        );
        assert_refused_retirement(&store, &probe, &agent.checkpoint())?;
        let _ = agent.shutdown().await;
        return Ok(store);
    }
    let result = result?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert!(result.recovery_operation().is_none());
    assert_eq!(probe.0.load(Ordering::Acquire), batches * per_batch);
    assert_eq!(
        result.usage().local_tool_attempts(),
        u64::try_from(batches * per_batch)?
    );
    assert_eq!(
        result.usage().model_operations(),
        u64::try_from(batches + 1)?
    );
    assert_eq!(model.captured_plans().len(), batches + 1);
    let checkpoint = agent.checkpoint();
    let ledger = checkpoint.ledger();
    assert!(ledger.retired_attempts(result.turn_id()) > 0);
    assert!(
        lock_mutex(&store.accepted_commits)
            .iter()
            .all(|(checkpoint, _)| { checkpoint.ledger().operation_count() < 2_104 })
    );
    agent.shutdown().await?;
    Ok(store)
}

fn assert_refused_retirement(
    store: &TestCreateStore,
    probe: &CountingProbe,
    installed: &DriverState,
) -> TestResult {
    let candidate = lock_mutex(&store.refused_retirement)
        .clone()
        .ok_or("retirement was not refused")?;
    let ledger = candidate.ledger();
    let (root, count) = ledger.retired_counter().ok_or("candidate counter")?;
    let retained = ledger.operations().into_iter().filter(|record| matches!(record.kind(), DurableOperationKind::Effect { turn_id, .. } if *turn_id == root) && record.phase_kinds().contains(&PhaseKind::Dispatched)).count();
    assert_eq!(
        u64::try_from(probe.0.load(Ordering::Acquire))?,
        count + u64::try_from(retained)?
    );
    assert!(installed.ledger().retired_counter().is_none());
    assert!(
        lock_mutex(&store.accepted_commits)
            .iter()
            .all(|(checkpoint, _)| checkpoint.ledger().retired_counter().is_none())
    );
    let state = lock_mutex(&store.state);
    let stored = DriverState::from_rows(state.live.as_ref().ok_or("head")?)?;
    // The failure settlement can use the refused revision's id. Compare
    // what the store installed, not just the name of that revision.
    assert_eq!(stored.id(), installed.id());
    assert_eq!(stored.ledger().next_op(), installed.ledger().next_op());
    assert_eq!(stored.ledger().commands(), installed.ledger().commands());
    assert!(stored.ledger().retired_counter().is_none());
    Ok(())
}

#[tokio::test]
async fn rejected_or_fenced_retirement_does_not_install_rows() -> TestResult {
    if std::env::var_os("PLAK_TEST_LEDGER_REJECT_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::rejected_or_fenced_retirement_does_not_install_rows"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_LEDGER_REJECT_CHILD", "1")
            .env("PLAK_TEST_LEDGER_RETIREMENT_HIGH_WATER", "8")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    for error in [
        SessionStoreError::Conflict,
        SessionStoreError::FenceSuperseded,
    ] {
        direct_batch_case(8, 1, Some(DirectBatchFault::BeforeCas(error))).await?;
    }
    Ok(())
}

#[tokio::test]
async fn retirement_commit_ack_loss_recovers_the_counter_once() -> TestResult {
    if std::env::var_os("PLAK_TEST_LEDGER_ACK_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::retirement_commit_ack_loss_recovers_the_counter_once"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_LEDGER_ACK_CHILD", "1")
            .env("PLAK_TEST_LEDGER_RETIREMENT_HIGH_WATER", "8")
            .output()?;
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Ok(());
    }
    let pilot = direct_batch_case(8, 1, None).await?;
    let counters = |store: &TestCreateStore| {
        lock_mutex(&store.accepted_commits)
            .iter()
            .map(|(checkpoint, _)| {
                checkpoint
                    .ledger()
                    .retired_counter()
                    .map_or(0, |(_, count)| count)
            })
            .collect::<Vec<_>>()
    };
    let before = counters(&pilot);
    let retirement = before
        .iter()
        .position(|count| *count > 0)
        .ok_or("retirement commit")?;
    let recovered =
        direct_batch_case(8, 1, Some(DirectBatchFault::AckLoss(retirement + 1))).await?;
    assert_eq!(recovered.lost_commit_acks.load(Ordering::Acquire), 1);
    assert_eq!(counters(&recovered), before);
    let checkpoint = lock_mutex(&recovered.accepted_commits)
        .last()
        .ok_or("accepted")?
        .0
        .clone();
    let cold = DriverState::from_rows(lock_mutex(&recovered.state).live.as_ref().ok_or("head")?)?;
    assert_eq!(
        cold.ledger().retired_counter(),
        checkpoint.ledger().retired_counter()
    );
    Ok(())
}

#[derive(Default)]
struct CancellingProbe(AtomicUsize);

impl plakous_tools::ToolExecutor for CancellingProbe {
    fn execute(
        self: Arc<Self>,
        _invocation: ToolInvocation,
        context: plakous_tools::ToolContext,
    ) -> plakous_tools::ToolFuture {
        let ordinal = self.0.fetch_add(1, Ordering::AcqRel);
        Box::pin(async move {
            if ordinal == 7 {
                context.cancellation().cancelled().await;
                return Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Cancelled,
                    "interrupted batch fixture cancelled",
                ));
            }
            ToolOutcome::success_text("ok")
        })
    }
}

#[tokio::test]
async fn interrupted_batch_after_retirement_closes_exact_slots_and_usage() -> TestResult {
    if std::env::var_os("PLAK_TEST_LEDGER_INTERRUPT_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::interrupted_batch_after_retirement_closes_exact_slots_and_usage"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_LEDGER_INTERRUPT_CHILD", "1")
            .env("PLAK_TEST_LEDGER_RETIREMENT_HIGH_WATER", "8")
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
    let model = batch_model(
        &descriptor,
        &authority,
        std::iter::repeat_n(1, 6).chain([2]),
    )?;
    let probe = Arc::new(CancellingProbe::default());
    let registry = probe_registry(probe.clone(), ToolConcurrency::Serial, ToolEffect::Mutating)?;
    let configured = configured_test_model(
        model.clone(),
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let store = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:interrupted-retired-batch",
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
    let turn = agent.prompt("interrupt only the last batch").await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if probe.0.load(Ordering::Acquire) == 8 && agent.checkpoint().ledger().operations().iter().any(|record| {
                matches!(record.kind(), DurableOperationKind::Effect { call_id, .. } if *call_id == CallId::try_from(uuid::Uuid::from_u128(0x6006)).expect("call"))
                    && record.completed()
            }) { break; }
            tokio::task::yield_now().await;
        }
    }).await?;
    turn.control().cancel().await?;
    let result = turn.result().await?;
    assert_interrupted_retired_batch(&result, &agent.checkpoint(), &store)?;
    assert_eq!(probe.0.load(Ordering::Acquire), 8);
    assert_eq!(model.captured_plans().len(), 7);
    agent.shutdown().await?;
    Ok(())
}

fn assert_interrupted_retired_batch(
    result: &TurnResult,
    checkpoint: &DriverState,
    store: &TestCreateStore,
) -> TestResult {
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Cancelled(error) if error.kind() == AgentErrorKind::Cancelled)
    );
    assert!(result.recovery_operation().is_none());
    assert_eq!(result.usage().local_tool_attempts(), 8);
    let ledger = checkpoint.ledger();
    assert!(ledger.retired_attempts(result.turn_id()) > 0);
    // The closed turn's calls, from the phase rows that outlive its close.
    let calls = store.stored_calls(checkpoint.id())?;
    for (index, kind) in [(0, ToolResultKind::Success), (1, ToolResultKind::Failure)] {
        let call = CallId::try_from(uuid::Uuid::from_u128(0x6006 + u128::from(index)))?;
        let results = result.conversation().items().iter().flat_map(ConversationItem::blocks).filter(|block| matches!(block, ContentBlock::ToolResult(result) if result.call_id() == call && result.kind() == kind)).count();
        assert_eq!(results, 1);
        let effect = calls.iter().find(|record| matches!(record.kind(), DurableOperationKind::Effect { call_id, source_index, .. } if *call_id == call && *source_index == index)).ok_or("exact source slot")?;
        assert!(matches!(effect.class(), OperationClass::Folded));
    }
    Ok(())
}

/// A closed turn's calls leave the live ledger, so the next turn's tool
/// admission charges only live operations: under a headroom of 8, each of
/// two turns runs its one mutating call. What the next turn's admission and
/// retention read, the ledger's operations and commands, is the same live
/// and after a reopen at every turn boundary.
#[tokio::test]
async fn the_next_turn_admits_against_the_same_ledger_live_and_after_reopen() -> TestResult {
    if std::env::var_os("PLAK_TEST_HEADROOM_CHILD").is_none() {
        let name = concat!(
            module_path!(),
            "::the_next_turn_admits_against_the_same_ledger_live_and_after_reopen"
        )
        .strip_prefix("plakous_agent::")
        .ok_or("test name")?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env("PLAK_TEST_HEADROOM_CHILD", "1")
            .env("PLAK_TEST_LEDGER_HEADROOM_LIMIT", "8")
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
    for reopen_between_turns in [false, true] {
        let mode = if reopen_between_turns {
            "reopened"
        } else {
            "live"
        };
        // One mutating call in each turn's first round.
        let model = Arc::new(
            ArtifactModel::new(
                descriptor.clone(),
                artifact_authority(&descriptor, 1)?,
                0,
                93_810,
                false,
            )
            .with_scripted_tool_calls([0, 2].map(|round| (round, "probe", "{}".to_owned()))),
        );
        let store = Arc::new(TestCreateStore::default());
        let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
        let builder = || {
            session_update_builder(
                Arc::clone(&workspace),
                Arc::clone(&model),
                mutating_tool_registry_with_outcomes(1)?,
            )
        };
        let mut agent = sessions
            .create("create:next-turn-admission", builder()?)
            .await?;
        for turn in 1..=2 {
            let result = agent.prompt("run").await?.result().await?;
            assert!(
                matches!(result.outcome(), TurnResultOutcome::Completed(_)),
                "{mode} turn {turn}: {:?}",
                result.outcome()
            );
            let live = agent.checkpoint();
            let effects = store
                .stored_calls(live.id())?
                .into_iter()
                .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
                .collect::<Vec<_>>();
            assert_eq!(
                effects.len(),
                turn,
                "{mode} turn {turn} did not run its call"
            );
            assert!(
                effects.iter().all(|record| {
                    record.phase_kinds().contains(&PhaseKind::Settled {
                        not_dispatched: false,
                    })
                }),
                "{mode} turn {turn}: a call was refused before it ran"
            );
            assert!(
                live.ledger()
                    .operations()
                    .into_iter()
                    .all(|record| record.operation().as_call().is_none()),
                "{mode} turn {turn}: a closed call stayed live"
            );
            if reopen_between_turns || turn == 2 {
                agent.shutdown().await?;
                let topology = live.topology();
                let DurableRuntimeOpen::Opened(reopened) = sessions
                    .open(
                        "open:next-turn-admission",
                        DurableSessionAddress::new(
                            topology.session_id,
                            topology.branch_id,
                            live.id(),
                        ),
                        builder()?,
                    )
                    .await?
                else {
                    return Err(format!("{mode} turn {turn} did not reopen").into());
                };
                let reread = reopened.checkpoint();
                assert!(
                    reread.ledger().operations() == live.ledger().operations(),
                    "{mode} turn {turn}: reopened operations differ"
                );
                assert!(
                    reread.ledger().commands() == live.ledger().commands(),
                    "{mode} turn {turn}: reopened commands differ"
                );
                assert_eq!(
                    (
                        reread.ledger().operation_count(),
                        crate::runtime::operation_record::ledger_needs_retention(reread.ledger()),
                    ),
                    (
                        live.ledger().operation_count(),
                        crate::runtime::operation_record::ledger_needs_retention(live.ledger()),
                    ),
                    "{mode} turn {turn}"
                );
                agent = reopened;
            }
        }
        agent.shutdown().await?;
    }
    Ok(())
}
