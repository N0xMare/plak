//! Full driver and SQLite round trips for large and rewritten history.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use plakous::agent::{CommandId, ControlError, ControlErrorKind, TurnCommand, TurnResult};
use plakous::model::{
    CallId, CheckpointId, FinishReason, REPLACED_TOOL_RESULT_MARKER, ToolResultPart,
};
use plakous::sessions::feed::{
    FeedCall, FeedCallOutcome, FeedCallRequest, FeedCallTarget, FeedChange, FeedCompactPass,
    FeedCursor, FeedFact, FeedPage, FeedPageRequest, FeedTerminalOutcome, FeedTerminalRequest,
    FeedWorkflowOutcome,
};
use plakous::sessions::test_support::{
    MemoryFeedLimits, MemoryStoreLimits, SqliteRowStore, sqlite_backend,
};
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, CompactReason, CompactSessionOutcome,
    CompactSessionRequest, CreateSessionOutcome, CreateSessionRequest, OpenSessionOutcome,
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
    backend: SessionBackend,
    script: Value,
) -> TestResult<(AgentSessions, OpenedSession, SessionRuntimeBinding)> {
    let sessions = AgentSessions::new(backend)?;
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
        SessionBackend::sqlite(dir.path().join("runtime.sqlite"))?,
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
        SessionBackend::sqlite(dir.path().join("runtime.sqlite"))?,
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

/// Reads each turn's terminal at its own checkpoint: the exact live answer,
/// or which refusal stands in for it.
async fn terminal_reads(
    sessions: &AgentSessions,
    head: SessionLocator,
    live: &[(CommandId, &str, TurnResult)],
) -> TestResult<Vec<&'static str>> {
    let mut reads = Vec::new();
    for (_, prompt, result) in live {
        let outcome = sessions
            .feed_terminal(FeedTerminalRequest {
                session: head.session_id(),
                branch: head.branch_id(),
                checkpoint: result.checkpoint_id(),
                turn_id: result.turn_id(),
            })
            .await;
        reads.push(match outcome {
            Ok(FeedTerminalOutcome::Terminal(terminal)) => {
                assert_eq!(terminal.result().response(), result.response(), "{prompt}");
                "terminal"
            }
            Ok(FeedTerminalOutcome::NotRetained) => "not retained",
            Err(error) if error.kind() == AgentSessionsErrorKind::NotFound => "not found",
            other => return Err(format!("{prompt}: {other:?}").into()),
        });
    }
    Ok(reads)
}

/// A completed turn's answer is rebuilt only from the history at its own
/// checkpoint. After masking, a summary into a new epoch, pruning and a store
/// reopen, a read returns that turn's exact live response or refuses a pruned
/// checkpoint, and a duplicate replays it or is refused as reclaimed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn completed_terminals_read_only_their_own_history() -> TestResult {
    const FEED_RECORDS: u64 = 16;
    let dir = tempfile::tempdir()?;
    let prompts = ["first", "second", "third"];
    let mut steps = Vec::new();
    for (rounds, answer) in [8, 16, 0].into_iter().zip(prompts) {
        steps.extend(vec![tool_step(); rounds]);
        steps.push(json!({"output": {"text": answer}, "usage": {}}));
    }
    let script = json!({
        "version": SCRIPT_VERSION, "maximum_projected_input": 200_000,
        "scheduled_compaction": true, "content_sensitive_projection": true,
        "tool_result_bytes": 8000, "max_model_rounds": 96, "steps": steps
    });
    let mut summary = Some(
        scripted_runtime_binding_with_cursor(
            dir.path(),
            BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                dir.path().join("fold-evidence.jsonl"),
            )?,
            // A summary request reads the step at its cursor.
            Arc::new(serde_json::from_value({
                let mut summary = script.clone();
                summary["steps"] = json!([{"output": {"text": "summary"}, "usage": {}}]);
                summary
            })?),
            Arc::new(AtomicU64::new(1)),
        )?
        .with_compaction_output_limit()?,
    );
    let database = dir.path().join("runtime.sqlite");
    let limits = MemoryStoreLimits::default().with_feed_limits(MemoryFeedLimits::new(
        FEED_RECORDS,
        u64::MAX,
        std::num::NonZeroUsize::MIN,
    ));
    let store = Arc::new(SqliteRowStore::open(&database, limits)?);
    let (sessions, session, binding) =
        create(dir.path(), sqlite_backend(Arc::clone(&store)), script).await?;
    let mut live = Vec::new();
    for prompt in prompts {
        if prompt == "third" {
            let compacted = sessions
                .compact(CompactSessionRequest::new(
                    SessionOperationId::new("rows:compact")?,
                    session.locator(),
                    CompactReason::Manual,
                    summary.take().ok_or("one summary")?,
                ))
                .await?;
            let CompactSessionOutcome::Compacted { .. } = compacted else {
                return Err(format!("the manual summary did not compact: {compacted:?}").into());
            };
        }
        let command = CommandId::new(format!("rows:terminal:{prompt}"))?;
        let result = session
            .agent()
            .start(command.clone(), prompt)
            .await?
            .into_turn()
            .ok_or("no turn")?
            .result()
            .await?;
        assert_eq!(
            result.response().ok_or("missing answer")?.output_text(),
            prompt
        );
        live.push((command, prompt, result));
    }
    let head = session.release().await?;

    let mut passes = Vec::new();
    let mut cursor = FeedCursor::start(head.session_id());
    while let FeedPage::Records { records, .. } =
        sessions.feed_page(FeedPageRequest::after(cursor)).await?
    {
        let Some(last) = records.last() else {
            break;
        };
        cursor = cursor.advanced_past(last);
        for record in &records {
            for fact in record.facts() {
                if let FeedFact::WorkflowSettled {
                    outcome: FeedWorkflowOutcome::Compacted { pass, .. },
                    ..
                } = fact
                {
                    passes.push(*pass);
                }
            }
        }
    }
    assert!(passes.contains(&FeedCompactPass::Placeholders));
    assert!(passes.contains(&FeedCompactPass::Summary));

    // Turn 1 falls below the feed floor once pruned; the later turns stay.
    let retained = ["terminal"; 3];
    let pruned = ["not found", "terminal", "terminal"];
    assert_eq!(terminal_reads(&sessions, head, &live).await?, retained);
    assert!(matches!(
        sessions.prune_history(head).await?,
        PruneHistoryOutcome::Pruned(_)
    ));
    sessions.reclaim().await?;
    assert_eq!(terminal_reads(&sessions, head, &live).await?, pruned);
    drop(sessions);
    store.shutdown().await?;
    drop(store);
    let store = Arc::new(SqliteRowStore::open(&database, limits)?);
    let sessions = AgentSessions::new(sqlite_backend(Arc::clone(&store)))?;
    sessions.reclaim().await?;
    assert_eq!(terminal_reads(&sessions, head, &live).await?, pruned);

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
    let mut replayed = Vec::new();
    for (command, prompt, result) in &live {
        let duplicate = session
            .agent()
            .command(TurnCommand::Start {
                command_id: command.clone(),
                input: (*prompt).into(),
            })
            .await?;
        assert!(duplicate.turn().is_none(), "{prompt} ran again");
        replayed.push(match duplicate.result() {
            Some(handle) => {
                let replay = handle.clone().result().await?;
                assert_eq!(
                    (replay.checkpoint_id(), replay.response()),
                    (result.checkpoint_id(), result.response()),
                    "{prompt}"
                );
                "replayed"
            }
            None => match duplicate
                .acknowledgement()
                .rejection()
                .map(ControlError::kind)
            {
                Some(ControlErrorKind::Reclaimed) => "reclaimed",
                other => return Err(format!("{prompt}: {other:?}").into()),
            },
        });
    }
    // Turns 1 and 2 were admitted below the floor.
    assert_eq!(replayed, ["reclaimed", "reclaimed", "replayed"]);
    assert_eq!(session.locator(), head);
    session.release().await?;
    Ok(())
}

fn replace_stop_output(bytes: &[u8], entry_id: &str, replacement: &str) -> TestResult<Vec<u8>> {
    let text = std::str::from_utf8(bytes)?;
    let needle = format!("\"output\":[\"{entry_id}\"],");
    assert!(
        text.contains(&needle),
        "expected {needle} in stored terminal record"
    );
    Ok(text.replace(&needle, replacement).into_bytes())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tampered_empty_or_missing_stop_output_refuses_in_both_readers() -> TestResult {
    let dir = tempfile::tempdir()?;
    let database = dir.path().join("runtime.sqlite");
    let script = json!({
        "version": SCRIPT_VERSION,
        "steps": [{"output": {"text": "answer"}, "usage": {}}]
    });
    let (sessions, session, _) = create(
        dir.path(),
        SessionBackend::sqlite(&database)?,
        script.clone(),
    )
    .await?;
    let command = CommandId::new("rows:tamper:stop")?;
    let result = session
        .agent()
        .start(command.clone(), "hello")
        .await?
        .into_turn()
        .ok_or("no turn")?
        .result()
        .await?;
    let response = result.response().ok_or("missing answer")?;
    assert_eq!(response.output_text(), "answer");
    let [item] = response.output() else {
        return Err("expected one output item".into());
    };
    let entry_id = item.id().to_string();
    let head = session.release().await?;
    drop(sessions);

    let connection = rusqlite::Connection::open(&database)?;
    let original_terminal: Vec<u8> =
        connection.query_row("SELECT terminal FROM turns", [], |row| row.get(0))?;
    let original_command: Vec<u8> = connection.query_row(
        "SELECT record FROM commands WHERE command_id = ?1",
        [command.as_str()],
        |row| row.get(0),
    )?;

    for (label, replacement) in [
        ("empty-list", "\"output\":[],"),
        ("null", "\"output\":null,"),
        ("missing", ""),
    ] {
        let tampered_terminal = replace_stop_output(&original_terminal, &entry_id, replacement)?;
        connection.execute(
            "UPDATE turns SET terminal = ?1, terminal_len = ?2",
            rusqlite::params![tampered_terminal, i64::try_from(tampered_terminal.len())?],
        )?;
        let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
        let Err(error) = sessions
            .feed_terminal(FeedTerminalRequest {
                session: head.session_id(),
                branch: head.branch_id(),
                checkpoint: result.checkpoint_id(),
                turn_id: result.turn_id(),
            })
            .await
        else {
            return Err(format!("feed_terminal accepted {label} tampered Stop").into());
        };
        assert_eq!(error.kind(), AgentSessionsErrorKind::Integrity, "{label}");
        drop(sessions);

        connection.execute(
            "UPDATE turns SET terminal = ?1, terminal_len = ?2",
            rusqlite::params![&original_terminal, i64::try_from(original_terminal.len())?],
        )?;

        let tampered_command = replace_stop_output(&original_command, &entry_id, replacement)?;
        connection.execute(
            "UPDATE commands SET record = ?1, record_len = ?2 WHERE command_id = ?3",
            rusqlite::params![
                tampered_command,
                i64::try_from(tampered_command.len())?,
                command.as_str()
            ],
        )?;
        let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
        let binding = scripted_runtime_binding_with_cursor(
            dir.path(),
            BoundaryController::quiet_from_evidence_path(
                CrashBoundary::None,
                dir.path().join(format!("reopen-{label}.jsonl")),
            )?,
            Arc::new(serde_json::from_value(script.clone())?),
            Arc::new(AtomicU64::new(1)),
        )?;
        match sessions
            .open(OpenSessionRequest::new(
                SessionOperationId::new(format!("rows:tamper:reopen:{label}"))?,
                head,
                binding,
            ))
            .await
        {
            Err(error) => {
                assert_eq!(error.kind(), AgentSessionsErrorKind::Integrity, "{label}");
            }
            Ok(OpenSessionOutcome::Opened { session, .. }) => {
                let duplicate = session
                    .agent()
                    .command(TurnCommand::Start {
                        command_id: command.clone(),
                        input: "hello".into(),
                    })
                    .await?;
                assert!(duplicate.turn().is_none(), "{label} ran again");
                assert!(
                    duplicate.result().is_none(),
                    "duplicate Start accepted {label} tampered Stop"
                );
                assert_eq!(
                    duplicate
                        .acknowledgement()
                        .rejection()
                        .map(ControlError::kind),
                    Some(ControlErrorKind::Internal),
                    "{label}"
                );
                session.release().await?;
            }
            Ok(other) => {
                return Err(format!("{label}: unexpected open outcome: {other:?}").into());
            }
        }
        drop(sessions);

        connection.execute(
            "UPDATE commands SET record = ?1, record_len = ?2 WHERE command_id = ?3",
            rusqlite::params![
                &original_command,
                i64::try_from(original_command.len())?,
                command.as_str()
            ],
        )?;
    }

    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn empty_refusal_terminal_round_trips_through_both_readers() -> TestResult {
    let dir = tempfile::tempdir()?;
    let database = dir.path().join("runtime.sqlite");
    let (sessions, session, binding) = create(
        dir.path(),
        SessionBackend::sqlite(&database)?,
        json!({
            "version": SCRIPT_VERSION,
            "steps": [{"output": "empty", "finish": "refusal", "usage": {}}]
        }),
    )
    .await?;
    let command = CommandId::new("rows:empty:refusal")?;
    let result = session
        .agent()
        .start(command.clone(), "hello")
        .await?
        .into_turn()
        .ok_or("no turn")?
        .result()
        .await?;
    let live = result.response().ok_or("missing refusal response")?;
    assert_eq!(live.output(), []);
    assert_eq!(live.finish().reason(), FinishReason::Refusal);
    let head = session.release().await?;
    drop(sessions);

    let terminal_bytes: Vec<u8> = rusqlite::Connection::open(&database)?.query_row(
        "SELECT terminal FROM turns",
        [],
        |row| row.get(0),
    )?;
    assert!(std::str::from_utf8(&terminal_bytes)?.contains("\"output\":null,"));

    let sessions = AgentSessions::new(SessionBackend::sqlite(&database)?)?;
    let FeedTerminalOutcome::Terminal(terminal) = sessions
        .feed_terminal(FeedTerminalRequest {
            session: head.session_id(),
            branch: head.branch_id(),
            checkpoint: result.checkpoint_id(),
            turn_id: result.turn_id(),
        })
        .await?
    else {
        return Err("missing refusal terminal".into());
    };
    assert_eq!(terminal.result().response(), Some(live));

    let OpenSessionOutcome::Opened { session, .. } = sessions
        .open(OpenSessionRequest::new(
            SessionOperationId::new("rows:empty:reopen")?,
            head,
            binding,
        ))
        .await?
    else {
        return Err("not quiescent".into());
    };
    let duplicate = session
        .agent()
        .command(TurnCommand::Start {
            command_id: command,
            input: "hello".into(),
        })
        .await?;
    assert!(duplicate.turn().is_none());
    let replay = duplicate
        .result()
        .ok_or("missing replay handle")?
        .clone()
        .result()
        .await?;
    assert_eq!(replay.response(), Some(live));
    session.release().await?;
    Ok(())
}
