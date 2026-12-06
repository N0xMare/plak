use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::*;
use plakous::sessions::PruneHistoryOutcome;

const SEED_OPERATION: &str = "worker-hosted-seed";
const IMPORT_OPERATION: &str = "worker-history-import";

// This is the test harness's carrier, not the product export format.
#[derive(Serialize, Deserialize)]
struct History {
    locator: String,
    line: LineId,
    segments: Vec<HistorySegment>,
    account: String,
    model: ModelId,
    named: std::collections::BTreeMap<String, Value>,
}

impl History {
    fn load(self) -> Result<PortableSessionHistory> {
        Ok(
            PortableSessionHistory::new(self.segments, self.account, self.model)
                .with_named_state(self.named)?,
        )
    }
}

#[derive(Deserialize)]
struct Maintenance {
    locator: String,
    revision: Option<u64>,
}

pub(super) async fn run(
    sessions: &AgentSessions,
    runtime: Arc<WorkerRuntime>,
    utc: Arc<dyn Clock>,
    stage: &str,
    input: &str,
) -> Result<Value> {
    match stage {
        "reserve" => return Ok(json!({"reserved": true})),
        "accepted-import" => {
            let accepted = sessions
                .accepted_create(&SessionOperationId::new(IMPORT_OPERATION)?)
                .await?;
            return Ok(json!({"genesis": accepted.map(|locator| locator.to_string())}));
        }
        "export-stale" => {
            let locator = serde_json::from_str::<String>(input)?.parse()?;
            require(
                sessions
                    .export_history(locator)
                    .await
                    .is_err_and(|error| error.kind() == AgentSessionsErrorKind::StaleLocator),
                "stale head exported portable history",
            )?;
            return Ok(json!({"refused": true}));
        }
        "export" => {
            let locator = serde_json::from_str::<String>(input)?.parse()?;
            let (line, history) = sessions.export_wasm_line(locator).await?;
            require(
                sessions.export_history(locator).await? == history,
                "export routes disagree",
            )?;
            let seed =
                history.wasm_line_seed(&SessionOperationId::new(SEED_OPERATION)?, line, locator)?;
            return Ok(json!({"seed": seed, "history": History {
                locator: locator.to_string(),
                line,
                segments: history.segments().to_vec(),
                account: history.replay_account().to_owned(),
                model: history.replay_model().clone(),
                named: history.named_state()?,
            }}));
        }
        "prune" => {
            let locator = serde_json::from_str::<String>(input)?.parse()?;
            let PruneHistoryOutcome::Pruned(receipt) = sessions.prune_history(locator).await?
            else {
                return Err("released line did not prune".into());
            };
            let records = retained_feed(sessions, locator).await?;
            let prunes: Vec<_> = records
                .iter()
                .filter_map(|record| match record.header().change {
                    FeedChange::Pruned { head, horizon } if head == locator.checkpoint_id() => {
                        Some(horizon.get())
                    }
                    _ => None,
                })
                .collect();
            return Ok(json!({"removed": receipt.pruned_checkpoints(), "prunes": prunes}));
        }
        "archive" | "delete" | "recover-delete" => {
            return maintenance(sessions, stage, input).await;
        }
        "reclaim" => {
            let reclaimed = sessions.reclaim().await?;
            return Ok(json!({"objects": reclaimed.objects(), "bytes": reclaimed.object_bytes()}));
        }
        _ => {}
    }

    let builder =
        configured_builder(runtime, utc, LocalDurabilityDisposition::DurableRequired).await?;
    let binding = SessionRuntimeBinding::new(builder);
    if stage == "import" {
        let history = PortableSessionHistory::new(
            vec![HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![
                    ConversationItem::new(
                        "00000000-0000-4000-8000-000000000001".parse()?,
                        Actor::User,
                        vec![ContentBlock::Text(TextBlock::new(
                            "first question".to_owned(),
                            None,
                        )?)],
                        Provenance::UserInput,
                    )?,
                    ConversationItem::new(
                        "00000000-0000-4000-8000-000000000002".parse()?,
                        Actor::Assistant,
                        vec![ContentBlock::Text(TextBlock::new(
                            "first café".to_owned(),
                            None,
                        )?)],
                        Provenance::ModelOutput,
                    )?,
                ],
            )?],
            "untrusted account label".to_owned(),
            ModelId::new("gpt-5.6-luna")?,
        )
        .with_named_state([("imported".to_owned(), json!({"value": 42}))].into())?
        .without_replay()?;
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(
                CreateSessionRequest::new(SessionOperationId::new(IMPORT_OPERATION)?, binding)
                    .with_history(history)
                    .with_line_provenance("offline import document"),
            )
            .await?
        else {
            return Err("import did not create".into());
        };
        let genesis = session.locator();
        completed(
            &session
                .agent()
                .prompt("follow-up question")
                .await?
                .result()
                .await?,
        )?;
        let locator = session.release().await?;
        return Ok(json!({"locator": locator.to_string(), "genesis": genesis.to_string()}));
    }
    let history: History = serde_json::from_str(input)?;
    let source = history.locator.parse()?;
    let source_line = history.line;
    let expected = history.load()?;
    let op = if stage == "wrong-operation" {
        "another-seed-operation"
    } else {
        SEED_OPERATION
    };
    let mut supplied = expected.clone();
    if stage == "validate-replay" {
        supplied = supplied.with_replay_validation();
    }
    let request =
        CreateSessionRequest::new(SessionOperationId::new(op)?, binding).with_history(supplied);
    let result = if stage == "unseeded" {
        sessions.create(request).await
    } else {
        sessions
            .create_seeded_wasm_line(request, source_line, source)
            .await
    };
    match result {
        Ok(CreateSessionOutcome::Created { session, .. }) => {
            let locator = session.release().await?;
            let imported = sessions.export_history(locator).await?;
            require(
                imported.segments() == expected.segments()
                    && imported.named_state()? == expected.named_state()?,
                "seeded history or named state changed",
            )?;
            let records = retained_feed(sessions, locator).await?;
            let created = records
                .iter()
                .filter(|record| matches!(record.header().change, FeedChange::Created { .. }))
                .count();
            Ok(json!({"locator": locator.to_string(), "created": created}))
        }
        Ok(_) => Err("seed did not create a session".into()),
        Err(error) if error.kind() == AgentSessionsErrorKind::IdentityConflict => {
            Ok(json!({"refused": true}))
        }
        Err(error) => Err(error.into()),
    }
}

async fn maintenance(sessions: &AgentSessions, stage: &str, input: &str) -> Result<Value> {
    let request: Maintenance = serde_json::from_str(input)?;
    let locator: SessionLocator = request.locator.parse()?;
    let revision = request.revision.ok_or("missing maintenance revision")?;
    if stage == "archive" {
        let receipt = sessions
            .archive_wasm_line(locator.session_id(), revision)
            .await?;
        let records = retained_feed(sessions, locator).await?;
        require(
            records
                .iter()
                .filter(|record| matches!(record.header().change, FeedChange::Archived { .. }))
                .count()
                == 1,
            "archive feed omitted or duplicated publication",
        )?;
        require(
            matches!(records.last().map(|record| record.header().change), Some(FeedChange::Archived { revision }) if revision.get() == receipt.archived_revision()),
            "archive receipt disagrees with feed",
        )?;
        return Ok(
            json!({"before": receipt.previous_revision(), "after": receipt.archived_revision(), "feed": records.len()}),
        );
    }
    let receipt = if stage == "delete" {
        sessions.delete(locator.session_id(), revision).await?
    } else {
        sessions
            .recover_delete(locator.session_id(), revision)
            .await?
    };
    Ok(json!({"revision": receipt.archived_revision(), "removed": receipt.reclaimed_checkpoints()}))
}
