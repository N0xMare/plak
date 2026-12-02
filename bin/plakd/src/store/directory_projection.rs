//! Bounded product facts for the session directory, not stored history.

use crate::hosted::runtime::{
    ResumeAfterLoss,
    operator_attention::{AttentionReason, root_reason},
};
use crate::hosted::sessions::projector::{ProductIntents, RootInterruptCause, SessionViews};
use rusqlite::{Connection, OptionalExtension as _};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use super::views::{
    intents::{read_host_intents, read_intents},
    unavailable, view_cursor_and_state,
};
use super::{ProductStore, decode_node, from_i64};

#[cfg(feature = "web")]
pub(crate) mod cost;

type Stamp = (
    i64,
    i64,
    bool,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<i64>,
    String,
    String,
);

const STAMP_FIELDS: &str = "s.revision,s.updated_at,s.archived,s.title_override,s.runner_display,
    v.head_locator,p.applied_seq,
    (SELECT json_array(count(*),max(i.rowid)) FROM host_intents i WHERE i.session_id=s.id),
    (SELECT json_array(count(*),max(q.rowid)) FROM queue_items q WHERE q.session_id=s.id)";

fn stamp(row: &rusqlite::Row<'_>, at: usize) -> rusqlite::Result<Stamp> {
    Ok((
        row.get(at)?,
        row.get(at + 1)?,
        row.get(at + 2)?,
        row.get(at + 3)?,
        row.get(at + 4)?,
        row.get(at + 5)?,
        row.get(at + 6)?,
        row.get(at + 7)?,
        row.get(at + 8)?,
    ))
}

pub(crate) struct ProductDirectoryProbe {
    connection: Connection,
    version: i64,
    rows: BTreeMap<String, Stamp>,
}

impl ProductDirectoryProbe {
    pub(crate) fn open(paths: &crate::home::paths::PlakPaths) -> Result<Self, String> {
        let connection =
            ProductStore::inspection_connection(paths, std::time::Duration::from_millis(250))
                .map_err(|error| error.to_string())?;
        ProductStore::admit_read_only(&connection).map_err(|error| error.to_string())?;
        let version = data_version(&connection)?;
        let rows = fingerprints(&connection)?;
        Ok(Self {
            connection,
            version,
            rows,
        })
    }

    pub(crate) fn changes(&mut self) -> Result<BTreeSet<String>, String> {
        let version = data_version(&self.connection)?;
        if version == self.version {
            return Ok(BTreeSet::new());
        }
        let rows = fingerprints(&self.connection)?;
        let changed = self
            .rows
            .keys()
            .filter(|id| !rows.contains_key(*id))
            .chain(
                rows.iter()
                    .filter(|(id, stamp)| self.rows.get(*id) != Some(*stamp))
                    .map(|(id, _)| id),
            )
            .cloned()
            .collect();
        self.rows = rows;
        self.version = version;
        Ok(changed)
    }

    pub(crate) fn note(&mut self, id: &str, metadata: Option<&DirectoryMetadata>) {
        if let Some(metadata) = metadata {
            self.rows.insert(id.into(), metadata.stamp.clone());
        } else {
            self.rows.remove(id);
        }
    }
}

fn data_version(connection: &Connection) -> Result<i64, String> {
    connection
        .query_row("PRAGMA data_version", [], |row| row.get(0))
        .map_err(unavailable)
}

fn fingerprints(connection: &Connection) -> Result<BTreeMap<String, Stamp>, String> {
    connection
        .prepare(&format!(
            "SELECT s.id,{STAMP_FIELDS}
            FROM sessions s LEFT JOIN projector_cursors p ON p.session_id=s.id
            LEFT JOIN session_views v ON v.session_id=s.id"
        ))
        .map_err(unavailable)?
        .query_map([], |row| Ok((row.get(0)?, stamp(row, 1)?)))
        .map_err(unavailable)?
        .collect::<Result<_, _>>()
        .map_err(unavailable)
}

pub(crate) struct DirectoryMetadata {
    stamp: Stamp,
    pub(crate) workspace: PathBuf,
    pub(crate) identity: String,
    pub(crate) title: Option<String>,
    pub(crate) node: crate::hosted::sessions::SessionNode,
    pub(crate) runner: Option<crate::hosted::sessions::RunnerDisplay>,
    pub(crate) archived: bool,
    pub(crate) created_at: u64,
    pub(crate) updated_at: u64,
    pub(crate) locator: Option<plakous::sessions::SessionLocator>,
    pub(crate) account: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) effort: Option<String>,
    pub(crate) service_tier: Option<String>,
}

pub(crate) struct DirectoryActivity {
    pub(crate) standing: crate::hosted::runtime::RootStanding,
    pub(crate) root: Option<AttentionReason>,
    pub(crate) wakes: u32,
    pub(crate) root_turns: u64,
    pub(crate) retention_gap: bool,
    pub(crate) pause_since: Option<u64>,
    pub(crate) quota_since: Option<u64>,
}

const PREVIEW_TEXT: &str = "SELECT json_extract(row,'$.text') FROM transcript_rows
    WHERE session_id=?1 AND json_extract(row,'$.kind')=?2
      AND json_extract(row,'$.kind') IN ('assistant','user') AND json_extract(row,'$.text') <> ''
    ORDER BY anchor DESC,ordinal DESC LIMIT 1";

impl ProductStore {
    #[cfg(feature = "web")]
    pub(crate) fn has_binding_successor(&self, id: &str) -> Result<bool, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM sessions source
                    JOIN sessions next INDEXED BY sessions_carry_source
                      ON next.source_session_id=source.id
                      AND next.node_tree_id=source.node_tree_id
                      AND next.node_agent_id=source.node_agent_id
                    JOIN workflow_requests request ON request.operation_id=next.source_operation_id
                      AND request.session_id=source.id AND request.kind IN ('switch','rebind')
                    WHERE source.id=?1 AND next.locator IS NOT NULL
                )",
                [id],
                |row| row.get(0),
            )
            .map_err(unavailable)
    }

    /// Two bounded index seeks, in one snapshot. Do not join the operator
    /// notice lane, which may contain arbitrary prose but is not a prompt.
    pub(crate) fn directory_preview(&self, id: &str) -> Result<Option<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let tx = connection.unchecked_transaction().map_err(unavailable)?;
        let mut query = tx.prepare(PREVIEW_TEXT).map_err(unavailable)?;
        for kind in ["assistant", "user"] {
            if let Some(text) = query
                .query_row([id, kind], |row| row.get(0))
                .optional()
                .map_err(unavailable)?
            {
                return Ok(Some(text));
            }
        }
        Ok(None)
    }

    pub(crate) fn directory_metadata(&self, id: &str) -> Result<Option<DirectoryMetadata>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .prepare(&format!(
                "SELECT s.workspace_root,s.workspace_identity,COALESCE(s.title_override,s.title),
                        s.node_tree_id,s.node_agent_id,s.runner_display,s.archived,s.created_at,s.updated_at,
                        CASE WHEN v.session_id IS NULL THEN s.locator ELSE v.head_locator END,
                        s.account,s.model,s.effort,s.target_selection,{STAMP_FIELDS}
                 FROM sessions s LEFT JOIN session_views v ON v.session_id=s.id
                 LEFT JOIN projector_cursors p ON p.session_id=s.id WHERE s.id=?1",
            ))
            .and_then(|mut statement| statement.query_row([id], |row| {
                let selection = serde_json::from_str::<crate::product_config::ProductTargetSelection>(
                    &row.get::<_, String>(13)?,
                )
                .map_err(|_| rusqlite::Error::InvalidQuery)?;
                Ok(DirectoryMetadata {
                    stamp: stamp(row, 14)?,
                    workspace: PathBuf::from(row.get::<_, String>(0)?),
                    identity: row.get(1)?,
                    title: row.get(2)?,
                    node: decode_node(row, 3)?,
                    runner: super::decode_runner_display(row, 5)?,
                    archived: row.get(6)?,
                    created_at: from_i64(row.get(7)?)?,
                    updated_at: from_i64(row.get(8)?)?,
                    locator: row.get::<_, Option<String>>(9)?
                        .map(|loc| loc.parse().map_err(|_| rusqlite::Error::InvalidQuery))
                        .transpose()?,
                    account: row.get(10)?,
                    model: row.get(11)?,
                    effort: row.get(12)?,
                    service_tier: selection.native_service_tier().map(str::to_owned),
                })
            }))
            .optional()
            .map_err(|_| "directory metadata is unavailable".into())
    }

    pub(crate) fn archive_flag(&self, id: &str) -> Result<bool, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .query_row("SELECT archived FROM sessions WHERE id=?1", [id], |row| {
                row.get(0)
            })
            .optional()
            .map_err(|_| "product session archive state is invalid".to_owned())?
            .ok_or_else(|| "session not found".into())
    }

    pub(crate) fn directory_activity(
        &mut self,
        id: &str,
        policy: ResumeAfterLoss,
    ) -> Result<DirectoryActivity, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let tx = connection.unchecked_transaction().map_err(unavailable)?;
        let mut intents = ProductIntents::default();
        read_host_intents(
            &tx,
            "SELECT kind,anchor,ordinal,value FROM host_intents WHERE session_id=?1 AND kind IN ('pause_cause','interrupt_cause','continuation_decision') ORDER BY anchor,ordinal",
            id,
            &mut intents,
        )?;
        // Only a recorded loss needs submission evidence to decide standing.
        // Reading all submitted prompt bodies on an ordinary idle update is
        // proportional to the session's history, not its directory row.
        let loss = intents
            .root_interrupts
            .iter()
            .max_by_key(|interrupt| (interrupt.anchor, interrupt.ordinal))
            .is_some_and(|interrupt| {
                matches!(
                    interrupt.value.cause,
                    RootInterruptCause::OwnerLost | RootInterruptCause::Handoff,
                )
            });
        if loss {
            intents = read_intents(&tx, &mut self.verified_submissions, id, false)?;
        }
        let mut views = SessionViews::empty();
        if let Some((cursor, state)) = view_cursor_and_state(&tx, id)? {
            views.cursor = cursor;
            views.state = state;
        }
        let standing = crate::hosted::runtime::root_standing_from_intents(&intents, &views);
        let reason = root_reason(&views, &intents, policy);
        let mut activity = DirectoryActivity {
            standing,
            root: reason,
            wakes: 0,
            root_turns: views.state.counters.root_turns,
            retention_gap: views.state.retained_from.is_some()
                || views.state.imported_through.is_some(),
            pause_since: views
                .state
                .directory_attention
                .as_ref()
                .and_then(|attention| attention.pause_at_ms.as_ref())
                .filter(|at| {
                    views.state.pause.as_ref().is_some_and(|pause| {
                        pause.anchor == at.anchor && pause.value == views.pause_cause(&intents)
                    })
                })
                .map(|at| at.value / 1000),
            quota_since: views
                .state
                .directory_attention
                .as_ref()
                .and_then(|attention| attention.quota_at_ms)
                .filter(|at| views.state.head.is_some_and(|head| head.branch_id == at.0))
                .map(|at| at.1 / 1000),
        };
        if reason.is_some() {
            let items = super::load_queue(&tx, id)?;
            if items.is_empty() {
                return Ok(activity);
            }
            if !loss {
                intents = read_intents(&tx, &mut self.verified_submissions, id, false)?;
            }
            let commands =
                crate::hosted::sessions::QueueCommands::from_join(&intents, Some(&views));
            for item in items {
                if commands.pending_for(&item).is_some_and(|submission| {
                    submission.kind == crate::hosted::sessions::projector::SubmissionKind::HostWake
                        && !crate::hosted::runtime::is_root_loss_command(&submission.command_id)
                }) {
                    activity.wakes = activity.wakes.saturating_add(1);
                }
            }
        }
        Ok(activity)
    }
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used, reason = "isolated store fixture")]
fn preview_seeks_the_speaker_index_without_sorting_the_transcript() {
    let (_home, paths) = crate::home::paths::PlakPaths::isolated_test_home();
    let store = ProductStore::open(&paths).unwrap();
    let plan: String = store
        .connection
        .lock()
        .unwrap()
        .query_row(
            &format!("EXPLAIN QUERY PLAN {PREVIEW_TEXT}"),
            ["example", "assistant"],
            |row| row.get(3),
        )
        .unwrap();
    assert!(
        plan.contains("SEARCH") && plan.contains("transcript_rows_preview"),
        "{plan}"
    );
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used, reason = "isolated store fixture")]
fn projector_replay_notifies_only_when_the_cursor_or_view_changes() {
    use std::time::Instant;

    use crate::hosted::sessions::projector::{ProjectionCommit, ViewWrites};

    let (_home, paths) = crate::home::paths::PlakPaths::isolated_test_home();
    let mut store = ProductStore::open(&paths).unwrap();
    let mut record = super::sessions::SessionRecord::new(paths.home().to_owned());
    store.commit(&mut record).unwrap();
    let (_inbox, mailbox) = super::directory_notice::local::Inbox::register(&paths);
    let mut view = SessionViews::empty();
    let writes = ViewWrites::between(&view, &view);
    let notified = || mailbox.take_until(Instant::now()).unwrap().records;
    let mut publish = |view: &SessionViews| {
        assert_eq!(
            store
                .commit_projection_views(&record.id, &writes, &view.state)
                .unwrap(),
            ProjectionCommit::Applied
        );
    };
    publish(&view);
    assert_eq!(notified(), BTreeSet::from([record.id.clone()]));
    publish(&view);
    assert_eq!(notified(), BTreeSet::new());
    view.state.counters.root_turns = 1;
    publish(&view);
    assert_eq!(notified(), BTreeSet::from([record.id.clone()]));
}

#[cfg(test)]
#[test]
#[allow(clippy::unwrap_used, reason = "isolated store fixture")]
fn revalidation_detects_queue_only_writes_and_non_last_intent_deletion() {
    let (_home, paths) = crate::home::paths::PlakPaths::isolated_test_home();
    let mut store = ProductStore::open(&paths).unwrap();
    let mut record = super::sessions::SessionRecord::new(paths.home().to_owned());
    store.commit(&mut record).unwrap();
    let mut probe = ProductDirectoryProbe::open(&paths).unwrap();
    let connection = &store.connection.lock().unwrap();
    connection
        .execute(
            "INSERT INTO queue_items(session_id,item_id,revision,position,text,submitted_at)
         VALUES(?1,'first',1,0,'one',0),(?1,'second',1,1,'two',0)",
            [&record.id],
        )
        .unwrap();
    let changed = BTreeSet::from([record.id.clone()]);
    assert_eq!(probe.changes().unwrap(), changed);
    connection
        .execute("DELETE FROM queue_items WHERE item_id='first'", [])
        .unwrap();
    assert_eq!(probe.changes().unwrap(), changed);
    connection
        .execute(
            "INSERT INTO host_intents(session_id,kind,anchor,ordinal,value)
         VALUES(?1,'wake_suppression',1,0,'null'),(?1,'wake_suppression',2,0,'null')",
            [&record.id],
        )
        .unwrap();
    assert_eq!(probe.changes().unwrap(), changed);
    connection
        .execute(
            "DELETE FROM host_intents WHERE session_id=?1 AND anchor=1",
            [&record.id],
        )
        .unwrap();
    assert_eq!(probe.changes().unwrap(), changed);
    assert_eq!(probe.changes().unwrap(), BTreeSet::new());
}
