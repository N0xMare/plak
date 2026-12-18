use std::collections::{BTreeMap, BTreeSet};

use plakous::sessions::feed::{FeedBranchTransition, FeedLocator, FeedSeq};

use super::{RowKey, SessionViews};

/// A fork or rebind successor published by a `Branched` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Successor {
    /// The fork or rebind request's operation id, from the record's
    /// `WorkflowSettled`.
    pub operation_id: Option<String>,
    /// Fork or rebind.
    pub transition: FeedBranchTransition,
    /// The published branch and checkpoint.
    pub target: FeedLocator,
    /// The sequence anchoring inherited notices.
    pub published_seq: FeedSeq,
    /// The branch commit's timestamp, not the projector's clock.
    pub created_at_unix: u64,
    /// Exact target views at the branch record, for atomic publication.
    pub seed: Option<SessionViews>,
}

/// Keys touched by a page. The new values and cursor live only in `Projection.views`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewWrites {
    /// The cursor the run read; the store's CAS compares against it.
    pub expected_cursor: FeedSeq,
    /// Whether the key existed before the first touch. Delete absent rows only if true.
    pub touched: BTreeMap<RowKey, bool>,
    /// Call keys to upsert or, when absent, delete.
    pub calls: BTreeSet<String>,
    /// Open turn keys to upsert or, when absent, delete.
    pub open_turns: BTreeSet<String>,
    /// Process keys to upsert or, when absent, delete.
    pub processes: BTreeSet<u64>,
    /// Successor records to publish under this cursor CAS.
    pub successors: Vec<Successor>,
}

impl ViewWrites {
    /// Starts a journal at the stored cursor.
    #[must_use]
    pub fn new(expected_cursor: FeedSeq) -> Self {
        Self {
            expected_cursor,
            touched: BTreeMap::new(),
            calls: BTreeSet::new(),
            open_turns: BTreeSet::new(),
            processes: BTreeSet::new(),
            successors: Vec::new(),
        }
    }

    /// The writes that replace stored views, including keyed bookkeeping.
    #[cfg(test)]
    #[must_use]
    pub fn between(from: &SessionViews, to: &SessionViews) -> Self {
        Self {
            touched: changed_keys(&from.rows, &to.rows)
                .map(|key| (key, from.rows.contains_key(&key)))
                .collect(),
            calls: changed_keys(&from.state.calls, &to.state.calls).collect(),
            open_turns: changed_keys(&from.state.open_turns, &to.state.open_turns).collect(),
            processes: changed_keys(&from.state.processes, &to.state.processes).collect(),
            ..Self::new(from.cursor)
        }
    }

    /// Whether the journal contains no row or bookkeeping writes.
    #[cfg(test)]
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.touched.is_empty()
            && self.calls.is_empty()
            && self.open_turns.is_empty()
            && self.processes.is_empty()
            && self.successors.is_empty()
    }
}

#[cfg(test)]
fn changed_keys<K: Clone + Ord, V: PartialEq>(
    from: &BTreeMap<K, V>,
    to: &BTreeMap<K, V>,
) -> impl Iterator<Item = K> {
    to.iter()
        .filter(move |(key, value)| from.get(key) != Some(value))
        .map(|(key, _)| key.clone())
        .chain(
            from.keys()
                .filter(move |key| !to.contains_key(key))
                .cloned(),
        )
}
