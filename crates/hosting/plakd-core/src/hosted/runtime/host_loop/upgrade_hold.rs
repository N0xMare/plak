//! The root's side of the host's upgrade admission hold (spec 02 §4.6).
//!
//! While the hold lasts, an idle root starts no turn: a new prompt, a queued
//! item and an automatic wake all stay durable in the session queue. The root
//! records which items the hold kept back, in queue order, so a planned
//! handoff can carry them; after the release they start in that order.

use super::{RootActor, SessionQueueDrainState, SessionQueueItem, UserAction};
use crate::hosted::runtime::admission::{accept_draft, emit_prompt_history, emit_queue_snapshot};
use crate::hosted::runtime::upgrade_hold::merge;
use crate::hosted::sessions::{NoticeScope, SessionRecord, TranscriptRow};
use crate::hosted::surface_protocol::ContentEvent;
use plakous_host_protocol::status::{HostPhase, HostStatusDetail};

/// The notice a prompt the hold kept back carries.
pub(in crate::hosted::runtime) const HELD_FOR_UPGRADE: &str =
    "held for a host upgrade: this prompt is queued and starts once the upgrade completes";

/// The queue item `id` names, while it can still be delivered.
fn startable(session: &SessionRecord, id: &str) -> Option<SessionQueueItem> {
    session
        .pending_queue
        .iter()
        .find(|item| {
            item.id == id
                && !session.queue_commands.is_rejected(item)
                && !session.queue_commands.is_consumed(item)
        })
        .cloned()
}

impl<P: plakous_host_protocol::ProtocolExtension> RootActor<'_, P> {
    pub(super) fn admission_held(&self) -> bool {
        self.role.config.state_roots.admission_hold().held()
    }

    /// Takes back, once per session, the items the host recorded for it (a
    /// carried handoff's, or a previous root's before an idle release), and
    /// clears this root's record; while the hold lasts it records again what
    /// this root holds. Returns whether the hold lasts.
    pub(super) fn sync_upgrade_hold(&mut self) -> bool {
        let hold = self.role.config.state_roots.admission_hold().clone();
        let session = &self.role.config.session;
        let recorded = hold.adopt(&session.id);
        if self.role.upgrade_adopted.as_deref() != Some(session.id.as_str()) {
            self.role.upgrade_adopted = Some(session.id.clone());
            merge(&mut self.role.upgrade_held, recorded);
        }
        self.role
            .upgrade_held
            .retain(|id| session.pending_queue.iter().any(|item| &item.id == id));
        let holding = hold.held();
        if holding {
            hold.note(&session.id, self.held_items());
        }
        holding
    }

    /// Forgets what this root held: an operator's quit leaves its queue
    /// paused, as any quit does, and the release does not start it.
    pub(super) fn forget_upgrade_hold(&mut self) {
        self.role.upgrade_held.clear();
        self.role
            .config
            .state_roots
            .admission_hold()
            .note(&self.role.config.session.id, Vec::new());
    }

    /// The items the hold keeps from starting, in queue order: everything an
    /// automatic drain would deliver, and the prompts that would have
    /// started at once.
    fn held_items(&self) -> Vec<String> {
        let session = &self.role.config.session;
        let draining = session.queue_drain_state == SessionQueueDrainState::LiveAutoDrain;
        session
            .pending_queue
            .iter()
            .filter(|item| draining || self.role.upgrade_held.contains(&item.id))
            .filter(|item| startable(session, &item.id).is_some())
            .map(|item| item.id.clone())
            .collect()
    }

    /// Once the hold is released, the first held item in the live queue's
    /// order, so a reorder during the hold is honoured.
    pub(super) fn next_released(&mut self) -> Option<SessionQueueItem> {
        let session = &self.role.config.session;
        let item = session
            .pending_queue
            .iter()
            .find(|item| self.role.upgrade_held.contains(&item.id))
            .and_then(|item| startable(session, &item.id))?;
        self.role.upgrade_held.retain(|id| id != &item.id);
        Some(item)
    }

    /// Whether an idle prompt must queue: the hold lasts, or the release
    /// has not yet started what it held.
    pub(super) fn queues_behind_hold(&self) -> bool {
        self.admission_held()
            || self
                .role
                .upgrade_held
                .iter()
                .any(|id| startable(&self.role.config.session, id).is_some())
    }

    /// Acknowledges an idle prompt that queues behind the hold, as a busy
    /// root acknowledges a follow-up.
    pub(super) fn hold_idle_prompt(&mut self, action: UserAction<P>, item: &SessionQueueItem) {
        let events = &self.role.events;
        emit_queue_snapshot(events, &self.role.config.session);
        emit_prompt_history(events, &self.role.config.session);
        accept_draft(events, action);
        let _ = events.send(ContentEvent::PromptAdmitted(item.protocol(false)));
        self.hold_queued(item);
    }

    /// Keeps an already-queued item from starting until the release, and
    /// says why while the hold lasts.
    pub(super) fn hold_queued(&mut self, item: &SessionQueueItem) {
        merge(&mut self.role.upgrade_held, vec![item.id.clone()]);
        let events = &self.role.events;
        emit_queue_snapshot(events, &self.role.config.session);
        let _ = events.send(ContentEvent::Status {
            phase: HostPhase::Idle,
            queue_len: self.role.config.session.pending_queue.len(),
            detail: Some(HostStatusDetail::QueuedFollowUp),
        });
        if self.admission_held() {
            let _ = events.notice(TranscriptRow::info(NoticeScope::Queue, HELD_FOR_UPGRADE));
        }
        self.sync_upgrade_hold();
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
