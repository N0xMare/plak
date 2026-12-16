//! Durable state and admission for the hosted home.

mod diagnostics;
mod export;
mod history;
mod lifecycle;
mod mcp;
mod sessions;
mod settings;
/// Portable v14 session dispatch for the hosted browser transport.
pub mod wire;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::sql::Bind::{Text, U64};
use super::sql::{Database, SchemaStep, Sql, admit_in};
use super::tree::TreeProjection;
use super::{Error, Object, ObjectTransaction, Result, RevisionCodec, Stream};

pub use diagnostics::{HomeDiagnostics, RunnerDiagnostics, SessionDiagnostics};
pub use export::{DocumentRefusal, SessionExport, stage_key};
pub use history::{
    ALLOWED_RELATIONS, HistoryBatch, HistoryEntry, HistoryRole, HistoryToolCall, HistoryToolReply,
    MAX_OUTPUT_BYTES, MAX_QUERY_BYTES, MAX_QUERY_ROWS, admit_query,
};
pub use lifecycle::{
    AccountUsageTotals, BLOB_CHUNK_BYTES, LifecycleResult, MAX_IMAGE_BYTES, MAX_IMAGES_PER_SUBMIT,
    StagedImageInput, StoredImage, UsageEvent, UsageRollups, valid_image_bytes,
};
pub use mcp::{
    MAX_MCP_LISTING_BYTES, MAX_MCP_LISTINGS, MCP_FAILURE_TTL_MS, MCP_LISTING_TTL_MS,
    McpListingEntry, McpListingReport,
};
pub use sessions::{
    CloseNode, ForkSession, NewSession, SessionCreation, SessionStop, StopSession, SubmitMode,
    SubmitSession,
};
pub use settings::{
    PairingChange, PairingProof, RunnerPin, SettingsSnapshot, SettingsUpdate, SocketRegistry,
};

const KEY: &str = "home";
/// Revision 2 adds session lifecycle overrides, usage events and staged
/// image blobs; revision 3 adds the session history, its full-text index and
/// the read-only views of `sessions_query`; revision 4 records when a control
/// request settled, so settled replay fences age out; revision 5 keeps the
/// lines' MCP tool listings. Earlier stores migrate in place.
const WRITE_REVISION: u64 = 5;
const READABLE_REVISION: u64 = 5;
const CODEC: RevisionCodec = RevisionCodec::initial(1);
const SCHEMA: &[(&str, &str)] = &[
    (
        "home_identity",
        "CREATE TABLE home_identity(singleton INTEGER PRIMARY KEY CHECK(singleton=1), id TEXT NOT NULL)",
    ),
    (
        "home_settings",
        "CREATE TABLE home_settings(revision BLOB PRIMARY KEY, document TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_runner_pin",
        "CREATE TABLE home_runner_pin(name TEXT PRIMARY KEY, machine TEXT NOT NULL UNIQUE, pin TEXT NOT NULL) WITHOUT ROWID",
    ),
    (
        "home_directory",
        "CREATE TABLE home_directory(tree TEXT PRIMARY KEY, revision BLOB NOT NULL, row TEXT) WITHOUT ROWID",
    ),
    (
        "home_new_session",
        "CREATE TABLE home_new_session(request_id TEXT PRIMARY KEY, request TEXT NOT NULL,
         tree_id TEXT NOT NULL UNIQUE, settings_revision BLOB NOT NULL, result TEXT) WITHOUT ROWID",
    ),
    (
        "home_stop_session",
        "CREATE TABLE home_stop_session(request_id TEXT PRIMARY KEY, request TEXT NOT NULL,
         result TEXT) WITHOUT ROWID",
    ),
];

/// A directory projection sent by a Tree object. A missing row is a tombstone,
/// whose revision still fences delayed updates.
pub type DirectoryProjection = TreeProjection<Option<Value>>;

/// Result of a latest-wins publication.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectionResult {
    /// Installed a new row or tombstone.
    Applied,
    /// The stored row already has this revision or a newer one.
    Unchanged,
    /// The sender uses a newer protocol.
    RetryLater,
}

/// Verified identity, passed as a private Worker RPC argument, never as headers.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IngressIdentity {
    /// Verified Access principal.
    pub principal: String,
    /// Verified expiration in Unix seconds.
    pub exp: i64,
}

impl IngressIdentity {
    /// The owner comes from the deployment binding, not the settings allowlist.
    #[must_use]
    pub fn is_owner(&self, owner: &str, now_ms: i64) -> bool {
        !owner.is_empty() && self.principal == owner && self.valid_at(now_ms)
    }

    fn valid_at(&self, now_ms: i64) -> bool {
        !self.principal.is_empty() && now_ms.div_euclid(1_000) < self.exp
    }
}

/// One admission per Home activation. SQL is authoritative across resets.
pub struct Home {
    object: Object,
    id: String,
    schema_revision: u64,
}

impl Home {
    /// Admit the Home store and attach the protocol kernel under that one
    /// admission. A fresh store uses the supplied random UUID; a reopened
    /// store keeps its existing identity and recovers its timers.
    pub fn open(database: &impl Database, candidate_id: &str, now: i64) -> Result<Self> {
        database.transaction(|tx| {
            let admission = admit_in(tx, KEY, WRITE_REVISION, READABLE_REVISION, |tx, step| {
                Object::schema(tx, step)?;
                match step {
                    SchemaStep::Create(revision) => {
                        for (_, ddl) in tables(revision)? {
                            tx.run(ddl, &[])?;
                        }
                        if revision >= 2 {
                            for ddl in lifecycle::V2_INDEXES {
                                tx.run(ddl, &[])?;
                            }
                        }
                        if revision >= 3 {
                            migrate_to_3(tx)?;
                        }
                        if revision >= 4 {
                            for ddl in lifecycle::V4_INDEXES {
                                tx.run(ddl, &[])?;
                            }
                        }
                        tx.run(
                            "INSERT INTO home_identity VALUES(1,?1)",
                            &[Text(candidate_id)],
                        )?;
                    }
                    SchemaStep::MigrateTo(2) => {
                        for (_, ddl) in lifecycle::V2_SCHEMA {
                            tx.run(ddl, &[])?;
                        }
                        for ddl in lifecycle::V2_INDEXES {
                            tx.run(ddl, &[])?;
                        }
                    }
                    SchemaStep::MigrateTo(3) => {
                        for (_, ddl) in history::V3_SCHEMA {
                            tx.run(ddl, &[])?;
                        }
                        migrate_to_3(tx)?;
                    }
                    SchemaStep::MigrateTo(4) => lifecycle::migrate_to_4(tx, now)?,
                    SchemaStep::MigrateTo(5) => {
                        for (_, ddl) in mcp::V5_SCHEMA {
                            tx.run(ddl, &[])?;
                        }
                    }
                    SchemaStep::Validate(revision) => validate_schema(tx, revision)?,
                    SchemaStep::MigrateTo(_) => {
                        return Err(Error::Protocol("unsupported home schema migration"));
                    }
                }
                Ok(())
            })?;
            let id = tx
                .optional(
                    "SELECT id FROM home_identity WHERE singleton=1",
                    &[],
                    |row| Ok(row.text(0)?.to_owned()),
                )?
                .ok_or(Error::Protocol("missing home identity"))?;
            if id.is_empty() {
                return Err(Error::Protocol("empty home identity"));
            }
            let schema_revision = admission.schema_revision();
            let object = Object::attach(tx, KEY.to_owned(), admission, CODEC, now)?;
            Ok(Self {
                object,
                id,
                schema_revision,
            })
        })
    }

    /// Stable runner-consent home identity.
    pub fn id(&self) -> &str {
        &self.id
    }

    /// Durable generation of this activation.
    pub const fn generation(&self) -> u64 {
        self.object.generation()
    }

    /// Admitted Home storage revision, independent of the object wire codec.
    pub const fn schema_revision(&self) -> u64 {
        self.schema_revision
    }

    /// Bind reads and writes to the current admission and a local transaction.
    pub fn bind<'a, S: Sql>(&'a self, tx: &'a S) -> Result<HomeTransaction<'a, S>> {
        Ok(HomeTransaction {
            home_id: self.id(),
            object: self.object.bind(tx)?,
        })
    }
}

/// Revision 3's indexes and views, after its tables.
fn migrate_to_3(tx: &impl Sql) -> Result<()> {
    for ddl in history::V3_INDEXES {
        tx.run(ddl, &[])?;
    }
    for (_, ddl) in history::V3_VIEWS {
        tx.run(ddl, &[])?;
    }
    Ok(())
}

fn tables(revision: u64) -> Result<impl Iterator<Item = &'static (&'static str, &'static str)>> {
    if !(1..=WRITE_REVISION).contains(&revision) {
        return Err(Error::Protocol("unsupported home schema"));
    }
    // Each revision's added tables, kept from that revision on.
    let since = |added: u64, tables: &'static [(&'static str, &'static str)]| {
        if revision >= added { tables } else { &[] }
    };
    let (v2, v3, v4, v5) = (
        since(2, lifecycle::V2_SCHEMA),
        since(3, history::V3_SCHEMA),
        since(4, lifecycle::V4_SCHEMA),
        since(5, mcp::V5_SCHEMA),
    );
    // Revision 4 altered a revision-1 table in place.
    Ok(SCHEMA
        .iter()
        .map(move |table| match table.0 {
            "home_stop_session" if revision >= 4 => &lifecycle::V4_STOP_SESSION,
            _ => table,
        })
        .chain(v2)
        .chain(v3)
        .chain(v4)
        .chain(v5))
}

fn views(revision: u64) -> &'static [(&'static str, &'static str)] {
    if revision >= 3 {
        history::V3_VIEWS
    } else {
        &[]
    }
}

fn validate_schema(tx: &impl Sql, revision: u64) -> Result<()> {
    let expected: Vec<_> = tables(revision)?.collect();
    for (name, ddl) in expected.iter().copied().chain(views(revision)) {
        if tx.optional(
            "SELECT sql FROM sqlite_schema WHERE name=?1",
            &[Text(name)],
            |row| Ok(row.text(0)? == *ddl),
        )? != Some(true)
        {
            return Err(Error::Protocol("unexpected home schema"));
        }
    }
    tx.visit(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name<>'cloud_admission'
         AND substr(name,1,7)<>'sqlite_' AND substr(name,1,4)<>'_cf_'",
        &[],
        |row| {
            let name = row.text(0)?;
            // FTS5 keeps its index in shadow tables named after the table.
            if expected.iter().any(|(table, _)| *table == name)
                || Object::tables().any(|table| table == name)
                || (revision >= 3 && name.starts_with("home_history_fts_"))
            {
                Ok(())
            } else {
                Err(super::sql::Error::Admission)
            }
        },
    )?;
    Ok(())
}

/// A Home operation within a single SQL transaction.
pub struct HomeTransaction<'a, S: Sql> {
    home_id: &'a str,
    object: ObjectTransaction<'a, S>,
}

impl<S: Sql> HomeTransaction<'_, S> {
    /// Reconcile the socket expiry timer with the hibernating socket registry.
    /// The binding calls this after admission or after sweeping or changing
    /// that registry. An interrupted sweep can safely close the same sockets
    /// on the next alarm and derive the timer again.
    pub fn schedule_socket_expiry(&self, deadline: Option<i64>) -> Result<Option<i64>> {
        use super::LocalTimerKind;
        const KEY: &str = "browser";
        if let Some(deadline) = deadline {
            self.object
                .set_timer(LocalTimerKind::SocketExpiry, KEY, deadline)?;
        } else {
            self.object
                .cancel_timer(LocalTimerKind::SocketExpiry, KEY)?;
        }
        self.object.next_alarm()
    }

    /// Protocol timers and delivery state for the platform alarm adapter.
    pub fn protocol(&self) -> &ObjectTransaction<'_, S> {
        &self.object
    }

    /// Install an updated row or tombstone, without requiring contiguous revisions.
    pub fn project_directory(&self, projection: &DirectoryProjection) -> Result<ProjectionResult> {
        let stream = &projection.stream;
        if stream.dst != KEY || stream.src.strip_prefix("tree:").is_none_or(str::is_empty) {
            return Err(Error::Protocol("misrouted directory projection"));
        }
        if projection.proto > CODEC.newest() {
            return Ok(ProjectionResult::RetryLater);
        }
        if !CODEC.reads(projection.proto) {
            return Err(Error::WireRevision(projection.proto));
        }
        let row = projection
            .body
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let changed = self.object.sql().run(
            "INSERT INTO home_directory VALUES(?1,?2,?3)
             ON CONFLICT(tree) DO UPDATE SET revision=excluded.revision,row=excluded.row
             WHERE excluded.revision > home_directory.revision",
            &[
                Text(&stream.src),
                U64(projection.revision),
                row.as_deref().map_or(super::sql::Bind::Null, Text),
            ],
        )?;
        Ok(if changed == 0 {
            ProjectionResult::Unchanged
        } else {
            ProjectionResult::Applied
        })
    }

    /// Current rows for W15 directory reads. Tombstones, including deleted sessions, are not visible.
    pub fn directory(&self) -> Result<Vec<DirectoryProjection>> {
        let overrides = self.load_overrides()?;
        let mut rows = Vec::new();
        self.object.sql().visit(
            "SELECT tree,revision,row FROM home_directory WHERE row IS NOT NULL ORDER BY tree",
            &[],
            |row| {
                rows.push((
                    row.text(0)?.to_owned(),
                    row.u64(1)?,
                    row.text(2)?.to_owned(),
                ));
                Ok(())
            },
        )?;
        let mut out = Vec::with_capacity(rows.len());
        let mut defaults = BTreeMap::new();
        for (src, revision, row) in rows {
            let ov = overrides.get(&src);
            let mut body: Value = serde_json::from_str(&row)?;
            if let Some(object) = body.as_object_mut()
                && let Some(name) = self.created_profile(
                    &src,
                    object.get("profile").is_none_or(Value::is_null),
                    &mut defaults,
                )?
            {
                object.insert("profile".to_owned(), Value::String(name));
            }
            if let (Some(ov), Some(object)) = (ov, body.as_object_mut()) {
                if ov.title_set {
                    object.insert(
                        "title".to_owned(),
                        ov.title
                            .as_ref()
                            .map_or(Value::Null, |title| Value::String(title.clone())),
                    );
                }
                if ov.archived {
                    object.insert("archived".to_owned(), Value::Bool(true));
                }
            }
            out.push(DirectoryProjection {
                proto: CODEC.writes(),
                stream: Stream {
                    src,
                    dst: KEY.to_owned(),
                },
                revision,
                body: Some(body),
            });
        }
        Ok(out)
    }

    /// The name a session's row takes from Home's record of its creation,
    /// when that record decides it. A creation that named a root template
    /// names that template, which trees created before this recorded as the
    /// default's name. A tree that recorded no name although it was created
    /// from the default (`unnamed`) names that default's name in the
    /// settings revision the creation pinned, which Home keeps while the
    /// session lives. `names` holds each revision's answer for one
    /// directory read.
    fn created_profile(
        &self,
        tree_key: &str,
        unnamed: bool,
        names: &mut BTreeMap<u64, Option<String>>,
    ) -> Result<Option<String>> {
        let Some(tree_id) = tree_key.strip_prefix("tree:") else {
            return Ok(None);
        };
        let Some((revision, profile, template)) = self.object.sql().optional(
            "SELECT settings_revision,json_extract(request,'$[1].profile'),
                    json_extract(request,'$[1].template')
             FROM home_new_session WHERE tree_id=?1",
            &[Text(tree_id)],
            |row| {
                Ok((
                    row.u64(0)?,
                    !row.is_null(1)?,
                    if row.is_null(2)? {
                        None
                    } else {
                        Some(row.text(2)?.to_owned())
                    },
                ))
            },
        )?
        else {
            return Ok(None);
        };
        if template.is_some() {
            return Ok(template);
        }
        if profile || !unnamed {
            return Ok(None);
        }
        if let Some(name) = names.get(&revision) {
            return Ok(name.clone());
        }
        let name = self.settings_at(revision)?.and_then(|settings| {
            crate::hosted::line_settings::default_profile_name(&settings).map(str::to_owned)
        });
        names.insert(revision, name.clone());
        Ok(name)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
