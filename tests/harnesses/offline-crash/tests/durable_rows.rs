//! Full driver and SQLite round trips for large and rewritten history.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use plakous::model::{CallId, CheckpointId, REPLACED_TOOL_RESULT_MARKER, ToolResultPart};
use plakous::sessions::feed::{
    FeedCall, FeedCallOutcome, FeedCallRequest, FeedCallTarget, FeedChange, FeedCompactPass,
    FeedCursor, FeedFact, FeedPage, FeedPageRequest, FeedTerminalOutcome, FeedTerminalRequest,
    FeedWorkflowOutcome,
};
use plakous::sessions::test_support::{MemoryStoreLimits, SqliteRowStore};
use plakous::sessions::{
    AgentSessions, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
    OpenSessionRequest, OpenedSession, PruneHistoryOutcome, SessionBackend, SessionLocator,
    SessionOperationId, SessionRuntimeBinding,
};
use plakous_agent::internal::rows::{CallPhase, RowStore, RowTarget, RowsAt, RowsRead};
use plakous_offline_crash_harness::{
    BoundaryController, protocol::CrashBoundary, script::SCRIPT_VERSION,
    scripted_runtime_binding_with_cursor,
};
use serde_json::{Value, json};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn tool_step() -> Value {
    json!({"output": {"tool": {"name": "loopback_effect", "arguments": {}}},
        "finish": "tool_calls", "usage": {}})
}

async fn create(
    path: &Path,
    script: Value,
) -> TestResult<(AgentSessions, OpenedSession, SessionRuntimeBinding)> {
    let sessions = AgentSessions::new(SessionBackend::sqlite(path.join("runtime.sqlite"))?)?;
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        path.join("evidence.jsonl"),
    )?;
    let plan = Arc::new(serde_json::from_value(script)?);
    let cursor = Arc::new(AtomicU64::new(1));
    let binding = || {
        scripted_runtime_binding_with_cursor(
            path,
            controller.clone(),
            Arc::clone(&plan),
            Arc::clone(&cursor),
        )
    };
    let CreateSessionOutcome::Created { session, .. } = sessions
        .create(CreateSessionRequest::new(
            SessionOperationId::new("rows:create")?,
            binding()?,
        ))
        .await?
    else {
        return Err("not created".into());
    };
    Ok((sessions, session, binding()?))
}

async fn tool_text(
    sessions: &AgentSessions,
    head: SessionLocator,
    checkpoint: CheckpointId,
    id: CallId,
) -> TestResult<String> {
    let FeedCallOutcome::Call {
        call: FeedCall::Tool {
            result: Some(result),
            ..
        },
        ..
    } = sessions
        .feed_call(FeedCallRequest {
            session: head.session_id(),
            branch: head.branch_id(),
            checkpoint,
            call: FeedCallTarget::Call(id),
        })
        .await?
    else {
        return Err(format!("missing result for {id} at {checkpoint}").into());
    };
    let [ToolResultPart::Text(text)] = result.parts() else {
        return Err("expected one text part".into());
    };
    Ok(text.text().to_owned())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn large_prompt_tool_and_final_answer_complete_and_reopen() -> TestResult {
    // The portable executor caps retained content at 1 MiB before storage.
    // The encoded settlement exceeds that limit even for a legal outcome.
    const TOOL_BYTES: usize = 900 * 1024;
    let dir = tempfile::tempdir()?;
    let answer = "a".repeat(2 * 1024 * 1024);
    let (sessions, session, binding) = create(
        dir.path(),
        json!({
            "version": SCRIPT_VERSION, "maximum_projected_input": 16_000_000,
            "tool_result_bytes": TOOL_BYTES, "observation_budget_cap_bytes": 8_000_000,
            "steps": [tool_step(), {"output": {"text": answer}, "usage": {}},
                {"output": {"text": "continued"}, "usage": {}}]
        }),
    )
    .await?;
    let result = session
        .agent()
        .prompt("p".repeat(900 * 1024))
        .await?
        .result()
        .await?;
    if let Some(error) = result.error() {
        return Err(error.message().to_owned().into());
    }
    assert!(result.response().is_some_and(|r| r.output_text() == answer));
    let head = session.release().await?;
    drop(sessions);
    // Model-visible history clips large observations. Read the original
    // settlement from the same durable rows used for masked results.
    let path = dir.path().join("runtime.sqlite");
    let (op, call): (i64, String) = rusqlite::Connection::open(&path)?.query_row(
        "SELECT op_id, call_id FROM tool_calls WHERE phase = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let store = SqliteRowStore::open(&path, MemoryStoreLimits::default())?;
    let RowsAt::Call { phases, .. } = store
        .rows_at(RowsRead {
            session: head.session_id(),
            at: head.checkpoint_id(),
            target: RowTarget::Call(u64::try_from(op)?),
        })
        .await?
    else {
        return Err("missing call".into());
    };
    assert!(
        phases
            .iter()
            .find(|row| matches!(row.phase, CallPhase::Settled(_)))
            .and_then(|row| row.body.as_ref())
            .is_some_and(|bytes| bytes.len() > TOOL_BYTES)
    );
    let (_, original) =
        plakous_agent::internal::facade_support::row_completed_effect(&phases, call.parse()?)?
            .ok_or("missing settlement")?;
    let [ToolResultPart::Text(text)] = original.parts() else {
        return Err("expected text".into());
    };
    assert_eq!(text.text().len(), TOOL_BYTES);
    assert!(text.text().bytes().all(|b| b == b'x'));
    drop(store);
    let sessions = AgentSessions::new(SessionBackend::sqlite(dir.path().join("runtime.sqlite"))?)?;
    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("rows:reopen")?,
            head,
            binding,
        ))
        .await?
    else {
        return Err("not quiescent".into());
    };
    let FeedTerminalOutcome::Terminal(terminal) = sessions
        .feed_terminal(FeedTerminalRequest {
            session: head.session_id(),
            branch: head.branch_id(),
            checkpoint: result.checkpoint_id(),
            turn_id: result.turn_id(),
        })
        .await?
    else {
        return Err("missing terminal".into());
    };
    assert!(
        terminal
            .result()
            .response()
            .is_some_and(|r| r.output_text() == answer)
    );
    let result = session.agent().prompt("next").await?.result().await?;
    assert_eq!(
        result
            .response()
            .ok_or("no follow-up answer")?
            .output_text(),
        "continued"
    );
    session.release().await?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn earlier_turn_masked_originals_survive_automatic_and_explicit_prune() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut steps = Vec::new();
    for rounds in [8, 16] {
        steps.extend(vec![tool_step(); rounds]);
        steps.push(json!({"output": {"text": "done"}, "usage": {}}));
    }
    let (sessions, session, _) = create(
        dir.path(),
        json!({
            "version": SCRIPT_VERSION, "maximum_projected_input": 200_000,
            "scheduled_compaction": true, "content_sensitive_projection": true,
            "tool_result_bytes": 8000, "max_model_rounds": 96, "steps": steps
        }),
    )
    .await?;
    for prompt in ["first", "second"] {
        let result = session.agent().prompt(prompt).await?.result().await?;
        assert_eq!(
            result.response().ok_or("missing answer")?.output_text(),
            "done"
        );
    }
    let head = session.release().await?;
    let mut cursor = FeedCursor::start(head.session_id());
    let mut calls = Vec::new();
    let mut source = None;
    let mut pruned = false;
    loop {
        let FeedPage::Records { records, .. } =
            sessions.feed_page(FeedPageRequest::after(cursor)).await?
        else {
            return Err("feed behind retention".into());
        };
        let Some(last) = records.last() else {
            break;
        };
        cursor = cursor.advanced_past(last);
        for record in &records {
            pruned |=
                calls.len() > 8 && matches!(record.header().change, FeedChange::Pruned { .. });
            for fact in record.facts() {
                match fact {
                    FeedFact::HistoryAppended { tool_results, .. } => {
                        calls.extend_from_slice(tool_results);
                    }
                    FeedFact::WorkflowSettled {
                        outcome:
                            FeedWorkflowOutcome::Compacted {
                                source: at,
                                pass: FeedCompactPass::Placeholders,
                                ..
                            },
                        ..
                    } => source = Some(at.checkpoint_id),
                    _ => {}
                }
            }
        }
    }
    assert!(pruned);
    assert_eq!(calls.len(), 24);
    let source = source.ok_or("no masking pass")?;
    for (i, &call) in calls.iter().enumerate() {
        let text = tool_text(&sessions, head, head.checkpoint_id(), call).await?;
        assert_eq!(
            text.starts_with(REPLACED_TOOL_RESULT_MARKER),
            i < 7,
            "call {i}"
        );
    }
    for explicit in [false, true] {
        if explicit {
            assert!(matches!(
                sessions.prune_history(head).await?,
                PruneHistoryOutcome::Pruned(_)
            ));
        }
        for &call in &calls[..7] {
            assert_eq!(
                tool_text(&sessions, head, source, call).await?,
                "x".repeat(8000)
            );
        }
    }
    Ok(())
}
