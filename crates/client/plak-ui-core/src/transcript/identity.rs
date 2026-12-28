//! Which stored row is the reply that was streaming.
//!
//! The host streams a reply under a temporary key and stores it under another
//! one, and protocol 14 does not link the two. Between them the reply can be
//! in neither place: an attach or a resync leaves it out until its next text,
//! and a reply that called tools is stored only with their results.

use std::collections::BTreeMap;
use std::mem::discriminant;

use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};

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
    /// Whether the host's text still starts where `row` does. After a resync
    /// the host sends the rest of the reply without its start.
    whole: bool,
    /// The turn that ran when the view last had it.
    turn: Option<String>,
    /// Whether the view no longer has it.
    missing: bool,
    /// Whether a stored reply may be this one, though it was not matched: it
    /// came while this one still streamed, or its text differs. Holding this
    /// one could show it twice.
    doubtful: bool,
}

impl Live {
    fn see(&mut self, row: &TranscriptRow) {
        let text = streamed(row).unwrap_or_default();
        self.missing = false;
        self.whole = text.starts_with(streamed(&self.row).unwrap_or_default());
        self.grow(text);
    }

    fn grow(&mut self, text: &str) {
        if self.whole
            && let Some(held) = streamed_mut(&mut self.row)
            && let Some(rest) = text.get(held.len()..)
        {
            held.push_str(rest);
        }
    }

    /// Whether `stored` is this reply: it has text, and the stored text starts
    /// with it as far as the page carries that text.
    fn is(&self, stored: &Row<'_>) -> bool {
        let (Some(live), Some(text)) = (streamed(&self.row), streamed(stored.row)) else {
            return false;
        };
        let omitted = usize::try_from(stored.truncated.unwrap_or(0)).unwrap_or(usize::MAX);
        !live.is_empty()
            && self.same_kind(stored)
            && (text.starts_with(live)
                || live.starts_with(text) && live.len() - text.len() <= omitted)
    }

    fn same_kind(&self, stored: &Row<'_>) -> bool {
        discriminant(&self.row) == discriminant(stored.row)
    }
}

/// The identities of one transcript's rows.
#[derive(Debug, Default)]
pub(super) struct Identities {
    /// In the order they started.
    live: Vec<Live>,
    /// The stored rows that were live here. Any other row is named by its key,
    /// so a page loaded again needs no memory of it.
    inherited: BTreeMap<RowKey, RowId>,
    /// The keys of the stored rows at the last update, in order.
    stored: Vec<RowKey>,
}

impl Identities {
    pub(super) fn id(&self, key: RowKey) -> RowId {
        let live = self.live.iter().find(|live| live.key == key);
        live.map(|live| live.id)
            .or_else(|| self.inherited.get(&key).copied())
            .unwrap_or(RowId { key, reuse: 0 })
    }

    /// The replies to show that the view does not have.
    pub(super) fn held(&self) -> impl Iterator<Item = &Live> {
        self.live
            .iter()
            .filter(|live| live.missing && live.whole && !live.doubtful)
    }

    pub(super) fn grow(&mut self, key: RowKey, text: &str) {
        if let Some(live) = self.live.iter_mut().find(|live| live.key == key) {
            live.grow(text);
        }
    }

    /// Takes every row the view holds, in order, and the turn that runs.
    pub(super) fn update(&mut self, rows: &[Row<'_>], turn: Option<&str>) {
        let (stored, live) =
            rows.split_at(rows.partition_point(|row| row.key.anchor < LIVE_ANCHOR));
        for held in &mut self.live {
            held.missing = true;
        }
        let mut started = Vec::new();
        for row in live.iter().filter(|row| streamed(row.row).is_some()) {
            match self.live.iter_mut().find(|held| held.key == row.key) {
                Some(held) => held.see(row.row),
                None => started.push(row),
            }
        }
        self.settle(stored);
        self.live.retain(|live| {
            !live.missing || started.is_empty() && turn.is_some() && live.turn.as_deref() == turn
        });
        for row in started {
            self.live.push(Live {
                key: row.key,
                id: self.unused(row.key),
                row: row.row.clone(),
                after: None,
                whole: true,
                turn: None,
                missing: false,
                doubtful: false,
            });
        }
        let after = stored.last().map(|row| row.key);
        for live in self.live.iter_mut().filter(|live| !live.missing) {
            live.after = after;
            live.turn = turn.map(str::to_owned);
        }
        self.stored.clear();
        self.stored.extend(stored.iter().map(|row| row.key));
    }

    /// Hands the identity of each reply that went missing to the next newly
    /// stored row that is that reply.
    fn settle(&mut self, stored: &[Row<'_>]) {
        if self.live.is_empty() {
            return;
        }
        // An older page adds rows before the first one held. A reply is stored
        // ahead of its tool rows, so it is not always the last row.
        let first = self.stored.first();
        let mut fresh: Vec<&Row<'_>> = stored
            .iter()
            .filter(|row| {
                streamed(row.row).is_some()
                    && first.is_none_or(|first| row.key > *first)
                    && self.stored.binary_search(&row.key).is_err()
            })
            .collect();
        let inherited = &mut self.inherited;
        self.live.retain(|live| {
            let mut matches = fresh.iter().filter(|row| live.missing && live.is(row));
            let Some(key) = matches.next().map(|row| row.key) else {
                return true;
            };
            inherited.insert(key, live.id);
            fresh.retain(|row| row.key > key || !live.same_kind(row));
            false
        });
        for live in &mut self.live {
            live.doubtful |= fresh
                .iter()
                .any(|row| live.is(row) || live.missing && live.same_kind(row));
        }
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

/// The text of a row the host can stream.
fn streamed(row: &TranscriptRow) -> Option<&str> {
    match row {
        TranscriptRow::Assistant { text } => Some(text),
        TranscriptRow::Thinking(thinking) => Some(&thinking.text),
        _ => None,
    }
}

fn streamed_mut(row: &mut TranscriptRow) -> Option<&mut String> {
    match row {
        TranscriptRow::Assistant { text } => Some(text),
        TranscriptRow::Thinking(thinking) => Some(&mut thinking.text),
        _ => None,
    }
}
