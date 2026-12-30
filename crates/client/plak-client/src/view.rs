//! One attachment's transcript and state, built from its frames alone: no
//! socket, no timer. Every client folds frames through [`View::apply`] and
//! acts on the [`Effect`] it returns.

use std::collections::BTreeMap;
use std::collections::btree_map::Entry;
use std::ops::Bound::{Excluded, Unbounded};
use std::time::Duration;

use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::observation::{QueueDrainState, TurnLifecycle, TurnPhase};
use plakd_wire_types::v14::{
    self, AgentTranscriptStream, HistoryCursor, HostFrame, HostFrameV14, ObservationV14, OpV14,
    QueueItem,
};
use plakd_wire_types::views::transcript::{
    Lane, PROMPT_NOT_ADMITTED, PROMPT_WITHDRAWN, RowKey, TranscriptPatch, TranscriptRow,
    TranscriptScope,
};
use plakd_wire_types::wire::{self, NodeAddress};

use crate::Result;
use crate::wire::{Answer, Skipped, unexpected};

/// The first key of the host's live rows, which are never committed.
const LIVE_START: RowKey = RowKey::new(1 << 63, Lane::Runtime, 0);
/// The wait after a failed resync before the next.
const RESYNC_PAUSE: Duration = Duration::from_secs(10);
/// The start of the line a message's row has for each of its images.
const IMAGE: &str = "[image: ";
/// What the notice for a refused message says of its mode, if anything.
const REFUSED_MODES: [(&str, Mode); 3] = [
    ("another turn is running", Mode::Prompt),
    ("queue is full", Mode::FollowUp),
    ("the turn it steers", Mode::Steer),
];

/// How a draft enters the session.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Mode {
    /// Start a turn on an idle session.
    Prompt,
    /// Queue a follow-up behind the running turn.
    FollowUp,
    /// Steer the running turn.
    Steer,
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
    /// One that failed waits: after every frame and every message skipped,
    /// see [`View::resync_pause`].
    Resync,
    /// The host ended the attachment: no more frames come for this view.
    Ended(Ended),
}

/// Why an attachment ended while its connection goes on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Ended {
    /// The session left the host; an attach opens it again.
    Detached,
    /// Another session replaced it: attach this node.
    Moved(NodeAddress),
    /// The client fell behind; an attach starts afresh.
    ResyncRequired,
}

impl std::fmt::Display for Ended {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Detached => "detached",
            Self::Moved(_) => "moved",
            Self::ResyncRequired => "resync_required",
        })
    }
}

/// What an applied frame changed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// No row: the session's state, or a part of a page not yet whole.
    State,
    /// No row: the queue, sent anew.
    Queue,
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

/// The end of a turn, as the host told of it.
#[derive(Clone, Debug)]
pub struct TurnEnd {
    pub turn: TurnLifecycle,
    /// The newest committed row held then, the turn's last: no later turn had
    /// begun.
    pub row: Option<RowKey>,
}

/// One transcript row in a view.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Row {
    pub key: RowKey,
    pub row: TranscriptRow,
    /// Body bytes this row omits, at its end; [`whole`] reads them.
    pub truncated: Option<u64>,
    /// What the row came from, where the host tells.
    pub origin: Option<v14::RowOrigin>,
    /// The turn that this message started or joined, where the host tells.
    pub turn: Option<String>,
    /// For a live row: whether each reply before it is stored or given up.
    pub caught_up: bool,
}

impl Row {
    /// Whether the row is still being written: its key and text are the
    /// host's provisional ones, and a committed row replaces it.
    pub fn live(&self) -> bool {
        self.key >= LIVE_START
    }

    /// Whether this is the row the host builds for a message of `text` with
    /// `images` images: the text, then one `[image: …]` line per image. A row
    /// the page cut must be a prefix of it. Hosts once put a like line for each
    /// image in place of the text of a message without any.
    pub fn shows(&self, text: &str, images: usize) -> bool {
        let (TranscriptRow::User { text: body, .. } | TranscriptRow::Steer { text: body, .. }) =
            &self.row
        else {
            return false;
        };
        let (body, text) = (body.trim(), text.trim());
        if self.truncated.is_some() {
            return text.starts_with(body)
                || body.strip_prefix(text).is_some_and(|lines| {
                    let lines = lines.trim_start();
                    images > 0 && (lines.starts_with(IMAGE) || IMAGE.starts_with(lines))
                });
        }
        let before_images = |body: &'_ str| {
            (0..images).try_fold(body.len(), |end, _| {
                let start = body[..end].rfind('\n').unwrap_or(0);
                let line = body[start..end].trim();
                (line.starts_with(IMAGE) && line.ends_with(']')).then_some(start)
            })
        };
        let Some(end) = before_images(body) else {
            return false;
        };
        let own = body[..end].trim();
        own == text || text.is_empty() && before_images(own) == Some(0)
    }

    /// The text of a notice that starts with `lead`.
    pub(crate) fn notice(&self, lead: &str) -> Option<&str> {
        match &self.row {
            TranscriptRow::Notice(notice) => Some(&*notice.text).filter(|it| it.starts_with(lead)),
            _ => None,
        }
    }

    /// Why the host dropped a message it had accepted, when this is its notice.
    /// Such a message started no turn: the notice is not about the turn whose
    /// rows it stands in.
    pub(crate) fn refusal(&self) -> Option<&str> {
        self.notice(PROMPT_NOT_ADMITTED)
            .or_else(|| self.notice(PROMPT_WITHDRAWN))
    }

    /// [`Row::refusal`] of a message that can have been sent as `mode`. The
    /// notice names no message.
    pub fn refuses(&self, mode: Mode) -> Option<&str> {
        let text = self.refusal()?;
        let of = REFUSED_MODES.iter().find(|(why, _)| text.contains(why));
        of.is_none_or(|(_, of)| *of == mode).then_some(text)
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
/// answer. `agent` names the transcript of a [`View::beside`]. The host
/// refuses to read a live row.
pub async fn whole<F: Future<Output = Result<Answer>>>(
    attachment: u64,
    agent: Option<&str>,
    row: &Row,
    request: impl Fn(v14::Op) -> F,
) -> Result<Row> {
    if row.truncated.is_none() {
        return Ok(row.clone());
    }
    let mut text = String::new();
    let mut offset = 0;
    loop {
        let read = match agent {
            Some(agent) => OpV14::AgentTranscriptRow {
                attachment,
                agent: agent.to_owned(),
                row: row.key,
                offset,
            },
            None => OpV14::ReadTranscriptRow {
                attachment,
                row: row.key,
                offset,
            },
        };
        match request(v14::Op::Draft(read)).await? {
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

/// The change of the rows `before` and `written`, in transcript order.
fn changed(mut before: Vec<Row>, mut written: Vec<RowKey>) -> Effect {
    before.sort_unstable_by_key(|row| row.key);
    written.sort_unstable();
    Effect::Applied(Change::Rows { before, written })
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
                origin: item.origin.clone(),
                turn: item.turn.clone(),
                caught_up: false,
            };
            // The host counts a live row's length itself: what the page
            // leaves out of it is omitted, not a gap in its stream.
            if let Some(live) = live.iter().find(|live| live.row == item.key) {
                row.caught_up = live.caught_up;
                if let Some(text) = row.stream() {
                    let omitted = live.len.saturating_sub(text.len() as u64);
                    row.truncated = (omitted > 0).then_some(omitted);
                }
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
/// the answer before or after the frames sent around it. A whole snapshot
/// also ends the last two states.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Resync {
    #[default]
    Idle,
    Asked,
    Answered,
    Snapshot,
    /// It was refused, never answered, or its snapshot lost a part: the next
    /// may succeed, after [`RESYNC_PAUSE`].
    Failed,
    /// A snapshot was unreadable. The next would hold the same rows, so none
    /// is asked for.
    Unreadable,
}

/// One attachment's transcript and state, as its frames left them.
#[derive(Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent fact, not a state machine"
)]
pub struct View {
    pub attachment: u64,
    /// The node attached.
    pub node: NodeAddress,
    scope: TranscriptScope,
    /// Whether the transcript is a sub-agent's opened beside the node's own.
    beside: bool,
    pub(crate) rows: BTreeMap<RowKey, Row>,
    parts: Option<Parts>,
    /// Rows the host keeps before the first row held.
    older_rows: u64,
    /// Where those rows are read from; `None` when there are none.
    older_cursor: Option<HistoryCursor>,
    /// The cursor of the first snapshot since the view was attached again: the
    /// host may refuse the one held from before.
    fresh_cursor: Option<HistoryCursor>,
    /// The older page asked for and still to come.
    history: Option<Older>,
    /// The latest request for an older page that is over: its page came, or
    /// it failed. Those before it are over too.
    older_over: u64,
    /// Whether a first page has been assembled.
    pub paged: bool,
    /// The host's transcript revision held, once paged.
    revision: u64,
    resync: Resync,
    /// Whether a snapshot was, or may have been, unreadable since the last
    /// readable one.
    outdated: bool,
    /// The latest `set_busy`.
    pub busy: Option<bool>,
    /// The newest committed row held when the host last said that the session
    /// is idle or that a turn ended: the turns up to it are over. The host
    /// sends a turn's first rows before it says that the turn runs, and its
    /// last rows before it says that the turn ended.
    pub rested: Option<RowKey>,
    /// The turn ends the host told of on this attachment, in order. Of turns
    /// that ended close together it tells only of the last.
    pub ends: Vec<TurnEnd>,
    /// The queue let go of a prompt while the session was idle: its turn
    /// starts next.
    starting: bool,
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
            beside: false,
            rows: BTreeMap::new(),
            parts: None,
            older_rows: 0,
            older_cursor: None,
            fresh_cursor: None,
            history: None,
            older_over: 0,
            paged: false,
            revision: 0,
            resync: Resync::Idle,
            outdated: false,
            busy: None,
            rested: None,
            ends: Vec::new(),
            starting: false,
            turn: None,
            queue: None,
            session_usage: None,
            queued: None,
        }
    }

    /// An empty view of the transcript of sub-agent `agent`, which the host
    /// opened on `attachment` beside that of `node`. It takes only this
    /// transcript's rows: what the attachment says of turns, queues and usage
    /// is of `node`.
    pub fn beside(attachment: u64, node: NodeAddress, agent: String) -> Self {
        Self {
            scope: TranscriptScope::Agent(agent),
            beside: true,
            ..Self::new(attachment, node)
        }
    }

    /// The sub-agent of a [`View::beside`].
    pub fn agent(&self) -> Option<&str> {
        match &self.scope {
            TranscriptScope::Agent(agent) if self.beside => Some(agent),
            _ => None,
        }
    }

    /// The node is attached again, as `attachment`, after its attachment or its
    /// connection ended: from here on the view follows the new one. The rows
    /// held stay, and the first page joins them as any snapshot does. All else
    /// starts afresh, so no older page and no resync is under way.
    ///
    /// Numbers start over with each connection, so a new attachment can have
    /// the old one's: pass on nothing the old connection still brings. A
    /// session that moved needs a new view.
    pub fn attached_again(&mut self, attachment: u64) {
        *self = Self {
            rows: std::mem::take(&mut self.rows),
            older_rows: self.older_rows,
            older_cursor: self.older_cursor.take(),
            scope: self.scope.clone(),
            beside: self.beside,
            ..Self::new(attachment, self.node.clone())
        };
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
                HostFrameV14::Event {
                    attachment,
                    observation,
                    ..
                } if *attachment == self.attachment => self.observe(observation),
                _ => Effect::Ignored,
            },
            HostFrame::Shared(shared) => match shared.as_inner() {
                wire::HostFrame::Detached { attachment } if *attachment == self.attachment => {
                    Effect::Ended(Ended::Detached)
                }
                wire::HostFrame::Moved {
                    attachment, node, ..
                } if *attachment == self.attachment => Effect::Ended(Ended::Moved(node.clone())),
                wire::HostFrame::ResyncRequired { attachment }
                    if *attachment == self.attachment =>
                {
                    Effect::Ended(Ended::ResyncRequired)
                }
                _ => Effect::Ignored,
            },
        };
        if matches!(effect, Effect::Resync) {
            if self.resync != Resync::Idle {
                return Effect::Ignored;
            }
            self.resync = Resync::Asked;
        }
        effect
    }

    /// Notes a message the client could not read. Whether this view waited
    /// for it: its first page or the older page asked for is not coming.
    /// What cannot be told of the message may be true of it. After an
    /// unreadable snapshot the view keeps its rows and asks for no resync
    /// until a readable one arrives. When an older page has no readable id, a
    /// caller that knows the request's passes it to [`View::older_failed`].
    pub fn skipped(&mut self, skipped: &Skipped) -> bool {
        if skipped.attachment.is_some_and(|id| id != self.attachment)
            || (skipped.scope.as_ref()).is_some_and(|scope| *scope != self.scope)
        {
            return false;
        }
        let kind = skipped.kind.as_deref();
        let mut awaited = false;
        if kind.is_none_or(|kind| kind == "snapshot") {
            self.parts = None;
            self.outdated = true;
            if kind.is_some() {
                self.resync = Resync::Unreadable;
            } else {
                self.resync_failed();
            }
            awaited = !self.paged;
        }
        if kind.is_none_or(|kind| kind == "history_page")
            && self.history.is_some()
            && skipped.id.is_none_or(|id| id > self.older_over)
        {
            self.older_failed(skipped.id);
            awaited = true;
        }
        awaited
    }

    /// Whether the rows held may be out of date: an unreadable message was, or
    /// may have been, a newer snapshot. True until a readable one arrives or
    /// the node is attached again.
    pub fn outdated(&self) -> bool {
        self.outdated
    }

    /// The request [`Effect::Resync`] asks for.
    pub fn resync(&self) -> Result<v14::Op> {
        // `root` is the attached node's own transcript, a child's too: the
        // host refuses an agent's name that was not opened beside it.
        let scope = if self.beside {
            self.scope.clone()
        } else {
            TranscriptScope::Root
        };
        crate::wire::op(wire::Op::Intent {
            attachment: self.attachment,
            intent: SessionIntent::ResyncTranscript { scope },
            client_id: None,
            blobs: Vec::new(),
        })
    }

    /// Notes whether the host accepted the resync. One that got no answer, or
    /// an unreadable one, was not accepted.
    pub fn resync_answered(&mut self, accepted: bool) {
        match self.resync {
            Resync::Asked if accepted => self.resync = Resync::Answered,
            Resync::Snapshot => self.resync = Resync::Idle,
            Resync::Asked => self.resync_failed(),
            _ => {}
        }
    }

    /// Ends the resync under way, if any, without what it was asked for.
    fn resync_failed(&mut self) {
        if matches!(self.resync, Resync::Asked | Resync::Answered) {
            self.resync = Resync::Failed;
        }
    }

    /// After a failed resync, how long the client waits from then on, with or
    /// without further messages, before it calls [`View::resync_again`]. A
    /// snapshot that arrives first ends the wait: this is then `None`.
    pub fn resync_pause(&self) -> Option<Duration> {
        (self.resync == Resync::Failed).then_some(RESYNC_PAUSE)
    }

    /// Ends the wait after a failed resync: [`Effect::Resync`] if the view
    /// still needs one.
    pub fn resync_again(&mut self) -> Effect {
        if self.resync != Resync::Failed {
            return Effect::Ignored;
        }
        self.resync = Resync::Asked;
        Effect::Resync
    }

    /// Asks for the page before the first row held: the request to send, or
    /// `None` when there is no such page or one is still to come. The page
    /// arrives through [`View::apply`], before or after the request's answer.
    /// After [`View::attached_again`] it can hold only rows the view has:
    /// while [`View::has_older`], ask for the next.
    pub fn older(&mut self) -> Option<v14::Op> {
        let cursor = self.older_cursor.clone()?;
        if self.history.is_some() {
            return None;
        }
        self.history = Some(Older::default());
        let attachment = self.attachment;
        Some(v14::Op::Draft(match self.agent() {
            Some(agent) => OpV14::AgentHistory {
                attachment,
                agent: agent.to_owned(),
                cursor,
            },
            None => OpV14::OlderHistory { attachment, cursor },
        }))
    }

    /// Notes that the request `id` for an older page was refused or given
    /// up, so the page can be asked for again; `None` when it never went out.
    /// The page of this request is ignored if it still comes. A request that
    /// is over already, because its page came first, changes nothing.
    pub fn older_failed(&mut self, id: Option<u64>) {
        if id.is_some_and(|id| id <= self.older_over) {
            return;
        }
        let asked = self.history.take().is_some();
        if let Some(id) = id {
            self.older_over = id;
            if asked && let Some(cursor) = self.fresh_cursor.take() {
                self.older_cursor = Some(cursor);
            }
        }
    }

    /// Whether the older page asked for is still to come.
    pub fn loading_older(&self) -> bool {
        self.history.is_some()
    }

    /// Whether the host keeps rows before the first one held.
    pub fn has_older(&self) -> bool {
        self.older_cursor.is_some()
    }

    /// How many rows the host keeps before the first one held.
    pub fn older_rows(&self) -> u64 {
        self.older_rows
    }

    fn snapshot(&mut self, page: &v14::Baseline) -> Effect {
        if page.part == 0 {
            self.parts = Some(Parts::default());
        }
        // Without its first part, any part is one too far.
        let mut parts = self.parts.take().unwrap_or_default();
        if !parts.take(page.part, &page.items, &page.live_rows) {
            self.resync_failed();
            return Effect::Resync;
        }
        if !page.last {
            self.parts = Some(parts);
            return Effect::Applied(Change::State);
        }
        let first = parts.rows.iter().map(|row| row.key).min();
        let first = first.map_or(LIVE_START, |first| first.min(LIVE_START));
        let replaced = self.rows.split_off(&first);
        let overlap = replaced.values().next().is_some_and(|row| !row.live());
        let mut before: Vec<Row> = self.join(page, overlap).into_values().collect();
        before.extend(replaced.into_values());
        let written = parts.rows.iter().map(|row| row.key).collect();
        self.rows
            .extend(parts.rows.into_iter().map(|row| (row.key, row)));
        self.paged = true;
        self.outdated = false;
        self.revision = page.revision.revision;
        self.resync = match self.resync {
            Resync::Asked | Resync::Snapshot => Resync::Snapshot,
            _ => Resync::Idle,
        };
        changed(before, written)
    }

    /// Keeps the rows held before `page` when the rows held reach into it
    /// (`overlap`), else returns them dropped: they can be read again, and a
    /// hole would not show. The host's count of older rows proves nothing,
    /// because the host may have pruned as many as were missed.
    fn join(&mut self, page: &v14::Baseline, overlap: bool) -> BTreeMap<RowKey, Row> {
        // The host may have pruned its oldest rows since they were read.
        let older = page.older_rows.saturating_sub(self.rows.len() as u64);
        let joined = overlap && page.has_older && (older == 0 || self.older_cursor.is_some());
        if joined && !self.rows.is_empty() {
            self.older_rows = older;
            if older == 0 {
                self.older_from(None);
            } else if !self.paged {
                self.fresh_cursor.clone_from(&page.older_cursor);
            }
            return BTreeMap::new();
        }
        self.older_rows = page.older_rows;
        self.older_from(page.older_cursor.clone());
        std::mem::take(&mut self.rows)
    }

    /// Moves where older rows are read from. A page on its way from
    /// elsewhere no longer joins the rows held.
    fn older_from(&mut self, cursor: Option<HistoryCursor>) {
        self.fresh_cursor = None;
        if self.older_cursor != cursor {
            self.older_cursor = cursor;
            if let Some(history) = &mut self.history {
                history.stale = true;
            }
        }
    }

    fn older_page(&mut self, frame: &HostFrameV14) -> Effect {
        let HostFrameV14::HistoryPage {
            attachment,
            id,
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
        // Request numbers grow, so a request that is over has a lower one than
        // the page asked for, whose own number the client may not know yet.
        if *attachment != self.attachment || *id <= self.older_over {
            return Effect::Ignored;
        }
        let Some(history) = &mut self.history else {
            return Effect::Ignored;
        };
        if !history.parts.take(*part, items, &[]) {
            self.older_failed(Some(*id));
            return Effect::Applied(Change::State);
        }
        let history = self.history.take_if(|_| *last);
        if history.is_some() {
            self.older_over = *id;
        }
        let Some(history) = history.filter(|history| !history.stale) else {
            return Effect::Applied(Change::State);
        };
        let first = history.parts.rows.first().map(|row| row.key);
        let before = first.map_or(0, |first| self.rows.range(..first).count() as u64);
        let mut written = Vec::new();
        for row in history.parts.rows {
            if let Entry::Vacant(free) = self.rows.entry(row.key) {
                written.push(row.key);
                free.insert(row);
            }
        }
        // Read from a fresh cursor, the page starts behind rows held already.
        self.older_rows = older_rows.saturating_sub(before);
        self.older_cursor = older_cursor.clone().filter(|_| self.older_rows > 0);
        self.fresh_cursor = None;
        changed(Vec::new(), written)
    }

    fn observe(&mut self, observation: &v14::Observation) -> Effect {
        if self.beside {
            return match observation {
                v14::Observation::Shared(shared) => match &shared.as_inner().0 {
                    SessionObservation::TranscriptPatch(patch) => self.patch(patch),
                    _ => Effect::Ignored,
                },
                v14::Observation::Draft(ObservationV14::AgentTranscriptStream(stream))
                    if self.agent() == Some(&stream.agent) =>
                {
                    self.agent_text(stream)
                }
                v14::Observation::Draft(_) => Effect::Ignored,
            };
        }
        let observed = match observation {
            v14::Observation::Shared(shared) => &shared.as_inner().0,
            v14::Observation::Draft(ObservationV14::TranscriptStream(stream)) => {
                // Any text ends the wait, text already held too.
                let waited = self.queued.take().is_some();
                return match self.append(stream.row, stream.offset, stream.end, &stream.text) {
                    Effect::Ignored if waited => Effect::Applied(Change::State),
                    effect => effect,
                };
            }
            v14::Observation::Draft(ObservationV14::SessionUsage(usage)) => {
                self.session_usage = Some((**usage).clone());
                return Effect::Applied(Change::State);
            }
            v14::Observation::Draft(ObservationV14::QueueSnapshot { items, drain }) => {
                return self.queue_is(items.clone(), *drain);
            }
            v14::Observation::Draft(_) => return Effect::Ignored,
        };
        match observed {
            SessionObservation::TranscriptPatch(patch) => return self.patch(patch),
            SessionObservation::SetBusy(busy) => {
                self.busy = Some(*busy);
                self.starting = false;
                if !busy {
                    self.rested = self.committed_end();
                    // Of turns that ended close together the host names only
                    // the last.
                    self.turn = None;
                    self.queued = None;
                }
            }
            SessionObservation::ModelRequestQueued { slots } => {
                self.queued = Some(slots.clone());
            }
            SessionObservation::ModelRequestStarted => self.queued = None,
            SessionObservation::TurnLifecycle(lifecycle) => {
                if lifecycle.phase == TurnPhase::Admitted {
                    self.turn = Some(lifecycle.turn_id.clone());
                } else {
                    self.rested = self.committed_end();
                    self.ends.push(TurnEnd {
                        turn: lifecycle.clone(),
                        row: self.rested,
                    });
                    self.starting = false;
                    if self.turn.as_ref() == Some(&lifecycle.turn_id) {
                        self.turn = None;
                        self.queued = None;
                    }
                }
            }
            SessionObservation::QueueSnapshot { items, drain } => {
                let items = items.iter().cloned().map(|item| QueueItem {
                    id: item.id,
                    revision: item.revision,
                    rejected: item.rejected,
                    text: item.text,
                    image_count: item.images.len(),
                    images: item.images,
                    truncated: false,
                });
                return self.queue_is(items.collect(), *drain);
            }
            _ => return Effect::Ignored,
        }
        Effect::Applied(Change::State)
    }

    fn queue_is(&mut self, items: Vec<QueueItem>, drain: QueueDrainState) -> Effect {
        let drained = self.draining();
        self.queue = Some((items, drain));
        self.starting |= drained
            && !self.draining()
            && self.busy == Some(false)
            && drain == QueueDrainState::LiveAutoDrain;
        Effect::Applied(Change::Queue)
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
                origin: None,
                turn: None,
                caught_up: false,
            };
            before.extend(self.rows.insert(item.key, row));
            written.push(item.key);
        }
        self.revision = patch.to_revision;
        changed(before, written)
    }

    /// Live text of a sub-agent, whose live row starts with its first text.
    /// The host sends text from its start again after each snapshot.
    fn agent_text(&mut self, delta: &AgentTranscriptStream) -> Effect {
        if !self.paged {
            return Effect::Ignored;
        }
        let new = delta.offset == 0 && !self.rows.contains_key(&delta.row);
        if !new {
            return self.append(delta.row, delta.offset, delta.end, &delta.text);
        }
        let row = Row {
            key: delta.row,
            row: TranscriptRow::assistant(delta.text.as_str()),
            truncated: None,
            origin: None,
            turn: None,
            caught_up: false,
        };
        self.rows.insert(delta.row, row);
        changed(Vec::new(), vec![delta.row])
    }

    /// Live text: only the bytes past those already held are added.
    fn append(&mut self, key: RowKey, offset: u64, end: u64, text: &str) -> Effect {
        let Some(row) = self.rows.get_mut(&key) else {
            return Effect::Resync;
        };
        let omitted = row.truncated;
        let Some(body) = row.stream() else {
            return Effect::Resync;
        };
        let held = (body.len() as u64).saturating_add(omitted.unwrap_or(0));
        if end <= held {
            return Effect::Ignored;
        }
        let new = held
            .checked_sub(offset)
            .and_then(|skip| text.get(usize::try_from(skip).ok()?..));
        let Some(new) = new.filter(|new| held.checked_add(new.len() as u64) == Some(end)) else {
            return Effect::Resync;
        };
        match omitted {
            // Text after omitted bytes is omitted too: the row stays a prefix.
            Some(omitted) => row.truncated = Some(omitted + new.len() as u64),
            None => body.push_str(new),
        }
        Effect::Applied(Change::Text(key))
    }

    /// Every row, in transcript order.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.values()
    }

    /// The row at `key`.
    pub fn row(&self, key: RowKey) -> Option<&Row> {
        self.rows.get(&key)
    }

    /// The newest committed key: what a later row is compared against.
    pub fn committed_end(&self) -> Option<RowKey> {
        let mut rows = self.rows.values().rev();
        rows.find(|row| !row.live()).map(|row| row.key)
    }

    /// Committed rows after `end`.
    pub fn after(&self, end: Option<RowKey>) -> impl Iterator<Item = &Row> {
        let start = end.map_or(Unbounded, Excluded);
        let rows = self.rows.range((start, Unbounded)).map(|(_, row)| row);
        rows.filter(|row| !row.live())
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
        self.busy == Some(false) && self.turn.is_none() && !self.starting && !self.draining()
    }

    /// The key of the latest prompt or automatic wake.
    pub fn last_prompt(&self) -> Option<RowKey> {
        self.prompt_by(self.rows.keys().next_back().copied())
    }

    /// The key of the latest prompt or automatic wake up to the row `end`.
    pub(crate) fn prompt_by(&self, end: Option<RowKey>) -> Option<RowKey> {
        let mut rows = self.rows.range(..=end?).rev();
        let prompt = rows.find(|(_, row)| {
            matches!(
                row.row,
                TranscriptRow::User { .. } | TranscriptRow::AutoContinue(_)
            )
        });
        prompt.map(|(key, _)| *key)
    }

    /// The rows of the turn whose prompt row is `start`, up to the next
    /// prompt or host wake; no rows unless the view holds `start`. It holds
    /// every row between two it holds, so only then are they that turn's.
    pub fn turn(&self, start: Option<RowKey>) -> Vec<&Row> {
        let Some(start) = start.filter(|start| self.rows.contains_key(start)) else {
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
pub(crate) mod tests {
    use plakd_wire_types::observation::ObservationClass;
    use plakd_wire_types::v14::TranscriptStream;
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
                    origin: None,
                    turn: None,
                })
                .collect(),
            has_older: false,
            older_rows: 0,
            older_bytes: 0,
            older_cursor: None,
            live_rows: Vec::new(),
        })))
    }

    pub(crate) fn stream(anchor: u64, offset: u64, text: &str) -> HostFrame {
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
    pub(crate) fn newest(revision: u64, older: u64, rows: &[(u64, &str)]) -> v14::Baseline {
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

    pub(crate) fn sent(page: v14::Baseline) -> HostFrame {
        HostFrame::Draft(Box::new(HostFrameV14::Snapshot(page)))
    }

    /// An older page, with `older` rows before it.
    pub(crate) fn history(
        id: u64,
        part: u32,
        last: bool,
        older: u64,
        rows: &[(u64, &str)],
    ) -> HostFrame {
        let page = newest(1, older, rows);
        HostFrame::Draft(Box::new(HostFrameV14::HistoryPage {
            attachment: 1,
            id,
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

    pub(crate) fn event(seq: u64, observation: v14::Observation) -> HostFrame {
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
        let stray = history(9, 0, true, 0, &[(1, "stray")]);
        assert_eq!(view.apply(&stray), Effect::Ignored);
        assert_eq!(ask(&mut view).as_deref(), Some("before 5"));
        view.apply(&history(9, 0, false, 2, &[(3, "three")]));
        assert_eq!(texts(&view), ["five", "six", "gone"]);
        assert_eq!(
            changes(view.apply(&history(9, 1, true, 2, &[(4, "four")]))),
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
        for id in 10..12 {
            assert_eq!(ask(&mut view).as_deref(), Some("older"));
            view.older_failed(Some(id));
        }
        // The host pruned its two oldest rows and one this view still holds.
        view.apply(&sent(newest(8, 3, &[(8, "eight"), (9, "nine")])));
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
        view.apply(&history(9, 0, true, 0, &[(4, "four")]));
        assert_eq!(texts(&view), ["twenty"]);
        assert_eq!(ask(&mut view).as_deref(), Some("before 20"));
        view.apply(&history(10, 0, true, 18, &[(19, "nineteen")]));
        assert_eq!(texts(&view), ["nineteen", "twenty"]);
    }

    #[test]
    fn a_snapshot_that_leaves_the_page_start_in_place_keeps_an_older_request() {
        let mut view = root();
        view.apply(&sent(newest(5, 1, &[(5, "five")])));
        ask(&mut view).unwrap();
        view.apply(&sent(newest(6, 1, &[(5, "five"), (6, "six")])));
        view.apply(&history(9, 0, true, 0, &[(4, "four")]));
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
        // The page the resync brings loses a part too: the client waits.
        view.resync_answered(true);
        view.apply(&part(0, false, &[(1, "new")]));
        assert_eq!(view.apply(&part(2, true, &[(3, "new")])), Effect::Ignored);
        assert_eq!(view.resync_pause(), Some(RESYNC_PAUSE));

        // The same when it is the first part that is lost, asked for or not.
        view.apply(&sent(newest(8, 0, &[(1, "one")])));
        assert_eq!(view.apply(&part(1, true, &[(2, "new")])), Effect::Resync);
        view.resync_answered(true);
        assert_eq!(view.apply(&part(1, true, &[(2, "new")])), Effect::Ignored);
        assert_eq!(view.resync_pause(), Some(RESYNC_PAUSE));
        assert_eq!(texts(&view), ["one"]);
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
            child.resync = Resync::Idle;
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
            view.resync = Resync::Idle;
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
            caught_up: false,
        }];
        view.apply(&sent(page));
        assert_eq!(view.apply(&stream(1 << 63, 3, "d")), Effect::Ignored);
        view.apply(&stream(1 << 63, 10, "xy"));
        assert_eq!(texts(&view), ["abc"]);
        assert_eq!(view.row(key(1 << 63)).unwrap().truncated, Some(9));
        assert_eq!(view.apply(&stream(1 << 63, 13, "z")), Effect::Resync);
    }

    #[test]
    fn a_row_says_where_it_came_from_as_far_as_the_host_tells() {
        let mut view = root();
        let mut page = newest(1, 0, &[(1, "go"), (2, "Well"), (1 << 63, "Now")]);
        let message = v14::RowOrigin::message("00000000-0000-4000-8000-000000000001");
        let reply = Some(v14::RowOrigin::Reply("r1".into()));
        page.items[0].origin.clone_from(&message);
        page.items[0].turn = Some("t".into());
        page.items[2].origin.clone_from(&reply);
        page.live_rows = vec![v14::LiveRowLength {
            row: key(1 << 63),
            len: 3,
            caught_up: true,
        }];
        view.apply(&sent(page));
        let told: Vec<_> = view
            .rows()
            .map(|row| (row.origin.clone(), row.turn.as_deref(), row.caught_up))
            .collect();
        assert!(message.is_some());
        assert_eq!(
            told,
            [
                (message, Some("t"), false),
                (None, None, false),
                (reply, None, true)
            ]
        );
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
    fn no_turn_runs_once_the_session_is_idle_whichever_end_was_told() {
        let mut view = root();
        let turn = |turn: &str, phase| {
            let lifecycle = SessionObservation::TurnLifecycle(TurnLifecycle {
                turn_id: turn.into(),
                phase,
                model_error_kind: None,
                http_status: None,
                usage_limit: None,
            });
            event(1, v14::Observation::unchanged(lifecycle).unwrap())
        };
        let idle = v14::Observation::unchanged(SessionObservation::SetBusy(false)).unwrap();
        view.apply(&turn("a", TurnPhase::Admitted));
        // The queued one after it ran before the host told of either.
        view.apply(&turn("b", TurnPhase::Completed));
        assert_eq!(view.running_turn(), Some("a"));
        view.apply(&event(2, idle));
        assert_eq!(view.running_turn(), None);
    }

    /// The host empties the queue before it says that the turn runs, and may
    /// say only that it ended.
    #[test]
    fn a_session_that_took_a_prompt_off_its_queue_is_not_idle_before_its_turn_ran() {
        use serde_json::json;

        let shared = |observed| event(1, v14::Observation::unchanged(observed).unwrap());
        let busy = |busy| shared(SessionObservation::SetBusy(busy));
        let turn = |phase| {
            shared(SessionObservation::TurnLifecycle(TurnLifecycle {
                turn_id: "a".into(),
                phase,
                model_error_kind: None,
                http_status: None,
                usage_limit: None,
            }))
        };
        let queue = |ids: &[&str]| {
            let item = |id| json!({"id":id,"revision":1,"rejected":false,"text":"go","images":[]});
            let items: Vec<_> = ids.iter().map(item).collect();
            let body = json!({"items":items,"drain":"live_auto_drain"});
            let queue = json!({"kind":"queue_snapshot","body":body});
            event(
                1,
                v14::Observation::Draft(serde_json::from_value(queue).unwrap()),
            )
        };
        for ran in [vec![busy(true), busy(false)], vec![turn(TurnPhase::Failed)]] {
            let mut view = root();
            view.apply(&busy(false));
            view.apply(&queue(&[]));
            assert!(view.idle());
            for ids in [&["one"][..], &[]] {
                view.apply(&queue(ids));
                assert!(!view.idle(), "{ids:?}");
            }
            for frame in ran {
                view.apply(&frame);
            }
            assert!(view.idle());
            view.apply(&turn(TurnPhase::Admitted));
            assert!(!view.idle());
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
    }

    fn skipped(kind: Option<&str>, attachment: Option<u64>, id: Option<u64>) -> Skipped {
        Skipped {
            kind: kind.map(Into::into),
            attachment,
            scope: None,
            id,
            problem: "why".into(),
        }
    }

    #[test]
    fn a_failed_resync_waits_before_the_next_and_a_snapshot_ends_the_wait() {
        let gap = stream(1, 9, "x");
        let mut view = root();
        view.apply(&sent(newest(5, 0, &[(1, "one")])));
        assert_eq!(view.apply(&gap), Effect::Resync);
        assert_eq!(view.resync_pause(), None);
        for _ in 0..3 {
            view.resync_answered(false);
            for _ in 0..20 {
                assert_eq!(view.apply(&gap), Effect::Ignored);
            }
            assert_eq!(view.resync_pause(), Some(Duration::from_secs(10)));
            assert_eq!(view.resync_again(), Effect::Resync);
            assert_eq!(view.resync_again(), Effect::Ignored);
        }
        view.resync_answered(false);
        view.apply(&sent(newest(6, 0, &[(1, "one")])));
        assert_eq!(view.resync_pause(), None);
        assert_eq!(view.resync_again(), Effect::Ignored);
        assert_eq!(view.apply(&gap), Effect::Resync);
        // Refused, but a snapshot came first: nothing is missing any more.
        view.apply(&sent(newest(7, 0, &[(1, "one")])));
        view.resync_answered(false);
        assert_eq!(view.resync_pause(), None);
    }

    #[test]
    fn an_unreadable_snapshot_ends_its_load_and_the_resyncs_until_a_readable_one() {
        let live = 1 << 63;
        let unreadable = skipped(Some("snapshot"), Some(1), None);
        // Its first page is the one a view waits for.
        assert!(root().skipped(&unreadable));
        assert!(root().skipped(&skipped(None, None, None)));
        assert!(!root().skipped(&skipped(Some("snapshot"), Some(2), None)));
        assert!(!root().skipped(&skipped(Some("event"), Some(1), None)));

        // Another transcript's says nothing of this one.
        let mut view = root();
        let of = |scope| Skipped {
            scope: Some(scope),
            ..unreadable.clone()
        };
        assert!(!view.skipped(&of(TranscriptScope::Agent("c1".into()))));
        assert!(!view.outdated());
        assert!(view.skipped(&of(TranscriptScope::Root)));

        // With no resync under way, before its answer and after it.
        for (asked, answered_first) in [(false, false), (true, false), (true, true)] {
            let mut view = root();
            view.apply(&sent(newest(5, 0, &[(1, "one")])));
            if asked {
                assert_eq!(view.apply(&stream(1, 9, "x")), Effect::Resync);
            }
            if answered_first {
                view.resync_answered(true);
            }
            assert!(!view.outdated());
            assert!(!view.skipped(&unreadable));
            view.resync_answered(!asked);
            assert!(view.outdated());
            assert_eq!(view.apply(&stream(1, 9, "x")), Effect::Ignored);
            assert_eq!(view.resync_pause(), None);
            assert_eq!(view.resync_again(), Effect::Ignored);
            assert_eq!(texts(&view), ["one"]);
            view.apply(&sent(newest(6, 0, &[(1, "one")])));
            assert!(!view.outdated());
            assert_eq!(view.apply(&stream(1, 9, "x")), Effect::Resync);
            // One that may have been the snapshot costs only the wait.
            view.skipped(&skipped(None, None, None));
            assert_eq!(view.resync_pause(), Some(RESYNC_PAUSE));
            assert!(view.outdated());
            assert_eq!(view.resync_again(), Effect::Resync);
            assert!(view.outdated());
            view.apply(&sent(newest(7, 0, &[(1, "one")])));
            assert!(!view.outdated());
        }

        // The rest of a page in parts is passed over, not asked for again.
        let mut view = root();
        view.apply(&sent(newest(5, 0, &[(1, "one")])));
        view.apply(&page(1, 0, false, &[(1, "new")]));
        view.skipped(&unreadable);
        assert_eq!(
            view.apply(&page(1, 1, true, &[(3, "new")])),
            Effect::Ignored
        );
        assert_eq!(texts(&view), ["one"]);

        // The host answers a resync without the live row and then sends it in
        // a snapshot. While that one is unreadable, no round starts another.
        assert_eq!(view.resync, Resync::Unreadable);
        view.apply(&sent(newest(6, 0, &[(1, "one")])));
        assert_eq!(view.apply(&stream(live, 9, "x")), Effect::Resync);
        view.resync_answered(true);
        view.apply(&sent(newest(6, 0, &[(1, "one")])));
        view.skipped(&unreadable);
        assert_eq!(view.apply(&stream(live, 9, "x")), Effect::Ignored);
        assert_eq!(view.resync_pause(), None);
    }

    #[test]
    fn an_older_page_that_does_not_come_whole_can_be_asked_for_again() {
        let mut view = root();
        view.apply(&sent(newest(5, 4, &[(5, "five")])));
        ask(&mut view).unwrap();
        // Another attachment's, and an earlier request's, are not awaited.
        view.older_failed(Some(6));
        ask(&mut view).unwrap();
        for other in [(Some(2), Some(7)), (Some(1), Some(6))] {
            assert!(!view.skipped(&skipped(Some("history_page"), other.0, other.1)));
            assert!(view.loading_older());
        }
        assert!(view.skipped(&skipped(Some("history_page"), Some(1), Some(7))));
        assert!(!view.loading_older());
        assert!(!view.skipped(&skipped(Some("history_page"), Some(1), Some(7))));

        // Part 1 is lost; what is left of the page is not taken for the next.
        ask(&mut view).unwrap();
        view.apply(&history(8, 0, false, 2, &[(3, "three")]));
        assert_eq!(
            view.apply(&history(8, 2, false, 2, &[(4, "four")])),
            Effect::Applied(Change::State)
        );
        assert!(!view.loading_older());
        ask(&mut view).unwrap();
        let rest = history(8, 0, true, 2, &[(4, "four")]);
        assert_eq!(view.apply(&rest), Effect::Ignored);
        view.apply(&history(9, 0, true, 3, &[(4, "four")]));
        assert_eq!(texts(&view), ["four", "five"]);
    }

    #[test]
    fn the_late_page_of_a_request_given_up_is_not_taken_for_the_next() {
        let mut view = root();
        view.apply(&sent(newest(5, 19, &[(20, "twenty")])));
        ask(&mut view).unwrap();
        view.older_failed(Some(3));
        // The rows before 20 are asked for again, then the first page comes.
        ask(&mut view).unwrap();
        let late = history(3, 0, true, 0, &[(9, "nine")]);
        assert_eq!(view.apply(&late), Effect::Ignored);
        view.apply(&history(4, 0, true, 18, &[(19, "nineteen")]));
        assert_eq!(texts(&view), ["nineteen", "twenty"]);
    }

    #[test]
    fn what_becomes_of_a_request_that_is_over_leaves_the_next_alone() {
        let mut view = root();
        view.apply(&sent(newest(5, 19, &[(20, "twenty")])));
        ask(&mut view).unwrap();
        view.apply(&history(5, 0, true, 18, &[(19, "nineteen")]));
        ask(&mut view).unwrap();
        // The answer to request 5 is refused or never comes.
        view.older_failed(Some(5));
        assert!(view.loading_older());
        view.apply(&history(6, 0, true, 17, &[(18, "eighteen")]));
        assert_eq!(texts(&view), ["eighteen", "nineteen", "twenty"]);

        // Part of page 7 is unreadable and names no request; the caller does.
        ask(&mut view).unwrap();
        view.apply(&history(7, 0, false, 16, &[(16, "sixteen")]));
        assert!(view.skipped(&skipped(Some("history_page"), Some(1), None)));
        view.older_failed(Some(7));
        ask(&mut view).unwrap();
        for late in [
            history(7, 0, true, 9, &[(9, "nine")]),
            history(7, 2, true, 9, &[(9, "nine")]),
        ] {
            assert_eq!(view.apply(&late), Effect::Ignored);
            assert!(view.loading_older());
        }
        view.apply(&history(8, 0, true, 16, &[(17, "seventeen")]));
        assert_eq!(view.rows().count(), 4);
    }

    /// A view of rows 3 to 6 with two more on the host, attached again.
    fn reattached() -> View {
        let mut view = root();
        view.apply(&sent(newest(5, 4, &[(5, "five"), (6, "six")])));
        ask(&mut view).unwrap();
        view.apply(&history(9, 0, true, 2, &[(3, "three"), (4, "four")]));
        view.attached_again(1);
        assert_eq!(texts(&view), ["three", "four", "five", "six"]);
        assert!(!view.paged);
        view
    }

    #[test]
    fn a_view_attached_again_keeps_its_older_rows_and_reads_on_from_there() {
        let mut view = reattached();
        assert_eq!(
            changes(view.apply(&sent(newest(6, 5, &[(6, "six"), (7, "seven")])))),
            changed(&[(6, "six")], &[6, 7])
        );
        assert_eq!(texts(&view), ["three", "four", "five", "six", "seven"]);
        assert_eq!(view.older_rows(), 2);
        // Request numbers start over with the connection.
        assert_eq!(ask(&mut view).as_deref(), Some("older"));
        assert_eq!(
            changes(view.apply(&history(1, 0, true, 1, &[(2, "two")]))),
            changed(&[], &[2])
        );
        // The host took the cursor, so a failure does not go back to its page.
        ask(&mut view).unwrap();
        view.older_failed(Some(2));
        assert_eq!(ask(&mut view).as_deref(), Some("older"));
        view.apply(&history(3, 0, true, 0, &[(1, "one")]));
        assert_eq!((view.has_older(), view.rows().count()), (false, 7));

        // Nothing is left to read when every older row is held.
        view.attached_again(1);
        view.apply(&sent(newest(6, 5, &[(6, "six"), (7, "seven")])));
        assert_eq!((view.has_older(), view.rows().count()), (false, 7));
    }

    #[test]
    fn a_view_attached_again_reads_on_past_its_rows_when_its_cursor_expired() {
        let expired = || {
            let mut view = reattached();
            view.apply(&sent(newest(6, 5, &[(6, "six"), (7, "seven")])));
            assert_eq!(ask(&mut view).as_deref(), Some("older"));
            view.older_failed(Some(1));
            assert_eq!(ask(&mut view).as_deref(), Some("before 6"));
            view
        };
        let mut view = expired();
        for (id, rows, new, older) in [
            (2, &[(4, "four"), (5, "five")][..], &[][..], 2),
            (3, &[(2, "two"), (3, "three")], &[2], 1),
            (4, &[(1, "one")], &[1], 0),
        ] {
            let left = rows[0].0 - 1;
            assert_eq!(
                changes(view.apply(&history(id, 0, true, left, rows))),
                changed(&[], new)
            );
            assert_eq!((view.has_older(), view.older_rows()), (older > 0, older));
            assert_eq!(ask(&mut view).is_some(), older > 0);
        }
        assert_eq!(view.rows().count(), 7);

        // The host pruned rows 1 and 2: the row it still has is held.
        let mut view = expired();
        view.apply(&history(2, 0, true, 1, &[(4, "four"), (5, "five")]));
        assert_eq!((view.has_older(), view.older_rows()), (false, 0));
    }

    #[test]
    fn a_view_attached_again_drops_the_rows_its_first_page_does_not_reach() {
        let far = || sent(newest(6, 19, &[(20, "twenty")]));
        for joined_first in [false, true] {
            let mut view = reattached();
            if joined_first {
                view.apply(&sent(newest(6, 5, &[(6, "six"), (7, "seven")])));
            }
            view.apply(&far());
            assert_eq!(texts(&view), ["twenty"]);
            // No request reads on from a page that is gone.
            for id in 1..3 {
                assert_eq!(ask(&mut view).as_deref(), Some("before 20"));
                view.older_failed(Some(id));
            }
        }
    }

    #[test]
    fn nothing_under_way_when_a_view_is_attached_again_holds_it_up() {
        let gap = stream(1 << 63, 9, "x");
        let admitted = SessionObservation::TurnLifecycle(TurnLifecycle {
            turn_id: "a".into(),
            phase: TurnPhase::Admitted,
            model_error_kind: None,
            http_status: None,
            usage_limit: None,
        });
        let busy = |busy| v14::Observation::unchanged(SessionObservation::SetBusy(busy)).unwrap();
        for resync in [
            Resync::Asked,
            Resync::Answered,
            Resync::Snapshot,
            Resync::Failed,
            Resync::Unreadable,
        ] {
            let mut view = root();
            view.apply(&sent(newest(5, 4, &[(5, "five")])));
            view.apply(&event(
                1,
                v14::Observation::unchanged(admitted.clone()).unwrap(),
            ));
            view.apply(&event(2, busy(true)));
            ask(&mut view).unwrap();
            view.apply(&history(7, 0, false, 2, &[(3, "three")]));
            view.apply(&page(1, 0, false, &[(5, "half")]));
            view.resync = resync;
            view.outdated = true;

            view.attached_again(1);
            assert!(!view.loading_older() && !view.outdated());
            assert_eq!(view.resync_pause(), None);
            // The turn ended while the client was away.
            assert_eq!((view.running_turn(), view.busy), (None, None));
            // What is left of the old page does not complete a new one.
            view.apply(&page(1, 1, true, &[(6, "half")]));
            assert_eq!(texts(&view), ["five"]);
            view.attached_again(1);
            view.apply(&sent(newest(6, 4, &[(5, "five")])));
            view.apply(&event(1, busy(false)));
            assert!(view.idle());
            assert_eq!(view.apply(&gap), Effect::Resync);
            ask(&mut view).unwrap();
            view.apply(&history(1, 0, true, 3, &[(4, "four")]));
            assert_eq!(texts(&view), ["four", "five"]);
        }
    }

    #[test]
    fn what_the_old_attachment_still_sends_changes_nothing() {
        let mut view = root();
        view.apply(&sent(newest(5, 4, &[(5, "five")])));
        view.attached_again(2);
        ask(&mut view).unwrap();
        let busy = v14::Observation::unchanged(SessionObservation::SetBusy(true)).unwrap();
        let detached = serde_json::json!({"frame":"detached","attachment":1});
        for old in [
            sent(newest(9, 0, &[(9, "nine")])),
            history(3, 0, true, 0, &[(4, "four")]),
            stream(5, 4, "!"),
            event(1, busy),
            serde_json::from_value(detached).unwrap(),
        ] {
            assert_eq!(view.apply(&old), Effect::Ignored);
        }
        for kind in ["snapshot", "history_page"] {
            assert!(!view.skipped(&skipped(Some(kind), Some(1), None)));
        }
        assert_eq!((texts(&view), view.busy), (vec!["five".into()], None));
        assert!(view.loading_older() && !view.paged && !view.outdated());
        view.apply(&page(2, 0, true, &[(5, "five!")]));
        assert_eq!(texts(&view), ["five!"]);
    }

    #[test]
    fn a_page_on_its_way_is_dropped_once_the_host_pruned_its_rows() {
        let mut view = root();
        view.apply(&sent(newest(5, 2, &[(3, "three"), (4, "four")])));
        ask(&mut view).unwrap();
        // The host pruned rows 1 and 2: nothing is left before row 3.
        view.apply(&sent(newest(6, 1, &[(4, "four"), (5, "five")])));
        assert!(!view.has_older());
        view.apply(&history(9, 0, true, 1, &[(2, "two")]));
        assert_eq!(texts(&view), ["three", "four", "five"]);
        assert_eq!((view.has_older(), view.older_rows()), (false, 0));
        assert!(!view.loading_older());
    }

    #[test]
    fn rows_missed_behind_pruned_ones_leave_no_hole() {
        let mut view = root();
        view.apply(&sent(newest(
            5,
            2,
            &[(3, "a"), (4, "b"), (5, "c"), (6, "d")],
        )));
        // Row 7 never came and the host pruned one row: 6 rows precede row 8
        // on both sides.
        view.apply(&sent(newest(6, 6, &[(8, "eight")])));
        assert_eq!(texts(&view), ["eight"]);
        assert_eq!((view.has_older(), view.older_rows()), (true, 6));
    }

    #[test]
    fn older_rows_go_when_the_host_has_none_or_holds_only_live_rows() {
        let live = 1 << 63;
        let held = || {
            let mut view = root();
            view.apply(&sent(newest(5, 2, &[(3, "three"), (4, "four")])));
            view
        };
        // The page reaches into the rows held, but nothing precedes it.
        let mut view = held();
        assert_eq!(
            changes(view.apply(&sent(newest(6, 0, &[(4, "four")])))),
            changed(&[(3, "three"), (4, "four")], &[4])
        );
        assert_eq!(texts(&view), ["four"]);
        // Only a live row: it joins no committed one.
        let mut view = held();
        view.apply(&sent(newest(6, 2, &[(4, "four"), (live, "li")])));
        view.apply(&sent(newest(7, 2, &[(live, "live")])));
        assert_eq!(texts(&view), ["live"]);
        assert_eq!(view.older_rows(), 2);
    }

    #[test]
    fn a_patch_names_its_rows_in_transcript_order() {
        let mut view = root();
        view.apply(&sent(newest(
            5,
            0,
            &[(1, "a"), (2, "b"), (3, "c"), (4, "d")],
        )));
        let patch = SessionObservation::TranscriptPatch(TranscriptPatch {
            scope: TranscriptScope::Root,
            from_revision: 5,
            to_revision: 6,
            upserts: [9, 4, 7]
                .map(|anchor| TranscriptItem {
                    key: key(anchor),
                    row: TranscriptRow::assistant("new"),
                })
                .into(),
            deletes: vec![key(3), key(1)],
        });
        let patch = event(1, v14::Observation::unchanged(patch).unwrap());
        assert_eq!(
            changes(view.apply(&patch)),
            changed(&[(1, "a"), (3, "c"), (4, "d")], &[4, 7, 9])
        );
        assert_eq!(texts(&view), ["b", "new", "new", "new"]);
    }

    #[test]
    fn lengths_no_host_has_do_not_overflow() {
        let max = u64::MAX;
        for omitted in [max, max - 4] {
            let mut view = root();
            let mut page = newest(1, max, &[(1 << 63, "abc")]);
            page.items[0].truncated_bytes = Some(omitted);
            view.apply(&sent(page));
            for (offset, end) in [(max, max), (max - 1, max), (0, max)] {
                let mut delta = stream(1 << 63, 0, "defg");
                if let HostFrame::Draft(frame) = &mut delta
                    && let HostFrameV14::Event { observation, .. } = &mut **frame
                    && let v14::Observation::Draft(ObservationV14::TranscriptStream(text)) =
                        &mut **observation
                {
                    (text.offset, text.end) = (offset, end);
                }
                view.apply(&delta);
                assert_eq!(texts(&view), ["abc"]);
            }
        }
        let mut view = root();
        view.apply(&sent(newest(1, max, &[(1, "one"), (2, "two")])));
        view.apply(&sent(newest(2, max, &[(2, "two")])));
        assert_eq!(texts(&view), ["one", "two"]);
        assert_eq!(view.older_rows(), max - 1);
    }

    #[test]
    fn a_queue_tells_how_many_images_a_message_has() {
        let mut view = root();
        let queue = SessionObservation::QueueSnapshot {
            items: vec![
                serde_json::from_value(serde_json::json!({"id": "one", "revision": 1,
                    "rejected": false, "text": "look", "images": ["a.png", "b.png"]}))
                .unwrap(),
            ],
            drain: QueueDrainState::LiveAutoDrain,
        };
        let queue = event(1, v14::Observation::unchanged(queue).unwrap());
        assert_eq!(view.apply(&queue), Effect::Applied(Change::Queue));
        assert_eq!(view.queue.unwrap().0[0].image_count, 2);
    }

    #[test]
    fn what_the_host_keeps_before_the_first_row_is_told_without_asking() {
        let mut view = root();
        assert_eq!((view.has_older(), view.older_rows()), (false, 0));
        view.apply(&sent(newest(5, 4, &[(5, "five")])));
        assert_eq!((view.has_older(), view.older_rows()), (true, 4));
        assert!(!view.loading_older());
        ask(&mut view).unwrap();
        view.apply(&history(9, 0, true, 0, &[(4, "four")]));
        assert_eq!((view.has_older(), view.older_rows()), (false, 0));
    }

    #[test]
    fn a_view_says_that_its_attachment_ended_and_why() {
        let ended = |attachment: u64| {
            let node = serde_json::json!({"tree_id":"t2","agent_id":"t2"});
            [
                serde_json::json!({"frame":"detached","attachment":attachment}),
                serde_json::json!({"frame":"moved","attachment":attachment,"node":node}),
                serde_json::json!({"frame":"resync_required","attachment":attachment}),
            ]
            .map(|frame| root().apply(&serde_json::from_value(frame).unwrap()))
        };
        let node = NodeAddress {
            tree_id: "t2".into(),
            agent_id: "t2".into(),
        };
        let why = [Ended::Detached, Ended::Moved(node), Ended::ResyncRequired];
        assert_eq!(ended(1), why.map(Effect::Ended));
        assert_eq!(ended(2), [(); 3].map(|()| Effect::Ignored));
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

    #[test]
    fn a_sub_agents_live_row_starts_with_its_text_and_again_after_a_snapshot() {
        let live = RowKey::new(1 << 63, Lane::Runtime, 0);
        let text = |agent: &str, offset, text: &str| {
            let stream = AgentTranscriptStream {
                agent: agent.into(),
                row: live,
                offset,
                end: offset + text.len() as u64,
                text: text.into(),
            };
            let stream = ObservationV14::AgentTranscriptStream(stream);
            event(1, v14::Observation::Draft(stream))
        };
        let snapshot = |revision| {
            let mut page = newest(revision, 0, &[(1, "one")]);
            page.scope = TranscriptScope::Agent("c1".into());
            sent(page)
        };
        let mut view = View::beside(1, root().node, "c1".into());
        // The first page is still to come, and the text again after it.
        assert_eq!(view.apply(&text("c1", 0, "wri")), Effect::Ignored);
        view.apply(&snapshot(1));
        assert_eq!(view.apply(&text("c2", 0, "other")), Effect::Ignored);
        assert_eq!(view.apply(&text("c1", 3, "ting")), Effect::Resync);
        view.resync_answered(true);
        view.apply(&snapshot(2));
        view.apply(&text("c1", 0, "wri"));
        assert_eq!(
            view.apply(&text("c1", 3, "ting")),
            Effect::Applied(Change::Text(live))
        );
        assert_eq!(texts(&view), ["one", "writing"]);
        assert_eq!(root().apply(&text("c1", 0, "wri")), Effect::Ignored);
        // The patch that stores the text drops its live row.
        let stored = TranscriptPatch {
            scope: TranscriptScope::Agent("c1".into()),
            from_revision: 2,
            to_revision: 3,
            upserts: vec![TranscriptItem {
                key: key(2),
                row: TranscriptRow::assistant("writing"),
            }],
            deletes: vec![live],
        };
        view.apply(&event(1, stored.into()));
        assert_eq!(texts(&view), ["one", "writing"]);
        view.apply(&text("c1", 0, "mo"));
        view.apply(&snapshot(4));
        assert_eq!(texts(&view), ["one"]);
    }

    #[test]
    fn a_view_beside_the_root_follows_only_its_agent_and_asks_by_its_name() {
        let agent = || TranscriptScope::Agent("c1".into());
        let mut view = View::beside(1, root().node, "c1".into());
        let mut first = newest(5, 1, &[(5, "five")]);
        view.apply(&sent(first.clone()));
        assert!(!view.paged, "the page is the root's");
        first.scope = agent();
        view.apply(&sent(first));
        view.apply(&patch(agent(), (5, 6), &[(6, "six")]));
        // What else the attachment says is of the root.
        let busy = v14::Observation::unchanged(SessionObservation::SetBusy(true)).unwrap();
        for other in [
            patch(TranscriptScope::Root, (6, 7), &[(7, "root")]),
            stream(6, 3, " more"),
            event(1, busy),
        ] {
            assert_eq!(view.apply(&other), Effect::Ignored);
        }
        assert_eq!(texts(&view), ["five", "six"]);
        assert_eq!(view.busy, None);

        // Its name stays when the root is attached again.
        for attachment in [1, 3] {
            let ops = [view.older().unwrap(), view.resync().unwrap()];
            assert_eq!(
                ops.map(|op| serde_json::to_value(op).unwrap()),
                [
                    serde_json::json!({"op": "agent_history", "attachment": attachment,
                        "agent": "c1", "cursor": "before 5"}),
                    serde_json::json!({"op": "intent", "attachment": attachment, "blobs": [],
                        "intent": {"kind": "resync_transcript",
                            "body": {"scope": {"agent": "c1"}}}}),
                ]
            );
            view.attached_again(3);
        }
    }
}
