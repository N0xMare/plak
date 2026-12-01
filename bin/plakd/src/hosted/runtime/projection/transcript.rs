//! One bounded, revisioned presentation publisher for root and agent scopes.

use crate::hosted::surface_protocol::ContentEvent;
use std::collections::{BTreeMap, BTreeSet};

use plakous::sessions::feed::FeedSeq;
use plakous_host_protocol::ProtocolExtension;
use plakous_host_protocol::views::PresentationSnapshot;
use plakous_host_protocol::views::presentation::{PresentationError, row_bytes};
use plakous_host_protocol::views::transcript::{
    Lane, RowKey, TranscriptItem, TranscriptPatch, TranscriptRow, TranscriptScope, TranscriptState,
};

use crate::hosted::runtime::{LiveRowReadError, LiveRowSlice};
use crate::hosted::surface_protocol::{HostEvent, HostEventSender};

mod live;
mod repair;
pub(in crate::hosted::runtime) use repair::provisional;

fn truncation_key(scope: &TranscriptScope) -> RowKey {
    match scope {
        TranscriptScope::Root => RowKey::new(0, Lane::Runtime, 1),
        TranscriptScope::Agent(_) => RowKey::TRUNCATION,
    }
}

fn apply_bounded(state: &mut TranscriptState, patch: &mut TranscriptPatch) -> bool {
    // Retention removes the oldest body rows, never the session header.
    while state.apply(patch.clone()).is_err() {
        let marker = truncation_key(&patch.scope);
        if !patch.upserts.iter().any(|item| item.key == marker) {
            patch.upserts.push(TranscriptItem {
                key: marker,
                row: TranscriptRow::Truncated,
            });
            patch.upserts.sort_by_key(|item| item.key);
        }
        let Some(key) = state
            .items()
            .keys()
            .find(|key| {
                !patch.deletes.contains(key)
                    && !patch.upserts.iter().any(|item| item.key == **key)
                    && !matches!(
                        state.items().get(key),
                        Some(TranscriptRow::SessionHeader { .. })
                    )
            })
            .copied()
        else {
            return false;
        };
        patch.deletes.push(key);
        patch.deletes.sort_unstable();
    }
    true
}

#[derive(Default)]
pub(in crate::hosted::runtime) struct Presentations {
    root_changes: Option<tokio::sync::watch::Sender<()>>,
    root_applied: Option<(String, FeedSeq)>,
    root_overrides: BTreeSet<RowKey>,
    pending_product_rows: BTreeMap<String, RowKey>,
    // One root and at most the one agent this face serves. Revisions remain
    // monotonic across replacements, so a retired serve cannot share a baseline.
    states: BTreeMap<TranscriptScope, TranscriptState>,
    live: BTreeMap<TranscriptScope, live::LiveRows>,
    /// Each scope's repair notices, one per cause, each just after the last
    /// committed row at its repair. Every later snapshot of the scope carries
    /// them in place, so a repair stays readable, and scrolls away with its
    /// history, until the face clears or retires the scope.
    repairs: BTreeMap<TranscriptScope, BTreeMap<&'static str, TranscriptItem>>,
    pub(in crate::hosted::runtime) root_busy: bool,
    pub(in crate::hosted::runtime) root_terminal_status: bool,
}

impl Presentations {
    pub(in crate::hosted::runtime) fn keyed_root() -> Self {
        Self {
            root_changes: Some(tokio::sync::watch::channel(()).0),
            ..Self::default()
        }
    }

    pub(in crate::hosted::runtime) const fn emits_keyed_root(&self) -> bool {
        self.root_changes.is_some()
    }

    pub(in crate::hosted::runtime) fn root_changes(
        &self,
    ) -> Option<tokio::sync::watch::Receiver<()>> {
        self.root_changes
            .as_ref()
            .map(tokio::sync::watch::Sender::subscribe)
    }

    pub(in crate::hosted::runtime) fn mark_root_publication(
        &mut self,
        session: &str,
        applied: Option<FeedSeq>,
    ) {
        if let Some(changes) = &self.root_changes {
            self.root_applied = applied.map(|applied| (session.to_owned(), applied));
            self.root_overrides.clear();
            changes.send_replace(());
        }
    }

    pub(in crate::hosted::runtime) fn capture_root(
        &self,
        session: &str,
    ) -> Option<super::super::RootHistoryCapture> {
        let (_, applied) = self
            .root_applied
            .as_ref()
            .filter(|(owner, _)| owner == session)?;
        let scope = TranscriptScope::Root;
        let state = self.states.get(&scope)?;
        let provisional_start = RowKey::new(1 << 63, Lane::Runtime, 0);
        let mut items: BTreeMap<_, _> = state.items().range(provisional_start..).collect();
        items.extend(
            self.root_overrides
                .iter()
                .filter_map(|key| state.items().get_key_value(key)),
        );
        if let Some(live) = self.live.get(&scope) {
            items.extend(live.pending_items());
        }
        Some(super::super::RootHistoryCapture {
            applied: *applied,
            revision: state.revision(),
            pending_product_rows: self.pending_product_rows.clone(),
            items: items
                .into_iter()
                .map(|(&key, row)| TranscriptItem {
                    key,
                    row: row.clone(),
                })
                .collect(),
        })
    }

    pub(in crate::hosted::runtime) fn advance_root_history(
        &mut self,
        session: &str,
        applied: FeedSeq,
    ) {
        if let Some((owner, current)) = &mut self.root_applied
            && owner == session
            && *current < applied
        {
            *current = applied;
            if let Some(changes) = &self.root_changes {
                changes.send_replace(());
            }
        }
    }

    pub(in crate::hosted::runtime) fn root_row_slice(
        &self,
        key: RowKey,
        offset: u64,
    ) -> Result<LiveRowSlice, LiveRowReadError> {
        let root = TranscriptScope::Root;
        let body = self
            .live
            .get(&root)
            .and_then(|live| live.pending_row(key))
            .or_else(|| self.states.get(&root)?.items().get(&key))
            .and_then(|row| repair::live_body(key, row))
            .ok_or(LiveRowReadError::RowGone)?;
        repair::row_slice(body, offset)
    }

    pub(in crate::hosted::runtime) fn replay_root<P: ProtocolExtension>(
        &mut self,
        sink: &HostEventSender<P>,
    ) {
        let root = TranscriptScope::Root;
        if sink.transcript_resnapshot_required_for(&root)
            || self
                .states
                .get(&root)
                .is_none_or(|state| state.revision() == 0)
        {
            self.resync(&root, sink);
            return;
        }
        let upserts = self
            .live
            .get_mut(&root)
            .map_or_else(Vec::new, live::LiveRows::drain_pending);
        if !upserts.is_empty() {
            // A repair replaces the preview on its recipient. Publish staged
            // rows first, without ending their streams or giving healthy holders
            // a full snapshot. The repairing holder gets the resulting revision.
            let change = live::LiveChange {
                upserts,
                deletes: Vec::new(),
            };
            if !self.apply_live_change(root.clone(), change, sink) {
                return;
            }
        }
        if let Some(state) = self.states.get(&root) {
            let _ = sink.replay_root_snapshot(PresentationSnapshot {
                revision: state.revision(),
                items: state
                    .items()
                    .iter()
                    .map(|(key, row)| TranscriptItem {
                        key: *key,
                        row: row.clone(),
                    })
                    .collect(),
                ..PresentationSnapshot::default()
            });
        }
    }

    pub(in crate::hosted::runtime) fn snapshot<P: ProtocolExtension>(
        &mut self,
        mut snapshot: PresentationSnapshot,
        sink: &HostEventSender<P>,
    ) -> bool {
        if let Some(pending) = self
            .states
            .get(&snapshot.scope)
            .filter(|state| state.revision() == 0)
        {
            let committed_calls: BTreeSet<_> = snapshot
                .items
                .iter()
                .filter_map(|item| item.row.call_id())
                .collect();
            let mut notices: BTreeSet<_> = snapshot
                .items
                .iter()
                .filter_map(|item| match &item.row {
                    TranscriptRow::Notice(notice) => Some(notice.text.as_str()),
                    _ => None,
                })
                .collect();
            let named_pending: BTreeSet<_> = self.pending_product_rows.values().copied().collect();
            let carry: Vec<_> = pending
                .items()
                .iter()
                .filter(|(key, row)| {
                    if snapshot.items.iter().any(|item| item.key == **key) {
                        return false;
                    }
                    // If the key read fails after commit, the first projection can
                    // show a named row at both keys until settlement removes the preview.
                    if !provisional(**key)
                        || (snapshot.scope == TranscriptScope::Root && named_pending.contains(key))
                    {
                        return true;
                    }
                    if row.call_id().is_some_and(|id| committed_calls.contains(id))
                        || snapshot.items.iter().any(|item| item.row == **row)
                    {
                        return false;
                    }
                    match row {
                        TranscriptRow::Notice(notice) => notices.insert(notice.text.as_str()),
                        _ => true,
                    }
                })
                .map(|(key, row)| TranscriptItem {
                    key: *key,
                    row: row.clone(),
                })
                .collect();
            snapshot.items.extend(carry);
            snapshot.items.sort_by_key(|item| item.key);
        }
        let invalid = snapshot.validate().err();
        if let Some(error) = &invalid {
            debug_assert!(false, "invalid transcript snapshot: {error:?}");
            self.note_repair(&snapshot, error);
        }
        self.keep_repair_notices(&mut snapshot);
        if invalid.is_some() || snapshot.validate().is_err() {
            snapshot = repair::snapshot(snapshot);
        }
        let Some(revision) = sink.next_presentation_revision() else {
            return false;
        };
        snapshot.revision = revision;
        let scope = snapshot.scope.clone();
        let mut state = TranscriptState::default();
        if state.replace(snapshot.clone()).is_err() {
            return false;
        }
        if matches!(scope, TranscriptScope::Agent(_)) {
            self.states
                .retain(|key, _| *key == TranscriptScope::Root || *key == scope);
            self.live
                .retain(|key, _| *key == TranscriptScope::Root || *key == scope);
            self.repairs
                .retain(|key, _| *key == TranscriptScope::Root || *key == scope);
        }
        self.live
            .entry(scope.clone())
            .or_default()
            .reset(state.items());
        if scope == TranscriptScope::Root {
            self.pending_product_rows
                .retain(|_, key| state.items().contains_key(key));
        }
        self.states.insert(scope, state);
        sink.send(HostEvent::PresentationSnapshot(snapshot)).is_ok()
    }

    pub(in crate::hosted::runtime) fn publish<P: ProtocolExtension>(
        &mut self,
        mut snapshot: PresentationSnapshot,
        sink: &HostEventSender<P>,
    ) -> bool {
        if snapshot.validate().is_err() {
            return self.snapshot(snapshot, sink);
        }
        if sink.transcript_resnapshot_required_for(&snapshot.scope) {
            return self.snapshot(snapshot, sink);
        }
        self.keep_repair_notices(&mut snapshot);
        if snapshot.validate().is_err() {
            snapshot = repair::snapshot(snapshot);
        }
        let Some(before) = self
            .states
            .get(&snapshot.scope)
            .filter(|state| state.revision() != 0)
        else {
            return self.snapshot(snapshot, sink);
        };
        let Some(revision) = sink.next_presentation_revision() else {
            return false;
        };
        let after = snapshot
            .items
            .into_iter()
            .map(|item| (item.key, item.row))
            .collect();
        let patch = TranscriptPatch::between(
            snapshot.scope.clone(),
            before.revision(),
            revision,
            before.items(),
            &after,
        );
        let Some(state) = self.states.get_mut(&snapshot.scope) else {
            return false;
        };
        if state.apply(patch.clone()).is_err() {
            return false;
        }
        self.live
            .entry(snapshot.scope.clone())
            .or_default()
            .reset(state.items());
        if snapshot.scope == TranscriptScope::Root {
            self.pending_product_rows
                .retain(|_, key| state.items().contains_key(key));
        }
        // A refusal is remembered by the mailbox. Keep the current source
        // baseline, so overflow or a consumer's resync gets the complete view.
        let scope = patch.scope.clone();
        if sink.send(HostEvent::TranscriptPatch(patch)).is_ok() {
            true
        } else {
            self.resync(&scope, sink)
        }
    }

    pub(in crate::hosted::runtime) fn resync<P: ProtocolExtension>(
        &mut self,
        scope: &TranscriptScope,
        sink: &HostEventSender<P>,
    ) -> bool {
        let Some(state) = self.states.get(scope) else {
            return false;
        };
        let mut live = self.live.remove(scope);
        let mut rows = state.items().clone();
        if let Some(live) = &mut live {
            rows.extend(
                live.drain_pending()
                    .into_iter()
                    .map(|item| (item.key, item.row)),
            );
        }
        let mut snapshot = PresentationSnapshot {
            scope: scope.clone(),
            items: rows
                .into_iter()
                .map(|(key, row)| TranscriptItem { key, row })
                .collect(),
            ..PresentationSnapshot::default()
        };
        if snapshot.validate().is_err() {
            snapshot = repair::snapshot(snapshot);
        }
        let sent = self.snapshot(snapshot, sink);
        if let Some(live) = live {
            let mut live = live;
            if let Some(state) = self.states.get(scope) {
                live.retain(state.items());
            }
            self.live.insert(scope.clone(), live);
        }
        sent
    }

    pub(in crate::hosted::runtime) fn clear(&mut self) {
        self.mark_root_publication("", None);
        self.pending_product_rows.clear();
        self.states.clear();
        self.live.clear();
        self.repairs.clear();
    }

    pub(in crate::hosted::runtime) fn close_agent(&mut self) {
        self.states
            .retain(|scope, _| *scope == TranscriptScope::Root);
        self.live.retain(|scope, _| *scope == TranscriptScope::Root);
        self.repairs
            .retain(|scope, _| *scope == TranscriptScope::Root);
    }

    /// Records the first repair of each cause in a scope: one host-log line
    /// with the refused snapshot's shape, and one notice its presentation
    /// keeps (spec 02 §2.6). Rows are never logged.
    fn note_repair(&mut self, snapshot: &PresentationSnapshot, error: &PresentationError) {
        let (cause, slot) = repair_cause(error);
        let notices = self.repairs.entry(snapshot.scope.clone()).or_default();
        if notices.contains_key(cause) {
            return;
        }
        // A reserved ordinal after the last committed row: it sorts before
        // every row a later record derives and collides with no stored row.
        let anchor = snapshot
            .items
            .iter()
            .map(|item| item.key)
            .filter(|key| key.anchor < 1_u64 << 63 && !is_repair_key(*key))
            .max()
            .map_or(0, |key| key.anchor);
        let key = RowKey::new(anchor, Lane::Product, REPAIR_ORDINALS - slot);
        let misordered = snapshot
            .items
            .windows(2)
            .find(|pair| pair[0].key >= pair[1].key)
            .map(|pair| (pair[0].key, pair[1].key));
        tracing::warn!(
            target: "plak.presentation",
            scope = ?snapshot.scope,
            ?error,
            ?misordered,
            rows = snapshot.items.len(),
            bytes = snapshot
                .items
                .iter()
                .map(|item| row_bytes(&item.row))
                .fold(0_usize, usize::saturating_add),
            "invalid transcript presentation repaired"
        );
        notices.insert(
            cause,
            TranscriptItem {
                key,
                row: TranscriptRow::error(
                    crate::hosted::sessions::NoticeScope::Host,
                    format!(
                        "invalid transcript presentation ({cause}); showing a repaired view, \
                         details in the host log"
                    ),
                ),
            },
        );
    }

    /// Adds the scope's repair notices to `snapshot` at their keys.
    fn keep_repair_notices(&self, snapshot: &mut PresentationSnapshot) {
        let Some(notices) = self.repairs.get(&snapshot.scope) else {
            return;
        };
        for notice in notices.values() {
            if let Err(at) = snapshot
                .items
                .binary_search_by_key(&notice.key, |item| item.key)
            {
                snapshot.items.insert(at, notice.clone());
            }
        }
    }

    pub(in crate::hosted::runtime) fn observe_product_row<P: ProtocolExtension>(
        &mut self,
        id: &str,
        key: RowKey,
        row: &TranscriptRow,
        sink: &HostEventSender<P>,
    ) -> bool {
        let scope = TranscriptScope::Root;
        self.states.entry(scope.clone()).or_default();
        let key = if self.root_changes.is_some() && provisional(key) {
            *self
                .pending_product_rows
                .entry(id.to_owned())
                .or_insert(key)
        } else {
            key
        };
        self.live
            .entry(scope.clone())
            .or_default()
            .product_boundary(key);
        let mut change = live::LiveChange::default();
        self.stage_product_row(id, key, row, &mut change);
        self.apply_live_change(scope, change, sink)
    }

    fn stage_product_row(
        &self,
        id: &str,
        key: RowKey,
        row: &TranscriptRow,
        change: &mut live::LiveChange,
    ) {
        if !provisional(key)
            && let Some(&pending) = self.pending_product_rows.get(id)
        {
            change.deletes.push(pending);
        }
        change.upserts.push(TranscriptItem {
            key,
            row: crate::hosted::sessions::bound_row(row.clone()),
        });
    }

    pub(in crate::hosted::runtime) fn pending_product_row_ids(&self) -> Vec<String> {
        self.pending_product_rows.keys().cloned().collect()
    }

    pub(in crate::hosted::runtime) fn forget_pending_product_row(&mut self, id: &str) {
        self.pending_product_rows.remove(id);
    }

    pub(in crate::hosted::runtime) fn align_pending_product_rows<'a>(
        &self,
        snapshot: &mut PresentationSnapshot,
        pending: impl Iterator<Item = (RowKey, &'a str)>,
    ) {
        if self.pending_product_rows.is_empty() {
            return;
        }
        let mut changed = false;
        for (internal, id) in pending {
            if let Some(&live) = self.pending_product_rows.get(id)
                && internal != live
                && let Some(item) = snapshot.items.iter_mut().find(|item| item.key == internal)
            {
                item.key = live;
                changed = true;
            }
        }
        if changed {
            snapshot.items.sort_by_key(|item| item.key);
        }
    }

    pub(in crate::hosted::runtime) fn settle_pending_product_rows<P: ProtocolExtension>(
        &mut self,
        rows: Vec<(String, RowKey)>,
        sink: &HostEventSender<P>,
    ) {
        let mut change = live::LiveChange::default();
        let Some(state) = self.states.get(&TranscriptScope::Root) else {
            return;
        };
        for (id, canonical) in rows {
            if let Some(&key) = self.pending_product_rows.get(&id)
                && let Some(row) = state.items().get(&key)
            {
                self.stage_product_row(&id, canonical, row, &mut change);
            }
        }
        if !change.deletes.is_empty() {
            change.deletes.sort_unstable();
            change.upserts.sort_by_key(|item| item.key);
            let _ = self.apply_live_change(TranscriptScope::Root, change, sink);
        }
    }

    pub(in crate::hosted::runtime) fn observe<P: ProtocolExtension, E: ProtocolExtension>(
        &mut self,
        scope: TranscriptScope,
        event: &HostEvent<E>,
        sink: &HostEventSender<P>,
    ) -> bool {
        if matches!(scope, TranscriptScope::Agent(_)) && !self.states.contains_key(&scope) {
            self.states.retain(|key, _| *key == TranscriptScope::Root);
            self.live.retain(|key, _| *key == TranscriptScope::Root);
            self.repairs.retain(|key, _| *key == TranscriptScope::Root);
        }
        let state = self.states.entry(scope.clone()).or_insert_with(|| {
            let mut state = TranscriptState::default();
            let _ = state.replace(PresentationSnapshot {
                scope: scope.clone(),
                ..PresentationSnapshot::default()
            });
            state
        });
        let attached = state.revision() != 0;
        // Root streaming starts only after its attachment baseline. Before
        // then retain opening notices, not arbitrary text sent to an unattached
        // face (including root traffic while inspecting a standalone child).
        if !attached && !matches!(event, HostEvent::Row(_)) {
            return true;
        }
        if self.root_changes.is_some() && scope == TranscriptScope::Root {
            match event {
                HostEvent::AssistantDelta(text) => return self.stream_root(None, text, sink),
                HostEvent::ReasoningDelta { location_key, text } => {
                    return self.stream_root(Some(location_key), text, sink);
                }
                _ => {}
            }
        }
        let Some(changes) = self
            .live
            .entry(scope.clone())
            .or_default()
            .observe(event, state.items())
        else {
            if let HostEvent::ToolLine { call_id, name, .. } = event
                && matches!(scope, TranscriptScope::Agent(_))
                && let Some(tool) = self
                    .live
                    .get(&scope)
                    .and_then(|live| live.pending_tool(call_id.as_deref().unwrap_or(name)))
                && sink
                    .send(ContentEvent::TranscriptStream {
                        scope: scope.clone(),
                        delta:
                            plakous_host_protocol::views::transcript::TranscriptStreamDelta::Tool(
                                Box::new(tool.clone()),
                            ),
                    })
                    .is_err()
            {
                return self.resync(&scope, sink);
            }
            return true;
        };
        self.apply_live_change(scope, changes, sink)
    }

    fn stream_root<P: ProtocolExtension>(
        &mut self,
        location: Option<&str>,
        text: &str,
        sink: &HostEventSender<P>,
    ) -> bool {
        if text.is_empty() {
            return true;
        }
        let scope = TranscriptScope::Root;
        let (key, opening) = self
            .live
            .entry(scope.clone())
            .or_default()
            .open_keyed_run(location);
        if let Some(opening) = opening
            && !self.apply_live_change(scope.clone(), opening, sink)
        {
            return false;
        }
        let Some(delta) = self
            .live
            .get_mut(&scope)
            .and_then(|live| live.append_keyed(key, text, self.states.get(&scope)?.items()))
        else {
            return true;
        };
        sink.send(ContentEvent::TranscriptStream { scope, delta })
            .is_ok()
    }

    fn apply_live_change<P: ProtocolExtension>(
        &mut self,
        scope: TranscriptScope,
        changes: live::LiveChange,
        sink: &HostEventSender<P>,
    ) -> bool {
        let Some(state) = self.states.get_mut(&scope) else {
            return false;
        };
        if changes.deletes.is_empty()
            && changes
                .upserts
                .iter()
                .all(|item| state.items().get(&item.key) == Some(&item.row))
        {
            return true;
        }
        let attached = state.revision() != 0;
        let revision = if attached {
            let Some(revision) = sink.next_presentation_revision() else {
                return false;
            };
            revision
        } else {
            1
        };
        let mut patch = TranscriptPatch {
            scope: scope.clone(),
            from_revision: state.revision(),
            to_revision: revision,
            upserts: changes.upserts,
            deletes: changes.deletes,
        };
        if !apply_bounded(state, &mut patch) {
            return false;
        }
        if self.root_changes.is_some() && scope == TranscriptScope::Root {
            self.pending_product_rows
                .retain(|_, key| state.items().contains_key(key));
            self.root_overrides.extend(
                patch
                    .upserts
                    .iter()
                    .filter_map(|item| (!provisional(item.key)).then_some(item.key)),
            );
            for key in &patch.deletes {
                self.root_overrides.remove(key);
            }
        }
        let live = self.live.entry(scope.clone()).or_default();
        if !patch.deletes.is_empty() {
            live.retain(state.items());
        }
        live.track_product_rows(&patch.upserts);
        if !attached {
            let baseline = PresentationSnapshot {
                scope,
                items: state
                    .items()
                    .iter()
                    .map(|(key, row)| TranscriptItem {
                        key: *key,
                        row: row.clone(),
                    })
                    .collect(),
                ..PresentationSnapshot::default()
            };
            let _ = state.replace(baseline);
            return true;
        }
        if sink.send(HostEvent::TranscriptPatch(patch)).is_err()
            || sink.transcript_resnapshot_required_for(&scope)
        {
            return self.resync(&scope, sink);
        }
        true
    }

    pub(in crate::hosted::runtime) fn resync_gaps<P: ProtocolExtension>(
        &mut self,
        sink: &HostEventSender<P>,
    ) {
        let scopes: Vec<_> = self
            .states
            .keys()
            .filter(|scope| sink.transcript_resnapshot_required_for(scope))
            .cloned()
            .collect();
        for scope in scopes {
            self.resync(&scope, sink);
        }
    }
}

pub(in crate::hosted::runtime) fn live_row_len(item: &TranscriptItem) -> Option<u64> {
    repair::live_body(item.key, &item.row).map(|body| body.len() as u64)
}

/// The top product-lane ordinals of every anchor are the repair notices', one
/// per cause; no store numbers that far.
const REPAIR_ORDINALS: u32 = u32::MAX;
const REPAIR_CAUSES: u32 = 7;

const fn is_repair_key(key: RowKey) -> bool {
    matches!(key.lane, Lane::Product) && key.ordinal > REPAIR_ORDINALS - REPAIR_CAUSES
}

/// A repair's cause and its slot among the reserved ordinals.
const fn repair_cause(error: &PresentationError) -> (&'static str, u32) {
    match error {
        PresentationError::UnsupportedSchema(_) => ("unsupported schema", 0),
        PresentationError::ItemLimit => ("row limit", 1),
        PresentationError::ByteLimit => ("byte limit", 2),
        PresentationError::KeyOrder => ("rows out of key order", 3),
        PresentationError::ConflictingKey => ("conflicting key", 4),
        PresentationError::ScopeMismatch => ("scope mismatch", 5),
        PresentationError::RevisionMismatch { .. } | PresentationError::NonAdvancingRevision => {
            ("revision mismatch", 6)
        }
    }
}

#[cfg(test)]
mod tests;
