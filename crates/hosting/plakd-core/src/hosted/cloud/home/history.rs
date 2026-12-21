//! Session history and agent memory owned by Home: settled turn text indexed
//! for full-text search, and the read-only tools hosted lines call over it.
//!
//! Lines send root turns' user and assistant prose after each commit
//! ([`HomeTransaction::index_history`]); deleting a session deletes its
//! history. Tool calls ([`HomeTransaction::history_tool`]) only read, and
//! the caller runs them in a transaction it rolls back, so even a statement
//! the guard wrongly admitted could not keep a write.

mod guard;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::sql::Bind::{I64, Null, Text};
use super::super::sql::{Database, Error as SqlError, QueryOutcome, Sql};
use super::super::{Error, Result};
use super::{Home, HomeTransaction};

pub use guard::MAX_QUERY_BYTES;

/// Largest stored text of one history entry, cut on a character boundary.
pub const MAX_ENTRY_BYTES: usize = 16 * 1024;
/// History rows kept across all sessions; the oldest are pruned first.
pub const MAX_HISTORY_ROWS: i64 = 10_000;
/// Entries one indexing call may carry.
pub const MAX_BATCH_ENTRIES: usize = 256;
/// Rows `sessions_query` returns.
pub const MAX_QUERY_ROWS: usize = 200;
/// Serialized bytes of one tool result.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;

/// Home tables added in schema revision 3. The full-text index holds its own
/// copy of each row's text under the turn row's id, so deletes and inserts
/// are plain statements on both tables in one transaction.
pub(super) const V3_SCHEMA: &[(&str, &str)] = &[
    (
        "home_history_turn",
        "CREATE TABLE home_history_turn(id INTEGER PRIMARY KEY AUTOINCREMENT, tree TEXT NOT NULL,
         turn_id TEXT NOT NULL, ord INTEGER NOT NULL, role TEXT NOT NULL, text TEXT NOT NULL,
         created_at INTEGER NOT NULL, UNIQUE(tree,turn_id,ord))",
    ),
    (
        "home_history_fts",
        "CREATE VIRTUAL TABLE home_history_fts USING fts5(tree UNINDEXED, turn_id UNINDEXED,
         role UNINDEXED, text, tokenize='unicode61')",
    ),
];

/// Home indexes added in schema revision 3.
pub(super) const V3_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS home_history_turn_recent ON home_history_turn(tree,created_at,id)",
];

/// The read-only views `sessions_query` may read, added in schema revision
/// 3. They project only non-secret columns: no settings, pins, requests,
/// blobs or protocol state.
pub(super) const V3_VIEWS: &[(&str, &str)] = &[
    (
        "sessions_v",
        "CREATE VIEW sessions_v AS SELECT json_extract(d.row,'$.session') AS session_id,
         d.tree AS tree,
         CASE WHEN o.title_set=1 THEN o.title ELSE json_extract(d.row,'$.title') END AS title,
         json_extract(d.row,'$.workspace') AS workspace,
         json_extract(d.row,'$.runner.name') AS runner,
         json_extract(d.row,'$.status') AS status,
         json_extract(d.row,'$.created_at') AS created_at,
         json_extract(d.row,'$.updated_at') AS updated_at,
         (coalesce(o.archived,0)=1 OR coalesce(json_extract(d.row,'$.archived'),0)=1) AS archived
         FROM home_directory d LEFT JOIN home_session_override o ON o.tree=d.tree
         WHERE d.row IS NOT NULL AND coalesce(o.deleted,0)=0
         AND json_extract(d.row,'$.session') IS NOT NULL",
    ),
    (
        "history_turns_v",
        "CREATE VIEW history_turns_v AS SELECT id, tree, turn_id, ord, role, text, created_at
         FROM home_history_turn",
    ),
    (
        "usage_events_v",
        "CREATE VIEW usage_events_v AS SELECT id, account, 1 AS turns, model_calls, input_tokens,
         output_tokens, reasoning_tokens, cached_input_tokens, cache_write_tokens, cost_micros,
         recorded_at FROM home_usage_event",
    ),
];

/// Who wrote an indexed entry.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRole {
    /// The operator's prompt.
    User,
    /// The model's prose.
    Assistant,
}

impl HistoryRole {
    const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
        }
    }
}

/// One committed history item's prose.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryEntry {
    /// The turn that owns it.
    pub turn_id: String,
    /// Its ordinal in the session's canonical history.
    pub ord: u64,
    /// Its author.
    pub role: HistoryRole,
    /// Its text.
    pub text: String,
    /// Unix milliseconds when it committed.
    pub created_at: i64,
}

/// One line's newly committed history, sent best-effort after each commit.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryBatch {
    /// The owning tree object, `tree:<id>`.
    pub tree: String,
    /// The entries, in commit order.
    pub entries: Vec<HistoryEntry>,
}

/// One history tool call, as a line forwards it to Home.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryToolCall {
    /// The tool's name.
    pub tool: String,
    /// The model's arguments.
    pub arguments: Value,
}

/// A history tool's answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryToolReply {
    /// The tool's JSON result.
    Ok(Value),
    /// A typed refusal the model can act on.
    Error {
        /// Stable refusal code.
        code: String,
        /// What to change.
        message: String,
    },
}

impl HistoryToolReply {
    /// A refusal with `code` and `message`.
    #[must_use]
    pub fn refused(code: &str, message: impl Into<String>) -> Self {
        Self::Error {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    workspace: Option<String>,
    runner: Option<String>,
    status: Option<String>,
    #[serde(default)]
    include_archived: bool,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: String,
    workspace: Option<String>,
    limit: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    session: String,
    limit: Option<u64>,
    offset: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryArgs {
    sql: String,
}

/// The longest prefix of `text` within `max` bytes, on a character boundary.
pub(super) fn truncate(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn clamp(limit: Option<u64>, default: u64, max: u64) -> i64 {
    i64::try_from(limit.unwrap_or(default).clamp(1, max)).unwrap_or(1)
}

fn optional_text(
    row: &super::super::sql::Row,
    index: usize,
) -> std::result::Result<Option<String>, SqlError> {
    Ok(if row.is_null(index)? {
        None
    } else {
        Some(row.text(index)?.to_owned())
    })
}

/// A projected integer, read as text so the DO adapter never sees a Number.
fn optional_int(
    row: &super::super::sql::Row,
    index: usize,
) -> std::result::Result<Value, SqlError> {
    Ok(optional_text(row, index)?
        .and_then(|text| text.parse::<i64>().ok())
        .map_or(Value::Null, Value::from))
}

fn nullable(value: Option<String>) -> Value {
    value.map_or(Value::Null, Value::String)
}

/// Why a history tool's transaction rolls back.
const READ_ONLY: &str = "history tools roll back";

impl Home {
    /// Answers one history tool call in a transaction that always rolls
    /// back, so a tool can never keep a write.
    ///
    /// # Errors
    /// Fails when SQL fails, not when the call is refused.
    pub fn history_tool(
        &self,
        database: &impl Database,
        call: &HistoryToolCall,
    ) -> Result<HistoryToolReply> {
        let mut reply = None;
        let outcome = database.transaction(|tx| {
            reply = Some(self.bind(tx)?.history_tool(call)?);
            Err::<(), _>(Error::Protocol(READ_ONLY))
        });
        match (reply, outcome) {
            (Some(reply), Err(Error::Protocol(READ_ONLY))) => Ok(reply),
            (_, Err(error)) => Err(error),
            (_, Ok(())) => Err(Error::Protocol(READ_ONLY)),
        }
    }
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Indexes a line's committed prose idempotently by `(tree, turn_id,
    /// ord)`, then prunes the oldest rows beyond `MAX_HISTORY_ROWS`.
    /// Blank entries and deleted sessions are skipped; text is redacted of
    /// credential-shaped spans and cut to `MAX_ENTRY_BYTES`. Returns how
    /// many entries were new.
    pub fn index_history(&self, batch: &HistoryBatch) -> Result<usize> {
        let Some(tree_id) = batch.tree.strip_prefix("tree:") else {
            return Err(Error::Protocol("history batch names no tree"));
        };
        if tree_id.is_empty() || batch.tree.len() > 128 || batch.entries.len() > MAX_BATCH_ENTRIES {
            return Err(Error::Protocol("malformed history batch"));
        }
        if self.tombstoned(&batch.tree)? {
            return Ok(0);
        }
        let tx = self.object.sql();
        let mut inserted = 0;
        for entry in &batch.entries {
            if entry.turn_id.is_empty() || entry.turn_id.len() > 128 || entry.text.trim().is_empty()
            {
                continue;
            }
            let ord = i64::try_from(entry.ord).map_err(|_| Error::CounterExhausted)?;
            let redacted = plakous::tools::preview_redaction::text(&entry.text);
            let text = truncate(&redacted, MAX_ENTRY_BYTES);
            let role = entry.role.as_str();
            if tx.run(
                "INSERT OR IGNORE INTO home_history_turn(tree,turn_id,ord,role,text,created_at)
                 VALUES(?1,?2,?3,?4,?5,?6)",
                &[
                    Text(&batch.tree),
                    Text(&entry.turn_id),
                    I64(ord),
                    Text(role),
                    Text(text),
                    I64(entry.created_at),
                ],
            )? == 0
            {
                continue;
            }
            tx.run(
                "INSERT INTO home_history_fts(rowid,tree,turn_id,role,text)
                 SELECT id,tree,turn_id,role,text FROM home_history_turn
                 WHERE tree=?1 AND turn_id=?2 AND ord=?3",
                &[Text(&batch.tree), Text(&entry.turn_id), I64(ord)],
            )?;
            inserted += 1;
        }
        if inserted > 0 {
            self.prune_history()?;
        }
        Ok(inserted)
    }

    fn prune_history(&self) -> Result<()> {
        let tx = self.object.sql();
        let cutoff = tx.optional(
            "SELECT CAST(id AS TEXT) FROM home_history_turn ORDER BY id DESC LIMIT 1 OFFSET ?1",
            &[I64(MAX_HISTORY_ROWS)],
            |row| row.text(0)?.parse::<i64>().map_err(|_| SqlError::Shape),
        )?;
        if let Some(cutoff) = cutoff {
            tx.run(
                "DELETE FROM home_history_fts WHERE rowid<=?1",
                &[I64(cutoff)],
            )?;
            tx.run("DELETE FROM home_history_turn WHERE id<=?1", &[I64(cutoff)])?;
        }
        Ok(())
    }

    /// Deletes a tree's history and its full-text rows.
    pub(super) fn delete_history(&self, tree: &str) -> Result<()> {
        let tx = self.object.sql();
        tx.run(
            "DELETE FROM home_history_fts WHERE rowid IN (SELECT id FROM home_history_turn WHERE tree=?1)",
            &[Text(tree)],
        )?;
        tx.run("DELETE FROM home_history_turn WHERE tree=?1", &[Text(tree)])?;
        Ok(())
    }

    /// Answers one history tool call. Every tool only reads; run this in a
    /// transaction the caller rolls back.
    pub fn history_tool(&self, call: &HistoryToolCall) -> Result<HistoryToolReply> {
        fn args<T: serde::de::DeserializeOwned>(
            value: &Value,
        ) -> std::result::Result<T, HistoryToolReply> {
            serde_json::from_value(value.clone())
                .map_err(|error| HistoryToolReply::refused("invalid_arguments", error.to_string()))
        }
        let arguments = if call.arguments.is_null() {
            &json!({})
        } else {
            &call.arguments
        };
        let reply = match call.tool.as_str() {
            "sessions_list" => match args(arguments) {
                Ok(args) => self.sessions_list(&args)?,
                Err(refusal) => return Ok(refusal),
            },
            "sessions_search" => match args(arguments) {
                Ok(args) => self.sessions_search(&args)?,
                Err(refusal) => return Ok(refusal),
            },
            "sessions_read" => match args(arguments) {
                Ok(args) => self.sessions_read(&args)?,
                Err(refusal) => return Ok(refusal),
            },
            "sessions_query" => match args(arguments) {
                Ok(args) => self.sessions_query(&args)?,
                Err(refusal) => return Ok(refusal),
            },
            _ => {
                return Ok(HistoryToolReply::refused(
                    "unknown_tool",
                    "no such history tool",
                ));
            }
        };
        Ok(reply)
    }

    fn sessions_list(&self, args: &ListArgs) -> Result<HistoryToolReply> {
        let mut sessions = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        self.object.sql().visit(
            "SELECT CAST(s.session_id AS TEXT),CAST(s.title AS TEXT),CAST(s.workspace AS TEXT),
             CAST(s.runner AS TEXT),CAST(s.status AS TEXT),CAST(s.created_at AS TEXT),
             CAST(s.updated_at AS TEXT),CAST(s.archived AS TEXT),
             CAST((SELECT count(*) FROM home_history_turn t WHERE t.tree=s.tree) AS TEXT)
             FROM sessions_v s
             WHERE (?1 IS NULL OR s.workspace=?1) AND (?2 IS NULL OR s.runner=?2)
             AND (?3 IS NULL OR s.status=?3) AND (?4=1 OR s.archived=0)
             ORDER BY s.updated_at DESC, s.tree LIMIT ?5",
            &[
                args.workspace.as_deref().map_or(Null, Text),
                args.runner.as_deref().map_or(Null, Text),
                args.status.as_deref().map_or(Null, Text),
                I64(i64::from(args.include_archived)),
                I64(clamp(args.limit, 20, 100)),
            ],
            |row| {
                if truncated {
                    return Ok(());
                }
                let entry = json!({
                    "session_id": nullable(optional_text(row, 0)?),
                    "title": nullable(optional_text(row, 1)?.map(|t| truncate(&t, 512).to_owned())),
                    "workspace": nullable(optional_text(row, 2)?.map(|w| truncate(&w, 512).to_owned())),
                    "runner": nullable(optional_text(row, 3)?),
                    "status": nullable(optional_text(row, 4)?),
                    "created_at": optional_int(row, 5)?,
                    "updated_at": optional_int(row, 6)?,
                    "archived": optional_text(row, 7)?.as_deref() == Some("1"),
                    "indexed_turns": optional_int(row, 8)?,
                });
                let size = entry.to_string().len() + 1;
                if !sessions.is_empty() && bytes + size > MAX_OUTPUT_BYTES - 512 {
                    truncated = true;
                    return Ok(());
                }
                bytes += size;
                sessions.push(entry);
                Ok(())
            },
        )?;
        Ok(HistoryToolReply::Ok(json!({
            "sessions": sessions,
            "truncated": truncated,
        })))
    }

    fn sessions_search(&self, args: &SearchArgs) -> Result<HistoryToolReply> {
        const MAX_SNIPPET_BYTES: usize = 1024;
        let query = args.query.trim();
        if query.is_empty() || query.len() > 1024 {
            return Ok(HistoryToolReply::refused(
                "invalid_arguments",
                "query must be 1 to 1024 bytes of text",
            ));
        }
        let limit = clamp(args.limit, 20, 50);
        let workspace = args.workspace.as_deref().map_or(Null, Text);
        let mut matches = Vec::new();
        let mut bytes = 0usize;
        let mut truncated = false;
        self.object.sql().visit(
            "SELECT CAST(session_id AS TEXT),CAST(title AS TEXT),CAST(workspace AS TEXT),
             CAST(created_at AS TEXT) FROM sessions_v
             WHERE instr(lower(title),lower(?1))>0 AND (?2 IS NULL OR workspace=?2)
             ORDER BY updated_at DESC LIMIT ?3",
            &[Text(query), workspace, I64(limit)],
            |row| {
                if truncated {
                    return Ok(());
                }
                let title = optional_text(row, 1)?.map(|t| truncate(&t, MAX_SNIPPET_BYTES).to_owned());
                let entry = json!({
                    "session_id": nullable(optional_text(row, 0)?),
                    "title": nullable(title.clone()),
                    "workspace": nullable(optional_text(row, 2)?.map(|w| truncate(&w, 512).to_owned())),
                    "turn_id": null,
                    "role": "title",
                    "snippet": nullable(title),
                    "created_at": optional_int(row, 3)?,
                });
                let size = entry.to_string().len() + 1;
                if !matches.is_empty() && bytes + size > MAX_OUTPUT_BYTES - 512 {
                    truncated = true;
                    return Ok(());
                }
                bytes += size;
                matches.push(entry);
                Ok(())
            },
        )?;
        let remaining = limit - i64::try_from(matches.len()).unwrap_or(limit);
        if remaining > 0 && !truncated {
            // A query that is not valid FTS5 syntax, such as `foo/bar:baz`,
            // runs again as one literal phrase; a phrase FTS5 still refuses
            // matches nothing.
            let phrase = format!("\"{}\"", query.replace('"', "\"\""));
            let turns = match self.search_turns(query, workspace, remaining) {
                Err(Error::Sql(SqlError::Unavailable)) => {
                    match self.search_turns(&phrase, workspace, remaining) {
                        Err(Error::Sql(SqlError::Unavailable)) => Vec::new(),
                        turns => turns?,
                    }
                }
                turns => turns?,
            };
            for entry in turns {
                let size = entry.to_string().len() + 1;
                if !matches.is_empty() && bytes + size > MAX_OUTPUT_BYTES - 512 {
                    truncated = true;
                    break;
                }
                bytes += size;
                matches.push(entry);
            }
        }
        Ok(HistoryToolReply::Ok(json!({
            "matches": matches,
            "truncated": truncated,
        })))
    }

    fn search_turns(
        &self,
        query: &str,
        workspace: super::super::sql::Bind<'_>,
        limit: i64,
    ) -> Result<Vec<Value>> {
        const MAX_SNIPPET_BYTES: usize = 1024;
        let mut matches = Vec::new();
        self.object.sql().visit(
            "SELECT CAST(s.session_id AS TEXT),CAST(s.title AS TEXT),CAST(s.workspace AS TEXT),
             t.turn_id,t.role,snippet(home_history_fts,3,'[',']','…',24),CAST(t.created_at AS TEXT)
             FROM home_history_fts JOIN home_history_turn t ON t.id=home_history_fts.rowid
             JOIN sessions_v s ON s.tree=t.tree
             WHERE home_history_fts MATCH ?1 AND (?2 IS NULL OR s.workspace=?2)
             ORDER BY bm25(home_history_fts), t.id DESC LIMIT ?3",
            &[Text(query), workspace, I64(limit)],
            |row| {
                matches.push(json!({
                    "session_id": nullable(optional_text(row, 0)?),
                    "title": nullable(optional_text(row, 1)?.map(|t| truncate(&t, 512).to_owned())),
                    "workspace": nullable(optional_text(row, 2)?.map(|w| truncate(&w, 512).to_owned())),
                    "turn_id": row.text(3)?,
                    "role": row.text(4)?,
                    "snippet": nullable(optional_text(row, 5)?.map(|s| truncate(&s, MAX_SNIPPET_BYTES).to_owned())),
                    "created_at": optional_int(row, 6)?,
                }));
                Ok(())
            },
        )?;
        Ok(matches)
    }

    fn sessions_read(&self, args: &ReadArgs) -> Result<HistoryToolReply> {
        let tx = self.object.sql();
        if args.session.is_empty() || args.session.len() > 128 {
            return Ok(HistoryToolReply::refused(
                "unknown_session",
                "no such session",
            ));
        }
        let Some((session_id, title, workspace, tree)) = tx.optional(
            "SELECT CAST(session_id AS TEXT),CAST(title AS TEXT),CAST(workspace AS TEXT),tree
             FROM sessions_v WHERE session_id=?1 OR tree=?1 OR tree='tree:'||?1 LIMIT 1",
            &[Text(&args.session)],
            |row| {
                Ok((
                    optional_text(row, 0)?,
                    optional_text(row, 1)?,
                    optional_text(row, 2)?,
                    row.text(3)?.to_owned(),
                ))
            },
        )?
        else {
            return Ok(HistoryToolReply::refused(
                "unknown_session",
                "no such session",
            ));
        };
        let total = tx
            .optional(
                "SELECT CAST(count(*) AS TEXT) FROM home_history_turn WHERE tree=?1",
                &[Text(&tree)],
                |row| Ok(row.text(0)?.parse::<u64>().unwrap_or(0)),
            )?
            .unwrap_or(0);
        let offset = args.offset.unwrap_or(0);
        let mut turns = Vec::new();
        let mut bytes = 0;
        let mut truncated = false;
        tx.visit(
            "SELECT turn_id,CAST(ord AS TEXT),role,text,CAST(created_at AS TEXT)
             FROM home_history_turn WHERE tree=?1 ORDER BY created_at,id LIMIT ?2 OFFSET ?3",
            &[
                Text(&tree),
                I64(clamp(args.limit, 40, 100)),
                I64(i64::try_from(offset).unwrap_or(i64::MAX)),
            ],
            |row| {
                if truncated {
                    return Ok(());
                }
                let turn = json!({
                    "turn_id": row.text(0)?,
                    "ord": optional_int(row, 1)?,
                    "role": row.text(2)?,
                    "text": row.text(3)?,
                    "created_at": optional_int(row, 4)?,
                });
                let size = turn.to_string().len();
                // Leave room for the envelope; the first turn always fits.
                if !turns.is_empty() && bytes + size > MAX_OUTPUT_BYTES - 1024 {
                    truncated = true;
                    return Ok(());
                }
                bytes += size;
                turns.push(turn);
                Ok(())
            },
        )?;
        Ok(HistoryToolReply::Ok(json!({
            "session_id": nullable(session_id),
            "title": nullable(title),
            "workspace": nullable(workspace),
            "total_turns": total,
            "offset": offset,
            "turns": turns,
            "truncated": truncated,
        })))
    }

    fn sessions_query(&self, args: &QueryArgs) -> Result<HistoryToolReply> {
        const MAX_COLUMNS: usize = 64;
        const MAX_COLUMN_NAME_BYTES: usize = 128;
        const PLAN_LIMIT: usize = 128;
        let admitted = match guard::admit(&args.sql) {
            Ok(admitted) => admitted,
            Err(reason) => return Ok(HistoryToolReply::refused("query_refused", reason)),
        };
        let statement = admitted.sql;
        // Output limits cannot stop an aggregate from visiting a Cartesian
        // product before returning its first row. Plan on the same connection.
        match self
            .object
            .sql()
            .query(&format!("EXPLAIN QUERY PLAN {statement}"), PLAN_LIMIT)?
        {
            QueryOutcome::Failed { message } => {
                return Ok(HistoryToolReply::refused(
                    "query_failed",
                    truncate(&message, 512),
                ));
            }
            QueryOutcome::Rows { rows, .. }
                if rows.len() == PLAN_LIMIT
                    || !guard::bounded_plan(
                        &rows,
                        !admitted.has_multi_probe,
                        !admitted.has_outer_join,
                    ) =>
            {
                let message = if admitted.has_multi_probe {
                    "with IN or OR, only one table may be scanned or searched"
                } else {
                    "allow at most one scan or non-unique search per SELECT; join on complete unique keys"
                };
                return Ok(HistoryToolReply::refused("query_refused", message));
            }
            QueryOutcome::Rows { .. } => {}
        }
        let (mut columns, raw_rows) =
            match self.object.sql().query(&statement, MAX_QUERY_ROWS + 1)? {
                QueryOutcome::Rows { columns, rows } => (columns, rows),
                QueryOutcome::Failed { message } => {
                    return Ok(HistoryToolReply::refused(
                        "query_failed",
                        truncate(&message, 512),
                    ));
                }
            };
        let mut truncated = raw_rows.len() > MAX_QUERY_ROWS;
        if columns.len() > MAX_COLUMNS {
            columns.truncate(MAX_COLUMNS);
            truncated = true;
        }
        for name in &mut columns {
            if name.len() > MAX_COLUMN_NAME_BYTES {
                *name = truncate(name, MAX_COLUMN_NAME_BYTES).to_owned();
                truncated = true;
            }
        }
        let col_count = columns.len();
        let header_bytes =
            serde_json::to_string(&columns).map_or(MAX_OUTPUT_BYTES, |s| s.len()) + 256;
        let budget = MAX_OUTPUT_BYTES.saturating_sub(header_bytes);
        let mut rows = Vec::new();
        let mut used = 0usize;
        for mut row in raw_rows.into_iter().take(MAX_QUERY_ROWS) {
            if row.len() > col_count {
                row.truncate(col_count);
                truncated = true;
            }
            for cell in &mut row {
                if let Value::String(text) = cell
                    && text.len() > MAX_ENTRY_BYTES
                {
                    *text = truncate(text, MAX_ENTRY_BYTES).to_owned();
                    truncated = true;
                }
            }
            let row_bytes = serde_json::to_string(&row).map_or(budget + 1, |s| s.len() + 1);
            if used + row_bytes > budget {
                if rows.is_empty() && budget > 64 {
                    // One row too wide: cut its text cells to share the budget.
                    let share = (budget / 2) / row.len().max(1);
                    for cell in &mut row {
                        if let Value::String(text) = cell {
                            *text = truncate(text, share).to_owned();
                        }
                    }
                    let shrunk = serde_json::to_string(&row).map_or(budget + 1, |s| s.len() + 1);
                    if shrunk <= budget {
                        rows.push(row);
                    }
                }
                truncated = true;
                break;
            }
            used += row_bytes;
            rows.push(row);
        }
        Ok(HistoryToolReply::Ok(json!({
            "columns": columns,
            "row_count": rows.len(),
            "rows": rows,
            "truncated": truncated,
        })))
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
