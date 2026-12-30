//! An open transcript, the root agent's or a sub-agent's: its attachment, and
//! what is asked of the host for it.

use std::collections::BTreeMap;

use plak_client::view::{self, Effect, Ended, Row};
use plak_client::{Answer, Event, Skipped, View};
use plakd_wire_types::SessionObservation;
use plakd_wire_types::intent::SessionIntent;
use plakd_wire_types::notice_remedy::NoticeRemedy;
use plakd_wire_types::observation::QueueDrainState;
use plakd_wire_types::v14::{self, AnswerV14, HostFrame, HostFrameV14, ObservationV14, OpV14};
use plakd_wire_types::views::transcript::{RowKey, TranscriptRow};
use plakd_wire_types::wire::{self, ClientDraftId, NodeAddress};

use crate::limit::{AccountStep, RootAccount, Seen, Standing};
use crate::messages::Told;
use crate::transcript::{Entry, Shown, Splice, ToolGroup, Transcript, Work, may_write};
use crate::{Change, NoAnswer, Out, Ticket, UNEXPECTED, intent_op};

/// How far following an open transcript has come. Rows shown before stay in
/// every state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Load {
    /// It waits for the connection, for the session list, or for its first
    /// page.
    Loading,
    /// Neither the session list nor the archived sessions name it, as when it
    /// was deleted. It loads once one of them does.
    Missing,
    /// The transcript follows the host.
    Live,
    /// The host ended it, as when the session was released. [`Action::Open`]
    /// starts it again.
    ///
    /// [`Action::Open`]: crate::Action::Open
    Ended,
    /// It could not be loaded. [`Action::Open`] and a new connection try again.
    ///
    /// [`Action::Open`]: crate::Action::Open
    Failed { reason: String },
}

/// The rows before the first one shown.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Older {
    /// There are none.
    None,
    /// [`Action::LoadOlder`] loads the next page of them.
    ///
    /// [`Action::LoadOlder`]: crate::Action::LoadOlder
    More,
    Loading,
    /// The last page did not come; it can be asked for again.
    Failed {
        reason: String,
    },
}

/// The messages that wait for the root agent's turn to end.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Queue {
    /// In the order they run. A truncated one shows its start.
    pub items: Vec<v14::QueueItem>,
    /// Whether it waits for [`Control::ResumeQueue`], as after a stop.
    ///
    /// [`Control::ResumeQueue`]: crate::Control::ResumeQueue
    pub paused: bool,
}

/// Why the host has not started a message that it has. It goes on trying,
/// [`Control::TryNow`] has it try at once, and [`Control::Stop`] gives the
/// message back.
///
/// [`Control::TryNow`]: crate::Control::TryNow
/// [`Control::Stop`]: crate::Control::Stop
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Waiting<'a> {
    /// As the host says it.
    pub reason: &'a str,
    /// The account whose sign-in ends the wait.
    pub login: Option<&'a str>,
}

/// What was asked of the host on this connection and is not over.
#[derive(Debug, Default)]
struct Asked {
    attach: Option<Attach>,
    resync: Option<Ticket>,
    /// The wait before the next resync.
    pause: Option<Ticket>,
    older: Option<OlderPage>,
}

#[derive(Debug)]
struct Attach {
    ticket: Ticket,
    node: NodeAddress,
    /// The attachment of the root, which a sub-agent's transcript shares.
    root: Option<u64>,
    /// The events since: the host can send the first page before the caller
    /// passes the answer on.
    early: Vec<Event>,
}

/// The latest request for an older page.
#[derive(Debug)]
struct OlderPage {
    ticket: Ticket,
    op: v14::Op,
    /// Its number, once its answer told.
    id: Option<u64>,
    /// The older pages that came before that. A page names only its request:
    /// it can be of one given up, or of the other transcript of the attachment.
    early: Vec<Event>,
}

/// The host's own first step of a session that begins with a clone.
const CLONE: &str = "clone_repository";

/// The transcript of the open session, or of a sub-agent of it.
#[allow(clippy::struct_excessive_bools, reason = "independent facts")]
#[derive(Debug)]
pub struct Open {
    session: String,
    agent: Option<String>,
    load: Load,
    /// Whether the host just made it, and no list has to name it yet.
    pub(crate) made: bool,
    /// The rows shown. It outlives its attachment.
    view: Option<View>,
    /// Whether the host sends to the view's attachment.
    attached: bool,
    transcript: Transcript,
    /// The turn that ran when the host last said.
    turn: Option<String>,
    /// Whether a step that may have changed files ended.
    changed_files: bool,
    /// The sub-agents that the rows shown tell of.
    agents: Vec<String>,
    queue: Option<Queue>,
    /// Whether the host says which queued messages it cut.
    sized: bool,
    account: RootAccount,
    /// The messages of the prompt rows the host named one for.
    names: BTreeMap<RowKey, ClientDraftId>,
    /// The messages the host said it has, until they are asked for.
    taken: Vec<ClientDraftId>,
    /// Whether the host withdrew the prompt that had not started.
    withdrawn: bool,
    /// What [`works`] said by the last [`Open::told`], unless
    /// rows, the queue or the messages named changed since.
    heard: Option<(Option<bool>, Option<String>)>,
    asked: Asked,
    older_error: Option<String>,
    refreshes: Option<u64>,
}

impl Open {
    /// The transcript of the root agent, or of sub-agent `agent`.
    pub(crate) fn new(session: String, agent: Option<String>) -> Self {
        Self {
            session,
            agent,
            load: Load::Loading,
            made: false,
            view: None,
            attached: false,
            transcript: Transcript::default(),
            turn: None,
            changed_files: false,
            agents: Vec::new(),
            queue: None,
            sized: false,
            account: RootAccount::default(),
            names: BTreeMap::new(),
            taken: Vec::new(),
            withdrawn: false,
            heard: None,
            asked: Asked::default(),
            older_error: None,
            refreshes: None,
        }
    }

    pub fn session(&self) -> &str {
        &self.session
    }

    /// The sub-agent whose transcript this is; `None` for the root agent's.
    pub fn agent(&self) -> Option<&str> {
        self.agent.as_deref()
    }

    pub const fn load(&self) -> &Load {
        &self.load
    }

    /// How often the host sent the whole session since it was opened or
    /// connected again, as of the last [`Control::ReadDelivery`]. The host has
    /// fields for more, such as dropped text, but does not count those: it
    /// always says 0.
    ///
    /// [`Control::ReadDelivery`]: crate::Control::ReadDelivery
    pub const fn refreshes(&self) -> Option<u64> {
        self.refreshes
    }

    pub fn older(&self) -> Older {
        let Some(view) = self.view.as_ref().filter(|view| view.has_older()) else {
            return Older::None;
        };
        match &self.older_error {
            _ if self.load == Load::Live && view.loading_older() => Older::Loading,
            Some(reason) => Older::Failed {
                reason: reason.clone(),
            },
            None => Older::More,
        }
    }

    /// Whether the transcript may miss something although it is live: the host
    /// sent rows this client cannot read, or refused to send them again.
    pub fn outdated(&self) -> bool {
        self.load == Load::Live
            && (self.view.as_ref())
                .is_some_and(|view| view.outdated() || view.resync_pause().is_some())
    }

    /// Whether its agent's own turn runs, as the host last said.
    /// [`Status::Working`] also counts sub-agents and processes.
    ///
    /// [`Status::Working`]: crate::Status::Working
    pub const fn running(&self) -> bool {
        self.turn.is_some()
    }

    /// The turn that [`Open::running`] is about. One can follow another
    /// without a pause.
    pub fn turn(&self) -> Option<&str> {
        self.turn.as_deref()
    }

    /// Whether a step that may have changed files ended since this was asked.
    pub(crate) fn changed_files(&mut self) -> bool {
        std::mem::take(&mut self.changed_files)
    }

    /// Why the repository of its project could not be cloned. The session then
    /// takes no message: [`Action::PickAgain`] prepares another one like it.
    ///
    /// [`Action::PickAgain`]: crate::Action::PickAgain
    pub fn clone_failed(&self) -> Option<&str> {
        let view = self.view.as_ref().filter(|view| !view.has_older())?;
        match &view.rows().next()?.row {
            TranscriptRow::Tool(tool) if tool.name == CLONE && tool.state == "failed" => {
                Some(tool.detail.as_deref().unwrap_or_default())
            }
            _ => None,
        }
    }

    /// Why a message to its root agent has not started, while one waits.
    pub fn waiting(&self) -> Option<Waiting<'_>> {
        if self.running() || matches!(self.load, Load::Ended | Load::Failed { .. }) {
            return None;
        }
        let notice = self.view.as_ref()?.waiting()?;
        let login = match &notice.remedy {
            Some(NoticeRemedy::Login { account }) => account.account(),
            _ => None,
        };
        Some(Waiting {
            reason: notice.waiting()?,
            login,
        })
    }

    /// The queue as the host last sent it; `None` until it did, and for a
    /// sub-agent, which has none.
    pub const fn queue(&self) -> Option<&Queue> {
        self.queue.as_ref()
    }

    /// The account of its root agent; `None` until the host tells, which an
    /// older one never does.
    pub fn account(&self) -> Option<&RootAccount> {
        Some(&self.account).filter(|account| account.known())
    }

    pub(crate) const fn root_account(&self) -> &RootAccount {
        &self.account
    }

    /// The host does not tell of accounts any more.
    pub(crate) fn forget_account(&mut self) {
        self.account = RootAccount::default();
    }

    pub(crate) fn settle_account(&mut self, step: AccountStep, seen: Seen, out: &mut Out) {
        let view = self.view.as_ref().filter(|_| self.load == Load::Live);
        self.account.ask(step, seen, view, out);
    }

    /// Its ID and when it goes on, while it waits for a limit to reset.
    pub(crate) fn waits(&self) -> Option<(&str, u64)> {
        match self.account.standing() {
            _ if matches!(self.load, Load::Ended | Load::Failed { .. }) => None,
            Standing::Waits { until } => Some((&self.session, until)),
            _ => None,
        }
    }

    /// Whether a message must wait for the answer to a step for the account.
    pub(crate) fn asks(&self) -> bool {
        self.account.asks()
    }

    /// The view, while the session is live.
    pub(crate) fn live(&self) -> Option<&View> {
        self.view.as_ref().filter(|_| self.load == Load::Live)
    }

    /// The attachment the host sends to.
    pub(crate) fn attachment(&self) -> Option<u64> {
        let view = self.view.as_ref().filter(|_| self.attached)?;
        Some(view.attachment)
    }

    /// Whether [`Open::told`] says something else than the last time. Most
    /// frames only carry more of a reply.
    pub(crate) fn news(&self) -> bool {
        let Some((busy, turn)) = &self.heard else {
            return true;
        };
        let view = self.view.as_ref();
        let works = view.map(|view| works(view, self.turn.as_deref()));
        works.is_some_and(|works| works != (*busy, turn.as_deref()))
    }

    /// While the session is live: what tells which messages it has. `origins`
    /// is whether the host tells where rows came from.
    pub(crate) fn told(&mut self, origins: bool) -> Option<Told<'_>> {
        let view = self.view.as_ref().filter(|_| self.load == Load::Live)?;
        let (busy, turn) = works(view, self.turn.as_deref());
        let waits = self.waiting().is_some();
        self.heard = Some((busy, turn.map(str::to_owned)));
        Some(Told {
            view,
            busy,
            turn,
            holds: self.account.holds() || waits,
            waits,
            names: &self.names,
            // It does not for the messages to a sub-agent.
            origins: origins && self.agent.is_none(),
            taken: std::mem::take(&mut self.taken),
            withdrawn: std::mem::take(&mut self.withdrawn),
        })
    }

    /// Takes the whole text of a queued message.
    pub(crate) fn queued_text(&mut self, id: &str, revision: u64, text: String, out: &mut Out) {
        let mut items = self.queue.iter_mut().flat_map(|queue| &mut queue.items);
        if let Some(item) = items.find(|item| item.id == id && item.revision == revision) {
            item.text = text;
            item.truncated = false;
            out.queue();
        }
    }

    /// Takes the queue from the view, with the whole texts read before.
    fn take_queue(&mut self, out: &mut Out) {
        let Some((items, drain)) = self.view.as_ref().and_then(|view| view.queue.as_ref()) else {
            return;
        };
        let mut items = items.clone();
        for item in &mut items {
            // An edit replaces the whole message, so any may be cut.
            item.truncated |= !self.sized;
        }
        for item in items.iter_mut().filter(|item| item.truncated) {
            let mut read = self.queue.iter().flat_map(|queue| &queue.items);
            let whole = read.find(|whole| {
                !whole.truncated && item.id == whole.id && item.revision == whole.revision
            });
            if let Some(whole) = whole {
                item.clone_from(whole);
            }
        }
        let paused = *drain == QueueDrainState::RestoredPaused;
        let queue = Some(Queue { items, paused });
        if self.queue != queue {
            self.queue = queue;
            out.queue();
        }
    }

    /// Takes what a frame of the attachment says of the messages sent and of
    /// the account.
    fn note(&mut self, frame: &HostFrame) {
        if let HostFrame::Draft(frame) = frame
            && let HostFrameV14::Event {
                attachment,
                observation,
                client_id,
                ..
            } = &**frame
            && self
                .view
                .as_ref()
                .is_some_and(|view| view.attachment == *attachment)
        {
            match &**observation {
                v14::Observation::Draft(ObservationV14::TranscriptAdmission { row, client_id }) => {
                    self.names.insert(*row, *client_id);
                }
                v14::Observation::Shared(observed) => match &observed.as_inner().0 {
                    SessionObservation::DraftAccepted(_) => self.taken.extend(client_id),
                    SessionObservation::PromptCorrelationReset => self.withdrawn = true,
                    _ => return,
                },
                v14::Observation::Draft(ObservationV14::RootAccount(told)) => {
                    return self.account.tell(told);
                }
                v14::Observation::Draft(_) => return,
            }
            self.heard = None;
        }
    }

    /// The transcript's list in order; `None` until its first page.
    pub fn entries(&self) -> Option<&[Entry]> {
        self.transcript.entries()
    }

    /// The sub-agents that the transcript shown tells of, by their ids.
    pub fn agents(&self) -> &[String] {
        &self.agents
    }

    /// What to draw for a key of [`Open::entries`].
    pub fn show(&self, key: RowKey) -> Option<Shown<'_>> {
        self.transcript.show(key, self.row(key).map(|row| &row.row))
    }

    /// What the steps of `group` did. It looks at each step, so a UI that
    /// draws often keeps the answer until a [`Splice`] names the group.
    ///
    /// [`Splice`]: crate::Splice
    pub fn work(&self, group: &ToolGroup) -> Work {
        let steps = group.steps.iter().filter_map(|key| self.show(*key));
        Work::of(steps.map(|shown| shown.row))
    }

    fn row(&self, key: RowKey) -> Option<&Row> {
        self.view.as_ref()?.row(key)
    }

    /// Forgets everything asked on a connection or attachment that is over.
    pub(crate) fn detach(&mut self) {
        self.asked = Asked::default();
        self.account.detach();
        self.attached = false;
        self.refreshes = None;
        self.older_error = None;
        if self.load != Load::Ended {
            self.load = Load::Loading;
        }
    }

    /// Lets a session that ended or failed load again.
    pub(crate) fn retry(&mut self) {
        if matches!(self.load, Load::Ended | Load::Failed { .. }) {
            self.load = Load::Loading;
        }
    }

    fn fail(&mut self, reason: impl Into<String>) {
        self.detach();
        self.load = Load::Failed {
            reason: reason.into(),
        };
    }

    /// Attaches the session unless it is or is about to be. `node` looks its
    /// address up in the session list and among the archived sessions, once
    /// those are `listed`. `sized` is whether the host says which queued
    /// messages it cut.
    pub(crate) fn attach(
        &mut self,
        node: impl Fn(&str) -> Option<NodeAddress>,
        listed: bool,
        sized: bool,
        out: &mut Out,
    ) {
        let waits = matches!(self.load, Load::Loading | Load::Missing);
        if !waits || self.attached || self.asked.attach.is_some() {
            return;
        }
        let held = self.view.as_ref().map(|view| view.node.clone());
        if let Some(node) = held.or_else(|| node(&self.session)) {
            self.load = Load::Loading;
            self.made = false;
            let ticket = out.request(v14::Op::Draft(OpV14::Attach {
                node: node.clone(),
                retained: None,
            }));
            self.asked.attach = Some(Attach {
                ticket,
                node,
                root: None,
                early: Vec::new(),
            });
            self.sized = sized;
        } else if listed && !self.made {
            self.load = Load::Missing;
        }
    }

    /// Opens the sub-agent's transcript beside `root`, its session's, once that
    /// is live and unless it is or is about to be. The host then stops sending
    /// the one it sent before.
    pub(crate) fn attach_beside(&mut self, root: &Self, out: &mut Out) -> Option<Ticket> {
        if self.load != Load::Loading || self.attached || self.asked.attach.is_some() {
            return None;
        }
        let view = root.live()?;
        let agent_id = self.agent.clone()?;
        let intent = SessionIntent::OpenAgentTranscript { agent_id };
        match intent_op(view.attachment, intent) {
            Ok(op) => {
                let ticket = out.request(op);
                self.asked.attach = Some(Attach {
                    ticket,
                    node: view.node.clone(),
                    root: Some(view.attachment),
                    early: Vec::new(),
                });
                Some(ticket)
            }
            Err(reason) => {
                self.fail(reason);
                None
            }
        }
    }

    /// Takes which turn of the sub-agent runs, which its transcript does not
    /// tell.
    pub(crate) fn follow_turn(&mut self, turn: Option<String>, out: &mut Out) {
        if self.turn == turn {
            return;
        }
        self.turn = turn;
        if let Some(view) = self.view.as_ref().filter(|view| view.paged) {
            let turn = self.turn.as_deref();
            let splice = self.transcript.update(view.rows(), &[], turn);
            self.redraw(splice, out);
        }
    }

    fn redraw(&self, splice: Option<Splice>, out: &mut Out) {
        out.redraw(self.agent.is_some(), splice);
    }

    /// The view, while the host sends to it.
    fn attached(&mut self) -> Option<&mut View> {
        self.view.as_mut().filter(|_| self.attached)
    }

    /// Takes what the host sent outside an answer.
    pub(crate) fn event(&mut self, event: &Event, out: &mut Out) {
        if let Some(attach) = &mut self.asked.attach {
            attach.early.push(event.clone());
            return;
        }
        if !self.attached {
            return;
        }
        if let Some(page) = older_page(event) {
            match &mut self.asked.older {
                Some(older) if older.id.is_none() => {
                    older.early.push(event.clone());
                    return;
                }
                Some(older) if older.id == Some(page) => {}
                _ => return,
            }
        }
        match event {
            Event::Frame(frame) => {
                if let HostFrame::Draft(status) = frame
                    && let HostFrameV14::AttachmentStatus {
                        attachment,
                        baselines_sent,
                        ..
                    } = **status
                    && self.attachment() == Some(attachment)
                {
                    self.refreshes = Some(baselines_sent);
                }
                self.note(frame);
                if let Some(view) = &mut self.view {
                    let effect = view.apply(frame);
                    self.act(effect, out);
                }
            }
            Event::Skipped(skipped) => self.skipped(skipped),
        }
    }

    fn act(&mut self, effect: Effect, out: &mut Out) {
        match effect {
            Effect::Ignored => {}
            Effect::Applied(change) => self.applied(change, out),
            Effect::Resync => {
                let Some(view) = self.attached() else {
                    return;
                };
                match view.resync() {
                    Ok(op) => self.asked.resync = Some(out.request(op)),
                    Err(_) => view.resync_answered(false),
                }
            }
            // The next step of the client attaches it again.
            Effect::Ended(Ended::ResyncRequired) => self.detach(),
            Effect::Ended(Ended::Detached | Ended::Moved(_)) => {
                self.detach();
                self.load = Load::Ended;
            }
        }
    }

    fn applied(&mut self, change: view::Change, out: &mut Out) {
        if change == view::Change::Queue {
            self.take_queue(out);
            self.heard = None;
            return;
        }
        let Some(view) = &self.view else {
            return;
        };
        // The keys whose rows differ from what the transcript has, in order.
        let mut changed = None;
        let mut more = false;
        match change {
            view::Change::State | view::Change::Queue => {}
            view::Change::Text(key) => {
                let text = view.row(key).and_then(|row| row.row.text());
                let splice = text.and_then(|text| self.transcript.grow(key, text));
                self.redraw(splice, out);
                return;
            }
            view::Change::Rows { before, written } => {
                let differs = |key: &RowKey| {
                    let was = before.binary_search_by_key(key, |row| row.key);
                    was.ok().map(|at| &before[at]) != view.row(*key)
                };
                // After a reconnect an older page can hold only known rows.
                more = before.is_empty() && written.is_empty();
                changed = Some(written.into_iter().filter(differs).collect::<Vec<_>>());
                self.load = Load::Live;
                self.heard = None;
            }
        }
        // Until its first page, what the host says of the turn fits rows that
        // are still to come.
        if !view.paged {
            return;
        }
        // The host sends a first page before it says which turn runs. Until
        // then it is the one before, which a waiting reply depends on.
        let turn = match view.busy {
            None => self.turn.as_deref(),
            Some(_) => view.running_turn(),
        };
        if changed.is_none() && turn == self.turn.as_deref() {
            return;
        }
        let changed = changed.unwrap_or_default();
        // Rows before those shown are of older work.
        let first = self.entries().and_then(<[Entry]>::first).map(Entry::key);
        let mut new = changed.iter().filter(|key| Some(**key) > first);
        let wrote = |key: &RowKey| view.row(*key).is_some_and(|row| may_write(&row.row));
        self.changed_files |= first.is_some() && new.any(wrote);
        for row in changed.iter().filter_map(|key| view.row(*key)) {
            if let TranscriptRow::Milestone(event) = &row.row
                && !self.agents.contains(&event.agent_id)
            {
                self.agents.push(event.agent_id.clone());
            }
        }
        let splice = self.transcript.update(view.rows(), &changed, turn);
        let turn = turn.map(str::to_owned);
        self.redraw(splice, out);
        self.turn = turn;
        if more {
            self.load_older(out);
        }
    }

    fn skipped(&mut self, skipped: &Skipped) {
        let Some(view) = self.view.as_mut().filter(|_| self.attached) else {
            return;
        };
        if view.skipped(skipped) {
            if !view.paged {
                self.fail(UNREADABLE);
                return;
            }
            // What the message says of the request is not certain.
            view.older_failed(self.asked.older.take().and_then(|older| older.id));
            self.older_error = Some(UNREADABLE.into());
        }
    }

    /// Takes the answer to a request, or why there is none; `id` is the
    /// request's number, when it went out.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        id: Option<u64>,
        answer: Result<Answer, NoAnswer>,
        out: &mut Out,
    ) {
        if self.account.answered(ticket, &answer) {
            // A message may have waited for it.
            self.heard = None;
            return;
        }
        let asked = &mut self.asked;
        if let Some(attach) = asked.attach.take_if(|asked| asked.ticket == ticket) {
            let attachment = match (answer, attach.root) {
                (Ok(Answer::V14(AnswerV14::Attached { attachment, .. })), None)
                | (Ok(Answer::Wire(wire::Answer::Accepted { .. })), Some(attachment)) => attachment,
                (Ok(_), _) => return self.fail(UNEXPECTED),
                (Err(reason), _) => return self.fail(reason.to_string()),
            };
            match (&mut self.view, &self.agent) {
                (Some(view), _) => view.attached_again(attachment),
                (view, None) => *view = Some(View::new(attachment, attach.node)),
                (view, Some(agent)) => {
                    *view = Some(View::beside(attachment, attach.node, agent.clone()));
                }
            }
            self.attached = true;
            for event in attach.early {
                self.event(&event, out);
            }
        } else if asked.resync.take_if(|asked| *asked == ticket).is_some() {
            if let Some(view) = self.attached() {
                view.resync_answered(answer.is_ok());
            }
        } else if let Some(older) = asked.older.take_if(|older| older.ticket == ticket)
            && let Some(view) = self.attached()
        {
            let error = match answer {
                Ok(Answer::V14(AnswerV14::HistoryStarted)) => {
                    let early = older.early;
                    self.asked.older = Some(OlderPage {
                        ticket,
                        op: older.op,
                        id,
                        early: Vec::new(),
                    });
                    for event in early {
                        self.event(&event, out);
                    }
                    return;
                }
                Ok(_) => UNEXPECTED.into(),
                Err(reason) => reason.to_string(),
            };
            view.older_failed(id);
            // A host that restarted refuses the place from before. The view
            // then has another one to read from.
            if let Some(next) = view.older().filter(|next| *next != older.op) {
                self.ask_older(next, out);
            } else {
                view.older_failed(None);
                self.older_error = Some(error);
            }
        }
    }

    /// Keeps the wait before the next resync going while the view needs it.
    pub(crate) fn pause(&mut self, out: &mut Out) {
        let pause = self.attached().and_then(|view| view.resync_pause());
        self.asked.pause = pause.map(|time| {
            let running = self.asked.pause.take();
            running.unwrap_or_else(|| out.wait(time))
        });
    }

    pub(crate) fn waited(&mut self, ticket: Ticket, out: &mut Out) {
        if self.asked.pause.take_if(|asked| *asked == ticket).is_some()
            && let Some(view) = self.attached()
        {
            let effect = view.resync_again();
            self.act(effect, out);
        }
    }

    pub(crate) fn load_older(&mut self, out: &mut Out) {
        if self.load == Load::Live
            && let Some(op) = self.attached().and_then(View::older)
        {
            self.ask_older(op, out);
        }
    }

    fn ask_older(&mut self, op: v14::Op, out: &mut Out) {
        self.asked.older = Some(OlderPage {
            ticket: out.request(op.clone()),
            op,
            id: None,
            early: Vec::new(),
        });
        self.older_error = None;
    }

    pub(crate) fn read(&mut self, key: RowKey, out: &mut Out) {
        // Attachment numbers start over with each connection.
        if self.load == Load::Live
            && let Some(view) = &self.view
            && let Some(row) = view.row(key)
            && let Some(splice) = self.transcript.ask(key)
        {
            out.changes.push(Change::ReadRow {
                attachment: view.attachment,
                agent: self.agent.clone(),
                row: Box::new(row.clone()),
            });
            self.redraw(Some(splice), out);
        }
    }

    pub(crate) fn row_read(&mut self, key: RowKey, row: Result<Row, String>, out: &mut Out) {
        let page = self.view.as_ref().and_then(|view| view.row(key));
        let row = row.map(|row| row.row);
        let splice = page.and_then(|page| self.transcript.answer(key, &page.row, row));
        self.redraw(splice, out);
    }
}

/// Whether the agent of `view` works, once that is known, and its turn. The
/// view of a sub-agent does not tell; `turn` is what the tree says.
fn works<'a>(view: &'a View, turn: Option<&'a str>) -> (Option<bool>, Option<&'a str>) {
    match view.agent() {
        Some(_) => (Some(turn.is_some()), turn),
        None => (view.busy, view.running_turn()),
    }
}

/// The request whose older page `event` is, or was before it was unreadable.
fn older_page(event: &Event) -> Option<u64> {
    match event {
        Event::Frame(HostFrame::Draft(frame)) => match &**frame {
            HostFrameV14::HistoryPage { id, .. } => Some(*id),
            _ => None,
        },
        Event::Skipped(skipped) if skipped.kind.as_deref() == Some("history_page") => skipped.id,
        _ => None,
    }
}

const UNREADABLE: &str = "the host sent rows this app cannot read";

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
pub(crate) mod tests;
