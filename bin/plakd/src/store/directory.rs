//! What a host's session directory reads of the product store (spec 02
//! §4.4): every session's identity and labels, newest first, and each tree's
//! current root-line head. The serving host projects these facts after commits;
//! presenting the directory does not read this store.

use std::path::{Path, PathBuf};

use rusqlite::OptionalExtension as _;

use super::{
    ProductStore, ProductStoreOpenError, decode_node, decode_root_profile, from_i64, sessions,
};

/// The most rows one directory read returns.
pub const MAX_DIRECTORY_ROWS: i64 = 256;

const CARRIED_FORWARD_SQL: &str = "SELECT id FROM sessions WHERE source_session_id=?1 AND source_operation_id=?2 AND (CASE WHEN ?5 THEN workspace_root ELSE workspace_identity END)=?3 AND COALESCE(json_extract(runner_display,'$.runner_id'),'local')=?4 ORDER BY updated_at DESC,id ASC";

fn workspace_filter(
    workspace: Option<&Path>,
    runner_id: Option<&str>,
) -> Result<(Option<String>, bool), String> {
    let nonlocal = runner_id.is_some_and(|runner| runner != "local");
    let identity = workspace
        .map(|workspace| {
            if nonlocal {
                workspace
                    .to_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "remote workspace filter is not UTF-8".to_owned())
            } else {
                Ok(sessions::workspace_identity(workspace)
                    .to_string_lossy()
                    .into_owned())
            }
        })
        .transpose()?;
    Ok((identity, nonlocal))
}

fn directory_sql(workspace: bool, nonlocal: bool) -> String {
    let predicate = match (workspace, nonlocal) {
        (true, false) => "sessions.workspace_identity=?1",
        (true, true) => "sessions.workspace_root=?1",
        (false, _) => "?1 IS NULL",
    };
    format!(
        "SELECT sessions.id,sessions.workspace_root,sessions.updated_at,COALESCE(sessions.title_override,sessions.title),sessions.account,sessions.model,sessions.node_tree_id,sessions.node_agent_id,sessions.root_profile,CASE WHEN v.session_id IS NULL THEN sessions.locator ELSE v.head_locator END,sessions.archived,sessions.created_at,COALESCE(json_extract(sessions.runner_display,'$.runner_id'),'local') FROM sessions LEFT JOIN session_views v ON v.session_id=sessions.id WHERE {predicate} AND (?3 OR sessions.archived=0) AND (?4 IS NULL OR COALESCE(json_extract(sessions.runner_display,'$.runner_id'),'local')=?4) ORDER BY sessions.updated_at DESC, sessions.id ASC LIMIT ?2"
    )
}

/// One session as the directory reads it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectoryEntry {
    pub id: String,
    pub workspace_root: PathBuf,
    pub created_at_unix: u64,
    pub updated_at_unix: u64,
    pub title: Option<String>,
    pub archived: bool,
    pub runner_id: String,
    pub account: Option<String>,
    pub model: Option<String>,
    pub node: crate::hosted::sessions::SessionNode,
    pub root_profile: Option<crate::hosted::sessions::RootProfile>,
    /// The runtime head the session's lease is on, once a face opened it.
    pub locator: Option<plakous::sessions::SessionLocator>,
}

pub(crate) enum TraceRoot {
    Unique(String),
    Ambiguous(String),
}

impl ProductStore {
    /// The current root product address of each tree, including archived roots.
    pub(crate) fn trace_roots(
        paths: &crate::home::paths::PlakPaths,
    ) -> Result<Vec<TraceRoot>, ProductStoreOpenError> {
        if matches!(std::fs::symlink_metadata(paths.product_database()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound)
        {
            return Ok(Vec::new());
        }
        Self::read_only_snapshot(paths, |snapshot| {
            let roots = snapshot
                .prepare(
                    "SELECT s.node_tree_id, s.id FROM sessions s
                     WHERE s.node_agent_id=s.node_tree_id AND NOT EXISTS (
                       SELECT 1 FROM sessions successor WHERE successor.source_session_id=s.id
                       AND successor.node_tree_id=s.node_tree_id
                       AND successor.node_agent_id=s.node_agent_id
                     ) ORDER BY s.node_tree_id, s.id",
                )
                .and_then(|mut statement| {
                    statement
                        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?
                        .collect::<Result<Vec<(String, String)>, _>>()
                })
                .map_err(|_| "could not read product session roots".to_owned())?;
            Ok(roots
                .chunk_by(|a, b| a.0 == b.0)
                .filter_map(|group| match group {
                    [(_, id)] => Some(TraceRoot::Unique(id.clone())),
                    [(tree_id, _), ..] => Some(TraceRoot::Ambiguous(tree_id.clone())),
                    [] => None,
                })
                .collect())
        })
    }

    /// Recovery candidates are not bounded by the presentation directory.
    #[allow(dead_code, reason = "only the optional host scans recovery candidates")]
    pub(crate) fn continuation_candidates(&self) -> Result<Vec<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .prepare("SELECT s.id FROM sessions s WHERE s.archived=0 AND EXISTS(SELECT 1 FROM host_intents i WHERE i.session_id=s.id AND i.kind='interrupt_cause') ORDER BY s.updated_at DESC,s.id ASC")
            .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
            .map_err(|error| error.to_string())
    }

    /// Only continuation candidates and recorded stop placements, uncapped.
    /// No transcript, profile, runtime lease or presentation projection is read.
    #[allow(
        dead_code,
        reason = "only the optional host needs idle debt eligibility"
    )]
    pub(crate) fn idle_debt(&mut self) -> Result<(bool, Vec<String>), String> {
        let candidates = self.continuation_candidates()?;
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let transaction = connection
            .unchecked_transaction()
            .map_err(|e| e.to_string())?;
        let mut continuing = false;
        let mut runners = std::collections::BTreeSet::<String>::new();
        for id in candidates {
            let intents =
                super::views::intents_of(&transaction, &mut self.verified_submissions, &id)?;
            let views = super::views::views_of(&transaction, &id)?
                .unwrap_or_else(crate::hosted::sessions::projector::SessionViews::empty);
            if crate::hosted::runtime::root_standing_from_intents(&intents, &views).is_continuing()
            {
                continuing = true;
            }
            let stopped = intents
                .root_interrupts
                .iter()
                .max_by_key(|intent| (intent.anchor, intent.ordinal))
                .filter(|intent| {
                    intent.value.cause
                        == crate::hosted::sessions::projector::RootInterruptCause::Stopped
                })
                .is_some_and(|stop| {
                    !intents.submissions.iter().any(|submission| {
                        intents
                            .submission_anchors
                            .get(&submission.command_id)
                            .is_some_and(|anchor| *anchor >= stop.anchor)
                            && matches!(
                                views.state.deliveries.get(&submission.command_id),
                                Some(crate::hosted::sessions::projector::Delivery::Accepted)
                            )
                    })
                });
            if stopped {
                runners.insert(transaction.query_row(
                    "SELECT COALESCE(json_extract(runner_display,'$.runner_id'),'local') FROM sessions WHERE id=?1",
                    [&id], |row| row.get(0),
                ).map_err(|error| error.to_string())?);
            }
        }
        transaction.commit().map_err(|e| e.to_string())?;
        Ok((continuing, runners.into_iter().collect()))
    }

    #[allow(
        dead_code,
        reason = "the optional hosting product reads exact session identities"
    )]
    pub(crate) fn session_exists(&self, session: &str) -> Result<bool, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)",
                [session],
                |row| row.get(0),
            )
            .map_err(|error| error.to_string())
    }
    /// The committed carry of one source on one runner/workspace, including archives.
    /// Uses the source index rather than a capped presentation listing.
    ///
    /// # Errors
    /// The read failed, the remote path is not UTF-8, or the record is invalid.
    pub fn carried_forward(
        &mut self,
        workspace: &Path,
        runner_id: &str,
        source_id: &str,
        source_key: &str,
    ) -> Result<Option<sessions::SessionRecord>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let (identity, nonlocal) = workspace_filter(Some(workspace), Some(runner_id))?;
        let operation = format!("{}{source_key}", sessions::CARRY_FORWARD_OPERATION_PREFIX);
        let transaction = connection
            .unchecked_transaction()
            .map_err(|_| "could not start carry lookup".to_owned())?;
        let id = transaction
            .query_row(
                CARRIED_FORWARD_SQL,
                (source_id, operation, identity, runner_id, nonlocal),
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(|_| "could not find carried session".to_owned())?;
        let record = id
            .map(|id| super::load_record(&transaction, &mut self.verified_submissions, &id))
            .transpose()?;
        transaction
            .commit()
            .map_err(|_| "could not finish carry lookup".to_owned())?;
        if let Some(record) = &record {
            self.remember(record);
        }
        Ok(record)
    }

    /// Distinct committed workspaces of one runner, including archived records.
    /// Group saved path bytes and apply admission before the twenty-row limit.
    ///
    /// # Errors
    /// The read failed or a stored timestamp does not decode.
    pub fn recent_workspaces(
        &self,
        runner_id: &str,
        mut admitted: impl FnMut(&str) -> bool,
    ) -> Result<Vec<(String, u64)>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let mut statement = connection.prepare(
            "SELECT workspace_root,MAX(updated_at) AS newest FROM sessions WHERE COALESCE(json_extract(runner_display,'$.runner_id'),'local')=?1 GROUP BY workspace_root COLLATE BINARY ORDER BY newest DESC,workspace_root ASC",
        ).map_err(|_|"could not query recent workspaces".to_owned())?;
        statement
            .query_map([runner_id], |row| {
                Ok((row.get::<_, String>(0)?, from_i64(row.get(1)?)?))
            })
            .map_err(|_| "could not query recent workspaces".to_owned())?
            .filter(|row| match row {
                Ok((path, _)) => admitted(path),
                Err(_) => true,
            })
            .take(20)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "a recent workspace row is invalid".to_owned())
    }

    #[allow(
        dead_code,
        reason = "the optional hosting product reads the full directory"
    )]
    /// Every record's identity for startup recovery, without the face's row limit.
    pub(crate) fn session_ids(&self) -> Result<Vec<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .prepare("SELECT id FROM sessions ORDER BY id")
            .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
            .map_err(|error| format!("the session identities could not be read: {error}"))
    }

    /// IDs of roots on this paired runner, or with unreadable placement
    /// evidence. The rest of the record need not decode for this prefilter.
    pub(crate) fn root_ids_on_runner(&self, runner_id: &str) -> Result<Vec<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        connection
            .prepare(
                "SELECT id FROM sessions WHERE CASE
                    WHEN runner_display IS NULL THEN 0
                    WHEN json_valid(runner_display) THEN
                        COALESCE(json_extract(runner_display,'$.runner_id')=?1,1)
                    ELSE 1 END ORDER BY id",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([runner_id], |row| row.get(0))?
                    .collect()
            })
            .map_err(|error| format!("root runner placements could not be read: {error}"))
    }
    /// The newest sessions, at most [`MAX_DIRECTORY_ROWS`], of `workspace`
    /// when given, else of the whole home.
    ///
    /// # Errors
    ///
    /// The read failed or a row does not decode.
    pub fn directory(&mut self, workspace: Option<&Path>) -> Result<Vec<DirectoryEntry>, String> {
        self.directory_with_archived(workspace, false)
    }

    /// Include archived records only when explicitly requested, before limiting rows.
    ///
    /// # Errors
    /// The read failed or a directory row does not decode.
    pub fn directory_with_archived(
        &mut self,
        workspace: Option<&Path>,
        include_archived: bool,
    ) -> Result<Vec<DirectoryEntry>, String> {
        self.directory_filtered(workspace, None, include_archived)
    }

    /// Runner ids, workspace and archived visibility all filter before the limit.
    ///
    /// # Errors
    /// The read failed, a remote path is not UTF-8, or a row does not decode.
    pub fn directory_filtered(
        &mut self,
        workspace: Option<&Path>,
        runner_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<DirectoryEntry>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        Self::directory_on(&connection, workspace, runner_id, include_archived)
    }

    #[cfg(feature = "web")]
    pub(crate) fn directory_stopped(
        paths: &crate::home::paths::PlakPaths,
        workspace: Option<&Path>,
        runner_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<DirectoryEntry>, ProductStoreOpenError> {
        use rusqlite::OpenFlags;
        use std::fs;
        use std::io::ErrorKind;

        // The caller holds both home and writer exclusion. A WAL or rollback
        // journal with data would make an immutable read incomplete. A normal
        // read-only WAL connection can create SHM in the sealed cut image.
        let database = super::product_sqlite_path(paths)?;
        for journal in ["sqlite3-wal", "sqlite3-journal"] {
            match fs::symlink_metadata(database.with_extension(journal)) {
                Ok(meta) if meta.is_file() && meta.len() == 0 => {}
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                _ => {
                    return Err(ProductStoreOpenError::unavailable(
                        "verification requires a checkpointed product store",
                    ));
                }
            }
        }
        let mut uri = url::Url::from_file_path(&database).map_err(|()| {
            ProductStoreOpenError::unavailable("could not form a product store inspection URI")
        })?;
        uri.query_pairs_mut().append_pair("immutable", "1");
        let connection = rusqlite::Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|_| {
            ProductStoreOpenError::unavailable("could not inspect the stopped product store")
        })?;
        Self::admit_read_only(&connection)?;
        Self::directory_on(&connection, workspace, runner_id, include_archived)
            .map_err(ProductStoreOpenError::unavailable)
    }

    fn directory_on(
        connection: &rusqlite::Connection,
        workspace: Option<&Path>,
        runner_id: Option<&str>,
        include_archived: bool,
    ) -> Result<Vec<DirectoryEntry>, String> {
        let (identity, nonlocal) = workspace_filter(workspace, runner_id)?;
        let sql = directory_sql(identity.is_some(), nonlocal);
        let mut statement = connection
            .prepare(&sql)
            .map_err(|_| "could not query the session directory".to_owned())?;
        let rows = statement
            .query_map(
                (identity, MAX_DIRECTORY_ROWS, include_archived, runner_id),
                |row| {
                    Ok(DirectoryEntry {
                        id: row.get(0)?,
                        workspace_root: PathBuf::from(row.get::<_, String>(1)?),
                        updated_at_unix: from_i64(row.get(2)?)?,
                        created_at_unix: from_i64(row.get(11)?)?,
                        title: row.get(3)?,
                        archived: row.get(10)?,
                        runner_id: row.get(12)?,
                        account: row.get(4)?,
                        model: row.get(5)?,
                        node: decode_node(row, 6)?,
                        root_profile: decode_root_profile(row, 8)?,
                        locator: row
                            .get::<_, Option<String>>(9)?
                            .map(|value| value.parse().map_err(|_| rusqlite::Error::InvalidQuery))
                            .transpose()?,
                    })
                },
            )
            .map_err(|_| "could not query the session directory".to_owned())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "a session directory row is invalid".to_owned())?;
        Ok(rows)
    }

    /// The head session of `tree_id`'s root line. A successor that retained
    /// its source's node supersedes it regardless of directory timestamps.
    ///
    /// # Errors
    ///
    /// The read failed.
    pub fn head_of_tree(&mut self, tree_id: &str) -> Result<Option<String>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        head_of_tree_on(&connection, tree_id)
    }

    /// The record at the head of `tree_id`'s root line: the root node (named
    /// after its tree) that no successor on the same node supersedes.
    ///
    /// # Errors
    ///
    /// The read failed or the record is invalid.
    pub fn root_line_head(
        &mut self,
        tree_id: &str,
    ) -> Result<Option<sessions::SessionRecord>, String> {
        let writer = self.connection.clone();
        let connection = writer.lock()?;
        let ids = connection
            .prepare(ROOT_LINE_HEAD_SQL)
            .and_then(|mut statement| {
                statement
                    .query_map([tree_id], |row| row.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()
            })
            .map_err(|_| "could not read the root line of a tree".to_owned())?;
        drop(connection);
        // Two heads would make the session's choice ambiguous: fail closed.
        match ids.as_slice() {
            [] => Ok(None),
            [id] => self.load(id).map(Some),
            _ => Err("the tree's root line has more than one head".to_owned()),
        }
    }

    #[cfg(feature = "web")]
    pub(crate) fn inspect_wake_node(
        paths: &crate::home::paths::PlakPaths,
        session: &str,
    ) -> Result<plakous_host_protocol::wire::NodeAddress, ProductStoreOpenError> {
        Self::read_only_snapshot(paths, |snapshot| {
            let mut statement = snapshot
                .prepare(
                    "SELECT node_tree_id FROM sessions WHERE id=?1 AND archived=0 \
                     AND node_tree_id=node_agent_id",
                )
                .map_err(|_| "could not inspect the session".to_owned())?;
            let tree: String = statement
                .query_row([session], |row| row.get(0))
                .map_err(|_| "no unarchived root for that session".to_owned())?;
            let heads = snapshot
                .prepare(ROOT_LINE_HEAD_SQL)
                .and_then(|mut statement| {
                    statement
                        .query_map([&tree], |row| row.get::<_, String>(0))?
                        .collect::<Result<Vec<_>, _>>()
                })
                .map_err(|_| "could not inspect the root line".to_owned())?;
            if !matches!(heads.as_slice(), [head] if head == session) {
                return Err("the session is not the current root line head".to_owned());
            }
            Ok(plakous_host_protocol::wire::NodeAddress {
                tree_id: tree.clone(),
                agent_id: tree,
            })
        })
    }
}

/// The heads of a tree's root line: root-node sessions no root-node session
/// succeeds. More than one is an ambiguous line.
const ROOT_LINE_HEAD_SQL: &str = "SELECT s.id FROM sessions s WHERE s.node_tree_id=?1 AND s.node_agent_id=?1 AND NOT EXISTS (SELECT 1 FROM sessions successor WHERE successor.source_session_id=s.id AND successor.node_tree_id=s.node_tree_id AND successor.node_agent_id=s.node_agent_id) LIMIT 2";

pub(super) fn head_of_tree_on(
    connection: &rusqlite::Connection,
    tree_id: &str,
) -> Result<Option<String>, String> {
    connection
            .query_row(
                "SELECT s.id FROM sessions s WHERE s.node_tree_id=?1 AND NOT EXISTS (SELECT 1 FROM sessions successor WHERE successor.source_session_id=s.id AND successor.node_tree_id=s.node_tree_id AND successor.node_agent_id=s.node_agent_id) ORDER BY s.updated_at DESC, s.id ASC LIMIT 1",
                [tree_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|_| "could not read the session of a tree".to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    /// A spawn after a root account switch resolves through the root line's
    /// head: the successor on the root's node, never a child's record.
    #[test]
    fn the_root_line_head_is_the_newest_record_on_the_root_node() {
        let (_temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut source = sessions::SessionRecord::new(paths.home().to_owned());
        source.account = Some("codex".into());
        store.commit(&mut source).unwrap();
        let tree = source.node.tree_id.clone();
        assert_eq!(store.root_line_head(&tree).unwrap().unwrap().id, source.id);
        let mut child = sessions::SessionRecord::new(paths.home().to_owned());
        child.node = crate::hosted::sessions::SessionNode::parse(&tree, "child-1").unwrap();
        child.updated_at_unix = source.updated_at_unix + 5;
        store.commit(&mut child).unwrap();
        let mut successor = sessions::SessionRecord::new(paths.home().to_owned());
        successor.node = source.node.clone();
        successor.account = Some("codex/b".into());
        successor.source_product_session_id = Some(source.id.clone());
        successor.source_workflow_operation_id = Some("plak:rebind:account:00".into());
        store.commit(&mut successor).unwrap();
        let head = store.root_line_head(&tree).unwrap().unwrap();
        assert_eq!(head.id, successor.id);
        assert_eq!(
            head.chosen_account(crate::hosted::account::Vertical::Codex)
                .as_deref(),
            Some("codex/b")
        );
        assert!(store.root_line_head("no-such-tree").unwrap().is_none());
    }

    #[test]
    fn workspace_list_filters_archived_before_its_limit() {
        let (_temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut visible = sessions::SessionRecord::new(paths.home().to_owned());
        visible.updated_at_unix = 1;
        store.commit(&mut visible).unwrap();
        for number in 0..501 {
            let mut archived = sessions::SessionRecord::new(paths.home().to_owned());
            archived.archived = true;
            archived.updated_at_unix = number + 2;
            store.commit(&mut archived).unwrap();
        }
        let listed = store
            .list_for_workspace_filtered(paths.home(), false)
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, visible.id);
        assert!(
            store
                .list_for_workspace_filtered(paths.home(), true)
                .unwrap_err()
                .contains("result bound")
        );
    }

    #[test]
    fn local_directory_uses_workspace_index() {
        let (_temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
        let store = ProductStore::open(&paths).unwrap();
        let query = format!("EXPLAIN QUERY PLAN {}", directory_sql(true, false));
        let plan = store
            .connection
            .lock()
            .unwrap()
            .prepare(&query)
            .unwrap()
            .query_map(("/workspace", 256, false, "local"), |row| {
                row.get::<_, String>(3)
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            plan.iter().any(|line| line.contains(
                "SEARCH sessions USING INDEX sessions_workspace_updated (workspace_identity=?)"
            )),
            "{plan:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn carried_forward_uses_source_index_beyond_row_caps_and_separates_runners() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::home::paths::PlakPaths::explicit(root.path().join("home"));
        let actual = root.path().join("actual");
        let alias = root.path().join("alias");
        std::fs::create_dir_all(&actual).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let source = uuid::Uuid::new_v4().to_string();
        let key = "r1.e1.p1.t1";
        let mut carried = sessions::SessionRecord::new(alias.clone());
        carried.link_carried_forward(&source, key);
        carried.updated_at_unix = 10;
        carried.archived = true;
        carried.runner = Some(crate::hosted::sessions::RunnerDisplay {
            name: "peer".into(),
            runner_id: "runner-a".into(),
            workspace_root: alias.clone(),
            workspace_cwd: alias.clone(),
        });
        let mut other = sessions::SessionRecord::new(alias.clone());
        other.link_carried_forward(&source, key);
        other.updated_at_unix = 20;
        other.runner = carried.runner.clone();
        other.runner.as_mut().unwrap().runner_id = "runner-b".into();
        let mut local = sessions::SessionRecord::new(alias.clone());
        local.link_carried_forward(&source, key);
        local.updated_at_unix = 30;
        let mut store = ProductStore::open(&paths).unwrap();
        for record in [&mut carried, &mut other, &mut local] {
            store.commit(record).unwrap();
        }
        for timestamp in 1000..1520 {
            let mut newer = sessions::SessionRecord::new(alias.clone());
            newer.updated_at_unix = timestamp;
            newer.runner = carried.runner.clone();
            store.commit(&mut newer).unwrap();
        }
        assert!(
            !store
                .directory_filtered(Some(&alias), Some("runner-a"), true)
                .unwrap()
                .iter()
                .any(|row| row.id == carried.id)
        );
        let found = store
            .carried_forward(&alias, "runner-a", &source, key)
            .unwrap()
            .unwrap();
        assert_eq!(found.id, carried.id);
        assert!(found.archived);
        assert_eq!(
            store
                .carried_forward(&alias, "runner-b", &source, key)
                .unwrap()
                .unwrap()
                .id,
            other.id
        );
        assert_eq!(
            store
                .carried_forward(&actual, "local", &source, key)
                .unwrap()
                .unwrap()
                .id,
            local.id
        );
        assert!(
            store
                .carried_forward(&actual, "runner-a", &source, key)
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .carried_forward(&alias, "runner-a", &source, "other-key")
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .carried_forward(&alias, "runner-a", &uuid::Uuid::new_v4().to_string(), key)
                .unwrap()
                .is_none()
        );
        std::fs::remove_file(&alias).unwrap();
        assert_eq!(
            store
                .carried_forward(&alias, "runner-a", &source, key)
                .unwrap()
                .unwrap()
                .id,
            carried.id
        );
        assert_carried_lookup_is_indexed(&store, &source, key, &alias);
    }

    /// The root line read a spawn's account resolution runs searches the
    /// sessions by node rather than scanning every session.
    #[test]
    fn the_root_line_head_lookup_is_indexed_by_node() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::home::paths::PlakPaths::explicit(root.path().join("home"));
        let store = ProductStore::open(&paths).unwrap();
        let connection = store.connection.lock().unwrap();
        let mut plan = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {ROOT_LINE_HEAD_SQL}"))
            .unwrap();
        let steps = plan
            .query_map(["tree-a"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            steps
                .iter()
                .any(|step| step
                    .contains("INDEX sessions_node (node_tree_id=? AND node_agent_id=?)")),
            "{steps:?}"
        );
    }

    fn assert_carried_lookup_is_indexed(
        store: &ProductStore,
        source: &str,
        key: &str,
        alias: &Path,
    ) {
        let operation = format!("{}{key}", sessions::CARRY_FORWARD_OPERATION_PREFIX);
        let connection = store.connection.lock().unwrap();
        let mut plan = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {CARRIED_FORWARD_SQL}"))
            .unwrap();
        let steps = plan
            .query_map(
                (source, operation, alias.to_str(), "runner-a", true),
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert!(
            steps
                .iter()
                .any(|step| step.contains("USING INDEX sessions_carry_source")),
            "{steps:?}"
        );
        assert!(
            steps
                .iter()
                .any(|step| step.contains("source_session_id=? AND source_operation_id=?")),
            "{steps:?}"
        );
    }

    #[test]
    fn recent_workspaces_group_before_limit_and_keep_archived_runner_scoped_paths() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::home::paths::PlakPaths::explicit(root.path().join("home"));
        let mut store = ProductStore::open(&paths).unwrap();
        let common = root.path().join("common");
        for timestamp in 2000..2260 {
            let mut record = sessions::SessionRecord::new(common.clone());
            record.updated_at_unix = timestamp;
            store.commit(&mut record).unwrap();
        }
        for index in 0..25 {
            let mut record =
                sessions::SessionRecord::new(root.path().join(format!("older-{index}")));
            record.updated_at_unix = 100 + index;
            record.archived = index == 24;
            store.commit(&mut record).unwrap();
        }
        let remote_root = root.path().join("older-24");
        let mut remote = sessions::SessionRecord::new(remote_root.clone());
        remote.updated_at_unix = 9999;
        remote.runner = Some(crate::hosted::sessions::RunnerDisplay {
            name: "peer".into(),
            runner_id: "runner-a".into(),
            workspace_root: remote_root.clone(),
            workspace_cwd: remote_root.clone(),
        });
        store.commit(&mut remote).unwrap();
        let mut expected = vec![(common.to_string_lossy().into_owned(), 2259)];
        expected.extend((6..25).rev().map(|index| {
            (
                root.path()
                    .join(format!("older-{index}"))
                    .to_string_lossy()
                    .into_owned(),
                100 + index,
            )
        }));
        assert_eq!(
            store.recent_workspaces("local", |_| true).unwrap(),
            expected
        );
        assert_eq!(
            store.recent_workspaces("runner-a", |_| true).unwrap(),
            [(remote_root.to_string_lossy().into_owned(), 9999)]
        );
        assert_eq!(store.recent_workspaces("unknown", |_| true).unwrap(), []);
    }

    #[cfg(unix)]
    #[test]
    fn remote_workspace_filters_match_saved_bytes_without_host_canonicalization() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::home::paths::PlakPaths::explicit(root.path().join("home"));
        let actual = root.path().join("actual");
        let alias = root.path().join("alias");
        std::fs::create_dir_all(&actual).unwrap();
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut remote = sessions::SessionRecord::new(alias.clone());
        remote.runner = Some(crate::hosted::sessions::RunnerDisplay {
            name: "peer".into(),
            runner_id: "runner-a".into(),
            workspace_root: alias.clone(),
            workspace_cwd: alias.clone(),
        });
        store.commit(&mut remote).unwrap();
        let mut local = sessions::SessionRecord::new(actual.clone());
        store.commit(&mut local).unwrap();
        for present_on_host in [true, false] {
            if !present_on_host {
                std::fs::remove_file(&alias).unwrap();
            }
            let rows = store
                .directory_filtered(Some(&alias), Some("runner-a"), false)
                .unwrap();
            assert_eq!(
                rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
                [remote.id.as_str()]
            );
            assert_eq!(rows[0].workspace_root, alias);
            assert_eq!(
                store
                    .directory_filtered(Some(&actual), Some("runner-a"), false)
                    .unwrap(),
                []
            );
        }
        std::os::unix::fs::symlink(&actual, &alias).unwrap();
        let mut remote_target = sessions::SessionRecord::new(actual.clone());
        remote_target.updated_at_unix = remote.updated_at_unix + 1;
        remote_target.runner = Some(crate::hosted::sessions::RunnerDisplay {
            name: "peer".into(),
            runner_id: "runner-a".into(),
            workspace_root: actual.clone(),
            workspace_cwd: actual.clone(),
        });
        store.commit(&mut remote_target).unwrap();
        assert_eq!(
            store.recent_workspaces("runner-a", |_| true).unwrap(),
            [
                (
                    actual.to_string_lossy().into_owned(),
                    remote_target.updated_at_unix
                ),
                (alias.to_string_lossy().into_owned(), remote.updated_at_unix),
            ]
        );
        assert_eq!(
            store
                .directory_filtered(Some(&alias), Some("local"), false)
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>(),
            [local.id]
        );
    }

    /// The directory lists the newest sessions first, across workspaces or
    /// of one, and a tree's head session is the one an attach of its root
    /// opens.
    #[test]
    fn the_directory_lists_newest_first_and_finds_a_trees_head_session() {
        let root = tempfile::tempdir().unwrap();
        let paths = crate::home::paths::PlakPaths::explicit(root.path().join("home"));
        let (one, two) = (root.path().join("one"), root.path().join("two"));
        std::fs::create_dir_all(&one).unwrap();
        std::fs::create_dir_all(&two).unwrap();
        let mut store = ProductStore::open(&paths).unwrap();
        let mut older = sessions::SessionRecord::new(one.clone());
        older.created_at_unix = 5;
        older.updated_at_unix = 10;
        older.title = Some("older".into());
        store.commit(&mut older).unwrap();
        let mut newer = sessions::SessionRecord::new(two.clone());
        newer.updated_at_unix = 20;
        store.commit(&mut newer).unwrap();
        // A successor in the older one's tree, newer than both.
        let mut successor = sessions::SessionRecord::new(one.clone());
        successor.node = older.node.clone();
        successor.updated_at_unix = 30;
        store.commit(&mut successor).unwrap();
        let all: Vec<String> = store
            .directory(None)
            .unwrap()
            .into_iter()
            .map(|entry| entry.id)
            .collect();
        assert_eq!(
            all,
            [successor.id.clone(), newer.id.clone(), older.id.clone()]
        );
        let of_one = store.directory(Some(&one)).unwrap();
        assert_eq!(of_one.len(), 2);
        assert_eq!(of_one[1].title.as_deref(), Some("older"));
        assert_eq!(of_one[1].workspace_root, one);
        assert_eq!(of_one[1].created_at_unix, 5);
        assert_eq!(of_one[1].updated_at_unix, 10);
        assert_eq!(
            store.head_of_tree(&older.node.tree_id).unwrap(),
            Some(successor.id.clone())
        );
        assert_eq!(store.head_of_tree("nowhere").unwrap(), None);
    }

    #[test]
    fn a_same_node_successor_wins_over_its_newer_or_tied_predecessor_but_not_a_fork() {
        for source_updated in [20, 30] {
            let (_temporary, paths) = crate::home::paths::PlakPaths::isolated_test_home();
            let mut store = ProductStore::open(&paths).unwrap();
            let mut records = [
                sessions::SessionRecord::new(paths.home().to_owned()),
                sessions::SessionRecord::new(paths.home().to_owned()),
            ];
            records.sort_by(|left, right| left.id.cmp(&right.id));
            let [mut source, mut successor] = records;
            source.updated_at_unix = source_updated;
            store.commit(&mut source).unwrap();
            successor.node = source.node.clone();
            successor.source_product_session_id = Some(source.id.clone());
            successor.source_workflow_operation_id = Some("plak:switch:fixture".into());
            successor.updated_at_unix = 20;
            store.commit(&mut successor).unwrap();
            let mut fork = sessions::SessionRecord::new(paths.home().to_owned());
            fork.source_product_session_id = Some(successor.id.clone());
            fork.source_workflow_operation_id = Some("plak:fork:fixture".into());
            fork.updated_at_unix = 40;
            store.commit(&mut fork).unwrap();
            assert_eq!(
                store.head_of_tree(&source.node.tree_id).unwrap(),
                Some(successor.id)
            );
            assert_eq!(
                store.head_of_tree(&fork.node.tree_id).unwrap(),
                Some(fork.id)
            );
        }
    }
}
