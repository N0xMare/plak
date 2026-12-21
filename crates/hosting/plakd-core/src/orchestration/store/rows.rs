//! Whole-tree reads and the row-level writes guarded by the header revision.

mod codec;

use std::collections::BTreeMap;

use serde::{Serialize, de::DeserializeOwned};

use super::{cells, conversations::NodeHeadError, write_error};
use crate::hosted::cloud::sql::{
    self, Bind,
    Bind::{I64, Null, Text},
    Error, Sql, sql_i64,
};
use crate::orchestration::protocol::{AttemptId, CandidateId};
use crate::orchestration::tree::{
    AttemptRecord, NodeRecord, OperationRecord, PersistedTree, ProductAgentTree, TreeEpochs,
    TreeStoreError, submitted_output,
};

fn integer(value: u64) -> Result<Bind<'static>, TreeStoreError> {
    i64::try_from(value).map(I64).map_err(|_| {
        TreeStoreError::unavailable("agent tree value exceeds the SQLite integer range")
    })
}

fn optional_integer(value: Option<u64>) -> Result<Bind<'static>, TreeStoreError> {
    value.map_or(Ok(Null), integer)
}

fn optional(value: Option<&str>) -> Bind<'_> {
    value.map_or(Null, Text)
}

fn json(value: &impl Serialize, detail: &'static str) -> Result<String, TreeStoreError> {
    serde_json::to_string(value).map_err(|_| TreeStoreError::unavailable(detail))
}

// CHECK constraints use exactly the wire spelling, without JSON quotes.
fn variant(value: impl Serialize) -> Result<String, TreeStoreError> {
    match serde_json::to_value(value) {
        Ok(serde_json::Value::String(text)) => Ok(text),
        Ok(_) => Err(TreeStoreError::unavailable(
            "agent tree enum encoding is invalid",
        )),
        Err(_) => Err(TreeStoreError::unavailable(
            "agent tree enum is not serializable",
        )),
    }
}

fn parse_variant<T: DeserializeOwned>(value: &str) -> serde_json::Result<T> {
    serde_json::from_str(&format!("\"{value}\""))
}

fn write_header(
    tx: &impl Sql,
    tree: &ProductAgentTree,
    expected: Option<u64>,
) -> Result<usize, TreeStoreError> {
    let revision = integer(tree.revision)?;
    let generation = integer(tree.host_generation)?;
    let state = variant(tree.state)?;
    let checkout = tree.launch_checkout.to_string_lossy();
    let snapshot = json(
        tree.header_snapshot(),
        "orchestration snapshot is not serializable",
    )?;
    let epoch = integer(tree.epochs().current)?;
    let origin = tree
        .forked_from()
        .map(|fork| json(fork, "agent tree provenance is not serializable"))
        .transpose()?;
    let mut values = vec![
        Text(&tree.tree_id),
        Text(&tree.root_agent_id),
        revision,
        generation,
        Text(&state),
        Text(&tree.selected_tuple),
        Text(&checkout),
        Text(&snapshot),
        epoch,
        optional(origin.as_deref()),
    ];
    let (statement, phase) = if let Some(stored) = expected {
        values.push(integer(stored)?);
        (
            "UPDATE agent_trees SET root_agent_id=?2, revision=?3, host_generation=?4, state=?5, selected_tuple=?6, launch_checkout=?7, snapshot_json=?8, current_epoch=?9, forked_from=?10 WHERE tree_id=?1 AND revision=?11",
            "could not update agent tree row",
        )
    } else {
        (
            "INSERT INTO agent_trees(tree_id, root_agent_id, revision, host_generation, state, selected_tuple, launch_checkout, snapshot_json, current_epoch, forked_from) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            "could not insert agent tree row",
        )
    };
    cells::write(
        tx,
        "agent_trees",
        Text(&tree.tree_id),
        1,
        statement,
        &values,
    )
    .map_err(|error| write_error(error, phase))
}

/// Publish only changed rows. Insert nodes before their dependents and
/// remove them last so a grant or attempt never references a missing node.
pub(super) fn write_tree(
    tx: &impl Sql,
    old: Option<&ProductAgentTree>,
    tree: &ProductAgentTree,
) -> Result<(), TreeStoreError> {
    let expected = old.map(|baseline| baseline.revision);
    if write_header(tx, tree, expected)? != 1 {
        return Err(match expected {
            Some(stored) => TreeStoreError::stale(stored, tree.revision),
            None => TreeStoreError::unavailable("agent tree insert was not exact"),
        });
    }
    let id = tree.tree_id.as_str();
    let nodes = old.map(ProductAgentTree::nodes);
    write_changed(tx, id, nodes, tree.nodes())?;
    sync(tx, old, tree, ProductAgentTree::grants)?;
    sync(tx, old, tree, ProductAgentTree::attempts)?;
    sync(tx, old, tree, ProductAgentTree::candidates)?;
    sync(tx, old, tree, ProductAgentTree::workspaces)?;
    sync(tx, old, tree, ProductAgentTree::messages)?;
    sync(tx, old, tree, ProductAgentTree::operations)?;
    sync(tx, old, tree, ProductAgentTree::retired_children)?;
    sync(tx, old, tree, ProductAgentTree::commands)?;
    sync(tx, old, tree, ProductAgentTree::feed_cursors)?;
    sync(tx, old, tree, |tree| &tree.epochs().successors)?;
    sync(tx, old, tree, ProductAgentTree::runner_ancestors)?;
    delete_missing(tx, id, nodes, tree.nodes())
}

struct Table {
    name: &'static str,
    noun: &'static str,
    columns: &'static [&'static str],
    projection: &'static str,
    query_error: &'static str,
    row_error: &'static str,
}

impl Table {
    fn select_sql(&self) -> String {
        let columns = self.projection;
        if self.name == "agent_nodes" {
            // The node key needs qualification. Conversation columns follow
            // the node's own columns without taking slots in its chunk owner.
            format!(
                "SELECT n.{columns}, COALESCE(h.root_locator,c.locator), h.line_id
                     FROM agent_nodes n LEFT JOIN node_session_heads h USING(tree_id,agent_id)
                     LEFT JOIN child_conversations c ON c.id=h.child_id WHERE n.tree_id=?1"
            )
        } else {
            format!("SELECT {columns} FROM {} WHERE tree_id=?1", self.name)
        }
    }

    fn insert_sql(&self) -> String {
        let values = (1..=self.columns.len())
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "INSERT INTO {}({}) VALUES ({values})",
            self.name,
            self.columns.join(", ")
        )
    }

    // REPLACE would cascade deletes; a conflict outside the primary key must fail.
    fn upsert_sql(&self) -> String {
        let set = self.columns[2..]
            .iter()
            .map(|column| format!("{column}=excluded.{column}"))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{} ON CONFLICT(tree_id,{}) DO UPDATE SET {set}",
            self.insert_sql(),
            self.columns[1]
        )
    }

    fn delete_sql(&self) -> String {
        format!(
            "DELETE FROM {} WHERE tree_id=?1 AND {}=?2",
            self.name, self.columns[1]
        )
    }
}

trait RowKey: Ord {
    fn bind(&self) -> Bind<'_>;
}

impl RowKey for String {
    fn bind(&self) -> Bind<'_> {
        Text(self)
    }
}

impl RowKey for AttemptId {
    fn bind(&self) -> Bind<'_> {
        Text(self.as_str())
    }
}

impl RowKey for CandidateId {
    fn bind(&self) -> Bind<'_> {
        Text(self.as_str())
    }
}

impl RowKey for u64 {
    fn bind(&self) -> Bind<'_> {
        // Deleted epoch keys have already passed the signed range check.
        I64(i64::try_from(*self).unwrap_or(i64::MAX))
    }
}

trait Row: Sized + PartialEq {
    type Key: RowKey;
    const TABLE: Table;

    fn read(row: &Fields<'_, impl Sql>) -> Result<(Self::Key, Self), TreeStoreError>;

    fn write(
        &self,
        tx: &impl Sql,
        sql: &str,
        tree_id: &str,
        key: &Self::Key,
        verb: &str,
    ) -> Result<usize, TreeStoreError>;

    fn write_head(&self, _tx: &impl Sql, _tree_id: &str) -> Result<(), NodeHeadError> {
        Ok(())
    }

    fn same_row(&self, other: &Self) -> bool {
        self == other
    }
}

fn sync<R: Row>(
    tx: &impl Sql,
    baseline: Option<&ProductAgentTree>,
    tree: &ProductAgentTree,
    map: fn(&ProductAgentTree) -> &BTreeMap<R::Key, R>,
) -> Result<(), TreeStoreError> {
    let old = baseline.map(map);
    let rows = map(tree);
    // Release unique request keys before an incoming attempt reuses one.
    delete_missing(tx, &tree.tree_id, old, rows)?;
    write_changed(tx, &tree.tree_id, old, rows)
}

fn delete_missing<R: Row>(
    tx: &impl Sql,
    id: &str,
    old: Option<&BTreeMap<R::Key, R>>,
    rows: &BTreeMap<R::Key, R>,
) -> Result<(), TreeStoreError> {
    let mut sql = None;
    if let Some(old) = old {
        let mut incoming = rows.keys().peekable();
        for key in old.keys() {
            while incoming.next_if(|candidate| *candidate < key).is_some() {}
            if incoming.next_if(|candidate| *candidate == key).is_some() {
                continue;
            }
            delete_row::<R>(
                tx,
                sql.get_or_insert_with(|| R::TABLE.delete_sql()),
                id,
                key,
            )?;
        }
    }
    Ok(())
}

fn write_changed<R: Row>(
    tx: &impl Sql,
    tree_id: &str,
    old: Option<&BTreeMap<R::Key, R>>,
    rows: &BTreeMap<R::Key, R>,
) -> Result<(), TreeStoreError> {
    let mut statement = None;
    let mut previous = old.into_iter().flatten().peekable();
    for (key, row) in rows {
        while previous
            .next_if(|(candidate, _)| *candidate < key)
            .is_some()
        {}
        if previous
            .next_if(|(candidate, _)| *candidate == key)
            .is_some_and(|(_, prior)| prior.same_row(row))
        {
            continue;
        }
        let (sql, verb) = statement.get_or_insert_with(|| match old {
            Some(_) => (R::TABLE.upsert_sql(), "upsert"),
            None => (R::TABLE.insert_sql(), "insert"),
        });
        write_row(tx, sql, verb, tree_id, key, row)?;
    }
    Ok(())
}

fn write_row<R: Row>(
    tx: &impl Sql,
    sql: &str,
    verb: &str,
    tree_id: &str,
    key: &R::Key,
    row: &R,
) -> Result<(), TreeStoreError> {
    let noun = R::TABLE.noun;
    if row.write(tx, sql, tree_id, key, verb)? != 1 {
        return Err(format!("{noun} {verb} was not exact").into());
    }
    row.write_head(tx, tree_id).map_err(|error| match error {
        NodeHeadError::Sqlite(error) => write_error(error, format!("could not {verb} {noun} row")),
        NodeHeadError::Invalid(detail) => TreeStoreError::unavailable(detail),
    })
}

fn delete_row<R: Row>(
    tx: &impl Sql,
    sql: &str,
    tree_id: &str,
    key: &R::Key,
) -> Result<(), TreeStoreError> {
    let noun = R::TABLE.noun;
    let key = key.bind();
    let changed = tx
        .run(sql, &[Text(tree_id), key])
        .map_err(|error| write_error(error, format!("could not delete {noun} row")))?;
    if changed != 1 {
        return Err(format!("{noun} delete was not exact").into());
    }
    cells::clear(tx, R::TABLE.name, key)
        .map_err(|error| write_error(error, format!("could not delete {noun} cells")))?;
    if R::TABLE.name == "agent_nodes" {
        cells::clear(tx, "node_session_heads", key)
            .map_err(|error| write_error(error, "could not delete node head cells"))?;
    }
    Ok(())
}

fn read_error(error: Error, detail: &'static str) -> TreeStoreError {
    match error {
        Error::Shape => TreeStoreError::corrupt(detail),
        _ => error.into(),
    }
}

struct Fields<'a, T> {
    tx: &'a T,
    row: &'a sql::Row,
    detail: &'static str,
}

impl<T: Sql> Fields<'_, T> {
    fn invalid(&self) -> TreeStoreError {
        TreeStoreError::corrupt(self.detail)
    }

    fn text(&self, index: usize) -> Result<String, TreeStoreError> {
        cells::text(self.tx, self.row, index).map_err(|error| read_error(error, self.detail))
    }

    fn optional(&self, index: usize) -> Result<Option<String>, TreeStoreError> {
        cells::optional_text(self.tx, self.row, index)
            .map_err(|error| read_error(error, self.detail))
    }

    fn number<N: TryFrom<i64>>(&self, index: usize) -> Result<N, TreeStoreError> {
        let value = self
            .row
            .i64(index)
            .map_err(|error| read_error(error, self.detail))?;
        N::try_from(value).map_err(|_| self.invalid())
    }

    fn optional_number(&self, index: usize) -> Result<Option<u64>, TreeStoreError> {
        let null = self
            .row
            .is_null(index)
            .map_err(|error| read_error(error, self.detail))?;
        (!null).then(|| self.number(index)).transpose()
    }

    fn json<V: DeserializeOwned>(&self, index: usize) -> Result<V, TreeStoreError> {
        serde_json::from_str(&self.text(index)?).map_err(|_| self.invalid())
    }

    fn variant<V: DeserializeOwned>(&self, index: usize) -> Result<V, TreeStoreError> {
        parse_variant(&self.text(index)?).map_err(|_| self.invalid())
    }

    fn optional_variant<V: DeserializeOwned>(
        &self,
        index: usize,
    ) -> Result<Option<V>, TreeStoreError> {
        self.optional(index)?
            .as_deref()
            .map(parse_variant)
            .transpose()
            .map_err(|_| self.invalid())
    }
}

fn load_map<R: Row>(tx: &impl Sql, tree_id: &str) -> Result<BTreeMap<R::Key, R>, TreeStoreError> {
    let table = R::TABLE;
    cells::scan(tx, &table.select_sql(), &[Text(tree_id)])
        .map_err(|error| read_error(error, table.query_error))?
        .iter()
        .map(|row| {
            R::read(&Fields {
                tx,
                row,
                detail: table.row_error,
            })
        })
        .collect()
}

pub(super) fn load_tree(
    tx: &impl Sql,
    tree_id: &str,
) -> Result<Option<PersistedTree>, TreeStoreError> {
    const INVALID: &str = "agent tree row is invalid";
    let Some(header) = tx
        .optional(
            concat!(
                "SELECT root_agent_id, ",
                sql_i64!("revision"),
                ", ",
                sql_i64!("host_generation"),
                ", state, selected_tuple, launch_checkout, snapshot_json, ",
                sql_i64!("current_epoch"),
                ", forked_from FROM agent_trees WHERE tree_id=?1"
            ),
            &[Text(tree_id)],
            |row| Ok(row.clone()),
        )
        .map_err(|error| read_error(error, INVALID))?
    else {
        return Ok(None);
    };
    let row = Fields {
        tx,
        row: &header,
        detail: INVALID,
    };
    let root_agent_id = row.text(0)?;
    let revision = row.number(1)?;
    let host_generation = row.number(2)?;
    let state = row.text(3)?;
    let selected_tuple = row.text(4)?;
    let launch_checkout = row.text(5)?.into();
    let snapshot_json = row.text(6)?;
    let current = row.number(7)?;
    let forked_from = row.optional(8)?;
    let invalid_enum = |_| TreeStoreError::corrupt("agent tree enum value is invalid");
    let state = parse_variant(&state).map_err(invalid_enum)?;
    let snapshot = serde_json::from_str(&snapshot_json)
        .map_err(|_| TreeStoreError::corrupt("orchestration snapshot is invalid"))?;
    let nodes = load_map::<NodeRecord>(tx, tree_id)?;
    let grants = load_map(tx, tree_id)?;
    let mut attempts = load_map(tx, tree_id)?;
    let candidates = load_map(tx, tree_id)?;
    let workspaces = load_map(tx, tree_id)?;
    let messages = load_map(tx, tree_id)?;
    let operations = load_map(tx, tree_id)?;
    restore_submitted_outputs(&operations, &mut attempts)?;
    let commands = load_map(tx, tree_id)?;
    let feed_cursors = load_map(tx, tree_id)?;
    let epochs = TreeEpochs {
        current,
        successors: load_map(tx, tree_id)?,
    };
    if !epochs.is_coherent() || nodes.values().any(|node| !epochs.holds(node.epoch_no)) {
        return Err(TreeStoreError::corrupt(
            "agent tree epoch rows are incoherent",
        ));
    }
    let forked_from = forked_from
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| TreeStoreError::corrupt("agent tree provenance is invalid"))?;
    let runner_ancestors = load_map(tx, tree_id)?;
    let retired_children = load_map(tx, tree_id)?;
    let tree = PersistedTree::from_rows(
        tree_id.to_owned(),
        root_agent_id,
        revision,
        host_generation,
        state,
        selected_tuple,
        launch_checkout,
        snapshot,
        nodes,
        grants,
        attempts,
        candidates,
        workspaces,
        messages,
        operations,
    )
    .with_feed_rows(commands, feed_cursors)
    .with_lineage_rows(epochs, forked_from, runner_ancestors)
    .with_retired_children(retired_children);
    Ok(Some(tree))
}

fn restore_submitted_outputs(
    operations: &BTreeMap<String, OperationRecord>,
    attempts: &mut BTreeMap<AttemptId, AttemptRecord>,
) -> Result<(), TreeStoreError> {
    for operation in operations.values() {
        if let Some((id, output)) = submitted_output(operation)
            .map_err(|_| TreeStoreError::corrupt("submitted intent is invalid"))?
            && let Some(attempt) = attempts.get_mut(&id)
        {
            if attempt.agent_id != operation.caller_agent_id
                || attempt
                    .output_json
                    .as_ref()
                    .is_some_and(|prior| prior != &output)
            {
                return Err(TreeStoreError::corrupt(
                    "submitted intent conflicts with its attempt",
                ));
            }
            attempt.output_json = Some(output);
        }
    }
    Ok(())
}
