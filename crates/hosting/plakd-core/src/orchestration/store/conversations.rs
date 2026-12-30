//! Exact node-to-conversation association, written with the tree CAS.

use super::cells;
use crate::hosted::cloud::sql::{
    self,
    Bind::{I64, Null, Text},
    Sql,
};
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
            &[Text(tree), Text(agent)],
        )?;
        cells::clear(tx, "node_session_heads", Text(agent))?;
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
    cells::write(
        tx,
        "node_session_heads",
        Text(agent),
        2,
        "INSERT INTO node_session_heads(tree_id,agent_id,line_id,root_locator,child_id)
         VALUES(?1,?2,?3,?4,?5) ON CONFLICT(tree_id,agent_id) DO UPDATE SET
         line_id=excluded.line_id,root_locator=excluded.root_locator,child_id=excluded.child_id
         WHERE line_id IS NOT excluded.line_id OR root_locator IS NOT excluded.root_locator
            OR child_id IS NOT excluded.child_id",
        &[
            Text(tree),
            Text(agent),
            line.map_or(Null, Text),
            root_locator.map_or(Null, Text),
            child_id.as_deref().map_or(Null, Text),
        ],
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
    let previous = tx.optional(
        "SELECT c.id,c.locator,c.line_id FROM node_session_heads h
             JOIN child_conversations c ON c.id=h.child_id WHERE h.tree_id=?1 AND h.agent_id=?2",
        &[Text(tree), Text(agent)],
        |row| Ok(row.clone()),
    )?;
    let locator = locator.to_string();
    let predecessor = if let Some(row) = previous {
        let prior = cells::text(tx, &row, 0)?;
        let prior_locator = cells::text(tx, &row, 1)?;
        let prior_line = cells::optional_text(tx, &row, 2)?;
        if prior == id && prior_locator == locator && prior_line.as_deref() == line {
            return Ok(id);
        }
        (prior != id).then_some(prior)
    } else {
        None
    };
    let changed = cells::write(
        tx, "child_conversations", Text(&id), 1,
        "INSERT INTO child_conversations(id,tree_id,agent_id,runtime_session,runtime_branch,
             locator,line_id,predecessor_id) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
             ON CONFLICT(id) DO UPDATE SET locator=excluded.locator,line_id=excluded.line_id
             WHERE tree_id=excluded.tree_id AND agent_id=excluded.agent_id
               AND runtime_session=excluded.runtime_session AND runtime_branch=excluded.runtime_branch",
        &[Text(&id), Text(tree), Text(agent), Text(&session), Text(&branch), Text(&locator), line.map_or(Null, Text), predecessor.as_deref().map_or(Null, Text)],
    )?;
    if changed != 1 {
        return Err(NodeHeadError::Invalid(
            "child conversation identity conflicts with retained history",
        ));
    }
    if tx.run(
        "INSERT INTO conversation_ids VALUES(?1,'child') ON CONFLICT(id) DO UPDATE SET role=excluded.role WHERE role='child'",
        &[Text(&id)],
    )? != 1 {
        return Err(sql::Error::Shape.into());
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
macro_rules! settled_node {
    () => {
        "(n.agent_id IS NULL OR (n.active_turn=0 AND n.status<>'sealing'))"
    };
}

/// Settled child conversations whose saved views still hold an open turn,
/// of tree `?1`, or of every tree when it is NULL.
const SETTLED_CHILD_OPEN_TURNS: &str = concat!(
    "SELECT DISTINCT c.id FROM session_open_turn_views o
     JOIN child_conversations c ON c.id=o.session_id
     LEFT JOIN agent_nodes n ON n.tree_id=c.tree_id AND n.agent_id=c.agent_id
     WHERE ",
    settled_node!(),
    " AND (?1 IS NULL OR c.tree_id=?1)"
);

/// The first ordinal of a host's row in a child's transcript: after every row
/// its anchor's record derives, the round's prose included.
pub(crate) const HOST_ORDINAL: u32 = 3 << 30;

/// Deletes the views of settled children that still hold an open turn, but
/// for the host's own rows: no record of the feed brings those back.
pub(super) fn discard_hosted_settled_views(tx: &impl Sql, tree: &str) -> Result<(), sql::Error> {
    for row in cells::scan(tx, SETTLED_CHILD_OPEN_TURNS, &[Text(tree)])? {
        let id = cells::text(tx, &row, 0)?;
        tx.run(
            "DELETE FROM transcript_rows WHERE session_id=?1 AND ordinal<?2",
            &[Text(&id), I64(HOST_ORDINAL.into())],
        )?;
        for table in VIEW_TABLES {
            if table != "transcript_rows" {
                tx.run(
                    &format!("DELETE FROM {table} WHERE session_id=?1"),
                    &[Text(&id)],
                )?;
            }
            let owner = format!("{table}:{id}");
            let prefix = format!("{owner}:");
            // ';' immediately follows ':' in the owner index's binary order.
            let end = format!("{owner};");
            tx.run(
                "DELETE FROM tree_cell_chunks WHERE (owner=?1 OR (owner>=?2 AND owner<?3))
                 AND owner NOT IN (SELECT 'transcript_rows:'||session_id||':'||anchor||':'||lane||':'||ordinal
                     FROM transcript_rows WHERE session_id=?4)",
                &[Text(&owner), Text(&prefix), Text(&end), Text(&id)],
            )?;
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
