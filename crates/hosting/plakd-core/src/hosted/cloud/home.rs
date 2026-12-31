//! Durable state and admission for the hosted home.

pub mod actor;
mod diagnostics;
mod export;
mod history;
mod lifecycle;
mod mcp;
mod projects;
mod sessions;
mod settings;
/// The hosted Home's protocol 14 connections.
pub mod socket;
/// Portable v14 session dispatch for the hosted browser transport.
pub mod wire;

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::redelivery::{self, RedeliveryTable};
use super::sql::Bind::{Text, U64};
use super::sql::{Database, SchemaStep, Sql, admit_in};
use super::tree::TreeProjection;
use super::{Error, Object, ObjectTransaction, Result, RevisionCodec, Stream};

pub use export::{DocumentRefusal, SessionExport, stage_key};
pub use history::{
    HistoryBatch, HistoryEntry, HistoryRole, HistoryToolCall, HistoryToolReply, MAX_QUERY_BYTES,
};
pub use lifecycle::{MAX_IMAGES_PER_SUBMIT, StagedImageInput, StoredImage, UsageEvent};
pub use mcp::{McpListingEntry, McpListingReport};
pub use projects::{ProjectSave, SessionPlace};
pub use sessions::{
    CloseNode, ForkSession, MessageNode, NewSession, SessionCreation, SessionStop, StopSession,
    SubmitMode, SubmitSession,
};
pub use settings::{
    PairingChange, PairingProof, RunnerPin, RunnerRoots, SettingsUpdate, decode_internal_settings,
};

const KEY: &str = "home";
/// Revision 6 holds all Home durable state in SQLite with no Durable Object KV:
/// session lifecycle overrides, usage events, staged image blobs, the session
/// history with its full-text index and `sessions_query` views, control replay
/// settlement times, wire upgrade tickets and uploads, MCP tool listings,
/// runner roots, staged session imports, and redelivery failure counts.
/// A store at an earlier revision is refused. Revision 7 adds the projects;
/// revision 8 strips removed external-agent settings keys from persisted
/// `home_settings` rows.
const OLDEST_REVISION: u64 = 6;
const WRITE_REVISION: u64 = 8;
const READABLE_REVISION: u64 = 8;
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
         result TEXT, settled_at INTEGER) WITHOUT ROWID",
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
    /// Exact retry of the committed projection. Notification may still be owed.
    Current,
    /// A stale or conflicting projection.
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
                super::sql::refuse_older(step, OLDEST_REVISION)?;
                Object::schema(tx, step)?;
                match step {
                    SchemaStep::Create(WRITE_REVISION) => {
                        for (_, ddl) in tables(WRITE_REVISION) {
                            tx.run(ddl, &[])?;
                        }
                        for ddl in lifecycle::V2_INDEXES
                            .iter()
                            .chain(history::V3_INDEXES)
                            .chain(lifecycle::V4_INDEXES)
                            .chain(export::V6_INDEXES)
                        {
                            tx.run(ddl, &[])?;
                        }
                        for (_, ddl) in history::V3_VIEWS {
                            tx.run(ddl, &[])?;
                        }
                        tx.run(
                            "INSERT INTO home_identity VALUES(1,?1)",
                            &[Text(candidate_id)],
                        )?;
                    }
                    SchemaStep::Validate(revision) => validate_schema(tx, revision)?,
                    SchemaStep::MigrateTo(7) => {
                        for (_, ddl) in projects::V7_SCHEMA {
                            tx.run(ddl, &[])?;
                        }
                    }
                    SchemaStep::MigrateTo(8) => {
                        settings::migrate_v8_strip_external_agents(tx)?;
                    }
                    _ => return Err(Error::Protocol("unsupported home store revision")),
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
            lifecycle::reconcile_legacy_blobs_on_open(tx)?;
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

/// The tables of a store at `revision`.
fn tables(revision: u64) -> impl Iterator<Item = &'static (&'static str, &'static str)> {
    SCHEMA
        .iter()
        .chain(lifecycle::V2_SCHEMA)
        .chain(history::V3_SCHEMA)
        .chain(lifecycle::V4_SCHEMA)
        .chain(mcp::V5_SCHEMA)
        .chain(settings::V6_SCHEMA)
        .chain(export::V6_SCHEMA)
        .chain(std::iter::once(&redelivery::HOME_SCHEMA))
        .chain(projects::V7_SCHEMA.iter().filter(move |_| revision >= 7))
}

fn validate_schema(tx: &impl Sql, revision: u64) -> Result<()> {
    let expected: Vec<_> = tables(revision).collect();
    if !super::sql::has_schema(tx, expected.iter().copied().chain(history::V3_VIEWS))? {
        return Err(Error::Protocol("unexpected home schema"));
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
                || name.starts_with("home_history_fts_")
            {
                Ok(())
            } else {
                Err(super::sql::Error::Admission)
            }
        },
    )?;
    Ok(())
}

/// The fields a directory row carries only for a connection that asked.
#[derive(Clone, Copy, Debug, Default)]
struct RowFields {
    /// Its settings revision and source kind.
    extended: bool,
    /// Its project.
    projects: bool,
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

    /// Counts one failed redelivery to `dst` and returns the consecutive failure count.
    pub fn delivery_failed(&self, dst: &str) -> Result<u32> {
        Ok(redelivery::record_failure(
            self.object.sql(),
            RedeliveryTable::Home,
            dst,
        )?)
    }

    /// Clears `dst`'s consecutive redelivery failure count after a settled delivery.
    pub fn delivery_settled(&self, dst: &str) -> Result<()> {
        Ok(redelivery::clear_failure(
            self.object.sql(),
            RedeliveryTable::Home,
            dst,
        )?)
    }

    /// Every destination's consecutive redelivery failure count.
    pub fn redelivery_failure_counts(&self) -> Result<BTreeMap<String, u32>> {
        Ok(redelivery::failure_counts(
            self.object.sql(),
            RedeliveryTable::Home,
        )?)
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
        let values = [
            Text(&stream.src),
            U64(projection.revision),
            row.as_deref().map_or(super::sql::Bind::Null, Text),
        ];
        let changed = self.object.sql().run(
            "INSERT INTO home_directory VALUES(?1,?2,?3)
             ON CONFLICT(tree) DO UPDATE SET revision=excluded.revision,row=excluded.row
             WHERE excluded.revision > home_directory.revision",
            &values,
        )?;
        Ok(if changed != 0 {
            ProjectionResult::Applied
        } else if self
            .object
            .sql()
            .optional(
                "SELECT tree FROM home_directory WHERE tree=?1 AND revision=?2 AND row IS ?3",
                &values,
                |_| Ok(()),
            )?
            .is_some()
        {
            ProjectionResult::Current
        } else {
            ProjectionResult::Unchanged
        })
    }

    /// Current rows for W15 directory reads. Tombstones, including deleted sessions, are not visible.
    pub fn directory(&self) -> Result<Vec<DirectoryProjection>> {
        self.directory_rows(None, RowFields::default())
    }

    fn directory_rows(
        &self,
        tree: Option<&str>,
        fields: RowFields,
    ) -> Result<Vec<DirectoryProjection>> {
        let key = tree.map(|tree| format!("tree:{tree}"));
        let mut query = String::from(
            "SELECT d.tree,d.revision,d.row,n.settings_revision,
            json_extract(n.request,'$[1].profile'),json_extract(n.request,'$[1].template'),
            o.title,CAST(o.title_set AS TEXT),CAST(o.archived AS TEXT),f.main,f.cloning
            FROM home_directory d LEFT JOIN home_new_session n ON n.tree_id=substr(d.tree,6)
            LEFT JOIN home_session_override o ON o.tree=d.tree
            LEFT JOIN home_session_folder f ON f.tree=substr(d.tree,6) WHERE d.row IS NOT NULL",
        );
        if key.is_some() {
            query.push_str(" AND d.tree=?1");
        }
        query.push_str(" ORDER BY d.tree");
        let mut rows = Vec::new();
        self.object
            .sql()
            .visit(&query, key.as_deref().map(Text).as_slice(), |row| {
                rows.push((
                    row.text(0)?.to_owned(),
                    row.u64(1)?,
                    row.text(2)?.to_owned(),
                    if row.is_null(3)? {
                        None
                    } else {
                        Some(row.u64(3)?)
                    },
                    !row.is_null(4)?,
                    if row.is_null(5)? {
                        None
                    } else {
                        Some(row.text(5)?.to_owned())
                    },
                    if row.is_null(6)? {
                        None
                    } else {
                        Some(row.text(6)?.to_owned())
                    },
                    !row.is_null(7)? && row.text(7)? == "1",
                    !row.is_null(8)? && row.text(8)? == "1",
                    if row.is_null(9)? {
                        None
                    } else {
                        Some(projects::SessionFolder {
                            main: row.text(9)?.to_owned(),
                            cloning: if row.is_null(10)? {
                                None
                            } else {
                                Some(row.text(10)?.to_owned())
                            },
                        })
                    },
                ));
                Ok(())
            })?;
        let mut out = Vec::with_capacity(rows.len());
        let mut bodies = Vec::with_capacity(rows.len());
        let mut defaults = BTreeMap::new();
        for (src, revision, row, settings, profile, template, title, title_set, archived, folder) in
            rows
        {
            let mut body: Value = serde_json::from_str(&row)?;
            if let Some(object) = body.as_object_mut() {
                if let Some(settings) = settings {
                    if fields.extended {
                        object.insert("settings_revision".into(), settings.into());
                        object.insert(
                            "source_kind".into(),
                            if template.is_some() {
                                "template"
                            } else {
                                "profile"
                            }
                            .into(),
                        );
                    }
                    let name = if template.is_none()
                        && !profile
                        && object.get("profile").is_none_or(Value::is_null)
                    {
                        self.created_profile(settings, &mut defaults)?
                    } else {
                        template
                    };
                    if let Some(name) = name {
                        object.insert("profile".into(), Value::String(name));
                    }
                }
                if title_set {
                    object.insert("title".into(), title.into());
                }
                if archived {
                    object.insert("archived".to_owned(), Value::Bool(true));
                }
            }
            bodies.push((body, folder));
            out.push(DirectoryProjection {
                proto: CODEC.writes(),
                stream: Stream {
                    src,
                    dst: KEY.to_owned(),
                },
                revision,
                body: None,
            });
        }
        if fields.projects {
            self.name_projects(&mut bodies)?;
        }
        for (row, (body, _)) in out.iter_mut().zip(bodies) {
            row.body = Some(body);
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
        revision: u64,
        names: &mut BTreeMap<u64, Option<String>>,
    ) -> Result<Option<String>> {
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
mod migration_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
