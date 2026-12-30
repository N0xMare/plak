//! Which stored row is the reply that was streaming.
//!
//! The host streams a reply under a temporary key and stores it under another
//! one. Between them the reply can be in neither place: an attach or a resync
//! leaves it out until its next text, and a reply that called tools is stored
//! only with their results, which can be after the next reply started.
//!
//! Both rows and those of its tools name the reply. Where the host names none,
//! as an older one and any in a sub-agent's transcript, its place and its text
//! have to tell, which can be wrong.

use std::collections::BTreeMap;

use plak_client::view::Row;
use plakd_wire_types::v14::RowOrigin;
use plakd_wire_types::views::presentation::ActivityKind;
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};

use super::RowId;
use super::bodies::body_mut;

/// A reply that streams, or did and is not stored yet.
#[derive(Debug)]
pub(super) struct Live {
    pub(super) key: RowKey,
    /// What its rows name, where the host tells.
    origin: Option<RowOrigin>,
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

    /// Whether `row` says that it came from this reply.
    fn made(&self, row: &Row) -> bool {
        self.origin.is_some() && self.origin == row.origin
    }

    /// The row to list it after, given the `stored` ones and the replies that
    /// came `later`: right before the tools it called, or behind all that an
    /// earlier reply left. While it streams it follows every other row.
    fn place(&self, stored: &[&Row], later: &[Self]) -> Option<RowKey> {
        if let Some(at) = stored.iter().position(|row| self.made(row)) {
            return Some(stored[at.checked_sub(1)?].key);
        }
        let earlier = |row: &&&Row| {
            !self.missing
                || matches!(row.origin, Some(RowOrigin::Reply(_)))
                    && !later.iter().any(|reply| reply.made(row))
        };
        let last = stored.iter().rfind(earlier).map(|row| row.key);
        self.after.max(last)
    }

    /// Whether `stored` is this reply: it has text, and the stored text starts
    /// with it as far as the page carries that text.
    fn is(&self, stored: &Row) -> bool {
        let (Some(live), Some(text)) = (reply(&self.row), reply(&stored.row)) else {
            return false;
        };
        let omitted = usize::try_from(stored.truncated.unwrap_or(0)).unwrap_or(usize::MAX);
        !live.is_empty()
            && (text.starts_with(live)
                || live.starts_with(text) && live.len() - text.len() <= omitted)
    }

    /// Whether the row it was stored under still seems to be this reply. Two
    /// replies can start the same and differ later.
    fn is_stored(&self, stored: &[&Row]) -> bool {
        self.stored
            .and_then(|key| stored.binary_search_by_key(&key, |row| row.key).ok())
            .is_some_and(|at| self.is(stored[at]))
    }

    /// Whether it called a tool. Only a complete reply does, so no later one is
    /// this one sent anew. The tools directly below a stored reply are what that
    /// one called.
    fn called(&self, stored: &[&Row]) -> bool {
        let since = stored.partition_point(|row| Some(row.key) < self.after);
        let mut other = false;
        stored[since..].iter().any(|row| {
            let Some(tool) = row.row.as_tool() else {
                other = reply(&row.row).is_some();
                return false;
            };
            // A compaction and what a cell calls come at any time.
            let calls = tool.kind != ActivityKind::Compact && tool.cell_id.is_none();
            calls && !other && Some(row.key) > self.after
        })
    }
}

/// The identities of one transcript's rows.
#[derive(Debug, Default)]
pub(super) struct Identities {
    /// The replies not known to be stored, in order. The host streams one at a
    /// time, so only the last can still stream.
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

    /// The replies to list that the view does not have, in order.
    pub(super) fn held(&self) -> impl Iterator<Item = &Live> {
        self.live.iter().filter(|live| live.missing)
    }

    /// The reply under `key` when the view does not have it from its start.
    pub(super) fn shown(&self, key: RowKey) -> Option<&TranscriptRow> {
        self.live
            .iter()
            .find(|live| live.key == key && (live.missing || !live.whole))
            .map(|live| &live.row)
    }

    /// Answers whether the reply shows the new text.
    pub(super) fn grow(&mut self, key: RowKey, text: &str) -> bool {
        self.live
            .iter_mut()
            .find(|live| live.key == key)
            .is_some_and(|live| live.grow(text))
    }

    /// Takes every row the view holds, in order, and the turn that runs.
    /// Answers with the new key and the text of each reply that is stored now.
    pub(super) fn update(&mut self, rows: &[&Row], turn: Option<&str>) -> BTreeMap<RowKey, String> {
        let (stored, live) = rows.split_at(rows.partition_point(|row| !row.live()));
        let streams = live.iter().find(|row| reply(&row.row).is_some());
        let live = streams.and_then(|row| Some((row.key, &row.row, reply(&row.row)?)));
        // An older page adds rows before the first one held. A reply is stored
        // ahead of its tool rows, so it is not always the last row.
        let first = self.stored.first();
        let fresh = stored.iter().filter(|row| {
            reply(&row.row).is_some()
                && first.is_none_or(|first| row.key > *first)
                && self.stored.binary_search(&row.key).is_err()
        });
        let mut fresh: Vec<&Row> = fresh.copied().collect();
        let mut settled = BTreeMap::new();
        // A reply is stored after the row it follows and, when the next one is
        // known, before the row that one follows.
        let next: Vec<_> = self.live.iter().skip(1).map(|live| live.after).collect();
        let mut next = next.into_iter();
        let mut start = None;
        self.live.retain_mut(|held| {
            let end = next.next();
            if let Some((.., text)) = live.filter(|(key, ..)| *key == held.key) {
                held.missing = false;
                held.whole = false;
                held.grow(text);
                return true;
            }
            if held.origin.is_some() {
                held.missing = true;
                let row = stored
                    .iter()
                    .find(|row| held.made(row) && reply(&row.row).is_some());
                if let Some(row) = row {
                    self.inherited.insert(row.key, held.id);
                    if let Some(text) = body_mut(&mut held.row) {
                        settled.insert(row.key, std::mem::take(text));
                    }
                }
                // The same reply under another key was asked for again.
                return row.is_none()
                    && streams.is_none_or(|next| !next.caught_up && !held.made(next))
                    && turn.is_some()
                    && held.turn.as_deref() == turn;
            }
            if held.is_stored(stored) {
                return false;
            }
            held.missing = true;
            let before = |row: &Row| end.is_none_or(|end| Some(row.key) <= end);
            // Its own tool can have come first. Then its text still tells it,
            // unless it is in the place of the reply before.
            let own = |row: &&Row| Some(row.key) > start && before(row) && held.is(row);
            let at = fresh.iter().position(own);
            start = end.flatten();
            let Some(at) = at else {
                // A new reply in its place that is not this one may be this one
                // with its text changed, so holding this one could show it
                // twice.
                let place = |row: &&Row| Some(row.key) > held.after && before(row);
                return !fresh.iter().any(place)
                    && (live.is_none() || held.called(stored))
                    && turn.is_some()
                    && held.turn.as_deref() == turn;
            };
            let key = fresh.remove(at).key;
            self.inherited.insert(key, held.id);
            if let Some(text) = body_mut(&mut held.row) {
                settled.insert(key, std::mem::take(text));
            }
            false
        });
        let newest = stored.last().map(|row| row.key);
        if let Some((key, row, _)) = live
            && self.live.iter().all(|live| live.key != key)
        {
            // A tool that is new together with a reply is what that one called,
            // unless the reply before it waits for its first.
            let known = self.stored.last().copied();
            let new = stored.partition_point(|row| Some(row.key) <= known);
            let before = self.live.last();
            let own = first.is_some() && before.is_none_or(|held| held.called(&stored[..new]));
            self.live.push(Live {
                key,
                origin: streams.and_then(|row| row.origin.clone()),
                id: self.unused(key),
                row: row.clone(),
                after: if own { known } else { newest },
                whole: true,
                turn: None,
                missing: false,
                stored: None,
            });
        }
        for at in 0..self.live.len() {
            let (earlier, later) = self.live.split_at_mut(at + 1);
            if let Some(live) = earlier.last_mut().filter(|live| live.origin.is_some()) {
                live.after = live.place(stored, later);
            }
        }
        if let Some(live) = self.live.iter_mut().find(|live| !live.missing) {
            live.turn = turn.map(str::to_owned);
        }
        let guessed = |live: &&mut Live| !live.missing && live.origin.is_none();
        if let Some(live) = self.live.iter_mut().find(guessed) {
            // On the first page every stored row is new, so none tells.
            if first.is_some() && !live.is_stored(stored) {
                // It is the newest reply, so of two it is the later one.
                live.stored = fresh.iter().rfind(|row| live.is(row)).map(|row| row.key);
            }
            if !live.called(stored) {
                live.after = newest;
            }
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
