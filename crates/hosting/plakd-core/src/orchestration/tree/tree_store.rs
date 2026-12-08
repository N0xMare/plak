//! The tree's persistence contract.
//!
//! One durable tree per root session, saved whole: the revision is tree-wide,
//! so the atom is the tree. A save is a compare-and-swap on that revision —
//! the tree carries the revision the store last acknowledged
//! (`stored_revision`), and the store publishes only over exactly that
//! revision, so two handles of one tree cannot overwrite each other — and a
//! load hands back raw rows that [`ProductAgentTree::reopen`] applies the
//! reopen law to, so the law lives in the tree, not in SQL.

use std::collections::BTreeMap;

use plakous_host_protocol::topology::CandidateId;

use super::{ProductAgentTree, TopologyError, TopologyErrorCode};

/// Why a tree store call failed. The kinds are distinguished because
/// they need different answers: retry, fail closed, or reload and re-apply.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeStoreErrorKind {
    /// Capacity refused publication; nothing was committed and the same
    /// prepared tree may be published once storage becomes writable.
    StorageFull,
    /// An encoded statement or record exceeds the store representation.
    /// Retrying the same publication cannot help.
    RepresentationLimit,
    /// The store could not be opened, read, or written.
    Unavailable,
    /// The store holds a revision of this tree other than the one this
    /// handle last acknowledged: another writer published in between, so
    /// the in-memory copy is stale and must not overwrite it. `stored` is
    /// what the store holds (0 when the row is gone), `offered` the revision
    /// the refused save carried.
    StaleRevision {
        /// The revision the store holds now; 0 when the row is gone.
        stored: u64,
        /// The revision the refused save carried.
        offered: u64,
    },
    /// Rows came back that do not decode as a tree.
    Corrupt,
    /// The command's message identity is already pending or settled.
    MessageIdInUse,
    /// The store was opened by a newer build and could not be admitted.
    NewerRevision {
        /// Stored format revision.
        stored: u64,
        /// Maximum supported format revision.
        readable: u64,
    },
    /// The write's custody claim no longer holds the tree: it was released or
    /// superseded. Nothing was written.
    NotInCustody,
}

/// One store failure: the kind a caller decides on, and a sentence naming
/// what actually happened.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreeStoreError {
    /// Which failure this is.
    pub kind: TreeStoreErrorKind,
    /// The operator-facing detail; for a stale revision it names both.
    pub detail: String,
}

impl TreeStoreError {
    /// A proven, uncommitted capacity refusal, not a stale revision.
    #[must_use]
    pub fn storage_full() -> Self {
        Self {
            kind: TreeStoreErrorKind::StorageFull,
            detail: "agent tree storage is full".to_owned(),
        }
    }

    /// This publication exceeds a storage representation limit.
    pub(crate) fn representation_limit(detail: String) -> Self {
        Self {
            kind: TreeStoreErrorKind::RepresentationLimit,
            detail: format!("{detail}: exceeds hosted SQL representation limits"),
        }
    }

    /// The store could not be reached at all.
    #[must_use]
    pub fn unavailable(detail: impl Into<String>) -> Self {
        Self {
            kind: TreeStoreErrorKind::Unavailable,
            detail: detail.into(),
        }
    }

    /// Rows came back that do not decode as a tree; fail closed rather than
    /// reopen a tree the store cannot reproduce.
    #[must_use]
    pub fn corrupt(detail: impl Into<String>) -> Self {
        Self {
            kind: TreeStoreErrorKind::Corrupt,
            detail: detail.into(),
        }
    }

    /// The write's claim no longer holds the tree's custody.
    #[must_use]
    pub fn not_in_custody(detail: impl Into<String>) -> Self {
        Self {
            kind: TreeStoreErrorKind::NotInCustody,
            detail: detail.into(),
        }
    }

    /// Another handle published in between: the caller must reload and
    /// re-apply rather than overwrite.
    #[must_use]
    pub fn stale(stored: u64, offered: u64) -> Self {
        Self {
            kind: TreeStoreErrorKind::StaleRevision { stored, offered },
            detail: format!(
                "the store holds revision {stored} of this tree, not the revision this handle \
                 loaded; refusing to overwrite it with revision {offered}"
            ),
        }
    }
}

impl std::fmt::Display for TreeStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}

impl std::error::Error for TreeStoreError {}

impl From<TreeStoreError> for TopologyError {
    fn from(error: TreeStoreError) -> Self {
        let code = if error.kind == TreeStoreErrorKind::StorageFull {
            TopologyErrorCode::RecoveryStorageUnavailable
        } else {
            TopologyErrorCode::OperationRecoveryRequired
        };
        Self::new(code, error.detail)
    }
}

impl From<String> for TreeStoreError {
    fn from(detail: String) -> Self {
        Self::unavailable(detail)
    }
}

/// A tree as its rows came back: no reopen law applied yet. Only
/// [`ProductAgentTree::reopen`] turns one into a live tree, so a caller
/// cannot forget the law.
#[derive(Clone, Debug)]
pub struct PersistedTree(pub(super) ProductAgentTree);

impl PersistedTree {
    pub(crate) fn hosted_publication(tree: &ProductAgentTree) -> Self {
        let mut tree = tree.clone();
        tree.stored_revision = tree.revision;
        Self(tree)
    }

    /// Attaches local retirement summaries without restoring the child runtimes.
    #[must_use]
    pub fn with_retired_children(mut self, rows: BTreeMap<String, super::RetiredChild>) -> Self {
        for summary in rows.values() {
            self.0.next_message_sequence = self
                .0
                .next_message_sequence
                .max(summary.next_message_sequence);
        }
        self.0.retired_children = rows;
        self
    }

    /// Builds the rows a store read back. Exact reconstruction: nothing is
    /// derived here that the reopen law owns.
    #[must_use]
    pub fn from_rows(
        tree_id: String,
        root_agent_id: String,
        revision: u64,
        host_generation: u64,
        state: super::TreeAdmissionState,
        writer_mode: crate::orchestration::protocol::WriterMode,
        selected_tuple: String,
        launch_checkout: std::path::PathBuf,
        snapshot: crate::orchestration::epoch::OrchestrationSnapshot,
        nodes: BTreeMap<String, super::NodeRecord>,
        grants: BTreeMap<String, crate::orchestration::protocol::TopologyGrant>,
        attempts: BTreeMap<crate::orchestration::protocol::AttemptId, super::AttemptRecord>,
        candidates: BTreeMap<CandidateId, super::CandidateRecord>,
        workspaces: BTreeMap<String, super::WorkspaceRecord>,
        messages: BTreeMap<String, super::MailRecord>,
        operations: BTreeMap<String, super::OperationRecord>,
    ) -> Self {
        Self(ProductAgentTree::from_persisted(
            tree_id,
            root_agent_id,
            revision,
            host_generation,
            state,
            writer_mode,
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
        ))
    }

    /// Attaches the `agent_commands` and `agent_feed_cursors` rows a store
    /// read back.
    #[must_use]
    pub fn with_feed_rows(
        mut self,
        commands: BTreeMap<String, super::AgentCommand>,
        feed_cursors: BTreeMap<String, u64>,
    ) -> Self {
        self.0.commands = commands;
        self.0.feed_cursors = feed_cursors;
        self
    }

    /// Attaches the tree-schema-10 lineage rows a store read back: the
    /// epochs, the fork provenance and the per-runner ancestors.
    #[must_use]
    pub fn with_lineage_rows(
        mut self,
        epochs: super::TreeEpochs,
        forked_from: Option<super::ForkedFrom>,
        runner_ancestors: BTreeMap<String, std::collections::BTreeSet<String>>,
    ) -> Self {
        self.0.lineage = super::TreeLineage {
            epochs,
            forked_from,
            runner_ancestors,
        };
        self.0.ensure_cell_budgets();
        self
    }

    /// The raw rows, for a store that needs to inspect them (a revision
    /// fence, a conformance check) without reopening.
    #[must_use]
    pub fn rows(&self) -> &ProductAgentTree {
        &self.0
    }

    pub(crate) fn into_rows(self) -> ProductAgentTree {
        self.0
    }
}

impl ProductAgentTree {
    /// The durable rows of this tree, exactly as a store would hand them
    /// back: process-local state (queued effects, fault reasons, the VCS
    /// port, the wait notifier) is not part of them.
    #[must_use]
    pub fn to_persisted(&self) -> PersistedTree {
        let mut rows = Self::from_persisted(
            self.tree_id.clone(),
            self.root_agent_id.clone(),
            self.revision,
            self.host_generation,
            self.state,
            self.writer_mode,
            self.selected_tuple.clone(),
            self.launch_checkout.clone(),
            self.header_snapshot().clone(),
            self.nodes.clone(),
            self.grants.clone(),
            self.attempts.clone(),
            self.candidates.clone(),
            self.workspaces.clone(),
            self.messages.clone(),
            self.operations.clone(),
        );
        rows.commands.clone_from(&self.commands);
        rows.feed_cursors.clone_from(&self.feed_cursors);
        rows.lineage.clone_from(&self.lineage);
        rows.ensure_cell_budgets();
        PersistedTree(rows)
    }
}

/// The revision a store acknowledged for one published tree.
///
/// Only a store publish mints one, so the only way a handle's
/// `stored_revision` can move is a publish that actually happened.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
#[must_use = "a published revision the caller does not acknowledge leaves its handle stale"]
pub struct Revision(u64);

impl Revision {
    /// The revision a store just published. Called by a store implementation
    /// reporting what it wrote.
    pub const fn published(value: u64) -> Self {
        Self(value)
    }

    /// The acknowledged revision as a number, for a store's own fence.
    #[must_use]
    pub const fn value(self) -> u64 {
        self.0
    }
}

impl std::fmt::Display for Revision {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// The compare-and-swap every store applies: `stored` is the
/// revision the store holds now (`None` for no row), `expected` the one the
/// saving handle last acknowledged (0 for a tree it has never published).
/// Anything else means another handle published in between.
pub fn fence_revision(
    stored: Option<u64>,
    expected: u64,
    offered: u64,
) -> Result<(), TreeStoreError> {
    match stored {
        None if expected == 0 => Ok(()),
        Some(stored) if stored == expected => Ok(()),
        _ => Err(TreeStoreError::stale(stored.unwrap_or(0), offered)),
    }
}
