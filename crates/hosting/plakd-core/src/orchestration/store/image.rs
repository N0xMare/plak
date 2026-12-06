//! Row-level saves: the persisted tree at this revision and grant, and the
//! diff that writes only what changed since.
//!
//! An image describes the persisted tree at this revision and grant, so a
//! record equal to its image entry encodes to the row the file already holds. It is
//! scoped to the tree's revision and custody grant. A commit to another
//! tree does not invalidate it.

use std::collections::{BTreeMap, BTreeSet};

use super::sql::Sql;
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::protocol::{AttemptId, CandidateId, TopologyGrant};
#[cfg(not(target_arch = "wasm32"))]
use crate::orchestration::tree::CustodyClaim;
use crate::orchestration::tree::{
    AgentCommand, AttemptRecord, CandidateRecord, MailRecord, NodeRecord, OperationRecord,
    ProductAgentTree, RetiredChild, TreeStoreError, WorkspaceRecord,
};

use crate::orchestration::store::rows::{Row, delete_row, write_row};

/// One persisted tree's maps at this revision and grant.
#[cfg_attr(test, derive(Debug, PartialEq))]
pub(crate) struct TreeImage {
    /// Diagnostic only; validity always comes from the revision and grant.
    #[cfg(not(target_arch = "wasm32"))]
    data_version: i64,
    #[cfg(not(target_arch = "wasm32"))]
    revision: u64,
    #[cfg(not(target_arch = "wasm32"))]
    grant: Option<CustodyClaim>,
    nodes: BTreeMap<String, NodeRecord>,
    grants: BTreeMap<String, TopologyGrant>,
    attempts: BTreeMap<AttemptId, AttemptRecord>,
    candidates: BTreeMap<CandidateId, CandidateRecord>,
    workspaces: BTreeMap<String, WorkspaceRecord>,
    messages: BTreeMap<String, MailRecord>,
    operations: BTreeMap<String, OperationRecord>,
    retired_children: BTreeMap<String, RetiredChild>,
    commands: BTreeMap<String, AgentCommand>,
    feed_cursors: BTreeMap<String, u64>,
    epochs: BTreeMap<u64, OrchestrationSnapshot>,
    runner_ancestors: BTreeMap<String, BTreeSet<String>>,
}

impl TreeImage {
    /// The persisted tree at this revision and grant, read or written inside
    /// the transaction. `data_version` is diagnostic only.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn of(tree: &ProductAgentTree, data_version: i64, grant: &CustodyClaim) -> Self {
        Self {
            data_version,
            revision: tree.revision,
            grant: Some(grant.clone()),
            ..Self::hosted(tree)
        }
    }

    pub(crate) fn hosted(tree: &ProductAgentTree) -> Self {
        Self {
            #[cfg(not(target_arch = "wasm32"))]
            data_version: 0,
            #[cfg(not(target_arch = "wasm32"))]
            revision: tree.revision,
            #[cfg(not(target_arch = "wasm32"))]
            grant: None,
            nodes: tree.nodes().clone(),
            grants: tree.grants().clone(),
            attempts: tree.attempts().clone(),
            candidates: tree.candidates().clone(),
            workspaces: tree.workspaces().clone(),
            messages: tree.messages().clone(),
            operations: tree.operations().clone(),
            retired_children: tree.retired_children().clone(),
            commands: tree.commands().clone(),
            feed_cursors: tree.feed_cursors().clone(),
            epochs: tree.epochs().successors.clone(),
            runner_ancestors: tree.runner_ancestors().clone(),
        }
    }

    /// The revision is read under the write transaction even when the
    /// database-wide version did not move. A fresh grant may publish receipts
    /// at the same revision, so it also invalidates the old baseline.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn validate(
        &mut self,
        data_version: i64,
        revision: Option<u64>,
        grant: &CustodyClaim,
    ) -> bool {
        if revision != Some(self.revision()) || Some(grant) != self.grant.as_ref() {
            return false;
        }
        if self.data_version != data_version {
            self.data_version = data_version;
        }
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) const fn revision(&self) -> u64 {
        self.revision
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn acknowledge(&mut self, revision: u64, data_version: i64) {
        self.revision = revision;
        self.data_version = data_version;
    }

    /// Writes the rows of `tree` that differ from this image, after the
    /// header compare-and-swap, and returns the changes to fold in once the
    /// transaction commits.
    ///
    /// Nodes are upserted first and deleted last, so no foreign key sees a
    /// grant or attempt without its node. Within a table, removed keys go
    /// before changed rows, so a new attempt may reuse a removed attempt's
    /// request key. Two surviving attempts cannot swap keys within one save:
    /// an attempt's request key is assigned only when the attempt is created
    /// and never changes.
    pub(crate) fn write_changes<'t>(
        &self,
        tx: &impl Sql,
        tree: &'t ProductAgentTree,
    ) -> Result<Delta<'t>, TreeStoreError> {
        let tree_id = tree.tree_id.as_str();
        let delta = Delta {
            nodes: Changes::between(&self.nodes, tree.nodes()),
            grants: Changes::between(&self.grants, tree.grants()),
            attempts: Changes::between(&self.attempts, tree.attempts()),
            candidates: Changes::between(&self.candidates, tree.candidates()),
            workspaces: Changes::between(&self.workspaces, tree.workspaces()),
            messages: Changes::between(&self.messages, tree.messages()),
            operations: Changes::between(&self.operations, tree.operations()),
            retired_children: Changes::between(&self.retired_children, tree.retired_children()),
            commands: Changes::between(&self.commands, tree.commands()),
            feed_cursors: Changes::between(&self.feed_cursors, tree.feed_cursors()),
            epochs: Changes::between(&self.epochs, &tree.epochs().successors),
            runner_ancestors: Changes::between(&self.runner_ancestors, tree.runner_ancestors()),
        };
        delta.nodes.upsert(tx, tree_id)?;
        delta.grants.replace(tx, tree_id)?;
        delta.attempts.replace(tx, tree_id)?;
        delta.candidates.replace(tx, tree_id)?;
        delta.workspaces.replace(tx, tree_id)?;
        delta.messages.replace(tx, tree_id)?;
        delta.operations.replace(tx, tree_id)?;
        delta.retired_children.replace(tx, tree_id)?;
        delta.commands.replace(tx, tree_id)?;
        delta.feed_cursors.replace(tx, tree_id)?;
        delta.epochs.replace(tx, tree_id)?;
        delta.runner_ancestors.replace(tx, tree_id)?;
        delta.nodes.delete(tx, tree_id)?;
        Ok(delta)
    }
}

/// What one row-level save wrote, to fold into the image on commit.
pub(crate) struct Delta<'t> {
    nodes: Changes<'t, NodeRecord>,
    grants: Changes<'t, TopologyGrant>,
    attempts: Changes<'t, AttemptRecord>,
    candidates: Changes<'t, CandidateRecord>,
    workspaces: Changes<'t, WorkspaceRecord>,
    messages: Changes<'t, MailRecord>,
    operations: Changes<'t, OperationRecord>,
    retired_children: Changes<'t, RetiredChild>,
    commands: Changes<'t, AgentCommand>,
    feed_cursors: Changes<'t, u64>,
    epochs: Changes<'t, OrchestrationSnapshot>,
    runner_ancestors: Changes<'t, BTreeSet<String>>,
}

impl Delta<'_> {
    /// Advances `image` to the tree this delta was taken from. Only for a
    /// committed save: an image ahead of the file would skip writes.
    pub(crate) fn fold_into(self, image: &mut TreeImage) {
        self.nodes.fold_into(&mut image.nodes);
        self.grants.fold_into(&mut image.grants);
        self.attempts.fold_into(&mut image.attempts);
        self.candidates.fold_into(&mut image.candidates);
        self.workspaces.fold_into(&mut image.workspaces);
        self.messages.fold_into(&mut image.messages);
        self.operations.fold_into(&mut image.operations);
        self.retired_children.fold_into(&mut image.retired_children);
        self.commands.fold_into(&mut image.commands);
        self.feed_cursors.fold_into(&mut image.feed_cursors);
        self.epochs.fold_into(&mut image.epochs);
        self.runner_ancestors.fold_into(&mut image.runner_ancestors);
    }
}

/// One map's difference from its image: rows new or changed, keys removed.
struct Changes<'t, R: Row> {
    changed: Vec<(&'t R::Key, &'t R)>,
    removed: Vec<R::Key>,
}

impl<'t, R: Row> Changes<'t, R> {
    fn between(image: &BTreeMap<R::Key, R>, current: &'t BTreeMap<R::Key, R>) -> Self {
        Self {
            changed: current
                .iter()
                .filter(|(key, row)| image.get(key).is_none_or(|old| !old.same_row(row)))
                .collect(),
            removed: image
                .keys()
                .filter(|key| !current.contains_key(key))
                .cloned()
                .collect(),
        }
    }

    fn upsert(&self, tx: &impl Sql, tree_id: &str) -> Result<(), TreeStoreError> {
        if self.changed.is_empty() {
            return Ok(());
        }
        let sql = R::TABLE.upsert_sql();
        for (key, row) in &self.changed {
            write_row(tx, &sql, "upsert", tree_id, *key, *row)?;
        }
        Ok(())
    }

    fn delete(&self, tx: &impl Sql, tree_id: &str) -> Result<(), TreeStoreError> {
        if self.removed.is_empty() {
            return Ok(());
        }
        let sql = R::TABLE.delete_sql();
        for key in &self.removed {
            delete_row::<R>(tx, &sql, tree_id, key)?;
        }
        Ok(())
    }

    fn replace(&self, tx: &impl Sql, tree_id: &str) -> Result<(), TreeStoreError> {
        self.delete(tx, tree_id)?;
        self.upsert(tx, tree_id)
    }

    fn fold_into(self, image: &mut BTreeMap<R::Key, R>) {
        for key in &self.removed {
            image.remove(key);
        }
        for (key, row) in self.changed {
            image.insert(key.clone(), row.clone());
        }
    }
}
