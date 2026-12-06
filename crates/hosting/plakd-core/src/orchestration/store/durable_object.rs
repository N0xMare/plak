//! One hosted tree's SQLite authority. Its instance generation is its only
//! custody fence; native file custody is not part of the hosted format.

use std::collections::BTreeSet;

use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

use crate::hosted::cloud::sql::{
    Admission, Bind, Database, SchemaStep, Sql as HostedSql, admit_in,
};
use crate::orchestration::tree::{
    CustodyClaim, CustodyError, CustodyHolding, CustodyHost, CustodyRecord, HolderGone,
    HostInstance, PersistedTree, ProductAgentTree, Revision, TreeCustody, TreeStore,
    TreeStoreError, fence_revision,
};

use super::image::TreeImage;
use super::rows::{delete_tree, insert_tree, load_tree, swap_agent_tree_header};
use super::schema::{COORDINATOR_PRODUCT_OBJECTS, SCHEMA_OBJECTS};
use super::sql::{self, CHUNK_SCHEMA, HostedRows, integer_projection, projection};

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
    admitted_at_ms: u64,
    baseline: Mutex<Option<Baseline>>,
    invalidate: AtomicBool,
}

struct Baseline {
    generation: u64,
    revision: u64,
    image: TreeImage,
    rows: Option<PersistedTree>,
}

impl<D: Database + Send + Sync> DoTreeStore<D> {
    /// Opens one tree and advances its durable generation. Call once on
    /// activation, with the SQL database from that exact object.
    pub fn open(tree_id: String, database: D, admitted_at_ms: u64) -> Result<Self, TreeStoreError> {
        Self::open_with(
            tree_id,
            database,
            admitted_at_ms,
            &[],
            |_, _| Ok(()),
            |_, _| Ok(()),
        )
        .map(|(store, ())| store)
    }

    /// Opens the tree and a coordinator-local transport under one admission.
    /// The transport owns its named objects and takes part in each schema
    /// step; the tree still refuses any unclaimed objects or a different
    /// tree identity. `transport` runs after admission in the same transaction.
    pub fn open_with<T>(
        tree_id: String,
        database: D,
        admitted_at_ms: u64,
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
            Self::with_admission(tree_id, database, admission, admitted_at_ms)?,
            component,
        ))
    }

    fn with_admission(
        tree_id: String,
        database: D,
        admission: Admission,
        admitted_at_ms: u64,
    ) -> Result<Self, TreeStoreError> {
        let fence = admission.generation();
        // The TreeStore protocol also carries native custody claims. This
        // identity is only a local claim; runner binds have their own identity.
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
            admitted_at_ms,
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

    /// Local tree authority used with the shared TreeStore interface.
    #[must_use]
    pub fn claim(&self) -> &CustodyClaim {
        &self.claim
    }

    fn transaction<T>(
        &self,
        tree_id: &str,
        operation: impl FnOnce(&D::Tx<'_>, &mut Option<Baseline>) -> Result<T, TreeStoreError>,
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
            let image = self.publish(tx, cached, tree)?;
            let extra = alongside(tx)?;
            // An external save can carry process-local state. Cache rows
            // only after reconstructing them from the committed tables.
            self.finish_publication(tx, cached, tree, image, None)?;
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
            let mut tree = self
                .load_baseline(tx, tree_id, cached)?
                .map(PersistedTree::into_rows);
            let original = tree.as_ref().map(|tree| tree.revision);
            let result = update(tx, &mut tree)?;
            if let Some(tree) = &tree
                && Some(tree.revision) != original
            {
                let image = self.publish(tx, cached, tree)?;
                self.finish_publication(
                    tx,
                    cached,
                    tree,
                    image,
                    Some(PersistedTree::hosted_publication(tree)),
                )?;
            }
            Ok(result)
        })
    }

    fn load_baseline(
        &self,
        tx: &D::Tx<'_>,
        tree_id: &str,
        cached: &mut Option<Baseline>,
    ) -> Result<Option<PersistedTree>, TreeStoreError> {
        let revision = revision(tx, tree_id)?;
        if let Some(rows) = cached
            .as_ref()
            .filter(|baseline| {
                baseline.generation == self.generation() && Some(baseline.revision) == revision
            })
            .and_then(|baseline| baseline.rows.as_ref())
        {
            return Ok(Some(rows.clone()));
        }
        let tree = load_tree(&HostedRows(tx), tree_id)?;
        *cached = tree.as_ref().map(|rows| Baseline {
            generation: self.generation(),
            revision: rows.rows().revision,
            image: TreeImage::hosted(rows.rows()),
            rows: Some(rows.clone()),
        });
        Ok(tree)
    }

    #[cfg(test)]
    pub(crate) fn assert_hosted_baseline(&self) -> Result<(), TreeStoreError> {
        let id = &self.claim.tree_id;
        self.transaction(id, |tx, cached| {
            let baseline = cached
                .as_ref()
                .ok_or_else(|| TreeStoreError::corrupt("coordinator did not cache a baseline"))?;
            let cached = baseline
                .rows
                .as_ref()
                .ok_or_else(|| TreeStoreError::corrupt("coordinator did not cache rows"))?
                .rows();
            let fresh = load_tree(&HostedRows(tx), id)?
                .ok_or_else(|| TreeStoreError::corrupt("coordinator did not publish rows"))?;
            let fresh = fresh.rows();
            let image = TreeImage::hosted(fresh);
            assert_eq!(baseline.image, image);
            assert_eq!(TreeImage::hosted(cached), image);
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
        &self,
        tx: &D::Tx<'_>,
        cached: &mut Option<Baseline>,
        tree: &ProductAgentTree,
    ) -> Result<TreeImage, TreeStoreError> {
        let tree_id = &tree.tree_id;
        let stored = revision(tx, tree_id)?;
        fence_revision(stored, tree.stored_revision, tree.revision)?;
        let rows = HostedRows(tx);
        let generation = self.generation();
        Ok(if let Some(stored) = stored {
            let mut image = match cached.take() {
                Some(baseline)
                    if baseline.generation == generation && baseline.revision == stored =>
                {
                    baseline.image
                }
                _ => {
                    let baseline = load_tree(&rows, tree_id)?.ok_or_else(|| {
                        TreeStoreError::corrupt("tree disappeared inside its transaction")
                    })?;
                    TreeImage::hosted(baseline.rows())
                }
            };
            if swap_agent_tree_header(&rows, tree)? != 1 {
                return Err(TreeStoreError::stale(stored, tree.revision));
            }
            image.write_changes(&rows, tree)?.fold_into(&mut image);
            #[cfg(not(target_arch = "wasm32"))]
            image.acknowledge(tree.revision, 0);
            image
        } else {
            if identity(tx)?.1 {
                return Err(TreeStoreError::not_in_custody(
                    "coordinator tree was deleted",
                ));
            }
            insert_tree(&rows, tree)?;
            TreeImage::hosted(tree)
        })
    }

    fn finish_publication(
        &self,
        tx: &D::Tx<'_>,
        cached: &mut Option<Baseline>,
        tree: &ProductAgentTree,
        image: TreeImage,
        rows: Option<PersistedTree>,
    ) -> Result<(), TreeStoreError> {
        super::conversations::discard_hosted_settled_views(&HostedRows(tx), &tree.tree_id)
            .map_err(|error| {
                super::write_error(error, "could not discard settled child views".to_owned())
            })?;
        *cached = Some(Baseline {
            generation: self.generation(),
            revision: tree.revision,
            image,
            rows,
        });
        Ok(())
    }
}

impl<D: Database + Send + Sync> TreeStore for DoTreeStore<D> {
    fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.transaction(tree_id, |tx, _| Ok(revision(tx, tree_id)?.is_some()))
    }

    fn ids(&self) -> Result<Vec<String>, TreeStoreError> {
        let id = &self.claim.tree_id;
        Ok(self.exists(id)?.then(|| id.clone()).into_iter().collect())
    }

    fn load(&self, tree_id: &str) -> Result<Option<PersistedTree>, TreeStoreError> {
        self.transaction(tree_id, |tx, cached| {
            self.load_baseline(tx, tree_id, cached)
        })
    }

    fn save(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
    ) -> Result<Revision, TreeStoreError> {
        self.save_with(tree, claim, |_| Ok(()))
            .map(|(revision, ())| revision)
    }

    fn delete(
        &self,
        tree_id: &str,
        expected_revision: u64,
        claim: &CustodyClaim,
    ) -> Result<(), TreeStoreError> {
        self.transaction(tree_id, |tx, cached| {
            self.require_claim(claim)?;
            if let Some(stored) = revision(tx, tree_id)? {
                fence_revision(Some(stored), expected_revision, expected_revision)?;
                // All product conversations belong to this coordinator.
                tx.run("DELETE FROM sessions", &[])?;
                tx.run("DELETE FROM conversation_ids", &[])?;
                tx.run("DELETE FROM identity_bindings", &[])?;
                delete_tree(&HostedRows(tx), tree_id)?;
                tx.run("DELETE FROM tree_cell_chunks", &[])?;
                if tx.run(
                    "UPDATE coordinator_tree SET deleted='yes' WHERE singleton=1 AND deleted='no'",
                    &[],
                )? != 1
                {
                    return Err(bad_schema());
                }
            }
            *cached = None;
            Ok(())
        })
    }

    fn custody_port(&self) -> &dyn TreeCustody {
        self
    }
}

impl<D: Database + Send + Sync> TreeCustody for DoTreeStore<D> {
    fn custody_scope(&self) -> String {
        format!("do:{}", self.claim.tree_id)
    }

    fn custody(&self, tree_id: &str) -> Result<Option<CustodyRecord>, TreeStoreError> {
        self.transaction(tree_id, |_, _| {
            Ok(Some(CustodyRecord {
                fence: self.claim.fence,
                holding: CustodyHolding {
                    host: self.claim.host.clone(),
                    claimed_at_ms: self.admitted_at_ms,
                    renewed_at_ms: self.admitted_at_ms,
                },
                released: false,
            }))
        })
    }

    fn held_custody_instances(&self) -> Result<BTreeSet<HostInstance>, TreeStoreError> {
        self.transaction(&self.claim.tree_id, |_, _| {
            Ok(BTreeSet::from([self.claim.host.instance]))
        })
    }

    fn take_custody(
        &self,
        tree_id: &str,
        host: &CustodyHost,
        _takeover: Option<&HolderGone>,
    ) -> Result<CustodyClaim, CustodyError> {
        self.transaction(tree_id, |_, _| {
            if *host != self.claim.host {
                return Err(TreeStoreError::not_in_custody(
                    "tree custody belongs to its coordinator generation",
                ));
            }
            Ok(self.claim.clone())
        })
        .map_err(CustodyError::from)
    }

    fn renew_custody(&self, claim: &CustodyClaim) -> Result<(), CustodyError> {
        self.prove_custody(claim)
    }

    fn release_custody(&self, _claim: &CustodyClaim) -> Result<(), CustodyError> {
        self.transaction(&self.claim.tree_id, |_, _| Err(object_custody()))
            .map_err(CustodyError::from)
    }

    fn prove_custody(&self, claim: &CustodyClaim) -> Result<(), CustodyError> {
        self.transaction(&claim.tree_id, |_, _| self.require_claim(claim))
            .map_err(CustodyError::from)
    }

    fn break_custody(&self, _tree_id: &str) -> Result<Option<CustodyRecord>, CustodyError> {
        self.transaction(&self.claim.tree_id, |_, _| Err(object_custody()))
            .map_err(CustodyError::from)
    }
}

fn object_custody() -> TreeStoreError {
    TreeStoreError::unavailable("tree custody changes only on coordinator activation")
}

fn admit_tree(
    tx: &impl HostedSql,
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

fn identity(tx: &impl HostedSql) -> Result<(String, bool), TreeStoreError> {
    tx.optional(
        "SELECT tree_id,deleted FROM coordinator_tree WHERE singleton=1",
        &[],
        |row| {
            let deleted = match row.text(1)? {
                "no" => false,
                "yes" => true,
                _ => return Err(crate::hosted::cloud::sql::Error::Shape),
            };
            Ok((row.text(0)?.to_owned(), deleted))
        },
    )?
    .ok_or_else(bad_schema)
}

fn revision(tx: &impl HostedSql, tree_id: &str) -> Result<Option<u64>, TreeStoreError> {
    Ok(tx.optional(
        projection!(
            "SELECT ",
            ("revision"),
            " FROM agent_trees WHERE tree_id=?1"
        ),
        &[Bind::Text(tree_id)],
        |row| u64::try_from(row.i64(0)?).map_err(|_| crate::hosted::cloud::sql::Error::Shape),
    )?)
}

impl From<crate::hosted::cloud::sql::Error> for TreeStoreError {
    fn from(error: crate::hosted::cloud::sql::Error) -> Self {
        use crate::hosted::cloud::sql::Error;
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
            _ => super::write_error(
                sql::Error::Hosted(error),
                "could not access coordinator tree SQL".to_owned(),
            ),
        }
    }
}

fn bad_schema() -> TreeStoreError {
    TreeStoreError::corrupt("coordinator tree SQL schema or row is invalid")
}
