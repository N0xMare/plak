//! Deterministic concurrency, supervision, and cleanup conformance.

use std::collections::VecDeque;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, mpsc};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::Duration;

use plakous_agent::internal::{
    AuthorizedToolInvocation, EffectAuthorization, ToolExecutionControl, ToolRuntime,
    ToolRuntimeConfig, ToolScheduler,
};
use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, FixedClock, RunId, Timestamp, ToolConcurrency,
    ToolCorrelation, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
    ToolResourceKey, TurnId,
};
use plakous_tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentLimits,
    ExecutionEnvironmentScope, FrozenToolRegistry, ProgressSink, ReadOnlyToolPolicy,
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorId, ToolFuture, ToolInvocation,
    ToolInvocationRequest, ToolOutcome, ToolRegistration, ToolRegistryBuilder, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::json;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

const THREAD_EVENT_TIMEOUT: Duration = Duration::from_secs(5);

fn test_block_on<F: Future>(future: F) -> F::Output {
    match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(runtime) => runtime.block_on(future),
        Err(error) => panic!("test Tokio runtime failed: {error}"),
    }
}

/// Polls `future` once from this thread, outside any runtime's task. Tool
/// tasks it starts run on a shared runtime, so they continue after the poll.
fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    let runtime = RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_time()
            .build()
            .unwrap_or_else(|error| panic!("test Tokio runtime failed: {error}"))
    });
    let _entered = runtime.enter();
    future.poll(&mut Context::from_waker(&futures::task::noop_waker()))
}

#[derive(Default)]
struct Gate {
    open: AtomicBool,
    wakers: Mutex<Vec<Waker>>,
}

impl Gate {
    fn open(&self) {
        self.open.store(true, Ordering::Release);
        for waker in take_lock(&self.wakers).drain(..) {
            waker.wake();
        }
    }

    async fn wait(&self) {
        std::future::poll_fn(|context| {
            if self.open.load(Ordering::Acquire) {
                Poll::Ready(())
            } else {
                let mut wakers = take_lock(&self.wakers);
                if self.open.load(Ordering::Acquire) {
                    Poll::Ready(())
                } else {
                    wakers.push(context.waker().clone());
                    Poll::Pending
                }
            }
        })
        .await;
    }
}

struct ProbeTool {
    definition: ToolDefinition,
    gate: Arc<Gate>,
    started: mpsc::Sender<CallId>,
    finished: mpsc::Sender<CallId>,
    cancellation_aware: bool,
}

impl ToolExecutor for ProbeTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let call = invocation.call_id();
            let _ = self.started.send(call);
            let result = if self.cancellation_aware {
                match futures::future::select(
                    Box::pin(self.gate.wait()),
                    Box::pin(context.cancellation().cancelled()),
                )
                .await
                {
                    futures::future::Either::Left(((), _)) => ToolOutcome::success_text("done"),
                    futures::future::Either::Right(((), _)) => Err(ToolRuntimeError::new(
                        ToolRuntimeErrorKind::Cancelled,
                        "probe cancelled",
                    )),
                }
            } else {
                self.gate.wait().await;
                ToolOutcome::success_text("done")
            };
            let _ = self.finished.send(call);
            result
        })
    }
}

#[derive(Clone, Copy)]
enum TerminalAction {
    ReturnFailure,
    Panic,
    Succeed,
}

struct TerminalProbeTool {
    definition: ToolDefinition,
    gate: Arc<Gate>,
    started: mpsc::Sender<CallId>,
    actions: Mutex<VecDeque<TerminalAction>>,
    active: Arc<AtomicUsize>,
    overlap_detected: AtomicBool,
}

impl ToolExecutor for TerminalProbeTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, _context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let _active = ActiveExecutorCall::enter(&self.active, &self.overlap_detected);
            let action = take_lock(&self.actions).pop_front().ok_or_else(|| {
                ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "terminal probe action was exhausted",
                )
            })?;
            let _ = self.started.send(invocation.call_id());
            self.gate.wait().await;
            match action {
                TerminalAction::ReturnFailure => Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "scripted executor failure",
                )),
                // Exercise unwinding and containment, not the process-global
                // panic hook's potentially expensive backtrace symbolization.
                TerminalAction::Panic => {
                    std::panic::resume_unwind(Box::new("scripted executor panic"));
                }
                TerminalAction::Succeed => ToolOutcome::success_text("later work"),
            }
        })
    }
}

struct ActiveExecutorCall {
    active: Arc<AtomicUsize>,
}

impl ActiveExecutorCall {
    fn enter(active: &Arc<AtomicUsize>, overlap_detected: &AtomicBool) -> Self {
        if active.fetch_add(1, Ordering::AcqRel) != 0 {
            overlap_detected.store(true, Ordering::Release);
        }
        Self {
            active: Arc::clone(active),
        }
    }
}

impl Drop for ActiveExecutorCall {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn definition(name: &str, concurrency: ToolConcurrency) -> TestResult<ToolDefinition> {
    Ok(ToolDefinition::new(
        ToolName::new(name)?,
        "1.0.0",
        "scheduler probe",
        ToolInputContract::structured(
            json!({"$schema": "https://json-schema.org/draft/2020-12/schema", "type": "object", "properties": {}, "required": [], "additionalProperties": false}),
        )?,
        ToolOutputContract::portable_model_content(),
        concurrency,
        ToolEffect::ReadOnly,
    )?)
}

trait TestToolDefinition {
    fn registered_definition(&self) -> ToolDefinition;
}

impl TestToolDefinition for ProbeTool {
    fn registered_definition(&self) -> ToolDefinition {
        self.definition.clone()
    }
}

impl TestToolDefinition for TerminalProbeTool {
    fn registered_definition(&self) -> ToolDefinition {
        self.definition.clone()
    }
}

fn registry<T: TestToolDefinition + ToolExecutor>(
    tools: Vec<Arc<T>>,
) -> TestResult<FrozenToolRegistry> {
    let mut builder = ToolRegistryBuilder::default();
    for tool in tools {
        let definition = tool.registered_definition();
        let name = definition.name().as_str().to_owned();
        let executor: Arc<dyn ToolExecutor> = tool;
        builder.register(ToolRegistration::new(
            RegisteredToolId::new(format!("test.{name}"))?,
            ToolExecutorId::new(format!("test.{name}.v1"))?,
            plakous_tools::ToolExecutorBindingIdentity::new(
                1,
                &[format!("test.{name}.v1").as_bytes()],
            )?,
            definition,
            executor,
        ))?;
    }
    Ok(builder.freeze())
}

struct Harness {
    runtime: ToolRuntime,
    run: RunId,
    turn: TurnId,
    attempt: AttemptId,
    clock: Arc<dyn Clock>,
    _workspace: tempfile::TempDir,
}

fn harness(
    registry: FrozenToolRegistry,
    scheduler: ToolScheduler,
    config: ToolRuntimeConfig,
    cleanup: Option<Duration>,
) -> TestResult<Harness> {
    let run = RunId::from_str("00000000-0000-0000-0000-000000000101")?;
    let turn = TurnId::from_str("00000000-0000-0000-0000-000000000102")?;
    let attempt = AttemptId::from_str("00000000-0000-0000-0000-000000000103")?;
    let workspace = tempfile::tempdir()?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(run),
        workspace.path(),
        ".",
        environment_config(cleanup)?,
    )?);
    let policy = Arc::new(ReadOnlyToolPolicy);
    let runtime = ToolRuntime::with_scheduler(registry, environment, policy, scheduler, config);
    Ok(Harness {
        runtime,
        run,
        turn,
        attempt,
        clock: Arc::new(FixedClock::new(Timestamp::new(1_000, 0)?)),
        _workspace: workspace,
    })
}

/// The default limits, with `cleanup` as the grace period when given.
fn environment_config(cleanup: Option<Duration>) -> TestResult<ExecutionEnvironmentConfig> {
    let config = ExecutionEnvironmentConfig::default();
    let Some(cleanup) = cleanup else {
        return Ok(config);
    };
    let limits = config.limits();
    Ok(ExecutionEnvironmentConfig::new(
        ExecutionEnvironmentLimits::new(
            limits.max_stdout_bytes(),
            limits.max_stderr_bytes(),
            limits.max_combined_output_bytes(),
            limits.max_artifact_bytes(),
            limits.execution_duration(),
            cleanup,
        )?
        .with_session_duration(limits.session_duration())?,
    ))
}

impl Harness {
    fn prepare(&self, name: &str, call_suffix: u8) -> TestResult<ToolInvocation> {
        let call = CallId::from_str(&format!(
            "00000000-0000-0000-0000-0000000001{call_suffix:02}"
        ))?;
        Ok(self.runtime.prepare(ToolInvocationRequest::new(
            self.run,
            self.turn,
            self.attempt,
            call,
            ToolName::new(name)?,
            ToolCorrelation::new(None, None, plakous_model::ToolCallerLineage::Direct)?,
            "{}",
        ))?)
    }

    fn control(
        &self,
        call: CallId,
        cancellation: CancellationToken,
    ) -> TestResult<ToolExecutionControl> {
        let (progress, _receiver) = ProgressSink::channel(1, call, Arc::clone(&self.clock))?;
        Ok(ToolExecutionControl::new(
            cancellation,
            None,
            Arc::clone(&self.clock),
            progress,
        ))
    }

    fn authorize(&self, invocation: ToolInvocation) -> TestResult<AuthorizedToolInvocation> {
        match test_block_on(self.runtime.authorize(invocation))? {
            EffectAuthorization::Allowed(authorized) => Ok(authorized),
            _ => Err("probe was not authorized".into()),
        }
    }
}

fn spawn_execute(
    runtime: ToolRuntime,
    authorized: AuthorizedToolInvocation,
    control: ToolExecutionControl,
) -> ExecutionThread {
    spawn_execute_on(runtime, authorized, control, false)
}

/// Executes on its own thread and runtime. On a paused runtime, time jumps
/// to the next timer whenever every task waits, so a deadline elapses as
/// soon as the tool blocks.
fn spawn_execute_on(
    runtime: ToolRuntime,
    authorized: AuthorizedToolInvocation,
    control: ToolExecutionControl,
    paused: bool,
) -> ExecutionThread {
    let (completion, completed) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let result =
            catch_unwind(AssertUnwindSafe(
                || match tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .start_paused(paused)
                    .build()
                {
                    Ok(tokio) => tokio.block_on(runtime.execute(authorized, control)),
                    Err(error) => panic!("test Tokio runtime failed: {error}"),
                },
            ));
        let _ = completion.send(result);
    });
    ExecutionThread { completed }
}

struct ExecutionThread {
    completed: mpsc::Receiver<thread::Result<Result<ToolOutcome, ToolRuntimeError>>>,
}

impl ExecutionThread {
    fn wait(self, description: &str) -> TestResult<Result<ToolOutcome, ToolRuntimeError>> {
        match self.completed.recv_timeout(THREAD_EVENT_TIMEOUT) {
            Ok(Ok(result)) => Ok(result),
            Ok(Err(_)) => Err(format!("{description} thread panicked").into()),
            Err(mpsc::RecvTimeoutError::Timeout) => Err(format!(
                "{description} did not complete within {THREAD_EVENT_TIMEOUT:?}"
            )
            .into()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(format!("{description} completion channel disconnected").into())
            }
        }
    }
}

fn assert_constrained_reacquisition_after(
    first_action: TerminalAction,
    expected_error: &str,
) -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let tool = Arc::new(TerminalProbeTool {
        definition: definition(
            "terminal",
            ToolConcurrency::ResourceExclusive(vec![ToolResourceKey::new("resource:terminal")?]),
        )?,
        gate: Arc::clone(&gate),
        started: started_tx,
        actions: Mutex::new(VecDeque::from([first_action, TerminalAction::Succeed])),
        active: Arc::new(AtomicUsize::new(0)),
        overlap_detected: AtomicBool::new(false),
    });
    let scheduler = ToolScheduler::with_waiter_limit(1, 4)?;
    let harness = harness(
        registry(vec![Arc::clone(&tool)])?,
        scheduler.clone(),
        ToolRuntimeConfig::with_waiter_limit(1, 4)?,
        None,
    )?;

    let first = harness.prepare("terminal", 41)?;
    let first_call = first.call_id();
    let first_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(first)?,
        harness.control(first_call, CancellationToken::new())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, first_call);
    assert_eq!(tool.active.load(Ordering::Acquire), 1);
    assert_eq!(scheduler.status().active(), 1);
    assert_eq!(scheduler.status().active_resource_keys(), 1);

    let later = harness.prepare("terminal", 42)?;
    let later_call = later.call_id();
    let mut waiting = Box::pin(harness.runtime.execute(
        harness.authorize(later)?,
        harness.control(later_call, CancellationToken::new())?,
    ));
    assert!(poll_once(waiting.as_mut()).is_pending());
    assert!(started_rx.try_recv().is_err());
    assert_eq!(tool.active.load(Ordering::Acquire), 1);
    assert!(!tool.overlap_detected.load(Ordering::Acquire));
    let constrained = scheduler.status();
    assert_eq!(constrained.active(), 1);
    assert_eq!(constrained.waiting(), 1);
    assert_eq!(constrained.active_resource_keys(), 1);
    assert_eq!(constrained.active_runtime_lanes(), 1);

    gate.open();
    let Err(error) = first_task.wait("first execution")? else {
        return Err("terminal probe unexpectedly produced a successful outcome".into());
    };
    assert_eq!(error.kind(), ToolRuntimeErrorKind::Execution);
    assert_eq!(error.to_string(), expected_error);

    let later_outcome = test_block_on(waiting)?;
    assert_eq!(later_outcome, ToolOutcome::success_text("later work")?);
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, later_call);
    assert_eq!(tool.active.load(Ordering::Acquire), 0);
    assert!(!tool.overlap_detected.load(Ordering::Acquire));
    let released = scheduler.status();
    assert_eq!(released.active(), 0);
    assert_eq!(released.waiting(), 0);
    assert_eq!(released.active_resource_keys(), 0);
    assert_eq!(released.active_runtime_lanes(), 0);
    Ok(())
}

#[test]
fn executor_returned_failure_releases_identical_constrained_permit_and_resource() -> TestResult {
    assert_constrained_reacquisition_after(
        TerminalAction::ReturnFailure,
        "scripted executor failure",
    )
}

#[test]
fn contained_executor_panic_releases_identical_constrained_permit_and_resource() -> TestResult {
    assert_constrained_reacquisition_after(
        TerminalAction::Panic,
        "supervised tool task panicked before producing a terminal result",
    )
}

#[test]
fn parallel_calls_overlap_and_serial_excludes_parallel() -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let (finished_tx, _finished_rx) = mpsc::channel();
    let parallel = Arc::new(ProbeTool {
        definition: definition("parallel", ToolConcurrency::Parallel)?,
        gate: Arc::clone(&gate),
        started: started_tx.clone(),
        finished: finished_tx.clone(),
        cancellation_aware: true,
    });
    let serial = Arc::new(ProbeTool {
        definition: definition("serial", ToolConcurrency::Serial)?,
        gate: Arc::clone(&gate),
        started: started_tx,
        finished: finished_tx,
        cancellation_aware: true,
    });
    let harness = harness(
        registry(vec![parallel, serial])?,
        ToolScheduler::with_waiter_limit(3, 8)?,
        ToolRuntimeConfig::with_waiter_limit(2, 8)?,
        None,
    )?;

    let first = harness.prepare("parallel", 1)?;
    let first_call = first.call_id();
    let first_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(first)?,
        harness.control(first_call, CancellationToken::new())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, first_call);

    let serial = harness.prepare("serial", 2)?;
    let serial_call = serial.call_id();
    let authorized = harness.authorize(serial)?;
    let control = harness.control(serial_call, CancellationToken::new())?;
    let mut waiting = Box::pin(harness.runtime.execute(authorized, control));
    assert!(poll_once(waiting.as_mut()).is_pending());
    assert!(started_rx.try_recv().is_err());
    drop(waiting);

    let second = harness.prepare("parallel", 3)?;
    let second_call = second.call_id();
    let second_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(second)?,
        harness.control(second_call, CancellationToken::new())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, second_call);
    gate.open();
    first_task.wait("first execution")??;
    second_task.wait("second execution")??;
    Ok(())
}

#[test]
fn resource_keys_exclude_overlap_but_disjoint_keys_overlap() -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let (finished_tx, _finished_rx) = mpsc::channel();
    let tool = |name: &str, keys: &[&str]| -> TestResult<Arc<ProbeTool>> {
        Ok(Arc::new(ProbeTool {
            definition: definition(
                name,
                ToolConcurrency::ResourceExclusive(
                    keys.iter()
                        .map(|key| ToolResourceKey::new(*key))
                        .collect::<Result<Vec<_>, _>>()?,
                ),
            )?,
            gate: Arc::clone(&gate),
            started: started_tx.clone(),
            finished: finished_tx.clone(),
            cancellation_aware: true,
        }))
    };
    let harness = harness(
        registry(vec![
            tool("ab", &["resource:b", "resource:a"])?,
            tool("a", &["resource:a"])?,
            tool("c", &["resource:c"])?,
        ])?,
        ToolScheduler::with_waiter_limit(4, 8)?,
        ToolRuntimeConfig::with_waiter_limit(4, 8)?,
        None,
    )?;
    let first = harness.prepare("ab", 11)?;
    let first_call = first.call_id();
    let first_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(first)?,
        harness.control(first_call, CancellationToken::new())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, first_call);

    let overlapping = harness.prepare("a", 12)?;
    let overlap_call = overlapping.call_id();
    let mut overlap = Box::pin(harness.runtime.execute(
        harness.authorize(overlapping)?,
        harness.control(overlap_call, CancellationToken::new())?,
    ));
    assert!(poll_once(overlap.as_mut()).is_pending());
    assert!(started_rx.try_recv().is_err());
    drop(overlap);

    let disjoint = harness.prepare("c", 13)?;
    let disjoint_call = disjoint.call_id();
    let disjoint_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(disjoint)?,
        harness.control(disjoint_call, CancellationToken::new())?,
    );
    assert_eq!(
        started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?,
        disjoint_call
    );
    gate.open();
    first_task.wait("first execution")??;
    disjoint_task.wait("disjoint execution")??;
    Ok(())
}

#[test]
fn dropping_outer_execution_cancels_but_supervisor_retains_work_and_permit() -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let tool = Arc::new(ProbeTool {
        definition: definition("probe", ToolConcurrency::Parallel)?,
        gate: Arc::clone(&gate),
        started: started_tx,
        finished: finished_tx,
        cancellation_aware: true,
    });
    let harness = harness(
        registry(vec![tool])?,
        ToolScheduler::with_waiter_limit(1, 4)?,
        ToolRuntimeConfig::with_waiter_limit(1, 4)?,
        None,
    )?;
    let first = harness.prepare("probe", 21)?;
    let first_call = first.call_id();
    let mut execution = Box::pin(harness.runtime.execute(
        harness.authorize(first)?,
        harness.control(first_call, CancellationToken::new())?,
    ));
    assert!(poll_once(execution.as_mut()).is_pending());
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, first_call);
    drop(execution);
    assert_eq!(finished_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, first_call);

    let second = harness.prepare("probe", 22)?;
    let second_call = second.call_id();
    let second_task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(second)?,
        harness.control(second_call, CancellationToken::new())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, second_call);
    gate.open();
    second_task.wait("second execution")??;
    Ok(())
}

#[test]
fn execution_deadline_cancels_only_the_child_tool_context() -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let (finished_tx, _finished_rx) = mpsc::channel();
    let tool = Arc::new(ProbeTool {
        definition: definition("deadline", ToolConcurrency::Parallel)?,
        gate,
        started: started_tx,
        finished: finished_tx,
        cancellation_aware: true,
    });
    let harness = harness(
        registry(vec![tool])?,
        ToolScheduler::with_waiter_limit(1, 4)?,
        ToolRuntimeConfig::with_waiter_limit(1, 4)?,
        None,
    )?;
    let invocation = harness.prepare("deadline", 30)?;
    let call = invocation.call_id();
    let parent = CancellationToken::new();
    let task = spawn_execute_on(
        harness.runtime.clone(),
        harness.authorize(invocation)?,
        harness.control(call, parent.clone())?,
        true,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, call);
    let Err(error) = task.wait("deadline execution")? else {
        return Err("deadline unexpectedly produced a successful outcome".into());
    };
    assert_eq!(error.kind(), ToolRuntimeErrorKind::ExecutionTimeout);
    assert!(!parent.is_cancelled());
    Ok(())
}

#[test]
fn cleanup_timeout_is_typed_and_releases_only_after_executor_future_ends() -> TestResult {
    let gate = Arc::new(Gate::default());
    let (started_tx, started_rx) = mpsc::channel();
    let (finished_tx, finished_rx) = mpsc::channel();
    let tool = Arc::new(ProbeTool {
        definition: definition("cleanup", ToolConcurrency::Parallel)?,
        gate: Arc::clone(&gate),
        started: started_tx,
        finished: finished_tx,
        cancellation_aware: false,
    });
    // The tool ignores cancellation and its gate stays shut, so a short
    // grace period is the only way the first dispatch ends.
    let scheduler = ToolScheduler::with_waiter_limit(1, 4)?;
    // A follow-up dispatch on the same one-permit scheduler proves the
    // permit was released, and that dropping its caller leaves its work
    // supervised for the default grace period.
    let followup = harness(
        registry(vec![Arc::clone(&tool)])?,
        scheduler.clone(),
        ToolRuntimeConfig::with_waiter_limit(1, 4)?,
        None,
    )?;
    let harness = harness(
        registry(vec![tool])?,
        scheduler,
        ToolRuntimeConfig::with_waiter_limit(1, 4)?,
        Some(Duration::from_millis(50)),
    )?;
    let invocation = harness.prepare("cleanup", 31)?;
    let call = invocation.call_id();
    let cancellation = CancellationToken::new();
    let task = spawn_execute(
        harness.runtime.clone(),
        harness.authorize(invocation)?,
        harness.control(call, cancellation.clone())?,
    );
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, call);
    cancellation.cancel();
    let Err(error) = task.wait("cleanup execution")? else {
        return Err("cleanup unexpectedly completed before its deadline".into());
    };
    assert_eq!(error.kind(), ToolRuntimeErrorKind::CleanupTimeout);
    assert!(finished_rx.try_recv().is_err());

    let blocked = followup.prepare("cleanup", 32)?;
    let blocked_call = blocked.call_id();
    let mut blocked_execution = Box::pin(followup.runtime.execute(
        followup.authorize(blocked)?,
        followup.control(blocked_call, CancellationToken::new())?,
    ));
    assert!(poll_once(blocked_execution.as_mut()).is_pending());
    assert_eq!(started_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?, blocked_call);
    drop(blocked_execution);

    gate.open();
    assert_eq!(
        finished_rx.recv_timeout(THREAD_EVENT_TIMEOUT)?,
        blocked_call
    );
    Ok(())
}

fn take_lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
