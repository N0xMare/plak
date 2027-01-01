//! The state behind a Plak UI, without a UI, a socket or a clock.
//!
//! A UI owns one [`Client`]. It passes in each [`Action`] with the current
//! time and redraws what the returned [`Change`]s name.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use plak_client::view::Row;
use plak_client::{Answer, Body, Call, Event, Skipped};
use plakd_wire_types::intent::{DraftImage, SessionIntent};
use plakd_wire_types::projects::{CAPABILITY, Repository};
use plakd_wire_types::sign_in::CAPABILITY as SIGN_INS;
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14, OpV14};
use plakd_wire_types::valid_account;
use plakd_wire_types::views::transcript::RowKey;
use plakd_wire_types::wire::{self, BlobChunk, ClientDraftId};
use plakd_wire_types::workspace_view::{WorkspaceReadError, WorkspaceRefusal};

mod accounts;
mod agents;
mod archive;
mod controls;
mod fetched;
mod folder;
mod limit;
mod link;
mod machines;
mod messages;
mod new_session;
mod notices;
mod open;
mod processes;
mod projects;
mod recovery;
mod sessions;
pub mod settings;
pub mod sign_in;
mod transcript;

use archive::Archive;
use controls::Controls;
use messages::Outbox;
use notices::Notices;
use processes::Processes;
use recovery::Repair;
use settings::{Settings, SettingsAction};
use sign_in::{SignIn, SignInAction, SignIns};

pub use accounts::{
    Account, AccountStatus, Accounts, Family, Figure, Fix, Gateway, GatewayState, Limit, Limits,
    Period, Reset, Usage, Used,
};
pub use agents::{Agent, AgentAction, AgentState, AgentWork, Agents};
pub use controls::Control;
pub use fetched::Fetched;
pub use folder::{
    ChangeKind, Content, Diff, File, Folder, FolderAction, FolderPart, Listing, ROOT, Text,
    file_named,
};
pub use limit::{
    AccountStep, Cause, Choice, Left, Problem, RootAccount, Seen, Standing, step_refusal,
};
pub use link::{Link, LinkEvent};
pub use machines::{
    Last, Monitor, Monitored, ProcessOrder, TelemetrySource, Watch, listed_processes, tight,
};
pub use messages::{Message, SendState};
pub use new_session::{
    Folders, FoundFolder, Gone, NewSession, Pick, Place, Plan, Requirement, Start, Suits,
};
pub use notices::{News, Notice};
pub use open::{Load, Older, Open, Queue, Waiting};
pub use processes::ProcessList;
pub use projects::{Found, Projects};
pub use recovery::Recovery;
pub use sessions::{
    GroupBy, GroupKey, INACTIVE_AFTER, Need, Session, SessionGroup, Sessions, Status,
};
pub use transcript::{
    Cut, Done, Entry, GroupId, ReadState, RowId, Shown, Splice, StepKind, ToolGroup, Work,
};

/// The optional functions of a host that [`Client`] supports, for the Hello of
/// each connection. An older host does not know them: [`Client::offers`] tells
/// which ones this host has.
pub const CAPS: &[&str] = &[
    v14::ROOT_ACCOUNT_CAP,
    v14::QUEUE_ANSWERS,
    v14::ROW_ORIGINS,
    v14::AGENT_UPDATES,
    v14::AGENT_RESULTS,
    CAPABILITY,
    SIGN_INS,
];

/// Something the user did, the connection reported, or time passing.
#[derive(Clone, Debug)]
pub enum Action {
    /// The connection changed.
    Link(LinkEvent),
    /// The host sent a frame that answers no request.
    Frame(HostFrame),
    /// The host sent a message that could not be read.
    Skipped(Skipped),
    /// The answer to [`Change::Request`], or why there is none. Pass it on
    /// also after the connection ended.
    Answered {
        ticket: Ticket,
        /// The request's number on the connection, when it was sent.
        id: Option<u64>,
        answer: Result<Answer, NoAnswer>,
    },
    /// The time of [`Change::Wait`] is over.
    Waited(Ticket),
    /// Group the session list another way.
    GroupBy(GroupBy),
    /// Show this session's transcript. Opening the one already open changes
    /// nothing, except that it tries again after it ended or failed.
    Open(String),
    /// Load the rows before the first one of the open transcript.
    LoadOlder,
    /// Read the whole body of a cut row of the open transcript, while it is
    /// [`Load::Live`].
    ReadRow(RowKey),
    /// The answer to [`Change::ReadRow`]: the whole row, or why it cannot be
    /// read. Every read needs one, also when the connection drops.
    RowRead {
        /// The session that was open when the read was sent.
        session: String,
        /// That of the change.
        agent: Option<String>,
        key: RowKey,
        row: Box<Result<Row, String>>,
    },
    /// Send a message to the open session. It is a prompt while the root agent
    /// is idle. While that works, the message steers it or waits in the queue.
    /// [`Client::messages`] shows it until the session does.
    Send {
        text: String,
        images: Vec<DraftImage>,
        steer: bool,
    },
    /// Send a [`SendState::Unsure`] message of the open session again. The host
    /// takes it only once.
    SendAgain(ClientDraftId),
    /// Forget a message of the open session, unless it is on its way.
    Discard(ClientDraftId),
    /// Do this with the sub-agents of the open session.
    Agent(AgentAction),
    /// Whether to read [`Client::processes`] every few seconds: say so while
    /// the user looks at them. Another session starts without.
    WatchProcesses(bool),
    /// Ask the host to do this.
    Control(Control),
    /// Take a session off the list, unless something may run in it: then
    /// [`Change::StillRuns`] tells, and [`Control::Archive`] does it anyway.
    Archive(String),
    /// Read [`Client::archived`]. It is then read again when sessions left the
    /// list, and on each new connection.
    LoadArchived,
    /// Decide about the account of the open session, as [`RootAccount::seen`]
    /// when the user did. [`Open::account`] shows how it goes. Nothing happens
    /// when the session stands differently by now.
    Account(AccountStep, Seen),
    /// Recover the open session, while [`Client::recovery`] says that it needs
    /// it. No command runs again.
    Recover,
    /// The answer to [`Change::Call`], or why there is none. Every call needs
    /// one.
    Called {
        ticket: Ticket,
        answer: Result<Body, NoAnswer>,
    },
    /// Read [`Client::monitor`] once, also while nothing is watched.
    LoadMachines,
    /// Read [`Client::accounts`] again when they were not read for a minute.
    /// Pass it all the time while they are shown.
    LoadAccounts,
    /// Read this account again now, or all of them, and renew logins that are
    /// due.
    RefreshAccounts(Option<String>),
    /// Sign in to an account, as [`Client::sign_in`] offers.
    SignIn(SignInAction),
    /// Whether the user has the open session in sight: the app is in front and
    /// shows it. Nothing is told of a session they look at.
    Look(bool),
    /// The answer to [`Change::AskToTell`] when the user may be told.
    Tell(Notice),
    /// Keep [`Client::monitor`] up to date with what is in sight, or stop.
    /// Nothing is asked for otherwise.
    Watch(Option<Watch>),
    /// One authenticated direct Tailscale/LAN telemetry snapshot from a runner.
    DirectSnapshot {
        name: String,
        snapshot: Box<plakd_wire_types::machines::DirectSnapshot>,
    },
    /// A direct Tailscale/LAN telemetry stream disconnected; fall back to host polling.
    DirectDisconnected { runner_id: String, name: String },
    /// Read, edit or save [`Client::settings`].
    Settings(SettingsAction),
    /// Call quiet sessions inactive after this many seconds, or never.
    InactiveAfter(Option<u64>),
    /// Read again what [`Client::new_session`] offers, the machines, and the
    /// accounts as [`Action::LoadAccounts`] does.
    LoadNewSession,
    /// Choose something for the new session.
    Pick(Pick),
    /// Look up folders on the machine named `runner`, for
    /// [`NewSession::folders`]: those below the path `text`, or with it in
    /// their name.
    FindFolders { runner: String, text: String },
    /// Look for the repositories of [`Projects::found`], if the host has
    /// projects.
    FindRepositories,
    /// Make a project of this repository, unless it has one, and pick it.
    /// `place` is a clone of it, to be its main folder there.
    AddProject {
        repository: Repository,
        place: Option<Place>,
    },
    /// Make this folder the main one of the planned project, on the planned
    /// machine.
    ConfirmFolder(String),
    /// Start the new session as [`NewSession::plan`] says, open it and send it
    /// this text. The text is only gone after [`Change::Started`].
    Start { text: String },
    /// Send the request of a [`Start::Unsure`] session again.
    StartAgain,
    /// Forget a start that is refused or unsure.
    ForgetStart,
    /// Pick what this listed session was started with, as after
    /// [`Open::clone_failed`]. [`NewSession::task`] has its text.
    PickAgain { session: String },
    /// Do this with [`Client::folder`].
    Folder(FolderAction),
    /// Time passed: sessions become inactive without a message from the host.
    Tick,
}

/// What an action changed, for the UI to redraw or to do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Change {
    /// [`Client::link`].
    Link,
    /// [`Client::sessions`].
    Sessions,
    /// [`Client::skipped`].
    Skipped,
    /// Another session is open.
    Open,
    /// [`Open::load`], [`Open::older`], [`Open::outdated`], [`Open::turn`],
    /// [`Open::waiting`] or [`Open::refreshes`], of the session or its open
    /// sub-agent.
    Load,
    /// These entries of the open transcript. An action returns at most one.
    Transcript(Splice),
    /// Another sub-agent's transcript is open, or none is.
    Agent,
    /// The same as [`Change::Transcript`], of the open sub-agent's.
    AgentTranscript(Splice),
    /// [`Client::agents`], apart from the open transcript.
    Agents,
    /// [`Client::processes`] or [`Client::stopping`].
    Processes,
    /// [`Client::messages`] of this session, open or not, or
    /// [`Client::agent_messages`] of this sub-agent of it.
    Messages {
        session: String,
        agent: Option<String>,
    },
    /// [`Open::queue`].
    Queue,
    /// [`Open::account`].
    Account,
    /// [`Client::recovery`].
    Recovery,
    /// The host did not do this, or may have done it without an answer. It is
    /// told once.
    Failed {
        /// The session that was open when it was asked for, which can be
        /// another one by now.
        session: Option<String>,
        control: Control,
        reason: String,
        /// False when the host may have done it all the same.
        known: bool,
    },
    /// The host gave this queued message of the session the text that this
    /// client asked for. [`Open::queue`] can show it earlier or later, and only
    /// the start of a long one.
    Edited { session: String, id: String },
    /// This session is still on the list: its work would go on out of sight.
    /// The user decides.
    StillRuns {
        session: String,
        /// False when its machine did not say what runs there, so that maybe
        /// nothing does.
        known: bool,
    },
    /// The host took this session off the list, as this client asked.
    Archived { session: String },
    /// [`Client::archived`].
    ArchivedList,
    /// Send these blobs in order and then this request, and pass its answer to
    /// [`Action::Answered`].
    Request {
        ticket: Ticket,
        blobs: Vec<BlobChunk>,
        op: v14::Op,
    },
    /// Call this route and pass its answer to [`Action::Called`]. It needs no
    /// connection.
    Call { ticket: Ticket, call: Call },
    /// [`Client::accounts`]: their list, or what Plak used.
    Accounts,
    /// What was read of one of them.
    Allowance,
    /// [`Client::sign_in`] of any account.
    SignIn,
    /// Somebody signed in to this account through the host, on any device.
    /// Tell the user, who may not know of it.
    SignedIn {
        account: String,
        /// False when nobody can tell whether it worked.
        known: bool,
    },
    /// There is this to tell. When the user wants to hear of it and the system
    /// allows it, which can take as long as they like, pass it to
    /// [`Action::Tell`]. Otherwise it counts as never told.
    AskToTell(Notice),
    /// Tell the user now, who looks at none of these sessions. It can show on a
    /// locked screen: [`Session::title`] may be text of the transcript.
    Tell(Notice),
    /// [`Client::monitor`].
    Monitor,
    /// [`Client::settings`].
    Settings,
    /// [`Client::new_session`].
    NewSession,
    /// The new session exists. It is open, and its first message is in
    /// [`Client::messages`].
    Started,
    /// This part of [`Client::folder`].
    Folder(FolderPart),
    /// Pass [`Action::Waited`] after this time.
    Wait { ticket: Ticket, time: Duration },
    /// Read this row in full with [`plak_client::view::whole`] and pass the
    /// result to [`Action::RowRead`].
    ReadRow {
        attachment: u64,
        /// The sub-agent whose row it is.
        agent: Option<String>,
        row: Box<Row>,
    },
}

/// Why a request has no answer.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NoAnswer {
    /// The host refused it or was not reached: nothing it asked for
    /// happened.
    Refused(String),
    /// The host has no such route, as an older one, or not what it names.
    Missing(String),
    /// The host could not read the session's folder.
    Unread(WorkspaceReadError),
    /// Another device changed it first: nothing happened.
    Outdated(String),
    /// It has the message already and did not decide on it yet.
    Known(String),
    /// It has the message already, sent another way, and does not say what
    /// became of it.
    Bound(String),
    /// None came in time, or an unreadable one: it may have happened.
    Unknown(String),
}

impl From<plak_client::Error> for NoAnswer {
    fn from(error: plak_client::Error) -> Self {
        use plak_client::Error;
        if let Error::Http { status, path, body } = &error
            && path.starts_with("/api/sessions/")
        {
            if let Ok(refusal) = serde_json::from_str::<WorkspaceRefusal>(body) {
                return Self::Unread(refusal.error);
            }
            // A host from before these routes.
            if *status == 404 {
                return Self::Unread(WorkspaceReadError::Unsupported);
            }
        }
        let refusal = match &error {
            Error::Refused(refusal) => step_refusal(refusal),
            _ => None,
        };
        let text = refusal.unwrap_or_else(|| error.to_string());
        match error {
            Error::Refused(refusal) if refusal.pending() => Self::Known(text),
            Error::Refused(refusal) if refusal.bound() => Self::Bound(text),
            Error::Refused(refusal) if refusal.outdated() => Self::Outdated(text),
            Error::Refused(refusal) if refusal.unknown() => Self::Unknown(text),
            Error::Refused(_) | Error::Auth { .. } | Error::Connect { .. } => Self::Refused(text),
            Error::Http { status: 404, .. } => Self::Missing(text),
            Error::Http { status: 412, .. } => Self::Outdated(text),
            // A proxy says these two when it stopped waiting for the host.
            Error::Http { status, .. }
                if (400..500).contains(&status) && !matches!(status, 408 | 499) =>
            {
                Self::Refused(text)
            }
            _ => Self::Unknown(text),
        }
    }
}

impl NoAnswer {
    fn reason(&self) -> &str {
        match self {
            Self::Refused(reason)
            | Self::Missing(reason)
            | Self::Outdated(reason)
            | Self::Known(reason)
            | Self::Bound(reason)
            | Self::Unknown(reason) => reason,
            Self::Unread(error) => folder::why(*error),
        }
    }
}

impl std::fmt::Display for NoAnswer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.reason())
    }
}

const UNEXPECTED: &str = "the host answered something else";

/// The request to do `intent` on `attachment`.
fn intent_op(attachment: u64, intent: SessionIntent) -> Result<v14::Op, String> {
    let intent = wire::Op::Intent {
        attachment,
        intent,
        client_id: None,
        blobs: Vec::new(),
    };
    plak_client::wire::op(intent).map_err(|error| error.to_string())
}

/// Which request or wait an action belongs to. One the client no longer
/// needs, as after the connection dropped, is ignored. A later one is greater.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ticket(u64);

/// What an action changed so far.
#[derive(Debug, Default)]
struct Out {
    changes: Vec<Change>,
    /// The latest ticket.
    last: u64,
}

impl Out {
    fn ticket(&mut self) -> Ticket {
        self.last += 1;
        Ticket(self.last)
    }

    fn request(&mut self, op: v14::Op) -> Ticket {
        self.request_with(op, Vec::new())
    }

    fn request_with(&mut self, op: v14::Op, blobs: Vec<BlobChunk>) -> Ticket {
        let ticket = self.ticket();
        self.changes.push(Change::Request { ticket, blobs, op });
        ticket
    }

    fn call(&mut self, call: Call) -> Ticket {
        let ticket = self.ticket();
        self.changes.push(Change::Call { ticket, call });
        ticket
    }

    /// Notes that the queue changed.
    fn queue(&mut self) {
        if !self.changes.contains(&Change::Queue) {
            self.changes.push(Change::Queue);
        }
    }

    /// Notes that entries were replaced, of the open sub-agent's transcript or
    /// the session's. The caller sees only the last ones, so all that was
    /// replaced becomes one splice.
    fn redraw(&mut self, agent: bool, splice: Option<Splice>) {
        let Some(splice) = splice else {
            return;
        };
        let mut changes = self.changes.iter_mut();
        let held = changes.find_map(|change| match change {
            Change::Transcript(held) if !agent => Some(held),
            Change::AgentTranscript(held) if agent => Some(held),
            _ => None,
        });
        match held {
            Some(held) => *held = held.then(splice),
            None if agent => self.changes.push(Change::AgentTranscript(splice)),
            None => self.changes.push(Change::Transcript(splice)),
        }
    }

    fn wait(&mut self, time: Duration) -> Ticket {
        let ticket = self.ticket();
        self.changes.push(Change::Wait { ticket, time });
        ticket
    }
}

/// Everything a UI shows of one host.
#[derive(Debug, Default)]
pub struct Client {
    link: Link,
    /// The optional functions of the host, as of the latest connection.
    caps: Vec<String>,
    sessions: Sessions,
    open: Option<Open>,
    skipped: bool,
    /// The request for what the host tells only a client that asks for it: the
    /// messages of rows and the size of queued ones. The first attach waits
    /// for its answer.
    extensions: Option<Ticket>,
    /// Whether the host tells it.
    extended: bool,
    /// By session, and sub-agent of it.
    outboxes: BTreeMap<(String, Option<String>), Outbox>,
    agents: Agents,
    processes: Processes,
    controls: Controls,
    repair: Repair,
    archive: Archive,
    accounts: Accounts,
    sign_ins: SignIns,
    notices: Notices,
    monitor: Monitor,
    settings: Settings,
    /// On the heap, so that a future with a client in it stays small.
    new: Box<NewSession>,
    folder: Folder,
    out: Out,
}

impl Client {
    /// Applies `action` at `now`, in Unix seconds.
    pub fn apply(&mut self, action: Action, now: u64) -> Vec<Change> {
        let load = |open: &Open| {
            let (older, outdated) = (open.older(), open.outdated());
            let waiting = open.waiting();
            let waiting = waiting.map(|it| (it.reason.to_owned(), it.login.map(str::to_owned)));
            let load = (open.load().clone(), older, outdated, waiting);
            (load, open.turn().map(str::to_owned), open.refreshes())
        };
        let loads =
            |client: &Self| [&client.open, &client.agents.open].map(|open| open.as_ref().map(load));
        let before = loads(self);
        let account = |open: &Option<Open>| open.as_ref().map(|open| open.root_account().version());
        let account_before = account(&self.open);
        let recovery_before = self.recovery();
        self.act(action, now);
        self.repair.follow(self.needs_recovery());
        let waiting = self.open.as_ref().and_then(Open::waiting);
        if self.accounts.wait_for(waiting.and_then(|it| it.login)) {
            self.out.changes.push(Change::Accounts);
        }
        let attachment = self.open.as_ref().and_then(Open::attachment);
        self.controls.leave(attachment, &mut self.out);
        self.prepare(now);
        if let Some(open) = &mut self.open {
            let ran = before[0]
                .as_ref()
                .is_some_and(|(_, turn, _)| turn.is_some());
            if open.changed_files() || (ran && !open.running()) {
                self.folder.refresh();
            }
            if self.link == Link::Connected && self.extensions.is_none() {
                let row = |id: &str| self.sessions.get(id).or_else(|| self.archive.get(id));
                open.attach(
                    |session| Some(row(session)?.row.node.clone()),
                    self.sessions.groups().is_some() && self.archive.read(),
                    self.extended,
                    &mut self.out,
                );
                // One that is not on the list is most likely archived.
                if self.sessions.groups().is_some()
                    && row(open.session()).is_none()
                    && !self.archive.wanted()
                {
                    self.archive.load(&mut self.out);
                }
            }
            open.pause(&mut self.out);
            self.agents.follow(open, &mut self.out);
            if self.link == Link::Connected {
                self.processes.follow(open.session(), &mut self.out);
            }
        }
        let origins = self.offers(v14::ROW_ORIGINS);
        for open in self.open.iter_mut().chain(&mut self.agents.open) {
            let outbox = self.outboxes.get_mut(&address(open));
            let asks = open.asks();
            if (open.news() || outbox.as_ref().is_some_and(|outbox| outbox.touched()))
                && let Some(told) = open.told(origins)
                && let Some(outbox) = outbox
            {
                outbox.settle(&told, &mut self.out);
                if !asks {
                    outbox.send(&told, &mut self.out);
                }
            }
        }
        self.notices.seen(self.open.as_ref().map(Open::session));
        let connected = self.link == Link::Connected;
        if connected && self.monitor.ask(now, &mut self.out) {
            self.out.changes.push(Change::Monitor);
        }
        self.folder.ask(connected, &mut self.out);
        let mut changes = std::mem::take(&mut self.out.changes);
        // More than one can fail at once, so each is looked at.
        let failed = changes.iter().filter(|change| self.processes.note(change));
        if failed.count() > 0 {
            changes.push(Change::Processes);
        }
        self.outboxes.retain(|(session, agent), outbox| {
            if outbox.changed() {
                let (session, agent) = (session.clone(), agent.clone());
                changes.push(Change::Messages { session, agent });
            }
            !outbox.is_empty()
        });
        if account(&self.open) != account_before && !changes.contains(&Change::Open) {
            changes.push(Change::Account);
        }
        if self.recovery() != recovery_before && !changes.contains(&Change::Open) {
            changes.push(Change::Recovery);
        }
        let waits = self.open.as_ref().and_then(Open::waits);
        if self.sessions.wait(waits, now) && !changes.contains(&Change::Sessions) {
            changes.push(Change::Sessions);
        }
        if loads(self) != before && !changes.contains(&Change::Open) {
            changes.push(Change::Load);
        }
        changes
    }

    /// Opens `session` in place of the open one.
    fn enter(&mut self, session: String) {
        self.folder = self.folder.of(session.clone(), None);
        self.open = Some(Open::new(session, None));
        self.agents = Agents::default();
        self.processes = Processes::default();
        self.repair = Repair::default();
    }

    /// Opens the new session once it exists, and keeps its plan up to date.
    fn prepare(&mut self, now: u64) {
        if let Some((session, text)) = self.new.created() {
            let outbox = self.outboxes.entry((session.clone(), None)).or_default();
            outbox.add(text, Vec::new(), false);
            self.enter(session);
            if let Some(open) = &mut self.open {
                open.made = true;
            }
            self.out.changes.extend([Change::Started, Change::Open]);
        }
        let out = &mut self.out;
        if self.link == Link::Connected && self.extensions.is_none() {
            let projects = self.caps.iter().any(|cap| cap == CAPABILITY);
            self.new.send(projects, out);
        }
        let stands = |change: &Change| {
            let accounts = matches!(change, Change::Accounts | Change::Allowance);
            accounts || matches!(change, Change::Link | Change::SignIn)
        };
        if self.caps.iter().any(|cap| cap == SIGN_INS) && out.changes.iter().any(stands) {
            self.sign_ins.follow(&self.accounts, out);
        }
        let moved = (out.changes.iter()).any(|change| {
            matches!(
                change,
                Change::Sessions | Change::Monitor | Change::Accounts | Change::Allowance
            )
        });
        if (self.new).update(
            &self.sessions,
            &self.monitor,
            &self.accounts,
            moved,
            now,
            out,
        ) {
            out.changes.push(Change::NewSession);
        }
    }

    /// The messages of the open session, made when there is one.
    fn outbox(&mut self) -> Option<&mut Outbox> {
        let address = address(self.open.as_ref()?);
        Some(self.outboxes.entry(address).or_default())
    }

    /// The messages to sub-agent `agent` of the open session, made when there
    /// is one.
    fn agent_outbox(&mut self, agent: String) -> Option<&mut Outbox> {
        let session = self.open.as_ref()?.session().to_owned();
        Some(self.outboxes.entry((session, Some(agent))).or_default())
    }

    fn act_on_agent(&mut self, action: AgentAction) {
        let out = &mut self.out;
        match action {
            AgentAction::Watch => self.agents.watch(),
            AgentAction::Open(agent) => {
                if let Some(open) = &self.open {
                    self.agents.show(open.session(), agent, out);
                }
            }
            AgentAction::Close => self.agents.close(out),
            AgentAction::LoadOlder => {
                if let Some(open) = &mut self.agents.open {
                    open.load_older(out);
                }
            }
            AgentAction::ReadRow(key) => {
                if let Some(open) = &mut self.agents.open {
                    open.read(key, out);
                }
            }
            AgentAction::Send { agent, text } => {
                if let Some(outbox) = self.agent_outbox(agent) {
                    outbox.add(text, Vec::new(), true);
                }
            }
            AgentAction::SendAgain { agent, id } => {
                if let Some(outbox) = self.agent_outbox(agent) {
                    outbox.again(id);
                }
            }
            AgentAction::Discard { agent, id } => {
                if let Some(outbox) = self.agent_outbox(agent) {
                    outbox.discard(id);
                }
            }
        }
    }

    fn act(&mut self, action: Action, now: u64) {
        let out = &mut self.out;
        let change = match action {
            Action::Link(event) => {
                // Whatever it was, the attachment of the old connection is over.
                if let Some(open) = &mut self.open {
                    open.detach();
                }
                self.agents.detach();
                self.outboxes.values_mut().for_each(Outbox::detach);
                self.controls.detach(out);
                self.repair.detach();
                self.monitor.detach();
                self.new.detach();
                self.extensions = None;
                let mut changed = false;
                if let LinkEvent::Connected(caps) = &event {
                    self.notices.connected();
                    self.sign_ins.reconnected();
                    self.accounts.reconnected();
                    changed = self.caps != *caps;
                    self.caps.clone_from(caps);
                    if let Some(open) = &mut self.open
                        && !self.caps.iter().any(|cap| cap == v14::ROOT_ACCOUNT_CAP)
                    {
                        open.forget_account();
                    }
                    self.controls.answers = caps.iter().any(|cap| cap == v14::QUEUE_ANSWERS);
                    self.extensions = Some(out.request(v14::Op::Draft(OpV14::EnableExtensions)));
                    self.folder.refresh();
                    if std::mem::take(&mut self.skipped) {
                        out.changes.push(Change::Skipped);
                    }
                }
                changed |= self.link.apply(event, now);
                changed.then_some(Change::Link)
            }
            Action::Frame(HostFrame::Draft(frame))
                if matches!(*frame, HostFrameV14::Directory { .. }) =>
            {
                let HostFrameV14::Directory { snapshot, rows, .. } = *frame else {
                    return;
                };
                let changed = self.sessions.receive(snapshot, rows, now);
                let listed = |session: &str| self.sessions.get(session).is_some();
                self.archive.returned(listed, out);
                // The host sends all of the list when a session left it.
                if snapshot && self.archive.wanted() {
                    self.archive.load(out);
                }
                let news = self.sessions.changed();
                self.notices.listed(news, &self.sessions, out);
                changed.then_some(Change::Sessions)
            }
            Action::Frame(HostFrame::Draft(frame))
                if matches!(*frame, HostFrameV14::SignIn { .. }) =>
            {
                let HostFrameV14::SignIn { account, known } = *frame else {
                    return;
                };
                if !valid_account(&account) {
                    return;
                }
                self.accounts.refresh(Some(&account), now, out);
                Some(Change::SignedIn { account, known })
            }
            Action::Frame(frame) => {
                if let HostFrame::Draft(draft) = &frame
                    && let HostFrameV14::BlobRefused { id, reason } = &**draft
                {
                    for outbox in self.outboxes.values_mut() {
                        outbox.blob_refused(id, *reason);
                    }
                }
                self.controls.event(&frame, self.open.as_ref(), out);
                self.agents.event(&frame, self.open.as_ref(), out);
                let event = Event::Frame(frame);
                for open in self.open.iter_mut().chain(&mut self.agents.open) {
                    open.event(&event, out);
                }
                None
            }
            Action::Skipped(skipped) => {
                let event = Event::Skipped(skipped);
                for open in self.open.iter_mut().chain(&mut self.agents.open) {
                    open.event(&event, out);
                }
                (!std::mem::replace(&mut self.skipped, true)).then_some(Change::Skipped)
            }
            Action::Answered { ticket, id, answer } => {
                if self.archive.answered(ticket, &answer, out) {
                    return;
                }
                let mut outboxes = self.outboxes.values_mut();
                if self.extensions.take_if(|asked| *asked == ticket).is_some() {
                    self.extended = answer.is_ok();
                } else if !outboxes.any(|outbox| outbox.answered(ticket, &answer))
                    && !self.new.answered(ticket, &answer)
                    && !self.repair.answered(ticket, &answer, out)
                    && !(self.controls).answered(ticket, &answer, self.open.as_mut(), out)
                    && !self.agents.answered(ticket, &answer, out)
                {
                    if let Some(open) = &mut self.agents.open {
                        open.answered(ticket, id, answer.clone(), out);
                    }
                    if let Some(open) = &mut self.open {
                        open.answered(ticket, id, answer, out);
                    }
                }
                None
            }
            Action::Waited(ticket) => {
                let opens = [&self.open, &self.agents.open].into_iter().flatten();
                let live: Vec<_> = (opens.filter(|open| open.live().is_some()))
                    .map(address)
                    .collect();
                for (address, outbox) in &mut self.outboxes {
                    outbox.waited(ticket, live.contains(address));
                }
                if let Some(session) = self.archive.waited(ticket) {
                    self.leave(session, None, now);
                    return;
                }
                self.monitor.waited(ticket);
                self.sign_ins.waited(ticket, out);
                self.controls.waited(ticket, self.open.as_mut(), out);
                self.repair.waited(ticket);
                if !self.notices.waited(ticket, &self.sessions, now, out)
                    && !self.new.waited(ticket, out)
                    && !self.folder.waited(ticket)
                {
                    for open in self.open.iter_mut().chain(&mut self.agents.open) {
                        open.waited(ticket, out);
                    }
                }
                self.processes.waited(ticket);
                None
            }
            Action::GroupBy(by) => self.sessions.group_by(by, now).then_some(Change::Sessions),
            Action::Open(session) => match &mut self.open {
                Some(open) if open.session() == session => {
                    open.retry();
                    if let Some(open) = &mut self.agents.open {
                        open.retry();
                    }
                    None
                }
                _ => {
                    self.enter(session);
                    self.out.changes.push(Change::Open);
                    return;
                }
            },
            Action::LoadOlder => {
                if let Some(open) = &mut self.open {
                    open.load_older(out);
                }
                None
            }
            Action::ReadRow(key) => {
                if let Some(open) = &mut self.open {
                    open.read(key, out);
                }
                None
            }
            Action::RowRead {
                session,
                agent,
                key,
                row,
            } => {
                let open = match agent {
                    Some(_) => &mut self.agents.open,
                    None => &mut self.open,
                };
                let same = |open: &&mut Open| {
                    open.session() == session && open.agent() == agent.as_deref()
                };
                if let Some(open) = open.as_mut().filter(same) {
                    open.row_read(key, *row, out);
                }
                None
            }
            Action::Send {
                text,
                images,
                steer,
            } => {
                if let Some(outbox) = self.outbox() {
                    outbox.add(text, images, steer);
                }
                return;
            }
            Action::SendAgain(id) => {
                if let Some(outbox) = self.outbox() {
                    outbox.again(id);
                }
                return;
            }
            Action::Discard(id) => {
                if let Some(outbox) = self.outbox() {
                    outbox.discard(id);
                }
                return;
            }
            Action::Agent(action) => return self.act_on_agent(action),
            Action::WatchProcesses(watched) => {
                self.processes.watch(watched);
                None
            }
            Action::Control(control) => {
                if let Control::StopProcess { id, .. } = &control {
                    self.processes.stop(id.clone());
                    out.changes.push(Change::Processes);
                }
                if self.link == Link::Connected {
                    self.controls.ask(control, self.open.as_ref(), out);
                } else {
                    let reason = "there is no connection to the host".into();
                    let session = self.open.as_ref().map(|open| open.session().to_owned());
                    out.fail(session, control, reason, true);
                }
                None
            }
            Action::Archive(session) => {
                if self.sessions.get(&session).is_some_and(Session::runs) {
                    let known = true;
                    Some(Change::StillRuns { session, known })
                } else {
                    self.archive.look(session, out);
                    None
                }
            }
            Action::LoadArchived => {
                self.archive.load(out);
                None
            }
            Action::Account(step, seen) => {
                if let Some(open) = &mut self.open {
                    open.settle_account(step, seen, out);
                }
                None
            }
            Action::Recover => {
                if self.needs_recovery().is_some()
                    && let Some(open) = &self.open
                {
                    self.repair.ask(open, &mut self.out);
                }
                return;
            }
            Action::Called { ticket, answer } => {
                if let Some((session, runs)) = self.archive.told(ticket, &answer) {
                    self.leave(session, runs, now);
                    return;
                }
                if self.folder.answered(ticket, &answer, out) {
                    return;
                }
                self.new.called(ticket, &answer, out);
                if (self.sign_ins).answered(ticket, &answer, &mut self.accounts, now, out) {
                    out.changes.push(Change::SignIn);
                    return;
                }
                let change = self.accounts.answered(ticket, &answer, now, out);
                change
                    .or_else(|| {
                        let changed = self.monitor.answered(ticket, &answer, now);
                        changed.then_some(Change::Monitor)
                    })
                    .or_else(|| {
                        let changed = self.settings.answered(ticket, &answer, out);
                        changed.then_some(Change::Settings)
                    })
                    .or_else(|| {
                        let changed = self.processes.answered(ticket, &answer, out);
                        changed.then_some(Change::Processes)
                    })
            }
            Action::Settings(action) => {
                self.settings.act(action, out);
                Some(Change::Settings)
            }
            Action::InactiveAfter(time) => {
                let changed = self.sessions.set_inactive_after(time, now);
                changed.then_some(Change::Sessions)
            }
            Action::LoadMachines => {
                self.monitor.load();
                None
            }
            Action::LoadAccounts => self.accounts.load(now, out).then_some(Change::Accounts),
            Action::RefreshAccounts(name) => {
                self.accounts.refresh(name.as_deref(), now, out);
                self.sign_ins.refresh(name.as_deref(), out);
                Some(Change::Accounts)
            }
            Action::SignIn(action) => self.sign_ins.act(action, out).then_some(Change::SignIn),
            Action::Tell(notice) => {
                self.notices.tell(&notice, &self.sessions, now, out);
                None
            }
            Action::Look(looking) => {
                self.notices.looking = looking;
                None
            }
            Action::Watch(watch) => {
                self.monitor.watch(watch);
                None
            }
            Action::DirectSnapshot { name, snapshot } => {
                let changed = self.monitor.apply_direct(name, *snapshot, now);
                changed.then_some(Change::Monitor)
            }
            Action::DirectDisconnected { runner_id, name } => {
                let changed = self.monitor.direct_disconnected(&runner_id, &name);
                changed.then_some(Change::Monitor)
            }
            Action::LoadNewSession => {
                self.new.load();
                self.monitor.load();
                self.accounts.load(now, out).then_some(Change::Accounts)
            }
            Action::Pick(pick) => {
                self.new.pick(pick);
                None
            }
            Action::FindFolders { runner, text } => {
                self.new.find(runner, text, out);
                None
            }
            Action::FindRepositories => {
                self.new.find_repositories(&self.monitor, out);
                None
            }
            Action::AddProject { repository, place } => {
                self.new.add_project(repository, place, out);
                None
            }
            Action::ConfirmFolder(path) => {
                self.new.confirm_folder(path, out);
                None
            }
            Action::Start { text } => {
                self.new.begin(text, self.link == Link::Connected);
                None
            }
            Action::StartAgain => {
                self.new.again(self.link == Link::Connected);
                None
            }
            Action::ForgetStart => {
                self.new.forget();
                None
            }
            Action::PickAgain { session } => {
                if let Some(session) = self.sessions.get(&session) {
                    self.new.pick_again(&session.row);
                }
                None
            }
            Action::Folder(action) => {
                self.folder.act(action, out);
                None
            }
            Action::Tick => self.sessions.tick(now).then_some(Change::Sessions),
        };
        out.changes.extend(change);
    }

    /// Archives `session` now that its machine told whether a process `runs`,
    /// or did not. A turn can have started meanwhile.
    fn leave(&mut self, session: String, runs: Option<bool>, now: u64) {
        let listed = self.sessions.get(&session).is_some_and(Session::runs);
        let runs = if listed { Some(true) } else { runs };
        if runs == Some(false) {
            let archived = true;
            self.act(Action::Control(Control::Archive { session, archived }), now);
        } else {
            let known = runs.is_some();
            self.out.changes.push(Change::StillRuns { session, known });
        }
    }

    pub const fn link(&self) -> &Link {
        &self.link
    }

    /// Whether the host has this optional function. It is as the latest
    /// connection said, also while there is none; read it again on
    /// [`Change::Link`].
    pub fn offers(&self, cap: &str) -> bool {
        self.caps.iter().any(|offered| offered == cap)
    }

    pub const fn sessions(&self) -> &Sessions {
        &self.sessions
    }

    pub const fn open(&self) -> Option<&Open> {
        self.open.as_ref()
    }

    /// How the open session stands while it needs a recovery; `None` for one
    /// that needs none, that works or that is archived. The list tells, also of
    /// a session whose transcript shows no end of the turn. A turn that was
    /// stopped needs none, and [`Open::clone_failed`] has none.
    pub fn recovery(&self) -> Option<Recovery> {
        self.needs_recovery().map(|_| self.repair.standing())
    }

    fn needs_recovery(&self) -> Option<u64> {
        let open = self.open.as_ref().filter(|open| !open.running())?;
        // The host tells of a failed clone in the same way.
        if open.entries().is_none() || open.clone_failed().is_some() {
            return None;
        }
        let row = &self.session(open.session())?.row;
        recovery::needed(row).filter(|_| !row.archived)
    }

    /// The sub-agents of the open session, once [`AgentAction::Watch`] or
    /// [`AgentAction::Open`] asked for them.
    pub const fn agents(&self) -> &Agents {
        &self.agents
    }

    /// The background processes of the open session, as last read while
    /// [`Action::WatchProcesses`] was on.
    pub const fn processes(&self) -> &Fetched<ProcessList> {
        &self.processes.list
    }

    /// Whether process `id` was stopped with [`Control::StopProcess`] and the
    /// host did not say yet what became of it.
    pub fn stopping(&self, id: &str) -> bool {
        self.processes.stopping(id)
    }

    /// The sessions off the list, newest first, once [`Action::LoadArchived`]
    /// or an open session that is not on the list asked for them.
    pub const fn archived(&self) -> &Fetched<Vec<Arc<Session>>> {
        self.archive.list()
    }

    /// The session with this ID, on the list or archived.
    pub fn session(&self, session: &str) -> Option<&Session> {
        let listed = self.sessions.get(session);
        listed.or_else(|| self.archive.get(session))
    }

    /// The accounts, as of the last [`Action::LoadAccounts`] and
    /// [`Action::RefreshAccounts`].
    pub const fn accounts(&self) -> &Accounts {
        &self.accounts
    }

    /// Where the sign-in to `account` from here is. `None` when it needs none,
    /// or while the host is too old for one: then [`Account::fix`] tells.
    pub fn sign_in(&self, account: &str) -> Option<&SignIn> {
        self.sign_ins.get(account)
    }

    /// What is left of the account `name`, as of the last
    /// [`Action::LoadAccounts`].
    pub fn left<'a>(&'a self, name: &'a str, now: u64) -> Choice<'a> {
        limit::choice(name, &self.accounts, now)
    }

    /// The folder that the open session or one of its sub-agents works in.
    pub const fn folder(&self) -> &Folder {
        &self.folder
    }

    /// The accounts that the open session can move to, those with most left
    /// first. What is left of them is as of the last [`Action::LoadAccounts`].
    pub fn choices(&self, now: u64) -> Vec<Choice<'_>> {
        let root = self.open.as_ref().map(Open::root_account);
        root.map_or_default(|root| limit::choices(root, &self.accounts, now))
    }

    /// Which limit stopped the open session, once [`Client::accounts`] tells.
    pub fn reached(&self) -> Option<&Limit> {
        limit::reached(self.open.as_ref()?.root_account(), &self.accounts)
    }

    /// The machines' readings, as of the last [`Action::Watch`] or
    /// [`Action::LoadMachines`].
    pub const fn monitor(&self) -> &Monitor {
        &self.monitor
    }

    /// How many sessions work on `machine`. An older host does not say, but
    /// the session list tells once it is there.
    pub fn working_sessions(&self, machine: &Monitored) -> Option<usize> {
        let told = machine.working_sessions.map(|told| told as usize);
        told.or_else(|| {
            let sessions = self.sessions.groups()?.iter();
            let sessions = sessions.flat_map(|group| &group.sessions);
            let here = |session: &&Arc<Session>| {
                session.runs() && session.row.runner.runner_id == machine.runner_id
            };
            Some(sessions.filter(here).count())
        })
    }

    /// The host's settings, as of the last [`SettingsAction::Load`], and the
    /// edits of them.
    pub const fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The session that the user prepares.
    pub fn new_session(&self) -> &NewSession {
        &self.new
    }

    /// The messages sent to `session` that it does not show yet, oldest first.
    /// They stay while other sessions are open.
    pub fn messages(&self, session: &str) -> impl Iterator<Item = &Message> {
        self.sent(session, None)
    }

    /// The same as [`Client::messages`], for sub-agent `agent` of `session`.
    pub fn agent_messages(&self, session: &str, agent: &str) -> impl Iterator<Item = &Message> {
        self.sent(session, Some(agent))
    }

    fn sent(&self, session: &str, agent: Option<&str>) -> impl Iterator<Item = &Message> {
        let address = (session.to_owned(), agent.map(str::to_owned));
        let outbox = self.outboxes.get(&address);
        outbox.into_iter().flat_map(Outbox::shown)
    }

    /// Whether the host sent something on this connection that this client
    /// does not know: what is shown may be incomplete, and the app may need an
    /// update.
    pub const fn skipped(&self) -> bool {
        self.skipped
    }
}

/// Where the messages sent to the agent of `open` are kept.
fn address(open: &Open) -> (String, Option<String>) {
    (open.session().to_owned(), open.agent().map(str::to_owned))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
