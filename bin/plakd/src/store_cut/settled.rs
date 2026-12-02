//! Qualify pending work from the sealed predecessor cohort, not process vacancy.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use plakous::{
    model::SessionId,
    sessions::{AgentSessions, SpawnGenesis},
};
use rusqlite::{Connection, OpenFlags};
use sha2::{Digest as _, Sha256};

use super::{COHORTS, CliFailure, CliResult, artifact, inspect, refuse, sql};
use crate::hosted::error::CliFailureKind;

const SAMPLE_LIMIT: usize = 20;

#[derive(Default)]
struct Blockers {
    count: u64,
    samples: Vec<String>,
}

impl Blockers {
    fn sample<'a>(&mut self, ids: impl IntoIterator<Item = (&'static str, Option<&'a str>)>) {
        if self.samples.len() < SAMPLE_LIMIT {
            self.samples.push(
                ids.into_iter()
                    .filter_map(|(label, id)| {
                        id.map(|id| format!("{label}={}", diagnostic_id(label, id)))
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
            );
        }
    }
}

fn diagnostic_id(label: &str, id: &str) -> String {
    // Predecessor TEXT columns can also carry program-derived keys. Do not
    // echo arbitrary stored strings as though they were validated UUIDs.
    if label == "node"
        && let Some(number) = id.strip_prefix('c').and_then(|n| n.parse::<u32>().ok())
        && number != 0
        && id == format!("c{number}")
    {
        return id.to_owned();
    }
    uuid::Uuid::parse_str(id).map_or_else(
        |_| {
            format!(
                "sha256:{}",
                &artifact::hex_digest(&Sha256::digest(id.as_bytes()))[..12]
            )
        },
        |uuid| uuid.to_string(),
    )
}

fn held_children(tree: &Connection, runtime: &Path) -> CliResult<(Blockers, BTreeSet<SessionId>)> {
    let mut query = tree.prepare(
        "SELECT n.tree_id,n.agent_id, CASE WHEN
             n.status='recovery_required' AND n.parent_agent_id IS NOT NULL
             AND n.active_turn=0 AND n.session_locator IS NULL AND n.line_id IS NULL
             AND n.fold_order IS NOT NULL AND n.attempt_id=n.agent_id||'-a1'
             AND a.status='recovery_required' AND a.retry_of IS NULL AND a.turn_id IS NULL
             AND a.candidate_id IS NULL AND a.turns=0 AND a.tool_calls=0
             AND a.input_tokens=0 AND a.output_tokens=0
             AND NOT EXISTS(SELECT 1 FROM agent_operations b
                 WHERE b.tree_id=n.tree_id AND
                 (b.operation_id='child_session:'||n.agent_id
                  OR (b.caller_agent_id=n.agent_id AND b.tool_name IN ('child_retirement','unstarted_spawn_retirement','vcs_fault','vcs_stage','submitted'))))
             AND NOT EXISTS(SELECT 1 FROM agent_retired_children r
                 WHERE r.tree_id=n.tree_id AND r.agent_id=n.agent_id)
             AND NOT EXISTS(SELECT 1 FROM agent_child_archive_receipts r
                 WHERE r.tree_id=n.tree_id AND r.agent_id=n.agent_id)
         THEN a.failure_kind END, a.failure_message
         FROM agent_nodes n LEFT JOIN agent_attempts a
             ON a.tree_id=n.tree_id AND a.attempt_id=n.attempt_id AND a.agent_id=n.agent_id
         WHERE n.status='recovery_required'
            OR (n.parent_agent_id IS NOT NULL AND n.status='pending')
            OR (n.parent_agent_id IS NOT NULL AND n.status='interrupted' AND EXISTS (
                SELECT 1 FROM agent_attempts i WHERE i.tree_id=n.tree_id
                    AND i.attempt_id=n.attempt_id AND i.status='running')
                AND COALESCE((
                    SELECT json_extract(o.canonical_request, '$.decision.Interrupt.cause')
                    FROM agent_operations AS o WHERE o.tree_id=n.tree_id AND o.caller_agent_id=n.agent_id
                        AND o.tool_name='interrupt' AND json_extract(o.canonical_request,'$.attempt_id')=n.attempt_id
                    ORDER BY o.fold_anchor DESC, o.fold_order DESC, o.operation_id DESC LIMIT 1
                ), 'unknown') NOT IN ('operator','parent','cascade','stopped'))
         ORDER BY n.tree_id,n.agent_id",
    ).map_err(sql)?;
    let mut blockers = Blockers::default();
    let mut unstarted = BTreeSet::new();
    let mut rows = query.query([]).map_err(sql)?;
    while let Some(row) = rows.next().map_err(sql)? {
        let tree: String = row.get(0).map_err(sql)?;
        let node: String = row.get(1).map_err(sql)?;
        let kind: Option<String> = row.get(2).map_err(sql)?;
        let message: Option<String> = row.get(3).map_err(sql)?;
        if let Some((kind, message)) = kind.zip(message)
            && crate::orchestration::tree::is_spawn_runner_read_refusal(&kind, &message)
        {
            // No recorded head is not enough: create can commit before the
            // tree learns its locator. Check the sealed image at its exact id.
            let operation = crate::hosted::agent::children::spawn_child_operation_id(&tree, &node)
                .map_err(refuse)?;
            match AgentSessions::inspect_spawn_genesis_sqlite(runtime, &operation).map_err(
                |error| {
                    refuse(format!(
                        "cannot verify unbound child genesis ({:?})",
                        error.kind()
                    ))
                },
            )? {
                SpawnGenesis::Absent => continue,
                SpawnGenesis::Unstarted { .. } => {
                    let genesis = AgentSessions::genesis_locator_for(&operation)
                        .map_err(|_| refuse("invalid child create genesis"))?;
                    if !unstarted.insert(genesis.session_id()) {
                        return Err(refuse("unbound children name the same runtime genesis"));
                    }
                    continue;
                }
                SpawnGenesis::Other => {}
            }
        }
        blockers.count += 1;
        blockers.sample([("tree", Some(tree.as_str())), ("node", Some(node.as_str()))]);
    }
    Ok((blockers, unstarted))
}

pub(super) fn require_settled_source(
    runtime_path: &Path,
    product: &Path,
    tree: &Path,
) -> CliResult<BTreeSet<SessionId>> {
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
    inspect(&product, COHORTS[0])?;
    inspect(&tree, COHORTS[1])?;
    let checks = [
        (&runtime, "SELECT session_id, branch_id, line_id FROM branches WHERE active_owner IS NOT NULL", "runtime_leases", ["runtime_session", "branch", "line"]),
        (&runtime, "SELECT m.line_id, l.head_session, l.head_branch FROM runtime_move_lines AS m LEFT JOIN lines AS l USING(line_id)", "runtime_move_fences", ["line", "runtime_session", "branch"]),
        (&product, "SELECT session_id, turn_id, NULL FROM session_open_turn_views", "open_root_turns", ["session", "turn", ""]),
        (&tree, "SELECT tree_id, agent_id, NULL FROM agent_nodes WHERE active_turn<>0 OR status='sealing'", "active_or_sealing_nodes", ["tree", "node", ""]),
        (&tree, "SELECT tree_id, recipient_agent_id, command_id FROM agent_commands WHERE fact IS NULL AND withdrawn=0", "unsettled_agent_commands", ["tree", "node", "command"]),
        (&tree, "SELECT tree_id, owner_agent_id, workspace_id FROM agent_workspaces WHERE status IN('adopting','discarding')", "pending_workspace_effects", ["tree", "node", "workspace"]),
        (&tree, "SELECT tree_id, caller_agent_id, operation_id FROM agent_operations WHERE tool_name='workspace_refresh' AND terminal_response IS NULL", "pending_workspace_refreshes", ["tree", "node", "operation"]),
        (&tree, "SELECT tree_id, caller_agent_id, operation_id FROM agent_operations WHERE tool_name='epoch_pending'", "pending_profile_switches", ["tree", "node", "operation"]),
        (&tree, "SELECT tree_id, caller_agent_id, operation_id FROM agent_operations WHERE tool_name='child_retirement'
            AND operation_id LIKE 'plak:child_retirement:%'
            AND COALESCE(json_extract(canonical_request,'$.collected'),0)=0", "pending_child_retirements", ["tree", "node", "operation"]),
        (&tree, "SELECT tree_id, NULL, NULL FROM agent_tree_custody WHERE released=0", "tree_custody", ["tree", "", ""]),
    ];
    let mut pending = BTreeMap::<_, Blockers>::new();
    let (children, unstarted) = held_children(&tree, runtime_path)?;
    if children.count != 0 {
        pending.insert("held_child_nodes", children);
    }
    for (db, query, name, labels) in checks {
        let mut statement = db.prepare(&format!(
            "SELECT count(*) OVER (), blocked.* FROM ({query}) AS blocked ORDER BY 2,3,4 LIMIT {SAMPLE_LIMIT}"
        )).map_err(sql)?;
        let mut rows = statement.query([]).map_err(sql)?;
        while let Some(row) = rows.next().map_err(sql)? {
            let count: i64 = row.get(0).map_err(sql)?;
            let ids: [Option<String>; 3] = [
                row.get(1).map_err(sql)?,
                row.get(2).map_err(sql)?,
                row.get(3).map_err(sql)?,
            ];
            let blockers = pending.entry(name).or_default();
            blockers.count =
                u64::try_from(count).map_err(|_| refuse("invalid unsettled row count"))?;
            blockers.sample(labels.into_iter().zip(ids.iter().map(Option::as_deref)));
        }
    }
    crate::store::views::visit_stopped_root_work(&product, |name, session, key| {
        let blockers = pending.entry(name).or_default();
        blockers.count += 1;
        let label = if name == "pending_root_workflows" {
            "operation"
        } else {
            "command"
        };
        blockers.sample([("session", Some(session)), (label, key)]);
    })
    .map_err(refuse)?;
    if pending.is_empty() {
        return Ok(unstarted);
    }
    let detail = pending
        .into_iter()
        .map(|(name, blockers)| {
            format!(
                "{name}={} [{}]",
                blockers.count,
                blockers.samples.join("; ")
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    Err(CliFailure::classified(
        CliFailureKind::RecoveryRequired,
        format!(
            "offline_cut_refused: unsettled source ({detail}); reopen with the predecessor where possible, settle the reported blockers, cleanly stop it, and take a fresh stopped backup; see the offline migration guide for archived sessions and non-live trees",
        ),
    ))
}
