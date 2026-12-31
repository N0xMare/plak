//! One hosted tree's SQLite authority. Its instance generation is its only
//! custody fence; native file custody is not part of the hosted format.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::hosted::cloud::sql::{
    Admission, Bind, Database, Error, SchemaStep, Sql, admit_in, older_revision_refusal,
    refuse_older, sql_i64,
};
use crate::orchestration::tree::{PersistedTree, ProductAgentTree, TreeStoreError, fence_revision};

use super::cells::CHUNK_SCHEMA;
use super::rows::{load_tree, write_tree};
use super::schema::{ORIGIN_TABLES, PRODUCT_OBJECTS, TREE_OBJECTS, at_revision};

const APP: &str = "plakd.tree";
/// The format cut. Revision 4 adds the origin of transcript rows and notices.
const OLDEST_REVISION: u64 = 3;
const WRITE_REVISION: u64 = 4;
const READABLE_REVISION: u64 = 4;
const IDENTITY: &str = "CREATE TABLE coordinator_tree(singleton INTEGER PRIMARY KEY CHECK(singleton=1),tree_id TEXT NOT NULL,deleted TEXT NOT NULL CHECK(deleted IN('no','yes')))";
const PUBLICATION_OWED: &str = "CREATE TABLE tree_publication_owed(singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision BLOB NOT NULL, due_at INTEGER NOT NULL)";
const REDELIVERY_FAILURES: &str = "CREATE TABLE tree_redelivery_failures(dst TEXT PRIMARY KEY, failures INTEGER NOT NULL) WITHOUT ROWID";

/// A tree store in its coordinator's Durable Object SQLite database.
pub struct DoTreeStore<D> {
    database: D,
    admission: Admission,
    tree_id: String,
    baseline: Mutex<Option<PersistedTree>>,
    invalidate: AtomicBool,
}

impl<D: Database + Send + Sync> DoTreeStore<D> {
    /// Opens the tree and a coordinator-local transport under one admission.
    /// The transport owns its named objects and takes part in each schema
    /// step; the tree still refuses any unclaimed objects or a different
    /// tree identity. `transport` runs after admission in the same transaction.
    pub fn open_with<T>(
        tree_id: String,
        database: D,
        transport_objects: &[&str],
        mut transport_schema: impl FnMut(&D::Tx<'_>, SchemaStep) -> Result<(), TreeStoreError>,
        transport: impl FnOnce(&D::Tx<'_>, &Admission) -> Result<T, TreeStoreError>,
    ) -> Result<(Self, T), TreeStoreError> {
        if !crate::orchestration::tree::valid_id(&tree_id) {
            return Err(TreeStoreError::unavailable(
                "invalid coordinator tree identity",
            ));
        }
        let (admission, component) = database.transaction(|tx| {
            let schema = |tx: &D::Tx<'_>, step| {
                refuse_older(step, OLDEST_REVISION)?;
                admit_tree(tx, step, &tree_id, transport_objects)?;
                transport_schema(tx, step)
            };
            let admission =
                admit_in::<_, TreeStoreError>(tx, APP, WRITE_REVISION, READABLE_REVISION, schema)?;
            let component = transport(tx, &admission)?;
            Ok::<_, TreeStoreError>((admission, component))
        })?;
        Ok((
            Self {
                database,
                admission,
                tree_id,
                baseline: Mutex::new(None),
                invalidate: AtomicBool::new(false),
            },
            component,
        ))
    }

    /// This activation's exact generation. Do not route it through a JS Number.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.admission.generation()
    }

    /// Storage revision, including the coordinator's object protocol tables.
    #[must_use]
    pub fn schema_revision(&self) -> u64 {
        self.admission.schema_revision()
    }

    /// The tree this coordinator holds.
    #[must_use]
    pub fn tree_id(&self) -> &str {
        &self.tree_id
    }

    fn transaction<T>(
        &self,
        tree_id: &str,
        operation: impl FnOnce(&D::Tx<'_>, &mut Option<PersistedTree>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        // Keep cache publication ordered with SQL acknowledgement, including
        // saves that make no revision change. A recursive call must not wait.
        let Ok(mut baseline) = self.baseline.try_lock() else {
            self.invalidate.store(true, Ordering::Relaxed);
            return Err(TreeStoreError::unavailable(
                "coordinator tree transaction is busy",
            ));
        };
        if self.invalidate.swap(false, Ordering::Relaxed) {
            *baseline = None;
        }
        let result = if tree_id == self.tree_id {
            self.database.transaction(|tx| {
                self.admission.require_current(tx)?;
                operation(tx, &mut baseline)
            })
        } else {
            Err(TreeStoreError::not_in_custody("different coordinator tree"))
        };
        if result.is_err() || self.invalidate.swap(false, Ordering::Relaxed) {
            *baseline = None;
        }
        result
    }

    /// Whether the store already holds this tree, without decoding it.
    pub(crate) fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.transaction(tree_id, |tx, _| Ok(revision(tx, tree_id)?.is_some()))
    }

    /// Marks this tree deleted in `coordinator_tree` once Home commits deletion.
    pub(crate) fn mark_deleted(&self) -> Result<(), TreeStoreError> {
        self.read_with(|tx| {
            if tx.run(
                "UPDATE coordinator_tree SET deleted='yes' WHERE singleton=1",
                &[],
            )? != 1
            {
                return Err(bad_schema());
            }
            Ok(())
        })
    }

    /// Whether this tree was marked deleted in `coordinator_tree`.
    pub(crate) fn is_deleted(&self) -> Result<bool, TreeStoreError> {
        self.read_with(|tx| Ok(identity(tx)?.1))
    }

    #[cfg(test)]
    pub(crate) fn load(&self, tree_id: &str) -> Result<Option<PersistedTree>, TreeStoreError> {
        self.transaction(tree_id, |tx, cached| {
            Self::refresh(tx, tree_id, cached)?;
            Ok(cached.clone())
        })
    }

    pub(crate) fn inspect<T>(
        &self,
        read: impl FnOnce(&D::Tx<'_>, Option<&ProductAgentTree>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        let id = &self.tree_id;
        self.transaction(id, |tx, cached| {
            Self::refresh(tx, id, cached)?;
            read(tx, cached.as_ref().map(PersistedTree::rows))
        })
    }

    pub(crate) fn read_with<T>(
        &self,
        read: impl FnOnce(&D::Tx<'_>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        self.transaction(&self.tree_id, |tx, _| read(tx))
    }
    pub(crate) fn update_with<T>(
        &self,
        update: impl FnOnce(&D::Tx<'_>, &mut ProductAgentTree) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        self.coordinate(|tx, tree| {
            update(
                tx,
                tree.as_mut()
                    .ok_or_else(|| TreeStoreError::unavailable("tree genesis is not published"))?,
            )
        })
    }

    pub(crate) fn coordinate<T>(
        &self,
        update: impl FnOnce(&D::Tx<'_>, &mut Option<ProductAgentTree>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        self.coordinate_if_applied(|tx, baseline, draft| {
            *draft = baseline.cloned().map(PersistedTree::into_rows);
            update(tx, draft)
        })
    }

    /// Protocol duplicates and fences can finish without taking a mutable copy.
    pub(crate) fn coordinate_if_applied<T>(
        &self,
        update: impl FnOnce(
            &D::Tx<'_>,
            Option<&PersistedTree>,
            &mut Option<ProductAgentTree>,
        ) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        let tree_id = &self.tree_id;
        self.transaction(tree_id, |tx, cached| {
            Self::refresh(tx, tree_id, cached)?;
            let mut tree = None;
            let result = update(tx, cached.as_ref(), &mut tree)?;
            if let Some(tree) = tree
                && cached
                    .as_ref()
                    .is_none_or(|old| old.rows().revision != tree.revision)
            {
                Self::publish(tx, cached.as_ref(), &tree)?;
                Self::discard_settled(tx, tree_id)?;
                *cached = Some(PersistedTree::hosted_publication(tree));
            }
            Ok(result)
        })
    }

    // The admission fence in transaction() scopes this cache to one generation.
    fn refresh(
        tx: &D::Tx<'_>,
        tree_id: &str,
        cached: &mut Option<PersistedTree>,
    ) -> Result<(), TreeStoreError> {
        if cached.as_ref().map(|tree| tree.rows().revision) != revision(tx, tree_id)? {
            *cached = load_tree(tx, tree_id)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn assert_hosted_baseline(&self) -> Result<(), TreeStoreError> {
        let id = &self.tree_id;
        self.transaction(id, |tx, cached| {
            let baseline = cached
                .as_ref()
                .ok_or_else(|| TreeStoreError::corrupt("coordinator did not cache a baseline"))?;
            let cached = baseline.rows();
            let fresh = load_tree(tx, id)?
                .ok_or_else(|| TreeStoreError::corrupt("coordinator did not publish rows"))?;
            let fresh = fresh.rows();
            assert_eq!(cached.nodes(), fresh.nodes());
            assert_eq!(cached.grants(), fresh.grants());
            assert_eq!(cached.attempts(), fresh.attempts());
            assert_eq!(cached.candidates(), fresh.candidates());
            assert_eq!(cached.workspaces(), fresh.workspaces());
            assert_eq!(cached.messages(), fresh.messages());
            assert_eq!(cached.operations(), fresh.operations());
            assert_eq!(cached.retired_children(), fresh.retired_children());
            assert_eq!(cached.commands(), fresh.commands());
            assert_eq!(cached.feed_cursors(), fresh.feed_cursors());
            assert_eq!(cached.epochs(), fresh.epochs());
            assert_eq!(cached.runner_ancestors(), fresh.runner_ancestors());
            assert_eq!(cached.stored_revision, fresh.stored_revision);
            assert_eq!(cached.state, fresh.state);
            assert_eq!(cached.header_snapshot(), fresh.header_snapshot());
            for id in cached.nodes().keys() {
                assert_eq!(cached.hosted_mail_ids(id), fresh.hosted_mail_ids(id));
                assert_eq!(cached.hosted_active_turn(id), fresh.hosted_active_turn(id));
            }
            Ok(())
        })
    }

    fn publish(
        tx: &D::Tx<'_>,
        cached: Option<&PersistedTree>,
        tree: &ProductAgentTree,
    ) -> Result<(), TreeStoreError> {
        let old = cached.map(PersistedTree::rows);
        let stored = old.map(|tree| tree.revision);
        fence_revision(stored, tree.stored_revision, tree.revision)?;
        if stored.is_none() && identity(tx)?.1 {
            return Err(TreeStoreError::not_in_custody(
                "coordinator tree was deleted",
            ));
        }
        write_tree(tx, old, tree)
    }

    fn discard_settled(tx: &D::Tx<'_>, tree_id: &str) -> Result<(), TreeStoreError> {
        super::conversations::discard_hosted_settled_views(tx, tree_id)
            .map_err(|error| super::write_error(error, "could not discard settled child views"))
    }
}

fn admit_tree(
    tx: &impl Sql,
    step: SchemaStep,
    tree_id: &str,
    transport_objects: &[&str],
) -> Result<(), TreeStoreError> {
    let objects = [
        ("coordinator_tree", IDENTITY),
        ("tree_cell_chunks", CHUNK_SCHEMA),
        ("tree_publication_owed", PUBLICATION_OWED),
        ("tree_redelivery_failures", REDELIVERY_FAILURES),
    ]
    .iter()
    .chain(TREE_OBJECTS)
    .chain(PRODUCT_OBJECTS);
    if transport_objects
        .iter()
        .any(|name| *name == "cloud_admission" || objects.clone().any(|(owned, _)| owned == name))
    {
        return Err(bad_schema());
    }
    let mut catalog = Vec::new();
    tx.visit(
        "SELECT name,sql FROM sqlite_schema WHERE substr(name,1,4)<>'_cf_' AND substr(name,1,7)<>'sqlite_' AND name<>'cloud_admission' LIMIT 128",
        &[],
        |row| {
            catalog.push((row.text(0)?.to_owned(), row.text(1)?.to_owned()));
            Ok(())
        },
    )?;
    if catalog.len() == 128 {
        return Err(bad_schema());
    }
    match step {
        SchemaStep::Create(revision) if catalog.is_empty() => {
            for object in objects {
                tx.run(&at_revision(object, revision), &[])?;
            }
            if tx.run(
                "INSERT INTO coordinator_tree VALUES(1,?1,'no')",
                &[Bind::Text(tree_id)],
            )? != 1
            {
                return Err(bad_schema());
            }
        }
        SchemaStep::Validate(revision) => {
            catalog.retain(|(name, _)| !transport_objects.contains(&name.as_str()));
            for object in objects {
                let ddl = at_revision(object, revision);
                let Some(index) = catalog
                    .iter()
                    .position(|(found, actual)| found == object.0 && *actual == ddl)
                else {
                    return Err(bad_schema());
                };
                catalog.swap_remove(index);
            }
            if !catalog.is_empty() {
                return Err(bad_schema());
            }
            if identity(tx)?.0 != tree_id {
                return Err(TreeStoreError::not_in_custody("different coordinator tree"));
            }
        }
        SchemaStep::MigrateTo(4) => {
            for table in ORIGIN_TABLES {
                tx.run(&format!("ALTER TABLE {table} ADD COLUMN origin TEXT"), &[])?;
            }
        }
        _ => return Err(bad_schema()),
    }
    Ok(())
}

/// Read-only check of whether a refused older-revision tree was already marked
/// deleted before the format cut deploy, so its alarm can finish erasing it
/// without writing anything to the refused store.
pub(crate) fn is_deleted_refused<D: Database>(database: &D) -> Result<bool, TreeStoreError> {
    database.transaction(|tx| {
        let has_table = tx
            .optional(
                "SELECT name FROM sqlite_schema WHERE type='table' AND name='coordinator_tree'",
                &[],
                |_| Ok(()),
            )?
            .is_some();
        if !has_table {
            return Ok(false);
        }
        Ok(tx
            .optional(
                "SELECT deleted FROM coordinator_tree WHERE singleton=1",
                &[],
                |row| Ok(row.text(0)? == "yes"),
            )?
            .unwrap_or(false))
    })
}

fn identity(tx: &impl Sql) -> Result<(String, bool), TreeStoreError> {
    tx.optional(
        "SELECT tree_id,deleted FROM coordinator_tree WHERE singleton=1",
        &[],
        |row| {
            let deleted = match row.text(1)? {
                "no" => false,
                "yes" => true,
                _ => return Err(Error::Shape),
            };
            Ok((row.text(0)?.to_owned(), deleted))
        },
    )?
    .ok_or_else(bad_schema)
}

fn revision(tx: &impl Sql, tree_id: &str) -> Result<Option<u64>, TreeStoreError> {
    Ok(tx.optional(
        concat!(
            "SELECT ",
            sql_i64!("revision"),
            " FROM agent_trees WHERE tree_id=?1"
        ),
        &[Bind::Text(tree_id)],
        |row| u64::try_from(row.i64(0)?).map_err(|_| Error::Shape),
    )?)
}

impl From<Error> for TreeStoreError {
    fn from(error: Error) -> Self {
        match error {
            Error::Fenced => Self::not_in_custody("stale tree coordinator generation"),
            Error::NewerRevision { stored, readable } => Self {
                kind: crate::orchestration::tree::TreeStoreErrorKind::NewerRevision {
                    stored,
                    readable,
                },
                detail: format!(
                    "tree store revision {stored} exceeds readable revision {readable}"
                ),
            },
            Error::OlderRevision { stored, supported } => Self {
                kind: crate::orchestration::tree::TreeStoreErrorKind::OlderRevision {
                    stored,
                    supported,
                },
                detail: older_revision_refusal("tree", stored, supported),
            },
            Error::Shape | Error::Admission => bad_schema(),
            _ => super::write_error(error, "could not access coordinator tree SQL"),
        }
    }
}

fn bad_schema() -> TreeStoreError {
    TreeStoreError::corrupt("coordinator tree SQL schema or row is invalid")
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[path = "migration_tests.rs"]
mod migration_tests;
