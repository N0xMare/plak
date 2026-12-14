//! A cell session dropped and rebuilt over one store between steps, as a
//! Durable Object reset leaves it. Each nested target counts the effects it
//! runs, so a call sent twice shows as two executions.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::pin::{Pin, pin};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, Digest, DigestDomain, FixedClock, RunId,
    Timestamp, ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName,
    ToolOutputContract, TurnId,
};
use plakous_tools::{
    AlwaysAllowPolicy, EffectAuthorizationGrantSource, ExecutionEnvironment,
    ExecutionEnvironmentConfig, ExecutionEnvironmentScope, ProgressSink, ReadOnlyToolPolicy,
    ToolContext, ToolInvocationRequest, ToolPolicy, ToolPolicyRevision,
};
use serde_json::{Value, json};

use super::super::{
    CellStore, CellStoreError, CellValue, Completion, NestedCall, NestedCallEvent,
    NestedCallFuture, NestedCallObserver, NestedCallPhase, NestedCallSite, NestedTool, OutputItem,
};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const RUN: &str = "00000000-0000-0000-0000-000000000401";
const TURN: &str = "00000000-0000-0000-0000-000000000402";
const ATTEMPT: &str = "00000000-0000-0000-0000-000000000403";
const OUTER_CALL: &str = "00000000-0000-0000-0000-000000000404";
/// A later call, in a later turn and attempt, that observes the cell.
const LATER: Ids = Ids {
    turn: "00000000-0000-0000-0000-000000000492",
    attempt: "00000000-0000-0000-0000-000000000493",
    call: "00000000-0000-0000-0000-000000000499",
    tag: 2,
};
const ORIGIN: Ids = Ids {
    turn: TURN,
    attempt: ATTEMPT,
    call: OUTER_CALL,
    tag: 1,
};

/// A store a test can freeze: once frozen it keeps what it held and ignores
/// every later write, as an activation that died leaves it.
#[derive(Default)]
struct Rows {
    held: Mutex<BTreeMap<String, Vec<u8>>>,
    /// Freeze after this many saves of `cell:` keys; 0 never.
    freeze_after: AtomicUsize,
    cell_saves: AtomicUsize,
    frozen: AtomicBool,
    /// Fail this numbered save of a `cell:` key; 0 never.
    fail_cell_save: AtomicUsize,
    /// Slow down index reads, to widen a read-modify-write race.
    slow_index: AtomicBool,
    /// Every row ever saved, in order.
    written: Mutex<Vec<Vec<u8>>>,
}

impl Rows {
    fn keys(&self) -> Vec<String> {
        self.held.lock().unwrap().keys().cloned().collect()
    }

    fn has(&self, key: &str) -> bool {
        self.held.lock().unwrap().contains_key(key)
    }

    /// Whether any row ever saved contains `needle`.
    fn ever_held(&self, needle: &[u8]) -> bool {
        self.written
            .lock()
            .unwrap()
            .iter()
            .any(|row| row.windows(needle.len()).any(|window| window == needle))
    }

    fn open_cells(&self) -> TestResult<Vec<String>> {
        let Some(bytes) = self.load(INDEX)? else {
            return Ok(Vec::new());
        };
        let index: Value = serde_json::from_slice(&bytes)?;
        Ok(index["open"]
            .as_array()
            .ok_or("no open cells")?
            .iter()
            .filter_map(|open| open[0].as_str().map(str::to_owned))
            .collect())
    }
}

impl CellStore for Rows {
    fn save(&self, key: &str, bytes: &[u8]) -> Result<(), CellStoreError> {
        if self.frozen.load(Ordering::Acquire) {
            return Ok(());
        }
        if key.starts_with("cell:") {
            let n = self.cell_saves.fetch_add(1, Ordering::AcqRel) + 1;
            if n == self.fail_cell_save.load(Ordering::Acquire) {
                return Err("the store is unavailable".into());
            }
            if n == self.freeze_after.load(Ordering::Acquire) {
                self.frozen.store(true, Ordering::Release);
            }
        }
        self.written.lock().unwrap().push(bytes.to_vec());
        self.held
            .lock()
            .unwrap()
            .insert(key.to_owned(), bytes.to_vec());
        Ok(())
    }

    fn load(&self, key: &str) -> Result<Option<Vec<u8>>, CellStoreError> {
        let bytes = self.held.lock().unwrap().get(key).cloned();
        if key == INDEX && self.slow_index.load(Ordering::Acquire) {
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(bytes)
    }

    fn remove(&self, key: &str) {
        if !self.frozen.load(Ordering::Acquire) {
            self.held.lock().unwrap().remove(key);
        }
    }
}

/// What one nested call saw of its context.
#[derive(Clone, Debug)]
struct Seen {
    site: NestedCallSite,
    call: CallId,
    run: RunId,
    turn: TurnId,
    attempt: AttemptId,
    claim: Option<Digest>,
    deadline: Option<Timestamp>,
    lookup_only: bool,
}

/// Doubles `n`, counting each time it does. A `keyed` target is
/// replay-safe: it answers a call id it already ran from its record, and a
/// lookup-only call of an id it holds no record of with an unknown outcome,
/// running nothing. With
/// `hang` a call runs and then never returns, as when the activation dies
/// before its answer arrives; with `hold` it waits for `release` (or its
/// cancellation) before it runs.
#[derive(Default)]
struct Target {
    keyed: bool,
    hang: AtomicBool,
    hold: AtomicBool,
    release: tokio::sync::Notify,
    saw_cancel: AtomicBool,
    /// Cancels this token and returns an error, as a topology call does
    /// when its caller is cancelled while it answers.
    cancel_outer: Mutex<Option<CancellationToken>>,
    sent: Mutex<Vec<Seen>>,
    executions: Mutex<Vec<CallId>>,
    answers: Mutex<HashMap<CallId, Value>>,
    /// The sites the session said it stored an answer for.
    stored: Mutex<Vec<NestedCallSite>>,
}

impl Target {
    fn keyed() -> Self {
        Self {
            keyed: true,
            ..Self::default()
        }
    }

    fn sent(&self) -> Vec<Seen> {
        self.sent.lock().unwrap().clone()
    }

    fn executions(&self) -> Vec<CallId> {
        self.executions.lock().unwrap().clone()
    }
}

impl NestedCall for Target {
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let call = context.call_id();
            self.sent.lock().unwrap().push(Seen {
                site,
                call,
                run: context.run_id(),
                turn: context.turn_id(),
                attempt: context.attempt_id(),
                claim: context.claim_evidence(),
                deadline: context.deadline(),
                lookup_only: context.lookup_only(),
            });
            let outer = self.cancel_outer.lock().unwrap().take();
            if let Some(outer) = outer {
                outer.cancel();
                return Err("topology call cancelled".to_owned());
            }
            if self.keyed
                && let Some(answer) = self.answers.lock().unwrap().get(&call).cloned()
            {
                return Ok(CellValue::from(answer));
            }
            if self.keyed && context.lookup_only() {
                return Err("its outcome is unknown: no record of it is kept".to_owned());
            }
            if self.hold.load(Ordering::Acquire) {
                tokio::select! {
                    () = self.release.notified() => {}
                    () = context.cancellation().cancelled() => {
                        self.saw_cancel.store(true, Ordering::Release);
                        return Err("cancelled".to_owned());
                    }
                }
            }
            let n = input["n"].as_i64().ok_or("n is not an integer")?;
            let answer = json!({ "doubled": n * 2 });
            self.executions.lock().unwrap().push(call);
            self.answers.lock().unwrap().insert(call, answer.clone());
            if self.hang.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            Ok(CellValue::from(answer))
        })
    }

    fn stored(&self, site: &NestedCallSite) {
        self.stored.lock().unwrap().push(site.clone());
    }
}

fn clock() -> TestResult<Arc<dyn Clock>> {
    Ok(Arc::new(FixedClock::new(Timestamp::new(71, 0)?)))
}

fn tool(name: &str, effect: ToolEffect, target: &Arc<Target>) -> TestResult<NestedTool> {
    let definition = ToolDefinition::new(
        ToolName::new(name)?,
        "test.v1",
        "Doubles n.",
        ToolInputContract::structured(json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "properties": {"n": {"type": "integer"}},
            "required": ["n"],
            "additionalProperties": false
        }))?,
        ToolOutputContract::portable_model_content(),
        ToolConcurrency::Serial,
        effect,
    )?;
    Ok(NestedTool::from_definition(
        &definition,
        Arc::clone(target) as Arc<dyn NestedCall>,
    ))
}

fn session_with(
    store: &Arc<Rows>,
    nested: Vec<NestedTool>,
    policy: Arc<dyn ToolPolicy>,
    options: CellSessionOptions,
) -> TestResult<CellSession> {
    Ok(CellSession::new(
        Arc::clone(store) as Arc<dyn CellStore>,
        clock()?,
        nested,
        policy,
        options,
    )?)
}

/// A session over `store` whose cells may call `double` on `target`.
fn session(store: &Arc<Rows>, target: &Arc<Target>, replay_safe: bool) -> TestResult<CellSession> {
    let mut double = tool("double", ToolEffect::Mutating, target)?;
    if replay_safe {
        double = double.replay_safe();
    }
    session_with(
        store,
        vec![double],
        Arc::new(AlwaysAllowPolicy),
        CellSessionOptions::default(),
    )
}

#[derive(Clone, Copy)]
struct Ids {
    turn: &'static str,
    attempt: &'static str,
    call: &'static str,
    /// Distinguishes the call's claim evidence and deadline.
    tag: u8,
}

/// A calling tool call's context, with claim evidence and a deadline.
struct Outer {
    context: ToolContext,
    claim: Digest,
    deadline: Timestamp,
    workspace: tempfile::TempDir,
}

fn outer_call(ids: Ids) -> TestResult<Outer> {
    let workspace = tempfile::tempdir()?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(RunId::from_str(RUN)?),
        workspace.path(),
        workspace.path(),
        ExecutionEnvironmentConfig::default(),
    )?);
    outer_call_in(ids, environment, workspace)
}

/// [`outer_call`] in `environment`, over `workspace`.
fn outer_call_in(
    ids: Ids,
    environment: Arc<ExecutionEnvironment>,
    workspace: tempfile::TempDir,
) -> TestResult<Outer> {
    let run = RunId::from_str(RUN)?;
    let turn = TurnId::from_str(ids.turn)?;
    let attempt = AttemptId::from_str(ids.attempt)?;
    let call = CallId::from_str(ids.call)?;
    let mut builder = ToolRegistryBuilder::default();
    for registration in super::super::ptc_registrations(
        super::super::Ptc::JavaScript,
        false,
        &super::super::PtcCells::default(),
        "plakous.test",
        b"session-test",
    )? {
        builder.register(registration)?;
    }
    let registry = builder.freeze();
    let invocation = registry.prepare(ToolInvocationRequest::new(
        run,
        turn,
        attempt,
        call,
        ToolName::new("exec_js")?,
        ToolCorrelation::default(),
        Arc::<str>::from(r#"{"source":"text(1)"}"#),
    ))?;
    let intent = Digest::sha256(DigestDomain::Snapshot, 1, &[b"session-intent"])?;
    let claim = Digest::sha256(DigestDomain::Snapshot, 1, &[b"session-claim", &[ids.tag]])?;
    let invocation = plakous_tools::internal::bind_effect_dispatch(invocation, intent, claim);
    let binding = plakous_tools::internal::authorization_binding(
        &invocation,
        environment.descriptor().clone(),
        ToolPolicyRevision::new("cell-session-test", 1)?,
    )?;
    let grant = plakous_tools::internal::authorization_grant(
        binding,
        EffectAuthorizationGrantSource::Policy,
    );
    let (progress, _receiver) = ProgressSink::channel(8, call, clock()?)?;
    let deadline = Timestamp::new(9_000 + u64::from(ids.tag), 0)?;
    let context = plakous_tools::internal::tool_context(
        run,
        turn,
        attempt,
        CancellationToken::new(),
        Some(deadline),
        clock()?,
        environment,
        grant,
        progress,
    );
    Ok(Outer {
        context: plakous_tools::internal::bind_claim_evidence(context, claim),
        claim,
        deadline,
        workspace,
    })
}

fn texts(output: &[OutputItem]) -> Vec<String> {
    output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Text { text } | OutputItem::Notify { text } => {
                Some(text.trim_end().to_owned())
            }
            _ => None,
        })
        .collect()
}

fn error(observation: &Observation) -> String {
    match &observation.state {
        CellState::Done(Completion { error, .. }) => error.clone().unwrap_or_default(),
        other => format!("{other:?}"),
    }
}

/// Polls `future` until `ready` holds, as an activation runs until it dies.
async fn run_until<F: Future>(mut future: Pin<&mut F>, ready: impl Fn() -> bool) {
    for _ in 0..1_000 {
        if ready() {
            return;
        }
        let done = std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_ready()));
        assert!(!done.await, "the call ended first");
        tokio::task::yield_now().await;
    }
    panic!("never reached");
}

const ZERO: Option<Duration> = Some(Duration::ZERO);

/// Waits on `cell` on fresh sessions until it ends; returns its output and
/// completion.
async fn wait_out(
    store: &Arc<Rows>,
    target: &Arc<Target>,
    cell: &str,
    mut delivered: Vec<String>,
) -> TestResult<(Vec<String>, Completion)> {
    let waiter = outer_call(LATER)?;
    for _ in 0..20 {
        let observed = session(store, target, false)?
            .wait(cell, ZERO, false, &waiter.context)
            .await?;
        delivered.extend(texts(&observed.output));
        match observed.state {
            CellState::Running => {}
            CellState::Done(completion) => return Ok((delivered, completion)),
            other => return Err(format!("{other:?}").into()),
        }
    }
    Err("the cell never finished".into())
}

/// Every `exec` and `wait` runs on a session built fresh over the store, so
/// nothing but the store carries the cell from one step to the next: each
/// step either sends one nested call or runs the cell to its next one.
#[tokio::test]
async fn a_cell_resumes_from_the_store_alone_after_a_reset_between_every_step() -> TestResult {
    for (language, source) in [
        (
            Language::JavaScript,
            "const a = await tools.double({n: 3}); text(`a=${a.doubled}`); \
             const b = await tools.double({n: a.doubled}); text(`b=${b.doubled}`);",
        ),
        (
            Language::Python,
            "a = await double(n=3)\nprint(f\"a={a['doubled']}\")\n\
             b = await double(n=a['doubled'])\nprint(f\"b={b['doubled']}\")",
        ),
    ] {
        let store = Arc::new(Rows::default());
        let target = Arc::new(Target::default());
        let outer = outer_call(ORIGIN)?;
        let first = session(&store, &target, false)?
            .exec(language, source, ZERO, &outer.context)
            .await?;
        assert_eq!(first.state, CellState::Running, "{language:?}");
        let (delivered, completion) =
            wait_out(&store, &target, &first.cell, texts(&first.output)).await?;
        assert_eq!(completion.error, None, "{language:?}");
        // Each output item is delivered exactly once across the resets.
        assert_eq!(delivered, ["a=6", "b=12"], "{language:?}");

        // Two calls of the same tool in one cell: two derived ids, each
        // sent and run once, both derived from the call that started the
        // cell, not the ones that observed it.
        let origin = CallId::from_str(OUTER_CALL)?;
        let ids = target
            .sent()
            .iter()
            .map(|seen| seen.call)
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            [
                nested_call_id(origin, &first.cell, 1)?,
                nested_call_id(origin, &first.cell, 2)?
            ],
            "{language:?}"
        );
        assert_eq!(target.executions(), ids, "{language:?}");
        // Each answer, once stored, is reported under the site it was
        // sent at, also across the resets.
        let sites = target
            .sent()
            .into_iter()
            .map(|seen| seen.site)
            .collect::<Vec<_>>();
        assert_eq!(*target.stored.lock().unwrap(), sites, "{language:?}");
        // Nothing of the cell is left in the store; the session's retained
        // Python globals are.
        let left = store
            .keys()
            .into_iter()
            .filter(|key| !key.starts_with("state:"))
            .collect::<Vec<_>>();
        assert_eq!(left, [INDEX], "{language:?}");
    }
    Ok(())
}

/// Every report a session's observer was told, across sessions.
#[derive(Default)]
struct Reports(Mutex<Vec<NestedCallEvent>>);

impl NestedCallObserver for Reports {
    fn observe(&self, event: NestedCallEvent) {
        self.0.lock().unwrap().push(event);
    }
}

impl Reports {
    /// The phases reported for each call, by call in the order first seen.
    fn by_call(&self) -> Vec<(String, Vec<NestedCallPhase>)> {
        let mut calls: Vec<(String, Vec<NestedCallPhase>)> = Vec::new();
        for event in self.0.lock().unwrap().iter() {
            match calls.iter_mut().find(|(call, _)| *call == event.call) {
                Some((_, phases)) => phases.push(event.phase.clone()),
                None => calls.push((event.call.clone(), vec![event.phase.clone()])),
            }
        }
        calls
    }
}

/// A host that shows a cell's nested calls is told of each one as the cell
/// makes it and again as its answer arrives, under the call that started
/// the cell, even when later calls on fresh sessions drive it.
#[tokio::test]
async fn an_observer_sees_each_nested_call_sent_and_answered_across_resets() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let reports = Arc::new(Reports::default());
    let observed = |session: CellSession| {
        session.with_observer(Arc::clone(&reports) as Arc<dyn NestedCallObserver>)
    };
    let outer = outer_call(ORIGIN)?;
    let first = observed(session(&store, &target, false)?)
        .exec(
            Language::JavaScript,
            "const a = await tools.double({n: 3}); await tools.double({n: a.doubled});",
            ZERO,
            &outer.context,
        )
        .await?;
    let waiter = outer_call(LATER)?;
    let mut state = first.state;
    for _ in 0..20 {
        if state != CellState::Running {
            break;
        }
        state = observed(session(&store, &target, false)?)
            .wait(&first.cell, ZERO, false, &waiter.context)
            .await?
            .state;
    }
    assert!(matches!(state, CellState::Done(_)), "{state:?}");
    let origin = CallId::from_str(OUTER_CALL)?;
    let ids = [
        nested_call_id(origin, &first.cell, 1)?.to_string(),
        nested_call_id(origin, &first.cell, 2)?.to_string(),
    ];
    let calls = reports.by_call();
    assert_eq!(
        calls
            .iter()
            .map(|(call, _)| call.as_str())
            .collect::<Vec<_>>(),
        ids
    );
    for ((_, phases), (input, answer)) in calls.iter().zip([(3, 6), (6, 12)]) {
        // A restored cell reads a stored answer again and reports it again;
        // the first report is the send, and every later one the answer.
        assert_eq!(phases[0], NestedCallPhase::Sent(json!({"n": input})));
        assert!(phases.len() > 1);
        for phase in &phases[1..] {
            assert_eq!(
                *phase,
                NestedCallPhase::Answered(Ok(CellValue::from(json!({"doubled": answer}))))
            );
        }
    }
    for event in reports.0.lock().unwrap().iter() {
        assert_eq!(event.origin, OUTER_CALL);
        assert_eq!(event.cell, first.cell);
        assert_eq!(
            (event.tool.as_str(), event.canonical.as_str()),
            ("double", "double")
        );
    }
    Ok(())
}

/// The nested call's key (run, turn, attempt, call id) is the starting
/// call's however late it is sent; its claim evidence and deadline are
/// those of the call sending it. A reset after a replay-safe call ran but
/// before its answer arrived makes a `wait` in a later turn and attempt
/// send it again under the same key, and the target answers from its
/// record.
#[tokio::test]
async fn a_resent_call_keeps_the_starting_calls_key_under_a_later_attempt() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::keyed());
    let outer = outer_call(ORIGIN)?;
    target.hang.store(true, Ordering::Release);
    let cell = {
        let first = session(&store, &target, true)?;
        let exec = pin!(first.exec(
            Language::JavaScript,
            "const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            None,
            &outer.context,
        ));
        run_until(exec, || !target.sent().is_empty()).await;
        // The activation dies here.
        store.open_cells()?.pop().ok_or("no open cell")?
    };
    target.hang.store(false, Ordering::Release);
    let waiter = outer_call(LATER)?;
    let observed = session(&store, &target, true)?
        .wait(&cell, None, false, &waiter.context)
        .await?;
    assert_eq!(error(&observed), "");
    assert_eq!(texts(&observed.output), ["a=10"]);

    let sent = target.sent();
    assert_eq!(sent.len(), 2);
    let origin = CallId::from_str(OUTER_CALL)?;
    for seen in &sent {
        assert_eq!(seen.call, nested_call_id(origin, &cell, 1)?);
        assert_eq!(seen.run, RunId::from_str(RUN)?);
        assert_eq!(seen.turn, TurnId::from_str(TURN)?);
        assert_eq!(seen.attempt, AttemptId::from_str(ATTEMPT)?);
        assert_eq!(seen.site.turn, TURN);
        assert_eq!(seen.site.call, seen.call.to_string());
    }
    assert_eq!(sent[0].claim, Some(outer.claim));
    assert_eq!(sent[0].deadline, Some(outer.deadline));
    assert_eq!(sent[1].claim, Some(waiter.claim));
    assert_eq!(sent[1].deadline, Some(waiter.deadline));
    assert_ne!(outer.claim, waiter.claim);
    // Only the resend is lookup-only.
    assert_eq!(
        sent.iter().map(|seen| seen.lookup_only).collect::<Vec<_>>(),
        [false, true]
    );
    assert_eq!(target.executions().len(), 1);
    assert_eq!(store.keys(), [INDEX]);
    Ok(())
}

/// A replay-safe call ran, the activation died before its answer arrived,
/// and its target has since dropped its record of the call id: the
/// restored cell's resend may only look it up, so the cell learns its
/// outcome is unknown and nothing runs twice.
#[tokio::test]
async fn a_resent_call_whose_record_was_dropped_runs_nothing() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::keyed());
    let outer = outer_call(ORIGIN)?;
    target.hang.store(true, Ordering::Release);
    let cell = {
        let first = session(&store, &target, true)?;
        let exec = pin!(first.exec(
            Language::JavaScript,
            "const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            None,
            &outer.context,
        ));
        run_until(exec, || !target.sent().is_empty()).await;
        store.open_cells()?.pop().ok_or("no open cell")?
    };
    target.hang.store(false, Ordering::Release);
    target.answers.lock().unwrap().clear();
    let waiter = outer_call(LATER)?;
    let observed = session(&store, &target, true)?
        .wait(&cell, None, false, &waiter.context)
        .await?;
    assert!(
        error(&observed).contains("outcome is unknown"),
        "{observed:?}"
    );
    assert_eq!(texts(&observed.output), Vec::<String>::new());
    assert_eq!(target.executions().len(), 1);
    Ok(())
}

/// A call of a tool that is not replay-safe ran, and the activation died
/// before its answer arrived: the restored cell is told its outcome is
/// unknown and the call is never sent again.
#[tokio::test]
async fn a_sent_call_of_a_tool_that_is_not_replay_safe_is_not_sent_again() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    target.hang.store(true, Ordering::Release);
    let cell = {
        let first = session(&store, &target, false)?;
        let exec = pin!(first.exec(
            Language::JavaScript,
            "const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            None,
            &outer.context,
        ));
        run_until(exec, || !target.sent().is_empty()).await;
        store.open_cells()?.pop().ok_or("no open cell")?
    };
    target.hang.store(false, Ordering::Release);
    let waiter = outer_call(LATER)?;
    let observed = session(&store, &target, false)?
        .wait(&cell, None, false, &waiter.context)
        .await?;
    let error = error(&observed);
    assert!(
        error.contains("outcome of this double call is unknown"),
        "{error}"
    );
    assert!(error.contains("stopped before it answered"), "{error}");
    assert_eq!(target.sent().len(), 1);
    assert_eq!(target.executions().len(), 1);
    assert_eq!(store.keys(), [INDEX]);
    Ok(())
}

/// The calling call is cancelled while its nested call answers: the answer
/// is not stored as the tool's, the cell stays open, and the call counts
/// as sent.
#[tokio::test]
async fn a_cancelled_calls_answer_is_not_stored() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    *target.cancel_outer.lock().unwrap() = Some(outer.context.cancellation().clone());
    let started = session(&store, &target, false)?
        .exec(
            Language::JavaScript,
            "const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            None,
            &outer.context,
        )
        .await;
    assert!(matches!(started, Err(CellSessionError::Cancelled(_))));
    let cell = store.open_cells()?.pop().ok_or("no open cell")?;
    assert!(!store.has(&format!("answer:{cell}:1")));
    assert!(store.has(&format!("sent:{cell}:1")));
    assert!(
        target.stored.lock().unwrap().is_empty(),
        "a dropped answer is not reported"
    );
    let waiter = outer_call(LATER)?;
    let observed = session(&store, &target, false)?
        .wait(&cell, None, false, &waiter.context)
        .await?;
    let error = error(&observed);
    assert!(!error.contains("topology call cancelled"), "{error}");
    assert!(error.contains("unknown"), "{error}");
    assert!(error.contains("was cancelled while it ran"), "{error}");
    Ok(())
}

#[tokio::test]
async fn cancelling_the_calling_call_cancels_its_nested_call() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    target.hold.store(true, Ordering::Release);
    let outer = outer_call(ORIGIN)?;
    let session = session(&store, &target, false)?;
    let exec = session.exec(
        Language::JavaScript,
        "await tools.double({n: 1});",
        None,
        &outer.context,
    );
    let cancel = async {
        while target.sent().is_empty() {
            tokio::task::yield_now().await;
        }
        outer.context.cancellation().cancel();
    };
    let (started, ()) = tokio::join!(exec, cancel);
    assert!(matches!(started, Err(CellSessionError::Cancelled(_))));
    assert!(target.saw_cancel.load(Ordering::Acquire));
    assert_eq!(target.executions(), Vec::<CallId>::new());
    Ok(())
}

/// A window ends while a nested call runs: the cell is reported running
/// with its output so far, and the next `wait` takes the same call's
/// answer without sending it again.
#[tokio::test]
async fn a_window_ends_while_a_nested_call_runs() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    target.hold.store(true, Ordering::Release);
    let outer = outer_call(ORIGIN)?;
    let session = session(&store, &target, false)?;
    let started = tokio::time::timeout(
        Duration::from_secs(10),
        session.exec(
            Language::JavaScript,
            "text('before'); const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            Some(Duration::from_millis(50)),
            &outer.context,
        ),
    )
    .await??;
    assert_eq!(started.state, CellState::Running);
    assert_eq!(texts(&started.output), ["before"]);
    assert_eq!(target.sent().len(), 1);
    target.release.notify_one();
    let waiter = outer_call(LATER)?;
    let observed = session
        .wait(&started.cell, None, false, &waiter.context)
        .await?;
    assert_eq!(error(&observed), "");
    assert_eq!(texts(&observed.output), ["a=10"]);
    assert_eq!(target.sent().len(), 1);
    assert_eq!(target.executions().len(), 1);
    Ok(())
}

/// Terminating a cell whose nested call is still in flight cancels that
/// call, and the target sees the cancellation before the call is dropped.
#[tokio::test]
async fn terminate_cancels_a_nested_call_in_flight() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    target.hold.store(true, Ordering::Release);
    let outer = outer_call(ORIGIN)?;
    let reports = Arc::new(Reports::default());
    let session = session(&store, &target, false)?
        .with_observer(Arc::clone(&reports) as Arc<dyn NestedCallObserver>);
    let started = session
        .exec(
            Language::JavaScript,
            "await tools.double({n: 5});",
            Some(Duration::from_millis(20)),
            &outer.context,
        )
        .await?;
    assert_eq!(started.state, CellState::Running);
    assert!(!target.saw_cancel.load(Ordering::Acquire));
    let ended = session
        .wait(&started.cell, None, true, &outer.context)
        .await?;
    assert_eq!(ended.state, CellState::Terminated);
    assert!(target.saw_cancel.load(Ordering::Acquire));
    // A host showing the call sees it end unanswered.
    let phases = reports.by_call().pop().map(|(_, phases)| phases);
    assert_eq!(
        phases,
        Some(vec![
            NestedCallPhase::Sent(json!({"n": 5})),
            NestedCallPhase::Dropped
        ])
    );
    assert_eq!(target.executions(), Vec::<CallId>::new());
    assert_eq!(store.keys(), [INDEX]);
    Ok(())
}

/// Each nested call is admitted by the session's policy under the nested
/// tool's own definition; a denied call is not sent and the cell sees why.
#[tokio::test]
async fn a_nested_call_the_policy_denies_is_not_sent() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let observed = session_with(
        &store,
        vec![
            tool("peek", ToolEffect::ReadOnly, &target)?,
            tool("double", ToolEffect::Mutating, &target)?,
        ],
        Arc::new(ReadOnlyToolPolicy),
        CellSessionOptions::default(),
    )?
    .exec(
        Language::JavaScript,
        "const p = await tools.peek({n: 2}); text(`p=${p.doubled}`); \
         await tools.double({n: 1}); text('never');",
        None,
        &outer.context,
    )
    .await?;
    assert_eq!(texts(&observed.output), ["p=4"]);
    assert!(
        error(&observed).contains("double was denied"),
        "{observed:?}"
    );
    assert_eq!(target.sent().len(), 1);
    Ok(())
}

/// A cell computing when its activation ended is reported lost by the
/// next `wait`, even after another cell opened first.
#[tokio::test]
async fn a_cell_computing_when_its_activation_ended_is_lost() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let first = session(&store, &target, false)?;
    let started = first
        .exec(
            Language::JavaScript,
            "text('before'); let i = 0; while (i < 1e9) { i++; } text('after');",
            ZERO,
            &outer.context,
        )
        .await?;
    assert_eq!(started.state, CellState::Running);
    assert_eq!(texts(&started.output), ["before"]);
    // The same activation still has it in memory.
    let still = first
        .wait(&started.cell, ZERO, false, &outer.context)
        .await?;
    assert_eq!(still.state, CellState::Running);
    assert_eq!(texts(&still.output), Vec::<String>::new());
    drop(first);

    let other = session(&store, &target, false)?
        .exec(Language::JavaScript, "text('other');", None, &outer.context)
        .await?;
    assert_eq!(texts(&other.output), ["other"]);
    let lost = session(&store, &target, false)?
        .wait(&started.cell, ZERO, false, &outer.context)
        .await?;
    assert_eq!(lost.state, CellState::Lost);
    assert_eq!(store.keys(), [INDEX]);
    let again = session(&store, &target, false)?
        .wait(&started.cell, ZERO, false, &outer.context)
        .await;
    assert_eq!(again, Err(CellSessionError::UnknownCell(started.cell)));
    Ok(())
}

#[tokio::test]
async fn terminate_ends_a_waiting_cell_and_sends_nothing() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let started = session(&store, &target, false)?
        .exec(
            Language::Python,
            "print('started')\nawait double(n=1)\nprint('never')",
            ZERO,
            &outer.context,
        )
        .await?;
    assert_eq!(started.state, CellState::Running);
    assert_eq!(texts(&started.output), ["started"]);
    let ended = session(&store, &target, false)?
        .wait(&started.cell, ZERO, true, &outer.context)
        .await?;
    assert_eq!(ended.state, CellState::Terminated);
    assert!(target.sent().is_empty());
    assert_eq!(store.keys(), [INDEX]);
    Ok(())
}

#[tokio::test]
async fn store_values_and_python_globals_outlive_their_cell() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    for (language, first, second, expected) in [
        (
            Language::JavaScript,
            "store('k', 41);",
            "text(String(load('k') + 1));",
            "42",
        ),
        (
            Language::Python,
            "x = (await double(n=20))['doubled'] + 1",
            "print(x + 1)",
            "42",
        ),
    ] {
        let done = session(&store, &target, false)?
            .exec(language, first, None, &outer.context)
            .await?;
        assert_eq!(error(&done), "", "{language:?}");
        let later = session(&store, &target, false)?
            .exec(language, second, None, &outer.context)
            .await?;
        assert_eq!(error(&later), "", "{language:?}");
        assert_eq!(texts(&later.output), [expected], "{language:?}");
    }
    Ok(())
}

/// Stored Python globals that cannot be restored are dropped: the cell
/// that found them runs without them and says so, and the globals it
/// leaves serve the next cell.
#[tokio::test]
async fn python_globals_that_cannot_be_restored_are_reset() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    store.save("state:python", b"not a globals snapshot")?;
    let first = session(&store, &target, false)?
        .exec(
            Language::Python,
            "x = 41\nprint('ran')",
            None,
            &outer.context,
        )
        .await?;
    assert_eq!(error(&first), "");
    let said = texts(&first.output);
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(
        said[0].starts_with("Python globals from earlier cells could not be restored")
            && said[0].ends_with("so they were reset; this cell starts without them"),
        "{said:?}"
    );
    assert_eq!(said[1], "ran");
    let later = session(&store, &target, false)?
        .exec(Language::Python, "print(x + 1)", None, &outer.context)
        .await?;
    assert_eq!(error(&later), "");
    assert_eq!(texts(&later.output), ["42"]);
    Ok(())
}

/// Retained state past its bound is not kept, and the cell that stored it
/// still finishes with its result; earlier values stay.
#[tokio::test]
async fn state_past_its_bound_is_refused_and_the_cell_still_finishes() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let open = || {
        session_with(
            &store,
            vec![tool("double", ToolEffect::Mutating, &target)?],
            Arc::new(AlwaysAllowPolicy),
            CellSessionOptions {
                max_state_bytes: 64,
                ..CellSessionOptions::default()
            },
        )
    };
    let small = open()?
        .exec(Language::JavaScript, "store('k', 1);", None, &outer.context)
        .await?;
    assert_eq!(error(&small), "");
    let big = open()?
        .exec(
            Language::JavaScript,
            "store('big', 'x'.repeat(1000)); text('stored');",
            None,
            &outer.context,
        )
        .await?;
    assert_eq!(error(&big), "");
    let output = texts(&big.output);
    assert_eq!(output[0], "stored");
    assert!(output[1].contains("exceed 64 bytes"), "{output:?}");
    let later = open()?
        .exec(
            Language::JavaScript,
            "text(`${load('k')} ${load('big')}`);",
            None,
            &outer.context,
        )
        .await?;
    assert_eq!(texts(&later.output), ["1 undefined"]);
    Ok(())
}

/// Python globals past the state bound are not kept: the cell that made
/// them finishes and says so, and the next cell starts without any.
#[tokio::test]
async fn python_globals_past_their_bound_are_dropped_and_the_cell_still_finishes() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let open = || {
        session_with(
            &store,
            vec![tool("double", ToolEffect::Mutating, &target)?],
            Arc::new(AlwaysAllowPolicy),
            CellSessionOptions {
                max_state_bytes: 4096,
                ..CellSessionOptions::default()
            },
        )
    };
    let small = open()?
        .exec(Language::Python, "x = 1", None, &outer.context)
        .await?;
    assert_eq!(error(&small), "");
    assert!(texts(&small.output).is_empty(), "{:?}", small.output);
    let big = open()?
        .exec(
            Language::Python,
            "big = 'x' * 100000\nprint('made')",
            None,
            &outer.context,
        )
        .await?;
    assert_eq!(error(&big), "");
    let output = texts(&big.output);
    assert_eq!(output[0], "made");
    assert!(
        output[1].starts_with("Python globals were not kept")
            && output[1].ends_with("the next cell starts without them"),
        "{output:?}"
    );
    let later = open()?
        .exec(
            Language::Python,
            "try:\n    print(x)\nexcept NameError:\n    print('reset')",
            None,
            &outer.context,
        )
        .await?;
    assert_eq!(error(&later), "");
    assert_eq!(texts(&later.output), ["reset"]);
    Ok(())
}

/// The activation dies right after a cell's record is stored at a wait,
/// before the answers that record replaced are removed; the cell's later
/// records keep listing them until they are, so none outlives the cell.
#[tokio::test]
async fn rows_left_by_a_reset_before_their_removal_are_removed_later() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    let started = session(&store, &target, false)?
        .exec(
            Language::JavaScript,
            "let n = 1; for (let i = 0; i < 3; i++) { n = (await tools.double({n})).doubled; } \
             text(`n=${n}`);",
            ZERO,
            &outer.context,
        )
        .await?;
    // Saves of the record so far: before it ran, at its first wait, and
    // when the exec returned. The first `wait` answers the call and saves
    // it again; the second resumes it and saves it at its second wait,
    // where the activation dies.
    store.freeze_after.store(
        store.cell_saves.load(Ordering::Acquire) + 2,
        Ordering::Release,
    );
    let waiter = outer_call(LATER)?;
    for _ in 0..2 {
        session(&store, &target, false)?
            .wait(&started.cell, ZERO, false, &waiter.context)
            .await?;
    }
    assert!(store.frozen.load(Ordering::Acquire));
    assert!(store.has(&format!("answer:{}:1", started.cell)));
    store.frozen.store(false, Ordering::Release);
    store.freeze_after.store(0, Ordering::Release);

    let (_, completion) = wait_out(&store, &target, &started.cell, Vec::new()).await?;
    assert_eq!(completion.error, None);
    assert_eq!(store.keys(), [INDEX]);
    Ok(())
}

/// A cell whose record cannot be stored when its window ends is forgotten,
/// not left open in the index.
#[tokio::test]
async fn a_cell_that_cannot_be_held_is_forgotten() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let outer = outer_call(ORIGIN)?;
    // The record's second save is when the window ends.
    store.fail_cell_save.store(2, Ordering::Release);
    let session = session(&store, &target, false)?;
    let started = session
        .exec(
            Language::JavaScript,
            "let i = 0; while (i < 1e9) { i++; }",
            ZERO,
            &outer.context,
        )
        .await;
    assert!(matches!(started, Err(CellSessionError::Failed(_))));
    assert_eq!(store.open_cells()?, Vec::<String>::new());
    assert_eq!(
        session.wait("1", ZERO, false, &outer.context).await,
        Err(CellSessionError::UnknownCell("1".to_owned()))
    );
    Ok(())
}

#[test]
fn concurrent_opens_take_distinct_cell_ids() -> TestResult {
    let store = Arc::new(Rows::default());
    let target = Arc::new(Target::default());
    let session = session_with(
        &store,
        vec![tool("double", ToolEffect::Mutating, &target)?],
        Arc::new(AlwaysAllowPolicy),
        CellSessionOptions {
            max_cells: usize::MAX,
            ..CellSessionOptions::default()
        },
    )?;
    store.slow_index.store(true, Ordering::Release);
    let mut cells = std::thread::scope(|scope| {
        let threads = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    session
                        .open(Language::JavaScript)
                        .map(|driving| driving.cell().to_owned())
                })
            })
            .collect::<Vec<_>>();
        threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect::<Result<Vec<_>, _>>()
    })?;
    cells.sort();
    cells.dedup();
    assert_eq!(cells.len(), 8);
    assert_eq!(store.open_cells()?.len(), 8);
    Ok(())
}

#[test]
fn nested_call_ids_are_stable_and_distinct() -> TestResult {
    let origin = CallId::from_str(OUTER_CALL)?;
    let other = CallId::from_str("00000000-0000-0000-0000-000000000405")?;
    let id = nested_call_id(origin, "1", 1)?;
    assert_eq!(id, nested_call_id(origin, "1", 1)?);
    for different in [
        nested_call_id(origin, "1", 2)?,
        nested_call_id(origin, "2", 1)?,
        nested_call_id(other, "1", 1)?,
        // The separator keeps ("1", 12) apart from ("11", 2).
        nested_call_id(origin, "11", 2)?,
    ] {
        assert_ne!(id, different);
    }
    assert_eq!(id.as_uuid().get_version_num(), 8);
    Ok(())
}

/// Runs `double` as a registered executor would, recording the call id of
/// each invocation and context it gets and the claim evidence it sends
/// under.
#[derive(Default)]
struct Registered(Mutex<Vec<(CallId, CallId, Option<Digest>)>>);

impl ToolExecutor for Registered {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            self.0
                .lock()
                .map_err(|_| ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, "poisoned"))?
                .push((
                    invocation.call_id(),
                    context.call_id(),
                    plakous_tools::operation_context(&context).claim_evidence(),
                ));
            let n = invocation.arguments().value()["n"].as_i64().unwrap_or(0);
            plakous_tools::ToolOutcome::success_text(json!({ "doubled": n * 2 }).to_string())
        })
    }
}

#[tokio::test]
async fn a_registered_tool_runs_each_nested_call_under_its_own_id_and_the_claim() -> TestResult {
    let store = Arc::new(Rows::default());
    let executor = Arc::new(Registered::default());
    let definition = tool("double", ToolEffect::Mutating, &Arc::new(Target::default()))?
        .definition
        .clone();
    let registration = ToolRegistration::new(
        RegisteredToolId::new("test.double.v1")?,
        ToolExecutorId::new("test.double.executor.v1")?,
        ToolExecutorBindingIdentity::new(1, &[b"double"])?,
        definition,
        Arc::clone(&executor) as Arc<dyn ToolExecutor>,
    );
    let session = session_with(
        &store,
        vec![NestedTool::from_registration(&registration)?],
        Arc::new(AlwaysAllowPolicy),
        CellSessionOptions::default(),
    )?;
    let outer = outer_call(ORIGIN)?;
    let observed = session
        .exec(
            Language::JavaScript,
            "const a = await tools.double({n: 3}); const b = await tools.double({n: a.doubled}); \
             text(`b=${b.doubled}`);",
            None,
            &outer.context,
        )
        .await?;
    assert!(matches!(observed.state, CellState::Done(_)), "{observed:?}");
    assert_eq!(texts(&observed.output), ["b=12"]);
    let origin = CallId::from_str(OUTER_CALL)?;
    let expected = [
        nested_call_id(origin, &observed.cell, 1)?,
        nested_call_id(origin, &observed.cell, 2)?,
    ];
    let seen = executor.0.lock().map_err(|_| "poisoned")?.clone();
    assert_eq!(
        seen,
        expected.map(|id| (id, id, Some(outer.claim))).to_vec(),
        "each call runs once under its derived id, with the driving call's claim"
    );
    Ok(())
}

/// Serves every runner call from a host environment, except a workspace
/// mutation, which it answers as a call that already ran and whose answer
/// was taken: what a restored cell gets for a large settled answer.
#[cfg(feature = "coding-tools")]
struct SpentMutations {
    runner: ExecutionEnvironment,
}

#[cfg(feature = "coding-tools")]
impl plakous_tools::internal::runner::RunnerLink for SpentMutations {
    fn call(
        &self,
        call: plakous_tools::internal::runner::RunnerCall,
    ) -> plakous_tools::internal::runner::RunnerCallFuture {
        use plakous_tools::internal::runner::{
            RunnerFailure, RunnerVerb, ServeFailure, serve, serve_probe,
        };
        let served = match call.verb() {
            RunnerVerb::MutateWorkspace => {
                return Box::pin(std::future::ready(Err(RunnerFailure::Spent)));
            }
            RunnerVerb::ProbeWorkspace => serve_probe(call.payload().clone(), &|_| true),
            verb => serve(
                &self.runner,
                verb.as_str(),
                call.payload().clone(),
                plakous_tools::OperationContext::new(call.cancellation().clone()),
            ),
        };
        Box::pin(async move {
            served.await.map_err(|failure| match failure {
                ServeFailure::Unsupported => RunnerFailure::Unsupported,
                ServeFailure::Backend { error, .. } => RunnerFailure::Backend(error),
            })
        })
    }
}

/// A nested edit whose runner call already ran and whose answer was not
/// kept tells the cell so, in words, and nothing runs again.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_spent_nested_runner_call_tells_the_cell_it_ran_and_was_not_kept() -> TestResult {
    use plakous_tools::ToolPack as _;
    use plakous_tools::internal::runner::{RunnerBackend, runner_descriptor, runner_environment};
    let workspace = tempfile::tempdir()?;
    let scope = ExecutionEnvironmentScope::Run(RunId::from_str(RUN)?);
    let runner = ExecutionEnvironment::host(
        scope,
        workspace.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
    )?;
    let descriptor = runner_descriptor(&runner, plakous_tools::RunnerId::new("spent")?)?;
    let backend = RunnerBackend::new(descriptor, Arc::new(SpentMutations { runner }))?;
    let environment = Arc::new(runner_environment(
        scope,
        workspace.path(),
        ".",
        ExecutionEnvironmentConfig::default(),
        Arc::new(backend),
    )?);
    let patch = crate::packs::files::FilesToolPack::default()
        .registrations()?
        .into_iter()
        .find(|registration| registration.name().as_str() == "apply_patch")
        .ok_or("no apply_patch")?;
    let store = Arc::new(Rows::default());
    let session = session_with(
        &store,
        vec![NestedTool::from_registration(&patch)?.replay_safe()],
        Arc::new(AlwaysAllowPolicy),
        CellSessionOptions::default(),
    )?;
    let outer = outer_call_in(ORIGIN, environment, workspace)?;
    let observed = session
        .exec(
            Language::JavaScript,
            "try { await tools.apply_patch({ file_path: \"a.txt\", old_string: \"\", \
             new_string: \"hi\" }); text(\"applied\"); } \
             catch (error) { text(`refused ${error?.message ?? error}`); }",
            None,
            &outer.context,
        )
        .await?;
    let output = texts(&observed.output).join("\n");
    assert!(
        output.contains("refused")
            && output
                .contains("this call already ran and was not run again; its output was not kept"),
        "{output}"
    );
    Ok(())
}

/// A Pi-vocabulary composition's cells over `store`: every coding tool the
/// Pi menu presents, lowered through the surface's projection to the
/// canonical tool that runs it, and the `exec`/`wait` registrations of `ptc`
/// with the catalog the model would see.
#[cfg(feature = "coding-tools")]
fn pi_cells(
    store: &Arc<Rows>,
    ptc: super::super::Ptc,
    custom: bool,
) -> TestResult<(
    FrozenToolRegistry,
    Vec<super::super::presentation::CatalogTool>,
)> {
    pi_cells_under(store, ptc, custom, Arc::new(AlwaysAllowPolicy))
}

/// [`pi_cells`] whose nested calls `policy` admits.
#[cfg(feature = "coding-tools")]
fn pi_cells_under(
    store: &Arc<Rows>,
    ptc: super::super::Ptc,
    custom: bool,
    policy: Arc<dyn ToolPolicy>,
) -> TestResult<(
    FrozenToolRegistry,
    Vec<super::super::presentation::CatalogTool>,
)> {
    cells_in(
        store,
        ptc,
        custom,
        policy,
        plakous_tools::CodingPresentation::Pi,
        Vec::new(),
    )
}

/// The cells of `ptc` over the standard coding tools in `vocabulary`, and
/// the tools of `extra`.
#[cfg(feature = "coding-tools")]
fn cells_in(
    store: &Arc<Rows>,
    ptc: super::super::Ptc,
    custom: bool,
    policy: Arc<dyn ToolPolicy>,
    vocabulary: plakous_tools::CodingPresentation,
    extra: Vec<Arc<dyn plakous_tools::ToolPack>>,
) -> TestResult<(
    FrozenToolRegistry,
    Vec<super::super::presentation::CatalogTool>,
)> {
    use plakous_model::{EffectiveProviderConfigurationId, IntegrationClass};
    use plakous_tools::ProviderModelProjectionIdentityV2;
    let mut nested = ToolRegistryBuilder::default();
    let mut packs = crate::coding::standard_coding_packs_in_memory()?;
    packs.extend(extra.iter().cloned());
    plakous_tools::register_packs(&packs, &mut nested)?;
    let nested = nested.freeze();
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"ptc-test"],
        )?)?)?;
    let target = ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "openai.chat",
        "openrouter",
        "pi.test",
        "chat-family",
        "vendor/model",
        "vendor/model",
        effective,
        plakous_tools::PROCESS_TOOL_PROJECTION_REVISION,
    )?;
    let mut menus = crate::coding::standard_coding_menus(plakous_tools::JobConfig::default());
    menus.extend(extra);
    let surface = plakous_tools::compile_over(&menus, vocabulary, nested.clone(), target)?;
    let tools = surface
        .exposed_names()
        .iter()
        .map(|name| {
            NestedTool::projected(surface.projection(), name, &nested).map(NestedTool::replay_safe)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let catalog = tools.iter().map(NestedTool::catalog).collect::<Vec<_>>();
    let mut session = session_with(store, tools, policy, CellSessionOptions::default())?;
    if let Some(bootstrap) = ptc.bootstrap(&catalog)? {
        session = session.with_python_bootstrap(bootstrap);
    }
    let cells = super::super::PtcCells::default();
    cells.bind(Arc::new(session))?;
    let mut outer = ToolRegistryBuilder::default();
    for registration in super::super::ptc_registrations(ptc, custom, &cells, "test.ptc", b"pi")? {
        outer.register(registration)?;
    }
    Ok((outer.freeze(), catalog))
}

/// Calls `name` of `registry` with `input` under `outer`, as the agent
/// dispatches a direct call; returns the outcome's text and kind.
#[cfg(feature = "coding-tools")]
async fn call_outer(
    registry: &FrozenToolRegistry,
    name: &str,
    input: Value,
    outer: &Outer,
) -> TestResult<(String, plakous_tools::ToolOutcomeKind)> {
    let outcome = call_raw(registry, name, &input.to_string(), outer).await?;
    Ok((outcome.joined_text(), outcome.kind()))
}

/// Calls `name` of `registry` with the raw input `raw` under `outer`, as
/// the agent dispatches a direct call; returns its outcome.
#[cfg(feature = "coding-tools")]
async fn call_raw(
    registry: &FrozenToolRegistry,
    name: &str,
    raw: &str,
    outer: &Outer,
) -> TestResult<plakous_tools::ToolOutcome> {
    let invocation = registry.prepare(ToolInvocationRequest::new(
        outer.context.run_id(),
        outer.context.turn_id(),
        outer.context.attempt_id(),
        outer.context.call_id(),
        ToolName::new(name)?,
        ToolCorrelation::default(),
        Arc::<str>::from(raw),
    ))?;
    let executor = plakous_tools::internal::executor(registry, &invocation)?;
    Ok(executor.execute(invocation, outer.context.clone()).await?)
}

/// The cell id a running result names, after `prefix`.
#[cfg(feature = "coding-tools")]
fn running_cell(text: &str, prefix: &str) -> TestResult<String> {
    Ok(text
        .lines()
        .next()
        .and_then(|line| line.strip_prefix(prefix))
        .ok_or_else(|| format!("not running: {text}"))?
        .to_owned())
}

/// A Pi line's `exec_js` reads a file and runs a command through the Pi
/// names the prompt lists, yields, loses its session, and `wait_js` on a
/// fresh session finishes the cell from the store; the results follow the
/// product JavaScript grammar.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_js_nests_the_pi_vocabulary_and_wait_js_resumes_after_a_reset() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, catalog) = pi_cells(&store, super::super::Ptc::JavaScript, false)?;
    let names = catalog
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(
        names.contains(&"read") && names.contains(&"bash"),
        "{names:?}"
    );
    let outer = outer_call(ORIGIN)?;
    std::fs::write(outer.workspace.path().join("a.txt"), "hello from a\n")?;
    let (text, _) = call_outer(
        &registry,
        "exec_js",
        json!({
            "source": "const page = await tools.read({path: \"a.txt\"}); text(page); \
                       const ran = await tools.bash({command: \"echo ran\"}); text(ran);",
            "yield_time_ms": 0
        }),
        &outer,
    )
    .await?;
    let cell = running_cell(&text, "Script running with cell ID ")?;
    assert!(
        text.contains("\nWall time 0.0 seconds\nOutput:\n"),
        "{text}"
    );
    // The activation ends: a fresh session over the same store resumes it.
    let (registry, _) = pi_cells(&store, super::super::Ptc::JavaScript, false)?;
    let waiter = outer_call_in(
        LATER,
        Arc::clone(outer.context.environment()),
        tempfile::tempdir()?,
    )?;
    let mut seen = String::new();
    for _ in 0..50 {
        let (text, kind) = call_outer(
            &registry,
            "wait_js",
            json!({"cell_id": cell, "yield_time_ms": 10_000}),
            &waiter,
        )
        .await?;
        seen.push_str(&text);
        if text.starts_with("Script completed") {
            assert_eq!(kind, plakous_tools::ToolOutcomeKind::Success);
            break;
        }
        assert!(text.starts_with("Script running with cell ID "), "{text}");
    }
    assert!(
        seen.contains("hello from a") && seen.contains("ran"),
        "{seen}"
    );
    let (missing, kind) = call_outer(
        &registry,
        "wait_js",
        json!({"cell_id": cell, "yield_time_ms": 0}),
        &waiter,
    )
    .await?;
    assert_eq!(kind, plakous_tools::ToolOutcomeKind::Failure, "{missing}");
    Ok(())
}

/// Fences by definition name, as a line's occupancy fence does: reads and
/// the process tools run, every other mutating tool is denied.
#[cfg(feature = "coding-tools")]
struct ProcessFence;

#[cfg(feature = "coding-tools")]
impl ToolPolicy for ProcessFence {
    fn revision(&self) -> ToolPolicyRevision {
        ToolPolicyRevision::new("test.process-fence", 1).expect("a portable literal")
    }

    fn evaluate(
        &self,
        request: plakous_tools::ToolPolicyRequest,
    ) -> plakous_tools::ToolPolicyFuture {
        let definition = request.definition();
        let allowed = definition.effect() == ToolEffect::ReadOnly
            || definition.name().as_str().starts_with("process_session_");
        Box::pin(async move {
            Ok(if allowed {
                ToolPolicyDecision::Allowed
            } else {
                ToolPolicyDecision::Denied(plakous_tools::ToolPolicyDenial::new(
                    "the process fence denies it",
                ))
            })
        })
    }
}

/// A cell's call of a presented name is admitted as a direct call of that
/// name is, under the canonical definition it lowers to: Pi's `bash` runs
/// as the process tool a name fence allows, and Pi's `write` is denied as
/// the file write it is.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_projected_call_is_admitted_under_its_canonical_definition() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells_under(
        &store,
        super::super::Ptc::JavaScript,
        false,
        Arc::new(ProcessFence),
    )?;
    let outer = outer_call(ORIGIN)?;
    let (text, _) = call_outer(
        &registry,
        "exec_js",
        json!({
            "source": "try { text(await tools.bash({command: \"echo fenced-shell\"})); } \
                       catch (error) { text(`bash refused: ${error?.message ?? error}`); } \
                       try { await tools.write({path: \"b.txt\", content: \"x\"}); text(\"wrote\"); } \
                       catch (error) { text(`write refused: ${error?.message ?? error}`); }",
            "yield_time_ms": 10_000
        }),
        &outer,
    )
    .await?;
    assert!(
        text.contains("fenced-shell") && !text.contains("bash refused"),
        "{text}"
    );
    assert!(
        text.contains("write refused: write was denied: the process fence denies it")
            && !text.contains("wrote"),
        "{text}"
    );
    assert!(!outer.workspace.path().join("b.txt").exists());
    Ok(())
}

/// A failing script reports `Script failed` with its error after the
/// output, and the result is a failure.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_js_reports_a_failed_script_with_its_error() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, super::super::Ptc::JavaScript, false)?;
    let outer = outer_call(ORIGIN)?;
    let (text, kind) = call_outer(
        &registry,
        "exec_js",
        json!({"source": "text(\"before\"); throw new Error(\"boom\");"}),
        &outer,
    )
    .await?;
    assert_eq!(kind, plakous_tools::ToolOutcomeKind::Failure, "{text}");
    assert!(
        text.starts_with("Script failed\nWall time 0.0 seconds\nOutput:\nbefore")
            && text.contains("Script error:\n")
            && text.contains("boom"),
        "{text}"
    );
    Ok(())
}

/// The largest image the tool-result normalizer emits, its 786,048 bytes
/// (`plakous_image::MAX_TOOL_IMAGE_BYTES`) in base64: the data URL, and a
/// cell expression that builds it.
#[cfg(feature = "coding-tools")]
fn largest_image() -> (String, String) {
    let chars = 786_048 / 3 * 4;
    (
        format!("data:image/jpeg;base64,{}", "A".repeat(chars)),
        format!("'data:image/jpeg;base64,' + 'A'.repeat({chars})"),
    )
}

/// A cell can show the model the largest normalized image beside more text
/// than the result has room for: the image is kept whole, the text is cut,
/// and the agent runtime accepts the result.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_js_shows_the_largest_normalized_image_beside_long_text() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, super::super::Ptc::JavaScript, false)?;
    let outer = outer_call(ORIGIN)?;
    let (url, expression) = largest_image();
    let source = format!("text('x'.repeat(100000)); image({expression}); text('after');");
    let outcome = call_raw(
        &registry,
        "exec_js",
        &json!({"source": source}).to_string(),
        &outer,
    )
    .await?;
    let text = outcome.joined_text();
    assert_eq!(
        outcome.kind(),
        plakous_tools::ToolOutcomeKind::Success,
        "{}",
        &text[..text.len().min(300)]
    );
    assert!(
        text.starts_with("Script completed\n"),
        "{}",
        &text[..text.len().min(300)]
    );
    let images = outcome
        .parts()
        .iter()
        .filter_map(|part| match part {
            plakous_model::ToolResultPart::Image(image) => image.source().as_data_url(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images, [url.as_str()]);
    plakous_tools::internal::enforce_outcome_limits(
        outcome,
        plakous_tools::ToolOutcomeLimits::default(),
    )?;
    Ok(())
}

/// Images past the cell's image bound fail the cell with a message naming
/// it; the text bound is not what refuses them.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_js_refuses_images_past_the_image_bound() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, super::super::Ptc::JavaScript, false)?;
    let outer = outer_call(ORIGIN)?;
    let (_, expression) = largest_image();
    let source = format!("const url = {expression}; image(url); image(url);");
    let outcome = call_raw(
        &registry,
        "exec_js",
        &json!({"source": source}).to_string(),
        &outer,
    )
    .await?;
    let text = outcome.joined_text();
    assert_eq!(
        outcome.kind(),
        plakous_tools::ToolOutcomeKind::Failure,
        "{text}"
    );
    assert!(
        text.contains("Script error:\nresource limit: cell images exceed the 1 MiB tool result"),
        "{text}"
    );
    plakous_tools::internal::enforce_outcome_limits(
        outcome,
        plakous_tools::ToolOutcomeLimits::default(),
    )?;
    Ok(())
}

/// A Python cell's `image(...)` is an image part of its result in output
/// order, as a JavaScript cell's is; beside more text than the result has
/// room for, the largest normalized image is kept whole and the text cut.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_py_shows_images_as_result_parts_in_output_order() -> TestResult {
    use plakous_model::ToolResultPart;
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, super::super::Ptc::Python, false)?;
    let outer = outer_call(ORIGIN)?;
    let dot = "data:image/jpeg;base64,AAAA";
    let outcome = call_raw(
        &registry,
        "exec_py",
        &json!({"code": format!("print('before')\nimage('{dot}', 'low')\nprint('after')")})
            .to_string(),
        &outer,
    )
    .await?;
    assert_eq!(outcome.kind(), plakous_tools::ToolOutcomeKind::Success);
    let shape = outcome
        .parts()
        .iter()
        .map(|part| match part {
            ToolResultPart::Text(text) => text.text().to_owned(),
            ToolResultPart::Image(image) => format!(
                "{} {:?}",
                image.source().as_data_url().unwrap_or_default(),
                image.detail()
            ),
            other => format!("{other:?}"),
        })
        .collect::<Vec<_>>();
    assert_eq!(
        shape,
        [
            "Python cell completed\nbefore\n".to_owned(),
            format!("{dot} Some(Low)"),
            "after\n".to_owned(),
        ]
    );

    let (url, _) = largest_image();
    let chars = url.len() - "data:image/jpeg;base64,".len();
    let code = format!(
        "print('x' * 100000)\nimage('data:image/jpeg;base64,' + 'A' * {chars})\nprint('after')"
    );
    let outcome = call_raw(
        &registry,
        "exec_py",
        &json!({ "code": code }).to_string(),
        &outer,
    )
    .await?;
    let text = outcome.joined_text();
    assert_eq!(
        outcome.kind(),
        plakous_tools::ToolOutcomeKind::Success,
        "{}",
        &text[..text.len().min(300)]
    );
    assert!(
        text.starts_with("Python cell completed\nxxx"),
        "{}",
        &text[..300]
    );
    assert!(
        text.contains("[output truncated at "),
        "{}",
        &text[text.len() - 300..]
    );
    let images = outcome
        .parts()
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Image(image) => image.source().as_data_url(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images, [url.as_str()]);
    plakous_tools::internal::enforce_outcome_limits(
        outcome,
        plakous_tools::ToolOutcomeLimits::default(),
    )?;
    Ok(())
}

/// `exec_py` calls the Pi tools with keywords through the presentation's
/// bootstrap, yields, and `wait_py` on a fresh session finishes it; a
/// later cell sees the globals the first one left.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exec_py_nests_the_pi_vocabulary_and_wait_py_resumes_after_a_reset() -> TestResult {
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, super::super::Ptc::Python, false)?;
    let outer = outer_call(ORIGIN)?;
    std::fs::write(outer.workspace.path().join("a.txt"), "hello from a\n")?;
    let (text, _) = call_outer(
        &registry,
        "exec_py",
        json!({
            "code": "page = await read(path=\"a.txt\")\nprint(page)\n\
                     ran = await bash({\"command\": \"echo ran\"})\nprint(ran)\nkept = 41",
            "yield_time_ms": 0
        }),
        &outer,
    )
    .await?;
    let cell = running_cell(&text, "Python cell running with cell ID ")?;
    let (registry, _) = pi_cells(&store, super::super::Ptc::Python, false)?;
    let waiter = outer_call_in(
        LATER,
        Arc::clone(outer.context.environment()),
        tempfile::tempdir()?,
    )?;
    let mut seen = String::new();
    for _ in 0..50 {
        let (text, _) = call_outer(
            &registry,
            "wait_py",
            json!({"cell_id": cell, "yield_time_ms": 10_000}),
            &waiter,
        )
        .await?;
        seen.push_str(&text);
        if text.starts_with("Python cell completed\n") {
            break;
        }
        assert!(
            text.starts_with("Python cell running with cell ID "),
            "{text}"
        );
    }
    assert!(
        seen.contains("hello from a") && seen.contains("ran"),
        "{seen}"
    );
    let (text, kind) =
        call_outer(&registry, "exec_py", json!({"code": "kept + 1"}), &waiter).await?;
    assert_eq!(kind, plakous_tools::ToolOutcomeKind::Success, "{text}");
    assert_eq!(text, "Python cell completed\n42\n");
    let (text, kind) = call_outer(
        &registry,
        "exec_py",
        json!({"code": "try:\n    await read(path=\"missing.txt\")\nexcept ToolError as error:\n    print('refused', type(error).__name__)"}),
        &waiter,
    )
    .await?;
    assert_eq!(kind, plakous_tools::ToolOutcomeKind::Success, "{text}");
    assert!(text.contains("refused ToolError"), "{text}");
    Ok(())
}

/// The pack presents `exec_js` with the full catalog description, past a
/// tool definition's own bound, and on the Codex vocabulary presents
/// `exec_py` as raw source under its grammar; a raw-source call runs.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_ptc_pack_presents_the_full_catalog_text() -> TestResult {
    use super::super::{Ptc, presentation};
    use plakous_model::{EffectiveProviderConfigurationId, IntegrationClass};
    use plakous_tools::{CodingPresentation, ProviderModelProjectionIdentityV2};
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"ptc-pack-test"],
        )?)?)?;
    let target = ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "openai.responses",
        "codex",
        "codex.test",
        "responses-family",
        "gpt-test",
        "gpt-test",
        effective,
        plakous_tools::PROCESS_TOOL_PROJECTION_REVISION,
    )?;
    for (ptc, presentation_kind) in [
        (Ptc::JavaScript, CodingPresentation::Pi),
        (Ptc::Python, CodingPresentation::Pi),
        (Ptc::Python, CodingPresentation::Codex),
    ] {
        let store = Arc::new(Rows::default());
        let (_, catalog) = pi_cells(&store, ptc, false)?;
        let cells = super::super::PtcCells::default();
        let custom = super::super::ptc_custom(ptc, presentation_kind);
        let mut builder = ToolRegistryBuilder::default();
        for registration in super::super::ptc_registrations(ptc, custom, &cells, "test.ptc", b"pi")?
        {
            builder.register(registration)?;
        }
        let surface = plakous_tools::compile_over(
            &[super::super::ptc_pack(ptc, custom, catalog.clone())],
            presentation_kind,
            builder.freeze(),
            target.clone(),
        )?;
        let view = surface.projection().compile_request_view_v2()?;
        let exec = view
            .definitions()
            .iter()
            .find(|definition| definition.exposed_name().as_str().starts_with("exec_"))
            .ok_or("no exec")?;
        let expected = match (ptc, custom) {
            (Ptc::JavaScript, _) => presentation::javascript_exec_description(&catalog),
            (Ptc::Python, false) => presentation::python_exec_description(&catalog),
            (Ptc::Python, true) => presentation::python_custom_exec_description(&catalog),
            (Ptc::Codex, _) => unreachable!("not among the compositions above"),
        };
        assert_eq!(exec.description(), expected);
        assert!(expected.len() > 4_096, "{}", expected.len());
        assert_eq!(exec.presentation().custom_format().is_some(), custom);
    }
    let store = Arc::new(Rows::default());
    let (registry, _) = pi_cells(&store, Ptc::Python, true)?;
    let outer = outer_call(ORIGIN)?;
    let invocation = registry.prepare(ToolInvocationRequest::new(
        outer.context.run_id(),
        outer.context.turn_id(),
        outer.context.attempt_id(),
        outer.context.call_id(),
        ToolName::new("exec_py")?,
        ToolCorrelation::default(),
        Arc::<str>::from("print(\"raw\", 6 * 7)"),
    ))?;
    let outcome = plakous_tools::internal::executor(&registry, &invocation)?
        .execute(invocation, outer.context.clone())
        .await?;
    assert_eq!(outcome.joined_text(), "Python cell completed\nraw 42\n");
    Ok(())
}

/// A native Codex line's `exec` and `wait`: the projection carries the
/// restored Codex `exec` text with its Lark grammar and the Codex `wait`
/// text and schema; `exec` takes raw source under its pragma, nests the
/// Codex coding names, yields, and `wait` on a fresh session over the same
/// store finishes the cell.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_exec_presents_the_restored_text_and_wait_resumes_after_a_reset() -> TestResult {
    use super::super::{Ptc, presentation};
    use plakous_model::{
        EffectiveProviderConfigurationId, IntegrationClass, PortableToolSchemaV2,
        ProjectedCustomToolFormatV2,
    };
    use plakous_tools::{CodingPresentation, ProviderModelProjectionIdentityV2};
    let store = Arc::new(Rows::default());
    let cells_of = |store: &Arc<Rows>| {
        cells_in(
            store,
            Ptc::Codex,
            false,
            Arc::new(AlwaysAllowPolicy),
            CodingPresentation::Codex,
            Vec::new(),
        )
    };
    let (registry, catalog) = cells_of(&store)?;
    let names = catalog
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert!(names.contains(&"exec_command"), "{names:?}");
    let effective: EffectiveProviderConfigurationId =
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"codex-test"],
        )?)?)?;
    let target = ProviderModelProjectionIdentityV2::new(
        IntegrationClass::Standard,
        "openai.responses",
        "codex",
        "codex.test",
        "responses-family",
        "gpt-test",
        "gpt-test",
        effective,
        plakous_tools::PROCESS_TOOL_PROJECTION_REVISION,
    )?;
    let surface = plakous_tools::compile_over(
        &[super::super::ptc_pack(Ptc::Codex, false, catalog.clone())],
        CodingPresentation::Codex,
        registry.clone(),
        target,
    )?;
    let view = surface.projection().compile_request_view_v2()?;
    let exposed = view
        .definitions()
        .iter()
        .map(|definition| definition.exposed_name().as_str())
        .collect::<Vec<_>>();
    assert_eq!(exposed, ["exec", "wait"]);
    let exec = &view.definitions()[0];
    assert_eq!(
        exec.description(),
        presentation::codex_exec_description(&catalog, presentation::CodexCatalog::Minimal)
    );
    assert_eq!(
        exec.presentation().custom_format(),
        Some(&ProjectedCustomToolFormatV2::lark(
            presentation::CODEX_EXEC_GRAMMAR
        )?)
    );
    let wait = &view.definitions()[1];
    assert_eq!(wait.description(), presentation::CODEX_WAIT_DESCRIPTION);
    assert_eq!(
        wait.input_schema(),
        Some(&PortableToolSchemaV2::new(
            presentation::codex_wait_schema()
        )?)
    );

    let outer = outer_call(ORIGIN)?;
    std::fs::write(outer.workspace.path().join("a.txt"), "hello from a\n")?;
    let invocation = registry.prepare(ToolInvocationRequest::new(
        outer.context.run_id(),
        outer.context.turn_id(),
        outer.context.attempt_id(),
        outer.context.call_id(),
        ToolName::new("exec")?,
        ToolCorrelation::default(),
        Arc::<str>::from(
            "// @exec: {\"yield_time_ms\": 0}\n\
             const ran = await tools.exec_command({cmd: \"cat a.txt\"}); text(ran.output);",
        ),
    ))?;
    let text = plakous_tools::internal::executor(&registry, &invocation)?
        .execute(invocation, outer.context.clone())
        .await?
        .joined_text();
    let cell = running_cell(&text, "Script running with cell ID ")?;
    let (registry, _) = cells_of(&store)?;
    let waiter = outer_call_in(
        LATER,
        Arc::clone(outer.context.environment()),
        tempfile::tempdir()?,
    )?;
    let mut seen = String::new();
    for _ in 0..50 {
        let (text, _) = call_outer(
            &registry,
            "wait",
            json!({"cell_id": cell, "yield_time_ms": 10_000}),
            &waiter,
        )
        .await?;
        seen.push_str(&text);
        if text.starts_with("Script completed") {
            break;
        }
    }
    assert!(seen.contains("Script completed"), "{seen}");
    assert!(seen.contains("hello from a"), "{seen}");
    Ok(())
}

/// A tiny PNG an image sniff accepts, ending in `marker`.
#[cfg(feature = "coding-tools")]
fn png(marker: &[u8]) -> Vec<u8> {
    let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
    png.extend_from_slice(&[0, 0, 0, 13]);
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&1_u32.to_be_bytes());
    png.extend_from_slice(&1_u32.to_be_bytes());
    png.extend_from_slice(marker);
    png
}

/// Takes every image as it is.
#[cfg(feature = "coding-tools")]
struct AsIs;

#[cfg(feature = "coding-tools")]
impl plakous_tools::ImageNormalizer for AsIs {
    fn normalize(
        &self,
        bytes: &[u8],
    ) -> Result<plakous_tools::PreparedImage, plakous_tools::ImageNormalizationError> {
        Ok(plakous_tools::PreparedImage::new(
            "image/png",
            bytes.to_vec(),
        ))
    }
}

/// The Codex cells over the coding tools and `extra`, nested calls allowed.
#[cfg(feature = "coding-tools")]
fn codex_cells(
    store: &Arc<Rows>,
    extra: Vec<Arc<dyn plakous_tools::ToolPack>>,
) -> TestResult<FrozenToolRegistry> {
    Ok(cells_in(
        store,
        super::super::Ptc::Codex,
        false,
        Arc::new(AlwaysAllowPolicy),
        plakous_tools::CodingPresentation::Codex,
        extra,
    )?
    .0)
}

/// Runs the cell `exec` started to its end, each `wait` on a fresh session
/// over `store`; returns every part `exec` and the waits returned.
#[cfg(feature = "coding-tools")]
async fn exec_to_the_end(
    store: &Arc<Rows>,
    extra: &[Arc<dyn plakous_tools::ToolPack>],
    source: &str,
    outer: &Outer,
    waiter: &Outer,
) -> TestResult<Vec<plakous_model::ToolResultPart>> {
    let started = call_raw(&codex_cells(store, extra.to_vec())?, "exec", source, outer).await?;
    let mut parts = started.parts().to_vec();
    let mut text = started.joined_text();
    for _ in 0..50 {
        if !text.starts_with("Script running") {
            return Ok(parts);
        }
        let cell = running_cell(&text, "Script running with cell ID ")?;
        let observed = call_raw(
            &codex_cells(store, extra.to_vec())?,
            "wait",
            &json!({"cell_id": cell, "yield_time_ms": 10_000}).to_string(),
            waiter,
        )
        .await?;
        parts.extend(observed.parts().iter().cloned());
        text = observed.joined_text();
    }
    Err("the cell did not finish".into())
}

/// The text of `parts`.
#[cfg(feature = "coding-tools")]
fn text_of(parts: &[plakous_model::ToolResultPart]) -> String {
    parts
        .iter()
        .filter_map(|part| match part {
            plakous_model::ToolResultPart::Text(text) => Some(text.text()),
            _ => None,
        })
        .collect()
}

/// A cell shows the model a workspace image: `view_image` gives the cell
/// `{image_url, detail}`, `image(...)` adds it to the cell's output, and
/// the `wait` that finishes the cell on a fresh session returns it as an
/// image part.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cell_shows_the_model_an_image_it_viewed_after_a_reset() -> TestResult {
    use plakous_model::{ImageBlock, ImageDetailHint, MediaSource, ToolResultPart};
    let store = Arc::new(Rows::default());
    let workspace = tempfile::tempdir()?;
    let image = png(b"viewed");
    std::fs::write(workspace.path().join("a.png"), &image)?;
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(RunId::from_str(RUN)?),
        workspace.path(),
        workspace.path(),
        ExecutionEnvironmentConfig::default(),
    )?;
    let environment = Arc::new(plakous_tools::internal::install_visual_read(
        environment,
        "test",
        "test",
        true,
        Some(Arc::new(AsIs)),
    ));
    let outer = outer_call_in(ORIGIN, Arc::clone(&environment), workspace)?;
    let waiter = outer_call_in(LATER, environment, tempfile::tempdir()?)?;
    let parts = exec_to_the_end(
        &store,
        &[],
        "// @exec: {\"yield_time_ms\": 0}\n\
         const seen = await tools.view_image({path: \"a.png\"});\n\
         text(`${typeof seen.image_url} ${seen.detail}`);\n\
         image(seen);",
        &outer,
        &waiter,
    )
    .await?;
    let text = text_of(&parts);
    assert!(
        text.contains("Script completed") && text.contains("string high"),
        "{text}"
    );
    let images = parts
        .iter()
        .filter_map(|part| match part {
            ToolResultPart::Image(image) => Some(image),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images.len(), 1, "{parts:?}");
    let expected = ImageBlock::new("image/png", MediaSource::bytes(image)?)?;
    assert_eq!(
        plakous_tools::internal::inline_image_data_url(images[0]),
        plakous_tools::internal::inline_image_data_url(&expected)
    );
    assert_eq!(images[0].detail(), Some(ImageDetailHint::High));
    Ok(())
}

/// Draws an image beside its text, as `image_gen` does, counting its calls.
#[cfg(feature = "coding-tools")]
struct Drawing {
    definition: ToolDefinition,
    calls: AtomicUsize,
}

#[cfg(feature = "coding-tools")]
const DRAWN: &[u8] = b"drawn-image-bytes";

#[cfg(feature = "coding-tools")]
impl ToolExecutor for Drawing {
    fn execute(self: Arc<Self>, _invocation: ToolInvocation, _context: ToolContext) -> ToolFuture {
        use plakous_model::{ImageBlock, MediaSource, TextBlock, ToolResultPart};
        Box::pin(async move {
            self.calls.fetch_add(1, Ordering::AcqRel);
            let invalid = |error: plakous_model::ContentError| {
                ToolRuntimeError::new(ToolRuntimeErrorKind::Execution, error.to_string())
            };
            plakous_tools::ToolOutcome::success(vec![
                ToolResultPart::Text(TextBlock::new("drew out.png", None).map_err(invalid)?),
                ToolResultPart::Image(
                    ImageBlock::new(
                        "image/png",
                        MediaSource::bytes(png(DRAWN)).map_err(invalid)?,
                    )
                    .map_err(invalid)?,
                ),
            ])
        })
    }
}

#[cfg(feature = "coding-tools")]
struct DrawingPack(Arc<Drawing>);

#[cfg(feature = "coding-tools")]
impl plakous_tools::ToolPack for DrawingPack {
    fn id(&self) -> &'static str {
        "test.draw"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        Ok(vec![
            ToolRegistration::new(
                RegisteredToolId::new("test.draw.v1")?,
                ToolExecutorId::new("test.draw.executor.v1")?,
                ToolExecutorBindingIdentity::new(1, &[b"draw"])?,
                self.0.definition.clone(),
                Arc::clone(&self.0) as Arc<dyn ToolExecutor>,
            )
            .nested_eligible(),
        ])
    }

    fn menu(
        &self,
        _presentation: plakous_tools::CodingPresentation,
    ) -> Result<Vec<plakous_tools::MenuEntry>, ToolRuntimeError> {
        plakous_tools::PassthroughPack::appended_menu(&[self.0.definition.name().clone()])
    }

    fn pins(&self) -> &'static [plakous_tools::PromptPin] {
        &[]
    }
}

/// A tool that returns text and an image, as `image_gen` does, gives a cell
/// its text: no image bytes reach the cell's rows, and a reset after the
/// call does not run it again.
#[cfg(feature = "coding-tools")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cell_gets_the_text_of_a_tool_that_also_returns_an_image() -> TestResult {
    let store = Arc::new(Rows::default());
    let drawing = Arc::new(Drawing {
        definition: tool("draw", ToolEffect::Mutating, &Arc::new(Target::default()))?
            .definition
            .clone(),
        calls: AtomicUsize::new(0),
    });
    let extra = [Arc::new(DrawingPack(Arc::clone(&drawing))) as Arc<dyn plakous_tools::ToolPack>];
    let outer = outer_call(ORIGIN)?;
    let waiter = outer_call_in(
        LATER,
        Arc::clone(outer.context.environment()),
        tempfile::tempdir()?,
    )?;
    let parts = exec_to_the_end(
        &store,
        &extra,
        "// @exec: {\"yield_time_ms\": 0}\n\
         const drawn = await tools.draw({n: 1});\n\
         await tools.exec_command({cmd: \"true\"});\n\
         text(`${typeof drawn}: ${drawn}`);",
        &outer,
        &waiter,
    )
    .await?;
    let text = text_of(&parts);
    assert!(
        text.contains("Script completed") && text.contains("string: drew out.png"),
        "{text}"
    );
    assert!(store.ever_held(b"drew out.png"), "the answer was stored");
    // A row would hold the image as its data URL, so look for that payload
    // too.
    let drawn = plakous_model::ImageBlock::new(
        "image/png",
        plakous_model::MediaSource::bytes(png(DRAWN))?,
    )?;
    let url = plakous_tools::internal::inline_image_data_url(&drawn)
        .ok_or("the drawn image has no data URL")?;
    let payload = url.rsplit(',').next().unwrap_or_default();
    assert!(!payload.is_empty(), "{url}");
    assert!(
        !store.ever_held(DRAWN) && !store.ever_held(payload.as_bytes()),
        "no image bytes were stored"
    );
    assert_eq!(drawing.calls.load(Ordering::Acquire), 1);
    Ok(())
}
