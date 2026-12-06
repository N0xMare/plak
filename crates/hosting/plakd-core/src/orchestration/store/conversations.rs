//! Exact node-to-conversation association, written with the tree CAS.

use super::sql::Sql;
use super::sql::{self, OptionalExtension as _, params};
use plakous::sessions::SessionLocator;
use sha2::{Digest as _, Sha256};

#[doc(hidden)]
#[derive(Debug)]
pub enum NodeHeadError {
    Invalid(&'static str),
    Sqlite(sql::Error),
}

impl From<sql::Error> for NodeHeadError {
    fn from(error: sql::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl std::fmt::Display for NodeHeadError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        output.write_str(match self {
            Self::Invalid(detail) => detail,
            Self::Sqlite(_) => "could not write product conversation binding",
        })
    }
}

/// Writes a selected node head and retains the preceding child segment. A
/// checkpoint advance is not a new conversation. The root's topology head
/// is a separate frontier from the immutable root record's create binding.
///
/// This is also used by offline transfer after it has copied the node row.
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub fn write_node_head(
    tx: &rusqlite::Transaction<'_>,
    tree: &str,
    agent: &str,
    child: bool,
    locator: Option<&str>,
    line: Option<&str>,
) -> Result<(), NodeHeadError> {
    write_head(tx, tree, agent, child, locator, line)
}

pub(super) fn write_head(
    tx: &impl Sql,
    tree: &str,
    agent: &str,
    child: bool,
    locator: Option<&str>,
    line: Option<&str>,
) -> Result<(), NodeHeadError> {
    if locator.is_none() && line.is_none() {
        tx.run(
            "DELETE FROM node_session_heads WHERE tree_id=?1 AND agent_id=?2",
            params![tree, agent],
        )?;
        tx.clear_cell_row("node_session_heads", sql::Bind::bind(&agent))?;
        return Ok(());
    }
    let child_id = if let Some(locator) = locator.filter(|_| child) {
        let parsed: SessionLocator = locator
            .parse()
            .map_err(|_| NodeHeadError::Invalid("child conversation locator is invalid"))?;
        Some(write_child(tx, tree, agent, parsed, line)?)
    } else {
        None
    };
    let root_locator = locator.filter(|_| !child);
    tx.write_cell_row(
        "node_session_heads",
        2,
        "INSERT INTO node_session_heads(tree_id,agent_id,line_id,root_locator,child_id)
         VALUES(?1,?2,?3,?4,?5) ON CONFLICT(tree_id,agent_id) DO UPDATE SET
         line_id=excluded.line_id,root_locator=excluded.root_locator,child_id=excluded.child_id
         WHERE line_id IS NOT excluded.line_id OR root_locator IS NOT excluded.root_locator
            OR child_id IS NOT excluded.child_id",
        params![tree, agent, line, root_locator, child_id],
    )?;
    Ok(())
}

fn write_child(
    tx: &impl Sql,
    tree: &str,
    agent: &str,
    locator: SessionLocator,
    line: Option<&str>,
) -> Result<String, NodeHeadError> {
    let session = locator.session_id().to_string();
    let branch = locator.branch_id().to_string();
    let id = child_id(tree, agent, &session, &branch);
    let previous: Option<(String, String, Option<String>)> = tx
        .one(
            "SELECT c.id,c.locator,c.line_id FROM node_session_heads h
             JOIN child_conversations c ON c.id=h.child_id WHERE h.tree_id=?1 AND h.agent_id=?2",
            params![tree, agent],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let locator = locator.to_string();
    if previous
        .as_ref()
        .is_some_and(|(previous_id, previous_locator, previous_line)| {
            previous_id == &id && previous_locator == &locator && previous_line.as_deref() == line
        })
    {
        return Ok(id);
    }
    let predecessor = previous
        .map(|(previous_id, _, _)| previous_id)
        .filter(|prior| prior != &id);
    let changed = tx
        .write_cell_row(
            "child_conversations", 1,
            "INSERT INTO child_conversations(id,tree_id,agent_id,runtime_session,runtime_branch,
             locator,line_id,predecessor_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET locator=excluded.locator,line_id=excluded.line_id
             WHERE tree_id=excluded.tree_id AND agent_id=excluded.agent_id
               AND runtime_session=excluded.runtime_session AND runtime_branch=excluded.runtime_branch",
            params![id, tree, agent, session, branch, locator, line, predecessor],
        )?;
    if changed != 1 {
        return Err(NodeHeadError::Invalid(
            "child conversation identity conflicts with retained history",
        ));
    }
    if tx.hosted() {
        tx.run(
            "INSERT INTO conversation_ids VALUES(?1,'child') ON CONFLICT(id) DO UPDATE SET role=excluded.role WHERE role='child'",
            params![id],
        ).and_then(|changed| {
            if changed == 1 { Ok(()) } else { Err(sql::Error::Shape) }
        })?;
    }
    Ok(id)
}

/// The view tables of one projected conversation, cursor last.
const VIEW_TABLES: [&str; 6] = [
    "transcript_rows",
    "session_call_views",
    "session_open_turn_views",
    "session_process_views",
    "session_views",
    "projector_cursors",
];

/// A child conversation's node is settled: it has no active turn and is not
/// sealing, or retirement removed it.
const SETTLED_NODE: &str = "(n.agent_id IS NULL OR (n.active_turn=0 AND n.status<>'sealing'))";

pub(super) fn discard_hosted_settled_views(tx: &impl Sql, tree: &str) -> sql::Result<()> {
    let ids = tx.scan(
        &format!(
            "SELECT DISTINCT c.id FROM session_open_turn_views o
             JOIN child_conversations c ON c.id=o.session_id
             LEFT JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id
             WHERE c.tree_id=?1 AND {SETTLED_NODE}"
        ),
        params![tree],
        |row| row.get::<String>(0),
    )?;
    for id in ids {
        let id = id?;
        for table in VIEW_TABLES {
            tx.run(
                &format!("DELETE FROM {table} WHERE session_id=?1"),
                params![id],
            )?;
            let owner = format!("{table}:{id}");
            let prefix = format!("{owner}:");
            tx.run(
                "DELETE FROM tree_cell_chunks WHERE owner=?1 OR substr(owner,1,length(?2))=?2",
                params![owner, prefix],
            )?;
        }
    }
    Ok(())
}

/// The settled child conversations whose saved views still hold an open
/// turn, optionally of one tree.
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub fn settled_child_open_turns(
    connection: &rusqlite::Connection,
    tree: Option<&str>,
) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare(&format!(
        "SELECT DISTINCT c.id FROM session_open_turn_views o
         JOIN child_conversations c ON c.id=o.session_id
         LEFT JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id
         WHERE {SETTLED_NODE} AND (?1 IS NULL OR c.tree_id=?1)"
    ))?;
    statement
        .query_map([tree], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()
}

/// Whether the child conversation `id` belongs to a settled node.
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub fn child_node_settled(connection: &rusqlite::Connection, id: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM child_conversations c
             LEFT JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id
             WHERE c.id=?1 AND {SETTLED_NODE})"
        ),
        [id],
        |row| row.get(0),
    )
}

/// Deletes the saved views of settled child conversations that still hold an
/// open turn (spec 03 section 14), and returns the conversations cleared. A
/// later read folds them again from the feed.
#[doc(hidden)]
#[cfg(not(target_arch = "wasm32"))]
pub fn discard_settled_child_views(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<usize> {
    let stale = settled_child_open_turns(tx, None)?;
    discard_views(tx, &stale)?;
    Ok(stale.len())
}

/// [`discard_settled_child_views`] for one tree whose saved nodes the
/// caller already holds: `settled` answers for an agent id, and the save
/// reads no node rows.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn discard_settled_tree_child_views(
    tx: &rusqlite::Transaction<'_>,
    tree: &str,
    settled: impl Fn(&str) -> bool,
) -> rusqlite::Result<()> {
    let mut statement = tx.prepare(
        "SELECT DISTINCT c.id,c.agent_id FROM session_open_turn_views o
         JOIN child_conversations c ON c.id=o.session_id WHERE c.tree_id=?1",
    )?;
    let stale = statement
        .query_map([tree], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .filter(|row| row.as_ref().map_or(true, |(_, agent)| settled(agent)))
        .map(|row| row.map(|(id, _)| id))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    discard_views(tx, &stale)
}

#[cfg(not(target_arch = "wasm32"))]
fn discard_views(tx: &rusqlite::Transaction<'_>, ids: &[String]) -> rusqlite::Result<()> {
    for id in ids {
        for table in VIEW_TABLES {
            tx.execute(&format!("DELETE FROM {table} WHERE session_id=?1"), [id])?;
        }
    }
    Ok(())
}

#[doc(hidden)]
pub fn child_id(tree: &str, agent: &str, session: &str, branch: &str) -> String {
    let mut digest = Sha256::new();
    digest.update(b"plak.product.child-conversation.v1");
    for part in [tree, agent, session, branch] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&digest.finalize()[..16]);
    uuid::Builder::from_custom_bytes(bytes)
        .into_uuid()
        .to_string()
}
