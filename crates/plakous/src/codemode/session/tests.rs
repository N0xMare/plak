//! A cell session dropped and rebuilt over one store between every step, as
//! a Durable Object reset leaves it.

use std::collections::HashMap;
use std::future::Future;
use std::pin::pin;
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use plakous_model::{
    AttemptId, CallId, CancellationToken, Clock, Digest, DigestDomain, FixedClock, RunId,
    Timestamp, TurnId,
};
use plakous_tools::{
    EffectAuthorizationGrantSource, ExecutionEnvironment, ExecutionEnvironmentConfig,
    ExecutionEnvironmentScope, ProgressSink, ToolContext, ToolInvocationRequest,
    ToolPolicyRevision,
};
use serde_json::{Value, json};

use super::super::{
    CellStore, CellValue, Completion, MemoryCellStore, NestedCall, NestedCallFuture,
    NestedCallSite, NestedTool, OutputItem,
};
use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const OUTER_CALL: &str = "00000000-0000-0000-0000-000000000404";
const TURN: &str = "00000000-0000-0000-0000-000000000402";

/// What one nested call saw of its context.
#[derive(Clone)]
struct Seen {
    site: NestedCallSite,
    call: CallId,
    turn: TurnId,
    claim: Option<Digest>,
    deadline: Option<Timestamp>,
    cancellation: CancellationToken,
}

/// Doubles `n`, journaled by call id the way the line's runner journal keys
/// a call: a call id it already answered gets the recorded answer and runs
/// nothing. With `hang`, a call runs and records its answer and then never
/// returns, as when the activation dies before the answer arrives.
#[derive(Default)]
struct Journal {
    sent: Mutex<Vec<Seen>>,
    answers: Mutex<HashMap<CallId, Value>>,
    executions: Mutex<Vec<CallId>>,
    hang: AtomicBool,
}

impl Journal {
    fn sent(&self) -> Vec<Seen> {
        self.sent
            .lock()
            .map_or_else(|_| Vec::new(), |sent| sent.clone())
    }

    fn executions(&self) -> Vec<CallId> {
        self.executions
            .lock()
            .map_or_else(|_| Vec::new(), |executions| executions.clone())
    }
}

impl NestedCall for Journal {
    fn call<'a>(
        &'a self,
        input: Value,
        site: NestedCallSite,
        context: &'a ToolContext,
    ) -> NestedCallFuture<'a> {
        Box::pin(async move {
            let call = context.call_id();
            if let Ok(mut sent) = self.sent.lock() {
                sent.push(Seen {
                    site,
                    call,
                    turn: context.turn_id(),
                    claim: context.claim_evidence(),
                    deadline: context.deadline(),
                    cancellation: context.cancellation().clone(),
                });
            }
            let recorded = self
                .answers
                .lock()
                .ok()
                .and_then(|answers| answers.get(&call).cloned());
            let answer = if let Some(answer) = recorded {
                answer
            } else {
                let n = input["n"].as_i64().ok_or("n is not an integer")?;
                let answer = json!({ "doubled": n * 2 });
                if let Ok(mut executions) = self.executions.lock() {
                    executions.push(call);
                }
                if let Ok(mut answers) = self.answers.lock() {
                    answers.insert(call, answer.clone());
                }
                answer
            };
            if self.hang.load(Ordering::Acquire) {
                std::future::pending::<()>().await;
            }
            Ok(CellValue::from(answer))
        })
    }
}

fn clock() -> TestResult<Arc<dyn Clock>> {
    Ok(Arc::new(FixedClock::new(Timestamp::new(71, 0)?)))
}

fn session(store: &Arc<MemoryCellStore>, journal: &Arc<Journal>) -> TestResult<CellSession> {
    Ok(CellSession::new(
        Arc::clone(store) as Arc<dyn CellStore>,
        clock()?,
        vec![NestedTool::new(
            "double",
            "Doubles n.",
            json!({"type": "object", "properties": {"n": {"type": "integer"}}}),
            Arc::clone(journal) as Arc<dyn NestedCall>,
        )],
        CellSessionOptions::default(),
    ))
}

/// The outer tool call's context, with claim evidence and a deadline.
struct Outer {
    context: ToolContext,
    claim: Digest,
    deadline: Timestamp,
    _workspace: tempfile::TempDir,
}

fn outer_call(call: &str) -> TestResult<Outer> {
    let workspace = tempfile::tempdir()?;
    let run = RunId::from_str("00000000-0000-0000-0000-000000000401")?;
    let turn = TurnId::from_str(TURN)?;
    let attempt = AttemptId::from_str("00000000-0000-0000-0000-000000000403")?;
    let call = CallId::from_str(call)?;
    let environment = Arc::new(ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(run),
        workspace.path(),
        workspace.path(),
        ExecutionEnvironmentConfig::default(),
    )?);
    let mut builder = plakous_tools::ToolRegistryBuilder::default();
    for registration in super::super::code_mode_registrations(
        &(Arc::new(MemoryCellStore::default()) as Arc<dyn CellStore>),
        &clock()?,
        Vec::new(),
        &super::super::CodeModeToolOptions::default(),
    )? {
        builder.register(registration)?;
    }
    let registry = builder.freeze();
    let invocation = registry.prepare(ToolInvocationRequest::new(
        run,
        turn,
        attempt,
        call,
        plakous_model::ToolName::new("code_js")?,
        plakous_model::ToolCorrelation::default(),
        Arc::<str>::from(r#"{"code":"text(1)"}"#),
    ))?;
    let intent = Digest::sha256(DigestDomain::Snapshot, 1, &[b"session-intent"])?;
    let claim = Digest::sha256(DigestDomain::Snapshot, 1, &[b"session-claim"])?;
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
    let deadline = Timestamp::new(9_000, 0)?;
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
        _workspace: workspace,
    })
}

fn texts(output: &[OutputItem]) -> Vec<String> {
    output
        .iter()
        .filter_map(|item| match item {
            OutputItem::Text { text } => Some(text.trim_end().to_owned()),
            _ => None,
        })
        .collect()
}

/// The cell records and nested answers the store still holds for the
/// first few cells.
fn cell_keys(store: &MemoryCellStore) -> Vec<String> {
    (1..8)
        .flat_map(|cell| {
            std::iter::once(format!("cell:{cell}"))
                .chain((0..8).map(move |ordinal| format!("answer:{cell}:{ordinal}")))
        })
        .filter(|key| matches!(store.load(key), Ok(Some(_))))
        .collect()
}

const ZERO: Option<Duration> = Some(Duration::ZERO);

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
        let store = Arc::new(MemoryCellStore::default());
        let journal = Arc::new(Journal::default());
        let outer = outer_call(OUTER_CALL)?;
        let first = session(&store, &journal)?
            .exec(language, source, ZERO, &outer.context)
            .await?;
        assert_eq!(first.state, CellState::Running, "{language:?}");
        let cell = first.cell.clone();
        let mut delivered = texts(&first.output);
        let mut steps = 1;
        let completion = loop {
            // The calling call of a later wait is another tool call.
            let waiter = outer_call("00000000-0000-0000-0000-000000000499")?;
            let observed = session(&store, &journal)?
                .wait(&cell, ZERO, false, &waiter.context)
                .await?;
            steps += 1;
            delivered.extend(texts(&observed.output));
            match observed.state {
                CellState::Running => assert!(steps < 20, "{language:?} never finished"),
                CellState::Done(completion) => break completion,
                other => panic!("{language:?}: {other:?}"),
            }
        };
        assert_eq!(completion.error, None, "{language:?}");
        // Each output item is delivered exactly once across the resets.
        assert_eq!(delivered, ["a=6", "b=12"], "{language:?}");
        assert!(steps >= 4, "{language:?} took {steps} steps");

        // Two calls of the same tool in one cell: two derived ids, each
        // sent and executed once, both derived from the call that started
        // the cell, not the one that observed it.
        let origin = CallId::from_str(OUTER_CALL)?;
        let sent = journal.sent();
        let ids = sent.iter().map(|seen| seen.call).collect::<Vec<_>>();
        assert_eq!(ids.len(), 2, "{language:?}");
        assert_ne!(ids[0], ids[1], "{language:?}");
        assert_ne!(ids[0], origin);
        assert_eq!(journal.executions(), ids, "{language:?}");
        for (seen, id) in sent.iter().zip(&ids) {
            assert_eq!(seen.site.call, id.to_string());
            assert_eq!(seen.site.turn, TURN);
        }
        let derived = [1, 2, 3, 4]
            .into_iter()
            .map(|ordinal| nested_call_id(origin, &cell, ordinal))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(ids.iter().all(|id| derived.contains(id)), "{language:?}");
        assert!(cell_keys(&store).is_empty(), "{:?}", cell_keys(&store));
    }
    Ok(())
}

#[tokio::test]
async fn a_nested_call_inherits_the_outer_call_but_not_its_id() -> TestResult {
    let store = Arc::new(MemoryCellStore::default());
    let journal = Arc::new(Journal::default());
    let outer = outer_call(OUTER_CALL)?;
    let observed = session(&store, &journal)?
        .exec(
            Language::JavaScript,
            "const a = await tools.double({n: 1}); const b = await tools.double({n: 2}); \
             text(a.doubled + b.doubled);",
            None,
            &outer.context,
        )
        .await?;
    assert!(matches!(
        observed.state,
        CellState::Done(Completion { error: None, .. })
    ));
    assert_eq!(texts(&observed.output), ["6"]);
    let sent = journal.sent();
    assert_eq!(sent.len(), 2);
    for seen in &sent {
        assert_ne!(seen.call, outer.context.call_id());
        assert_eq!(seen.turn, outer.context.turn_id());
        assert_eq!(seen.claim, Some(outer.claim));
        assert_eq!(seen.deadline, Some(outer.deadline));
    }
    assert_ne!(sent[0].call, sent[1].call);
    outer.context.cancellation().cancel();
    assert!(sent.iter().all(|seen| seen.cancellation.is_cancelled()));
    Ok(())
}

/// The activation dies after a nested call was sent, ran and was recorded
/// by its target, but before its answer reached the cell. A `wait` on a new
/// session restores the cell, sends the open request again under the same
/// id and gets the recorded answer: the call ran once.
#[tokio::test]
async fn a_reset_between_send_and_answer_resends_under_the_same_id() -> TestResult {
    let store = Arc::new(MemoryCellStore::default());
    let journal = Arc::new(Journal::default());
    let outer = outer_call(OUTER_CALL)?;
    journal.hang.store(true, Ordering::Release);
    let cell = {
        let first = session(&store, &journal)?;
        let mut exec = pin!(first.exec(
            Language::JavaScript,
            "const a = await tools.double({n: 5}); text(`a=${a.doubled}`);",
            None,
            &outer.context,
        ));
        for _ in 0..1_000 {
            if !journal.sent().is_empty() {
                break;
            }
            let ready = std::future::poll_fn(|cx| Poll::Ready(exec.as_mut().poll(cx).is_ready()));
            assert!(!ready.await, "the cell ended before its answer");
            tokio::task::yield_now().await;
        }
        assert_eq!(journal.sent().len(), 1);
        // The exec call, and with it the session, dies here.
        let index: Value = serde_json::from_slice(&store.load(INDEX)?.ok_or("no index")?)?;
        index["open"][0][0]
            .as_str()
            .ok_or("no open cell")?
            .to_owned()
    };
    journal.hang.store(false, Ordering::Release);
    let waiter = outer_call("00000000-0000-0000-0000-000000000499")?;
    let observed = session(&store, &journal)?
        .wait(&cell, None, false, &waiter.context)
        .await?;
    assert!(matches!(
        observed.state,
        CellState::Done(Completion { error: None, .. })
    ));
    assert_eq!(texts(&observed.output), ["a=10"]);
    let sent = journal.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].call, sent[1].call);
    let origin = CallId::from_str(OUTER_CALL)?;
    assert!(
        (0..8).any(|ordinal| nested_call_id(origin, &cell, ordinal).ok() == Some(sent[0].call))
    );
    assert_eq!(journal.executions(), [sent[0].call]);
    assert_eq!(cell_keys(&store), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn a_cell_computing_when_its_activation_ended_is_lost() -> TestResult {
    let store = Arc::new(MemoryCellStore::default());
    let journal = Arc::new(Journal::default());
    let outer = outer_call(OUTER_CALL)?;
    let first = session(&store, &journal)?;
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

    let lost = session(&store, &journal)?
        .wait(&started.cell, ZERO, false, &outer.context)
        .await?;
    assert_eq!(lost.state, CellState::Lost);
    assert_eq!(cell_keys(&store), Vec::<String>::new());
    let again = session(&store, &journal)?
        .wait(&started.cell, ZERO, false, &outer.context)
        .await;
    assert_eq!(again, Err(CellSessionError::UnknownCell(started.cell)));
    Ok(())
}

#[tokio::test]
async fn terminate_ends_a_waiting_cell_and_sends_nothing() -> TestResult {
    let store = Arc::new(MemoryCellStore::default());
    let journal = Arc::new(Journal::default());
    let outer = outer_call(OUTER_CALL)?;
    let started = session(&store, &journal)?
        .exec(
            Language::Python,
            "print('started')\nawait double(n=1)\nprint('never')",
            ZERO,
            &outer.context,
        )
        .await?;
    assert_eq!(started.state, CellState::Running);
    assert_eq!(texts(&started.output), ["started"]);
    let ended = session(&store, &journal)?
        .wait(&started.cell, ZERO, true, &outer.context)
        .await?;
    assert_eq!(ended.state, CellState::Terminated);
    assert!(journal.sent().is_empty());
    assert_eq!(cell_keys(&store), Vec::<String>::new());
    Ok(())
}

#[tokio::test]
async fn store_values_and_python_globals_outlive_their_cell() -> TestResult {
    let store = Arc::new(MemoryCellStore::default());
    let journal = Arc::new(Journal::default());
    let outer = outer_call(OUTER_CALL)?;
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
        let done = session(&store, &journal)?
            .exec(language, first, None, &outer.context)
            .await?;
        assert!(
            matches!(&done.state, CellState::Done(Completion { error: None, .. })),
            "{language:?}: {done:?}"
        );
        let later = session(&store, &journal)?
            .exec(language, second, None, &outer.context)
            .await?;
        assert!(
            matches!(
                &later.state,
                CellState::Done(Completion { error: None, .. })
            ),
            "{language:?}: {later:?}"
        );
        assert_eq!(texts(&later.output), [expected], "{language:?}");
    }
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
