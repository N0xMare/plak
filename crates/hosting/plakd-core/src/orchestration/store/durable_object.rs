//! One hosted tree's SQLite authority. Its instance generation is its only
//! custody fence; native file custody is not part of the hosted format.

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::hosted::cloud::sql::{
    Admission, Bind, Database, Error, SchemaStep, Sql, admit_in, sql_i64,
};
use crate::orchestration::tree::{
    CustodyClaim, CustodyHost, HostInstance, PersistedTree, ProductAgentTree, Revision,
    TreeStoreError, fence_revision,
};

use super::cells::CHUNK_SCHEMA;
use super::rows::{load_tree, write_tree};
use super::schema::{COORDINATOR_PRODUCT_OBJECTS, SCHEMA_OBJECTS};

const APP: &str = "plakd.tree";
const FORMAT: u64 = 1;
const IDENTITY: &str = "CREATE TABLE coordinator_tree(singleton INTEGER PRIMARY KEY CHECK(singleton=1),tree_id TEXT NOT NULL,deleted TEXT NOT NULL CHECK(deleted IN('no','yes')))";

// Native file custody is not part of the coordinator's schema.
const OBJECTS: &[&str] = &[
    "agent_trees",
    "agent_nodes",
    "agent_grants",
    "agent_operations",
    "agent_messages",
    "agent_attempts",
    "agent_attempts_request_key",
    "agent_candidates",
    "agent_workspaces",
    "agent_commands",
    "agent_feed_cursors",
    "agent_nodes_tree",
    "child_conversations",
    "node_session_heads",
    "agent_tree_epochs",
    "agent_tree_runner_ancestors",
    "agent_retired_children",
];

/// A tree store in its coordinator's Durable Object SQLite database.
pub struct DoTreeStore<D> {
    database: D,
    admission: Admission,
    claim: CustodyClaim,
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
            let admission = admit_in::<_, TreeStoreError>(tx, APP, FORMAT, FORMAT, |tx, step| {
                admit_tree(tx, step, &tree_id, transport_objects)?;
                transport_schema(tx, step)
            })?;
            let component = transport(tx, &admission)?;
            Ok::<_, TreeStoreError>((admission, component))
        })?;
        Ok((
            Self::with_admission(tree_id, database, admission)?,
            component,
        ))
    }

    fn with_admission(
        tree_id: String,
        database: D,
        admission: Admission,
    ) -> Result<Self, TreeStoreError> {
        let fence = admission.generation();
        // This identity is only a local claim; runner binds have their own
        // identity.
        let host = CustodyHost {
            host_id: tree_id.clone(),
            instance: HostInstance::parse(&format!("0-{fence:016x}"))
                .map_err(TreeStoreError::corrupt)?,
            binary: None,
            host_name: "tree coordinator".to_owned(),
        };
        Ok(Self {
            database,
            admission,
            claim: CustodyClaim {
                tree_id,
                host,
                fence,
            },
            baseline: Mutex::new(None),
            invalidate: AtomicBool::new(false),
        })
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

    /// This coordinator generation's claim over its tree.
    #[must_use]
    pub fn claim(&self) -> &CustodyClaim {
        &self.claim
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
        let result = if tree_id == self.claim.tree_id {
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

    fn require_claim(&self, claim: &CustodyClaim) -> Result<(), TreeStoreError> {
        if *claim != self.claim {
            return Err(TreeStoreError::not_in_custody("stale tree custody claim"));
        }
        Ok(())
    }

    /// Whether the store already holds this tree, without decoding it.
    pub(crate) fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.transaction(tree_id, |tx, _| Ok(revision(tx, tree_id)?.is_some()))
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
        let id = &self.claim.tree_id;
        self.transaction(id, |tx, cached| {
            Self::refresh(tx, id, cached)?;
            read(tx, cached.as_ref().map(PersistedTree::rows))
        })
    }

    pub(crate) fn read_with<T>(
        &self,
        read: impl FnOnce(&D::Tx<'_>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        self.transaction(&self.claim.tree_id, |tx, _| read(tx))
    }
    /// Publishes a tree and additional coordinator-local SQL in one fenced
    /// transaction. The callback sees the proposed tree rows and must not
    /// mutate the tree tables or dispatch effects; any refusal rolls the
    /// whole publication back.
    pub fn save_with<T>(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
        alongside: impl FnOnce(&D::Tx<'_>) -> Result<T, TreeStoreError>,
    ) -> Result<(Revision, T), TreeStoreError> {
        let tree_id = &tree.tree_id;
        self.transaction(tree_id, |tx, cached| {
            self.require_claim(claim)?;
            Self::refresh(tx, tree_id, cached)?;
            Self::publish(tx, cached.as_ref(), tree)?;
            let extra = alongside(tx)?;
            // An external save can carry process-local state. Cache rows
            // only after reconstructing them from the committed tables.
            Self::discard_settled(tx, tree_id)?;
            *cached = None;
            Ok((Revision::published(tree.revision), extra))
        })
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
        let tree_id = &self.claim.tree_id;
        self.transaction(tree_id, |tx, cached| {
            Self::refresh(tx, tree_id, cached)?;
            let mut tree = cached.clone().map(PersistedTree::into_rows);
            let result = update(tx, &mut tree)?;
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
        let id = &self.claim.tree_id;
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
    if transport_objects.iter().any(|name| {
        OBJECTS.contains(name)
            || COORDINATOR_PRODUCT_OBJECTS.contains(name)
            || matches!(
                *name,
                "cloud_admission" | "coordinator_tree" | "tree_cell_chunks"
            )
    }) {
        return Err(bad_schema());
    }
    let product_objects = SCHEMA_OBJECTS
        .iter()
        .copied()
        .filter(|(name, _)| COORDINATOR_PRODUCT_OBJECTS.contains(name));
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
    let objects = [
        ("coordinator_tree", IDENTITY),
        ("tree_cell_chunks", CHUNK_SCHEMA),
    ]
    .into_iter()
    .chain(
        SCHEMA_OBJECTS
            .iter()
            .copied()
            .filter(|(name, _)| OBJECTS.contains(name)),
    )
    .chain(product_objects)
    .map(|(name, ddl)| (name, hosted_ddl(ddl)));
    match step {
        SchemaStep::Create(FORMAT) if catalog.is_empty() => {
            for (_, ddl) in objects {
                tx.run(&ddl, &[])?;
            }
            if tx.run(
                "INSERT INTO coordinator_tree VALUES(1,?1,'no')",
                &[Bind::Text(tree_id)],
            )? != 1
            {
                return Err(bad_schema());
            }
        }
        SchemaStep::Validate(FORMAT) => {
            catalog.retain(|(name, _)| !transport_objects.contains(&name.as_str()));
            for (name, ddl) in objects {
                let Some(index) = catalog
                    .iter()
                    .position(|(found, actual)| found == name && actual == &ddl)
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
        _ => return Err(bad_schema()),
    }
    Ok(())
}

// The application codec still validates decoded JSON. SQLite sees either
// inline JSON (the original CHECK) or a reference, never a JSON fragment.
fn hosted_ddl(ddl: &str) -> String {
    const REQUEST_KEY_INDEX: &str = "ON agent_attempts(tree_id,request_key)";
    if ddl.contains(REQUEST_KEY_INDEX) {
        // A chunk reference also contains its owning row. Index only the
        // content digest for chunked request keys, with a distinct storage
        // class so no inline text can collide with a digest.
        return ddl.replace(
            REQUEST_KEY_INDEX,
            "ON agent_attempts(tree_id,CASE typeof(request_key) WHEN 'blob' THEN CAST(json_extract(CAST(request_key AS TEXT),'$.digest') AS BLOB) ELSE request_key END)",
        );
    }
    [
        ("forked_from", "forked_from IS NULL OR json_valid(forked_from)"),
        ("applied_terminal_read_seqs", "json_valid(applied_terminal_read_seqs) AND json_type(applied_terminal_read_seqs)='array'"),
        ("commits", "json_valid(commits) AND json_type(commits)='array'"),
        ("summary", "json_valid(summary) AND length(CAST(summary AS BLOB))<=2097152"),
        ("state", "json_valid(state) AND json_type(state,'$.calls') IS NULL AND json_type(state,'$.open_turns') IS NULL AND json_type(state,'$.processes') IS NULL"),
        ("row", "json_valid(row) AND json_type(row,'$.kind')='text'"),
        ("value", "json_valid(value)"),
    ]
    .into_iter()
    .find(|(_, check)| ddl.contains(check))
    .map_or_else(|| ddl.to_owned(), |(column, check)| {
        ddl.replace(check, &format!("CASE WHEN typeof({column})='blob' THEN 1 ELSE ({check}) END"))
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
            Error::Shape | Error::Admission => bad_schema(),
            _ => super::write_error(error, "could not access coordinator tree SQL"),
        }
    }
}

fn bad_schema() -> TreeStoreError {
    TreeStoreError::corrupt("coordinator tree SQL schema or row is invalid")
}
