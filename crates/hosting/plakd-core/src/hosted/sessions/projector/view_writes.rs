use std::collections::BTreeMap;

use plakous::sessions::feed::{FeedBranchTransition, FeedLocator, FeedSeq};

use super::{CallView, OpenTurn, ProcessTrack, RowKey, SessionViews};
use crate::hosted::sessions::TranscriptRow;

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

/// One projector run's result.

/// The view rows one run changed, and the cursor CAS that commits them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ViewWrites {
    /// The cursor the run read; the store's CAS compares against it.
    pub expected_cursor: FeedSeq,
    /// The cursor after the run.
    pub cursor: FeedSeq,
    /// Rows to insert or replace at their keys.
    pub upserts: Vec<(RowKey, TranscriptRow)>,
    /// Rows the transcript bound dropped.
    pub deletes: Vec<RowKey>,
    /// Changed call bookkeeping; `None` deletes the key.
    pub calls: Vec<(String, Option<CallView>)>,
    /// Changed open turns; `None` deletes the key.
    pub open_turns: Vec<(String, Option<OpenTurn>)>,
    /// Changed process bookkeeping; `None` deletes the key.
    pub processes: Vec<(u64, Option<ProcessTrack>)>,
    /// Successor records to publish under this cursor CAS.
    pub successors: Vec<Successor>,
}

impl ViewWrites {
    /// The writes that replace stored views, including keyed bookkeeping.
    #[must_use]
    pub fn between(from: &SessionViews, to: &SessionViews) -> Self {
        Self {
            expected_cursor: from.cursor,
            cursor: to.cursor,
            upserts: to
                .rows
                .iter()
                .filter(|(key, row)| from.rows.get(key) != Some(row))
                .map(|(key, row)| (*key, row.clone()))
                .collect(),
            deletes: from
                .rows
                .keys()
                .filter(|key| !to.rows.contains_key(key))
                .copied()
                .collect(),
            calls: changed_entries(&from.state.calls, &to.state.calls),
            open_turns: changed_entries(&from.state.open_turns, &to.state.open_turns),
            processes: changed_entries(&from.state.processes, &to.state.processes),
            successors: Vec::new(),
        }
    }

    /// Whether the run changed nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.expected_cursor == self.cursor
            && self.upserts.is_empty()
            && self.deletes.is_empty()
            && self.calls.is_empty()
            && self.open_turns.is_empty()
            && self.processes.is_empty()
            && self.successors.is_empty()
    }
}

pub(super) fn changed_entries<K: Clone + Ord, V: Clone + PartialEq>(
    from: &BTreeMap<K, V>,
    to: &BTreeMap<K, V>,
) -> Vec<(K, Option<V>)> {
    to.iter()
        .filter(|(key, value)| from.get(key) != Some(value))
        .map(|(key, value)| (key.clone(), Some(value.clone())))
        .chain(
            from.keys()
                .filter(|key| !to.contains_key(key))
                .map(|key| (key.clone(), None)),
        )
        .collect()
}
