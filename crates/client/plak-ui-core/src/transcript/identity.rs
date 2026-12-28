//! Which stored row is the reply that was streaming.
//!
//! The host streams a reply under a temporary key and stores it under another
//! one, and protocol 14 does not link the two. Between them the reply can be
//! in neither place: an attach or a resync leaves it out until its next text,
//! and a reply that called tools is stored only with their results.

use std::collections::BTreeMap;

use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};

use super::bodies::body_mut;
use super::{Row, RowId};

/// Rows at or past this anchor are streaming, not stored.
const LIVE_ANCHOR: u64 = 1 << 63;

/// A reply that streams, or did and is not stored yet.
#[derive(Debug)]
pub(super) struct Live {
    pub(super) key: RowKey,
    pub(super) id: RowId,
    /// The reply as last seen, from its first byte.
    pub(super) row: TranscriptRow,
    /// The stored row it follows.
    pub(super) after: Option<RowKey>,
    /// Whether the view's text starts with that of `row`. After a resync the
    /// host can send the rest of the reply without its start; `row` shows until
    /// the view has all of it again.
    whole: bool,
    /// The turn that ran when the view last had it.
    turn: Option<String>,
    /// Whether the view no longer has it.
    missing: bool,
    /// The row that seemed to be this reply, stored while it still streamed.
    /// Holding this one once it stops would show it twice.
    stored: Option<RowKey>,
}

impl Live {
    /// Takes the view's whole text; answers whether it shows.
    fn grow(&mut self, text: &str) -> bool {
        let Some(held) = body_mut(&mut self.row) else {
            return false;
        };
        self.whole = self.whole || text.starts_with(held.as_str());
        if self.whole
            && let Some(rest) = text.get(held.len()..)
        {
            held.push_str(rest);
        }
        self.whole
    }

    /// Whether `stored` is this reply: it has text, and the stored text starts
    /// with it as far as the page carries that text.
    fn is(&self, stored: &Row<'_>) -> bool {
        let (Some(live), Some(text)) = (reply(&self.row), reply(stored.row)) else {
            return false;
        };
        let omitted = usize::try_from(stored.truncated.unwrap_or(0)).unwrap_or(usize::MAX);
        !live.is_empty()
            && (text.starts_with(live)
                || live.starts_with(text) && live.len() - text.len() <= omitted)
    }

    /// Whether the row it was stored under still seems to be this reply. Two
    /// replies can start the same and differ later.
    fn is_stored(&self, stored: &[Row<'_>]) -> bool {
        self.stored
            .and_then(|key| stored.binary_search_by_key(&key, |row| row.key).ok())
            .is_some_and(|at| self.is(&stored[at]))
    }
}

/// The identities of one transcript's rows.
#[derive(Debug, Default)]
pub(super) struct Identities {
    /// The host streams one reply at a time.
    live: Option<Live>,
    /// The stored rows that were live here. Any other row is named by its key,
    /// so a page loaded again needs no memory of it.
    inherited: BTreeMap<RowKey, RowId>,
    /// The keys of the stored rows at the last update, in order.
    stored: Vec<RowKey>,
}

impl Identities {
    pub(super) fn id(&self, key: RowKey) -> RowId {
        let live = self.live.as_ref().filter(|live| live.key == key);
        live.map(|live| live.id)
            .or_else(|| self.inherited.get(&key).copied())
            .unwrap_or(RowId { key, reuse: 0 })
    }

    /// The reply to list that the view does not have.
    pub(super) fn held(&self) -> Option<&Live> {
        self.live.as_ref().filter(|live| live.missing)
    }

    /// The reply under `key` when the view does not have it from its start.
    pub(super) fn shown(&self, key: RowKey) -> Option<&TranscriptRow> {
        self.live
            .as_ref()
            .filter(|live| live.key == key && (live.missing || !live.whole))
            .map(|live| &live.row)
    }

    /// Answers whether the reply shows the new text.
    pub(super) fn grow(&mut self, key: RowKey, text: &str) -> bool {
        self.live
            .as_mut()
            .filter(|live| live.key == key)
            .is_some_and(|live| live.grow(text))
    }

    /// Takes every row the view holds, in order, and the turn that runs.
    /// Answers with the new key and the text of a reply that is stored now.
    pub(super) fn update(
        &mut self,
        rows: &[Row<'_>],
        turn: Option<&str>,
    ) -> Option<(RowKey, String)> {
        let (stored, live) =
            rows.split_at(rows.partition_point(|row| row.key.anchor < LIVE_ANCHOR));
        let live = live
            .iter()
            .find_map(|row| Some((row.key, row.row, reply(row.row)?)));
        // An older page adds rows before the first one held. A reply is stored
        // ahead of its tool rows, so it is not always the last row.
        let first = self.stored.first();
        let mut fresh = stored.iter().filter(|row| {
            reply(row.row).is_some()
                && first.is_none_or(|first| row.key > *first)
                && self.stored.binary_search(&row.key).is_err()
        });
        let mut settled = None;
        self.live = self.live.take().and_then(|mut held| {
            if let Some((.., text)) = live.filter(|(key, ..)| *key == held.key) {
                held.missing = false;
                held.whole = false;
                held.grow(text);
                return Some(held);
            }
            if held.is_stored(stored) {
                return None;
            }
            held.missing = true;
            let mut fresh = fresh.clone().peekable();
            // A new reply that is not this one may be this one with its text
            // changed, so holding this one could show it twice.
            let waits = fresh.peek().is_none()
                && live.is_none()
                && turn.is_some()
                && held.turn.as_deref() == turn;
            let Some(row) = fresh.find(|row| held.is(row)) else {
                return waits.then_some(held);
            };
            self.inherited.insert(row.key, held.id);
            settled = body_mut(&mut held.row).map(|text| (row.key, std::mem::take(text)));
            None
        });
        if let Some((key, row, _)) = live {
            let id = self.unused(key);
            let live = self.live.get_or_insert_with(|| Live {
                key,
                id,
                row: row.clone(),
                after: None,
                whole: true,
                turn: None,
                missing: false,
                stored: None,
            });
            // On the first page every stored row is new, so none tells.
            if first.is_some() && !live.is_stored(stored) {
                let settled = settled.as_ref().map(|(key, _)| *key);
                // It is the newest reply, so of two it is the later one.
                live.stored = fresh
                    .rfind(|row| Some(row.key) != settled && live.is(row))
                    .map(|row| row.key);
            }
            live.after = stored.last().map(|row| row.key);
            live.turn = turn.map(str::to_owned);
        }
        self.stored.clear();
        self.stored.extend(stored.iter().map(|row| row.key));
        settled
    }

    /// The identity of a reply that starts under `key`, which an earlier reply
    /// may have used and taken along to its stored row.
    fn unused(&self, key: RowKey) -> RowId {
        let mut id = RowId { key, reuse: 0 };
        while self.inherited.values().any(|taken| *taken == id) {
            id.reuse += 1;
        }
        id
    }
}

/// The text of a reply, the one row the host streams.
fn reply(row: &TranscriptRow) -> Option<&str> {
    match row {
        TranscriptRow::Assistant { text } => Some(text),
        _ => None,
    }
}
