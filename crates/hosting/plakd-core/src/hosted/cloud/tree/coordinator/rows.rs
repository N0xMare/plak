//! Product rows share the transaction and generation fence of the tree publication.

use super::{
    Database, DoTreeStore, Envelope, Object, ProductAgentTree, Result, RevisionCodec,
    TreeStoreError,
};
use crate::hosted::binding::CompositionSelection;
use crate::hosted::cloud::Timer;
use crate::hosted::cloud::sql::{Bind, Bind::Text, Error::Shape, Row, Sql, sql_i64};
use crate::hosted::product::SessionRow;
use crate::hosted::sessions::projector::{ProductIntents, SessionViews};
use crate::hosted::sessions::{RunnerDisplay, SessionNode, canonical_product_session_id};
use crate::orchestration::store::cells;

mod effects;
mod intents;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
mod views;
pub(super) use effects::*;
pub(super) use intents::*;
pub(super) use views::*;

impl<D: Database + Send + Sync> DoTreeStore<D> {
    /// Opens the tree and its object protocol kernel under one admission.
    /// `object_id` is the coordinator's stable protocol identity; the kernel
    /// shares the tree's generation fence and rebuilds its timers at `now`.
    pub fn open_object(
        tree_id: String,
        database: D,
        object_id: String,
        codec: RevisionCodec,
        now: i64,
    ) -> Result<(Self, Object)> {
        let tables: Vec<&str> = Object::tables().collect();
        Self::open_with(
            tree_id,
            database,
            &tables,
            |tx, step| Ok(Object::schema(tx, step)?),
            |tx, admission| {
                Ok(Object::attach(
                    tx,
                    object_id,
                    admission.clone(),
                    codec,
                    now,
                )?)
            },
        )
    }

    pub(super) fn outbox_pending(
        &self,
        object: &Object,
        dst: &str,
        limit: u32,
    ) -> Result<(i64, Vec<Envelope>)> {
        self.read_with(|tx| {
            let protocol = object.bind(tx)?;
            Ok((protocol.ack_watermark(dst)?, protocol.pending(dst, limit)?))
        })
    }

    pub(super) fn outbox_due(&self, object: &Object, now: i64, limit: u32) -> Result<Vec<Timer>> {
        self.read_with(|tx| Ok(object.bind(tx)?.due_timers(now, limit)?))
    }

    #[cfg(test)]
    /// Loads a committed root row in the current coordinator generation.
    pub fn product_session(&self, id: &str) -> Result<Option<SessionRow>> {
        self.read_with(|tx| session(tx, self.tree_id(), id))
    }

    #[cfg(test)]
    /// Loads committed views for a root or child conversation.
    pub fn product_views(&self, id: &str) -> Result<Option<SessionViews>> {
        self.read_with(|tx| views(tx, id))
    }

    #[cfg(test)]
    /// Loads the product intent journal after activation or a reset.
    pub fn product_intents(&self, id: &str) -> Result<ProductIntents> {
        self.read_with(|tx| intents(tx, id))
    }
}

fn integer(value: u64) -> Result<Bind<'static>> {
    Ok(Bind::I64(i64::try_from(value).map_err(|_| Shape)?))
}

fn unsigned(row: &Row, index: usize) -> Result<u64> {
    Ok(u64::try_from(row.i64(index)?).map_err(|_| Shape)?)
}

fn optional(value: Option<&str>) -> Bind<'_> {
    value.map_or(Bind::Null, Text)
}

fn encode(value: &impl serde::Serialize) -> Result<String> {
    Ok(serde_json::to_string(value).map_err(|_| Shape)?)
}

fn decode<T: serde::de::DeserializeOwned>(value: &str) -> Result<T> {
    Ok(serde_json::from_str(value).map_err(|_| Shape)?)
}

pub(super) fn root_session_id(tx: &impl Sql, tree: &ProductAgentTree) -> Result<String> {
    tx.optional(
        "SELECT id FROM sessions WHERE node_tree_id=?1 AND node_agent_id=?2 AND archived=0",
        &[Text(&tree.tree_id), Text(&tree.root_agent_id)],
        |row| Ok(row.text(0)?.to_owned()),
    )?
    .ok_or_else(|| TreeStoreError::corrupt("root session missing"))
}

pub(super) fn root_session(tx: &impl Sql, tree: &ProductAgentTree) -> Result<SessionRow> {
    session(tx, &tree.tree_id, &root_session_id(tx, tree)?)?
        .ok_or_else(|| TreeStoreError::corrupt("root session missing"))
}

fn session(tx: &impl Sql, tree: &str, id: &str) -> Result<Option<SessionRow>> {
    let Some(row) = tx.optional(
        concat!(
            "SELECT ",
            sql_i64!("revision"),
            ",create_operation_id,workspace_root,workspace_identity,",
            sql_i64!("created_at"),
            ",",
            sql_i64!("updated_at"),
            ",COALESCE(title_override,title),locator,composition,node_agent_id,runner_display,",
            sql_i64!("archived"),
            " FROM sessions WHERE id=?1 AND node_tree_id=?2"
        ),
        &[Text(id), Text(tree)],
        |r| Ok(r.clone()),
    )?
    else {
        return Ok(None);
    };
    Ok(Some(SessionRow {
        id: id.to_owned(),
        revision: unsigned(&row, 0)?,
        create_operation_id: row.text(1)?.to_owned(),
        workspace_root: row.text(2)?.to_owned(),
        workspace_identity: row.text(3)?.to_owned(),
        created_at: unsigned(&row, 4)?,
        updated_at: unsigned(&row, 5)?,
        title: cells::optional_text(tx, &row, 6)?,
        locator: cells::optional_text(tx, &row, 7)?
            .map(|v| v.parse())
            .transpose()
            .map_err(|_| Shape)?,
        composition: CompositionSelection::parse(row.text(8)?).map_err(|_| Shape)?,
        node: SessionNode::parse(tree, row.text(9)?).map_err(|_| Shape)?,
        runner: cells::optional_text(tx, &row, 10)?
            .as_deref()
            .map(RunnerDisplay::decode)
            .transpose()
            .map_err(|_| Shape)?,
        archived: row.i64(11)? != 0,
    }))
}

pub(super) fn save_session(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    row: &SessionRow,
) -> Result<u64> {
    if row.node.tree_id != tree.tree_id || row.node.agent_id != tree.root_agent_id {
        return Err(TreeStoreError::not_in_custody(
            "different product session tree",
        ));
    }
    canonical_product_session_id(&row.id).map_err(|_| Shape)?;
    row.node.validate().map_err(|_| Shape)?;
    let id = Text(&row.id);
    let operation = Text(&row.create_operation_id);
    let runner = row
        .runner
        .as_ref()
        .map(RunnerDisplay::encode)
        .transpose()
        .map_err(|_| Shape)?;
    let locator = row.locator.map(|v| v.to_string());
    let common = [
        id,
        operation,
        integer(row.created_at)?,
        Text(&tree.tree_id),
        Text(&tree.root_agent_id),
        optional(runner.as_deref()),
        optional(locator.as_deref()),
        optional(row.title.as_deref()),
    ];
    if row.revision == 0 {
        // The sessions CHECK predates the code-mode-* wire names.
        let composition = match row.composition {
            CompositionSelection::Direct => "direct",
            CompositionSelection::FollowCatalog => "plakous-default",
            CompositionSelection::CodeModeJs => "js-ptc",
            CompositionSelection::CodeModePy => "py-ptc",
        };
        let mut values = common.to_vec();
        values.extend([
            Text(&row.workspace_root),
            Text(&row.workspace_identity),
            integer(row.updated_at)?,
            Text(composition),
            // Written as the retired target selection's default until the
            // format cut drops the column.
            Text("\"native\""),
            Bind::I64(i64::from(row.archived)),
        ]);
        tx.run(
            "INSERT INTO sessions(id,revision,create_operation_id,created_at,node_tree_id,
                    node_agent_id,runner_display,locator,title,workspace_root,workspace_identity,
                    updated_at,composition,target_selection,archived)
                VALUES(?1,1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
            &values,
        )?;
        tx.run("INSERT INTO conversation_ids VALUES(?1,'root')", &[id])?;
        bind_identity(
            tx,
            "create",
            &row.create_operation_id,
            &row.id,
            &row.id,
            None,
        )?;
        return Ok(1);
    }
    // Tree publishes the genesis locator once. Later heads live in session_views.
    let next = row.revision.checked_add(1).ok_or(Shape)?;
    let mut values = common.to_vec();
    values.extend([integer(row.revision)?, integer(next)?]);
    if tx.run(
        "UPDATE sessions SET locator=COALESCE(locator,?7),
                   title=CASE WHEN title_override IS NULL THEN ?8 ELSE title END, revision=?10
               WHERE id=?1 AND create_operation_id=?2 AND created_at=?3 AND node_tree_id=?4
                   AND node_agent_id=?5 AND runner_display IS ?6 AND revision=?9",
        &values,
    )? != 1
    {
        return Err(Shape.into());
    }
    Ok(next)
}

fn bind_identity(
    tx: &impl Sql,
    kind: &str,
    identity: &str,
    owner: &str,
    digest: &str,
    disposition: Option<&str>,
) -> Result<()> {
    if tx.run(
        "INSERT INTO identity_bindings(identity,kind,owner_session_id,binding_digest,terminal_disposition) VALUES(?1,?2,?3,?4,?5)
         ON CONFLICT(identity) DO UPDATE SET terminal_disposition=excluded.terminal_disposition
         WHERE kind=excluded.kind AND owner_session_id=excluded.owner_session_id AND binding_digest=excluded.binding_digest
           AND (terminal_disposition IS NULL OR terminal_disposition=excluded.terminal_disposition) AND terminal_outcome IS NULL",
        &[Text(identity), Text(kind), Text(owner), Text(digest), optional(disposition)],
    )? != 1 {
        return Err(TreeStoreError::corrupt("product identity binding changed"));
    }
    Ok(())
}
