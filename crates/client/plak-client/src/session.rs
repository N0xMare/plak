//! Sessions over a [`Connection`]: the directory, attaching a [`View`],
//! prompts, and waiting for a prompt's turn to end.

use std::collections::BTreeSet;
use std::time::Duration;

use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::{Draft, DraftImage, SessionIntent};
use plakd_wire_types::notice_remedy::NoticeRemedy;
use plakd_wire_types::observation::{QueueDrainState, TurnLifecycle, TurnPhase};
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14, OpV14, RowOrigin, SessionRow};
use plakd_wire_types::views::TreeView;
use plakd_wire_types::views::transcript::{
    NoticeTone, PROMPT_IN_DOUBT, PROMPT_WITHDRAWN, RowKey, TURN_RECOVERED, TranscriptRow,
};
use plakd_wire_types::wire::{self, ClientDraftId, NodeAddress};
use tokio::time::Instant;

use crate::view::Effect;
pub use crate::view::{Mode, Row, View};
use crate::wire::{Event, unexpected};
use crate::{Answer, Connection, Error, Result};

/// How long an attach may take to deliver its first page.
const ATTACH_WAIT: Duration = Duration::from_secs(45);
/// How many connections one reconnect tries before it gives up; the count
/// starts again after every successful attach.
const RECONNECT_ATTEMPTS: u32 = 8;
/// The longest pause between two reconnect attempts.
const RECONNECT_PAUSE: Duration = Duration::from_secs(15);
/// How long the session has to show a prompt that it seems to have dropped.
const SHOWN_WITHIN: Duration = Duration::from_secs(30);
/// How long the turn of a prompt that left the queue has to show. The host
/// does not say that a prompt was deleted.
const STARTS_WITHIN: Duration = Duration::from_secs(5);
/// Why a host without [`v14::ROW_ORIGINS`] leaves every outcome unknown.
const OLDER_HOST: &str =
    "this host is too old to tell what became of it, and updating the host fixes that";

/// Waits until `at`, or forever.
async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The session observation that `frame` brings `attachment`.
fn observed(frame: &HostFrame, attachment: u64) -> Option<&SessionObservation> {
    let HostFrame::Draft(draft) = frame else {
        return None;
    };
    match &**draft {
        HostFrameV14::Event {
            attachment: to,
            observation,
            ..
        } if *to == attachment => match &**observation {
            v14::Observation::Shared(shared) => Some(&shared.as_inner().0),
            v14::Observation::Draft(_) => None,
        },
        _ => None,
    }
}

/// The host sent `what` in a form this client cannot read.
fn unreadable(what: &str) -> Error {
    Error::Decode(format!("{what} did not decode").into())
}

/// The last assistant prose of `rows`.
pub fn answer_row<'a>(rows: &[&'a Row]) -> Option<&'a Row> {
    rows.iter()
        .rev()
        .copied()
        .find(|row| matches!(row.row, TranscriptRow::Assistant { .. }))
}

/// A turn's phase as its rows show it: interrupted, in need of a recovery, an
/// error notice, else completed.
pub fn read_phase(rows: &[&Row]) -> TurnPhase {
    let mut phase = TurnPhase::Completed;
    for row in rows.iter().filter(|row| row.refusal().is_none()) {
        match &row.row {
            TranscriptRow::Interrupted => return TurnPhase::Cancelled,
            TranscriptRow::Notice(notice)
                if notice.remedy == Some(NoticeRemedy::RecoverSession {}) =>
            {
                return TurnPhase::RecoveryRequired;
            }
            _ if row.notice(TURN_RECOVERED).is_some() => return TurnPhase::Cancelled,
            TranscriptRow::Notice(notice) if notice.tone == NoticeTone::Error => {
                phase = TurnPhase::Failed;
            }
            _ => {}
        }
    }
    phase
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
    /// The host does not tell what became of the prompt, and why not.
    Unknown(String),
    /// The deadline passed first.
    Deadline,
}

impl Outcome {
    /// What the notice `text` says of the prompt that the host dropped.
    fn dropped(text: String) -> Self {
        if text.contains(PROMPT_IN_DOUBT) {
            Self::Unknown(text)
        } else if text.starts_with(PROMPT_WITHDRAWN) {
            Self::Withdrawn
        } else {
            Self::Rejected(text)
        }
    }

    fn seen(lifecycle: &TurnLifecycle) -> Self {
        Self::Ended {
            phase: lifecycle.phase,
            model_error_kind: lifecycle.model_error_kind.clone(),
            seen: true,
        }
    }

    /// What the rows of the turn from `start` show; nothing when the host
    /// may have stored more than the view holds, or the view lost that row.
    fn read(view: &View, start: Option<RowKey>) -> Self {
        let lost = start.is_some_and(|start| view.row(start).is_none());
        Self::Ended {
            phase: if view.outdated() || lost {
                TurnPhase::Unresolved
            } else {
                read_phase(&view.turn(start))
            },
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
    /// The turn's last row, when the host told of its end.
    pub end: Option<RowKey>,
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

/// A prompt the host accepted. The host names its row and turn by its id.
#[derive(Clone, Debug)]
pub struct Sent {
    client_id: ClientDraftId,
    mode: Mode,
    /// The newest committed row held when it was sent.
    end: Option<RowKey>,
}

/// A prompt that a wait saw in the queue.
#[derive(Debug)]
struct Queued {
    id: String,
    /// The message that a row can name; no row names an item of another kind.
    message: Option<ClientDraftId>,
    /// The newest committed row held then: what comes of it is after that.
    end: Option<RowKey>,
    /// When the queue no longer held it.
    gone: Option<Instant>,
}

/// A prompt that a wait saw waiting to start.
#[derive(Debug)]
struct Waited {
    /// Its notice. What comes of the prompt takes its place or is after it.
    notice: RowKey,
    /// How many ends the view held while the notice stood: a later one is of
    /// this prompt's turn.
    ends: usize,
    /// When the notice was gone.
    gone: Option<Instant>,
}

/// The state of one wait: which turn is the prompt's, and when it ended.
/// A prompt never starts more than one turn and is never sent again. It judges
/// only what the view holds, never a frame: the view takes some frames while an
/// older page is read, and what a frame says is true of the rows held then.
#[derive(Debug)]
pub(crate) struct Tracker {
    /// The prompt waited on; `None` waits for the session to go idle.
    sent: Option<Sent>,
    /// The row the waited turn starts with, once the view held it. A page of
    /// a long turn can replace it.
    row: Option<RowKey>,
    /// The turn of that row, once the host named it.
    turn: Option<String>,
    /// The last row of the waited turn, once the host told of its end.
    end: Option<RowKey>,
    /// How many ends the view held when the wait began.
    ends: usize,
    /// An idle wait has seen the session busy.
    busy_seen: bool,
    /// The prompt that waited to start, for an idle wait.
    waited: Option<Waited>,
    /// What the queue held: the prompt waited on, or any for an idle wait.
    queued: Vec<Queued>,
    /// When to stop waiting for a prompt that the session does not show.
    lost_at: Option<Instant>,
}

impl Tracker {
    pub(crate) fn new(view: &View, sent: Option<Sent>) -> Self {
        Self {
            sent,
            row: None,
            turn: None,
            end: None,
            ends: view.ends.len(),
            busy_seen: !view.idle(),
            waited: None,
            queued: Vec::new(),
            lost_at: None,
        }
    }

    fn finished(&self, outcome: Outcome) -> Finished {
        Finished {
            outcome,
            start: self.row,
            end: self.end,
            reconnected: false,
        }
    }

    /// Whether the wait is over, as far as `view` tells by now.
    pub(crate) fn step(&mut self, view: &View, until: Until) -> Option<Finished> {
        self.watch_queue(view);
        let outcome = match self.sent.as_ref().map(|sent| sent.client_id) {
            Some(id) => self.prompt(view, id, until),
            None => self.idle(view),
        };
        outcome.map(|outcome| self.finished(outcome))
    }

    /// How the prompt `id` ended, as the rows and turns named for it tell.
    fn prompt(&mut self, view: &View, id: ClientDraftId, until: Until) -> Option<Outcome> {
        let origin = Some(RowOrigin::Message(id));
        let mut notice = None;
        if self.turn.is_none() {
            for row in view.rows().filter(|row| row.origin == origin) {
                if let TranscriptRow::Notice(refusal) = &row.row {
                    notice = Some(refusal.text.clone());
                } else {
                    self.row = Some(row.key);
                    self.turn.clone_from(&row.turn);
                    break;
                }
            }
        }
        let Some(row) = self.row else {
            if let Some(text) = notice {
                return Some(Outcome::dropped(text));
            }
            let admitted = self.waits_in_queue(view) && until == Until::Admitted;
            return admitted.then_some(Outcome::Admitted);
        };
        if until == Until::Admitted {
            return Some(Outcome::Admitted);
        }
        let turn = self.turn.as_ref();
        if let Some(end) = (view.ends.iter()).find(|end| turn == Some(&end.turn.turn_id)) {
            self.end = end.row;
            return Some(Outcome::seen(&end.turn));
        }
        // Turns run one at a time and are told of after their rows, so any
        // later one says that this one is over. An end can be this one's own
        // while the host does not say which turn that is.
        let over = view.last_prompt() > Some(row)
            || view.rested >= Some(row) && (self.turn.is_some() || view.busy == Some(false));
        over.then(|| match self.turn {
            Some(_) => Outcome::read(view, self.row),
            None => Outcome::Unknown("the host does not say which turn it was part of".into()),
        })
    }

    /// Notes which prompts entered and left the queue.
    fn watch_queue(&mut self, view: &View) {
        let own = self.sent.as_ref().map(|sent| sent.client_id.to_string());
        let items = view.queue.iter().flat_map(|(items, _)| items);
        for item in items.filter(|item| !item.rejected) {
            if own.as_ref().is_none_or(|own| *own == item.id)
                && self.queued.iter().all(|queued| queued.id != item.id)
            {
                self.queued.push(Queued {
                    id: item.id.clone(),
                    message: item.id.parse().ok(),
                    end: view.committed_end(),
                    gone: None,
                });
            }
        }
        for queued in &mut self.queued {
            let gone = !queues(view, &queued.id);
            queued.gone = gone.then(|| queued.gone.unwrap_or_else(Instant::now));
        }
    }

    /// Whether what is waited for is still in the queue.
    fn waits_in_queue(&self, view: &View) -> bool {
        match &self.sent {
            Some(sent) => queues(view, &sent.client_id.to_string()),
            None => view.draining(),
        }
    }

    /// The prompts that left the queue and that no row names.
    fn unshown(&self, view: &View) -> Vec<&Queued> {
        let gone = self.queued.iter().filter(|it| !queues(view, &it.id));
        let mut gone: Vec<&Queued> = gone.collect();
        if !gone.is_empty() {
            let named: BTreeSet<_> = view.rows().filter_map(message).collect();
            gone.retain(|queued| queued.message.is_none_or(|id| !named.contains(&id)));
        }
        gone
    }

    /// Until when an idle session can still start a prompt that left the queue
    /// and that no row names. A row that names none settles none: it can be
    /// another prompt's. A paused queue starts nothing.
    fn starting(&self, view: &View) -> Option<Instant> {
        if !view.idle() || matches!(view.queue, Some((_, QueueDrainState::RestoredPaused))) {
            return None;
        }
        let now = Instant::now();
        (self.unshown(view).iter())
            .filter_map(|queued| Some(queued.gone? + STARTS_WITHIN))
            .filter(|by| *by > now)
            .max()
    }

    /// Whether `view` holds the prompt's row, or every row since it was sent;
    /// for an idle wait, the same of each prompt that left the queue.
    fn reaches(&self, view: &View) -> bool {
        let first = view.rows.keys().next();
        let since =
            |end: Option<RowKey>| end.is_some_and(|end| first.is_some_and(|key| *key <= end));
        match &self.sent {
            Some(sent) => {
                self.row.is_some()
                    || since(sent.end)
                    || view.rows().any(|row| message(row) == Some(sent.client_id))
            }
            None => (self.unshown(view).iter()).all(|queued| since(queued.end)),
        }
    }

    /// The session went idle, and no prompt that left its queue is about to
    /// start.
    fn idle(&mut self, view: &View) -> Option<Outcome> {
        let ends = view.ends.get(self.ends..).unwrap_or_default();
        if let Some((notice, _)) = view.waiting_at() {
            self.waited = Some(Waited {
                notice,
                ends: view.ends.len(),
                gone: None,
            });
        }
        // Read before the rows are searched: a time that runs out meanwhile
        // still sets the timer.
        let now = Instant::now();
        let by = self.starting(view);
        self.lost_at = by.filter(|by| *by > now);
        let idle = view.idle() && by.is_none();
        self.busy_seen |= !idle || !ends.is_empty();
        if !self.busy_seen || !idle {
            return None;
        }
        if let Some(waited) = &mut self.waited
            && view.last_prompt() < Some(waited.notice)
        {
            let mut after = view.rows.range(waited.notice..);
            if let Some(last) = view.ends.get(waited.ends..).and_then(<[_]>::last) {
                // Its turn failed before the prompt had a row. The rows before
                // the notice are an earlier turn's.
                self.row = Some(after.next().map_or(waited.notice, |(key, _)| *key));
                self.end = last.row;
                return Some(Outcome::seen(&last.turn));
            }
            if let Some(text) = after.rev().find_map(|(_, row)| row.refusal()) {
                return Some(Outcome::dropped(text.to_owned()));
            }
            // It can have started without a row yet.
            let by = *waited.gone.get_or_insert(now) + STARTS_WITHIN;
            self.lost_at = Some(by).filter(|by| *by > now);
            let why = "the host does not say what became of it";
            return (by <= now).then(|| Outcome::Unknown(why.into()));
        }
        self.row = view.last_prompt();
        let Some(last) = ends.last() else {
            return Some(Outcome::read(view, self.row));
        };
        self.end = last.row;
        Some(Outcome::seen(&last.turn))
    }

    /// When to stop waiting for a prompt that the session does not show as this
    /// one, unless it does by then. Another device may have deleted it from the
    /// queue, which the host does not say and which only a follow-up can be in,
    /// or a message or a refusal that the host could not name may be its own. A
    /// notice that a prompt waits says that it need not be lost. An idle wait
    /// stops waiting for a turn that is about to start.
    fn lost(&mut self, view: &View) -> Option<Instant> {
        let Some(sent) = &self.sent else {
            return self.lost_at;
        };
        let idle = view.busy == Some(false);
        let unnamed = |row: &Row| {
            let message = matches!(
                row.row,
                TranscriptRow::User { .. } | TranscriptRow::Steer { .. }
            );
            row.origin.is_none() && (message || row.refusal().is_some())
        };
        let gone = self.queued.iter().any(|queued| queued.gone.is_some());
        let lost = self.row.is_none()
            && !self.waits_in_queue(view)
            && (gone
                || idle && view.queue.is_some() && sent.mode == Mode::FollowUp
                || idle && view.after(sent.end).any(unnamed))
            && view.waiting().is_none();
        self.lost_at = lost.then(|| {
            self.lost_at
                .unwrap_or_else(|| Instant::now() + SHOWN_WITHIN)
        });
        self.lost_at
    }

    /// Goes on with `fresh`, attached after a reconnect, in place of `view`. It
    /// keeps the ends that `view` was told of.
    pub(crate) fn resume(&mut self, view: &mut View, fresh: &mut View) {
        let mut ends = std::mem::take(&mut view.ends);
        if self.sent.is_none() {
            // The host never tells how a turn ended meanwhile: an end seen
            // before counts only if it is the last turn's.
            let prompt = fresh.prompt_by(fresh.rested);
            let turn = prompt.and_then(|key| fresh.row(key)?.turn.as_ref());
            ends.retain(|end| turn == Some(&end.turn.turn_id));
            self.ends = 0;
            if let Some(waited) = &mut self.waited {
                waited.ends = ends.len();
            }
            self.busy_seen = true;
        }
        ends.append(&mut fresh.ends);
        fresh.ends = ends;
    }
}

/// Whether the queue, as far as the host told of it, holds the prompt `id`
/// and will start it.
fn queues(view: &View, id: &str) -> bool {
    let queue = view.queue.as_ref();
    queue.is_some_and(|(items, _)| items.iter().any(|item| !item.rejected && item.id == id))
}

/// The message that `row` came from, if the host named it.
fn message(row: &Row) -> Option<ClientDraftId> {
    match row.origin {
        Some(RowOrigin::Message(id)) => Some(id),
        _ => None,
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

/// The settings of a new project session.
#[derive(Clone, Debug)]
pub struct NewProjectSession {
    pub request_id: String,
    pub runner: wire::RunnerLabel,
    pub project: String,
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
                    *self = self.reopen().await?;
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

    /// Creates a session of a stored project; a repeat with the same request ID
    /// answers the session it created. Returns its ID and root node.
    pub async fn create_project(
        &mut self,
        new: NewProjectSession,
    ) -> Result<(String, NodeAddress)> {
        match self
            .call(wire::Op::NewProjectSession {
                runner: new.runner,
                project: new.project,
                profile: new.profile,
                template: new.template,
                model: new.model,
                request_id: new.request_id,
                accounts: new.accounts,
            })
            .await?
        {
            Answer::Wire(wire::Answer::Created { session, node, .. }) => Ok((session, node)),
            other => Err(unexpected("new_project_session", &other)),
        }
    }

    /// Attaches `node` and waits for its first page and busy state.
    pub async fn attach(&mut self, node: &NodeAddress) -> Result<View> {
        let mut view = View::new(self.attachment(node).await?, node.clone());
        self.first_page(&mut view).await?;
        Ok(view)
    }

    async fn attachment(&mut self, node: &NodeAddress) -> Result<u64> {
        match self
            .request(v14::Op::Draft(OpV14::Attach {
                node: node.clone(),
                retained: None,
            }))
            .await?
        {
            Answer::V14(v14::AnswerV14::Attached { attachment, .. }) => Ok(attachment),
            other => Err(unexpected("attach", &other)),
        }
    }

    async fn first_page(&mut self, view: &mut View) -> Result<()> {
        (self.resync, self.resync_at, self.older) = (None, None, None);
        let deadline = Instant::now() + ATTACH_WAIT;
        while !view.paged || view.busy.is_none() {
            self.read_into(view, Some(deadline), "the first page")
                .await?;
            if view.outdated() && !view.paged {
                return Err(unreadable("the first page"));
            }
        }
        Ok(())
    }

    /// Attaches the view's node again. Whatever the host still says on the old
    /// attachment, already on its way or not, no longer reaches the view.
    async fn attach_again(&mut self, view: &mut View) -> Result<()> {
        let attachment = self.attachment(&view.node).await?;
        view.attached_again(attachment);
        self.first_page(view).await
    }

    /// Sends an intent on the view's attachment and waits for its answer.
    async fn intent(
        &mut self,
        view: &View,
        intent: SessionIntent,
        client_id: Option<ClientDraftId>,
        blobs: Vec<String>,
    ) -> Result<Answer> {
        self.call(wire::Op::Intent {
            attachment: view.attachment,
            intent,
            client_id,
            blobs,
        })
        .await
    }

    /// Submits a draft once. A connection that fails once the draft may
    /// have left answers [`Error::OutcomeUnknown`]: the host may hold it, so
    /// it is never sent again.
    pub async fn submit(
        &mut self,
        view: &mut View,
        mode: Mode,
        text: String,
        images: Vec<DraftImage>,
    ) -> Result<Sent> {
        let sent = Sent {
            client_id: ClientDraftId::new(),
            mode,
            end: view.committed_end(),
        };
        let client_id = sent.client_id;
        let draft = Draft::new(text, images);
        let mut intent = match mode {
            Mode::Prompt => SessionIntent::Prompt(draft),
            Mode::FollowUp => SessionIntent::FollowUp(draft),
            Mode::Steer => SessionIntent::Steer(draft),
        };
        let taken = wire::take_images(&mut intent, &client_id.to_string());
        // Blobs alone start nothing: a failure here sent no draft.
        for chunk in taken.chunks {
            self.requests.blob(chunk).await?;
        }
        submission(self.intent(view, intent, Some(client_id), taken.ids).await)?;
        Ok(sent)
    }

    /// Judges `view`, then reads frames into it until `tracker` finishes or
    /// `deadline` passes. `progress` sees the view after each frame.
    async fn track(
        &mut self,
        view: &mut View,
        tracker: &mut Tracker,
        until: Until,
        deadline: Option<Instant>,
        progress: &mut dyn FnMut(&View),
    ) -> Result<Finished> {
        // The page can start behind the prompt's row: it is read back to that
        // row before a turn that may be the prompt's is judged, except while
        // the prompt is queued and has none.
        let mut unread = true;
        loop {
            let mut read = Ok(());
            if unread && !tracker.waits_in_queue(view) {
                unread = false;
                read = self.older(view, &|v| tracker.reaches(v)).await;
            }
            if let Some(mut finished) = tracker.step(view, until) {
                // A view that missed the turn's newest rows has none to add to.
                if let Outcome::Ended { seen, .. } = finished.outcome
                    && !view.outdated()
                {
                    // The turn can be too long for the page. What the session
                    // does while its rows are read is not part of it.
                    let end = view.rested;
                    let whole = |v: &View| match finished.start {
                        Some(start) => v.rows.keys().next().is_some_and(|key| *key <= start),
                        None => v.prompt_by(end).is_some(),
                    };
                    match self.older(view, &whole).await {
                        // Only its rows are missing.
                        Err(error) if seen && !error.disconnected() => {}
                        read => read?,
                    }
                    finished.start = finished.start.or_else(|| view.prompt_by(end));
                    if !seen {
                        finished.outcome = Outcome::read(view, finished.start);
                    }
                }
                return Ok(finished);
            }
            if let Err(error) = read {
                // More is to come of a queued prompt and of a turn that runs, is
                // about to, or whose row came meanwhile. An idle wait that goes
                // on has more to come.
                let over = tracker.sent.is_some()
                    && view.idle()
                    && !tracker.waits_in_queue(view)
                    && !tracker.reaches(view)
                    && tracker.starting(view).is_none();
                if error.disconnected() || over {
                    return Err(error);
                }
            }
            let lost = tracker.lost(view);
            let end = deadline.into_iter().chain(lost).min();
            let frame = match self.read_into(view, end, "the turn").await {
                // No turn started: the session is idle.
                Err(Error::Timeout(_)) if end == lost && tracker.sent.is_none() => continue,
                Err(Error::Timeout(_)) if lost.is_some() && end == lost => {
                    let why = "the host does not show which message is this one, \
                        and it may have run, been refused or been deleted";
                    return Ok(tracker.finished(Outcome::Unknown(why.into())));
                }
                Err(Error::Timeout(_)) => return Ok(tracker.finished(Outcome::Deadline)),
                other => other?,
            };
            unread |= (frame.as_ref()).is_some_and(|it| match observed(it, view.attachment) {
                Some(SessionObservation::SetBusy(busy)) => !busy,
                Some(SessionObservation::TurnLifecycle(turn)) => turn.phase != TurnPhase::Admitted,
                _ => false,
            });
            progress(view);
        }
    }

    /// How the last turn of an idle session ended, reading back to its prompt.
    /// An attach never replays the last end, so its rows tell, where they show
    /// it. A turn that starts meanwhile is another one.
    pub async fn last_turn(&mut self, view: &mut View) -> Result<Finished> {
        let end = view.rested;
        self.older(view, &|v| v.prompt_by(end).is_some()).await?;
        let start = view.prompt_by(end);
        Ok(Finished {
            outcome: Outcome::read(view, start),
            start,
            end: None,
            reconnected: false,
        })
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
        let tracker = Tracker::new(view, sent.map(|(sent, _)| sent));
        let follow = self.follow(view, tracker, until, deadline, progress);
        match deadline {
            Some(at) => tokio::time::timeout_at(at, follow)
                .await
                .unwrap_or(Ok(Finished {
                    outcome: Outcome::Deadline,
                    start: None,
                    end: None,
                    reconnected: false,
                })),
            None => follow.await,
        }
    }

    /// Reads the ended turn `finished` names. A row the page cut is read
    /// whole. The turn has ended, so a failure here leaves its outcome
    /// known, only its answer unread.
    pub async fn settle(&mut self, view: &mut View, finished: &Finished) -> Settled {
        let mut rows: Vec<Row> = view.turn(finished.start).into_iter().cloned().collect();
        let ended = matches!(finished.outcome, Outcome::Ended { .. });
        let cut = ended && rows.is_empty() && (finished.start.is_some() || view.has_older());
        // Without its prompt's row only those up to its last are its own.
        if cut
            && let Some(end) = finished
                .end
                .filter(|end| view.prompt_by(Some(*end)).is_none())
        {
            rows = view
                .rows
                .range(..=end)
                .map(|(_, row)| row.clone())
                .collect();
        }
        let mut unread = None;
        let mut text = None;
        if view.outdated() {
            // The newest rows held may be an earlier turn's.
            rows.clear();
            let error = unreadable("a message that may hold it");
            unread = Some(format!("its answer could not be read: {error}"));
        } else if let Some(row) = answer_row(&rows.iter().collect::<Vec<_>>()) {
            match self.whole(view, row).await {
                Ok(Row {
                    row: TranscriptRow::Assistant { text: answer },
                    ..
                }) => text = Some(answer),
                Ok(_) => {}
                Err(error) => unread = Some(format!("its answer could not be read: {error}")),
            }
        } else if cut {
            unread = Some("its answer could not be read: its rows did not come".into());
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
            // A new connection can be to another build of the host. One that
            // names no rows still tells when a turn known by now ends.
            let caps = &self.welcome().caps;
            if tracker.sent.is_some()
                && tracker.turn.is_none()
                && !caps.iter().any(|cap| cap == v14::ROW_ORIGINS)
            {
                let mut finished = tracker.finished(Outcome::Unknown(OLDER_HOST.into()));
                finished.reconnected = reconnected;
                return Ok(finished);
            }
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
            if tracker.sent.is_none() {
                self.older(&mut fresh, &|v| v.last_prompt().is_some())
                    .await?;
            }
            tracker.resume(view, &mut fresh);
            *view = fresh;
            progress(view);
        }
    }

    /// Opens a new connection to the same host and attaches `node`, with a
    /// growing pause between attempts.
    async fn reattach(&mut self, node: &NodeAddress) -> Result<View> {
        let mut pause = Duration::from_secs(1);
        let mut attempt = 1;
        loop {
            let opened = match self.reopen().await {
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

    /// Reads one message into `view` by `deadline`, if any; `None` when it was
    /// unreadable. A frame that ends the view's attachment is an error.
    /// Meanwhile it sees the view's resync through, whether or not a message
    /// arrives.
    async fn read_into(
        &mut self,
        view: &mut View,
        deadline: Option<Instant>,
        what: &'static str,
    ) -> Result<Option<HostFrame>> {
        loop {
            // The wait runs from the failure until a snapshot ends it.
            self.resync_at = (view.resync_pause())
                .map(|pause| self.resync_at.unwrap_or_else(|| Instant::now() + pause));
            let answer = async {
                match &mut self.resync {
                    Some(pending) => pending.answer().await,
                    None => std::future::pending().await,
                }
            };
            let (frame, effect) = tokio::select! {
                biased;
                answer = answer => {
                    self.resync = None;
                    view.resync_answered(answer.is_ok());
                    (None, Effect::Ignored)
                }
                () = until(self.resync_at) => {
                    self.resync_at = None;
                    (None, view.resync_again())
                }
                event = self.events.next() => match event? {
                    Event::Frame(frame) => {
                        let effect = view.apply(&frame);
                        (Some(frame), effect)
                    }
                    Event::Skipped(skipped) => {
                        (self.report)(&skipped);
                        view.skipped(&skipped);
                        return Ok(None);
                    }
                },
                () = until(deadline) => return Err(Error::Timeout(what)),
            };
            match effect {
                Effect::Ended(why) => {
                    return Err(Error::Closed(format!("the attachment ended: {why}")));
                }
                Effect::Resync => {
                    // Failed until it is sent: the caller may stop waiting
                    // before that.
                    view.resync_answered(false);
                    self.resync = Some(self.requests.send(view.resync()?).await?);
                    view.resync_again();
                }
                Effect::Ignored | Effect::Applied(_) => {}
            }
            if frame.is_some() {
                return Ok(frame);
            }
        }
    }

    /// Prepends older pages until `enough` holds or none is left. A
    /// baseline that lands meanwhile keeps the rows already read.
    pub async fn older(&mut self, view: &mut View, enough: &dyn Fn(&View) -> bool) -> Result<()> {
        while !enough(view) {
            // A page an earlier call stopped waiting for is still to come.
            if !view.loading_older() {
                let Some(op) = view.older() else {
                    break;
                };
                // Not loading until it is sent: the caller may stop waiting
                // before that.
                view.older_failed(None);
                let pending = self.requests.send(op).await?;
                // The page of a request whose caller left during its write
                // comes too late now.
                view.older_failed(Some(pending.id() - 1));
                view.older();
                self.older = Some((pending.id(), Some(pending)));
            }
            let page = self.older_page(view).await;
            let asked = self.older.take();
            if page.is_err() {
                view.older_failed(asked.map(|(id, _)| id));
            }
            page?;
        }
        Ok(())
    }

    /// Waits for the older page asked for, first for the request's answer.
    async fn older_page(&mut self, view: &mut View) -> Result<()> {
        if let Some((_, answer)) = &mut self.older
            && let Some(pending) = answer
        {
            let answered = pending.answer().await;
            let after = pending.after;
            *answer = None;
            let refused = match answered {
                Ok(Answer::V14(v14::AnswerV14::HistoryStarted)) => None,
                Ok(other) => Some(unexpected("older_history", &other)),
                Err(error) => Some(error),
            };
            if let Some(refused) = refused {
                // The view is judged without the page: take what came before.
                while self.events.read < after {
                    self.read_into(view, None, "an older page").await?;
                }
                return Err(refused);
            }
        }
        let deadline = Instant::now() + ATTACH_WAIT;
        while view.loading_older() {
            let read = self.read_into(view, Some(deadline), "an older page");
            if read.await?.is_none() && !view.loading_older() {
                return Err(unreadable("an older page"));
            }
        }
        Ok(())
    }

    /// `row` with its whole body: a row the page cut is read slice by slice.
    /// A dropped connection is replaced, `view` attached again and the row
    /// read again, within the reconnect budget.
    pub async fn whole(&mut self, view: &mut View, row: &Row) -> Result<Row> {
        let mut attempt = 1;
        loop {
            match self.requests.whole(view.attachment, None, row).await {
                Err(error) if error.disconnected() && attempt < RECONNECT_ATTEMPTS => {
                    *view = self.reattach(&view.node.clone()).await?;
                    attempt += 1;
                }
                other => return other,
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
            if let Some(frame) = &frame
                && let Some(observed) = observed(frame, view.attachment)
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
    /// it. A stale revision is refused, not applied. A host with
    /// [`v14::QUEUE_ANSWERS`] says so in its answer, any other after it. After
    /// an edit without that word, a timed out or cancelled one too, the view is
    /// attached again before the next: the word may still come, and would be
    /// taken for the next one's.
    pub async fn edit_queue(
        &mut self,
        view: &mut View,
        intent: SessionIntent,
        id: &str,
    ) -> Result<bool> {
        let caps = &self.welcome().caps;
        if caps.iter().any(|cap| cap == v14::QUEUE_ANSWERS) {
            return match self.control(view, intent).await {
                Ok(()) => Ok(true),
                Err(Error::Refused(refusal)) if refusal.outdated() => Ok(false),
                Err(error) => Err(error),
            };
        }
        if self.undecided == Some(view.attachment) {
            self.attach_again(view).await?;
        }
        self.undecided = Some(view.attachment);
        self.control(view, intent).await?;
        let deadline = Instant::now() + ATTACH_WAIT;
        let applied = self
            .observe(
                view,
                deadline,
                "the queue verdict",
                &mut |observed| match observed {
                    SessionObservation::QueueEditApplied { id: edited } if edited == id => {
                        Some(true)
                    }
                    SessionObservation::QueueEditRefused { id: edited } if edited == id => {
                        Some(false)
                    }
                    _ => None,
                },
            )
            .await?;
        self.undecided = None;
        Ok(applied)
    }
}

fn submission(result: Result<Answer>) -> Result<()> {
    let error = match result {
        Ok(Answer::Wire(wire::Answer::Accepted { .. })) => return Ok(()),
        Ok(other) => unexpected("intent", &other),
        Err(Error::Refused(reason)) if reason.pending() || reason.unknown() => {
            Error::Refused(reason)
        }
        Err(error @ Error::Refused(_)) => return Err(error),
        Err(error) => error,
    };
    Err(Error::OutcomeUnknown(Box::new(error)))
}

#[cfg(test)]
mod tests {
    use plakd_wire_types::observation::QueueDrainState;
    use plakd_wire_types::v14::QueueItem;
    use plakd_wire_types::views::transcript::{Lane, NoticeScope};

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
        push_from(view, row, None, None);
    }

    /// Adds `row` as one of the message `id`, in `turn`.
    fn push_from(
        view: &mut View,
        row: TranscriptRow,
        id: Option<ClientDraftId>,
        turn: Option<&str>,
    ) {
        let anchor = view.rows.keys().next_back().map_or(1, |key| key.anchor + 1);
        view.rows.insert(
            key(anchor),
            Row {
                key: key(anchor),
                row,
                truncated: None,
                origin: id.map(RowOrigin::Message),
                turn: turn.map(Into::into),
                caught_up: false,
            },
        );
    }

    /// A wait for a message sent on `view`, and the message's id.
    fn wait_for(view: &View) -> (Tracker, ClientDraftId) {
        wait_for_a(Mode::Prompt, view)
    }

    fn wait_for_a(mode: Mode, view: &View) -> (Tracker, ClientDraftId) {
        let sent = Sent {
            client_id: ClientDraftId::new(),
            mode,
            end: view.committed_end(),
        };
        let id = sent.client_id;
        (Tracker::new(view, Some(sent)), id)
    }

    /// The host's notice for a turn that needs a recovery.
    fn uncertain() -> TranscriptRow {
        TranscriptRow::error(NoticeScope::Recovery, "the turn's outcome is uncertain")
            .with_remedy(NoticeRemedy::RecoverSession {})
    }

    fn steer(text: &str) -> TranscriptRow {
        TranscriptRow::Steer {
            text: text.into(),
            sent_at_ms: None,
        }
    }

    const BUSY: SessionObservation = SessionObservation::SetBusy(true);
    const IDLE: SessionObservation = SessionObservation::SetBusy(false);

    fn tell(view: &mut View, observed: &SessionObservation) {
        let observed = v14::Observation::unchanged(observed.clone()).unwrap();
        view.apply(&crate::view::tests::event(1, observed));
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
        let (mut tracker, id) = wait_for(&view);
        let mut step = |view: &mut View, turn, phase| {
            tell(view, &lifecycle(turn, phase));
            tracker.step(view, Until::Ended)
        };
        // The running turn ends, and another device's message of the same text
        // runs: neither is the follow-up's.
        assert!(step(&mut view, "t1", TurnPhase::Completed).is_none());
        let other = Some(ClientDraftId::new());
        push_from(&mut view, user("second"), other, Some("t2"));
        assert!(step(&mut view, "t2", TurnPhase::Admitted).is_none());
        assert!(step(&mut view, "t2", TurnPhase::Completed).is_none());
        // The follow-up's row lands, then its turn runs and fails.
        push_from(&mut view, user("second"), Some(id), Some("t3"));
        assert!(step(&mut view, "t3", TurnPhase::Admitted).is_none());
        push(&mut view, assistant("echo second"));
        let finished = step(&mut view, "t3", TurnPhase::Failed);
        let finished = finished.expect("the follow-up's turn ended");
        assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
        assert_eq!(answer(&view, &finished).as_deref(), Some("echo second"));
    }

    /// The host tells only of the latest of several turns that ended between
    /// two reads, and of none that ended before an attach.
    #[test]
    fn a_turn_that_ended_unseen_is_read_from_its_rows_never_timed_out() {
        let later = lifecycle("t2", TurnPhase::Completed);
        for (next, observed) in [
            (None, &IDLE),
            (None, &later),
            (Some(user("theirs")), &later),
            (Some(user("theirs")), &BUSY),
        ] {
            for turn in [Some("t1"), None] {
                let mut view = view_of(vec![user("old"), assistant("echo old")]);
                let (mut tracker, id) = wait_for(&view);
                // Idle before the prompt's row appears is someone else's turn.
                tell(&mut view, &IDLE);
                assert!(tracker.step(&view, Until::Ended).is_none());
                push_from(&mut view, user("new"), Some(id), turn);
                assert!(tracker.step(&view, Until::Ended).is_none());
                tell(&mut view, &BUSY);
                push(&mut view, assistant("partial"));
                push(&mut view, TranscriptRow::Interrupted);
                assert!(tracker.step(&view, Until::Ended).is_none());
                let same = next.is_none();
                if let Some(next) = next.clone() {
                    push_from(&mut view, next, Some(ClientDraftId::new()), Some("t2"));
                    push(&mut view, assistant("other"));
                }
                tell(&mut view, observed);
                let finished = tracker.step(&view, Until::Ended);
                if turn.is_none() && same && *observed == later {
                    // It may be the prompt's own.
                    assert_eq!(finished.map(|finished| finished.outcome), None);
                    continue;
                }
                let finished = finished.expect("the prompt's turn is over");
                if turn.is_some() {
                    assert_eq!(finished.outcome, ended(TurnPhase::Cancelled, false));
                    assert_eq!(answer(&view, &finished).as_deref(), Some("partial"));
                } else {
                    assert!(matches!(finished.outcome, Outcome::Unknown(_)));
                }
            }
        }
    }

    #[test]
    #[expect(clippy::assert_is_empty, reason = "a turn's rows, not a value")]
    fn a_prompt_the_session_refused_ends_the_wait_with_its_own_notice() {
        let refused = "prompt was not admitted: the session is busy";
        let withdrawn = "prompt was withdrawn before it started";
        let doubt = "prompt was not admitted: its outcome is unknown";
        for (text, outcome) in [
            (refused, Outcome::Rejected(refused.into())),
            (withdrawn, Outcome::Withdrawn),
            (doubt, Outcome::Unknown(doubt.into())),
        ] {
            let mut view = view_of(vec![user("old"), assistant("echo old")]);
            let (mut tracker, id) = wait_for(&view);
            let notice = || TranscriptRow::error(NoticeScope::Turn, text);
            // Another device's, and one that does not say whose it is.
            push_from(&mut view, notice(), Some(ClientDraftId::new()), None);
            push(&mut view, notice());
            assert!(tracker.step(&view, Until::Admitted).is_none());
            push_from(&mut view, notice(), Some(id), None);
            let finished = tracker.step(&view, Until::Admitted).unwrap();
            assert!(view.turn(finished.start).is_empty());
            assert_eq!(finished.outcome, outcome);
        }
    }

    /// The host kept no row of the prompt's turn when it showed the next one.
    #[test]
    fn a_turn_without_a_row_left_did_not_complete_as_far_as_is_known() {
        let mut view = view_of(vec![user("old")]);
        let (mut tracker, id) = wait_for(&view);
        push_from(&mut view, user("mine"), Some(id), Some("t1"));
        assert!(tracker.step(&view, Until::Ended).is_none());
        push_from(&mut view, user("theirs"), None, Some("t2"));
        view.rows.retain(|key, _| key.anchor > 2);
        let finished = tracker.step(&view, Until::Ended).unwrap();
        assert_eq!(finished.outcome, ended(TurnPhase::Unresolved, false));
    }

    #[test]
    fn a_steer_belongs_to_the_turn_it_joined() {
        // Sent into t1, it came too late for it and joined t2.
        let mut view = view_of(vec![user("long"), assistant("working")]);
        let (mut tracker, id) = wait_for(&view);
        tell(&mut view, &lifecycle("t1", TurnPhase::Completed));
        assert!(tracker.step(&view, Until::Ended).is_none());
        push_from(&mut view, user("next"), None, Some("t2"));
        push_from(&mut view, steer("faster"), Some(id), Some("t2"));
        let admitted = tracker.step(&view, Until::Admitted).unwrap();
        assert_eq!(admitted.outcome, Outcome::Admitted);
        assert!(tracker.step(&view, Until::Ended).is_none());
        tell(&mut view, &lifecycle("t2", TurnPhase::Failed));
        let finished = tracker.step(&view, Until::Ended).unwrap();
        assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
    }

    #[test]
    fn only_a_definitive_refusal_says_that_nothing_was_done() {
        let client_id = ClientDraftId::new();
        let unavailable = |detail: &str| wire::RequestRefusal::SessionUnavailable {
            detail: detail.into(),
        };
        for (refusal, unknown) in [
            (wire::RequestRefusal::DraftPending { client_id }, true),
            (unavailable(wire::OUTCOME_UNKNOWN), true),
            (unavailable("the host drains"), false),
        ] {
            let refusal = crate::Refusal(refusal.try_into().unwrap());
            let result = submission(Err(Error::Refused(refusal)));
            let told = matches!(result, Err(Error::OutcomeUnknown(_)));
            assert_eq!(told, unknown, "{result:?}");
        }
    }

    #[test]
    fn a_queued_prompt_is_known_by_its_id_and_missed_once_it_is_gone() {
        let mut view = view_of(vec![]);
        let (mut tracker, id) = wait_for(&view);
        let mut show = |view: &mut View, id: &str, rejected| {
            let item = QueueItem {
                id: id.into(),
                rejected,
                images: vec![],
                revision: 1,
                // The host cuts a long text and tells images by their number.
                text: "same…".into(),
                truncated: true,
                image_count: 1,
            };
            view.queue = Some((vec![item], QueueDrainState::RestoredPaused));
            let admitted = tracker.step(view, Until::Admitted);
            let lost = tracker.lost(view).is_some();
            (admitted.map(|finished| finished.outcome), lost)
        };
        let id = id.to_string();
        assert_eq!(show(&mut view, "other", false), (None, false));
        assert_eq!(show(&mut view, &id, true), (None, false));
        assert_eq!(
            show(&mut view, &id, false),
            (Some(Outcome::Admitted), false)
        );
        assert_eq!(show(&mut view, "other", false), (None, true));
        assert_eq!(
            show(&mut view, &id, false),
            (Some(Outcome::Admitted), false)
        );
    }

    /// A session whose prompt waits to start is not idle, and its last turn is
    /// not that prompt's.
    #[tokio::test(start_paused = true)]
    async fn an_idle_wait_follows_a_prompt_that_has_not_started() {
        let old = || vec![user("old"), assistant("echo old")];
        let waits = || TranscriptRow::prompt_waiting("claude needs a sign-in", None);
        let refused = "prompt was not admitted: the line stopped";
        let withdrawn = "prompt was withdrawn before it started";
        for later in [false, true] {
            for (notice, outcome) in [
                (Some(withdrawn), Outcome::Withdrawn),
                (Some(refused), Outcome::Rejected(refused.into())),
                (None, ended(TurnPhase::Failed, true)),
            ] {
                let mut view = view_of(old());
                tell(&mut view, &IDLE);
                assert!(view.idle());
                push(&mut view, waits());
                assert!(!view.idle());
                let mut tracker = Tracker::new(&view, None);
                assert!(tracker.step(&view, Until::Ended).is_none());
                assert_eq!(tracker.lost(&view), None, "it may wait for days");

                view.rows.pop_last();
                if later {
                    // The host tells what came of it a moment later.
                    assert!(tracker.step(&view, Until::Ended).is_none());
                    assert!(tracker.lost(&view).is_some());
                }
                if let Some(text) = notice {
                    push(&mut view, TranscriptRow::error(NoticeScope::Turn, text));
                } else {
                    push(&mut view, user("new"));
                    assert!(tracker.step(&view, Until::Ended).is_none());
                    push(&mut view, assistant("echo new"));
                    tell(&mut view, &lifecycle("t2", TurnPhase::Failed));
                    tell(&mut view, &IDLE);
                }
                let finished = tracker.step(&view, Until::Ended).unwrap();
                assert_eq!(finished.outcome, outcome);
                let answered = notice.is_none().then(|| "echo new".to_owned());
                assert_eq!(answer(&view, &finished), answered);
            }
        }
        // Its turn can fail before the prompt has a row, as when the history
        // could not be compacted for it. The end of the turn before it, told
        // while it waits, is not its own.
        for error in [false, true] {
            let mut view = view_of(old());
            push(&mut view, waits());
            let mut tracker = Tracker::new(&view, None);
            tell(&mut view, &lifecycle("t1", TurnPhase::Completed));
            tell(&mut view, &IDLE);
            assert!(tracker.step(&view, Until::Ended).is_none());
            view.rows.pop_last();
            assert!(tracker.step(&view, Until::Ended).is_none());
            tell(&mut view, &lifecycle("t2", TurnPhase::Admitted));
            if error {
                push(&mut view, TranscriptRow::error(NoticeScope::Turn, "failed"));
            }
            tell(&mut view, &lifecycle("t2", TurnPhase::Failed));
            tell(&mut view, &IDLE);
            let finished = tracker.step(&view, Until::Ended).unwrap();
            assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
            assert_eq!(answer(&view, &finished), None, "not the earlier answer");
        }
        // Another prompt started after an earlier one had waited.
        let mut view = view_of(vec![waits(), user("old"), assistant("echo old")]);
        tell(&mut view, &IDLE);
        assert!(view.idle());

        push(&mut view, waits());
        let mut tracker = Tracker::new(&view, None);
        assert!(tracker.step(&view, Until::Ended).is_none());
        view.rows.pop_last();
        assert!(tracker.step(&view, Until::Ended).is_none());
        tokio::time::advance(STARTS_WITHIN).await;
        let finished = tracker.step(&view, Until::Ended).unwrap();
        assert!(matches!(finished.outcome, Outcome::Unknown(_)));
    }

    /// The time that a prompt has can run out after the view was judged and
    /// before the timer is set. The timer is set all the same, so the view is
    /// judged again at once.
    #[tokio::test(start_paused = true)]
    async fn a_time_that_runs_out_between_two_looks_still_ends_the_wait() {
        for (sends, within) in [(false, STARTS_WITHIN), (true, SHOWN_WITHIN)] {
            let mut view = view_of(vec![user("old")]);
            tell(&mut view, &IDLE);
            let (mut tracker, id) = wait_for(&view);
            if !sends {
                tracker = Tracker::new(&view, None);
            }
            let item = QueueItem {
                rejected: false,
                id: id.to_string(),
                revision: 1,
                text: "next".into(),
                images: Vec::new(),
                truncated: false,
                image_count: 0,
            };
            for items in [vec![item], Vec::new()] {
                view.queue = Some((items, QueueDrainState::LiveAutoDrain));
                assert!(tracker.step(&view, Until::Ended).is_none());
            }
            let by = Instant::now() + within;
            assert_eq!(tracker.lost(&view), Some(by), "{sends}");
            let short = Duration::from_millis(1);
            tokio::time::advance(within.saturating_sub(short)).await;
            assert!(tracker.step(&view, Until::Ended).is_none());
            tokio::time::advance(short).await;
            assert_eq!(tracker.lost(&view), Some(by), "{sends}");
            assert_eq!(tracker.step(&view, Until::Ended).is_none(), sends);
        }
    }

    /// Another device can delete a follow-up before this one saw it queued. No
    /// other message can be deleted, and one that waits to start is not lost.
    #[test]
    fn a_follow_up_never_seen_in_the_queue_is_missed_once_the_session_is_idle() {
        for mode in [Mode::FollowUp, Mode::Prompt, Mode::Steer] {
            let mut view = view_of(vec![user("x")]);
            let (mut tracker, _) = wait_for_a(mode, &view);
            // The host did not tell of the queue yet.
            view.busy = Some(false);
            assert_eq!(tracker.lost(&view), None);
            view.queue = Some((Vec::new(), QueueDrainState::LiveAutoDrain));
            assert_eq!(tracker.lost(&view).is_some(), mode == Mode::FollowUp);
            view.busy = Some(true);
            assert_eq!(tracker.lost(&view), None);
            view.busy = Some(false);
            let waits = "prompt has not started: the runner is offline";
            push(&mut view, TranscriptRow::warning(NoticeScope::Retry, waits));
            assert_eq!(tracker.lost(&view), None);
        }
    }

    /// The host may not know whose message it refused, or which steer it is
    /// that a turn took.
    #[test]
    fn a_row_that_names_no_message_puts_an_idle_wait_in_doubt() {
        let refusal = TranscriptRow::error(NoticeScope::Turn, "prompt was not admitted: busy");
        for row in [refusal, steer("mine"), user("mine")] {
            let mut view = view_of(vec![row.clone()]);
            let (mut tracker, id) = wait_for(&view);
            view.busy = Some(false);
            assert_eq!(tracker.lost(&view), None);
            push_from(&mut view, row.clone(), Some(ClientDraftId::new()), None);
            push(&mut view, assistant("done"));
            assert_eq!(tracker.lost(&view), None);
            push(&mut view, row.clone());
            assert!(tracker.lost(&view).is_some());
            view.busy = Some(true);
            assert_eq!(tracker.lost(&view), None);
            view.busy = Some(false);
            push_from(&mut view, user("mine"), Some(id), Some("t1"));
            assert!(tracker.step(&view, Until::Ended).is_none());
            assert_eq!(tracker.lost(&view), None);
        }
    }

    /// The host does not say that the session was busy when a turn began and
    /// ended between two of its reads.
    #[test]
    fn an_idle_wait_reports_the_last_end_it_saw() {
        for busy in [true, false] {
            let mut view = view_of(vec![user("a"), assistant("old"), user("x")]);
            tell(&mut view, &lifecycle("t0", TurnPhase::Cancelled));
            tell(&mut view, &IDLE);
            let mut tracker = Tracker::new(&view, None);
            // Idle before anything ran is not the end of a turn.
            assert!(tracker.step(&view, Until::Ended).is_none());
            if busy {
                tell(&mut view, &BUSY);
                assert!(tracker.step(&view, Until::Ended).is_none());
            }
            tell(&mut view, &lifecycle("t1", TurnPhase::Failed));
            if busy {
                assert!(tracker.step(&view, Until::Ended).is_none());
                tell(&mut view, &IDLE);
            }
            let finished = tracker.step(&view, Until::Ended).unwrap();
            assert_eq!(finished.start, view.last_prompt());
            assert_eq!(answer(&view, &finished), None);
            assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
        }
    }

    /// An attach does not tell how a turn ended before it, so the end of the
    /// turn before that one says nothing of it.
    #[test]
    fn an_idle_wait_never_takes_an_earlier_end_for_that_of_the_last_turn() {
        let next = |row| vec![user("b"), assistant("half"), row];
        for (rows, turn, outcome) in [
            (
                next(uncertain()),
                Some("t2"),
                ended(TurnPhase::RecoveryRequired, false),
            ),
            (
                next(TranscriptRow::Interrupted),
                Some("t2"),
                ended(TurnPhase::Cancelled, false),
            ),
            // A wake's row, and any row of an older host, names no turn.
            (
                next(uncertain()),
                None,
                ended(TurnPhase::RecoveryRequired, false),
            ),
            (vec![], None, ended(TurnPhase::Completed, true)),
        ] {
            let [mut view, mut fresh] = [(); 2].map(|()| {
                let mut view = View::new(1, node());
                push_from(&mut view, user("a"), Some(ClientDraftId::new()), Some("t1"));
                push(&mut view, assistant("done"));
                tell(&mut view, &BUSY);
                view
            });
            let mut tracker = Tracker::new(&view, None);
            tell(&mut view, &lifecycle("t1", TurnPhase::Completed));
            assert!(tracker.step(&view, Until::Ended).is_none());
            for row in rows {
                push_from(&mut fresh, row, None, turn);
            }
            tell(&mut fresh, &IDLE);
            tracker.resume(&mut view, &mut fresh);
            let finished = tracker.step(&fresh, Until::Ended).unwrap();
            assert_eq!(finished.start, fresh.last_prompt());
            assert_eq!(finished.outcome, outcome);
        }
    }

    /// A new attach says that the session is idle, and the prompt's turn begins
    /// before the wait goes on.
    #[test]
    fn a_turn_that_begins_after_a_new_attach_is_not_over() {
        let mut view = view_of(vec![user("old")]);
        let (mut tracker, id) = wait_for(&view);
        assert!(tracker.step(&view, Until::Ended).is_none());
        let mut fresh = view_of(vec![user("old")]);
        tell(&mut fresh, &IDLE);
        push_from(&mut fresh, user("new"), Some(id), Some("t1"));
        tracker.resume(&mut view, &mut fresh);
        assert!(tracker.step(&fresh, Until::Ended).is_none());
        tell(&mut fresh, &IDLE);
        let finished = tracker.step(&fresh, Until::Ended).unwrap();
        assert_eq!(finished.outcome, ended(TurnPhase::Completed, false));
        // An idle wait ends: a turn may have run between the two.
        let mut tracker = Tracker::new(&fresh, None);
        assert!(tracker.step(&fresh, Until::Ended).is_none());
        tracker.resume(&mut fresh, &mut view);
        tell(&mut view, &IDLE);
        assert!(tracker.step(&view, Until::Ended).is_some());
        // Unless one was queued: the new attachment has not told of it yet.
        let item = QueueItem {
            rejected: false,
            id: ClientDraftId::new().to_string(),
            revision: 1,
            text: "next".into(),
            images: Vec::new(),
            truncated: false,
            image_count: 0,
        };
        view.queue = Some((vec![item], QueueDrainState::LiveAutoDrain));
        assert!(tracker.step(&view, Until::Ended).is_none());
        let mut fresh = view_of(vec![user("old")]);
        tell(&mut fresh, &IDLE);
        tracker.resume(&mut view, &mut fresh);
        assert!(tracker.step(&fresh, Until::Ended).is_none());
    }

    /// The host that a dropped connection comes back to can be an older one,
    /// which names no rows, once the turn is known. One that names them can
    /// show the prompt first there, and refuse to show what came before it.
    #[tokio::test]
    async fn a_turn_is_followed_to_the_host_a_dropped_connection_comes_back_to() {
        for known in [true, false] {
            let ended_wait = followed(known).await;
            assert!(ended_wait.reconnected);
            let failed = ended(TurnPhase::Failed, true);
            assert_eq!(ended_wait.outcome, failed, "{known}");
        }
    }

    async fn followed(known: bool) -> Finished {
        use crate::view::tests::{event, newest, sent};
        use futures_util::{SinkExt as _, StreamExt as _};
        use serde_json::{Value, json};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let config = serde_json::from_value(json!({ "url": url })).unwrap();
        let host = crate::Host::new("test".into(), config).unwrap();
        let tell = |seq, observed| event(seq, v14::Observation::unchanged(observed).unwrap());
        let server = async {
            let mut prompt: Option<String> = None;
            for first in [true, false] {
                let caps: &[&str] = if first || !known {
                    &[v14::ROW_ORIGINS]
                } else {
                    &[]
                };
                let stream = listener.accept().await.unwrap().0;
                let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                socket.next().await.unwrap().unwrap();
                let welcome = json!({"frame":"welcome","proto":14,"binary_id":"test",
                    "extension":null,"host_generation":1,"state_key":"test","caps":caps});
                let mut said = vec![welcome];
                let mut asked = async |said: &mut Vec<Value>| -> Value {
                    for frame in said.drain(..) {
                        let frame = Message::text(frame.to_string());
                        socket.send(frame).await.unwrap();
                    }
                    let request = socket.next().await.unwrap().unwrap();
                    serde_json::from_slice(&request.into_data()).unwrap()
                };
                let frame = |frame: HostFrame| serde_json::to_value(frame).unwrap();
                let answer = |to: &Value, answer: Value| json!({"frame":"response","id":to["id"],"outcome":{"ok":answer}});
                let attach = asked(&mut said).await;
                let mode = json!({"mode":"first_page"});
                let attached = json!({"answer":"attached","attachment":1,"transcript":mode});
                said.push(answer(&attach, attached));
                let named = |mut page: v14::Baseline, id: &str| {
                    let item = page.items.last_mut().unwrap();
                    item.row.0 = user("go on");
                    item.origin = RowOrigin::message(id);
                    item.turn = Some("t1".into());
                    frame(sent(page))
                };
                if let Some(id) = &prompt {
                    if known {
                        said.push(frame(sent(newest(2, 0, &[(1, "hello"), (2, "go on")]))));
                    } else {
                        said.push(named(newest(2, 8, &[(9, "go on")]), id));
                    }
                    said.push(frame(tell(1, BUSY)));
                    said.push(frame(tell(2, lifecycle("t1", TurnPhase::Failed))));
                    let read = asked(&mut said).await;
                    let refused = json!({"refused":{"refusal":"cursor_expired"}});
                    said.push(json!({"frame":"response","id":read["id"],"outcome":refused}));
                    // Until the client is done.
                    asked(&mut said).await;
                    return;
                }
                said.push(frame(sent(newest(1, 0, &[(1, "hello")]))));
                said.push(frame(tell(1, IDLE)));
                let submitted = asked(&mut said).await;
                let id = submitted["op"]["client_id"].as_str().unwrap();
                said.push(answer(
                    &submitted,
                    json!({"answer":"accepted","duplicate":false}),
                ));
                if known {
                    said.push(named(newest(2, 0, &[(1, "hello"), (2, "go on")]), id));
                }
                prompt = Some(id.to_owned());
                for frame in said.drain(..) {
                    let frame = Message::text(frame.to_string());
                    socket.send(frame).await.unwrap();
                }
                socket.close(None).await.unwrap();
            }
        };
        let client = async {
            let mut connection = Connection::open(&host, "test").await.unwrap();
            let mut view = connection.attach(&node()).await.unwrap();
            let sent = connection.submit(&mut view, Mode::Prompt, "go on".into(), Vec::new());
            let sent = Some((sent.await.unwrap(), Until::Ended));
            connection.wait(&mut view, sent, None, &mut |_| {}).await
        };
        tokio::select! {
            ended = client => ended.unwrap(),
            () = server => unreachable!("the client is done first"),
        }
    }

    #[test]
    fn an_idle_wait_goes_on_while_the_queue_drains_and_ends_when_it_is_held() {
        let mut view = view_of(vec![user("x")]);
        let mut tracker = Tracker::new(&view, None);
        let queue = |view: &mut View, id: Option<&str>, drain| {
            let item = |id: &str| QueueItem {
                rejected: false,
                id: id.into(),
                revision: 1,
                text: "next".into(),
                images: Vec::new(),
                truncated: false,
                image_count: 0,
            };
            let items = id.map(item).into_iter().collect();
            let queue = v14::ObservationV14::QueueSnapshot { items, drain };
            let queue = v14::Observation::Draft(queue);
            view.apply(&crate::view::tests::event(1, queue));
        };
        let mut goes_on = |view: &View| tracker.step(view, Until::Ended).is_none();
        tell(&mut view, &BUSY);
        queue(&mut view, Some("q1"), QueueDrainState::LiveAutoDrain);
        tell(&mut view, &lifecycle("t1", TurnPhase::Completed));
        assert!(goes_on(&view));
        // Idle between a turn and the follow-up the session starts next.
        tell(&mut view, &IDLE);
        assert!(goes_on(&view));
        // The host empties the queue to dispatch it before the turn starts.
        queue(&mut view, None, QueueDrainState::LiveAutoDrain);
        assert!(goes_on(&view));
        tell(&mut view, &lifecycle("t2", TurnPhase::Admitted));
        assert!(goes_on(&view));
        tell(&mut view, &BUSY);
        assert!(goes_on(&view));
        queue(&mut view, Some("q2"), QueueDrainState::LiveAutoDrain);
        tell(&mut view, &lifecycle("t2", TurnPhase::Failed));
        tell(&mut view, &IDLE);
        assert!(goes_on(&view));
        // The host holds the drain: the session stays idle with it queued.
        queue(&mut view, Some("q2"), QueueDrainState::RestoredPaused);
        let finished = tracker.step(&view, Until::Ended).unwrap();
        assert_eq!(finished.outcome, ended(TurnPhase::Failed, true));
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
            truncated: false,
            image_count: 0,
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
            origin: None,
            turn: None,
            caught_up: false,
        };
        let two = row(
            "look\n[image: png 1280x720 412 KB]\n[image: gif 1x1 1 KB]",
            None,
        );
        assert!(two.shows("look", 2));
        assert!(!two.shows("look", 1));
        assert!(!two.shows("look", 0));
        // With no text the row is the image lines alone.
        assert!(row("[image: a.png]", None).shows("", 1));
        assert!(!row("look again", None).shows("look", 0));
        // A row the page cut is a prefix of the prompt.
        assert!(row("long pro", Some(9)).shows("long prompt text", 0));
        assert!(!row("other", Some(9)).shows("long prompt text", 0));
        // It can be cut anywhere in its image lines.
        for lines in [
            "",
            "\n",
            "\n[ima",
            "\n[image: png 1x",
            "\n[image: png]\n[im",
        ] {
            let cut = row(&format!("long{lines}"), Some(9));
            assert!(cut.shows("long", 2), "{lines:?}");
        }
        assert!(!row("long\n[image: png 1x", Some(9)).shows("long", 0));
        assert!(!row("longer", Some(9)).shows("long", 1));
        // An older host gave a message without text the names of its images.
        let named = row(
            "[image: a.png]\n[image: b.gif]\n[image: png 1x1 1 KB]\n[image: gif 1x1 1 KB]",
            None,
        );
        assert!(named.shows("", 2));
        assert!(!named.shows("", 1));
        assert!(!named.shows("", 3));
        assert!(!named.shows("look", 2));
    }

    #[test]
    fn the_rows_of_a_turn_tell_its_phase_and_not_that_of_a_refused_message() {
        let failed = || TranscriptRow::error(NoticeScope::Turn, "the model failed");
        let given_up = || {
            let text = "plakd: recovered an interrupted turn; nothing ran";
            TranscriptRow::warning(NoticeScope::Recovery, text)
        };
        // The host offers a recovery in the refusal of a line that stopped.
        let refused = || {
            TranscriptRow::error(NoticeScope::Turn, "prompt was not admitted: it stopped")
                .with_remedy(NoticeRemedy::RecoverSession {})
        };
        let withdrawn = || {
            let text = "prompt was withdrawn before it started";
            TranscriptRow::error(NoticeScope::Queue, text)
        };
        for (rows, phase) in [
            (vec![assistant("fine")], TurnPhase::Completed),
            (vec![failed()], TurnPhase::Failed),
            (
                vec![failed(), TranscriptRow::Interrupted],
                TurnPhase::Cancelled,
            ),
            (vec![uncertain()], TurnPhase::RecoveryRequired),
            (vec![uncertain(), given_up()], TurnPhase::RecoveryRequired),
            (vec![given_up()], TurnPhase::Cancelled),
            (
                vec![refused(), assistant("fine"), withdrawn()],
                TurnPhase::Completed,
            ),
            (vec![refused(), failed()], TurnPhase::Failed),
        ] {
            let mut view = view_of(vec![user("x")]);
            for row in rows {
                push(&mut view, row);
            }
            assert_eq!(
                read_phase(&view.turn(view.last_prompt())),
                phase,
                "{view:?}"
            );
        }
    }
}
