//! Session history tools on a line: `sessions_list`, `sessions_search`,
//! `sessions_read` and `sessions_query`. The model calls them here; Home
//! answers them read-only from its own SQLite. A call is never journaled:
//! it reads, so a replay after a reset simply reads again.

use std::sync::Arc;

use futures_channel::{mpsc, oneshot};
use futures_util::future::{Either, select};
use plakous::model::{
    ToolConcurrency, ToolDefinition, ToolEffect, ToolInputContract, ToolName, ToolOutputContract,
};
use plakous::tools::{
    RegisteredToolId, ToolContext, ToolExecutor, ToolExecutorBindingIdentity, ToolExecutorId,
    ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration, ToolRuntimeError,
    ToolRuntimeErrorKind,
};
use serde_json::{Value, json};

use crate::hosted::cloud::home::{
    HistoryBatch, HistoryEntry, HistoryRole, HistoryToolCall, HistoryToolReply, MAX_QUERY_BYTES,
};
use crate::hosted::sessions::projector::{
    ReadActor, ReadCache, ReadPart, ReadRequest, ReadValue, plan_reads,
};
use plakous::sessions::feed::{FeedFact, FeedRecord};

const ISSUER: &[u8] = b"plak.hosted-history.v1";
/// Text a line sends per entry; Home redacts it, then keeps 16 KiB.
const SENT_ENTRY_BYTES: usize = 32 * 1024;
/// Entries per indexing call.
const BATCH_ENTRIES: usize = 64;

/// One model call waiting for Home's answer.
pub struct HistoryRequest {
    /// The call.
    pub call: HistoryToolCall,
    /// Receives Home's answer, or why Home could not be reached.
    pub reply: oneshot::Sender<Result<HistoryToolReply, String>>,
}

/// The sending half the history tools share. It is `Send`; the host serves
/// the receiving half on its own thread.
#[derive(Clone)]
pub struct HistoryPort(mpsc::UnboundedSender<HistoryRequest>);

/// A port and the receiver the host serves.
#[must_use]
pub fn history_port() -> (HistoryPort, mpsc::UnboundedReceiver<HistoryRequest>) {
    let (sender, receiver) = mpsc::unbounded();
    (HistoryPort(sender), receiver)
}

fn schema(properties: Value, required: &[&str]) -> Value {
    json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "type": "object",
        "properties": properties,
        "required": required,
        "additionalProperties": false
    })
}

/// The four tools' names, descriptions and input schemas.
#[must_use]
pub fn history_tools() -> [(&'static str, String, Value); 4] {
    let limit = |default: u64, max: u64| {
        json!({
            "type": "integer", "minimum": 1, "maximum": max,
            "description": format!("Default {default}.")
        })
    };
    [
        (
            "sessions_list",
            "List this home's past and current sessions, newest activity first, with how many \
             turns of each are searchable."
                .to_owned(),
            schema(
                json!({
                    "workspace": { "type": "string", "description": "Only sessions in this workspace path." },
                    "runner": { "type": "string", "description": "Only sessions on this runner name." },
                    "status": { "type": "string", "description": "Only sessions with this root status." },
                    "include_archived": { "type": "boolean", "description": "Include archived sessions. Default false." },
                    "limit": limit(20, 100)
                }),
                &[],
            ),
        ),
        (
            "sessions_search",
            "Full-text search over session titles and the prompts and answers of past sessions. \
             Words are matched as terms; FTS5 syntax (\"phrase\", OR, NOT, prefix*) also works. \
             Returns highlighted snippets with their session and turn."
                .to_owned(),
            schema(
                json!({
                    "query": { "type": "string", "minLength": 1, "maxLength": 1024 },
                    "workspace": { "type": "string", "description": "Only sessions in this workspace path." },
                    "limit": limit(20, 50)
                }),
                &["query"],
            ),
        ),
        (
            "sessions_read",
            "Read one session's indexed prompts and answers in order, by session id. Page with \
             offset while truncated is true or turns remain."
                .to_owned(),
            schema(
                json!({
                    "session": { "type": "string", "minLength": 1, "maxLength": 128 },
                    "limit": limit(40, 100),
                    "offset": { "type": "integer", "minimum": 0, "description": "Turns to skip. Default 0." }
                }),
                &["session"],
            ),
        ),
        (
            "sessions_query",
            format!(
                "Run one read-only SQLite SELECT (or WITH ... SELECT) over these views only: \
                 sessions_v(session_id, tree, title, workspace, runner, status, created_at, \
                 updated_at, archived); history_turns_v(id, tree, turn_id, ord, role, text, \
                 created_at); usage_events_v(id, account, turns, model_calls, input_tokens, \
                 output_tokens, reasoning_tokens, cached_input_tokens, cache_write_tokens, \
                 cost_micros, recorded_at); and the FTS5 table home_history_fts(tree, turn_id, \
                 role, text) whose rowid is history_turns_v.id. Times are Unix milliseconds. \
                 At most {MAX_QUERY_BYTES} bytes, one statement, no parameters, no recursive \
                 CTEs; returns at most 200 rows."
            ),
            schema(
                json!({ "sql": { "type": "string", "minLength": 1, "maxLength": MAX_QUERY_BYTES } }),
                &["sql"],
            ),
        ),
    ]
}

/// Builds the history tool registrations over `port`.
///
/// # Errors
/// Refuses an invalid tool name, schema or identity.
pub fn history_registrations(
    port: &HistoryPort,
) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
    let invalid =
        |message: &str| ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidDefinition, message);
    history_tools()
        .into_iter()
        .map(|(name, description, schema)| {
            let definition = ToolDefinition::new(
                ToolName::new(name).map_err(|_| invalid("history tool name is invalid"))?,
                "plak.history.v1",
                description,
                ToolInputContract::structured(schema)
                    .map_err(|_| invalid("history tool schema is invalid"))?,
                ToolOutputContract::portable_model_content(),
                ToolConcurrency::Serial,
                ToolEffect::ReadOnly,
            )
            .map_err(|_| invalid("history tool definition is invalid"))?;
            Ok(ToolRegistration::new(
                RegisteredToolId::new(format!("plak.hosted-history.{name}.v1"))
                    .map_err(|_| invalid("history tool id is invalid"))?,
                ToolExecutorId::new(format!("plak.hosted-history.{name}.executor.v1"))
                    .map_err(|_| invalid("history executor id is invalid"))?,
                ToolExecutorBindingIdentity::new(1, &[ISSUER, name.as_bytes()])
                    .map_err(|_| invalid("history binding identity is invalid"))?,
                definition,
                Arc::new(LineHistoryTool {
                    name,
                    port: port.clone(),
                }),
            )
            // The line's menu presents nested-eligible tools.
            .nested_eligible())
        })
        .collect()
}

struct LineHistoryTool {
    name: &'static str,
    port: HistoryPort,
}

/// The model's view of Home's answer.
fn present(reply: HistoryToolReply) -> Result<ToolOutcome, ToolRuntimeError> {
    match reply {
        HistoryToolReply::Ok(result) => ToolOutcome::success_text(result.to_string()),
        HistoryToolReply::Error { code, message } => ToolOutcome::failure_text(
            json!({ "error": { "code": code, "message": message } }).to_string(),
        ),
    }
}

impl ToolExecutor for LineHistoryTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            let call = HistoryToolCall {
                tool: self.name.to_owned(),
                arguments: invocation.arguments().value().as_ref().clone(),
            };
            let unavailable = || {
                ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Execution,
                    "session history is unavailable",
                )
            };
            let (reply, receiver) = oneshot::channel();
            self.port
                .0
                .unbounded_send(HistoryRequest { call, reply })
                .map_err(|_| unavailable())?;
            let cancelled = std::pin::pin!(context.cancellation().cancelled());
            match select(receiver, cancelled).await {
                Either::Left((Ok(Ok(reply)), _)) => present(reply),
                Either::Left((Ok(Err(_)) | Err(_), _)) => Err(unavailable()),
                Either::Right(((), _)) => Err(ToolRuntimeError::new(
                    ToolRuntimeErrorKind::Cancelled,
                    "history call cancelled",
                )),
            }
        })
    }
}

/// The prose of the user and assistant items `records` commit, from the
/// item reads the line already loaded to publish them, in batches for
/// Home's index. Harness-authored items and empty prose are left out.
#[must_use]
pub fn history_batches(tree: &str, records: &[FeedRecord], reads: &ReadCache) -> Vec<HistoryBatch> {
    use crate::hosted::sessions::projector::ProjectorReads as _;
    let mut entries = Vec::new();
    for record in records {
        let created_at = i64::try_from(record.header().committed_at_ms).unwrap_or(i64::MAX);
        let requests = plan_reads(record);
        for fact in record.facts() {
            let FeedFact::HistoryAppended {
                turn_id: Some(turn_id),
                first_ordinal,
                count,
                ..
            } = fact
            else {
                continue;
            };
            let range = *first_ordinal..first_ordinal.saturating_add(*count);
            for request in &requests {
                let ReadRequest::Items {
                    first_ordinal: start,
                    ..
                } = request
                else {
                    continue;
                };
                if !range.contains(start) {
                    continue;
                }
                let Some(ReadValue::Items(Some(items))) = reads.read(request) else {
                    continue;
                };
                for (ord, item) in (*start..).zip(items) {
                    let role = match item.actor {
                        _ if item.harness_authored => continue,
                        ReadActor::User => HistoryRole::User,
                        ReadActor::Assistant => HistoryRole::Assistant,
                        ReadActor::Other => continue,
                    };
                    let text = item
                        .parts
                        .iter()
                        .filter_map(|part| match part {
                            ReadPart::Text(text) => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    if text.trim().is_empty() {
                        continue;
                    }
                    let mut end = text.len().min(SENT_ENTRY_BYTES);
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    entries.push(HistoryEntry {
                        turn_id: turn_id.to_string(),
                        ord,
                        role,
                        text: text[..end].to_owned(),
                        created_at,
                    });
                }
            }
        }
    }
    let mut batches = Vec::new();
    let mut entries = entries.into_iter().peekable();
    while entries.peek().is_some() {
        batches.push(HistoryBatch {
            tree: tree.to_owned(),
            entries: entries.by_ref().take(BATCH_ENTRIES).collect(),
        });
    }
    batches
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_history_tool_has_a_valid_read_only_definition() {
        let (port, _requests) = history_port();
        let registrations = history_registrations(&port).unwrap();
        let names: Vec<_> = registrations
            .iter()
            .map(|registration| registration.definition().name().as_str().to_owned())
            .collect();
        assert_eq!(
            names,
            [
                "sessions_list",
                "sessions_search",
                "sessions_read",
                "sessions_query"
            ]
        );
        assert!(
            registrations
                .iter()
                .all(|registration| registration.definition().effect() == ToolEffect::ReadOnly)
        );
    }
}
