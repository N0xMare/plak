//! [`SqliteTreeStore`]: the tree port over the product database.
//!
//! One connection, held for the life of the runtime that owns it, rather than
//! reopened per save. Every publish is one `Immediate` transaction and a
//! compare-and-swap on the tree revision. A save writes only the rows that
//! differ from the current persisted tree. A stale image is rebuilt under
//! the same transaction before writing any delta.

use std::collections::BTreeMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex, Weak};

use crate::orchestration::tree::{
    CustodyClaim, PersistedTree, ProductAgentTree, Revision, TreeCustody, TreeStore,
    TreeStoreError, fence_revision,
};
use rusqlite::{ErrorCode, OptionalExtension};

use crate::orchestration::store::database::{OpenError, SubagentsDatabase, TreeInspection};
use crate::orchestration::store::from_i64;
use crate::orchestration::store::image::TreeImage;
use crate::orchestration::store::rows::{
    delete_agent_tree_rows, insert_agent_tree_rows, load_agent_tree, swap_agent_tree_header,
};

mod archive_receipts;

/// The tree's database as a [`TreeStore`].
pub struct SqliteTreeStore {
    writer: Arc<Mutex<Writer>>,
    storage_waiting: std::sync::atomic::AtomicBool,
    notice: Option<CommitNotice>,
    /// The database file, canonical when it resolves: the custody scope.
    path: std::path::PathBuf,
    connection: super::writer::SharedWriter,
}

type CommitNotice = Box<dyn Fn(&str, TreeChange<'_>) + Send + Sync>;

/// Committed facts for an optional process-local presentation subscriber.
pub enum TreeChange<'a> {
    /// Use the acknowledged image instead of reading it back from SQLite.
    Saved(&'a ProductAgentTree),
    /// The existing image and custody were deleted together.
    Deleted,
    /// Custody changed hands or was released, without changing the image.
    Custody,
}

/// Per-tree images of the last acknowledged save.
struct Writer {
    images: BTreeMap<String, TreeImage>,
}

// One writing connection per canonical file in this process: two handles
// sharing a custody grant must also share its acknowledged image.
type Writers = BTreeMap<(u64, u64), Weak<Mutex<Writer>>>;

static WRITERS: LazyLock<Mutex<Writers>> = LazyLock::new(|| Mutex::new(BTreeMap::new()));

impl SqliteTreeStore {
    /// Reads exact source rows and their custody floor on one read-only snapshot.
    /// This neither reopens a tree nor takes, renews or releases its custody.
    ///
    /// # Errors
    /// Refuses unsupported native shape, unreadable rows or a tree missing its floor.
    #[doc(hidden)]
    pub fn inspect_tree_with_custody(
        database: &Path,
        tree_id: &str,
    ) -> Result<Option<(PersistedTree, crate::orchestration::tree::CustodyRecord)>, OpenError> {
        SubagentsDatabase::inspect_tree_with_custody(database, tree_id)
    }

    /// Content-free node locators with their tree ID and child status:
    /// `None` for roots, otherwise whether the child is closed. Does not load
    /// tree images or custody.
    pub fn inspect_node_locators(
        database: &Path,
    ) -> Result<Vec<(String, String, Option<bool>)>, OpenError> {
        SubagentsDatabase::inspect_node_locators(database)
    }

    /// Admits the tree database read-only without loading a tree; returns
    /// false only if the file is absent.
    ///
    /// # Errors
    /// Refuses unreadable files or an unsupported schema or revision.
    #[doc(hidden)]
    pub fn inspect_store(database: &Path) -> Result<bool, OpenError> {
        SubagentsDatabase::inspect_rows(database, false, |_| Ok(true))
    }

    /// Identifies trees with a child on the given paired runner without
    /// decoding any tree images or acquiring custody.
    ///
    /// # Errors
    /// Refuses an unreadable or unadmitted tree store.
    pub fn tree_ids_with_children_on(
        database: &Path,
        runner_id: &str,
    ) -> Result<Vec<String>, OpenError> {
        SubagentsDatabase::tree_ids_with_children_on(database, runner_id)
    }
    /// Reads one existing tree's exact persisted rows without a writer or
    /// in-memory reopen transition.
    pub fn inspect(database: &Path, tree_id: &str) -> Result<TreeInspection, OpenError> {
        crate::orchestration::store::test_support::record_tree_load(database);
        SubagentsDatabase::inspect_tree(database, tree_id)
    }

    /// Trees with an interrupted child's current running attempt whose
    /// latest interrupt records a handoff. Reads only candidate rows, without
    /// loading message bodies, reopening trees, or taking custody.
    ///
    /// This is a prefilter, not continuation authority: callers must inspect
    /// each candidate's full tree to check turn limits and continuation command
    /// facts before deciding it owes an open. No candidate is admitted here.
    ///
    /// # Errors
    ///
    /// The store cannot be read or a returned tree identity is invalid.
    pub fn handoff_candidate_tree_ids(&self) -> Result<Vec<String>, TreeStoreError> {
        self.with_database(|connection| {
            let mut statement = connection
                .prepare(
                    "SELECT DISTINCT n.tree_id
                 FROM agent_nodes n
                 JOIN agent_attempts a ON a.tree_id=n.tree_id AND a.attempt_id=n.attempt_id
                 WHERE n.parent_agent_id IS NOT NULL AND n.status='interrupted'
                   AND a.status='running'
                   AND (SELECT json_extract(o.canonical_request, '$.decision.Interrupt.cause')
                        FROM agent_operations o
                        WHERE o.tree_id=n.tree_id AND o.caller_agent_id=n.agent_id
                          AND o.tool_name='interrupt' AND json_valid(o.canonical_request)
                          AND json_extract(o.canonical_request, '$.attempt_id')=n.attempt_id
                          AND json_type(o.canonical_request, '$.decision.Interrupt')='object'
                        ORDER BY o.fold_anchor DESC, o.fold_order DESC, o.operation_id DESC
                        LIMIT 1)='handoff'
                 ORDER BY n.tree_id",
                )
                .map_err(|_| TreeStoreError::unavailable("could not query handoff candidates"))?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| TreeStoreError::unavailable("could not query handoff candidates"))?;
            rows.map(|row| {
                row.map_err(|_| TreeStoreError::corrupt("agent tree identity is invalid"))
            })
            .collect()
        })
    }

    /// Opens `database`, creating and versioning it when it is new.
    pub fn open(database: &Path) -> Result<Self, OpenError> {
        let parent = database
            .parent()
            .ok_or_else(|| OpenError::unavailable("product database directory is missing"))?;
        std::fs::create_dir_all(parent)
            .map_err(|_| OpenError::unavailable("product database directory is unavailable"))?;
        #[cfg(feature = "test-support")]
        let _trace = plakous::sessions::test_support::commit_trace::tree_port();
        #[cfg(feature = "test-support")]
        let _settle = plakous::sessions::test_support::commit_trace::SettleGuard;
        let connection = super::writer::SharedWriter::open(database)?;
        let mut writers = WRITERS
            .lock()
            .map_err(|_| OpenError::unavailable_text("tree store writer registry is poisoned"))?;
        writers.retain(|_, writer| writer.strong_count() > 0);
        let metadata = std::fs::metadata(database)
            .map_err(|_| OpenError::unavailable_text("tree store file identity is unavailable"))?;
        let key = (metadata.dev(), metadata.ino());
        let writer = if let Some(writer) = writers.get(&key).and_then(Weak::upgrade) {
            writer
        } else {
            let writer = Arc::new(Mutex::new(Writer {
                images: BTreeMap::new(),
            }));
            writers.insert(key, Arc::downgrade(&writer));
            writer
        };
        let path = std::fs::canonicalize(database)
            .map_err(|_| OpenError::unavailable_text("tree store path is unavailable"))?;
        Ok(Self {
            path,
            connection,
            notice: None,
            storage_waiting: std::sync::atomic::AtomicBool::new(false),
            writer,
        })
    }

    /// Sends best-effort presentation notices after a successful commit and
    /// after releasing the writer mutex. Concurrent callers may deliver in a
    /// different order from their commits. The callback is advisory only.
    #[must_use]
    pub fn with_commit_notice(
        mut self,
        notice: impl Fn(&str, TreeChange<'_>) + Send + Sync + 'static,
    ) -> Self {
        self.notice = Some(Box::new(notice));
        self
    }

    pub(crate) fn notify_commit(&self, tree: &str, change: TreeChange<'_>) {
        if let Some(notice) = &self.notice {
            notice(tree, change);
        }
    }

    /// Deletes every row of one tree, compare-and-swapped on the revision the
    /// caller inspected and fenced by `claim`, which must hold the tree's
    /// custody; the custody record goes with the rows, in the same
    /// transaction. A tree already absent is not an error, so an interrupted
    /// deletion can be run again.
    ///
    /// # Errors
    ///
    /// Refuses a claim that does not hold the tree, a tree whose revision
    /// moved since it was inspected, and an unreachable store.
    pub fn delete(
        &self,
        tree_id: &str,
        expected_revision: u64,
        claim: &CustodyClaim,
    ) -> Result<(), TreeStoreError> {
        self.with_writer(|writer, connection| {
            writer.images.remove(tree_id);
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| sqlite_unavailable("could not begin agent tree delete", &error))?;
            crate::orchestration::store::custody::prove_in(&tx, tree_id, claim)?;
            match stored_revision(&tx, tree_id)? {
                None => {}
                Some(stored) if stored != expected_revision => {
                    return Err(TreeStoreError::stale(stored, expected_revision));
                }
                Some(_) => delete_agent_tree_rows(&tx, tree_id)?,
            }
            crate::orchestration::store::custody::delete_record(&tx, tree_id)?;
            tx.commit().map_err(|error| {
                sqlite_unavailable("could not durably delete agent tree", &error)
            })?;
            Ok(())
        })?;
        self.notify_commit(tree_id, TreeChange::Deleted);
        Ok(())
    }

    /// Host-start repair: deletes the saved views of every settled child
    /// conversation that still holds an open turn, and returns how many it
    /// cleared. Takes the writer only when there is something to clear.
    ///
    /// # Errors
    ///
    /// An unreachable store.
    pub fn discard_settled_child_views(&self) -> Result<usize, TreeStoreError> {
        use crate::orchestration::store::conversations;
        let stale = self.with_database(|connection| {
            conversations::settled_child_open_turns(connection, None).map_err(|error| {
                sqlite_unavailable("could not inspect settled child views", &error)
            })
        })?;
        if stale.is_empty() {
            return Ok(0);
        }
        self.with_writer(|_, connection| {
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|error| {
                    sqlite_unavailable("could not begin settled child view repair", &error)
                })?;
            let cleared = conversations::discard_settled_child_views(&tx).map_err(|error| {
                sqlite_unavailable("could not discard settled child views", &error)
            })?;
            tx.commit().map_err(|error| {
                sqlite_unavailable("could not commit settled child view repair", &error)
            })?;
            Ok(cleared)
        })
    }

    /// The writer connection, for a step the tree save does not own (the
    /// custody record), under the same lock.
    pub(crate) fn with_connection<T, E: From<TreeStoreError>>(
        &self,
        work: impl FnOnce(&mut rusqlite::Connection) -> Result<T, E>,
    ) -> Result<T, E> {
        self.with_writer(|_, connection| Ok(work(connection)))
            .unwrap_or_else(|error| Err(error.into()))
    }

    fn with_database<T>(
        &self,
        work: impl FnOnce(&rusqlite::Connection) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        let connection = self
            .connection
            .lock()
            .map_err(TreeStoreError::unavailable)?;
        #[cfg(feature = "test-support")]
        let _settle = plakous::sessions::test_support::commit_trace::SettleGuard;
        work(&connection)
    }

    fn with_writer<T>(
        &self,
        work: impl FnOnce(&mut Writer, &mut rusqlite::Connection) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        let mut connection = self
            .connection
            .lock()
            .map_err(TreeStoreError::unavailable)?;
        connection
            .durability(true)
            .map_err(TreeStoreError::unavailable)?;
        let mut writer = self
            .writer
            .lock()
            .map_err(|_| TreeStoreError::unavailable("tree store lock is poisoned"))?;
        #[cfg(feature = "test-support")]
        let _trace = plakous::sessions::test_support::commit_trace::tree_port();
        #[cfg(feature = "test-support")]
        let _settle = plakous::sessions::test_support::commit_trace::SettleGuard;
        work(&mut writer, &mut connection)
    }
}

impl Writer {
    /// One publish. The image is taken out for the whole save and put back
    /// only by an acknowledged commit, so after any refused, failed or
    /// ambiguous save the next one rebuilds its baseline from current rows.
    fn save(
        &mut self,
        connection: &mut rusqlite::Connection,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
    ) -> Result<(), TreeStoreError> {
        let tree_id = tree.tree_id.as_str();
        let image = self.images.remove(tree_id);
        let tx = connection
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|error| sqlite_unavailable("could not begin agent tree save", &error))?;
        let image = write_tree_in(&tx, tree, claim, image)?;
        commit(tx)?;
        self.images.insert(tree.tree_id.clone(), image);
        Ok(())
    }
}

/// Write the tree's CAS and row changes as a participant in an already
/// opened product transaction. The caller must acknowledge and notify only
/// after that transaction commits.
#[doc(hidden)]
pub fn save_tree_in_product_transaction(
    tx: &rusqlite::Transaction<'_>,
    tree: &ProductAgentTree,
    claim: &CustodyClaim,
) -> Result<(), TreeStoreError> {
    write_tree_in(tx, tree, claim, None).map(drop)
}

fn write_tree_in(
    tx: &rusqlite::Transaction<'_>,
    tree: &ProductAgentTree,
    claim: &CustodyClaim,
    image: Option<TreeImage>,
) -> Result<TreeImage, TreeStoreError> {
    let tree_id = tree.tree_id.as_str();
    crate::orchestration::store::custody::prove_in(tx, tree_id, claim)?;
    let data_version = tx
        .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
        .map_err(|error| sqlite_unavailable("could not read agent tree data version", &error))?;
    let stored = stored_revision(tx, tree_id)?;
    fence_revision(stored, tree.stored_revision, tree.revision)?;
    let image =
        image.and_then(|mut image| image.validate(data_version, stored, claim).then_some(image));
    let image = if let Some(image) = image {
        Some(image)
    } else {
        load_agent_tree(tx, tree_id)
            .map_err(TreeStoreError::corrupt)?
            .map(|baseline| TreeImage::of(baseline.rows(), data_version, claim))
    };
    let image = if let Some(mut image) = image {
        if swap_agent_tree_header(tx, tree)? != 1 {
            let stored = stored_revision(tx, tree_id)?;
            fence_revision(stored, tree.stored_revision, tree.revision)?;
            return Err(TreeStoreError::stale(stored.unwrap_or(0), tree.revision));
        }
        image.write_changes(tx, tree)?.fold_into(&mut image);
        image.acknowledge(tree.revision, data_version);
        image
    } else {
        insert_agent_tree_rows(tx, tree)?;
        TreeImage::of(tree, data_version, claim)
    };
    // A terminal, close or retirement in this save never reaches a child's
    // reader-folded views, so drop the ones it leaves holding an open turn.
    crate::orchestration::store::conversations::discard_settled_tree_child_views(
        tx,
        tree_id,
        |agent| {
            tree.node(agent).map_or(true, |node| {
                !node.active_turn
                    && node.status != crate::orchestration::protocol::NodeStatus::Sealing
            })
        },
    )
    .map_err(|error| sqlite_unavailable("could not discard settled child views", &error))?;
    Ok(image)
}

fn stored_revision(
    tx: &rusqlite::Transaction<'_>,
    tree_id: &str,
) -> Result<Option<u64>, TreeStoreError> {
    tx.query_row(
        "SELECT revision FROM agent_trees WHERE tree_id=?1",
        [tree_id],
        |row| from_i64(row.get(0)?),
    )
    .optional()
    .map_err(|_| TreeStoreError::corrupt("agent tree revision is invalid"))
}

fn commit(tx: rusqlite::Transaction<'_>) -> Result<(), TreeStoreError> {
    tx.commit()
        .map_err(|error| sqlite_unavailable("could not durably commit agent tree", &error))
}

impl TreeStore for SqliteTreeStore {
    fn child_archive_receipt(
        &self,
        tree_id: &str,
        child: &str,
        attempt: &crate::orchestration::protocol::AttemptId,
        head: &str,
        revision: u64,
    ) -> Result<Option<crate::orchestration::tree::ChildArchiveReceipt>, TreeStoreError> {
        self.with_database(|connection| {
            archive_receipts::read(connection, tree_id, child, attempt, head, revision)
        })
    }

    fn delete(
        &self,
        tree_id: &str,
        expected_revision: u64,
        claim: &CustodyClaim,
    ) -> Result<(), TreeStoreError> {
        Self::delete(self, tree_id, expected_revision, claim)
    }

    fn recover_storage(&self) -> Result<(), TreeStoreError> {
        self.with_writer(|_, connection| {
            let tx = connection.transaction()
                .map_err(|error| {
                    sqlite_unavailable("could not probe agent tree storage", &error)
                })?;
            tx.execute_batch("UPDATE product_schema SET fingerprint=fingerprint || 'x' WHERE singleton=1;
                UPDATE product_schema SET fingerprint=substr(fingerprint,1,length(fingerprint)-1) WHERE singleton=1;")
                .map_err(|error| sqlite_unavailable("could not probe agent tree storage", &error))?;
            tx.commit().map_err(|error| sqlite_unavailable("could not probe agent tree storage", &error))?;
            Ok(())
        })?;
        self.storage_waiting
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn storage_unavailable(&self) -> bool {
        self.storage_waiting
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.with_database(|connection| {
            let found = connection
                .query_row(
                    "SELECT 1 FROM agent_trees WHERE tree_id=?1",
                    [tree_id],
                    |_| Ok(()),
                )
                .optional()
                .map_err(|_| {
                    TreeStoreError::unavailable("could not inspect agent tree presence")
                })?;
            Ok(found.is_some())
        })
    }

    fn ids(&self) -> Result<Vec<String>, TreeStoreError> {
        self.with_database(|connection| {
            let mut statement = connection
                .prepare("SELECT tree_id FROM agent_trees ORDER BY tree_id ASC")
                .map_err(|_| TreeStoreError::unavailable("could not query agent trees"))?;
            let rows = statement
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|_| TreeStoreError::unavailable("could not query agent trees"))?;
            let mut ids = Vec::new();
            for row in rows {
                ids.push(row.map_err(|_| TreeStoreError::corrupt("agent tree row is invalid"))?);
            }
            Ok(ids)
        })
    }

    fn save(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
    ) -> Result<Revision, TreeStoreError> {
        let result = self.with_writer(|writer, connection| writer.save(connection, tree, claim));
        if result.is_ok() {
            self.storage_waiting
                .store(false, std::sync::atomic::Ordering::Release);
        } else if matches!(&result, Err(error) if error.kind == crate::orchestration::tree::TreeStoreErrorKind::StorageFull)
        {
            self.storage_waiting
                .store(true, std::sync::atomic::Ordering::Release);
        }
        result?;
        self.notify_commit(&tree.tree_id, TreeChange::Saved(tree));
        Ok(Revision::published(tree.revision))
    }

    fn load(&self, tree_id: &str) -> Result<Option<PersistedTree>, TreeStoreError> {
        crate::orchestration::store::test_support::record_tree_load(&self.path);
        self.with_writer(|writer, connection| {
            writer.images.remove(tree_id);
            let tx = connection
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(|_| TreeStoreError::unavailable("could not start agent tree read"))?;
            let tree = load_agent_tree(&tx, tree_id).map_err(TreeStoreError::corrupt)?;
            let data_version = tx
                .query_row("PRAGMA data_version", [], |row| row.get::<_, i64>(0))
                .map_err(|_| {
                    TreeStoreError::unavailable("could not read agent tree data version")
                })?;
            let custody = crate::orchestration::store::custody::read(&tx, tree_id)?;
            tx.commit()
                .map_err(|_| TreeStoreError::unavailable("could not finish agent tree read"))?;
            if let (Some(tree), Some(custody)) = (&tree, custody) {
                let grant = CustodyClaim {
                    tree_id: tree_id.to_owned(),
                    host: custody.holding.host,
                    fence: custody.fence,
                };
                writer.images.insert(
                    tree_id.to_owned(),
                    TreeImage::of(tree.rows(), data_version, &grant),
                );
            }
            Ok(tree)
        })
    }

    fn custody_port(&self) -> &dyn TreeCustody {
        self
    }
}

impl SqliteTreeStore {
    /// The canonical database path custody is scoped to.
    pub(crate) fn custody_path(&self) -> &Path {
        &self.path
    }

    /// A released tree must not stay resident in another handle's cache.
    pub(crate) fn forget_image(&self, tree_id: &str) {
        if let Ok(mut writer) = self.writer.lock() {
            writer.images.remove(tree_id);
        }
    }
}

pub(crate) fn sqlite_unavailable(phase: &'static str, error: &rusqlite::Error) -> TreeStoreError {
    if error.sqlite_error_code() == Some(ErrorCode::DiskFull) {
        return TreeStoreError::storage_full();
    }
    let category = match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy) => "database_busy",
        Some(ErrorCode::DatabaseLocked) => "database_locked",
        Some(ErrorCode::SystemIoFailure) => "io_failure",
        Some(ErrorCode::CannotOpen) => "cannot_open",
        Some(ErrorCode::ReadOnly) => "read_only",
        Some(_) => "other_sqlite_failure",
        None => "sqlite_api_failure",
    };
    TreeStoreError::unavailable(format!("{phase}: {category}"))
}

pub(crate) fn sqlite_write_error(error: rusqlite::Error, phase: String) -> TreeStoreError {
    let full = error.sqlite_error_code() == Some(ErrorCode::DiskFull);
    drop(error);
    if full {
        TreeStoreError::storage_full()
    } else {
        TreeStoreError::unavailable(phase)
    }
}

#[cfg(test)]
mod tests;

#[cfg(all(test, feature = "test-support"))]
mod cache_tests;
