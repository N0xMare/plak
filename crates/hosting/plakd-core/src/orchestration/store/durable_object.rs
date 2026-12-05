//! One hosted tree's SQLite authority. Its instance generation is its only
//! custody fence; native file custody is not part of the hosted format.

use std::collections::BTreeSet;

use js_sys::Function;

use crate::hosted::cloud::sql::{Admission, Bind, Database, DoDatabase, Sql as HostedSql, admit};
use crate::orchestration::tree::{
    CustodyClaim, CustodyError, CustodyHolding, CustodyHost, CustodyRecord, HolderGone,
    HostInstance, PersistedTree, ProductAgentTree, Revision, TreeCustody, TreeStore,
    TreeStoreError, fence_revision,
};

use super::image::TreeImage;
use super::rows::{
    delete_agent_tree_rows, insert_agent_tree_rows, load_agent_tree, swap_agent_tree_header,
};
use super::schema::SCHEMA_OBJECTS;
use super::sql::{self, Transaction, integer_projection, projection};

const APP: &str = "plakd.tree";
const FORMAT: u64 = 1;
const IDENTITY: &str = "CREATE TABLE coordinator_tree(singleton INTEGER PRIMARY KEY CHECK(singleton=1),tree_id TEXT NOT NULL,deleted TEXT NOT NULL CHECK(deleted IN('no','yes')))";

// Keep product intents, projections, and native process custody out of the
// tree-only schema until the coordinator composes their admissions.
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
pub struct DoTreeStore {
    database: DoDatabase,
    admission: Admission,
    claim: CustodyClaim,
    admitted_at_ms: u64,
}

impl DoTreeStore {
    /// Opens one tree and advances its durable generation. Call once on
    /// activation, with the trusted SQL callback from that exact DO.
    pub fn open(tree_id: String, host: Function) -> Result<Self, TreeStoreError> {
        if !crate::orchestration::tree::valid_id(&tree_id) {
            return Err(TreeStoreError::unavailable(
                "invalid coordinator tree identity",
            ));
        }
        let database = DoDatabase::new(host)?;
        let admission = admit::<_, TreeStoreError>(&database, APP, FORMAT, |tx, prior| {
            admit_tree(tx, prior, &tree_id)
        })?;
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
        #[expect(clippy::cast_sign_loss, reason = "clamped Unix timestamp")]
        let admitted_at_ms = js_sys::Date::now().max(0.0) as u64;
        Ok(Self {
            database,
            admission,
            claim: CustodyClaim {
                tree_id,
                host,
                fence,
            },
            admitted_at_ms,
        })
    }

    /// This activation's exact generation. Do not route it through a JS Number.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.admission.generation()
    }

    /// Local tree authority used with the shared TreeStore interface.
    #[must_use]
    pub fn claim(&self) -> &CustodyClaim {
        &self.claim
    }

    fn transaction<T>(
        &self,
        tree_id: &str,
        operation: impl FnOnce(&Transaction<'_>) -> Result<T, TreeStoreError>,
    ) -> Result<T, TreeStoreError> {
        if tree_id != self.claim.tree_id {
            return Err(TreeStoreError::not_in_custody("different coordinator tree"));
        }
        self.database.transaction(|tx| {
            self.admission.require_current(tx)?;
            operation(tx)
        })
    }

    fn require_claim(&self, claim: &CustodyClaim) -> Result<(), TreeStoreError> {
        if *claim != self.claim {
            return Err(TreeStoreError::not_in_custody("stale tree custody claim"));
        }
        Ok(())
    }
    /// Publishes a tree and additional coordinator-local SQL in one fenced
    /// transaction. The callback sees the proposed tree rows and must not
    /// dispatch effects; any refusal rolls the whole publication back.
    pub fn save_with<T>(
        &self,
        tree: &ProductAgentTree,
        claim: &CustodyClaim,
        alongside: impl FnOnce(&Transaction<'_>) -> Result<T, TreeStoreError>,
    ) -> Result<(Revision, T), TreeStoreError> {
        let tree_id = &tree.tree_id;
        self.transaction(tree_id, |tx| {
            self.require_claim(claim)?;
            let stored = revision(tx, tree_id)?;
            fence_revision(stored, tree.stored_revision, tree.revision)?;
            if let Some(stored) = stored {
                let baseline = load_agent_tree(tx, tree_id)
                    .map_err(TreeStoreError::corrupt)?
                    .ok_or_else(|| {
                        TreeStoreError::corrupt("tree disappeared inside its transaction")
                    })?;
                if swap_agent_tree_header(tx, tree)? != 1 {
                    return Err(TreeStoreError::stale(stored, tree.revision));
                }
                TreeImage::of(baseline.rows()).write_changes(tx, tree)?;
            } else {
                if identity(tx)?.1 {
                    return Err(TreeStoreError::not_in_custody(
                        "coordinator tree was deleted",
                    ));
                }
                insert_agent_tree_rows(tx, tree)?;
            }
            Ok((Revision::published(tree.revision), alongside(tx)?))
        })
    }
}

impl TreeStore for DoTreeStore {
    fn exists(&self, tree_id: &str) -> Result<bool, TreeStoreError> {
        self.transaction(tree_id, |tx| Ok(revision(tx, tree_id)?.is_some()))
    }

    fn ids(&self) -> Result<Vec<String>, TreeStoreError> {
        let id = &self.claim.tree_id;
        Ok(self.exists(id)?.then(|| id.clone()).into_iter().collect())
    }

    fn load(&self, tree_id: &str) -> Result<Option<PersistedTree>, TreeStoreError> {
        self.transaction(tree_id, |tx| {
            load_agent_tree(tx, tree_id).map_err(TreeStoreError::corrupt)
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
        self.transaction(tree_id, |tx| {
            self.require_claim(claim)?;
            if let Some(stored) = revision(tx, tree_id)? {
                fence_revision(Some(stored), expected_revision, expected_revision)?;
                delete_agent_tree_rows(tx, tree_id)?;
                if tx.run(
                    "UPDATE coordinator_tree SET deleted='yes' WHERE singleton=1 AND deleted='no'",
                    &[],
                )? != 1
                {
                    return Err(bad_schema());
                }
            }
            Ok(())
        })
    }

    fn custody_port(&self) -> &dyn TreeCustody {
        self
    }
}

impl TreeCustody for DoTreeStore {
    fn custody_scope(&self) -> String {
        format!("do:{}", self.claim.tree_id)
    }

    fn custody(&self, tree_id: &str) -> Result<Option<CustodyRecord>, TreeStoreError> {
        self.transaction(tree_id, |_| {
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
        self.transaction(&self.claim.tree_id, |_| {
            Ok(BTreeSet::from([self.claim.host.instance]))
        })
    }

    fn take_custody(
        &self,
        tree_id: &str,
        host: &CustodyHost,
        _takeover: Option<&HolderGone>,
    ) -> Result<CustodyClaim, CustodyError> {
        self.transaction(tree_id, |_| {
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
        Err(object_custody())
    }

    fn prove_custody(&self, claim: &CustodyClaim) -> Result<(), CustodyError> {
        self.transaction(&claim.tree_id, |_| self.require_claim(claim))
            .map_err(CustodyError::from)
    }

    fn break_custody(&self, _tree_id: &str) -> Result<Option<CustodyRecord>, CustodyError> {
        Err(object_custody())
    }
}

fn object_custody() -> CustodyError {
    TreeStoreError::unavailable("tree custody changes only on coordinator activation").into()
}

fn admit_tree(
    tx: &Transaction<'_>,
    prior: Option<u64>,
    tree_id: &str,
) -> Result<(), TreeStoreError> {
    let mut catalog = Vec::new();
    tx.visit(
        "SELECT name,sql FROM sqlite_schema WHERE substr(name,1,4)<>'_cf_' AND substr(name,1,7)<>'sqlite_' AND name<>'cloud_admission' LIMIT 64",
        &[],
        |row| {
            catalog.push((row.text(0)?.to_owned(), row.text(1)?.to_owned()));
            Ok(())
        },
    )?;
    let objects = SCHEMA_OBJECTS
        .iter()
        .filter(|(name, _)| OBJECTS.contains(name));
    match prior {
        None if catalog.is_empty() => {
            tx.run(IDENTITY, &[])?;
            for (_, ddl) in objects {
                tx.run(ddl, &[])?;
            }
            if tx.run(
                "INSERT INTO coordinator_tree VALUES(1,?1,'no')",
                &[Bind::Text(tree_id)],
            )? != 1
            {
                return Err(bad_schema());
            }
        }
        Some(FORMAT) => {
            let mut expected = std::iter::once(&("coordinator_tree", IDENTITY)).chain(objects);
            if catalog.len() != OBJECTS.len() + 1
                || !expected.all(|(name, ddl)| {
                    catalog
                        .iter()
                        .any(|(found_name, found_ddl)| found_name == name && found_ddl == ddl)
                })
            {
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

fn identity(tx: &Transaction<'_>) -> Result<(String, bool), TreeStoreError> {
    Ok(tx
        .optional(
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
        .ok_or_else(bad_schema)?)
}

fn revision(tx: &Transaction<'_>, tree_id: &str) -> Result<Option<u64>, TreeStoreError> {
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
