//! Offline-only identity census for the exact source cohort. It does not
//! turn known runtime-only or historical data into product sessions.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use plakous::model::{BranchId, LineId, SessionId};
use plakous::sessions::rehearsal::{self, OfflineReopenInspection, OfflineReopenOutcome};
use plakous::sessions::{
    AgentSessions, AgentSessionsErrorKind, SessionBackend, SessionLocator, SessionOperationId,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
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
    closed_child_heads_with_historical_jobs: u64,
    historical_branches: u64,
    archived_branches: u64,
    deleted_runtime_sessions: u64,
    #[serde(skip)]
    eligible_heads: BTreeSet<Scope>,
}

impl Inventory {
    pub(super) fn eligible_heads(&self) -> &BTreeSet<Scope> {
        &self.eligible_heads
    }
}

pub(super) fn qualify(
    runtime_path: &Path,
    product: &Path,
    tree: &Path,
    unstarted: BTreeSet<SessionId>,
) -> CliResult<Inventory> {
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
    let mut executable = BTreeSet::new();
    read_roots(
        &product,
        &runtime,
        &mut inventory,
        &mut scope,
        &mut executable,
    )?;
    let closed = read_nodes(&tree, &runtime, &mut inventory, &mut scope, &mut executable)?;
    let mut create = create_provenance(&product)?;
    for id in unstarted {
        if scope.iter().any(|(session, _)| *session == id) || !create.insert(id) {
            return Err(refuse("unstarted child genesis has another product owner"));
        }
    }
    enumerate_runtime(
        &runtime,
        |locator| {
            AgentSessions::inspect_settled_revision_sqlite(runtime_path, locator)
                .map(|_| ())
                .map_err(|error| error.kind())
        },
        &scope,
        &executable,
        &closed,
        &create,
        &mut inventory,
    )?;
    Ok(inventory)
}

#[derive(Debug, Eq, PartialEq)]
struct HeadProbe {
    locator: SessionLocator,
    line: LineId,
    generation: u64,
    inspection: OfflineReopenInspection,
}

/// Compare every executable L0 head against the exact reopened lease on two
/// scratch copies. Neither image starts a driver or admits any effects.
pub(super) fn compare_live_heads(
    source_probe: &Path,
    candidate_probe: &Path,
    expected: &BTreeSet<Scope>,
) -> CliResult<u64> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(io_error)?;
    let source = runtime.block_on(probe_live_heads(source_probe, expected))?;
    let candidate = runtime.block_on(probe_live_heads(candidate_probe, expected))?;
    if source != candidate || source.len() != expected.len() {
        return Err(refuse(
            "source and candidate runtime reopen evidence differ",
        ));
    }
    Ok(source.len() as u64)
}

async fn probe_live_heads(path: &Path, eligible: &BTreeSet<Scope>) -> CliResult<Vec<HeadProbe>> {
    let eligible_locators: Vec<_> =
        rehearsal::inspect_selected_binding_presentations_sqlite(path, |_, _, _| false)
            .map_err(|error| {
                refuse(format!(
                    "runtime binding census refused ({:?})",
                    error.kind()
                ))
            })?
            .into_iter()
            .filter(|head| {
                !head.archived
                    && head.line_head
                    && eligible.contains(&(head.locator.session_id(), head.locator.branch_id()))
            })
            .map(|head| head.locator)
            .collect();
    // Stream decoded bindings: a large home may retain many different
    // frozen registries. Keep only the typed disposition and exact locator.
    let mut compatible = BTreeSet::new();
    let mut refusal = None;
    rehearsal::inspect_child_bindings_sqlite(path, &eligible_locators, |locator, frozen| {
        match frozen {
            Ok(frozen) => match crate::hosted::agent::check_frozen_child_binding(&frozen) {
                Ok(None) => {
                    if let Some(locator) = locator {
                        compatible.insert(locator.to_string());
                    }
                }
                Ok(Some(_)) => refusal = Some("runtime probe found a changed frozen binding"),
                Err(_) => refusal = Some("runtime probe could not check its frozen binding"),
            },
            Err(_) => refusal = Some("runtime probe found an invalid evaluator or frozen binding"),
        }
    })
    .map_err(|error| {
        refuse(format!(
            "runtime frozen binding read refused ({:?})",
            error.kind()
        ))
    })?;
    if let Some(refusal) = refusal {
        return Err(refuse(refusal));
    }
    if compatible.len() != eligible_locators.len() {
        return Err(refuse("runtime probe omitted a live head's frozen binding"));
    }
    let backend = SessionBackend::sqlite(path).map_err(|error| {
        refuse(format!(
            "runtime probe admission refused ({:?})",
            error.kind()
        ))
    })?;
    let sessions = AgentSessions::new(backend)
        .map_err(|error| refuse(format!("runtime probe refused ({:?})", error.kind())))?;
    let mut probes = Vec::new();
    for locator in eligible_locators {
        if !compatible.remove(&locator.to_string()) {
            return Err(refuse(
                "runtime binding inspection returned a different head",
            ));
        }
        let inspection = rehearsal::inspect_sqlite(path, locator).map_err(|error| {
            refuse(format!(
                "runtime exact reopen inspection refused ({:?})",
                error.kind()
            ))
        })?;
        if inspection.outcome != OfflineReopenOutcome::OpensQuiescent
            || !inspection.evaluator_verified
            || !inspection.job_config_verified
        {
            return Err(refuse("runtime probe found a held or invalid live head"));
        }
        let line = sessions
            .line_head_of(locator)
            .await
            .map_err(|error| refuse(format!("runtime probe line refused ({:?})", error.kind())))?
            .line();
        let operation = SessionOperationId::new(format!("product-cut-probe-{line}"))
            .map_err(|_| refuse("invalid runtime probe operation identity"))?;
        let lease = sessions
            .open_lease_only(&operation, line)
            .await
            .map_err(|error| {
                refuse(format!("runtime probe attach refused ({:?})", error.kind()))
            })?;
        let probe = HeadProbe {
            locator: lease.locator(),
            line: lease.line(),
            generation: lease.generation(),
            inspection,
        };
        lease.release().await.map_err(|error| {
            refuse(format!(
                "runtime probe release refused ({:?})",
                error.kind()
            ))
        })?;
        if probe.locator != locator || probe.line != line {
            return Err(refuse("runtime probe acquired a different locator or line"));
        }
        probes.push(probe);
    }
    Ok(probes)
}

#[derive(Serialize)]
pub(super) struct Candidate {
    roots: u64,
    trees: u64,
    tree_nodes: u64,
    effects: super::evidence::Inventory,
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
    let mut effects = super::evidence::Inventory::default();
    for id in ids(&connection, "SELECT id FROM sessions ORDER BY id")? {
        let record = ProductStore::inspect_session_read_only(&probe, &id)
            .map_err(|_| refuse("candidate cannot decode a retained product session"))?;
        effects.root(paths, &record)?;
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
        effects.tree(paths, tree.rows())?;
    }
    Ok(Candidate {
        roots,
        trees,
        tree_nodes,
        effects,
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
    executable: &mut BTreeSet<Scope>,
) -> CliResult<()> {
    let mut read = product
        .prepare(
            "SELECT s.locator,v.head_locator,s.archived FROM sessions s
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
        if !row.get::<_, bool>(2).map_err(sql)?
            && let Some(current) = projected.as_deref().or(created.as_deref())
        {
            executable.insert(verify_binding(runtime, current)?);
        }
    }
    Ok(())
}

fn read_nodes(
    tree: &Connection,
    runtime: &Connection,
    inventory: &mut Inventory,
    scopes: &mut BTreeSet<Scope>,
    executable: &mut BTreeSet<Scope>,
) -> CliResult<BTreeMap<Scope, SessionLocator>> {
    let malformed: bool = tree
        .query_row(
            "SELECT EXISTS(
                SELECT 1 FROM agent_nodes n WHERE n.session_locator IS NOT NULL AND (
                    (n.epoch_no<>0 AND NOT EXISTS(
                        SELECT 1 FROM agent_tree_epochs e WHERE e.tree_id=n.tree_id AND e.epoch_no=n.epoch_no
                    )) OR (
                        n.parent_agent_id IS NOT NULL AND NOT EXISTS(
                            SELECT 1 FROM agent_nodes p WHERE p.tree_id=n.tree_id AND p.agent_id=n.parent_agent_id
                        )
                    ) OR (
                        n.attempt_id IS NOT NULL AND NOT EXISTS(
                            SELECT 1 FROM agent_attempts a WHERE a.tree_id=n.tree_id AND a.agent_id=n.agent_id
                                AND a.attempt_id=n.attempt_id
                        )
                    )
                )
            )",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if malformed {
        return Err(refuse(
            "retained node binding is missing its recorded epoch, parent, or attempt",
        ));
    }
    let mut read = tree
        .prepare(
            "SELECT n.session_locator,n.line_id,n.parent_agent_id,n.status,
                CASE WHEN n.parent_agent_id IS NOT NULL AND n.status='closed'
                     AND n.active_turn=0 AND EXISTS(
                    SELECT 1 FROM agent_attempts a
                    WHERE a.tree_id=n.tree_id AND a.agent_id=n.agent_id AND a.attempt_id=n.attempt_id
                      AND a.status='closed' AND a.turn_id IS NULL AND a.ended_at IS NOT NULL
                      AND a.failure_kind IS NULL
                ) THEN EXISTS(
                    SELECT 1 FROM agent_operations o, json_each(o.terminal_response) v
                    WHERE o.tree_id=n.tree_id AND o.tool_name='close_agent'
                      AND o.terminal_code IS NULL
                      AND json_extract(o.canonical_request,'$.agent_id')=n.agent_id
                      AND COALESCE(json_extract(o.canonical_request,'$.expected_attempt_id'),n.attempt_id)=n.attempt_id
                      AND v.type='array' AND json_extract(v.value,'$[0]')=n.agent_id
                      AND json_extract(v.value,'$[1]')='closed'
                ) ELSE 0 END
             FROM agent_nodes n WHERE n.session_locator IS NOT NULL ORDER BY n.tree_id,n.agent_id",
        )
        .map_err(sql)?;
    let mut rows = read.query([]).map_err(sql)?;
    let mut closed = BTreeMap::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let raw: String = row.get(0).map_err(sql)?;
        let scope = verify_binding(runtime, &raw)?;
        if let Some(line) = row.get::<_, Option<String>>(1).map_err(sql)? {
            verify_node_line(runtime, scope, &line)?;
        }
        if !scopes.insert(scope) {
            closed.remove(&scope);
        } else if row.get::<_, bool>(4).map_err(sql)? {
            closed.insert(
                scope,
                raw.parse()
                    .map_err(|_| refuse("invalid retained locator"))?,
            );
        }
        if row.get::<_, Option<String>>(2).map_err(sql)?.is_some()
            && matches!(
                row.get::<_, String>(3).map_err(sql)?.as_str(),
                "running" | "paused" | "interrupted"
            )
        {
            executable.insert(scope);
        }
        inventory.node_bindings += 1;
    }
    let mut read = tree
        .prepare(
            "SELECT head,receipt_id,sha256,runtime_revision FROM agent_child_archive_receipts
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
        let scope = verify_binding(runtime, &row.get::<_, String>(0).map_err(sql)?)?;
        verify_receipt_revision(runtime, scope.0, row.get(3).map_err(sql)?)?;
        scopes.insert(scope);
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
    Ok(closed)
}

fn verify_node_line(runtime: &Connection, scope: Scope, recorded: &str) -> CliResult<()> {
    let found: Option<String> = runtime
        .query_row(
            "SELECT line_id FROM branches WHERE session_id=?1 AND branch_id=?2",
            (scope.0.to_string(), scope.1.to_string()),
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    if let Some(line) = found
        && recorded != line
    {
        return Err(refuse(
            "retained node binding names a different runtime line",
        ));
    }
    if uuid::Uuid::parse_str(recorded).is_err() {
        return Err(refuse("retained node line identity is invalid"));
    }
    Ok(())
}

fn verify_receipt_revision(
    runtime: &Connection,
    session: SessionId,
    revision: i64,
) -> CliResult<()> {
    // Zero is the initial L0 session revision, not a missing value.
    // Checkpoint commits advance the branch revision independently.
    // A receipt can predate later session changes, but cannot name a revision
    // newer than the retained live session or deletion tombstone.
    let ceiling: Vec<u8> = runtime
        .query_row(
            "SELECT revision FROM sessions WHERE session_id=?1
         UNION ALL SELECT archived_revision FROM delete_tombstones WHERE session_id=?1",
            [session.to_string()],
            |row| row.get(0),
        )
        .map_err(sql)?;
    let ceiling = <[u8; 8]>::try_from(ceiling)
        .map(u64::from_be_bytes)
        .map_err(|_| refuse("retained runtime revision cannot be decoded"))?;
    if !u64::try_from(revision).is_ok_and(|revision| revision <= ceiling) {
        return Err(refuse(
            "child archive receipt names an impossible runtime revision",
        ));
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
    mut inspect_head: impl FnMut(SessionLocator) -> Result<(), AgentSessionsErrorKind>,
    scopes: &BTreeSet<Scope>,
    executable: &BTreeSet<Scope>,
    closed: &BTreeMap<Scope, SessionLocator>,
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
            let scope = (locator.session_id(), locator.branch_id());
            if let Err(kind) = inspect_head(locator) {
                // The stopped predecessor already closed this non-reopenable
                // child. Its last checkpoint can predate delivery of job outcomes.
                if kind != AgentSessionsErrorKind::UnsettledProcesses
                    || closed.get(&scope) != Some(&locator)
                    || executable.contains(&scope)
                {
                    return Err(refuse(format!(
                        "retained live head is not settled ({kind:?})"
                    )));
                }
                inventory.closed_child_heads_with_historical_jobs += 1;
            }
            if bound {
                inventory.current_bound_heads += 1;
                if executable.contains(&scope) {
                    inventory.eligible_heads.insert(scope);
                }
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
    fn historical_jobs_require_an_exact_exclusively_closed_child_and_successful_close() {
        let dir = tempfile::tempdir().unwrap();
        let tree = super::super::tests::legacy(dir.path(), COHORTS[1]);
        let runtime = Connection::open_in_memory().unwrap();
        let session = "10000000-0000-4000-8000-000000000000";
        let branch = "20000000-0000-4000-8000-000000000000";
        let checkpoint = "40000000-0000-4000-8000-000000000000";
        let locator: SessionLocator = format!("{session}/{branch}/{checkpoint}").parse().unwrap();
        let scope = (locator.session_id(), locator.branch_id());
        runtime
            .execute_batch(
                "CREATE TABLE checkpoints(session_id,branch_id,checkpoint_id);
             CREATE TABLE pruned_checkpoints(session_id,branch_id,checkpoint_id);
             CREATE TABLE delete_tombstones(session_id);",
            )
            .unwrap();
        runtime
            .execute(
                "INSERT INTO checkpoints VALUES (?1,?2,?3)",
                (session, branch, checkpoint),
            )
            .unwrap();
        tree.execute_batch(
            "INSERT INTO agent_trees VALUES ('t','root',1,1,'live','single_lease','fixture','/fixture','{}',0,NULL);
             INSERT INTO agent_nodes VALUES
              ('t','root',NULL,0,'','','{}','schema',NULL,'tuple','codex',NULL,'running','fixture','read_only',NULL,NULL,'/fixture',NULL,0,NULL,NULL,0,NULL,NULL,NULL,NULL),
              ('t','c1','root',1,'','','{}','schema',NULL,'tuple','codex',NULL,'closed','fixture','read_only','c1-a1',NULL,'/fixture',NULL,0,NULL,NULL,0,NULL,NULL,NULL,NULL);
             INSERT INTO agent_attempts VALUES
              ('t','c1-a1','c1','closed',1,NULL,0,NULL,NULL,NULL,1,2,NULL,NULL,NULL,NULL,NULL,0,0,0,0,0,NULL,'{}','schema','[]');",
        ).unwrap();
        tree.execute(
            "UPDATE agent_nodes SET session_locator=?1 WHERE agent_id='c1'",
            [locator.to_string()],
        )
        .unwrap();
        let closed = |mut scopes| {
            read_nodes(
                &tree,
                &runtime,
                &mut Inventory::default(),
                &mut scopes,
                &mut BTreeSet::new(),
            )
            .unwrap()
        };
        assert!(closed(BTreeSet::new()).is_empty());
        tree.execute(
            "INSERT INTO agent_operations VALUES ('t','close','root','close_agent',?1,'digest',NULL,?2,NULL,NULL)",
            (r#"{"agent_id":"c1","expected_attempt_id":"c1-a1"}"#, r#"[["c1","closed"]]"#),
        ).unwrap();
        assert_eq!(closed(BTreeSet::new()).get(&scope), Some(&locator));
        assert!(closed(BTreeSet::from([scope])).is_empty());
        for (case, change) in [
            (
                "failed close",
                "UPDATE agent_operations SET terminal_code='operation_recovery_required'",
            ),
            (
                "attempt mismatch",
                "UPDATE agent_operations SET canonical_request=json_set(canonical_request,'$.expected_attempt_id','c1-a2')",
            ),
            (
                "failed attempt",
                "UPDATE agent_attempts SET failure_kind='spawn_refused'",
            ),
            (
                "non-closed response",
                "UPDATE agent_operations SET terminal_response=json_array(json_array('c1','failed'))",
            ),
            (
                "active turn",
                "UPDATE agent_nodes SET active_turn=1 WHERE agent_id='c1'",
            ),
        ] {
            tree.execute_batch("SAVEPOINT changed").unwrap();
            tree.execute(change, []).unwrap();
            assert!(
                closed(BTreeSet::new()).is_empty(),
                "{case} granted a closed head"
            );
            tree.execute_batch("ROLLBACK TO changed; RELEASE changed")
                .unwrap();
        }
        tree.execute(
            "UPDATE agent_nodes SET status='interrupted' WHERE agent_id='c1'",
            [],
        )
        .unwrap();
        assert!(closed(BTreeSet::new()).is_empty());
    }

    #[test]
    fn runtime_census_refuses_historical_jobs_without_an_exact_non_executable_head() {
        let runtime = Connection::open_in_memory().unwrap();
        let session = "10000000-0000-4000-8000-000000000000";
        let branch = "20000000-0000-4000-8000-000000000000";
        let checkpoint = "40000000-0000-4000-8000-000000000000";
        let locator: SessionLocator = format!("{session}/{branch}/{checkpoint}").parse().unwrap();
        let stale: SessionLocator =
            format!("{session}/{branch}/50000000-0000-4000-8000-000000000000")
                .parse()
                .unwrap();
        let scope = (locator.session_id(), locator.branch_id());
        runtime
            .execute_batch(
                "CREATE TABLE branches(session_id,branch_id,checkpoint_id,line_id);
             CREATE TABLE sessions(session_id,archived);
             CREATE TABLE lines(line_id,head_session,head_branch);
             CREATE TABLE archive_receipts(session_id);
             CREATE TABLE create_receipts(session_id);
             CREATE TABLE delete_tombstones(session_id);",
            )
            .unwrap();
        runtime
            .execute(
                "INSERT INTO branches VALUES (?1,?2,?3,'line')",
                (session, branch, checkpoint),
            )
            .unwrap();
        runtime
            .execute("INSERT INTO sessions VALUES (?1,0)", [session])
            .unwrap();
        runtime
            .execute("INSERT INTO lines VALUES ('line',?1,?2)", (session, branch))
            .unwrap();
        let inspect = |closed, executable, kind, inventory: &mut Inventory| {
            enumerate_runtime(
                &runtime,
                |head| {
                    assert_eq!(head, locator);
                    Err(kind)
                },
                &BTreeSet::from([scope]),
                &executable,
                &BTreeMap::from([(scope, closed)]),
                &BTreeSet::new(),
                inventory,
            )
        };
        let unsettled = AgentSessionsErrorKind::UnsettledProcesses;
        let mut inventory = Inventory::default();
        inspect(locator, BTreeSet::new(), unsettled, &mut inventory).unwrap();
        assert_eq!(inventory.closed_child_heads_with_historical_jobs, 1);
        assert!(inventory.eligible_heads().is_empty());
        for (case, closed, executable, kind) in [
            (
                "executable head",
                locator,
                BTreeSet::from([scope]),
                unsettled,
            ),
            ("other checkpoint", stale, BTreeSet::new(), unsettled),
            (
                "non-job refusal",
                locator,
                BTreeSet::new(),
                AgentSessionsErrorKind::InvalidInput,
            ),
        ] {
            let mut inventory = Inventory::default();
            let failure = inspect(closed, executable, kind, &mut inventory).expect_err(case);
            assert_eq!(
                failure.message(),
                format!("offline_cut_refused: retained live head is not settled ({kind:?})")
            );
            assert_eq!(inventory.closed_child_heads_with_historical_jobs, 0);
        }
    }

    #[test]
    fn archive_receipt_revision_may_be_zero_but_cannot_exceed_the_runtime_revision() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE sessions(session_id,revision);
             CREATE TABLE delete_tombstones(session_id,archived_revision);",
        )
        .unwrap();
        let session: SessionId = "10000000-0000-4000-8000-000000000000".parse().unwrap();
        db.execute(
            "INSERT INTO sessions VALUES (?1,X'0000000000000000')",
            [session.to_string()],
        )
        .unwrap();
        assert!(verify_receipt_revision(&db, session, 0).is_ok());
        assert!(verify_receipt_revision(&db, session, -1).is_err());
        assert!(verify_receipt_revision(&db, session, 1).is_err());
        db.execute_batch(
            "INSERT INTO delete_tombstones SELECT session_id,X'0000000000000002' FROM sessions;
             DELETE FROM sessions;",
        )
        .unwrap();
        assert!(verify_receipt_revision(&db, session, 0).is_ok());
        assert!(verify_receipt_revision(&db, session, 2).is_ok());
        assert!(verify_receipt_revision(&db, session, 3).is_err());
    }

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
