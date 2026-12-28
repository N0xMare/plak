//! One attachment's transcript and state, built from its frames alone: no
//! socket, no timer. Every client folds frames through [`View::apply`] and
//! acts on the [`Effect`] it returns.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::observation::{QueueDrainState, QueueItem, TurnPhase};
use plakd_wire_types::v14::{
    self, HistoryCursor, HostFrame, HostFrameV14, ObservationV14, OpV14, TranscriptStream,
};
use plakd_wire_types::views::transcript::{
    Lane, RowKey, TranscriptPatch, TranscriptRow, TranscriptScope,
};
use plakd_wire_types::wire::{self, NodeAddress};

use crate::Result;
use crate::wire::{Answer, unexpected};

/// The first key of the host's live rows, which are never committed.
const LIVE_START: RowKey = RowKey::new(1 << 63, Lane::Runtime, 0);

/// What an event frame observed, by attachment.
pub(crate) enum Seen<'a> {
    /// A common session observation.
    Session(&'a SessionObservation),
    /// Live text for a row.
    Stream(&'a TranscriptStream),
    /// The attachment's recorded usage.
    Usage(&'a v14::SessionUsageView),
    /// Another protocol 14 observation.
    Other,
}

/// The attachment and observation of an event frame.
pub(crate) fn seen(frame: &HostFrame) -> Option<(u64, Seen<'_>)> {
    let HostFrame::Draft(draft) = frame else {
        return None;
    };
    let HostFrameV14::Event {
        attachment,
        observation,
        ..
    } = &**draft
    else {
        return None;
    };
    Some((
        *attachment,
        match &**observation {
            v14::Observation::Shared(shared) => Seen::Session(&shared.as_inner().0),
            v14::Observation::Draft(ObservationV14::TranscriptStream(stream)) => {
                Seen::Stream(stream)
            }
            v14::Observation::Draft(ObservationV14::SessionUsage(usage)) => Seen::Usage(usage),
            v14::Observation::Draft(_) => Seen::Other,
        },
    ))
}

/// What a frame did to a [`View`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Effect {
    /// Nothing: the frame is another attachment's or transcript's, or the
    /// view already holds what it says.
    Ignored,
    /// The view took it, and this changed.
    Applied(Change),
    /// The view missed something. Send [`View::resync`] on the same
    /// connection and tell [`View::resync_answered`] how it was answered.
    /// Until then, and until a snapshot arrives, no other resync is due.
    Resync,
}

/// What an applied frame changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// No row: the session's state, or a part of a page not yet whole.
    State,
    /// Only the text of this row, which grew.
    Text(RowKey),
    /// The rows at these keys, both lists in transcript order. A key in both
    /// was rewritten, with the same content or not; one only in `before` is
    /// gone; one only in `written` is new.
    Rows {
        /// The rows as they were, moved out of the view.
        before: Vec<Row>,
        /// The keys the frame wrote; [`View::row`] has their rows.
        written: Vec<RowKey>,
    },
}

/// One transcript row in a view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub key: RowKey,
    pub row: TranscriptRow,
    /// Body bytes this row omits, at its end; [`whole`] reads them.
    pub truncated: Option<u64>,
}

impl Row {
    /// Whether the row is still being written: its key and text are the
    /// host's provisional ones, and a committed row replaces it.
    pub fn live(&self) -> bool {
        self.key >= LIVE_START
    }

    /// The row with `text` as its body.
    fn with_body(mut self, text: String) -> Self {
        match &mut self.row {
            TranscriptRow::User { text: body, .. }
            | TranscriptRow::Steer { text: body, .. }
            | TranscriptRow::Assistant { text: body } => *body = text,
            TranscriptRow::Thinking(thinking) => thinking.text = text,
            TranscriptRow::Notice(notice) => notice.text = text,
            TranscriptRow::Tool(tool) => tool.detail = Some(text),
            TranscriptRow::Process(process) => process.subject = Some(text),
            TranscriptRow::Retry(retry) => retry.cause = text,
            TranscriptRow::Milestone(milestone) => milestone.text = Some(text),
            _ => {}
        }
        self.truncated = None;
        self
    }

    /// The text live deltas extend; other rows take none.
    fn stream(&mut self) -> Option<&mut String> {
        match &mut self.row {
            TranscriptRow::Assistant { text } => Some(text),
            TranscriptRow::Thinking(thinking) => Some(&mut thinking.text),
            _ => None,
        }
    }
}

/// `row` of `attachment` with its whole body: a row the host cut is read
/// slice by slice through `request`, which sends a request and waits for its
/// answer. The host refuses to read a live row.
pub async fn whole<F: Future<Output = Result<Answer>>>(
    attachment: u64,
    row: &Row,
    request: impl Fn(v14::Op) -> F,
) -> Result<Row> {
    if row.truncated.is_none() {
        return Ok(row.clone());
    }
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let read = v14::Op::Draft(OpV14::ReadTranscriptRow {
            attachment,
            row: row.key,
            offset,
        });
        match request(read).await? {
            Answer::V14(v14::AnswerV14::TranscriptRow {
                text: slice,
                end,
                last,
                ..
            }) => {
                text.push_str(&slice);
                if last || end <= offset {
                    return Ok(row.clone().with_body(text));
                }
                offset = end;
            }
            other => return Err(unexpected("read_transcript_row", &other)),
        }
    }
}

/// The parts of one page, assembled in order.
#[derive(Debug, Default)]
struct Parts {
    next: u32,
    rows: Vec<Row>,
}

impl Parts {
    /// Takes the next part; false when `part` is not the next one.
    fn take(&mut self, part: u32, items: &[v14::PageItem], live: &[v14::LiveRowLength]) -> bool {
        if part != self.next {
            return false;
        }
        self.next += 1;
        self.rows.extend(items.iter().map(|item| {
            let mut row = Row {
                key: item.key,
                row: item.row.0.clone(),
                truncated: item.truncated_bytes,
            };
            // The host counts a live row's length itself: what the page
            // leaves out of it is omitted, not a gap in its stream.
            if let Some(live) = live.iter().find(|live| live.row == item.key)
                && let Some(text) = row.stream()
            {
                let omitted = live.len.saturating_sub(text.len() as u64);
                row.truncated = (omitted > 0).then_some(omitted);
            }
            row
        }));
        true
    }
}

/// An older page on its way. The next history page is always this one: a
/// view asks for no other until it came or was refused.
#[derive(Debug, Default)]
struct Older {
    /// A snapshot moved the view away from it.
    stale: bool,
    parts: Parts,
}

/// How far the resync a view asked for has come. It is over once the host
/// answered it and a snapshot arrived, in either order: a client can read
/// the answer before or after the frames sent around it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Resync {
    #[default]
    Idle,
    Asked,
    Answered,
    Snapshot,
}

/// One attachment's transcript and state, as its frames left them.
#[derive(Debug)]
pub struct View {
    pub attachment: u64,
    /// The node attached.
    pub node: NodeAddress,
    scope: TranscriptScope,
    pub(crate) rows: BTreeMap<RowKey, Row>,
    parts: Option<Parts>,
    /// Rows the host keeps before the first row held.
    older_rows: u64,
    /// Where those rows are read from; `None` when there are none.
    older_cursor: Option<HistoryCursor>,
    /// The older page asked for and still to come.
    history: Option<Older>,
    /// Whether a first page has been assembled.
    pub paged: bool,
    /// The host's transcript revision held, once paged.
    revision: u64,
    resync: Resync,
    /// The latest `set_busy`.
    pub busy: Option<bool>,
    pub(crate) turn: Option<String>,
    /// The latest queue snapshot.
    pub queue: Option<(Vec<QueueItem>, QueueDrainState)>,
    /// The recorded usage of the attached agent and those below it.
    pub session_usage: Option<v14::SessionUsageView>,
    /// While the turn's model request waits for a slot in its account's
    /// request budget: the budget's label, empty when the host names none.
    pub queued: Option<String>,
}

impl View {
    /// An empty view of `node`, attached as `attachment`.
    pub fn new(attachment: u64, node: NodeAddress) -> Self {
        // The root agent carries its tree's id.
        let scope = if node.agent_id == node.tree_id {
            TranscriptScope::Root
        } else {
            TranscriptScope::Agent(node.agent_id.clone())
        };
        Self {
            attachment,
            node,
            scope,
            rows: BTreeMap::new(),
            parts: None,
            older_rows: 0,
            older_cursor: None,
            history: None,
            paged: false,
            revision: 0,
            resync: Resync::Idle,
            busy: None,
            turn: None,
            queue: None,
            session_usage: None,
            queued: None,
        }
    }

    /// Applies one frame and says what it did. A gap in event numbers alone
    /// means nothing: the host drops events it repairs or replaces itself.
    pub fn apply(&mut self, frame: &HostFrame) -> Effect {
        let effect = match frame {
            HostFrame::Draft(draft) => match &**draft {
                HostFrameV14::Snapshot(page)
                    if page.attachment == self.attachment && page.scope == self.scope =>
                {
                    self.snapshot(page)
                }
                HostFrameV14::HistoryPage { .. } => self.older_page(draft),
                _ => match seen(frame) {
                    Some((attachment, observed)) if attachment == self.attachment => {
                        self.observe(&observed)
                    }
                    _ => Effect::Ignored,
                },
            },
            HostFrame::Shared(_) => Effect::Ignored,
        };
        if matches!(effect, Effect::Resync) {
            if self.resync != Resync::Idle {
                return Effect::Ignored;
            }
            self.resync = Resync::Asked;
        }
        effect
    }

    /// The request [`Effect::Resync`] asks for.
    pub fn resync(&self) -> Result<v14::Op> {
        // `root` is the attached node's own transcript, a child's too: the
        // host refuses an agent's name that was not opened beside it.
        crate::wire::op(wire::Op::Intent {
            attachment: self.attachment,
            intent: SessionIntent::ResyncTranscript {
                scope: TranscriptScope::Root,
            },
            client_id: None,
            blobs: Vec::new(),
        })
    }

    /// Notes whether the host accepted the resync. After a refusal the next
    /// gap asks again.
    pub fn resync_answered(&mut self, accepted: bool) {
        self.resync = match self.resync {
            Resync::Asked if accepted => Resync::Answered,
            _ => Resync::Idle,
        };
    }

    /// Asks for the page before the first row held: the request to send, or
    /// `None` when there is no such page or one is still to come. The page
    /// arrives through [`View::apply`], before or after the request's answer.
    pub fn older(&mut self) -> Option<v14::Op> {
        let cursor = self.older_cursor.clone()?;
        if self.history.is_some() {
            return None;
        }
        self.history = Some(Older::default());
        Some(v14::Op::Draft(OpV14::OlderHistory {
            attachment: self.attachment,
            cursor,
        }))
    }

    /// Notes that the host refused the older page, so it can be asked again.
    pub fn older_refused(&mut self) {
        self.history = None;
    }

    /// Whether the older page asked for is still to come.
    pub fn loading_older(&self) -> bool {
        self.history.is_some()
    }

    fn snapshot(&mut self, page: &v14::Baseline) -> Effect {
        if page.part == 0 {
            self.parts = Some(Parts::default());
        }
        let Some(mut parts) = self.parts.take() else {
            return Effect::Ignored;
        };
        if !parts.take(page.part, &page.items, &page.live_rows) {
            return Effect::Resync;
        }
        if !page.last {
            self.parts = Some(parts);
            return Effect::Applied(Change::State);
        }
        let first = parts.rows.first().map_or(LIVE_START, |row| row.key);
        let replaced = self.rows.split_off(&first.min(LIVE_START));
        let overlap = replaced.values().next().is_some_and(|row| !row.live());
        let mut before: Vec<Row> = self.join(page, overlap).into_values().collect();
        before.extend(replaced.into_values());
        let written = parts.rows.iter().map(|row| row.key).collect();
        self.rows
            .extend(parts.rows.into_iter().map(|row| (row.key, row)));
        self.paged = true;
        self.revision = page.revision.revision;
        self.resync = match self.resync {
            Resync::Asked | Resync::Snapshot => Resync::Snapshot,
            Resync::Answered | Resync::Idle => Resync::Idle,
        };
        Effect::Applied(Change::Rows { before, written })
    }

    /// Keeps the rows held before `page` when no row is missing between
    /// them, else returns them dropped: they can be read again, a hole would
    /// not show. They join when the rows held reached into the page
    /// (`overlap`), or when the host counts as many rows before it as the
    /// view does.
    fn join(&mut self, page: &v14::Baseline, overlap: bool) -> BTreeMap<RowKey, Row> {
        let held = self.rows.len() as u64;
        // The host may have pruned its oldest rows since they were read.
        let older = page.older_rows.saturating_sub(held);
        let joined = if overlap {
            older == 0 || self.older_cursor.is_some()
        } else {
            held + self.older_rows == page.older_rows
        };
        if held > 0 && page.has_older && joined {
            self.older_rows = older;
            if older == 0 {
                self.older_cursor = None;
            }
            return BTreeMap::new();
        }
        self.older_rows = page.older_rows;
        if self.older_cursor != page.older_cursor {
            self.older_cursor.clone_from(&page.older_cursor);
            if let Some(history) = &mut self.history {
                history.stale = true;
            }
        }
        std::mem::take(&mut self.rows)
    }

    fn older_page(&mut self, frame: &HostFrameV14) -> Effect {
        let HostFrameV14::HistoryPage {
            attachment,
            part,
            last,
            items,
            older_rows,
            older_cursor,
            ..
        } = frame
        else {
            return Effect::Ignored;
        };
        let taken = *attachment == self.attachment
            && (self.history.as_mut()).is_some_and(|history| history.parts.take(*part, items, &[]));
        if !taken {
            return Effect::Ignored;
        }
        let history = self.history.take_if(|_| *last);
        let Some(history) = history.filter(|history| !history.stale) else {
            return Effect::Applied(Change::State);
        };
        let mut written = Vec::new();
        for row in history.parts.rows {
            if let Entry::Vacant(free) = self.rows.entry(row.key) {
                written.push(row.key);
                free.insert(row);
            }
        }
        self.older_rows = *older_rows;
        self.older_cursor.clone_from(older_cursor);
        Effect::Applied(Change::Rows {
            before: Vec::new(),
            written,
        })
    }

    fn observe(&mut self, observed: &Seen<'_>) -> Effect {
        match observed {
            Seen::Session(SessionObservation::TranscriptPatch(patch)) => return self.patch(patch),
            Seen::Stream(stream) => {
                // Any text ends the wait, text already held too.
                let waited = self.queued.take().is_some();
                return match self.append(stream) {
                    Effect::Ignored if waited => Effect::Applied(Change::State),
                    effect => effect,
                };
            }
            Seen::Usage(usage) => self.session_usage = Some((*usage).clone()),
            Seen::Session(SessionObservation::SetBusy(busy)) => {
                self.busy = Some(*busy);
                if !busy {
                    self.queued = None;
                }
            }
            Seen::Session(SessionObservation::ModelRequestQueued { slots }) => {
                self.queued = Some(slots.clone());
            }
            Seen::Session(SessionObservation::ModelRequestStarted) => self.queued = None,
            Seen::Session(SessionObservation::TurnLifecycle(lifecycle)) => {
                if lifecycle.phase == TurnPhase::Admitted {
                    self.turn = Some(lifecycle.turn_id.clone());
                } else if self.turn.as_ref() == Some(&lifecycle.turn_id) {
                    self.turn = None;
                    self.queued = None;
                }
            }
            Seen::Session(SessionObservation::QueueSnapshot { items, drain }) => {
                self.queue = Some((items.clone(), *drain));
            }
            Seen::Session(_) | Seen::Other => return Effect::Ignored,
        }
        Effect::Applied(Change::State)
    }

    fn patch(&mut self, patch: &TranscriptPatch) -> Effect {
        if patch.scope != self.scope {
            return Effect::Ignored;
        }
        // The host can send a patch behind a snapshot that covers it.
        if self.paged && patch.to_revision <= self.revision {
            return Effect::Ignored;
        }
        if !self.paged || patch.from_revision != self.revision {
            return Effect::Resync;
        }
        let mut before: Vec<Row> = (patch.deletes.iter())
            .filter_map(|key| self.rows.remove(key))
            .collect();
        let mut written = Vec::new();
        for item in &patch.upserts {
            let row = Row {
                key: item.key,
                row: item.row.clone(),
                truncated: None,
            };
            before.extend(self.rows.insert(item.key, row));
            written.push(item.key);
        }
        before.sort_unstable_by_key(|row| row.key);
        self.revision = patch.to_revision;
        Effect::Applied(Change::Rows { before, written })
    }

    /// Live text: only the bytes past those already held are added.
    fn append(&mut self, delta: &TranscriptStream) -> Effect {
        let Some(row) = self.rows.get_mut(&delta.row) else {
            return Effect::Resync;
        };
        let omitted = row.truncated;
        let Some(text) = row.stream() else {
            return Effect::Resync;
        };
        let held = text.len() as u64 + omitted.unwrap_or(0);
        if delta.end <= held {
            return Effect::Ignored;
        }
        let new = held
            .checked_sub(delta.offset)
            .and_then(|skip| delta.text.get(usize::try_from(skip).ok()?..));
        let Some(new) = new.filter(|new| held + new.len() as u64 == delta.end) else {
            return Effect::Resync;
        };
        match omitted {
            // Text after omitted bytes is omitted too: the row stays a prefix.
            Some(omitted) => row.truncated = Some(omitted + new.len() as u64),
            None => text.push_str(new),
        }
        Effect::Applied(Change::Text(delta.row))
    }

    /// Every row, in transcript order.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.values()
    }

    /// The row at `key`.
    pub fn row(&self, key: RowKey) -> Option<&Row> {
        self.rows.get(&key)
    }

    /// The id of the turn the host last reported admitted and not yet ended.
    pub fn running_turn(&self) -> Option<&str> {
        self.turn.as_deref()
    }

    /// Whether the queue holds prompts the session starts on its own: a
    /// drain held after an interrupt, failure or recovery waits instead,
    /// and so does a prompt the host refused.
    pub fn draining(&self) -> bool {
        self.queue.as_ref().is_some_and(|(items, drain)| {
            *drain == QueueDrainState::LiveAutoDrain && items.iter().any(|item| !item.rejected)
        })
    }

    /// Whether the session is idle with nothing it will start on its own.
    pub fn idle(&self) -> bool {
        self.busy == Some(false) && !self.draining()
    }

    /// The key of the latest prompt or automatic wake.
    pub fn last_prompt(&self) -> Option<RowKey> {
        self.rows
            .values()
            .rev()
            .find(|row| {
                matches!(
                    row.row,
                    TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
                )
            })
            .map(|row| row.key)
    }

    /// The rows of the turn whose prompt row is `start`, up to the next
    /// prompt or host wake; no rows when `start` is `None`.
    pub fn turn(&self, start: Option<RowKey>) -> Vec<&Row> {
        let Some(start) = start else {
            return Vec::new();
        };
        let mut rows = self.rows.range(start..).map(|(_, row)| row);
        let mut turn: Vec<&Row> = rows.next().into_iter().collect();
        turn.extend(rows.take_while(|row| {
            !matches!(
                row.row,
                TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
            )
        }));
        turn
    }
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::observation::{ObservationClass, TurnLifecycle};
    use plakd_wire_types::views::transcript::TranscriptItem;
    use plakd_wire_types::wire::FramedTranscriptRow;

    use super::*;

    fn key(anchor: u64) -> RowKey {
        RowKey::new(anchor, Lane::Runtime, 0)
    }

    fn page(attachment: u64, part: u32, last: bool, rows: &[(u64, &str)]) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Snapshot(v14::Baseline {
            attachment,
            scope: TranscriptScope::Root,
            revision: v14::RetainedRevision {
                host_generation: 1,
                revision: 1,
                token: "token".into(),
            },
            part,
            last,
            items: rows
                .iter()
                .map(|(anchor, text)| v14::PageItem {
                    key: key(*anchor),
                    row: FramedTranscriptRow(TranscriptRow::Assistant {
                        text: (*text).into(),
                    }),
                    truncated_bytes: None,
                })
                .collect(),
            has_older: false,
            older_rows: 0,
            older_bytes: 0,
            older_cursor: None,
            live_rows: Vec::new(),
        })))
    }

    fn stream(anchor: u64, offset: u64, text: &str) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Event {
            attachment: 1,
            seq: 1,
            class: ObservationClass::State,
            observation: Box::new(v14::Observation::Draft(ObservationV14::TranscriptStream(
                TranscriptStream {
                    row: key(anchor),
                    offset,
                    end: offset + text.len() as u64,
                    text: text.into(),
                },
            ))),
            client_id: None,
            blobs: Vec::new(),
        }))
    }

    fn texts(view: &View) -> Vec<String> {
        view.rows()
            .map(|row| match &row.row {
                TranscriptRow::Assistant { text } => text.clone(),
                other => panic!("unexpected row {other:?}"),
            })
            .collect()
    }

    #[test]
    fn a_baseline_replaces_the_rows_only_with_its_last_part() {
        let mut view = View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "t".into(),
            },
        );
        view.apply(&page(1, 0, false, &[(1, "one")]));
        assert!(!view.paged && texts(&view).is_empty());
        // Another attachment's page is not this view's.
        view.apply(&page(2, 1, true, &[(9, "other")]));
        assert!(!view.paged);
        view.apply(&page(1, 1, true, &[(2, "two")]));
        assert!(view.paged);
        assert_eq!(texts(&view), ["one", "two"]);
        // A later single-part baseline replaces every row.
        view.apply(&page(1, 0, true, &[(3, "three")]));
        assert_eq!(texts(&view), ["three"]);
    }

    #[test]
    fn live_text_appends_only_the_unseen_suffix() {
        let mut view = View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "t".into(),
            },
        );
        view.apply(&page(1, 0, true, &[(1, "hel")]));
        view.apply(&stream(1, 0, "hello"));
        assert_eq!(texts(&view), ["hello"]);
        // A repeat, and a delta past a gap, add nothing.
        view.apply(&stream(1, 3, "lo"));
        view.apply(&stream(1, 7, "x"));
        assert_eq!(texts(&view), ["hello"]);
        view.apply(&stream(1, 5, " world"));
        assert_eq!(texts(&view), ["hello world"]);
    }

    fn root() -> View {
        View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "t".into(),
            },
        )
    }

    /// The newest page at `revision`, with `older` rows before it on the host.
    fn newest(revision: u64, older: u64, rows: &[(u64, &str)]) -> v14::Baseline {
        let HostFrame::Draft(frame) = page(1, 0, true, rows) else {
            unreachable!()
        };
        let HostFrameV14::Snapshot(mut page) = *frame else {
            unreachable!()
        };
        page.revision.revision = revision;
        page.has_older = older > 0;
        page.older_rows = older;
        page.older_cursor = (older > 0).then(|| HistoryCursor(format!("before {}", rows[0].0)));
        page
    }

    fn sent(page: v14::Baseline) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Snapshot(page)))
    }

    /// An older page, with `older` rows before it.
    fn history(part: u32, last: bool, older: u64, rows: &[(u64, &str)]) -> HostFrame {
        let page = newest(1, older, rows);
        HostFrame::Draft(Box::new(HostFrameV14::HistoryPage {
            attachment: 1,
            id: 9,
            part,
            last,
            items: page.items,
            has_older: page.has_older,
            older_rows: older,
            older_bytes: 0,
            older_cursor: page.older_cursor.map(|_| HistoryCursor("older".into())),
        }))
    }

    fn patch(scope: TranscriptScope, revisions: (u64, u64), rows: &[(u64, &str)]) -> HostFrame {
        let patch = TranscriptPatch {
            scope,
            from_revision: revisions.0,
            to_revision: revisions.1,
            upserts: rows
                .iter()
                .map(|(anchor, text)| TranscriptItem {
                    key: key(*anchor),
                    row: TranscriptRow::Assistant {
                        text: (*text).into(),
                    },
                })
                .collect(),
            deletes: vec![key(1)],
        };
        event(1, patch.into())
    }

    fn event(seq: u64, observation: v14::Observation) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Event {
            attachment: 1,
            seq,
            class: ObservationClass::State,
            observation: Box::new(observation),
            client_id: None,
            blobs: Vec::new(),
        }))
    }

    type Changes = (Vec<(u64, String)>, Vec<u64>);

    /// The rows an effect says were there, and the keys it says it wrote.
    fn changes(effect: Effect) -> Changes {
        let Effect::Applied(Change::Rows { before, written }) = effect else {
            panic!("unexpected {effect:?}");
        };
        let text = |row: &Row| row.row.text().unwrap().to_owned();
        (
            before
                .iter()
                .map(|row| (row.key.anchor, text(row)))
                .collect(),
            written.iter().map(|key| key.anchor).collect(),
        )
    }

    fn changed(before: &[(u64, &str)], written: &[u64]) -> Changes {
        let before = before.iter().map(|(key, text)| (*key, (*text).into()));
        (before.collect(), written.to_vec())
    }

    /// Asks for an older page; the cursor its request names.
    fn ask(view: &mut View) -> Option<String> {
        match view.older()? {
            v14::Op::Draft(OpV14::OlderHistory { cursor, .. }) => Some(cursor.0),
            other => panic!("unexpected request {other:?}"),
        }
    }

    #[test]
    fn a_snapshot_replaces_from_its_first_row_and_keeps_older_pages() {
        let mut view = root();
        view.apply(&sent(newest(5, 4, &[(5, "five"), (6, "six"), (7, "gone")])));
        // A page nobody asked for is not this view's.
        let stray = history(0, true, 0, &[(1, "stray")]);
        assert_eq!(view.apply(&stray), Effect::Ignored);
        assert_eq!(ask(&mut view).as_deref(), Some("before 5"));
        view.apply(&history(0, false, 2, &[(3, "three")]));
        assert_eq!(texts(&view), ["five", "six", "gone"]);
        assert_eq!(
            changes(view.apply(&history(1, true, 2, &[(4, "four")]))),
            changed(&[], &[3, 4])
        );
        assert!(!view.loading_older());
        assert_eq!(texts(&view), ["three", "four", "five", "six", "gone"]);

        // The next snapshot starts later: what precedes it stays, also the
        // rows an earlier snapshot brought, and older pages go on from there.
        let next = newest(6, 5, &[(6, "six, edited"), (8, "eight")]);
        assert_eq!(
            changes(view.apply(&sent(next))),
            changed(&[(6, "six"), (7, "gone")], &[6, 8])
        );
        assert_eq!(
            texts(&view),
            ["three", "four", "five", "six, edited", "eight"]
        );
        for _ in 0..2 {
            assert_eq!(ask(&mut view).as_deref(), Some("older"));
            view.older_refused();
        }
        // One that starts right after the last row held joins it as well.
        view.apply(&sent(newest(7, 7, &[(9, "nine")])));
        assert_eq!(texts(&view).len(), 6);
        // The host pruned its two oldest rows and one this view still holds.
        view.apply(&sent(newest(8, 4, &[(9, "nine")])));
        assert_eq!(texts(&view).len(), 6);
        assert_eq!(ask(&mut view), None);
    }

    #[test]
    fn a_snapshot_past_missing_rows_drops_the_rows_it_does_not_join() {
        let mut view = root();
        view.apply(&sent(newest(5, 4, &[(5, "five"), (6, "six")])));
        ask(&mut view).unwrap();
        // Rows 7 to 19 never arrived: a hole would look like a transcript.
        assert_eq!(
            changes(view.apply(&sent(newest(6, 19, &[(20, "twenty")])))),
            changed(&[(5, "five"), (6, "six")], &[20])
        );
        assert_eq!(texts(&view), ["twenty"]);
        // The page asked for before does not join either. It is let pass
        // before another is asked for, so neither is taken for the other.
        assert_eq!(ask(&mut view), None);
        view.apply(&history(0, true, 0, &[(4, "four")]));
        assert_eq!(texts(&view), ["twenty"]);
        assert_eq!(ask(&mut view).as_deref(), Some("before 20"));
        view.apply(&history(0, true, 18, &[(19, "nineteen")]));
        assert_eq!(texts(&view), ["nineteen", "twenty"]);
    }

    #[test]
    fn a_snapshot_that_leaves_the_page_start_in_place_keeps_an_older_request() {
        let mut view = root();
        view.apply(&sent(newest(5, 1, &[(5, "five")])));
        ask(&mut view).unwrap();
        view.apply(&sent(newest(6, 1, &[(5, "five"), (6, "six")])));
        view.apply(&history(0, true, 0, &[(4, "four")]));
        assert_eq!(texts(&view), ["four", "five", "six"]);
    }

    #[test]
    fn a_snapshot_in_parts_applies_whole_and_a_lost_part_resyncs() {
        let part = |part, last, rows| {
            let mut page = newest(7, 0, rows);
            (page.part, page.last) = (part, last);
            sent(page)
        };
        let mut view = root();
        view.apply(&sent(newest(5, 0, &[(1, "old")])));
        for frame in [part(0, false, &[(1, "one")]), part(1, false, &[(2, "two")])] {
            assert_eq!(view.apply(&frame), Effect::Applied(Change::State));
            assert_eq!(
                (texts(&view).as_slice(), view.revision),
                (&["old".into()][..], 5)
            );
        }
        view.apply(&part(2, true, &[(3, "three")]));
        assert_eq!(texts(&view), ["one", "two", "three"]);
        assert_eq!(view.revision, 7);

        view.apply(&part(0, false, &[(1, "new")]));
        assert_eq!(view.apply(&part(2, false, &[(3, "new")])), Effect::Resync);
        // The rest of the broken page is passed over.
        assert_eq!(view.apply(&part(3, true, &[(4, "new")])), Effect::Ignored);
        assert_eq!(texts(&view), ["one", "two", "three"]);
    }

    #[test]
    fn a_patch_follows_the_held_revision_or_resyncs() {
        let agent = || TranscriptScope::Agent("c1".into());
        let mut child = View::new(
            1,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "c1".into(),
            },
        );
        let rows: &[(u64, &str)] = &[(2, "two")];
        // Another transcript's patch, even before a snapshot, says nothing.
        assert_eq!(
            child.apply(&patch(TranscriptScope::Root, (0, 1), rows)),
            Effect::Ignored
        );
        assert_eq!(child.apply(&patch(agent(), (0, 1), rows)), Effect::Resync);
        assert!(!child.paged && texts(&child).is_empty());
        let mut first = newest(5, 0, &[(1, "one"), (2, "tw")]);
        first.scope = agent();
        child.apply(&sent(first.clone()));
        child.resync_answered(true);
        // Another transcript's snapshot is not this view's.
        assert_eq!(child.apply(&sent(newest(9, 0, rows))), Effect::Ignored);
        assert_eq!(texts(&child), ["one", "tw"]);

        // At or before the held revision: ignored, not asked for again.
        for old in [(3, 4), (4, 5), (3, 5)] {
            assert_eq!(child.apply(&patch(agent(), old, rows)), Effect::Ignored);
        }
        assert_eq!(texts(&child), ["one", "tw"]);
        assert_eq!(
            changes(child.apply(&patch(agent(), (5, 8), rows))),
            changed(&[(1, "one"), (2, "tw")], &[2])
        );
        assert_eq!(texts(&child), ["two"]);
        // From a revision not held, ahead or behind.
        for wrong in [(9, 10), (7, 9)] {
            assert_eq!(child.apply(&patch(agent(), wrong, rows)), Effect::Resync);
            assert_eq!(
                (texts(&child).as_slice(), child.revision),
                (&["two".into()][..], 8)
            );
            child.resync_answered(false);
        }
        child.apply(&patch(agent(), (8, 9), rows));
        assert_eq!(child.revision, 9);
    }

    #[test]
    fn live_text_is_ignored_added_or_resynced_by_its_bytes() {
        let live = (1 << 63) + 1;
        let mut view = root();
        // Four bytes held, two characters.
        view.apply(&sent(newest(1, 0, &[(1, "one"), (live, "éé")])));
        for held in [stream(live, 0, "éé"), stream(live, 2, "é")] {
            assert_eq!(view.apply(&held), Effect::Ignored);
        }
        for new in [stream(live, 2, "éa"), stream(live, 5, "b")] {
            assert_eq!(view.apply(&new), Effect::Applied(Change::Text(key(live))));
        }
        assert_eq!(texts(&view), ["one", "ééab"]);
        // A gap, an unknown row, and text that splits a character.
        for lost in [
            stream(live, 7, "c"),
            stream(live + 1, 0, "c"),
            stream(live, 5, "éc"),
        ] {
            assert_eq!(view.apply(&lost), Effect::Resync);
            assert_eq!(texts(&view), ["one", "ééab"]);
            view.resync_answered(false);
        }
        assert!(view.rows().last().unwrap().live() && !view.rows().next().unwrap().live());
    }

    #[test]
    fn a_live_row_the_page_cut_keeps_its_length_and_stays_a_prefix() {
        let mut view = root();
        let mut page = newest(1, 0, &[(1 << 63, "abc")]);
        page.live_rows = vec![v14::LiveRowLength {
            row: key(1 << 63),
            len: 10,
        }];
        view.apply(&sent(page));
        assert_eq!(view.apply(&stream(1 << 63, 3, "d")), Effect::Ignored);
        view.apply(&stream(1 << 63, 10, "xy"));
        assert_eq!(texts(&view), ["abc"]);
        assert_eq!(view.row(key(1 << 63)).unwrap().truncated, Some(9));
        assert_eq!(view.apply(&stream(1 << 63, 13, "z")), Effect::Resync);
    }

    #[test]
    fn a_gap_in_event_numbers_alone_is_ignored() {
        let mut view = root();
        view.apply(&sent(newest(5, 0, &[(1, "one"), (2, "tw")])));
        let busy = |busy| v14::Observation::unchanged(SessionObservation::SetBusy(busy)).unwrap();
        for (seq, is) in [(1, true), (40, false)] {
            assert_eq!(
                view.apply(&event(seq, busy(is))),
                Effect::Applied(Change::State)
            );
            assert_eq!(view.busy, Some(is));
        }
    }

    #[test]
    fn the_running_turn_is_the_admitted_one_until_it_ends() {
        let mut view = root();
        for (turn, phase, running) in [
            ("a", TurnPhase::Admitted, Some("a")),
            ("old", TurnPhase::Completed, Some("a")),
            ("a", TurnPhase::Failed, None),
        ] {
            let lifecycle = SessionObservation::TurnLifecycle(TurnLifecycle {
                turn_id: turn.into(),
                phase,
                model_error_kind: None,
                http_status: None,
                usage_limit: None,
            });
            view.apply(&event(1, v14::Observation::unchanged(lifecycle).unwrap()));
            assert_eq!(view.running_turn(), running);
        }
    }

    #[test]
    fn one_resync_is_asked_for_until_it_is_answered_and_a_snapshot_arrives() {
        let gap = stream(1, 9, "x");
        let mut view = root();
        view.apply(&sent(newest(5, 0, &[(1, "one")])));
        let snapshot = || sent(newest(6, 0, &[(1, "one")]));

        assert_eq!(view.apply(&gap), Effect::Resync);
        assert_eq!(view.apply(&gap), Effect::Ignored);
        // What still fits applies meanwhile.
        assert_eq!(
            view.apply(&stream(1, 3, "!")),
            Effect::Applied(Change::Text(key(1)))
        );
        // A snapshot read before the answer: the host may have sent it before
        // it read the request, so it ends nothing until the answer is known.
        view.apply(&snapshot());
        assert_eq!(view.apply(&gap), Effect::Ignored);
        view.resync_answered(true);
        assert_eq!(view.apply(&gap), Effect::Resync);
        // The answer can be read before the snapshot sent with it.
        view.resync_answered(true);
        assert_eq!(view.apply(&gap), Effect::Ignored);
        view.apply(&snapshot());
        assert_eq!(view.apply(&gap), Effect::Resync);
        view.resync_answered(false);
        assert_eq!(view.apply(&gap), Effect::Resync);
    }

    #[test]
    fn a_resync_names_the_attached_transcript() {
        let child = View::new(
            4,
            NodeAddress {
                tree_id: "t".into(),
                agent_id: "c1".into(),
            },
        );
        for (view, attachment) in [(root(), 1), (child, 4)] {
            assert_eq!(
                serde_json::to_value(view.resync().unwrap()).unwrap(),
                serde_json::json!({"op": "intent", "attachment": attachment, "blobs": [],
                    "intent": {"kind": "resync_transcript", "body": {"scope": "root"}}})
            );
        }
    }
}
