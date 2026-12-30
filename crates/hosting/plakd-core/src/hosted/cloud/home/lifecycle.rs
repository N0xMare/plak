//! Session lifecycle overrides, usage rollups, and staged image blobs owned by Home.

use std::collections::BTreeMap;

use base64::Engine as _;
use plakd_wire_types::wire::{InvalidTitleKind, validate_title};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::super::redelivery::{self, RedeliveryTable};
use super::super::sql::Bind::{Blob, I64, Null, Text};
use super::super::sql::{Sql, sql_i64};
use super::super::{Error, Result};
use super::HomeTransaction;

/// Retain usage events for 31 days (covers the 30d window with margin).
const USAGE_RETENTION_MS: i64 = 31 * 86_400_000;
/// Cap stored usage events so Home storage stays bounded.
const USAGE_MAX_ROWS: i64 = 50_000;
/// Retain staged image blobs for 24 hours; settled turns delete them sooner.
const BLOB_RETENTION_MS: i64 = 86_400_000;
/// Maximum raw bytes per image attachment (matches `MAX_USER_IMAGE_BYTES`).
pub const MAX_IMAGE_BYTES: usize = 3_932_160;
/// Maximum images attached to a single submission.
pub const MAX_IMAGES_PER_SUBMIT: usize = 4;
/// Maximum chunk size stored per SQLite row (comfortably under DO's 2 MiB cell limit).
pub const BLOB_CHUNK_BYTES: usize = 512 * 1024;
/// Global cap on staged blob bytes in Home SQLite.
const BLOB_TOTAL_BUDGET: i64 = 64 * 1024 * 1024;

const WINDOW_24H_MS: i64 = 86_400_000;
const WINDOW_7D_MS: i64 = 7 * 86_400_000;
const WINDOW_30D_MS: i64 = 30 * 86_400_000;

/// Home tables added in schema revision 2.
pub(super) const V2_SCHEMA: &[(&str, &str)] = &[
    (
        "home_session_override",
        "CREATE TABLE home_session_override(tree TEXT PRIMARY KEY, title TEXT,
         title_set INTEGER NOT NULL, archived INTEGER NOT NULL, deleted INTEGER NOT NULL,
         updated_at INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_usage_event",
        "CREATE TABLE home_usage_event(id TEXT PRIMARY KEY, account TEXT NOT NULL,
         recorded_at INTEGER NOT NULL, input_tokens INTEGER NOT NULL,
         output_tokens INTEGER NOT NULL, reasoning_tokens INTEGER NOT NULL,
         cached_input_tokens INTEGER NOT NULL, cache_write_tokens INTEGER NOT NULL,
         model_calls INTEGER NOT NULL, cost_micros INTEGER) WITHOUT ROWID",
    ),
    (
        "home_blob",
        "CREATE TABLE home_blob(command_id TEXT NOT NULL, ord INTEGER NOT NULL,
         name TEXT NOT NULL, media_type TEXT NOT NULL, chunk_idx INTEGER NOT NULL,
         created_at INTEGER NOT NULL, data BLOB NOT NULL,
         PRIMARY KEY(command_id,ord,chunk_idx)) WITHOUT ROWID",
    ),
];

/// Home indexes added in schema revision 2.
pub(super) const V2_INDEXES: &[&str] =
    &["CREATE INDEX IF NOT EXISTS home_usage_event_recorded_at ON home_usage_event(recorded_at)"];

/// Tables schema revision 4 adds: wire upgrade tickets and image upload
/// chunks, so a Home that hibernates between a ticket and its upgrade, or
/// mid-upload, keeps them. Home's socket intake owns their rows and their
/// expiry. An upload row keeps its chunk last, so the bookkeeping
/// reads that scan pending rows stop before the bytes.
pub(super) const V4_SCHEMA: &[(&str, &str)] = &[
    (
        "home_wire_ticket",
        "CREATE TABLE home_wire_ticket(ticket TEXT PRIMARY KEY, verified TEXT NOT NULL,
         until INTEGER NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_wire_upload",
        "CREATE TABLE home_wire_upload(conn TEXT NOT NULL, blob TEXT NOT NULL,
         start INTEGER NOT NULL, complete INTEGER NOT NULL, at INTEGER NOT NULL,
         bytes BLOB NOT NULL, PRIMARY KEY(conn,blob,start)) WITHOUT ROWID",
    ),
];

/// Home indexes added in schema revision 4.
pub(super) const V4_INDEXES: &[&str] = &[
    "CREATE INDEX IF NOT EXISTS home_stop_session_settled ON home_stop_session(settled_at)
     WHERE settled_at IS NOT NULL",
];

/// How long a settled control request (stop, close, interrupt) keeps its
/// replay fence. A retry of the same request ID within it replays the
/// receipt; after it the row is pruned, so the registry never fills. A
/// prompt's or message's row is kept with its session.
pub(super) const CONTROL_REPLAY_MS: i64 = 86_400_000;

/// On `Home::open`, reconcile every existing `home_blob` row — including
/// pre-upgrade held blobs whose settled control receipt aged out after 24h AND
/// whose protocol delivery record rolled past the 256-entry settlement window.
/// Starting from `DISTINCT home_blob.command_id` with a `LEFT JOIN` against
/// delivery evidence recovers exact tree ownership when known and persists a
/// conservative `'legacy-hold'` marker when zero or ambiguous matches remain,
/// keeping ordinary unsubmitted staging expiry separate during normal runtime.
pub(super) fn reconcile_legacy_blobs_on_open(tx: &impl Sql) -> Result<()> {
    if tx
        .optional("SELECT command_id FROM home_blob LIMIT 1", &[], |_| Ok(()))?
        .is_none()
    {
        return Ok(());
    }
    tx.run(
        "WITH blobs AS (
            SELECT DISTINCT command_id FROM home_blob
            WHERE NOT EXISTS (
                SELECT 1 FROM home_blob m
                WHERE m.command_id = home_blob.command_id AND m.ord < 0
            )
         ), destinations AS (
            SELECT msg_id,dst FROM object_protocol_outbox
            UNION ALL SELECT msg_id,dst FROM object_protocol_settled
         ), owners AS (
            SELECT msg_id,
                   CASE WHEN min(dst)=max(dst) THEN min(dst) ELSE NULL END AS tree
            FROM destinations
            WHERE msg_id IN (SELECT command_id FROM blobs)
              AND dst LIKE 'tree:%'
            GROUP BY msg_id
         )
         INSERT OR IGNORE INTO home_stop_session(request_id,request,result,settled_at)
         SELECT blobs.command_id,
                COALESCE(owners.tree || ':legacy-hold', 'legacy-hold'),
                '{\"kind\":\"accepted\"}',
                0
         FROM blobs
         LEFT JOIN owners ON owners.msg_id = blobs.command_id",
        &[],
    )?;
    reconcile_images(tx)
}

/// Older image fences stored only a digest, or on pre-fix hosts their settled
/// control receipt may have aged out while the held blob and delivery survived.
/// Recover ownership from delivery evidence when present and reclaim blobs
/// whose owning tree is confirmed deleted (or whose unknown-owner legacy hold
/// has no live or pending trees left).
pub(super) fn reconcile_images(tx: &impl Sql) -> Result<()> {
    if tx
        .optional("SELECT command_id FROM home_blob LIMIT 1", &[], |_| Ok(()))?
        .is_none()
    {
        return Ok(());
    }
    tx.run(
        "WITH destinations AS (
            SELECT msg_id,dst FROM object_protocol_outbox
            UNION ALL SELECT msg_id,dst FROM object_protocol_settled
         ), owners AS (
            SELECT msg_id,
                   CASE WHEN min(dst)=max(dst) THEN min(dst) ELSE NULL END AS tree
            FROM destinations
            WHERE msg_id IN (SELECT DISTINCT command_id FROM home_blob)
              AND dst LIKE 'tree:%'
            GROUP BY msg_id
         )
         INSERT OR IGNORE INTO home_stop_session(request_id,request,result,settled_at)
         SELECT msg_id,
                COALESCE(tree || ':legacy-hold', 'legacy-hold'),
                '{\"kind\":\"accepted\"}',
                0
         FROM owners",
        &[],
    )?;
    tx.run(
        "WITH destinations AS (
            SELECT msg_id,dst FROM object_protocol_outbox
            UNION ALL SELECT msg_id,dst FROM object_protocol_settled
         ), owners AS (
            SELECT msg_id,min(dst) AS tree FROM destinations
            WHERE msg_id IN (SELECT command_id FROM home_blob JOIN home_stop_session
                             ON request_id=command_id WHERE length(request)=64)
              AND dst LIKE 'tree:%'
            GROUP BY msg_id HAVING min(dst)=max(dst)
         )
         UPDATE home_stop_session SET request=owners.tree || ':' || request
         FROM owners WHERE request_id=owners.msg_id AND length(request)=64",
        &[],
    )?;
    tx.run(
        "DELETE FROM home_blob WHERE command_id IN (
            SELECT request_id FROM home_stop_session
            WHERE ((length(request)=64 OR request='legacy-hold') AND settled_at IS NOT NULL
                   AND NOT EXISTS (
                       SELECT 1 FROM home_new_session
                       WHERE result IS NULL
                          OR coalesce(json_extract(result, '$.kind'), '') <> 'refused'
                   )
                   AND NOT EXISTS (SELECT 1 FROM home_directory WHERE row IS NOT NULL))
               OR (request LIKE 'tree:%'
                   AND instr(substr(request,6),':')>0
                   AND substr(request,1,instr(substr(request,6),':')+4) IN
                       (SELECT tree FROM home_directory WHERE row IS NULL)))",
        &[],
    )?;
    Ok(())
}

/// Forgets a deleted session's live-session rows. Its directory row becomes
/// a tombstone at the largest revision, which hides it and refuses every
/// delayed Tree projection; its creation request and overrides go, and with
/// them the settings revision only it pinned.
fn purge_tree(tx: &impl Sql, tree_key: &str) -> Result<()> {
    let tree_id = tree_key.strip_prefix("tree:").unwrap_or(tree_key);
    tx.run(
        "INSERT INTO home_directory VALUES(?1,?2,NULL)
         ON CONFLICT(tree) DO UPDATE SET revision=excluded.revision,row=NULL",
        &[Text(tree_key), super::super::sql::Bind::U64(u64::MAX)],
    )?;
    tx.run(
        "UPDATE home_session_override SET deleted=2,title=NULL,title_set=0,archived=0 WHERE tree=?1",
        &[Text(tree_key)],
    )?;
    tx.run(
        "DELETE FROM home_new_session WHERE tree_id=?1",
        &[Text(tree_id)],
    )?;
    tx.run(
        "DELETE FROM home_session_folder WHERE tree=?1",
        &[Text(tree_id)],
    )?;
    redelivery::clear_failure(tx, RedeliveryTable::Home, tree_key)?;
    reconcile_images(tx)?;
    tx.run(
        "DELETE FROM home_stop_session WHERE request LIKE ?1 || ':%' AND result IS NOT NULL
         AND NOT EXISTS (SELECT 1 FROM home_blob WHERE command_id=request_id)",
        &[Text(tree_key)],
    )?;
    prune_settings(tx)
}

/// Deletes every settings revision but the current one that no creation
/// request pins: a queued or created tree's lines read their exact revision.
pub(super) fn prune_settings(tx: &impl Sql) -> Result<()> {
    tx.run(
        "DELETE FROM home_settings WHERE revision<>(SELECT MAX(revision) FROM home_settings)
         AND NOT EXISTS (SELECT 1 FROM home_new_session
         WHERE settings_revision=home_settings.revision
         AND (result IS NULL OR json_extract(result,'$.kind')<>'refused'))",
        &[],
    )?;
    Ok(())
}

/// Deletes settled control requests older than the replay window. Pending
/// requests keep their rows until their receipt arrives. What a live session
/// was sent loses its settle time instead, which takes it out of the index
/// this and the registry's limit read.
pub(super) fn prune_controls(tx: &impl Sql, now: i64) -> Result<()> {
    let aged = I64(now.saturating_sub(CONTROL_REPLAY_MS));
    tx.run(
        "UPDATE home_stop_session SET settled_at=NULL
         WHERE settled_at IS NOT NULL AND settled_at<?1 AND request LIKE 'tree:%'
         AND substr(request,1,instr(substr(request,6),':')+4) NOT IN
             (SELECT tree FROM home_directory WHERE row IS NULL)",
        &[aged],
    )?;
    tx.run(
        "DELETE FROM home_stop_session WHERE settled_at IS NOT NULL AND settled_at<?1
         AND NOT EXISTS (SELECT 1 FROM home_blob WHERE command_id=request_id)",
        &[aged],
    )?;
    Ok(())
}

/// Override row for one tree in `home_session_override`.
#[derive(Clone, Debug, Default)]
pub(super) struct SessionOverride {
    pub(super) title: Option<String>,
    pub(super) title_set: bool,
    pub(super) archived: bool,
}

/// Result of a session rename, archive, or delete mutation.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LifecycleResult {
    /// Title override updated.
    Renamed {
        /// Owning Tree id.
        tree_id: String,
        /// Full product session id.
        session: String,
        /// Effective title after applying or clearing the override.
        title: Option<String>,
    },
    /// Archive flag updated.
    ArchiveUpdated {
        /// Owning Tree id.
        tree_id: String,
        /// Full product session id.
        session: String,
        /// Authoritative archive state.
        archived: bool,
    },
    /// Session tombstoned in Home.
    Deleted {
        /// Owning Tree id.
        tree_id: String,
        /// Full product session id.
        session: String,
    },
    /// No non-deleted session with that id exists.
    UnknownSession,
    /// Session has pending outbox work or an active turn.
    Busy,
    /// Invalid title per `plakd_wire_types::wire::validate_title`.
    InvalidTitle {
        /// Exact validation failure kind.
        reason: InvalidTitleKind,
    },
    /// Invalid parameters.
    Malformed,
}

/// One settled turn's usage recorded by a Line.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UsageEvent {
    /// Idempotent event identity (`<line_id>:<turn_id>`).
    pub id: String,
    /// Account name (for example `openai`, `claude`, `openrouter`).
    pub account: String,
    /// Unix milliseconds when the turn committed.
    pub recorded_at: i64,
    /// Provider-reported input tokens.
    pub input_tokens: u64,
    /// Provider-reported output tokens.
    pub output_tokens: u64,
    /// Provider-reported reasoning tokens.
    pub reasoning_tokens: u64,
    /// Provider-reported cached input tokens.
    pub cached_input_tokens: u64,
    /// Provider-reported cache-write tokens.
    pub cache_write_tokens: u64,
    /// Number of model calls during the turn.
    pub model_calls: u64,
    /// Optional provider-reported cost in micro-USD.
    #[serde(default)]
    pub cost_micros: Option<u64>,
}

/// Aggregated recorded usage for one account in one time window.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct AccountUsageTotals {
    /// Completed turns recorded in this window.
    pub turns: u64,
    /// Total model calls across recorded turns.
    pub model_calls: u64,
    /// Total input tokens.
    pub input_tokens: u64,
    /// Total output tokens.
    pub output_tokens: u64,
    /// Total reasoning tokens.
    pub reasoning_tokens: u64,
    /// Total cached input tokens.
    pub cached_input_tokens: u64,
    /// Total cache-write tokens.
    pub cache_write_tokens: u64,
    /// Total reported cost in micro-USD, when any turn reported cost.
    pub cost_micros: Option<u64>,
    /// How many turns reported cost; with fewer than `turns` the total is a
    /// lower bound.
    #[serde(default)]
    pub costed_turns: u64,
}

/// Per-window recorded usage rollups exposed in `/api/gateway/status`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct UsageRollups {
    /// Rolling 24-hour totals per account.
    #[serde(rename = "24h")]
    pub h24: BTreeMap<String, AccountUsageTotals>,
    /// Rolling 7-day totals per account.
    #[serde(rename = "7d")]
    pub d7: BTreeMap<String, AccountUsageTotals>,
    /// Rolling 30-day totals per account.
    #[serde(rename = "30d")]
    pub d30: BTreeMap<String, AccountUsageTotals>,
}

mod base64_bytes {
    use base64::Engine as _;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        serializer.serialize_str(&encoded)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let encoded = String::deserialize(deserializer)?;
        base64::engine::general_purpose::STANDARD
            .decode(encoded.as_bytes())
            .map_err(serde::de::Error::custom)
    }
}

/// One reassembled image stored for a submitted command (base64-encoded on JSON).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct StoredImage {
    /// Display filename from the client.
    pub name: String,
    /// Validated MIME media type.
    pub media_type: String,
    /// Raw encoded image bytes (serialized as standard base64 on JSON).
    #[serde(with = "base64_bytes")]
    pub bytes: Vec<u8>,
}

/// Deterministic content digest over staged images for replay fencing.
#[must_use]
pub fn images_digest(images: &[StagedImageInput]) -> Option<String> {
    if images.is_empty() {
        return None;
    }
    let mut parts = Vec::with_capacity(images.len() * 3 + 1);
    parts.push("images".to_owned());
    for image in images {
        parts.push(image.name.clone());
        parts.push(image.media_type.clone());
        parts.push(base64::engine::general_purpose::STANDARD.encode(&image.bytes));
    }
    let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
    Some(crate::hosted::sessions::digest_parts(&refs))
}

fn valid_account_name(account: &str) -> bool {
    !account.is_empty()
        && account.len() <= 64
        && account
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'/' | b'.'))
}

/// One validated image payload passed into `stage_command_images`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StagedImageInput {
    /// Display filename from the client.
    pub name: String,
    /// Declared MIME media type (validated against magic bytes).
    pub media_type: String,
    /// Raw encoded image bytes.
    pub bytes: Vec<u8>,
}

/// Validate a declared image media type and sniff its magic bytes.
#[must_use]
pub fn valid_image_bytes(media_type: &str, bytes: &[u8]) -> bool {
    if bytes.is_empty() || bytes.len() > MAX_IMAGE_BYTES {
        return false;
    }
    match media_type {
        "image/png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/jpeg" => bytes.len() >= 3 && bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/gif" => bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a"),
        "image/webp" => bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        _ => false,
    }
}

impl<S: Sql> HomeTransaction<'_, S> {
    pub(super) fn session_override(&self, tree_id: &str) -> Result<Option<SessionOverride>> {
        let key = format!("tree:{tree_id}");
        Ok(self.object.sql().optional(
            concat!(
                "SELECT title,",
                sql_i64!("title_set"),
                ",",
                sql_i64!("archived"),
                " FROM home_session_override WHERE tree=?1"
            ),
            &[Text(&key)],
            |row| {
                let title = if row.is_null(0)? {
                    None
                } else {
                    Some(row.text(0)?.to_owned())
                };
                Ok(SessionOverride {
                    title,
                    title_set: row.i64(1)? != 0,
                    archived: row.i64(2)? != 0,
                })
            },
        )?)
    }

    /// Resolve a non-deleted session id to its `(tree_key, tree_id, body)`.
    pub fn find_session(&self, session: &str) -> Result<Option<(String, String, Value)>> {
        if session.is_empty() || session.len() > 128 {
            return Ok(None);
        }
        let mut found = None;
        self.object.sql().visit(
            "SELECT tree,row FROM home_directory WHERE row IS NOT NULL AND json_extract(row,'$.session')=?1 LIMIT 1",
            &[Text(session)],
            |row| {
                let tree = row.text(0)?;
                let raw = row.text(1)?;
                if let Ok(value) = serde_json::from_str::<Value>(raw)
                    && let Some(tree_id) = tree.strip_prefix("tree:")
                {
                    found = Some((tree.to_owned(), tree_id.to_owned(), value));
                }
                Ok(())
            },
        )?;
        Ok(found)
    }

    /// Set or clear a user title override for a session.
    pub fn rename_session(
        &self,
        session: &str,
        title: Option<&str>,
        now: i64,
    ) -> Result<LifecycleResult> {
        let normalized = match title {
            None => None,
            Some(raw) => match validate_title(raw) {
                Ok(()) => Some(raw.to_owned()),
                Err(reason) => return Ok(LifecycleResult::InvalidTitle { reason }),
            },
        };
        let Some((tree_key, tree_id, body)) = self.find_session(session)? else {
            return Ok(LifecycleResult::UnknownSession);
        };
        let existing = self.session_override(&tree_id)?.unwrap_or_default();
        let (title_set, stored_title) = match normalized {
            Some(value) => (1i64, Some(value)),
            None => (0i64, None),
        };
        self.object.sql().run(
            "INSERT INTO home_session_override(tree,title,title_set,archived,deleted,updated_at)
             VALUES(?1,?2,?3,?4,0,?5)
             ON CONFLICT(tree) DO UPDATE SET
               title=excluded.title,
               title_set=excluded.title_set,
               updated_at=excluded.updated_at",
            &[
                Text(&tree_key),
                stored_title.as_deref().map_or(Null, Text),
                I64(title_set),
                I64(i64::from(existing.archived)),
                I64(!now),
            ],
        )?;
        let effective = if title_set != 0 {
            stored_title
        } else {
            body.get("title").and_then(Value::as_str).map(str::to_owned)
        };
        Ok(LifecycleResult::Renamed {
            tree_id,
            session: session.to_owned(),
            title: effective,
        })
    }

    /// Set or clear the archived flag for a session.
    pub fn archive_session(
        &self,
        session: &str,
        archived: bool,
        now: i64,
    ) -> Result<LifecycleResult> {
        let Some((tree_key, tree_id, _)) = self.find_session(session)? else {
            return Ok(LifecycleResult::UnknownSession);
        };
        let existing = self.session_override(&tree_id)?.unwrap_or_default();
        self.object.sql().run(
            "INSERT INTO home_session_override(tree,title,title_set,archived,deleted,updated_at)
             VALUES(?1,?2,?3,?4,0,?5)
             ON CONFLICT(tree) DO UPDATE SET
               archived=excluded.archived,
               updated_at=excluded.updated_at",
            &[
                Text(&tree_key),
                existing.title.as_deref().map_or(Null, Text),
                I64(i64::from(existing.title_set)),
                I64(i64::from(archived)),
                I64(!now),
            ],
        )?;
        Ok(LifecycleResult::ArchiveUpdated {
            tree_id,
            session: session.to_owned(),
            archived,
        })
    }

    /// Whether Home has any pending outbox deliveries targeting this tree.
    pub fn has_pending_tree_outbox(&self, tree_id: &str) -> Result<bool> {
        let dst = format!("tree:{tree_id}");
        let pending = self.object.sql().optional(
            // Hosted SQL refuses INTEGER cells: select a TEXT column.
            "SELECT dst FROM object_protocol_outbox WHERE dst=?1 LIMIT 1",
            &[Text(&dst)],
            |_| Ok(()),
        )?;
        Ok(pending.is_some())
    }

    // Revision 5 already reserves `deleted` on overrides. 1 fences admission
    // through ambiguous close replies; 2 survives the tombstone until both
    // remote cleanup operations acknowledge. Negative timestamps mark an
    // unpublished directory change independently of deletion.
    pub(super) fn reserve_delete(&self, tree: &str, now: i64) -> Result<bool> {
        if !self.owns_tree(tree)? || self.has_pending_tree_outbox(tree)? {
            return Ok(false);
        }
        self.object.sql().run(
            "INSERT INTO home_session_override VALUES(?1,NULL,0,0,1,?2)
             ON CONFLICT(tree) DO UPDATE SET deleted=1",
            &[Text(&format!("tree:{tree}")), I64(now)],
        )?;
        Ok(true)
    }

    pub(super) fn cancel_delete(&self, tree: &str) -> Result<()> {
        self.object.sql().run(
            "UPDATE home_session_override SET deleted=0 WHERE tree=?1 AND deleted=1",
            &[Text(&format!("tree:{tree}"))],
        )?;
        Ok(())
    }

    pub(super) fn finish_cleanup(&self, tree: &str) -> Result<()> {
        self.object.sql().run(
            "DELETE FROM home_session_override WHERE tree=?1 AND deleted=2",
            &[Text(&format!("tree:{tree}"))],
        )?;
        Ok(())
    }

    // Rename and archive commit the complemented timestamp until watchers
    // have been notified. This also represents a pending change at time zero.
    pub(super) fn published(&self, tree: &str) -> Result<()> {
        self.object.sql().run("UPDATE home_session_override SET updated_at=~updated_at WHERE tree=?1 AND updated_at<0", &[Text(&format!("tree:{tree}"))])?;
        Ok(())
    }

    pub(super) fn lifecycle_work(&self) -> Result<Vec<(String, Option<String>, bool)>> {
        let mut work = Vec::new();
        self.object.sql().visit(
            "SELECT substr(o.tree,6),json_extract(d.row,'$.session'),CAST(o.deleted AS TEXT)
             FROM home_session_override o JOIN home_directory d ON d.tree=o.tree
             WHERE o.deleted<>0 OR o.updated_at<0 LIMIT 32",
            &[],
            |row| {
                work.push((
                    row.text(0)?.to_owned(),
                    if row.is_null(1)? {
                        None
                    } else {
                        Some(row.text(1)?.to_owned())
                    },
                    row.text(2)? != "0",
                ));
                Ok(())
            },
        )?;
        Ok(work)
    }

    /// Tombstone a session in Home so it disappears from the directory and
    /// refuses future access, and forget the rows only a live session needs.
    pub fn delete_session(&self, session: &str, now: i64) -> Result<LifecycleResult> {
        let Some((tree_key, tree_id, _)) = self.find_session(session)? else {
            return Ok(LifecycleResult::UnknownSession);
        };
        if self.owns_tree(&tree_id)? && !self.reserve_delete(&tree_id, now)? {
            return Ok(LifecycleResult::Busy);
        }
        purge_tree(self.object.sql(), &tree_key)?;
        self.delete_history(&tree_key)?;
        prune_controls(self.object.sql(), now)?;
        Ok(LifecycleResult::Deleted {
            tree_id,
            session: session.to_owned(),
        })
    }

    /// Admission closes before the remote close, but a busy tree can still
    /// project history until the tombstone commits.
    pub(super) fn tree_deleted(&self, tree_id: &str) -> Result<bool> {
        Ok(self
            .object
            .sql()
            .optional(
                "SELECT tree FROM home_directory WHERE tree=?1 AND row IS NULL
                 UNION ALL SELECT tree FROM home_session_override WHERE tree=?1 AND deleted<>0 LIMIT 1",
                &[Text(&format!("tree:{tree_id}"))],
                |_| Ok(()),
            )?
            .is_some())
    }

    pub(super) fn tombstoned(&self, tree: &str) -> Result<bool> {
        Ok(self
            .object
            .sql()
            .optional(
                "SELECT tree FROM home_directory WHERE tree=?1 AND row IS NULL",
                &[Text(tree)],
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Whether the directory has had `tree_id`'s row. A deleted session keeps
    /// one, its tombstone.
    pub(super) fn listed(&self, tree_id: &str) -> Result<bool> {
        Ok(self
            .object
            .sql()
            .optional(
                "SELECT tree FROM home_directory WHERE tree=?1",
                &[Text(&format!("tree:{tree_id}"))],
                |_| Ok(()),
            )?
            .is_some())
    }

    /// Prunes aged rows that writes would otherwise prune only when they
    /// happen: settled control requests past their replay window and staged
    /// image blobs past their retention.
    pub fn sweep(&self, now: i64) -> Result<()> {
        let tx = self.object.sql();
        reconcile_images(tx)?;
        prune_controls(tx, now)?;
        // Give refusals stored before timestamps a full replay window from
        // the first sweep. Created and pending sessions retain their IDs.
        tx.run(
            "UPDATE home_new_session SET result=json_set(result,'$.settled_at',?1)
             WHERE json_extract(result,'$.kind')='refused' AND json_extract(result,'$.settled_at') IS NULL",
            &[I64(now)],
        )?;
        if tx.run(
            "DELETE FROM home_new_session WHERE json_extract(result,'$.kind')='refused'
             AND json_extract(result,'$.settled_at')<?1",
            &[I64(now.saturating_sub(CONTROL_REPLAY_MS))],
        )? > 0
        {
            prune_settings(tx)?;
        }
        tx.run(
            "DELETE FROM home_blob WHERE created_at < ?1 AND NOT EXISTS
             (SELECT 1 FROM home_stop_session WHERE request_id=command_id)",
            &[I64(now.saturating_sub(BLOB_RETENTION_MS))],
        )?;
        Ok(())
    }

    /// Record one settled turn's usage idempotently and prune aged events.
    pub fn record_usage(&self, event: &UsageEvent, now: i64) -> Result<bool> {
        if event.id.is_empty()
            || event.id.len() > 128
            || !valid_account_name(&event.account)
            || event.recorded_at <= 0
        {
            return Ok(false);
        }
        let to_i64 = |v: u64| i64::try_from(v).map_err(|_| Error::CounterExhausted);
        let cost = event.cost_micros.map(to_i64).transpose()?;
        let tx = self.object.sql();
        let inserted = tx.run(
            "INSERT OR IGNORE INTO home_usage_event
             (id,account,recorded_at,input_tokens,output_tokens,reasoning_tokens,
              cached_input_tokens,cache_write_tokens,model_calls,cost_micros)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            &[
                Text(&event.id),
                Text(&event.account),
                I64(event.recorded_at),
                I64(to_i64(event.input_tokens)?),
                I64(to_i64(event.output_tokens)?),
                I64(to_i64(event.reasoning_tokens)?),
                I64(to_i64(event.cached_input_tokens)?),
                I64(to_i64(event.cache_write_tokens)?),
                I64(to_i64(event.model_calls)?),
                cost.map_or(Null, I64),
            ],
        )?;
        let cutoff = now.saturating_sub(USAGE_RETENTION_MS);
        tx.run(
            "DELETE FROM home_usage_event WHERE recorded_at < ?1",
            &[I64(cutoff)],
        )?;
        tx.run(
            "DELETE FROM home_usage_event WHERE id IN (
                SELECT id FROM home_usage_event ORDER BY recorded_at DESC LIMIT -1 OFFSET ?1
             )",
            &[I64(USAGE_MAX_ROWS)],
        )?;
        Ok(inserted > 0)
    }

    /// Aggregate recorded token and cost totals per account across 24h, 7d, and 30d.
    pub fn usage_rollups(&self, now: i64) -> Result<UsageRollups> {
        let mut rollups = UsageRollups::default();
        let c24 = now.saturating_sub(WINDOW_24H_MS);
        let c7 = now.saturating_sub(WINDOW_7D_MS);
        let c30 = now.saturating_sub(WINDOW_30D_MS);
        self.object.sql().visit(
            concat!(
                "SELECT account,",
                sql_i64!("recorded_at"),
                ",",
                sql_i64!("input_tokens"),
                ",",
                sql_i64!("output_tokens"),
                ",",
                sql_i64!("reasoning_tokens"),
                ",",
                sql_i64!("cached_input_tokens"),
                ",",
                sql_i64!("cache_write_tokens"),
                ",",
                sql_i64!("model_calls"),
                ",",
                sql_i64!("cost_micros"),
                " FROM home_usage_event WHERE recorded_at >= ?1"
            ),
            &[I64(c30)],
            |row| {
                let account = row.text(0)?.to_owned();
                let at = row.i64(1)?;
                let input = row.i64(2)?.max(0).unsigned_abs();
                let output = row.i64(3)?.max(0).unsigned_abs();
                let reasoning = row.i64(4)?.max(0).unsigned_abs();
                let cached = row.i64(5)?.max(0).unsigned_abs();
                let cache_write = row.i64(6)?.max(0).unsigned_abs();
                let calls = row.i64(7)?.max(0).unsigned_abs();
                let cost = if row.is_null(8)? {
                    None
                } else {
                    Some(row.i64(8)?.max(0).unsigned_abs())
                };
                let add = |map: &mut BTreeMap<String, AccountUsageTotals>| {
                    let entry = map.entry(account.clone()).or_default();
                    entry.turns = entry.turns.saturating_add(1);
                    entry.model_calls = entry.model_calls.saturating_add(calls);
                    entry.input_tokens = entry.input_tokens.saturating_add(input);
                    entry.output_tokens = entry.output_tokens.saturating_add(output);
                    entry.reasoning_tokens = entry.reasoning_tokens.saturating_add(reasoning);
                    entry.cached_input_tokens = entry.cached_input_tokens.saturating_add(cached);
                    entry.cache_write_tokens = entry.cache_write_tokens.saturating_add(cache_write);
                    if let Some(micros) = cost {
                        entry.cost_micros =
                            Some(entry.cost_micros.unwrap_or(0).saturating_add(micros));
                        entry.costed_turns = entry.costed_turns.saturating_add(1);
                    }
                };
                add(&mut rollups.d30);
                if at >= c7 {
                    add(&mut rollups.d7);
                }
                if at >= c24 {
                    add(&mut rollups.h24);
                }
                Ok(())
            },
        )?;
        Ok(rollups)
    }

    /// Store validated image attachments for a submitted command, chunked under DO's 2 MiB cell limit.
    /// Refuses if rows for `command_id` already exist so retries can never mix chunks across uploads.
    pub fn stage_command_images(
        &self,
        command_id: &str,
        images: &[StagedImageInput],
        now: i64,
    ) -> Result<bool> {
        self.stage_command_images_inner(command_id, images, now, true)
    }

    pub(super) fn stage_command_images_for_submit(
        &self,
        command_id: &str,
        images: &[StagedImageInput],
        now: i64,
    ) -> Result<bool> {
        self.stage_command_images_inner(command_id, images, now, false)
    }

    fn stage_command_images_inner(
        &self,
        command_id: &str,
        images: &[StagedImageInput],
        now: i64,
        mark_standalone: bool,
    ) -> Result<bool> {
        if command_id.is_empty()
            || command_id.len() > 128
            || images.is_empty()
            || images.len() > MAX_IMAGES_PER_SUBMIT
        {
            return Ok(false);
        }
        let mut incoming_bytes: i64 = 0;
        for image in images {
            if image.name.len() > 256 || !valid_image_bytes(&image.media_type, &image.bytes) {
                return Ok(false);
            }
            incoming_bytes = incoming_bytes.saturating_add(
                i64::try_from(image.bytes.len()).map_err(|_| Error::CounterExhausted)?,
            );
        }
        let tx = self.object.sql();
        reconcile_images(tx)?;
        let cutoff = now.saturating_sub(BLOB_RETENTION_MS);
        tx.run(
            "DELETE FROM home_blob WHERE created_at < ?1 AND NOT EXISTS
             (SELECT 1 FROM home_stop_session WHERE request_id=command_id)",
            &[I64(cutoff)],
        )?;
        if tx
            .optional(
                "SELECT command_id FROM home_blob WHERE command_id=?1 LIMIT 1",
                &[Text(command_id)],
                |_| Ok(()),
            )?
            .is_some()
        {
            return Ok(false);
        }
        let current_bytes = tx
            .optional(
                concat!(
                    "SELECT ",
                    sql_i64!("COALESCE(SUM(length(data)),0)"),
                    " FROM home_blob"
                ),
                &[],
                |row| row.i64(0),
            )?
            .unwrap_or(0);
        if current_bytes.saturating_add(incoming_bytes) > BLOB_TOTAL_BUDGET {
            return Ok(false);
        }
        if mark_standalone {
            // Mark standalone staging with a 0-byte sentinel (`ord = -1`,
            // `chunk_idx = -1`) so a subsequent `Home::open` does not mistake
            // an unsubmitted upload for a legacy held blob.
            tx.run(
                "INSERT INTO home_blob
                 (command_id,ord,name,media_type,chunk_idx,created_at,data)
                 VALUES(?1,-1,'','',-1,?2,?3)",
                &[Text(command_id), I64(now), Blob(&[])],
            )?;
        }
        for (ord, image) in images.iter().enumerate() {
            let ord_i64 = i64::try_from(ord).map_err(|_| Error::CounterExhausted)?;
            for (chunk_idx, chunk) in image.bytes.chunks(BLOB_CHUNK_BYTES).enumerate() {
                let idx_i64 = i64::try_from(chunk_idx).map_err(|_| Error::CounterExhausted)?;
                tx.run(
                    "INSERT INTO home_blob
                     (command_id,ord,name,media_type,chunk_idx,created_at,data)
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    &[
                        Text(command_id),
                        I64(ord_i64),
                        Text(&image.name),
                        Text(&image.media_type),
                        I64(idx_i64),
                        I64(now),
                        Blob(chunk),
                    ],
                )?;
            }
        }
        Ok(true)
    }

    /// Remove staged image blobs for a settled or rejected command so the global budget is reclaimed.
    pub fn delete_command_images(&self, command_id: &str) -> Result<()> {
        if command_id.is_empty() || command_id.len() > 128 {
            return Ok(());
        }
        self.object.sql().run(
            "DELETE FROM home_blob WHERE command_id=?1",
            &[Text(command_id)],
        )?;
        Ok(())
    }

    /// Reassemble all staged images for a command, in attachment order.
    pub fn read_command_images(&self, command_id: &str) -> Result<Vec<StoredImage>> {
        if command_id.is_empty() || command_id.len() > 128 {
            return Ok(Vec::new());
        }
        let mut by_ord: BTreeMap<i64, StoredImage> = BTreeMap::new();
        self.object.sql().visit(
            concat!(
                "SELECT ",
                sql_i64!("ord"),
                ",name,media_type,data FROM home_blob WHERE command_id=?1 AND ord>=0 ORDER BY ord ASC, chunk_idx ASC"
            ),
            &[Text(command_id)],
            |row| {
                let ord = row.i64(0)?;
                let name = row.text(1)?;
                let media_type = row.text(2)?;
                let data = row.blob(3)?;
                let entry = by_ord.entry(ord).or_insert_with(|| StoredImage {
                    name: name.to_owned(),
                    media_type: media_type.to_owned(),
                    bytes: Vec::new(),
                });
                entry.bytes.extend_from_slice(data);
                Ok(())
            },
        )?;
        Ok(by_ord.into_values().collect())
    }
}
