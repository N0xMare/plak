//! Exact node-to-conversation association, written with the tree CAS.

use plakous::sessions::SessionLocator;
use rusqlite::{OptionalExtension as _, Transaction, params};
use sha2::{Digest as _, Sha256};

#[doc(hidden)]
#[derive(Debug)]
pub enum NodeHeadError {
    Invalid(&'static str),
    Sqlite(rusqlite::Error),
}

impl From<rusqlite::Error> for NodeHeadError {
    fn from(error: rusqlite::Error) -> Self {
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
pub fn write_node_head(
    tx: &Transaction<'_>,
    tree: &str,
    agent: &str,
    child: bool,
    locator: Option<&str>,
    line: Option<&str>,
) -> Result<(), NodeHeadError> {
    if locator.is_none() && line.is_none() {
        tx.execute(
            "DELETE FROM node_session_heads WHERE tree_id=?1 AND agent_id=?2",
            (tree, agent),
        )?;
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
    tx.execute(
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
    tx: &Transaction<'_>,
    tree: &str,
    agent: &str,
    locator: SessionLocator,
    line: Option<&str>,
) -> Result<String, NodeHeadError> {
    let session = locator.session_id().to_string();
    let branch = locator.branch_id().to_string();
    let id = child_id(tree, agent, &session, &branch);
    let previous: Option<(String, String, Option<String>)> = tx
        .query_row(
            "SELECT c.id,c.locator,c.line_id FROM node_session_heads h
             JOIN child_conversations c ON c.id=h.child_id WHERE h.tree_id=?1 AND h.agent_id=?2",
            (tree, agent),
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
        .execute(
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
    Ok(id)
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
