//! A dispatch its transport parks before sending anything, as a relay does
//! while a gateway answers busy: the parked time moves the start bound, so
//! a long wait still runs, while a request that was admitted and then never
//! answered still ends at the bound.

use super::*;
use plakous_model::{
    CancellationToken, ModelJournalLocator, ModelJournalRecoveryOperation, ModelOperationScope,
};
use std::time::Duration;

/// How long one parked ask lasts, as a gateway's hold does.
const ASK: Duration = Duration::from_secs(20);

/// Wraps `inner`: each start parks `parked` in [`ASK`] steps on the call's
/// meter, then starts the inner call, or never answers when `hang`. With
/// `in_stream`, the start returns its stream at once and the stream parks
/// before its head, as a relayed exchange does.
struct ParkingModel {
    inner: Arc<dyn LanguageModel>,
    parked: Duration,
    hang: bool,
    in_stream: AtomicBool,
    metered: AtomicBool,
    relay_hold: Option<plakous_tools::internal::runner::RunnerServices>,
}

impl ParkingModel {
    fn new(inner: Arc<dyn LanguageModel>, parked: Duration, hang: bool) -> Arc<Self> {
        Arc::new(Self {
            inner,
            parked,
            hang,
            in_stream: AtomicBool::new(false),
            metered: AtomicBool::new(false),
            relay_hold: None,
        })
    }
}

impl LanguageModel for ParkingModel {
    fn reference_compaction_trigger(&self) -> Option<u64> {
        self.inner.reference_compaction_trigger()
    }

    fn begin_operation_root(
        self: Arc<Self>,
        root: ModelOperationRoot,
    ) -> Result<Box<dyn ModelOperationScope>, ModelPreparationError> {
        Arc::clone(&self.inner).begin_operation_root(root)
    }

    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Arc::clone(&self.inner).revalidate_runtime_authority(checked_at)
    }

    fn recover_round(
        self: Arc<Self>,
        prepared: PreparedCallRecord,
        locator: ModelJournalLocator,
        cancellation: CancellationToken,
    ) -> ModelJournalRecoveryOperation {
        Arc::clone(&self.inner).recover_round(prepared, locator, cancellation)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let inner = Arc::clone(&self.inner).prepare_call(plan, context)?;
        let record = inner.record().clone();
        let deferred = inner.deferred_dispatch() || self.relay_hold.is_some();
        let model = Arc::clone(&self);
        Ok(PreparedModelCall::new(record, move |context| {
            Box::pin(async move {
                let parking = context.dispatch_parking().cloned();
                model.metered.store(parking.is_some(), Ordering::Release);
                if let Some(services) = &model.relay_hold {
                    services.set_available(false);
                    let fence = context.dispatch_fence().expect("relay dispatch fence");
                    assert!(fence.acknowledge(None).await);
                    // Keep start pending long enough to exercise its rearmed timer.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                if model.in_stream.load(Ordering::Acquire) {
                    let head = async move {
                        park(model.parked, parking.as_ref()).await;
                        match inner.start(context).await {
                            Ok(stream) => stream,
                            Err(error) => {
                                Box::pin(futures_util::stream::iter([Err(error)])) as ModelStream
                            }
                        }
                    };
                    return Ok(Box::pin(futures_util::stream::once(head).flatten()) as ModelStream);
                }
                park(model.parked, parking.as_ref()).await;
                if model.hang {
                    // Admitted and never answered; the caller's cancel ends it.
                    context.cancellation().cancelled().await;
                    return Err(ModelError::new(
                        ModelErrorKind::Cancelled,
                        "fixture start was cancelled",
                    ));
                }
                inner.start(context).await
            })
        })
        .with_deferred_dispatch(deferred))
    }
}

/// Parks `parked` in [`ASK`] steps on `parking`.
async fn park(parked: Duration, parking: Option<&plakous_model::ModelDispatchParking>) {
    let mut left = parked;
    while !left.is_zero() {
        let step = left.min(ASK);
        tokio::time::sleep(step).await;
        if let Some(parking) = parking {
            parking.park(step);
        }
        left = left.saturating_sub(step);
    }
}

async fn parked_agent(
    parked: Duration,
    hang: bool,
    label: &str,
) -> TestResult<(
    Agent,
    Arc<ArtifactModel>,
    Arc<ParkingModel>,
    tempfile::TempDir,
)> {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let inner = artifact_test_model(0, 140_000)?;
    let mut builder = durable_artifact_test_builder(workspace, Arc::clone(&inner));
    let model = ParkingModel::new(builder.model.clone(), parked, hang);
    builder.model = model.clone();
    builder.config = builder
        .config
        .with_model_operation_timeout(Duration::from_secs(300));
    let runtime = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = runtime.create(&format!("create:{label}"), builder).await?;
    Ok((agent, inner, model, directory))
}

#[tokio::test(start_paused = true)]
async fn relay_admission_and_start_exclude_placement_and_slot_waits() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let services = placement_hold::placed_services(directory.path())?;
    let slots = crate::RequestSlots::new("relay", std::num::NonZeroUsize::MIN);
    let inner = artifact_test_model(0, 145_000)?;
    let mut builder = durable_artifact_test_builder(workspace, inner.clone())
        .request_slots(slots.clone())
        .with_runner_services(services.clone());
    let mut model = ParkingModel::new(builder.model.clone(), Duration::ZERO, false);
    Arc::get_mut(&mut model).ok_or("shared model")?.relay_hold = Some(services.clone());
    builder.model = model;
    builder.config = builder
        .config
        .with_model_operation_timeout(Duration::from_secs(1));
    let runtime = DurableSessionRuntime::current(
        Arc::new(TestCreateStore::default()),
        RuntimeDurability::Required,
    )?;
    let agent = runtime.create("create:relay-placement", builder).await?;
    let turn = agent.prompt("hold before acknowledgement").await?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while services.is_available() || slots.in_flight() != 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await?;
    let other = slots.take().await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    services.set_available(true);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(inner.calls.load(Ordering::Acquire), 0);
    drop(other);
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert_eq!(inner.calls.load(Ordering::Acquire), 1);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_dispatch_parked_past_the_start_bound_still_runs_and_reports_the_wait() -> TestResult {
    let (agent, inner, model, _directory) =
        parked_agent(Duration::from_secs(400), false, "parked-long").await?;
    let started = tokio::time::Instant::now();
    let mut turn = agent.prompt("wait for the gateway").await?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    assert!(model.metered.load(Ordering::Acquire), "no meter installed");
    assert!(started.elapsed() >= Duration::from_secs(400));
    assert_eq!(inner.calls.load(Ordering::Acquire), 1);
    let mut queued = 0;
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
        if matches!(event.kind(), AgentEventKind::ModelRequestQueued { .. }) {
            queued += 1;
        }
    }
    assert_eq!(queued, 1, "one queued notice per parked dispatch");
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_stream_that_parks_before_its_head_reports_the_wait_once() -> TestResult {
    let (agent, _inner, model, _directory) =
        parked_agent(Duration::from_secs(40), false, "parked-in-stream").await?;
    model.in_stream.store(true, Ordering::Release);
    let mut turn = agent.prompt("wait for the gateway").await?;
    let mut events = turn.take_events()?;
    let result = turn.result().await?;
    assert!(
        matches!(result.outcome(), TurnResultOutcome::Completed(_)),
        "{:?}",
        result.outcome()
    );
    let mut queued = 0;
    while let Ok(Ok(event)) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
        if matches!(event.kind(), AgentEventKind::ModelRequestQueued { .. }) {
            queued += 1;
        }
    }
    assert_eq!(queued, 1, "one queued notice per parked dispatch");
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn the_start_bound_counts_only_time_that_was_not_parked() -> TestResult {
    // Parked for 100 s, then admitted and never answered: the bound fires
    // 300 s after the parking ended, not 300 s after the start.
    let (agent, inner, _model, _directory) =
        parked_agent(Duration::from_secs(100), true, "parked-then-silent").await?;
    let started = tokio::time::Instant::now();
    let result = agent.prompt("never answered").await?.result().await?;
    let elapsed = started.elapsed();
    let TurnResultOutcome::Failed(error) = result.outcome() else {
        panic!("{:?}", result.outcome());
    };
    assert_eq!(
        error.model_error().map(ModelError::kind),
        Some(ModelErrorKind::Timeout),
        "{error:?}"
    );
    assert!(
        (Duration::from_secs(400)..Duration::from_secs(410)).contains(&elapsed),
        "{elapsed:?}"
    );
    assert_eq!(inner.calls.load(Ordering::Acquire), 0);
    agent.shutdown().await?;
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn a_compaction_dispatch_parked_past_its_bound_still_runs() -> TestResult {
    let directory = tempfile::tempdir()?;
    let workspace = Arc::new(WorkspacePolicy::host(directory.path(), ".")?);
    let store: Arc<dyn RowStore> = Arc::new(TestCreateStore::default());
    let sessions = DurableSessionRuntime::current(store, RuntimeDurability::Required)?;
    let (agent, source) = seeded_compaction_source(
        &sessions,
        Arc::clone(&workspace),
        "create:parked-compaction",
        97_000,
    )
    .await?;
    let (mut builder, compaction) =
        recovery_compaction_fixture(workspace, CompactionFixtureOutcome::Summary)?;
    let model = ParkingModel::new(builder.model.clone(), Duration::from_secs(60), false);
    builder.model = model.clone();
    builder.config = builder
        .config
        .with_model_operation_timeout(Duration::from_secs(30));
    let result = agent
        .session_endpoint()
        .compact_session(AgentCompactSessionRequest::new(
            "compact:parked".to_owned(),
            source.session_id,
            source.branch_id,
            source.checkpoint_id,
            AgentCompactionReason::Manual,
            builder,
        ))
        .await
        .map_err(|error| format!("compaction endpoint failed: {error:?}"))?;
    assert!(
        matches!(result, AgentCompactSessionOutcome::Compacted { .. }),
        "{result:?}"
    );
    assert!(model.metered.load(Ordering::Acquire), "no meter installed");
    assert_eq!(compaction.starts.load(Ordering::Acquire), 1);
    agent.shutdown().await?;
    Ok(())
}
