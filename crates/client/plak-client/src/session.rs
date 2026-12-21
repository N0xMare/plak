//! Sessions over a [`Connection`]: the directory, a transcript view built
//! from snapshot pages and patches, prompts, and waiting for a prompt's turn
//! to end.

use std::collections::{BTreeMap, HashSet};
use std::ops::Bound::{Excluded, Unbounded};
use std::time::Duration;

use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::{Draft, DraftImage, SessionIntent};
use plakd_wire_types::observation::{QueueDrainState, QueueItem, TurnLifecycle, TurnPhase};
use plakd_wire_types::v14::{
    self, HistoryCursor, HostFrame, HostFrameV14, ObservationV14, OpV14, SessionRow,
    TranscriptStream,
};
use plakd_wire_types::views::TreeView;
use plakd_wire_types::views::transcript::{
    Lane, NoticeTone, RowKey, TranscriptRow, TranscriptScope,
};
use plakd_wire_types::wire::{self, ClientDraftId, NodeAddress};
use tokio::time::Instant;

use crate::{Answer, Connection, Error, Result};

/// How long an attach may take to deliver its first page.
const ATTACH_WAIT: Duration = Duration::from_secs(45);
/// How many connections one reconnect tries before it gives up; the count
/// starts again after every successful attach.
const RECONNECT_ATTEMPTS: u32 = 8;
/// The longest pause between two reconnect attempts.
const RECONNECT_PAUSE: Duration = Duration::from_secs(15);
/// Rows at or past this anchor are the host's live row, never committed.
const LIVE_ANCHOR: u64 = 1 << 63;
/// The lead of the host's notice for a prompt the session refused.
const NOT_ADMITTED: &str = "prompt was not admitted";
/// The lead of the host's notice for a prompt withdrawn before it started.
const WITHDRAWN: &str = "prompt was withdrawn before it started";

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

/// The attachment a frame ended, and why: `detached`, `moved` or
/// `resync_required`.
fn ended(frame: &HostFrame) -> Option<(u64, &'static str)> {
    let HostFrame::Shared(shared) = frame else {
        return None;
    };
    match shared.as_inner() {
        wire::HostFrame::Detached { attachment } => Some((*attachment, "detached")),
        wire::HostFrame::Moved { attachment, .. } => Some((*attachment, "moved")),
        wire::HostFrame::ResyncRequired { attachment } => Some((*attachment, "resync_required")),
        _ => None,
    }
}

/// One transcript row in a view.
#[derive(Clone, Debug)]
pub struct Row {
    pub key: RowKey,
    pub row: TranscriptRow,
    /// Body bytes the page omitted; [`Connection::whole`] reads them.
    pub truncated: Option<u64>,
}

impl Row {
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
}

/// One attachment's transcript and state, as its frames left them.
#[derive(Debug)]
pub struct View {
    pub attachment: u64,
    /// The node attached.
    pub node: NodeAddress,
    scope: TranscriptScope,
    rows: BTreeMap<RowKey, Row>,
    parts: Option<Vec<Row>>,
    has_older: bool,
    older_cursor: Option<HistoryCursor>,
    /// Whether a first page has been assembled.
    paged: bool,
    /// The latest `set_busy`.
    pub busy: Option<bool>,
    /// The turn the host last reported admitted and not yet ended.
    turn: Option<String>,
    /// The latest queue snapshot.
    pub queue: Option<(Vec<QueueItem>, QueueDrainState)>,
    /// The recorded usage of the attached agent and those below it.
    pub session_usage: Option<v14::SessionUsageView>,
    /// While the turn's model request waits for a slot in its account's
    /// request budget: the budget's label, empty when the host names none.
    pub queued: Option<String>,
}

impl View {
    fn new(attachment: u64, node: NodeAddress) -> Self {
        Self {
            attachment,
            node,
            scope: TranscriptScope::Root,
            rows: BTreeMap::new(),
            parts: None,
            has_older: false,
            older_cursor: None,
            paged: false,
            busy: None,
            turn: None,
            queue: None,
            session_usage: None,
            queued: None,
        }
    }

    /// Applies one frame of this attachment; other frames are ignored.
    #[cfg(test)]
    fn apply(&mut self, frame: &HostFrame) {
        self.apply_mode(frame, false);
    }

    fn apply_mode(&mut self, frame: &HostFrame, preserve: bool) {
        if let HostFrame::Draft(draft) = frame
            && let HostFrameV14::Snapshot(page) = &**draft
        {
            if page.attachment != self.attachment {
                return;
            }
            // A child attachment pages its agent scope; the first part names it.
            if page.part == 0 {
                self.scope = page.scope.clone();
                self.parts = Some(Vec::new());
            } else if page.scope != self.scope {
                return;
            }
            if let Some(parts) = &mut self.parts {
                parts.extend(page.items.iter().map(|item| Row {
                    key: item.key,
                    row: item.row.0.clone(),
                    truncated: item.truncated_bytes,
                }));
            }
            if page.last
                && let Some(parts) = self.parts.take()
            {
                if preserve {
                    let first = parts
                        .first()
                        .map_or_else(|| RowKey::new(LIVE_ANCHOR, Lane::Runtime, 0), |row| row.key);
                    self.rows.split_off(&first);
                } else {
                    self.rows.clear();
                }
                self.rows
                    .extend(parts.into_iter().map(|row| (row.key, row)));
                self.has_older = page.has_older;
                self.older_cursor.clone_from(&page.older_cursor);
                self.paged = true;
            }
            return;
        }
        let Some((attachment, observed)) = seen(frame) else {
            return;
        };
        if attachment != self.attachment {
            return;
        }
        match observed {
            Seen::Session(SessionObservation::TranscriptPatch(patch))
                if patch.scope == self.scope =>
            {
                for key in &patch.deletes {
                    self.rows.remove(key);
                }
                for item in &patch.upserts {
                    self.rows.insert(
                        item.key,
                        Row {
                            key: item.key,
                            row: item.row.clone(),
                            truncated: None,
                        },
                    );
                }
            }
            Seen::Stream(stream) => {
                self.queued = None;
                self.append(stream);
            }
            Seen::Usage(usage) => self.session_usage = Some(usage.clone()),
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
            _ => {}
        }
    }

    /// Live text: only the suffix past the bytes already held is appended.
    fn append(&mut self, stream: &TranscriptStream) {
        let Some(row) = self.rows.get_mut(&stream.row) else {
            return;
        };
        let text = match &mut row.row {
            TranscriptRow::Assistant { text } => text,
            TranscriptRow::Thinking(thinking) => &mut thinking.text,
            _ => return,
        };
        let have = text.len() as u64;
        if stream.offset <= have && stream.end > have {
            let skip = usize::try_from(have - stream.offset).unwrap_or(usize::MAX);
            if let Some(suffix) = stream.text.get(skip..) {
                text.push_str(suffix);
            }
        }
    }

    /// Every row, in transcript order.
    pub fn rows(&self) -> impl Iterator<Item = &Row> {
        self.rows.values()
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

    /// How an idle session's last turn ended. An attach never replays the
    /// last terminal: the rows tell how the last turn ended, where they show
    /// it.
    pub fn last_turn(&self) -> Finished {
        let start = self.last_prompt();
        Finished {
            outcome: Outcome::read(&self.turn(start)),
            start,
            reconnected: false,
        }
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

    /// The newest committed key: what a later row is compared against.
    fn committed_end(&self) -> Option<RowKey> {
        self.rows
            .range(..RowKey::new(LIVE_ANCHOR, Lane::Runtime, 0))
            .next_back()
            .map(|(key, _)| *key)
    }

    /// Committed rows after `end`.
    fn after(&self, end: Option<RowKey>) -> impl Iterator<Item = &Row> {
        let range = match end {
            Some(end) => self.rows.range((Excluded(end), Unbounded)),
            None => self.rows.range(..),
        };
        range
            .map(|(_, row)| row)
            .filter(|row| row.key.anchor < LIVE_ANCHOR)
    }
}

/// The last assistant prose of `rows`.
pub fn answer_row<'a>(rows: &[&'a Row]) -> Option<&'a Row> {
    rows.iter()
        .rev()
        .copied()
        .find(|row| matches!(row.row, TranscriptRow::Assistant { .. }))
}

/// A turn's phase as its rows show it: an interrupted row, an error notice,
/// a refusal notice, else completed.
pub fn read_phase(rows: &[&Row]) -> TurnPhase {
    let mut phase = TurnPhase::Completed;
    for row in rows {
        match &row.row {
            TranscriptRow::Interrupted => return TurnPhase::Cancelled,
            TranscriptRow::Notice(notice) if notice.text.starts_with(NOT_ADMITTED) => {
                phase = TurnPhase::Refused;
            }
            TranscriptRow::Notice(notice) if notice.tone == NoticeTone::Error => {
                phase = TurnPhase::Failed;
            }
            _ => {}
        }
    }
    phase
}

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

/// What a wait for a sent prompt waits for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Until {
    /// The prompt's turn admitted, or the prompt refused.
    Admitted,
    /// The prompt's turn ended, or the prompt refused.
    Ended,
}

/// How a wait ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Outcome {
    /// The prompt is admitted: queued, steering, or its turn runs.
    Admitted,
    /// The turn ended. `seen` says whether the host's terminal lifecycle
    /// was observed; otherwise `phase` is what the rows show.
    Ended {
        phase: TurnPhase,
        model_error_kind: Option<String>,
        seen: bool,
    },
    /// The session refused the prompt before a turn started.
    Rejected(String),
    /// The prompt was withdrawn before it started.
    Withdrawn,
    /// The deadline passed first.
    Deadline,
}

impl Outcome {
    fn seen(lifecycle: &TurnLifecycle) -> Self {
        Self::Ended {
            phase: lifecycle.phase,
            model_error_kind: lifecycle.model_error_kind.clone(),
            seen: true,
        }
    }

    fn read(rows: &[&Row]) -> Self {
        Self::Ended {
            phase: read_phase(rows),
            model_error_kind: None,
            seen: false,
        }
    }
}

/// A finished wait: how it ended and where the turn's rows start.
#[derive(Clone, Debug)]
pub struct Finished {
    pub outcome: Outcome,
    /// The prompt row the turn began with, when the view holds it.
    pub start: Option<RowKey>,
    /// Whether the wait opened a new connection.
    pub reconnected: bool,
}

/// What an ended turn left: its rows and its answer read whole.
pub struct Settled {
    pub rows: Vec<Row>,
    pub text: Option<String>,
    /// Why the answer could not be read, when it could not.
    pub unread: Option<String>,
}

/// A prompt the host accepted, and what tells its turn apart.
#[derive(Clone, Debug)]
pub struct Sent {
    mode: Mode,
    text: String,
    images: usize,
    client_id: ClientDraftId,
    /// The newest committed row when it was sent.
    end: Option<RowKey>,
    /// The turn running when it was sent.
    running: Option<String>,
}

/// Whether `row` is the row the host builds for prompt `text` with
/// `images` images: the text, then one `[image: …]` line per image. A row
/// the page cut must be a prefix of it.
fn is_prompt(row: &Row, text: &str, images: usize) -> bool {
    let (TranscriptRow::User { text: body, .. } | TranscriptRow::Steer { text: body, .. }) =
        &row.row
    else {
        return false;
    };
    if row.truncated.is_some() {
        return text.starts_with(body.as_str());
    }
    let mut body = body.as_str();
    for _ in 0..images {
        let (head, line) = body.rsplit_once('\n').unwrap_or(("", body));
        if !(line.starts_with("[image: ") && line.ends_with(']')) {
            return false;
        }
        body = head;
    }
    body.trim() == text.trim()
}

/// The state of one wait: which turn is the prompt's, and when it ended.
/// A prompt never starts more than one turn and is never sent again.
#[derive(Debug)]
pub(crate) struct Tracker {
    /// The prompt waited on; `None` waits for the session to go idle.
    sent: Option<Sent>,
    /// The prompt's row, once the view holds it.
    row: Option<RowKey>,
    /// The prompt's turn, once known.
    ours: Option<String>,
    /// Turns admitted before the prompt's row appeared.
    before: HashSet<String>,
    /// An idle wait has seen the session busy.
    busy_seen: bool,
    /// An idle wait's latest terminal.
    last: Option<TurnLifecycle>,
}

impl Tracker {
    pub(crate) fn new(sent: Option<Sent>) -> Self {
        let ours = sent
            .as_ref()
            .filter(|sent| sent.mode == Mode::Steer)
            .and_then(|sent| sent.running.clone());
        Self {
            sent,
            row: None,
            ours,
            before: HashSet::new(),
            busy_seen: false,
            last: None,
        }
    }

    fn finished(&self, outcome: Outcome) -> Finished {
        Finished {
            outcome,
            start: self.row,
            reconnected: false,
        }
    }

    /// Looks for the prompt's row and, before it, a refusal notice.
    fn rows(&mut self, view: &View) -> Option<Outcome> {
        let sent = self.sent.as_ref()?;
        if self.row.is_none() {
            self.row = view
                .after(sent.end)
                .find(|row| is_prompt(row, &sent.text, sent.images))
                .map(|row| row.key);
        }
        if self.row.is_some() {
            return None;
        }
        view.after(sent.end).find_map(|row| match &row.row {
            TranscriptRow::Notice(notice) if notice.text.starts_with(NOT_ADMITTED) => {
                Some(Outcome::Rejected(notice.text.clone()))
            }
            TranscriptRow::Notice(notice) if notice.text.starts_with(WITHDRAWN) => {
                Some(Outcome::Withdrawn)
            }
            _ => None,
        })
    }

    /// Takes one lifecycle of the view's attachment.
    fn lifecycle(&mut self, lifecycle: &TurnLifecycle, until: Until) -> Option<Outcome> {
        let turn = &lifecycle.turn_id;
        let Some(sent) = &self.sent else {
            self.busy_seen = true;
            if lifecycle.phase != TurnPhase::Admitted {
                self.last = Some(lifecycle.clone());
            }
            return None;
        };
        let new = sent.running.as_ref() != Some(turn) && !self.before.contains(turn);
        if lifecycle.phase == TurnPhase::Admitted {
            if self.ours.is_none() && new {
                // A follow-up's turn is the one that starts with its row.
                if sent.mode == Mode::FollowUp && self.row.is_none() {
                    self.before.insert(turn.clone());
                } else {
                    self.ours = Some(turn.clone());
                }
            }
            return (until == Until::Admitted && self.ours.as_ref() == Some(turn))
                .then_some(Outcome::Admitted);
        }
        let ours = match &self.ours {
            Some(ours) => ours == turn,
            // A turn that started and ended between two reads has no
            // admission of its own.
            None => new && (sent.mode == Mode::Prompt || self.row.is_some()),
        };
        ours.then(|| Outcome::seen(lifecycle))
    }

    /// Takes one frame's observation after the view applied it.
    pub(crate) fn step(
        &mut self,
        view: &View,
        observed: Option<&SessionObservation>,
        until: Until,
    ) -> Option<Finished> {
        if let Some(outcome) = self.rows(view) {
            return Some(self.finished(outcome));
        }
        let outcome = match observed {
            Some(SessionObservation::TurnLifecycle(lifecycle)) => self.lifecycle(lifecycle, until),
            Some(SessionObservation::SetBusy(true)) => {
                self.busy_seen = true;
                None
            }
            Some(SessionObservation::SetBusy(false)) => self.idle(view),
            // An idle session's drain was held. A queue that empties while
            // idle is being dispatched: its turn starts next.
            Some(SessionObservation::QueueSnapshot {
                drain: QueueDrainState::RestoredPaused,
                ..
            }) if view.busy == Some(false) => self.idle(view),
            _ => None,
        };
        if self.sent.is_none() && outcome.is_some() {
            self.row = view.last_prompt();
        }
        let outcome = outcome.or_else(|| self.admitted(view, until));
        outcome.map(|outcome| self.finished(outcome))
    }

    /// The session went idle without the terminal this wait needs. An idle
    /// wait goes on while the queue drains: the next turn is about to start.
    fn idle(&self, view: &View) -> Option<Outcome> {
        match &self.sent {
            None if self.busy_seen && !view.draining() => Some(self.last.as_ref().map_or_else(
                || Outcome::read(&view.turn(view.last_prompt())),
                Outcome::seen,
            )),
            // The prompt's turn ran: read how it ended from its rows.
            Some(_) if self.row.is_some() => Some(Outcome::read(&view.turn(self.row))),
            _ => None,
        }
    }

    /// Admission that shows only in the view: the prompt's row, or a
    /// follow-up in the queue.
    fn admitted(&self, view: &View, until: Until) -> Option<Outcome> {
        let sent = self.sent.as_ref().filter(|_| until == Until::Admitted)?;
        let queued = sent.mode == Mode::FollowUp
            && view.queue.as_ref().is_some_and(|(items, _)| {
                let id = sent.client_id.to_string();
                items.iter().any(|item| !item.rejected && item.id == id)
            });
        (self.row.is_some() || queued).then_some(Outcome::Admitted)
    }

    /// Takes a fresh attach after a reconnect: its running turn and its
    /// busy state stand in for the frames the old connection lost.
    pub(crate) fn resume(&mut self, view: &View, until: Until) -> Option<Finished> {
        if let Some(turn) = &view.turn {
            let admitted = TurnLifecycle {
                turn_id: turn.clone(),
                phase: TurnPhase::Admitted,
                model_error_kind: None,
                http_status: None,
                usage_limit: None,
            };
            let observed = SessionObservation::TurnLifecycle(admitted);
            if let Some(finished) = self.step(view, Some(&observed), until) {
                return Some(finished);
            }
        }
        let observed = view.busy.map(SessionObservation::SetBusy);
        if self.sent.is_none() && view.busy == Some(false) {
            self.busy_seen = true;
        }
        self.step(view, observed.as_ref(), until)
    }
}

/// The settings of a new session.
#[derive(Clone, Debug)]
pub struct NewSession {
    pub request_id: String,
    pub runner: wire::RunnerLabel,
    pub workspace: String,
    pub profile: Option<String>,
    pub template: Option<String>,
    pub model: Option<wire::CreationModel>,
    pub accounts: Vec<wire::AccountChoice>,
}

impl Connection {
    /// The session directory, most recently active first.
    pub async fn sessions(&mut self, include_archived: bool) -> Result<Vec<SessionRow>> {
        match self
            .call(wire::Op::ListSessions {
                workspace: None,
                runner: None,
                include_archived,
            })
            .await?
        {
            Answer::V14(v14::AnswerV14::Sessions { rows }) => Ok(rows),
            other => Err(unexpected("list_sessions", &other)),
        }
    }

    /// Starts watching the directory; returns the watch's attachment.
    pub async fn watch(&mut self, include_archived: bool) -> Result<u64> {
        match self
            .call(wire::Op::WatchSessions { include_archived })
            .await?
        {
            Answer::Wire(wire::Answer::Watching { attachment }) => Ok(attachment),
            other => Err(unexpected("watch_sessions", &other)),
        }
    }

    /// The session `arg` names: a full ID, a unique prefix of one, or
    /// `@last` for the most recently active unarchived session. The
    /// directory has one-second resolution; a tie goes to the later created.
    pub async fn resolve(&mut self, arg: &str) -> Result<SessionRow> {
        if arg.trim().is_empty() {
            return Err(Error::Config("SESSION cannot be blank".into()));
        }
        if arg == "@last" {
            return self
                .sessions(false)
                .await?
                .into_iter()
                .max_by_key(|row| (row.updated_at, row.created_at))
                .ok_or_else(|| Error::Config("there is no session".into()));
        }
        if arg.len() == 36
            && arg.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => b.is_ascii_hexdigit(),
            })
        {
            match self
                .request(v14::Op::Draft(OpV14::SessionLookup {
                    session: arg.into(),
                }))
                .await
            {
                Ok(Answer::V14(v14::AnswerV14::Sessions { rows })) => {
                    return rows
                        .into_iter()
                        .find(|row| row.session == arg)
                        .ok_or_else(|| Error::Config(format!("no session matches {arg}")));
                }
                Ok(other) => return Err(unexpected("session_lookup", &other)),
                Err(Error::Refused(crate::Refusal(v14::RequestRefusal::Shared(reason))))
                    if matches!(reason.as_inner(), wire::RequestRefusal::UnknownSession) =>
                {
                    return Err(Error::Config(format!("no session matches {arg}")));
                }
                Err(Error::Refused(crate::Refusal(v14::RequestRefusal::Shared(reason))))
                    if matches!(reason.as_inner(), wire::RequestRefusal::Unsupported { .. }) => {}
                // Early v14 hosts close on unknown operations. Retry only
                // this read, once, using the original directory operation.
                Err(Error::Closed(reason)) if reason == "1008 bad wire frame" => {
                    *self = Self::open(self.host(), self.binary_id()).await?;
                }
                Err(error) => return Err(error),
            }
        }
        let mut matches: Vec<SessionRow> = self
            .sessions(true)
            .await?
            .into_iter()
            .filter(|row| row.session.starts_with(arg))
            .collect();
        if let Some(exact) = matches.iter().position(|row| row.session == arg) {
            return Ok(matches.swap_remove(exact));
        }
        match matches.len() {
            1 => Ok(matches.remove(0)),
            0 => Err(Error::Config(format!("no session matches {arg}"))),
            n => Err(Error::Config(format!(
                "{n} sessions match {arg}; give more of the ID"
            ))),
        }
    }

    /// The machines, profiles, templates and accounts a new session can use.
    pub async fn options(&mut self) -> Result<v14::SessionOptions> {
        match self
            .call(wire::Op::SessionOptions { workspace: None })
            .await?
        {
            Answer::V14(v14::AnswerV14::Options { options }) => Ok(*options),
            other => Err(unexpected("session_options", &other)),
        }
    }

    /// The paired runner `name` (or alias) as `session_options` names it.
    pub async fn runner(&mut self, name: &str) -> Result<wire::RunnerLabel> {
        self.options()
            .await?
            .runners
            .into_iter()
            .find(|row| {
                row.runner.name == name
                    || row.runner.runner_id == name
                    || row.aliases.iter().any(|alias| alias == name)
            })
            .map(|row| row.runner)
            .ok_or_else(|| Error::Config(format!("no paired machine named {name}")))
    }

    /// Creates a session; a repeat with the same request ID answers the
    /// session it created. Returns its ID and root node.
    pub async fn create(&mut self, new: NewSession) -> Result<(String, NodeAddress)> {
        match self
            .call(wire::Op::NewSession {
                runner: new.runner,
                workspace: new.workspace,
                profile: new.profile,
                template: new.template,
                model: new.model,
                request_id: new.request_id,
                accounts: new.accounts,
            })
            .await?
        {
            Answer::Wire(wire::Answer::Created { session, node, .. }) => Ok((session, node)),
            other => Err(unexpected("new_session", &other)),
        }
    }

    /// Attaches `node` and waits for its first page and busy state.
    pub async fn attach(&mut self, node: &NodeAddress) -> Result<View> {
        let attachment = match self
            .request(v14::Op::Draft(OpV14::Attach {
                node: node.clone(),
                retained: None,
            }))
            .await?
        {
            Answer::V14(v14::AnswerV14::Attached { attachment, .. }) => attachment,
            other => return Err(unexpected("attach", &other)),
        };
        let mut view = View::new(attachment, node.clone());
        let deadline = Instant::now() + ATTACH_WAIT;
        while !view.paged || view.busy.is_none() {
            self.read_into(&mut view, Some(deadline), "the first page")
                .await?;
        }
        Ok(view)
    }

    /// Sends an intent on the view's attachment and waits for its answer.
    async fn intent(
        &mut self,
        view: &View,
        intent: SessionIntent,
        client_id: Option<ClientDraftId>,
        blobs: Vec<String>,
    ) -> Result<Answer> {
        let id = self
            .send_request(crate::wire::op(wire::Op::Intent {
                attachment: view.attachment,
                intent,
                client_id,
                blobs,
            })?)
            .await?;
        self.answer(id).await
    }

    /// Submits a draft once. A connection that fails once the draft may
    /// have left answers [`Error::OutcomeUnknown`]: the host may hold it, so
    /// it is never sent again.
    pub async fn submit(
        &mut self,
        view: &View,
        mode: Mode,
        text: String,
        mut images: Vec<DraftImage>,
    ) -> Result<Sent> {
        let sent = Sent {
            mode,
            text: text.clone(),
            images: images.len(),
            end: view.committed_end(),
            client_id: ClientDraftId::new(),
            running: view.turn.clone(),
        };
        let client_id = sent.client_id;
        let draft = Draft::new(text, std::mem::take(&mut images));
        let mut intent = match mode {
            Mode::Prompt => SessionIntent::Prompt(draft),
            Mode::FollowUp => SessionIntent::FollowUp(draft),
            Mode::Steer => SessionIntent::Steer(draft),
        };
        let taken = wire::take_images(&mut intent, &client_id.to_string());
        // Blobs alone start nothing: a failure here sent no draft.
        for chunk in taken.chunks {
            self.send_blob(chunk).await?;
        }
        submission(self.intent(view, intent, Some(client_id), taken.ids).await)?;
        Ok(sent)
    }

    /// Reads frames into `view` until `tracker` finishes or `deadline`
    /// passes. `progress` sees the view after each frame.
    async fn track(
        &mut self,
        view: &mut View,
        tracker: &mut Tracker,
        until: Until,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<Finished> {
        loop {
            let frame = match self.read_into(view, deadline, "the turn").await {
                Err(Error::Timeout(_)) => return Ok(tracker.finished(Outcome::Deadline)),
                other => other?,
            };
            progress(view);
            let observed = match seen(&frame) {
                Some((attachment, Seen::Session(observed))) if attachment == view.attachment => {
                    Some(observed)
                }
                _ => None,
            };
            if let Some(mut finished) = tracker.step(view, observed, until) {
                if tracker.sent.is_none() && finished.start.is_none() && view.has_older {
                    self.older(view, &|v| v.last_prompt().is_some()).await?;
                    finished.start = view.last_prompt();
                    if tracker.last.is_none() {
                        finished.outcome = Outcome::read(&view.turn(finished.start));
                    }
                }
                return Ok(finished);
            }
        }
    }

    /// Waits for a sent prompt's turn to be admitted or to end, as its
    /// `Until` says, or for the session to refuse it. With no prompt, waits
    /// until the session, seen busy or draining its queue, goes idle with
    /// nothing left to drain. A dropped connection is replaced and the node
    /// attached again; nothing is sent twice.
    pub async fn wait(
        &mut self,
        view: &mut View,
        sent: Option<(Sent, Until)>,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<Finished> {
        let until = sent.as_ref().map_or(Until::Ended, |(_, until)| *until);
        let mut tracker = Tracker::new(sent.map(|(sent, _)| sent));
        if tracker.sent.is_none() {
            tracker.busy_seen = view.busy == Some(true) || view.draining();
        }
        let follow = self.follow(view, tracker, until, deadline, progress);
        match deadline {
            Some(at) => tokio::time::timeout_at(at, follow)
                .await
                .unwrap_or(Ok(Finished {
                    outcome: Outcome::Deadline,
                    start: None,
                    reconnected: false,
                })),
            None => follow.await,
        }
    }

    /// Reads the ended turn `finished` names. A row the page cut is read
    /// whole. The turn has ended, so a failure here leaves its outcome
    /// known, only its answer unread.
    pub async fn settle(&mut self, view: &mut View, finished: &Finished) -> Settled {
        let rows: Vec<Row> = view.turn(finished.start).into_iter().cloned().collect();
        let mut unread = None;
        let mut text = None;
        if let Some(row) = answer_row(&rows.iter().collect::<Vec<_>>()) {
            match self.whole(view, row).await {
                Ok(Row {
                    row: TranscriptRow::Assistant { text: answer },
                    ..
                }) => text = Some(answer),
                Ok(_) => {}
                Err(error) => unread = Some(format!("its answer could not be read: {error}")),
            }
        }
        Settled { rows, text, unread }
    }

    async fn follow(
        &mut self,
        view: &mut View,
        mut tracker: Tracker,
        until: Until,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<Finished> {
        let mut reconnected = false;
        loop {
            match self
                .track(view, &mut tracker, until, deadline, progress)
                .await
            {
                Ok(mut finished) => {
                    finished.reconnected = reconnected;
                    return Ok(finished);
                }
                Err(error) if error.disconnected() => {}
                Err(error) => return Err(error),
            }
            reconnected = true;
            let mut fresh = self.reattach(&view.node).await?;
            if let Some(sent) = &tracker.sent {
                self.older(&mut fresh, &|v| {
                    sent.end
                        .is_some_and(|end| v.rows.keys().next().is_some_and(|key| *key <= end))
                })
                .await?;
            } else {
                self.older(&mut fresh, &|v| v.last_prompt().is_some())
                    .await?;
            }
            *view = fresh;
            progress(view);
            if let Some(mut finished) = tracker.resume(view, until) {
                finished.reconnected = true;
                return Ok(finished);
            }
        }
    }

    /// Opens a new connection to the same host and attaches `node`, with a
    /// growing pause between attempts.
    async fn reattach(&mut self, node: &NodeAddress) -> Result<View> {
        let (host, binary_id) = (self.host().clone(), self.binary_id().to_owned());
        let mut pause = Duration::from_secs(1);
        let mut attempt = 1;
        loop {
            let opened = match Connection::open(&host, &binary_id).await {
                Ok(connection) => {
                    *self = connection;
                    self.attach(node).await
                }
                Err(error) => Err(error),
            };
            match opened {
                Err(error) if error.disconnected() && attempt < RECONNECT_ATTEMPTS => {
                    tokio::time::sleep(pause).await;
                    pause = (pause * 2).min(RECONNECT_PAUSE);
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    /// Reads one frame into `view` by `deadline`, if any. A frame that ends
    /// the view's attachment is an error.
    async fn read_into(
        &mut self,
        view: &mut View,
        deadline: Option<Instant>,
        what: &'static str,
    ) -> Result<HostFrame> {
        self.read_into_mode(view, deadline, what, false).await
    }
    async fn read_into_mode(
        &mut self,
        view: &mut View,
        deadline: Option<Instant>,
        what: &'static str,
        preserve: bool,
    ) -> Result<HostFrame> {
        let frame = match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, self.next())
                .await
                .map_err(|_| Error::Timeout(what))??,
            None => self.next().await?,
        };
        if let Some((attachment, why)) = ended(&frame)
            && attachment == view.attachment
        {
            return Err(Error::Closed(format!("the attachment ended: {why}")));
        }
        view.apply_mode(&frame, preserve);
        Ok(frame)
    }

    /// Prepends older pages until `enough` holds or none is left. A
    /// baseline that lands meanwhile keeps the rows already read.
    pub async fn older(&mut self, view: &mut View, enough: &dyn Fn(&View) -> bool) -> Result<()> {
        while view.has_older && !enough(view) {
            let Some(cursor) = view.older_cursor.clone() else {
                break;
            };
            let id = self
                .send_request(v14::Op::Draft(OpV14::OlderHistory {
                    attachment: view.attachment,
                    cursor,
                }))
                .await?;
            match self.answer(id).await? {
                Answer::V14(v14::AnswerV14::HistoryStarted) => {}
                other => return Err(unexpected("older_history", &other)),
            }
            let deadline = Instant::now() + ATTACH_WAIT;
            loop {
                let frame = self
                    .read_into_mode(view, Some(deadline), "an older page", true)
                    .await?;
                if let HostFrame::Draft(draft) = &frame
                    && let HostFrameV14::HistoryPage {
                        id: page_id,
                        last,
                        items: page,
                        has_older,
                        older_cursor,
                        ..
                    } = &**draft
                    && *page_id == id
                {
                    for item in page {
                        view.rows.entry(item.key).or_insert_with(|| Row {
                            key: item.key,
                            row: item.row.0.clone(),
                            truncated: item.truncated_bytes,
                        });
                    }
                    if *last {
                        view.has_older = *has_older;
                        view.older_cursor.clone_from(older_cursor);
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    /// `row` with its whole body: a row the page cut is read slice by slice.
    /// A dropped connection is replaced, `view` attached again and the row
    /// read again, within the reconnect budget.
    pub async fn whole(&mut self, view: &mut View, row: &Row) -> Result<Row> {
        if row.truncated.is_none() {
            return Ok(row.clone());
        }
        let mut attempt = 1;
        loop {
            match self.read_row(view.attachment, row).await {
                Err(error) if error.disconnected() && attempt < RECONNECT_ATTEMPTS => {
                    *view = self.reattach(&view.node.clone()).await?;
                    attempt += 1;
                }
                other => return other,
            }
        }
    }

    async fn read_row(&mut self, attachment: u64, row: &Row) -> Result<Row> {
        let mut text = String::new();
        let mut offset = 0;
        loop {
            match self
                .request(v14::Op::Draft(OpV14::ReadTranscriptRow {
                    attachment,
                    row: row.key,
                    offset,
                }))
                .await?
            {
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

    /// Reads frames until `pick` returns a value for an observation on the
    /// view's attachment, or `deadline` passes.
    pub async fn observe<T>(
        &mut self,
        view: &mut View,
        deadline: Instant,
        what: &'static str,
        pick: &mut dyn FnMut(&SessionObservation) -> Option<T>,
    ) -> Result<T> {
        loop {
            let frame = self.read_into(view, Some(deadline), what).await?;
            if let Some((attachment, Seen::Session(observed))) = seen(&frame)
                && attachment == view.attachment
                && let Some(value) = pick(observed)
            {
                return Ok(value);
            }
        }
    }

    /// Sends a control intent that answers `accepted` or `stopped`.
    pub async fn control(&mut self, view: &View, intent: SessionIntent) -> Result<()> {
        match self
            .intent(view, intent, Some(ClientDraftId::new()), Vec::new())
            .await?
        {
            Answer::Wire(wire::Answer::Accepted { .. } | wire::Answer::Stopped { .. }) => Ok(()),
            other => Err(unexpected("intent", &other)),
        }
    }

    /// Forks the idle root into a new session; returns its root node.
    pub async fn fork(&mut self, view: &View) -> Result<NodeAddress> {
        let intent = SessionIntent::ForkSession {
            account: None,
            compact: false,
        };
        match self
            .intent(view, intent, Some(ClientDraftId::new()), Vec::new())
            .await?
        {
            Answer::Wire(wire::Answer::Moved { node }) => Ok(node),
            other => Err(unexpected("fork", &other)),
        }
    }

    /// The session's agent tree, read fresh.
    pub async fn topology(&mut self, view: &mut View) -> Result<TreeView> {
        self.control(view, SessionIntent::RefreshTopologyTree)
            .await?;
        let deadline = Instant::now() + ATTACH_WAIT;
        self.observe(
            view,
            deadline,
            "the agent tree",
            &mut |observed| match observed {
                SessionObservation::TopologyNavigatorSnapshot(tree) => Some(Ok(tree.clone())),
                SessionObservation::TopologyNavigatorUnavailable { reason } => Some(Err(
                    Error::Protocol(format!("the agent tree is unavailable: {reason}")),
                )),
                _ => None,
            },
        )
        .await?
    }

    /// Applies a queue edit to item `id`; returns whether the host applied
    /// it. A stale revision is refused, not applied.
    pub async fn edit_queue(
        &mut self,
        view: &mut View,
        intent: SessionIntent,
        id: &str,
    ) -> Result<bool> {
        self.control(view, intent).await?;
        let deadline = Instant::now() + ATTACH_WAIT;
        self.observe(
            view,
            deadline,
            "the queue verdict",
            &mut |observed| match observed {
                SessionObservation::QueueEditApplied { id: edited } if edited == id => Some(true),
                SessionObservation::QueueEditRefused { id: edited } if edited == id => Some(false),
                _ => None,
            },
        )
        .await
    }
}

fn submission(result: Result<Answer>) -> Result<()> {
    let error = match result {
        Ok(Answer::Wire(wire::Answer::Accepted { .. })) => return Ok(()),
        Ok(other) => unexpected("intent", &other),
        Err(Error::Refused(reason))
            if matches!(&reason.0, v14::RequestRefusal::Shared(shared)
            if matches!(shared.as_inner(), wire::RequestRefusal::DraftPending { .. })) =>
        {
            Error::Refused(reason)
        }
        Err(error @ Error::Refused(_)) => return Err(error),
        Err(error) => error,
    };
    Err(Error::OutcomeUnknown(Box::new(error)))
}

fn unexpected(operation: &str, answer: &Answer) -> Error {
    Error::Protocol(format!("unexpected answer to {operation}: {answer:?}"))
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::observation::ObservationClass;
    use plakd_wire_types::views::transcript::NoticeScope;
    use plakd_wire_types::wire::FramedTranscriptRow;

    use super::*;

    #[tokio::test]
    async fn exact_lookup_lists_only_on_unsupported_hosts() {
        use futures_util::{SinkExt as _, StreamExt as _};
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::{
            Message,
            protocol::{CloseFrame, frame::coding::CloseCode},
        };

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = crate::Host::new(
            "test".into(),
            serde_json::from_value(json!({
                "url": format!("http://{}", listener.local_addr().unwrap())
            }))
            .unwrap(),
        )
        .unwrap();
        let session = "bdb27178-12fc-48f7-8591-b497b758825a";
        let accept = async || {
            let mut socket = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
                .await
                .unwrap();
            socket.next().await.unwrap().unwrap();
            socket
                .send(Message::text(
                    json!({"frame":"welcome","proto":14,"binary_id":"test",
                        "extension":null,"host_generation":1,"state_key":"test","caps":[]})
                    .to_string(),
                ))
                .await
                .unwrap();
            socket
        };
        let server = async {
            let mut socket = accept().await;
            let row = json!({"session":session,"node":{"tree_id":"tree","agent_id":"agent"},
                "workspace":"/work","runner":{"name":"runner","runner_id":"machine"},
                "runner_status":{"status":"unknown"},"attention":[],"cost_root":{"status":"unknown"},
                "cost_tree":{"cost":{"status":"unknown"},"complete":false},"activity_seq":1,
                "archived":true,"superseded_by":null,"differences":[],"created_at":1,"updated_at":2,
                "residency":"dormant","activity":"idle","live_work":v14::LiveWork::default(),"environment":"host"});
            for step in 1..=7 {
                let msg = socket.next().await.unwrap().unwrap();
                let request: Value = serde_json::from_slice(&msg.into_data()).unwrap();
                let id = &request["id"];
                if matches!(step, 3 | 6) {
                    assert_eq!(request["op"]["op"], "list_sessions");
                    assert_eq!(request["op"]["include_archived"], true);
                } else {
                    assert_eq!(
                        request["op"],
                        json!({"op":"session_lookup","session":session})
                    );
                }
                if matches!(step, 5 | 7) {
                    let reason = if step == 5 {
                        "bad wire frame"
                    } else {
                        "access revoked"
                    };
                    socket
                        .close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: reason.into(),
                        }))
                        .await
                        .unwrap();
                    if step == 7 {
                        break;
                    }
                    socket = accept().await;
                    continue;
                }
                let outcome = if step == 2 {
                    json!({"refused":{"refusal":"unsupported","detail":"session_lookup"}})
                } else if step == 4 {
                    json!({"refused":{"refusal":"unknown_session"}})
                } else {
                    json!({"ok":{"answer":"sessions","rows":[row]}})
                };
                socket
                    .send(Message::text(
                        json!({"frame":"response","id":id,"outcome":outcome}).to_string(),
                    ))
                    .await
                    .unwrap();
            }
        };
        let client = async {
            let mut connection = Connection::open(&host, "test").await.unwrap();
            for blank in ["", " \t"] {
                assert!(matches!(
                    connection.resolve(blank).await,
                    Err(Error::Config(_))
                ));
            }
            for _ in 0..2 {
                assert_eq!(connection.resolve(session).await.unwrap().session, session);
            }
            assert!(matches!(
                connection.resolve(session).await,
                Err(Error::Config(_))
            ));
            assert_eq!(connection.resolve(session).await.unwrap().session, session);
            assert!(matches!(connection.resolve(session).await,
                Err(Error::Closed(reason)) if reason == "1008 access revoked"));
        };
        tokio::join!(server, client);
    }

    #[test]
    fn only_an_intent_receipt_confirms_delivery() {
        for answer in [
            Err(Error::Protocol("malformed".into())),
            Ok(Answer::Wire(wire::Answer::Pong)),
        ] {
            assert!(matches!(submission(answer), Err(Error::OutcomeUnknown(_))));
        }
        assert!(submission(Ok(Answer::Wire(wire::Answer::Accepted { duplicate: true }))).is_ok());
    }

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

    fn node() -> NodeAddress {
        NodeAddress {
            tree_id: "t".into(),
            agent_id: "t".into(),
        }
    }

    fn user(text: &str) -> TranscriptRow {
        TranscriptRow::User {
            text: text.into(),
            sent_at_ms: None,
        }
    }

    fn assistant(text: &str) -> TranscriptRow {
        TranscriptRow::Assistant { text: text.into() }
    }

    /// A view holding `rows` at anchors 1, 2, ….
    fn view_of(rows: Vec<TranscriptRow>) -> View {
        let mut view = View::new(1, node());
        for row in rows {
            push(&mut view, row);
        }
        view
    }

    fn push(view: &mut View, row: TranscriptRow) {
        let anchor = view.rows.keys().next_back().map_or(1, |key| key.anchor + 1);
        view.rows.insert(
            key(anchor),
            Row {
                key: key(anchor),
                row,
                truncated: None,
            },
        );
    }

    fn sent(view: &View, mode: Mode, text: &str, running: Option<&str>) -> Sent {
        Sent {
            mode,
            text: text.into(),
            images: 0,
            end: view.committed_end(),
            client_id: ClientDraftId::new(),
            running: running.map(Into::into),
        }
    }

    fn lifecycle(turn: &str, phase: TurnPhase) -> SessionObservation {
        SessionObservation::TurnLifecycle(TurnLifecycle {
            turn_id: turn.into(),
            phase,
            model_error_kind: None,
            http_status: None,
            usage_limit: None,
        })
    }

    fn ended(phase: TurnPhase, seen: bool) -> Outcome {
        Outcome::Ended {
            phase,
            model_error_kind: None,
            seen,
        }
    }

    /// The answer of the finished wait's turn.
    fn answer(view: &View, finished: &Finished) -> Option<String> {
        match &answer_row(&view.turn(finished.start))?.row {
            TranscriptRow::Assistant { text } => Some(text.clone()),
            _ => None,
        }
    }

    #[test]
    fn a_follow_up_waits_for_its_own_turn_and_answers_from_its_rows() {
        let mut view = view_of(vec![user("first"), assistant("echo first")]);
        let sent = sent(&view, Mode::FollowUp, "second", Some("t1"));
        let mut tracker = Tracker::new(Some(sent));
        // The running turn ends: it is not the follow-up's.
        push(&mut view, assistant("echo first, more"));
        let done = lifecycle("t1", TurnPhase::Completed);
        assert!(tracker.step(&view, Some(&done), Until::Ended).is_none());
        // The follow-up's row lands, then its turn runs and fails.
        push(&mut view, user("second"));
        let admitted = lifecycle("t2", TurnPhase::Admitted);
        assert!(tracker.step(&view, Some(&admitted), Until::Ended).is_none());
        push(&mut view, assistant("echo second"));
        let failed = lifecycle("t2", TurnPhase::Failed);
        let finished = tracker.step(&view, Some(&failed), Until::Ended);
        let finished = finished.expect("the follow-up's turn ended");
        assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
        assert_eq!(answer(&view, &finished).as_deref(), Some("echo second"));
    }

    #[test]
    fn a_turn_that_ended_unseen_is_read_from_its_rows_never_timed_out() {
        // The turn ran between two reads: no lifecycle reached the wait.
        let mut view = view_of(vec![user("old"), assistant("echo old")]);
        let mut tracker = Tracker::new(Some(sent(&view, Mode::Prompt, "new", None)));
        push(&mut view, user("new"));
        push(&mut view, assistant("partial"));
        push(&mut view, TranscriptRow::Interrupted);
        let idle = SessionObservation::SetBusy(false);
        let finished = tracker.step(&view, Some(&idle), Until::Ended);
        let finished = finished.expect("idle after the prompt's row ends the wait");
        assert_eq!(finished.outcome, ended(TurnPhase::Cancelled, false));
        assert_eq!(answer(&view, &finished).as_deref(), Some("partial"));
        // Idle before the prompt's row appears is someone else's turn.
        let view = view_of(vec![user("old")]);
        let mut tracker = Tracker::new(Some(sent(&view, Mode::Prompt, "new", None)));
        assert!(tracker.step(&view, Some(&idle), Until::Ended).is_none());
    }

    #[test]
    fn a_prompt_the_session_refused_ends_the_wait_with_its_notice() {
        let mut view = view_of(vec![user("old"), assistant("echo old")]);
        let mut tracker = Tracker::new(Some(sent(&view, Mode::Prompt, "new", None)));
        let text = "prompt was not admitted: the session is busy";
        push(&mut view, TranscriptRow::error(NoticeScope::Turn, text));
        let finished = tracker.step(&view, None, Until::Admitted);
        assert!(view.turn(finished.as_ref().unwrap().start).is_empty());
        assert_eq!(
            finished.map(|finished| finished.outcome),
            Some(Outcome::Rejected(text.into()))
        );
        // The same notice before the wait began is history.
        let mut tracker = Tracker::new(Some(sent(&view, Mode::Prompt, "again", None)));
        assert!(tracker.step(&view, None, Until::Admitted).is_none());
    }

    #[test]
    fn a_steer_belongs_to_the_turn_it_steered() {
        let mut view = view_of(vec![user("long"), assistant("working")]);
        let mut tracker = Tracker::new(Some(sent(&view, Mode::Steer, "faster", Some("t1"))));
        push(
            &mut view,
            TranscriptRow::Steer {
                text: "faster".into(),
                sent_at_ms: None,
            },
        );
        let finished = tracker.step(&view, None, Until::Admitted);
        assert_eq!(
            finished.map(|finished| finished.outcome),
            Some(Outcome::Admitted)
        );
        let done = lifecycle("t1", TurnPhase::Completed);
        let finished = tracker.step(&view, Some(&done), Until::Ended);
        assert_eq!(
            finished.map(|finished| finished.outcome),
            Some(ended(TurnPhase::Completed, true))
        );
    }

    #[test]
    fn pending_is_not_a_definitive_refusal() {
        let refusal = wire::RequestRefusal::DraftPending {
            client_id: ClientDraftId::new(),
        };
        let result = submission(Err(Error::Refused(crate::Refusal(
            refusal.try_into().unwrap(),
        ))));
        assert!(matches!(result, Err(Error::OutcomeUnknown(_))));
    }

    #[test]
    fn detached_admission_needs_a_fresh_matching_queue_item() {
        let mut view = view_of(vec![]);
        let item = |id: &str, rejected, images| QueueItem {
            id: id.into(),
            rejected,
            images,
            revision: 1,
            text: "same".into(),
        };
        view.queue = Some((
            vec![item("old", false, vec![])],
            QueueDrainState::LiveAutoDrain,
        ));
        let mut prompt = sent(&view, Mode::FollowUp, "same", None);
        let id = prompt.client_id.to_string();
        let tracker = Tracker::new(Some(prompt.clone()));
        for candidate in [
            item("old", false, vec![]),
            item(&id, true, vec![]),
            item("new", false, vec![]),
        ] {
            view.queue = Some((vec![candidate], QueueDrainState::LiveAutoDrain));
            assert_eq!(tracker.admitted(&view, Until::Admitted), None);
        }
        view.queue = Some((
            vec![item(&id, false, vec![])],
            QueueDrainState::RestoredPaused,
        ));
        prompt.images = 1;
        prompt.text = "same".repeat(4096);
        view.queue.as_mut().unwrap().0[0].text = "same…".into();
        let tracker = Tracker::new(Some(prompt));
        assert_eq!(
            tracker.admitted(&view, Until::Admitted),
            Some(Outcome::Admitted)
        );
    }

    #[test]
    fn an_idle_wait_reports_the_last_terminal_it_saw() {
        let view = view_of(vec![user("a"), assistant("old"), user("x")]);
        let mut tracker = Tracker::new(None);
        let idle = SessionObservation::SetBusy(false);
        // Idle before anything ran is not the end of a turn.
        assert!(tracker.step(&view, Some(&idle), Until::Ended).is_none());
        let failed = lifecycle("t1", TurnPhase::Failed);
        assert!(tracker.step(&view, Some(&failed), Until::Ended).is_none());
        let finished = tracker.step(&view, Some(&idle), Until::Ended);
        assert_eq!(finished.as_ref().and_then(|f| f.start), view.last_prompt());
        assert_eq!(answer(&view, finished.as_ref().unwrap()), None);
        assert_eq!(
            finished.map(|finished| finished.outcome),
            Some(ended(TurnPhase::Failed, true))
        );
    }

    #[test]
    fn an_idle_wait_goes_on_while_the_queue_drains_and_ends_when_it_is_held() {
        let mut view = view_of(vec![user("x")]);
        let mut tracker = Tracker::new(None);
        let done = lifecycle("t1", TurnPhase::Completed);
        assert!(tracker.step(&view, Some(&done), Until::Ended).is_none());
        let item = QueueItem {
            rejected: false,
            id: "q1".into(),
            revision: 1,
            text: "next".into(),
            images: Vec::new(),
        };
        // Idle between a turn and the follow-up the session starts next.
        view.busy = Some(false);
        view.queue = Some((vec![item.clone()], QueueDrainState::LiveAutoDrain));
        let idle = SessionObservation::SetBusy(false);
        assert!(tracker.step(&view, Some(&idle), Until::Ended).is_none());
        // The host empties the queue to dispatch it before the turn starts.
        view.queue = Some((Vec::new(), QueueDrainState::LiveAutoDrain));
        let dispatched = SessionObservation::QueueSnapshot {
            items: Vec::new(),
            drain: QueueDrainState::LiveAutoDrain,
        };
        assert!(
            tracker
                .step(&view, Some(&dispatched), Until::Ended)
                .is_none()
        );
        // The host holds the drain: the session stays idle with it queued.
        view.queue = Some((vec![item], QueueDrainState::RestoredPaused));
        let held = SessionObservation::QueueSnapshot {
            items: Vec::new(),
            drain: QueueDrainState::RestoredPaused,
        };
        let finished = tracker.step(&view, Some(&held), Until::Ended);
        assert_eq!(
            finished.map(|finished| finished.outcome),
            Some(ended(TurnPhase::Completed, true))
        );
    }

    #[test]
    fn a_refused_queued_prompt_is_not_a_drain() {
        let mut view = view_of(vec![user("x")]);
        let item = |rejected| QueueItem {
            rejected,
            id: "q1".into(),
            revision: 1,
            text: "next".into(),
            images: Vec::new(),
        };
        view.queue = Some((vec![item(true)], QueueDrainState::LiveAutoDrain));
        assert!(!view.draining());
        view.queue = Some((
            vec![item(true), item(false)],
            QueueDrainState::LiveAutoDrain,
        ));
        assert!(view.draining());
    }

    #[test]
    fn a_prompt_row_matches_the_host_s_image_lines_and_a_cut_prefix() {
        let row = |text: &str, truncated| Row {
            key: key(1),
            row: user(text),
            truncated,
        };
        let two = row(
            "look\n[image: png 1280x720 412 KB]\n[image: gif 1x1 1 KB]",
            None,
        );
        assert!(is_prompt(&two, "look", 2));
        assert!(!is_prompt(&two, "look", 1));
        assert!(!is_prompt(&two, "look", 0));
        // With no text the row is the image lines alone.
        assert!(is_prompt(&row("[image: a.png]", None), "", 1));
        assert!(!is_prompt(&row("look again", None), "look", 0));
        // A row the page cut is a prefix of the prompt.
        assert!(is_prompt(&row("long pro", Some(9)), "long prompt text", 0));
        assert!(!is_prompt(&row("other", Some(9)), "long prompt text", 0));
    }

    #[test]
    fn read_phase_takes_an_interruption_over_an_error_notice() {
        let notice = TranscriptRow::error(NoticeScope::Turn, "the model failed");
        let view = view_of(vec![user("x"), notice.clone()]);
        assert_eq!(
            read_phase(&view.turn(view.last_prompt())),
            TurnPhase::Failed
        );
        let view = view_of(vec![user("x"), notice, TranscriptRow::Interrupted]);
        assert_eq!(
            read_phase(&view.turn(view.last_prompt())),
            TurnPhase::Cancelled
        );
        let view = view_of(vec![user("x"), assistant("fine")]);
        assert_eq!(
            read_phase(&view.turn(view.last_prompt())),
            TurnPhase::Completed
        );
    }
}
