//! Catalog historical child segments only where the source recorded their line.

use std::path::Path;

use plakous::sessions::SessionLocator;
use rusqlite::{Connection, OpenFlags, OptionalExtension as _};
use serde::Serialize;

use super::{CliResult, refuse, sql};
use crate::orchestration::store::conversations::child_id;

#[derive(Default, Serialize)]
pub(super) struct Inventory {
    predecessor_segments: u64,
    deleted_or_unbound_lines: u64,
}

pub(super) fn seed(runtime: &Path, product: &Path) -> CliResult<Inventory> {
    let runtime = Connection::open_with_flags(
        runtime,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    let mut product = Connection::open_with_flags(
        product,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(sql)?;
    product
        .execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL")
        .map_err(sql)?;
    let tx = product.transaction().map_err(sql)?;
    let inventory = seed_rows(&runtime, &tx)?;
    super::check_integrity(&tx)?;
    tx.commit().map_err(sql)?;
    Ok(inventory)
}

fn seed_rows(runtime: &Connection, product: &Connection) -> CliResult<Inventory> {
    let mut binding = product
        .prepare(
            "SELECT c.id,c.tree_id,c.agent_id,c.locator,c.line_id FROM child_conversations c
             JOIN node_session_heads h ON h.child_id=c.id ORDER BY c.tree_id,c.agent_id",
        )
        .map_err(sql)?;
    let mut prior = runtime
        .prepare(
            "SELECT session_id,branch_id,checkpoint_id,line_generation FROM branches
             WHERE line_id=?1 AND line_generation<?2 ORDER BY line_generation,session_id,branch_id",
        )
        .map_err(sql)?;
    let mut branches = binding.query([]).map_err(sql)?;
    let mut inventory = Inventory::default();
    while let Some(row) = branches.next().map_err(sql)? {
        let selected_id: String = row.get(0).map_err(sql)?;
        let tree: String = row.get(1).map_err(sql)?;
        let agent: String = row.get(2).map_err(sql)?;
        let exact: SessionLocator = row
            .get::<_, String>(3)
            .map_err(sql)?
            .parse()
            .map_err(|_| refuse("transformed child locator is invalid"))?;
        let line: Option<String> = row.get(4).map_err(sql)?;
        let Some(line) = line else {
            inventory.deleted_or_unbound_lines += 1;
            continue;
        };
        let selected_generation: Option<Vec<u8>> = runtime
            .query_row(
                "SELECT line_generation FROM branches WHERE session_id=?1 AND branch_id=?2 AND line_id=?3",
                (exact.session_id().to_string(), exact.branch_id().to_string(), &line),
                |row| row.get(0),
            )
            .optional()
            .map_err(sql)?;
        let Some(selected_generation) = selected_generation else {
            // The source already proved this binding by an exact tombstone.
            inventory.deleted_or_unbound_lines += 1;
            continue;
        };
        let mut rows = prior.query((&line, selected_generation)).map_err(sql)?;
        let mut previous_id = None;
        let mut previous_generation: Option<Vec<u8>> = None;
        while let Some(branch) = rows.next().map_err(sql)? {
            let session: String = branch.get(0).map_err(sql)?;
            let branch_id: String = branch.get(1).map_err(sql)?;
            let checkpoint: String = branch.get(2).map_err(sql)?;
            let generation: Vec<u8> = branch.get(3).map_err(sql)?;
            if previous_generation.as_ref() == Some(&generation) {
                return Err(refuse("historical child line has an ambiguous generation"));
            }
            let locator = format!("{session}/{branch_id}/{checkpoint}");
            let id = child_id(&tree, &agent, &session, &branch_id);
            product
                .execute(
                    "INSERT INTO child_conversations(id,tree_id,agent_id,runtime_session,
                       runtime_branch,locator,line_id,predecessor_id)
                     VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
                    (
                        &id,
                        &tree,
                        &agent,
                        session,
                        branch_id,
                        locator,
                        &line,
                        &previous_id,
                    ),
                )
                .map_err(sql)?;
            previous_id = Some(id);
            previous_generation = Some(generation);
            inventory.predecessor_segments += 1;
        }
        if let Some(previous_id) = previous_id {
            let updated = product
                .execute(
                    "UPDATE child_conversations SET predecessor_id=?2 WHERE id=?1 AND predecessor_id IS NULL",
                    (selected_id, previous_id),
                )
                .map_err(sql)?;
            if updated != 1 {
                return Err(refuse(
                    "transformed child binding has a conflicting predecessor",
                ));
            }
        }
    }
    Ok(inventory)
}
