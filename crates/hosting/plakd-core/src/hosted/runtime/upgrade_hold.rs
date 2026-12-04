//! The host's admission hold for a planned same-key upgrade (spec 02 §4.6).
//!
//! While held, every root and child keeps the turn it is running but starts
//! no new one: prompts and queued work stay durable in their session queues.
//! Each root records which of its queue items the hold kept from starting, so
//! a planned restart can carry them and the next host admits exactly those.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

/// One host's admission hold, shared by every session and tree it serves.
/// A default hold is open and stays open unless the product holds it.
#[derive(Clone, Debug)]
pub struct AdmissionHold {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    held: tokio::sync::watch::Sender<bool>,
    /// Queue item ids, in queue order, each root's hold kept from starting.
    sessions: Mutex<BTreeMap<String, Vec<String>>>,
}

impl Default for AdmissionHold {
    fn default() -> Self {
        Self {
            inner: Arc::new(Inner {
                held: tokio::sync::watch::Sender::new(false),
                sessions: Mutex::default(),
            }),
        }
    }
}

impl AdmissionHold {
    /// Whether new turns wait.
    #[must_use]
    pub fn held(&self) -> bool {
        *self.inner.held.borrow()
    }

    /// Stops new turns from starting; running turns continue.
    pub fn hold(&self) {
        self.inner
            .held
            .send_if_modified(|held| !std::mem::replace(held, true));
    }

    /// Lets held work start again. The sessions that recorded held items
    /// remain recorded until each root takes them back.
    pub fn release(&self) {
        self.inner
            .held
            .send_if_modified(|held| std::mem::replace(held, false));
    }

    /// Wakes on every hold or release.
    #[must_use]
    pub fn changes(&self) -> tokio::sync::watch::Receiver<bool> {
        self.inner.held.subscribe()
    }

    /// Installs the held items a planned handoff carried to this host.
    pub fn carry(&self, sessions: BTreeMap<String, Vec<String>>) {
        let mut recorded = self.sessions();
        for (session, items) in sessions {
            merge(recorded.entry(session).or_default(), items);
        }
    }

    /// Records the items `session`'s root holds now, replacing its last
    /// record; an empty list forgets the session.
    pub fn note(&self, session: &str, items: Vec<String>) {
        let mut recorded = self.sessions();
        if items.is_empty() {
            recorded.remove(session);
        } else {
            recorded.insert(session.to_owned(), items);
        }
    }

    /// Takes `session`'s recorded items back into its root.
    #[must_use]
    pub fn adopt(&self, session: &str) -> Vec<String> {
        self.sessions().remove(session).unwrap_or_default()
    }

    /// Every session with recorded held items, for a handoff or a release
    /// that must reopen them.
    #[must_use]
    pub fn recorded(&self) -> BTreeMap<String, Vec<String>> {
        self.sessions().clone()
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Vec<String>>> {
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Appends the ids of `more` not already in `items`, keeping first order.
pub(crate) fn merge(items: &mut Vec<String>, more: Vec<String>) {
    for id in more {
        if !items.contains(&id) {
            items.push(id);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn hold_and_release_notify_only_on_change() {
        let hold = AdmissionHold::default();
        let mut changes = hold.changes();
        assert!(!hold.held());
        hold.hold();
        hold.hold();
        assert!(hold.held());
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        hold.release();
        assert!(!hold.held());
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn carried_items_merge_with_notes_and_are_adopted_once() {
        let hold = AdmissionHold::default();
        hold.note("s", vec!["a".into(), "b".into()]);
        hold.carry(BTreeMap::from([(
            "s".to_owned(),
            vec!["b".into(), "c".into()],
        )]));
        assert_eq!(hold.recorded()["s"], ["a", "b", "c"]);
        assert_eq!(hold.adopt("s"), ["a", "b", "c"]);
        assert_eq!(hold.adopt("s"), [] as [String; 0]);
        hold.note("t", vec!["x".into()]);
        hold.note("t", Vec::new());
        assert_eq!(hold.recorded(), BTreeMap::new());
    }
}
