//! Qualify pending work from the sealed predecessor cohort, not process vacancy.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};

use super::{COHORTS, CliFailure, CliResult, inspect, refuse, sql};
use crate::hosted::error::CliFailureKind;

pub(super) fn require_settled_source(runtime: &Path, product: &Path, tree: &Path) -> CliResult<()> {
    let read = |path| {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)
    };
    let runtime = read(runtime)?;
    let product = read(product)?;
    let tree = read(tree)?;
    inspect(&product, COHORTS[0])?;
    inspect(&tree, COHORTS[1])?;
    let checks = [
        (&runtime, "SELECT count(*) FROM branches WHERE active_owner IS NOT NULL", "runtime_leases"),
        (&runtime, "SELECT count(*) FROM runtime_move_lines", "runtime_move_fences"),
        (&product, "SELECT count(*) FROM session_open_turn_views", "open_root_turns"),
        (&tree, "SELECT count(*) FROM agent_nodes WHERE active_turn<>0 OR status='sealing'", "active_or_sealing_nodes"),
        (&tree, "SELECT count(*) FROM agent_commands WHERE fact IS NULL AND withdrawn=0", "unsettled_agent_commands"),
        (&tree, "SELECT count(*) FROM agent_nodes AS n WHERE
            n.status = 'recovery_required'
            OR (n.parent_agent_id IS NOT NULL AND n.status = 'pending')
            OR (n.parent_agent_id IS NOT NULL AND n.status = 'interrupted' AND EXISTS (
                SELECT 1 FROM agent_attempts AS a WHERE a.tree_id=n.tree_id
                    AND a.attempt_id=n.attempt_id AND a.status='running'
            ) AND COALESCE((
                SELECT json_extract(o.canonical_request, '$.decision.Interrupt.cause')
                FROM agent_operations AS o WHERE o.tree_id=n.tree_id AND o.caller_agent_id=n.agent_id
                    AND o.tool_name='interrupt' AND json_extract(o.canonical_request,'$.attempt_id')=n.attempt_id
                ORDER BY o.fold_anchor DESC, o.fold_order DESC, o.operation_id DESC LIMIT 1
            ), 'unknown') NOT IN ('operator','parent','cascade','stopped'))", "held_child_nodes"),
        (&tree, "SELECT count(*) FROM agent_workspaces WHERE status IN('adopting','discarding')", "pending_workspace_effects"),
        (&tree, "SELECT count(*) FROM agent_operations WHERE tool_name='workspace_refresh' AND terminal_response IS NULL", "pending_workspace_refreshes"),
        (&tree, "SELECT count(*) FROM agent_operations WHERE tool_name='epoch_pending'", "pending_profile_switches"),
        (&tree, "SELECT count(*) FROM agent_operations WHERE tool_name='child_retirement'
            AND operation_id LIKE 'plak:child_retirement:%'
            AND COALESCE(json_extract(canonical_request,'$.collected'),0)=0", "pending_child_retirements"),
        (&tree, "SELECT count(*) FROM agent_tree_custody WHERE released=0", "tree_custody"),
    ];
    let mut pending = Vec::new();
    for (db, query, name) in checks {
        let count: i64 = db.query_row(query, [], |row| row.get(0)).map_err(sql)?;
        if count != 0 {
            pending.push(format!("{name}={count}"));
        }
    }
    let roots = crate::store::views::stopped_root_work(&product).map_err(refuse)?;
    for (name, count) in [
        ("root_continuations", roots.continuations),
        ("unsettled_submissions", roots.submissions),
        ("pending_root_workflows", roots.workflows),
    ] {
        if count != 0 {
            pending.push(format!("{name}={count}"));
        }
    }
    if pending.is_empty() {
        return Ok(());
    }
    Err(CliFailure::classified(
        CliFailureKind::RecoveryRequired,
        format!(
            "offline_cut_refused: unsettled source ({}); reopen with the predecessor, let the work settle, cleanly stop it, and take a fresh stopped backup",
            pending.join(", ")
        ),
    ))
}
