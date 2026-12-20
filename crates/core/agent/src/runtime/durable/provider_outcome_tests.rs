//! Every round's provider attempt ends in a `provider-outcome-v2` record
//! carrying the decision the driver took at stream end (spec 01 §5.5).

use super::*;
use crate::runtime::operation_record::{
    ProviderOutcome, RoundDecision, TurnBudgets, provider_outcome,
};
use plakous_model::{ResponseStarted, UsageUpdate};
use plakous_test_support::{ExpectedRequest, ModelScenario, ScenarioStart, ScenarioStep};

/// `turn_id`'s round providers in `checkpoint`.
fn turn_rounds(
    checkpoint: &DriverState,
    turn_id: TurnId,
) -> impl Iterator<Item = &LedgerOperation> {
    checkpoint
        .ledger()
        .operations()
        .into_iter()
        .filter(move |record| {
            matches!(
                record.kind(),
                DurableOperationKind::Provider {
                    root: ModelOperationRoot::Turn(turn),
                    ..
                } if *turn == turn_id
            )
        })
}

fn outcomes<'a>(
    records: impl IntoIterator<Item = &'a LedgerOperation>,
) -> TestResult<Vec<ProviderOutcome>> {
    records
        .into_iter()
        .map(|record| -> TestResult<ProviderOutcome> {
            Ok(provider_outcome(record).ok_or("round provider without an outcome record")?)
        })
        .collect()
}

/// The outcome records of `turn_id`'s round providers, oldest first.
fn round_outcomes(checkpoint: &DriverState, turn_id: TurnId) -> TestResult<Vec<ProviderOutcome>> {
    outcomes(turn_rounds(checkpoint, turn_id))
}

/// The outcome records of every round `turn_id` committed, oldest first,
/// each as the newest commit holding it recorded it. A closed turn's
/// checkpoint holds only the rounds its close retained.
fn committed_round_outcomes(
    store: &TestCreateStore,
    turn_id: TurnId,
) -> TestResult<Vec<ProviderOutcome>> {
    let mut rounds = BTreeMap::new();
    for (checkpoint, _) in lock_mutex(&store.accepted_commits).iter() {
        for record in turn_rounds(checkpoint, turn_id) {
            rounds.insert(record.operation_id(), record.clone());
        }
    }
    outcomes(rounds.values())
}

fn failed_attempt(usage: Usage, error: ModelError) -> TestResult<ModelScenario> {
    Ok(ModelScenario::new(
        ExpectedRequest::Any,
        ScenarioStart::Immediate,
        vec![
            ScenarioStep::Emit(ModelEvent::ResponseStarted(ResponseStarted::new(
                None,
                Digest::sha256(DigestDomain::RequestPlan, 1, &[b"rebound"])?,
            ))),
            ScenarioStep::Emit(ModelEvent::Usage(UsageUpdate::new(usage))),
            ScenarioStep::Error(error),
        ],
    ))
}

fn text_answer(entry: u128, usage: Usage) -> TestResult<ModelScenario> {
    let response = ModelResponse::new(
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(entry))?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new("answer", None)?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        Some(usage),
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"rebound"])?,
    );
    Ok(ModelScenario::new(
        ExpectedRequest::Any,
        ScenarioStart::Immediate,
        vec![ScenarioStep::Emit(ModelEvent::ResponseCompleted(response))],
    ))
}

fn content_filtered() -> ModelError {
    ModelError::new(
        ModelErrorKind::ContentFilteredIncomplete,
        "stream disconnected before completion: Incomplete response returned, reason: content_filter",
    )
}

fn failure_kind(decision: &RoundDecision) -> TestResult<Option<ModelErrorKind>> {
    let RoundDecision::FailTurn(shape) = decision else {
        return Err(format!("expected FailTurn, found {decision:?}").into());
    };
    assert!(!shape.prompt_withheld);
    assert_eq!(shape.remedy, None);
    Ok(shape.failure.clone().into_error()?.model_kind())
}

/// Runs one prompt on a fresh durable session over `scenarios` and returns
/// its result with the outcome records of its round providers.
async fn scripted_turn(
    create: &str,
    scenarios: Vec<ModelScenario>,
) -> TestResult<(TurnResult, Vec<ProviderOutcome>)> {
    scripted_turn_with(create, scenarios, None).await
}

/// [`scripted_turn`] with an optional telemetry emitter.
pub(super) async fn scripted_turn_with(
    create: &str,
    scenarios: Vec<ModelScenario>,
    telemetry: Option<Arc<TelemetryEmitter>>,
) -> TestResult<(TurnResult, Vec<ProviderOutcome>)> {
    let directory = tempfile::tempdir()?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let (agent, model) = scripted_agent(
        create,
        directory.path(),
        scenarios,
        telemetry,
        store.clone(),
    )
    .await?;
    let turn = agent.prompt("scripted").await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    let outcomes = committed_round_outcomes(&store, turn_id)?;
    assert_eq!(model.remaining_scenarios(), 0);
    agent.shutdown().await?;
    Ok((result, outcomes))
}

async fn scripted_agent(
    create: &str,
    directory: &std::path::Path,
    scenarios: Vec<ModelScenario>,
    telemetry: Option<Arc<TelemetryEmitter>>,
    store: Arc<TestCreateStore>,
) -> TestResult<(Agent, Arc<plakous_test_support::ScriptedModel>)> {
    let workspace = Arc::new(WorkspacePolicy::host(directory, ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let authority = artifact_authority(&descriptor, 1)?;
    let model = Arc::new(
        plakous_test_support::ScriptedModel::new(descriptor.clone(), scenarios)
            .with_runtime_authority(authority.clone())
            .with_context_observation(CountObservation::new(
                "agent-scripted-counter",
                "agent-scripted-exact-v1",
                64,
            )?)
            .with_content_filter_instruction("Offer a permitted alternative.".to_owned()),
    );
    let registry = ToolRegistryBuilder::default().freeze();
    let configured = configured_test_model(
        model.clone(),
        descriptor,
        authority,
        &registry,
        LocalDurabilityDisposition::DurableRequired,
    )?;
    let builder = AgentBuilder::new(configured, registry, workspace)
        .request_policy(AgentRequestPolicy::new(
            GenerationLimits::new(NonZeroU32::new(128), Vec::new())?,
            ReasoningPolicy::Disabled,
        ))
        .identity_sources(
            Arc::new(FixedClock::new(Timestamp::new(10, 0)?)),
            Arc::new(SystemIdGenerator),
        );
    let builder = match telemetry {
        Some(telemetry) => builder.telemetry(telemetry),
        None => builder,
    };
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    Ok((sessions.create(create, builder).await?, model))
}

#[tokio::test]
async fn driver_model_failure_hook_skips_cancel_and_shutdown() -> TestResult {
    use crate::runtime::terminal::lock_mutex;
    use crate::{
        TelemetryContext, TelemetryObservation, TelemetryObservationKind, TelemetrySink,
        TelemetrySinkError, TelemetryTerminalStatus,
    };
    use TelemetryTerminalStatus::{Cancelled, Failed, Shutdown};
    use std::sync::Mutex;

    #[derive(Default)]
    struct ModelDiagnostics {
        finished: Mutex<Vec<(TelemetryContext, TelemetryTerminalStatus)>>,
        failures: Mutex<Vec<(TelemetryContext, ModelErrorKind)>>,
    }

    impl TelemetrySink for ModelDiagnostics {
        fn try_emit(&self, observation: TelemetryObservation) -> Result<(), TelemetrySinkError> {
            if let TelemetryObservationKind::ModelFinished { status, .. } = observation.kind() {
                lock_mutex(&self.finished).push((observation.context(), status));
            }
            Ok(())
        }

        fn observe_model_failure(&self, context: TelemetryContext, error: &ModelError) {
            lock_mutex(&self.failures).push((context, error.kind()));
        }
    }

    for expected in [Failed, Cancelled, Shutdown] {
        let start = if expected == Failed {
            ScenarioStart::Error(ModelError::new(
                ModelErrorKind::Authorization,
                "request denied",
            ))
        } else {
            ScenarioStart::AwaitCancellation
        };
        let directory = tempfile::tempdir()?;
        let sink = Arc::new(ModelDiagnostics::default());
        let (agent, model) = scripted_agent(
            "create:failure-hook",
            directory.path(),
            vec![ModelScenario::new(ExpectedRequest::Any, start, Vec::new())],
            Some(Arc::new(TelemetryEmitter::enabled(sink.clone()))),
            Arc::new(TestCreateStore::default()),
        )
        .await?;
        let turn = agent.prompt("trigger model attempt").await?;
        if expected != Failed {
            tokio::time::timeout(Duration::from_secs(30), async {
                while model.remaining_scenarios() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await?;
        }
        if expected == Cancelled {
            let _ = turn.control().cancel().await?;
        } else if expected == Shutdown {
            agent.shutdown().await?;
        }
        let _ = turn.result().await?;
        {
            let finished = lock_mutex(&sink.finished);
            let &[(context, status)] = finished.as_slice() else {
                return Err("expected one model finish observation".into());
            };
            assert_eq!(status, expected);
            assert!(context.attempt_id().is_some());
            let failures = lock_mutex(&sink.failures);
            if expected == Failed {
                assert_eq!(*failures, [(context, ModelErrorKind::Authorization)]);
            } else {
                assert!(failures.is_empty(), "{expected:?}: {failures:?}");
            }
        }
        agent.shutdown().await?;
    }
    Ok(())
}

/// A content-filtered first round, its output-limit retry, then an answer.
pub(super) fn retried_then_answered() -> TestResult<Vec<ModelScenario>> {
    Ok(vec![
        failed_attempt(Usage::new(5, 1, 0, 0, 0), content_filtered())?,
        failed_attempt(
            Usage::new(7, 2, 0, 0, 0),
            ModelError::new(ModelErrorKind::OutputLimit, "truncated mid call"),
        )?,
        text_answer(0xA2_0001, Usage::new(11, 3, 0, 0, 0))?,
    ])
}

#[tokio::test]
async fn retries_are_decided_and_recorded_with_budgets_and_partial_usage() -> TestResult {
    let (result, outcomes) =
        scripted_turn("create:provider-outcome-retries", retried_then_answered()?).await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| outcome.decision.clone())
            .collect::<Vec<_>>(),
        [
            RoundDecision::RetryContentFilter,
            RoundDecision::RetryOutputLimit,
            RoundDecision::Terminal,
        ]
    );
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| outcome.usage)
            .collect::<Vec<_>>(),
        [
            Some(Usage::new(5, 1, 0, 0, 0)),
            Some(Usage::new(7, 2, 0, 0, 0)),
            Some(Usage::new(11, 3, 0, 0, 0)),
        ]
    );
    // The filtered attempt does not count as a round; the answer resets the
    // output-limit guard and keeps the spent filter retry.
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| outcome.budgets)
            .collect::<Vec<_>>(),
        [
            TurnBudgets {
                content_filter_retry_spent: true,
                model_rounds: 0,
                ..TurnBudgets::default()
            },
            TurnBudgets {
                content_filter_retry_spent: true,
                output_limit_retry_taken: true,
                model_rounds: 1,
                ..TurnBudgets::default()
            },
            TurnBudgets {
                content_filter_retry_spent: true,
                model_rounds: 2,
                ..TurnBudgets::default()
            },
        ]
    );
    assert!(outcomes[0].failure().is_some() && outcomes[1].failure().is_some());
    assert!(outcomes[2].response().is_some());
    assert!(outcomes.iter().all(|outcome| outcome.steering.is_empty()));
    Ok(())
}

#[tokio::test]
async fn a_failure_that_ends_the_turn_records_its_shape_and_partial_usage() -> TestResult {
    let (result, outcomes) = scripted_turn(
        "create:provider-outcome-failure",
        vec![failed_attempt(
            Usage::new(9, 3, 0, 0, 0),
            ModelError::new(ModelErrorKind::Protocol, "stream broke"),
        )?],
    )
    .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
    assert_eq!(outcomes.len(), 1);
    assert_eq!(
        failure_kind(&outcomes[0].decision)?,
        Some(ModelErrorKind::Protocol)
    );
    assert_eq!(outcomes[0].usage, Some(Usage::new(9, 3, 0, 0, 0)));
    assert_eq!(
        outcomes[0].budgets,
        TurnBudgets {
            model_rounds: 1,
            ..TurnBudgets::default()
        }
    );
    Ok(())
}

#[tokio::test]
async fn the_budget_alone_spends_the_content_filter_retry() -> TestResult {
    let (result, outcomes) = scripted_turn(
        "create:provider-outcome-filtered-twice",
        vec![
            failed_attempt(Usage::new(1, 0, 0, 0, 0), content_filtered())?,
            failed_attempt(Usage::new(2, 0, 0, 0, 0), content_filtered())?,
        ],
    )
    .await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Failed(_)));
    assert_eq!(outcomes.len(), 2);
    assert_eq!(outcomes[0].decision, RoundDecision::RetryContentFilter);
    assert_eq!(
        failure_kind(&outcomes[1].decision)?,
        Some(ModelErrorKind::Policy)
    );
    assert_eq!(
        outcomes[1]
            .failure()
            .ok_or("the attempt's own failure")?
            .clone()
            .into_error()?
            .model_kind(),
        Some(ModelErrorKind::ContentFilteredIncomplete)
    );
    Ok(())
}

#[tokio::test]
async fn completed_rounds_record_tool_batch_continue_and_terminal_at_stream_end() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            0xA2_1000,
            false,
        )
        .with_tool_call_on(0)
        .with_assistant_continuations([1])
        .with_report_usage(),
    );
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let agent = sessions
        .create(
            "create:provider-outcome-rounds",
            session_update_builder(workspace, Arc::clone(&model), one_tool_registry()?)?,
        )
        .await?;
    let turn = agent.prompt("probe, continue, answer").await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let outcomes = committed_round_outcomes(&store, turn_id)?;
    assert!(matches!(
        outcomes
            .iter()
            .map(|outcome| &outcome.decision)
            .collect::<Vec<_>>()
            .as_slice(),
        [
            RoundDecision::ToolBatch(_),
            RoundDecision::Continue,
            RoundDecision::Terminal
        ]
    ));
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| outcome.budgets.model_rounds)
            .collect::<Vec<_>>(),
        [1, 2, 3]
    );
    for outcome in &outcomes {
        let response = outcome.response().ok_or("completed round response")?;
        assert_eq!(outcome.usage, response.usage());
        assert!(outcome.usage.is_some());
    }
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_restored_frame_resumes_with_the_budgets_its_decision_recorded() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let descriptor = durable_test_descriptor("test.route")?;
    let model = Arc::new(
        ArtifactModel::new(
            descriptor.clone(),
            artifact_authority(&descriptor, 1)?,
            0,
            0xA2_2000,
            false,
        )
        .with_scripted_tool_calls([(0, "probe", "{}".to_owned())]),
    );
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let sessions = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Required)?;
    let (parked, address, turn_id) = park_at_a_decision(
        &sessions,
        "provider-outcome-frame",
        decision_builder(&workspace, &model)?,
    )
    .await?;
    let frame_budgets = decode_restored_continuation(&parked)?.budgets;
    let paused = round_outcomes(&parked, turn_id)?;
    assert_eq!(paused.len(), 1);
    assert!(matches!(paused[0].decision, RoundDecision::ToolBatch(_)));
    assert_eq!(paused[0].budgets, frame_budgets);
    assert_eq!(frame_budgets.model_rounds, 1);

    let DurableRuntimeOpen::RestoredWorking { agent, turn } = sessions
        .open(
            "open:provider-outcome-frame",
            address,
            decision_builder(&workspace, &model)?,
        )
        .await?
    else {
        return Err("the parked decision did not restore as working".into());
    };
    let result = allow_the_restored_decision(&turn).await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let outcomes = committed_round_outcomes(&store, turn_id)?;
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| (outcome.decision.clone(), outcome.budgets.model_rounds))
            .collect::<Vec<_>>(),
        [
            (paused[0].decision.clone(), 1),
            (RoundDecision::Terminal, 2)
        ],
        "the restored driver counts on from the frame's budgets"
    );
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn an_overflow_refusal_records_the_fold_decision_before_the_fold() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let (builder, _model) = provider_overflow_builder(workspace, 0xA2_3000, &[2])?;
    let store = Arc::new(TestCreateStore::recording_snapshots());
    let agent = DurableSessionRuntime::current(store.clone(), RuntimeDurability::Disabled)?
        .create("create:provider-outcome-overflow", builder)
        .await?;
    for prompt in ["older replaceable intent", "second older intent"] {
        let result = agent.prompt(prompt).await?.result().await?;
        assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    }
    let turn = agent
        .prompt("answer after the provider refuses the window")
        .await?;
    let turn_id = turn.id();
    let result = turn.result().await?;
    assert!(matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    let outcomes = committed_round_outcomes(&store, turn_id)?;
    assert_eq!(
        outcomes
            .iter()
            .map(|outcome| outcome.decision.clone())
            .collect::<Vec<_>>(),
        [RoundDecision::OverflowFold, RoundDecision::Terminal]
    );
    assert_eq!(
        outcomes[0]
            .failure()
            .ok_or("the refused attempt's failure")?
            .clone()
            .into_error()?
            .model_kind(),
        Some(ModelErrorKind::ContextLimit)
    );
    // The resend reuses the refused round's count and keeps the spent fold.
    for outcome in &outcomes {
        assert_eq!(
            outcome.budgets,
            TurnBudgets {
                overflow_recovery_taken: true,
                model_rounds: 1,
                ..TurnBudgets::default()
            }
        );
    }
    agent.shutdown().await?;
    Ok(())
}

#[test]
fn terminal_outcomes_reject_pending_steering() -> TestResult {
    let outcome = ProviderOutcome {
        result: crate::runtime::operation_record::ProviderAttemptResult::Response(
            ModelResponse::new(
                Vec::new(),
                FinishDetails::new(FinishReason::Stop, None),
                None,
                None,
                Digest::sha256(DigestDomain::RequestPlan, 1, &[b"terminal steering"])?,
            ),
        ),
        usage: None,
        decision: RoundDecision::Terminal,
        budgets: TurnBudgets::default(),
        steering: vec![OperationId(1)],
    };
    let root = ModelOperationRoot::Turn(TurnId::try_from(uuid::Uuid::from_u128(1))?);
    let evidence = |outcome: &ProviderOutcome| {
        crate::runtime::operation_record::typed::AttemptEvidence::Round(Box::new(outcome.clone()))
    };
    assert!(!evidence(&outcome).belongs_to(root));
    let continuing = ProviderOutcome {
        decision: RoundDecision::Continue,
        ..outcome
    };
    assert!(evidence(&continuing).belongs_to(root));
    Ok(())
}
