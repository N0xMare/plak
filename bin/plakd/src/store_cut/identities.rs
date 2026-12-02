//! Offline-only identity census for the exact source cohort. It does not
//! turn known runtime-only or historical data into product sessions.

use std::collections::BTreeSet;
use std::path::Path;

use plakous::model::{BranchId, SessionId};
use plakous::sessions::{AgentSessions, SessionLocator, SessionOperationId};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use super::{COHORTS, CliResult, check_integrity, inspect, io_error, private_temp, refuse, sql};

type Scope = (SessionId, BranchId);

#[derive(Default, Serialize)]
pub(super) struct Inventory {
    root_records: u64,
    unbound_roots: u64,
    node_bindings: u64,
    retired_nodes: u64,
    retained_archive_receipts: u64,
    current_bound_heads: u64,
    current_provenance_only_heads: u64,
    historical_branches: u64,
    archived_branches: u64,
    deleted_runtime_sessions: u64,
}

pub(super) fn qualify(runtime_path: &Path, product: &Path, tree: &Path) -> CliResult<Inventory> {
    let read = |path| {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)
    };
    let runtime = read(runtime_path)?;
    let product = read(product)?;
    let tree = read(tree)?;
    check_integrity(&runtime)?;
    inspect(&product, COHORTS[0])?;
    let mut inventory = Inventory::default();
    let mut scope = BTreeSet::new();
    read_roots(&product, &runtime, &mut inventory, &mut scope)?;
    read_nodes(&tree, &runtime, &mut inventory, &mut scope)?;
    let create = create_provenance(&product)?;
    enumerate_runtime(&runtime, runtime_path, &scope, &create, &mut inventory)?;
    Ok(inventory)
}

#[derive(Serialize)]
pub(super) struct Candidate {
    roots: u64,
    trees: u64,
    tree_nodes: u64,
}

/// Admit a disposable copy through exactly the code the new host reads.
/// SQL equivalence alone would not prove that the current typed codecs agree.
pub(super) fn validate_candidate(
    paths: &crate::home::paths::PlakPaths,
    product: &Path,
    scratch: &Path,
) -> CliResult<Candidate> {
    use crate::orchestration::store::store::SqliteTreeStore;
    use crate::store::ProductStore;

    let inspection = private_temp(scratch)?;
    let probe = paths
        .clone()
        .with_probe_stores(inspection.path().to_path_buf());
    let inspected = probe.product_database();
    std::fs::copy(product, &inspected).map_err(io_error)?;
    let connection = Connection::open_with_flags(
        &inspected,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    let mut roots = 0;
    for id in ids(&connection, "SELECT id FROM sessions ORDER BY id")? {
        ProductStore::inspect_session_read_only(&probe, &id)
            .map_err(|_| refuse("candidate cannot decode a retained product session"))?;
        roots += 1;
    }
    let mut trees = 0;
    let mut tree_nodes = 0;
    for id in ids(
        &connection,
        "SELECT tree_id FROM agent_trees ORDER BY tree_id",
    )? {
        let (tree, custody) = SqliteTreeStore::inspect_tree_with_custody(&inspected, &id)
            .map_err(|_| refuse("candidate cannot decode a retained agent tree"))?
            .ok_or_else(|| refuse("candidate is missing a retained tree"))?;
        if !custody.released {
            return Err(refuse("candidate has unreleased agent tree custody"));
        }
        trees += 1;
        tree_nodes += tree.rows().nodes().len() as u64;
    }
    Ok(Candidate {
        roots,
        trees,
        tree_nodes,
    })
}

fn ids(connection: &Connection, query: &str) -> CliResult<Vec<String>> {
    connection
        .prepare(query)
        .map_err(sql)?
        .query_map([], |row| row.get(0))
        .map_err(sql)?
        .collect::<rusqlite::Result<_>>()
        .map_err(sql)
}

fn read_roots(
    product: &Connection,
    runtime: &Connection,
    inventory: &mut Inventory,
    scopes: &mut BTreeSet<Scope>,
) -> CliResult<()> {
    let mut read = product
        .prepare(
            "SELECT s.locator,v.head_locator FROM sessions s
         LEFT JOIN session_views v ON v.session_id=s.id ORDER BY s.id",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        inventory.root_records += 1;
        let created: Option<String> = row.get(0).map_err(sql)?;
        let projected: Option<String> = row.get(1).map_err(sql)?;
        if created.is_none() && projected.is_none() {
            inventory.unbound_roots += 1;
        }
        for raw in created.iter().chain(projected.iter()) {
            scopes.insert(verify_binding(runtime, raw)?);
        }
    }
    Ok(())
}

fn read_nodes(
    tree: &Connection,
    runtime: &Connection,
    inventory: &mut Inventory,
    scopes: &mut BTreeSet<Scope>,
) -> CliResult<()> {
    let mut read = tree
        .prepare(
            "SELECT session_locator FROM agent_nodes WHERE session_locator IS NOT NULL
         ORDER BY tree_id,agent_id",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let raw: String = row.get(0).map_err(sql)?;
        scopes.insert(verify_binding(runtime, &raw)?);
        inventory.node_bindings += 1;
    }
    let mut read = tree
        .prepare(
            "SELECT head,receipt_id,sha256 FROM agent_child_archive_receipts
         ORDER BY tree_id,agent_id,attempt_id,head,runtime_revision",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let evidence = crate::orchestration::tree::ChildArchiveReceipt {
            id: row.get(1).map_err(sql)?,
            sha256: row.get(2).map_err(sql)?,
        };
        if !evidence.is_valid() {
            return Err(refuse("retained child archive receipt is invalid"));
        }
        scopes.insert(verify_binding(
            runtime,
            &row.get::<_, String>(0).map_err(sql)?,
        )?);
        inventory.retained_archive_receipts += 1;
    }
    let mut read = tree
        .prepare(
            "SELECT tree_id,agent_id,summary FROM agent_retired_children ORDER BY tree_id,agent_id",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let tree_id: String = row.get(0).map_err(sql)?;
        let agent_id: String = row.get(1).map_err(sql)?;
        let summary: String = row.get(2).map_err(sql)?;
        let retired: crate::orchestration::tree::RetiredChild = serde_json::from_str(&summary)
            .map_err(|_| refuse("retired child summary is invalid"))?;
        if let Some(archive) = retired.archive {
            let known: bool = tree
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM agent_child_archive_receipts WHERE tree_id=?1
                 AND agent_id=?2 AND attempt_id=?3 AND receipt_id=?4 AND sha256=?5)",
                    (
                        tree_id,
                        agent_id,
                        retired.attempt.as_str(),
                        archive.id,
                        archive.sha256,
                    ),
                    |row| row.get(0),
                )
                .map_err(sql)?;
            if !known {
                return Err(refuse(
                    "retired child is missing its authorizing archive receipt",
                ));
            }
        }
        inventory.retired_nodes += 1;
    }
    Ok(())
}

fn verify_binding(runtime: &Connection, raw: &str) -> CliResult<Scope> {
    let locator: SessionLocator = raw
        .parse()
        .map_err(|_| refuse("invalid retained locator"))?;
    if locator.to_string() != raw {
        return Err(refuse("non-canonical retained locator"));
    }
    let scope = (locator.session_id(), locator.branch_id());
    let exists: bool = runtime.query_row(
        "SELECT EXISTS(SELECT 1 FROM checkpoints WHERE session_id=?1 AND branch_id=?2 AND checkpoint_id=?3)
             OR EXISTS(SELECT 1 FROM pruned_checkpoints WHERE session_id=?1 AND branch_id=?2 AND checkpoint_id=?3)
             OR EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1)",
        (scope.0.to_string(), scope.1.to_string(), locator.checkpoint_id().to_string()),
        |row| row.get(0),
    ).map_err(sql)?;
    if !exists {
        return Err(refuse(
            "retained binding is missing its checkpoint, pruning evidence, or tombstone",
        ));
    }
    Ok(scope)
}

fn create_provenance(product: &Connection) -> CliResult<BTreeSet<SessionId>> {
    let mut read = product
        .prepare("SELECT identity FROM identity_bindings WHERE kind='create' ORDER BY identity")
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    let mut ids = BTreeSet::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let raw: String = row.get(0).map_err(sql)?;
        let operation =
            SessionOperationId::new(raw).map_err(|_| refuse("invalid create identity"))?;
        let genesis = AgentSessions::genesis_locator_for(&operation)
            .map_err(|_| refuse("invalid create genesis"))?;
        ids.insert(genesis.session_id());
    }
    Ok(ids)
}

fn enumerate_runtime(
    runtime: &Connection,
    runtime_path: &Path,
    scopes: &BTreeSet<Scope>,
    create: &BTreeSet<SessionId>,
    inventory: &mut Inventory,
) -> CliResult<()> {
    let mut read = runtime
        .prepare(
            "SELECT b.session_id,b.branch_id,b.checkpoint_id,b.line_id,s.archived,
                l.head_session=b.session_id AND l.head_branch=b.branch_id,
                EXISTS(SELECT 1 FROM archive_receipts a WHERE a.session_id=b.session_id),
                EXISTS(SELECT 1 FROM create_receipts c WHERE c.session_id=b.session_id)
         FROM branches b JOIN sessions s USING(session_id)
         LEFT JOIN lines l ON l.line_id=b.line_id ORDER BY b.session_id,b.branch_id",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    let mut branch_inventory = Vec::new();
    let mut bound_lines = BTreeSet::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let session: String = row.get(0).map_err(sql)?;
        let branch: String = row.get(1).map_err(sql)?;
        let checkpoint: String = row.get(2).map_err(sql)?;
        let locator: SessionLocator = format!("{session}/{branch}/{checkpoint}")
            .parse()
            .map_err(|_| refuse("invalid retained runtime branch"))?;
        let line: String = row.get(3).map_err(sql)?;
        let archived: bool = row.get(4).map_err(sql)?;
        let selected = row.get::<_, Option<bool>>(5).map_err(sql)?;
        let receipt: bool = row.get(6).map_err(sql)?;
        let genesis: bool = row.get(7).map_err(sql)?;
        let bound = scopes.contains(&(locator.session_id(), locator.branch_id()));
        if bound {
            bound_lines.insert(line.clone());
        }
        branch_inventory.push((locator, line, bound, archived, selected, receipt, genesis));
    }
    for (locator, line, bound, archived, selected, receipt, genesis) in branch_inventory {
        if archived {
            if !receipt {
                return Err(refuse(
                    "archived runtime session is missing its archive receipt",
                ));
            }
            inventory.archived_branches += 1;
        } else if selected != Some(true)
            && (bound_lines.contains(&line) || genesis && create.contains(&locator.session_id()))
        {
            inventory.historical_branches += 1;
        } else if selected == Some(true)
            && (bound || genesis && create.contains(&locator.session_id()))
        {
            AgentSessions::inspect_settled_revision_sqlite(runtime_path, locator).map_err(
                |error| {
                    refuse(format!(
                        "retained live head is not settled ({:?})",
                        error.kind()
                    ))
                },
            )?;
            if bound {
                inventory.current_bound_heads += 1;
            } else {
                inventory.current_provenance_only_heads += 1;
            }
        } else {
            return Err(refuse(
                "unexplained runtime-only branch; reconcile its source provenance",
            ));
        }
    }
    // The sealed image also carries the bytes and digests of every tombstone.
    let deleted: i64 = runtime
        .query_row("SELECT count(*) FROM delete_tombstones", [], |row| {
            row.get(0)
        })
        .map_err(sql)?;
    inventory.deleted_runtime_sessions =
        u64::try_from(deleted).map_err(|_| refuse("invalid runtime tombstone count"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_historical_binding_requires_matching_pruning_or_deletion_evidence() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE checkpoints(session_id,branch_id,checkpoint_id);
             CREATE TABLE pruned_checkpoints(session_id,branch_id,checkpoint_id);
             CREATE TABLE delete_tombstones(session_id);",
        )
        .unwrap();
        let session = "10000000-0000-4000-8000-000000000000";
        let branch = "20000000-0000-4000-8000-000000000000";
        let other = "30000000-0000-4000-8000-000000000000";
        let checkpoint = "40000000-0000-4000-8000-000000000000";
        let locator = format!("{session}/{branch}/{checkpoint}");
        assert!(verify_binding(&db, &locator).is_err());
        db.execute(
            "INSERT INTO pruned_checkpoints VALUES (?1,?2,?3)",
            (session, other, checkpoint),
        )
        .unwrap();
        assert!(verify_binding(&db, &locator).is_err());
        db.execute("UPDATE pruned_checkpoints SET branch_id=?1", [branch])
            .unwrap();
        assert!(verify_binding(&db, &locator).is_ok());
        db.execute_batch("DELETE FROM pruned_checkpoints;").unwrap();
        db.execute("INSERT INTO delete_tombstones VALUES (?1)", [session])
            .unwrap();
        assert!(verify_binding(&db, &locator).is_ok());
    }
}
