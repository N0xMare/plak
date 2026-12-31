//! `plak-ui-core` follows a live turn on the real host, over the real wire
//! client. The connection is cut after each message that changes the
//! transcript, one per turn, and the result must be what a fresh load shows.
//! It also sends messages, changes the queue and stops turns, with a second
//! device on the same session and with connections that drop.

use std::collections::{HashMap, HashSet};

use plak_client::connection::{Events, Requests};
use plak_client::wire::Event;
use plak_ui_core::{
    AccountStep, Action, AgentAction, Cause, Change, Client, Control, Entry, LinkEvent, Load,
    NoAnswer, Recovery, RootAccount, RowId, SendState, Standing, Status,
};
use plakd_wire_types::intent::{DraftImage, SessionIntent};
use plakd_wire_types::v14::{HostFrame, HostFrameV14, RowOrigin};
use plakd_wire_types::views::transcript::RowKey;
use plakd_wire_types::wire::{ClientDraftId, NodeAddress};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::accounts::{SECOND, picture, restart};
use super::*;

/// How long the host sends nothing once it waits for the test.
const QUIET: Duration = Duration::from_millis(50);
const LIMIT: Duration = Duration::from_secs(30);
const TIMED_OUT: &str = "the host did not answer in time";
/// Rows at or past this anchor are not stored yet.
const LIVE: u64 = 1 << 63;

/// `kib` KiB that start with `start` and repeat nowhere.
fn long(start: &str, kib: usize) -> String {
    let words = (0..kib * 300).map(|n| n.to_string());
    let mut text = [start.to_owned()]
        .into_iter()
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ");
    text.truncate(kib << 10);
    text
}

/// What the assistant says before its tool, longer than a page carries, and
/// after it, longer than the host keeps of a live reply.
fn replies() -> [String; 2] {
    [long("First", 30), long("Second", 70)]
}

/// The scripted turn: a reply, a tool that waits for the file `tag`, a reply.
/// The one of `process` leaves a process in the background.
pub(super) fn script(tag: &str, begins: bool) -> ScriptStep {
    if tag == "process" {
        return if begins {
            ScriptStep::ToolCall {
                text: None,
                name: "bash".to_owned(),
                args: json!({ "command": "DB_PASSWORD=hunter2hunter2 sleep 300", "timeout": 0 }),
            }
        } else {
            ScriptStep::Text("started".to_owned())
        };
    }
    let [first, second] = replies();
    if begins {
        ScriptStep::ToolCall {
            text: Some(first),
            name: "bash".to_owned(),
            args: json!({ "command": format!("for i in $(seq 1500); do [ -e {tag} ] && break; sleep 0.02; done") }),
        }
    } else {
        ScriptStep::Text(second)
    }
}

/// What becomes of the requests an app sends.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Net {
    #[default]
    Fine,
    /// The host answers, but the answer is lost.
    Deaf,
    /// The host answers, but the app is told later that no answer came in time.
    Late,
    /// They never leave.
    Dead,
}

/// An app without a window: it does what the changes say.
struct App {
    client: Client,
    host: ClientHost,
    link: Option<(Requests, Events)>,
    sender: mpsc::UnboundedSender<Action>,
    answers: mpsc::UnboundedReceiver<Action>,
    /// What each row showed last and whether it was stored, and every tool
    /// step seen.
    seen: HashMap<RowId, (String, bool)>,
    steps: HashSet<RowKey>,
    /// How often the transcript changed.
    redraws: usize,
    net: Net,
    /// The answers taken, and those lost, so far.
    answers_taken: usize,
    lost: Arc<AtomicU64>,
    /// The messages that must show exactly once from now on.
    once: Vec<String>,
    failed: Vec<(Control, String)>,
    /// The text of a reply may go: the host asks for it again, or does not
    /// tell this device which row it became.
    stops: bool,
}

impl App {
    async fn open(host: &ClientHost, session: &str) -> Self {
        let (sender, answers) = mpsc::unbounded_channel();
        let mut app = Self {
            client: Client::default(),
            host: host.clone(),
            link: None,
            sender,
            answers,
            seen: HashMap::new(),
            steps: HashSet::new(),
            redraws: 0,
            net: Net::Fine,
            answers_taken: 0,
            lost: Arc::default(),
            once: Vec::new(),
            failed: Vec::new(),
            stops: false,
        };
        app.act(Action::Open(session.to_owned()));
        app.connect().await;
        app
    }

    /// Connects and waits until the transcript follows the host.
    async fn connect(&mut self) {
        self.connect_with(plak_ui_core::CAPS).await;
    }

    /// Without `caps` the host is like one from before them.
    async fn connect_with(&mut self, caps: &'static [&'static str]) {
        let mut connection = Connection::open_with(&self.host, "ui-core", caps)
            .await
            .unwrap();
        connection.watch(false).await.unwrap();
        let caps = connection.welcome().caps.clone();
        self.link = Some(connection.split());
        self.act(Action::Link(LinkEvent::Connected(caps)));
        self.until("the first page", |app| *app.load() == Load::Live)
            .await;
        while self.step().await {}
    }

    fn cut(&mut self) {
        self.link = None;
        self.act(Action::Link(LinkEvent::Lost("cut".to_owned())));
    }

    fn load(&self) -> &Load {
        self.client.open().unwrap().load()
    }

    fn act(&mut self, action: Action) {
        let listed = matches!(
            &action,
            Action::Frame(HostFrame::Draft(frame)) if matches!(**frame, HostFrameV14::Directory { .. })
        );
        for change in self.client.apply(action, gw_now_ms() / 1000) {
            let requests = self.link.as_ref().map(|(requests, _)| requests.clone());
            let sender = self.sender.clone();
            match change {
                Change::Request { ticket, blobs, op } => {
                    let requests = requests.unwrap();
                    let (net, lost) = (self.net, Arc::clone(&self.lost));
                    if net == Net::Dead {
                        continue;
                    }
                    tokio::spawn(async move {
                        for blob in blobs {
                            // The request after it fails too.
                            let _ = requests.blob(blob).await;
                        }
                        let (id, answer) = match requests.send(op).await {
                            Ok(mut pending) => (Some(pending.id()), pending.answer().await),
                            Err(error) => (None, Err(error)),
                        };
                        if net == Net::Deaf {
                            lost.fetch_add(1, Ordering::SeqCst);
                            return;
                        }
                        let mut answer = answer.map_err(NoAnswer::from);
                        if net == Net::Late {
                            tokio::time::sleep(QUIET * 10).await;
                            answer = Err(NoAnswer::Unknown(TIMED_OUT.to_owned()));
                        }
                        let _ = sender.send(Action::Answered { ticket, id, answer });
                    });
                }
                Change::ReadRow {
                    attachment,
                    agent,
                    row,
                } => {
                    let requests = requests.unwrap();
                    let session = self.client.open().unwrap().session().to_owned();
                    tokio::spawn(async move {
                        let whole = requests.whole(attachment, agent.as_deref(), &row).await;
                        let whole = whole.map_err(|error| error.to_string());
                        let _ = sender.send(Action::RowRead {
                            session,
                            agent,
                            key: row.key,
                            row: Box::new(whole),
                        });
                    });
                }
                Change::Transcript(_) => self.redraws += 1,
                // A message the host took waits for its row, and a recovery for
                // the list.
                Change::Wait { ticket, time }
                    if self.messages().next().is_some()
                        || self.client.recovery() == Some(Recovery::UnderWay) =>
                {
                    tokio::spawn(async move {
                        tokio::time::sleep(time).await;
                        let _ = sender.send(Action::Waited(ticket));
                    });
                }
                Change::Failed {
                    control, reason, ..
                } => self.failed.push((control, reason)),
                // What the list tells waits to be told, and nobody is here to
                // tell it to. The transcript must not wait.
                Change::Wait { .. } if listed => {}
                Change::Wait { .. } | Change::Skipped => panic!("{change:?}"),
                _ => {}
            }
        }
        self.check();
    }

    /// No row disappears, loses text or is there twice.
    fn check(&mut self) {
        let mut now = HashMap::new();
        let mut steps = HashSet::new();
        for entry in self.entries() {
            match entry {
                Entry::Row { id, key } => {
                    let text = self.row(*key).text().unwrap_or_default().to_owned();
                    let row = (text, key.anchor < LIVE);
                    assert!(now.insert(*id, row).is_none(), "twice: {id:?}");
                }
                Entry::Group(group) => steps.extend(&group.steps),
            }
        }
        for (id, (before, stored)) in &self.seen {
            let Some((text, _)) = now.get(id) else {
                assert!(self.stops && !stored, "gone: {id:?}, {before:.40}");
                continue;
            };
            assert!(text.starts_with(&**before), "lost text: {id:?}");
        }
        for start in ["First", "Second"] {
            let count = now
                .values()
                .filter(|(text, _)| text.starts_with(start))
                .count();
            assert!(count < 2, "{start} is shown twice");
        }
        assert!(self.steps.is_subset(&steps), "a step is gone");
        (self.seen, self.steps) = (now, steps);
        for text in &self.once {
            assert_eq!(self.count(text), 1, "{text}");
        }
    }

    fn session(&self) -> &str {
        self.client.open().unwrap().session()
    }

    /// What was sent and does not show yet.
    fn messages(&self) -> impl Iterator<Item = (&str, &SendState)> {
        let messages = self.client.messages(self.session());
        messages.map(|message| (&*message.text, &message.state))
    }

    fn queue(&self) -> Vec<&str> {
        let queue = self.client.open().unwrap().queue().into_iter();
        let items = queue.flat_map(|queue| &queue.items);
        items.map(|item| &*item.text).collect()
    }

    /// The ID and revision of the queued message `text`.
    fn queued(&self, text: &str) -> (String, u64) {
        let queue = self.client.open().unwrap().queue().unwrap();
        let item = queue.items.iter().find(|item| item.text == text).unwrap();
        (item.id.clone(), item.revision)
    }

    /// What users said, in order.
    fn said(&self) -> Vec<&str> {
        let rows = self.entries().iter().filter_map(|entry| match entry {
            Entry::Row { key, .. } => Some(self.row(*key)),
            Entry::Group(_) => None,
        });
        rows.filter(|row| {
            matches!(
                row,
                TranscriptRow::User { .. } | TranscriptRow::Steer { .. }
            )
        })
        .filter_map(TranscriptRow::text)
        .collect()
    }

    /// Whether the reply `text` is stored and no turn runs. It need not be the
    /// last: a steer moves the tool that runs to the background, and its end
    /// starts another turn.
    fn replied(&self, text: &str) -> bool {
        let reply = TranscriptRow::assistant(text);
        let stored = |entry: &Entry| matches!(entry, Entry::Row { key, .. } if key.anchor < LIVE && *self.row(*key) == reply);
        !self.running() && self.entries().iter().any(stored)
    }

    fn running(&self) -> bool {
        self.client.open().unwrap().running()
    }

    /// How often the message `text` shows, wherever it is.
    fn count(&self, text: &str) -> usize {
        let sent = self.messages().map(|(text, _)| text);
        let shown = self.said().into_iter().chain(self.queue()).chain(sent);
        shown.filter(|shown| *shown == text).count()
    }

    fn send(&mut self, text: &str, steer: bool) {
        self.act(Action::Send {
            text: text.to_owned(),
            images: Vec::new(),
            steer,
        });
    }

    fn account(&self) -> &RootAccount {
        self.client.open().unwrap().account().unwrap()
    }

    /// The user decides for `step` as this device shows it.
    fn decide(&mut self, step: AccountStep) {
        let seen = self.account().seen();
        self.act(Action::Account(step, seen));
    }

    /// [`App::decide`], which never reaches the host.
    fn lose(&mut self, step: AccountStep) {
        self.net = Net::Dead;
        self.decide(step);
        self.net = Net::Fine;
        assert!(self.account().busy());
    }

    /// [`App::decide`], which the host does, while its answer is lost. That is
    /// no doubt about what it showed, also after the connection is cut.
    async fn decide_late(&mut self, step: AccountStep) {
        self.net = Net::Late;
        self.decide(step);
        self.net = Net::Fine;
        self.until("end without a doubt", |app| {
            !app.account().busy() && app.account().problem().is_none()
        })
        .await;
        self.cut();
        self.connect().await;
        assert_eq!(self.account().problem(), None);
    }

    fn standing(&self) -> Standing<'_> {
        self.account().standing()
    }

    /// Whether the root agent runs on `account`, with nothing left to decide.
    fn free_on(&self, account: &str) -> bool {
        self.account().name() == account && self.standing() == Standing::Free
    }

    fn control(&mut self, control: Control) {
        self.act(Action::Control(control));
    }

    /// The only message that does not show yet: its ID.
    fn unsure(&self) -> ClientDraftId {
        let messages: Vec<_> = self.client.messages(self.session()).collect();
        let [message] = messages[..] else {
            panic!("{messages:?}");
        };
        assert!(
            matches!(message.state, SendState::Unsure { .. }),
            "{message:?}"
        );
        message.id
    }

    /// Sends `text`, loses the answer and the connection. The host has the
    /// message only if `arrives`.
    async fn send_and_drop(&mut self, text: &str, steer: bool, arrives: bool) {
        self.net = if arrives { Net::Deaf } else { Net::Dead };
        let lost = self.lost.load(Ordering::SeqCst);
        self.send(text, steer);
        let wait = async {
            while arrives && self.lost.load(Ordering::SeqCst) == lost {
                tokio::time::sleep(QUIET).await;
            }
        };
        assert!(
            timeout(LIMIT, wait).await.is_ok(),
            "the host did not answer"
        );
        self.net = Net::Fine;
        self.cut();
        self.unsure();
    }

    fn entries(&self) -> &[Entry] {
        self.client.open().unwrap().entries().unwrap_or_default()
    }

    fn row(&self, key: RowKey) -> &TranscriptRow {
        self.client.open().unwrap().show(key).unwrap().row
    }

    /// Takes one message or answer; false once the host is quiet.
    async fn step(&mut self) -> bool {
        let (_, events) = self.link.as_mut().unwrap();
        let action = tokio::select! {
            answer = self.answers.recv() => {
                self.answers_taken += 1;
                answer.unwrap()
            }
            event = events.next() => match event.unwrap() {
                Event::Frame(frame) => Action::Frame(frame),
                Event::Skipped(skipped) => Action::Skipped(skipped),
            },
            () = tokio::time::sleep(QUIET) => return false,
        };
        self.act(action);
        true
    }

    async fn until(&mut self, what: &str, done: impl Fn(&Self) -> bool) {
        let wait = async {
            while !done(self) {
                self.step().await;
            }
        };
        let ended = timeout(LIMIT, wait).await.is_ok();
        let messages: Vec<_> = self.messages().collect();
        let load = self.load();
        assert!(
            ended,
            "no {what}: {load:?}, {messages:?}, {:?}, runs: {}",
            self.said(),
            self.running()
        );
    }

    /// Whether the turn is over and everything it said is stored.
    fn finished(&self) -> bool {
        let last = self.entries().last();
        matches!(last, Some(Entry::Row { key, .. })
            if key.anchor < LIVE && self.row(*key).text().is_some_and(|text| text.starts_with("Second")))
    }

    /// Every row with its whole text; a group is its steps.
    async fn whole(&mut self) -> Vec<Vec<(RowKey, TranscriptRow)>> {
        let entries = self.entries().iter();
        let entries: Vec<Vec<RowKey>> = entries
            .map(|entry| match entry {
                Entry::Row { key, .. } => vec![*key],
                Entry::Group(group) => {
                    assert_eq!(group.latest, None, "it still runs");
                    group.steps.clone()
                }
            })
            .collect();
        let cut = |app: &Self, key| app.client.open().unwrap().show(key).unwrap().cut.is_some();
        for key in entries.iter().flatten() {
            if cut(self, *key) {
                self.act(Action::ReadRow(*key));
                self.until("whole row", |app| !cut(app, *key)).await;
            }
        }
        let read = |keys: Vec<RowKey>| {
            keys.into_iter()
                .map(|key| (key, self.row(key).clone()))
                .collect()
        };
        entries.into_iter().map(read).collect()
    }
}

/// What the host waits for, one after the other.
struct Gates<'a> {
    stack: &'a E2eStack,
    file: PathBuf,
    opened: usize,
}

impl Gates<'_> {
    /// Lets the host go on to its next gate.
    async fn open(&mut self) {
        let hold = &self.stack.gateway.state.hold;
        match self.opened {
            0 | 2 => {
                timeout(LIMIT, hold.wait_entered()).await.unwrap();
                hold.release_now();
                if self.opened == 0 {
                    hold.arm();
                }
            }
            1 => fs::write(&self.file, "").unwrap(),
            _ => return,
        }
        self.opened += 1;
    }
}

/// Where the turn stood when the connection was cut.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum At {
    /// The first reply has just begun, or is all there.
    FirstBegins,
    FirstEnds,
    /// It waits for its tool, which runs.
    ToolRuns,
    FirstStored,
    /// The host keeps no more of the second reply until it is stored.
    SecondAtLimit,
    Else,
}

impl At {
    fn of(app: &App) -> Self {
        let [first, _] = replies();
        let text = |key: &RowKey| app.row(*key).text().unwrap_or_default();
        match app.entries() {
            [.., Entry::Row { key, .. }] if key.anchor >= LIVE => match text(key) {
                "First" => Self::FirstBegins,
                text if text == first => Self::FirstEnds,
                text if text.starts_with("Second") && text.len() == 64 << 10 => Self::SecondAtLimit,
                _ => Self::Else,
            },
            [.., Entry::Row { key, .. }, Entry::Group(group)]
                if key.anchor >= LIVE && group.latest.is_some() =>
            {
                Self::ToolRuns
            }
            [.., Entry::Row { key, .. }, Entry::Group(_)] if first.starts_with(text(key)) => {
                Self::FirstStored
            }
            _ => Self::Else,
        }
    }
}

/// A new session, and the connection that made it.
async fn session(stack: &E2eStack) -> (Connection, String, NodeAddress) {
    let mut control = Connection::open(&stack.client_host, "control")
        .await
        .unwrap();
    let runner = control.runner("devbox").await.unwrap();
    let (session, node) = control
        .create(NewSession {
            request_id: uuid::Uuid::new_v4().to_string(),
            runner,
            workspace: stack.workspace.display().to_string(),
            profile: None,
            template: Some("coder".to_owned()),
            model: None,
            accounts: Vec::new(),
        })
        .await
        .unwrap();
    (control, session, node)
}

/// Runs the scripted turn in a new session and cuts the connection once, when
/// `when` first says so, with the host going on while the client is `away` or
/// not. Answers where that was, if the turn came there.
async fn cut_turn(
    stack: &E2eStack,
    tag: &str,
    away: bool,
    when: impl Fn(&App) -> bool,
) -> Option<At> {
    let (mut control, session, node) = session(stack).await;
    let mut app = Box::new(App::open(&stack.client_host, &session).await);
    while app.step().await {}
    app.redraws = 0;

    stack.gateway.state.hold.arm();
    let mut gates = Gates {
        stack,
        file: stack.workspace.join(tag),
        opened: 0,
    };
    let mut view = control.attach(&node).await.unwrap();
    let prompt = format!("follow {tag}");
    control
        .submit(&mut view, Mode::Prompt, prompt.clone(), Vec::new())
        .await
        .unwrap();

    let mut at = None;
    let turn = async {
        while !app.finished() {
            if at.is_none() && when(&app) {
                at = Some(At::of(&app));
                app.cut();
                if away {
                    gates.open().await;
                    tokio::time::sleep(QUIET).await;
                }
                app.connect().await;
            }
            if !app.step().await {
                gates.open().await;
            }
        }
        while app.step().await {}
    };
    assert!(
        timeout(LIMIT, turn).await.is_ok(),
        "{tag}: the turn did not end"
    );

    let shown = app.whole().await;
    let mut fresh = App::open(&stack.client_host, &session).await;
    assert_eq!(shown, fresh.whole().await, "{tag}");
    let texts = shown
        .iter()
        .filter(|rows| !matches!(rows[..], [(_, TranscriptRow::Tool(_))]));
    let texts: Vec<_> = texts.map(|rows| rows[0].1.text().unwrap()).collect();
    let [first, second] = replies();
    assert_eq!(texts, [prompt, first, second], "{tag}");
    at
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_shows_a_live_turn_cut_at_any_message_as_a_fresh_load_does() {
    let stack = E2eStack::start().await;
    for away in [false, true] {
        let mut seen = HashSet::new();
        for cut in 0.. {
            let tag = format!("go-{away}-{cut}");
            let Some(at) = cut_turn(&stack, &tag, away, |app| app.redraws == cut).await else {
                break;
            };
            seen.insert(at);
        }
        // The host can send two changes as one, so a turn can pass a point by.
        for at in [
            At::FirstBegins,
            At::FirstEnds,
            At::ToolRuns,
            At::FirstStored,
            At::SecondAtLimit,
        ] {
            for again in 0.. {
                if seen.contains(&at) {
                    break;
                }
                assert!(again < 5, "never cut at {at:?}, away: {away}");
                let tag = format!("go-{away}-{at:?}-{again}");
                seen.extend(cut_turn(&stack, &tag, away, |app| At::of(app) == at).await);
            }
        }
    }
    stack.shutdown().await;
}

/// Lets two devices take what the host sends until both are `done`.
async fn both(apps: &mut [App; 2], what: &str, done: impl Fn(&App) -> bool) {
    let wait = async {
        while !apps.iter().all(&done) {
            for app in &mut *apps {
                app.step().await;
            }
        }
    };
    let ended = timeout(LIMIT, wait).await.is_ok();
    let state = |app: &App| {
        let messages = app.messages().map(|sent| format!("{sent:?}"));
        let messages: Vec<_> = messages.collect();
        format!(
            "{:?}, {:?}, {messages:?}, {}",
            app.said(),
            app.queue(),
            app.running()
        )
    };
    assert!(ended, "no {what}: {:?}", apps.each_ref().map(state));
}

async fn two(stack: &E2eStack, session: &str) -> [App; 2] {
    [
        App::open(&stack.client_host, session).await,
        App::open(&stack.client_host, session).await,
    ]
}

/// Whether the scripted turn waits for its tool.
fn tool_runs(app: &App) -> bool {
    matches!(app.entries().last(), Some(Entry::Group(group)) if group.latest.is_some())
}

/// Whether the scripted turn's first reply is stored.
fn first_stored(app: &App) -> bool {
    app.entries().iter().any(|entry| {
        matches!(entry, Entry::Row { key, .. } if key.anchor < LIVE
            && app.row(*key).text().is_some_and(|text| text.starts_with("First")))
    })
}

/// Waits until the turn stands at the gateway.
async fn held(stack: &E2eStack) {
    let hold = &stack.gateway.state.hold;
    timeout(LIMIT, hold.wait_entered()).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_sends_queues_steers_and_stops_on_two_devices() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, node) = session(&stack).await;
    let mut apps = two(&stack, &id).await;

    // A prompt shows at once on its own device, and once on both.
    apps[0].send("hello", false);
    apps[0].once.push("hello".to_owned());
    assert_eq!(
        apps[0].messages().collect::<Vec<_>>(),
        [("hello", &SendState::Sending)]
    );
    both(&mut apps, "reply", |app| app.replied("echo hello")).await;
    for app in &apps {
        assert_eq!((app.said(), app.messages().count()), (vec!["hello"], 0));
    }

    // While the root works, messages wait in the queue both devices see.
    hold.arm();
    apps[0].send("work", false);
    held(&stack).await;
    both(&mut apps, "turn", App::running).await;
    for text in ["one", "two", "three"] {
        apps[0].send(text, false);
        apps[0].once.push(text.to_owned());
    }
    both(&mut apps, "queue", |app| {
        app.queue() == ["one", "two", "three"]
    })
    .await;

    // Both edit the same revision: the second is refused and says so.
    let (one, revision) = apps[1].queued("one");
    let edit = |text: &str| Control::EditQueued {
        id: one.clone(),
        revision,
        text: text.to_owned(),
    };
    apps[0].once.retain(|text| text != "one");
    apps[1].control(edit("uno"));
    apps[1].until("edit", |app| app.queue()[0] == "uno").await;
    // The other device did not hear of it yet.
    assert_eq!(apps[0].queued("one").1, revision);
    apps[0].control(edit("eins"));
    apps[0].until("refusal", |app| !app.failed.is_empty()).await;
    let reason = "the message changed or left the queue in the meantime";
    assert_eq!(apps[0].failed, [(edit("eins"), reason.to_owned())]);

    // An edit whose answer is lost is done all the same, and what the host
    // says of it is not taken for that on the next change.
    apps[0].failed.clear();
    // The refusal can come before the edit it lost to.
    apps[0].until("edit", |app| app.queue()[0] == "uno").await;
    let (one, revision) = apps[0].queued("uno");
    let text = "eins".to_owned();
    let changes = [
        Control::EditQueued {
            id: one.clone(),
            revision,
            text,
        },
        Control::DeleteQueued { id: one, revision },
    ];
    for (change, net) in changes.iter().zip([Net::Late, Net::Fine]) {
        apps[0].net = net;
        let told = apps[0].failed.len();
        apps[0].control(change.clone());
        apps[0].until("answer", |app| app.failed.len() > told).await;
    }
    let told = [TIMED_OUT, reason].map(str::to_owned);
    assert_eq!(
        apps[0].failed,
        changes.into_iter().zip(told).collect::<Vec<_>>()
    );
    both(&mut apps, "late edit", |app| {
        app.queue() == ["eins", "two", "three"]
    })
    .await;

    let (id, revision) = apps[0].queued("three");
    apps[0].control(Control::MoveQueued {
        id,
        revision,
        to: 0,
    });
    both(&mut apps, "move", |app| {
        app.queue() == ["three", "eins", "two"]
    })
    .await;
    let (id, revision) = apps[1].queued("eins");
    apps[1].control(Control::DeleteQueued { id, revision });
    both(&mut apps, "deletion", |app| app.queue() == ["three", "two"]).await;
    let (id, revision) = apps[1].queued("two");
    apps[1].control(Control::SendQueuedNow { id, revision });
    both(&mut apps, "move to the front", |app| {
        app.queue() == ["two", "three"]
    })
    .await;

    // Either stops the turn, which pauses the queue until one resumes it.
    apps[1].control(Control::Stop);
    let paused = |app: &App| app.client.open().unwrap().queue().unwrap().paused;
    both(&mut apps, "stop", |app| !app.running() && paused(app)).await;
    hold.release_now();
    assert_eq!(apps[0].queue(), ["two", "three"]);
    apps[0].once.clear();
    apps[0].control(Control::ResumeQueue);
    both(&mut apps, "queued turns", |app| app.replied("echo three")).await;
    for app in &apps {
        assert_eq!(app.said(), ["hello", "work", "two", "three"]);
    }

    // A steer joins the turn that runs.
    apps[0].send("follow steered", false);
    both(&mut apps, "tool", tool_runs).await;
    let mut wire = Connection::open_with(&stack.client_host, "wire", plak_ui_core::CAPS)
        .await
        .unwrap();
    let running = wire
        .attach(&node)
        .await
        .unwrap()
        .running_turn()
        .map(str::to_owned);
    let taken = apps[1].answers_taken;
    apps[1].send("left", true);
    apps[1].once.push("left".to_owned());
    apps[1]
        .until("answer", |app| app.answers_taken > taken)
        .await;
    fs::write(stack.workspace.join("steered"), "").unwrap();
    both(&mut apps, "steered reply", |app| app.replied("echo left")).await;
    for app in &apps {
        assert_eq!(app.said()[4..], ["follow steered", "left"]);
        assert!(first_stored(app));
        assert_eq!(app.messages().count(), 0);
        let mut rows = app.entries().iter().filter_map(|entry| match entry {
            Entry::Row { key, .. } => Some(app.row(*key)),
            Entry::Group(_) => None,
        });
        assert!(rows.any(|row| *row == TranscriptRow::steer("left")));
    }
    assert!(apps[0].failed.len() == 2 && apps[1].failed.is_empty());

    // Each row of a message names the turn that it started, or joined.
    let view = wire.attach(&node).await.unwrap();
    let mut turns = Vec::new();
    for row in view.rows() {
        let said = match &row.row {
            TranscriptRow::User { text, .. } | TranscriptRow::Steer { text, .. } => text.as_str(),
            _ => {
                assert_eq!(row.turn, None, "{row:?}");
                continue;
            }
        };
        assert!(matches!(row.origin, Some(RowOrigin::Message(_))), "{row:?}");
        turns.push((said, row.turn.as_deref()));
    }
    let said: Vec<_> = turns.iter().map(|(said, _)| *said).collect();
    assert_eq!(
        said,
        ["hello", "work", "two", "three", "follow steered", "left"]
    );
    assert!(running.is_some());
    assert_eq!(
        turns[4..].iter().map(|(_, turn)| *turn).collect::<Vec<_>>(),
        [running.as_deref(); 2]
    );
    let different: HashSet<_> = turns.iter().map(|(_, turn)| *turn).collect();
    assert_eq!(different.len(), 5, "{turns:?}");
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_stops_a_turn_and_its_background_processes_apart() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    let path = format!("/api/sessions/{id}/processes");
    let processes = async || {
        let read = routes::post(&stack.client_host, &path, &json!({})).await;
        let read = read.unwrap()["processes"].as_array().unwrap().clone();
        let running = read.iter().filter(|process| process["status"] == "running");
        running.count()
    };
    app.send("follow process", false);
    app.until("reply", |app| app.replied("started")).await;
    assert_eq!(processes().await, 1);

    hold.arm();
    app.send("work", false);
    held(&stack).await;
    app.until("turn", App::running).await;
    app.control(Control::Stop);
    app.until("stop", |app| !app.running()).await;
    hold.release_now();
    while app.step().await {}
    assert_eq!(processes().await, 1);

    app.control(Control::StopProcesses);
    let ended = async {
        while processes().await > 0 {
            app.step().await;
        }
    };
    assert!(
        timeout(LIMIT, ended).await.is_ok(),
        "the process still runs"
    );
    // The stopped turn holds back the one that the process's end would start,
    // but not the line that says who ended it.
    app.until("stopped process", |app| rows(app).ends_with(&STOPPED))
        .await;
    assert_eq!(app.failed, []);
    stack.shutdown().await;
}

/// The turn's marker, then the process that the user stopped.
const STOPPED: [&str; 2] = [
    "-",
    "You stopped a background process: DB_PASSWORD=[redacted] sleep 300",
];

/// The text of each row outside a group; `-` for one without.
fn rows(app: &App) -> Vec<&str> {
    let rows = app.entries().iter().filter_map(|entry| match entry {
        Entry::Row { key, .. } => Some(app.row(*key).text().unwrap_or("-")),
        Entry::Group(_) => None,
    });
    rows.collect()
}

/// Each request since the first `from`: the last thing the user or the host
/// said in it, and how many notices of ended processes it holds.
fn asked(stack: &E2eStack, from: usize) -> Vec<(String, usize)> {
    let requests = stack.gateway.state.accounts.requests().split_off(from);
    let said = requests.iter().map(|request| {
        let users = request.users();
        let notice = |text: &&String| text.contains("<process_notice");
        let notices = users.iter().filter(notice).count();
        (users.last().unwrap().clone(), notices)
    });
    said.collect()
}

/// A session whose user stopped a turn, and then the process it had left
/// running, with the message `next` queued behind the turn if `holds`.
async fn stopped_turn_and_process(stack: &E2eStack, holds: bool) -> App {
    let hold = &stack.gateway.state.hold;
    let (_control, id, _) = session(stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    app.send("follow process", false);
    app.until("reply", |app| app.replied("started")).await;
    hold.arm();
    app.send("work", false);
    held(stack).await;
    app.until("turn", App::running).await;
    if holds {
        app.send("next", false);
        app.until("queued message", |app| app.queue() == ["next"])
            .await;
    }
    app.control(Control::Stop);
    app.until("stop", |app| !app.running()).await;
    hold.release_now();
    app.control(Control::StopProcesses);
    app.until("stopped process", |app| rows(app).contains(&STOPPED[1]))
        .await;
    app
}

/// A process ends after the user stopped a turn. Its end queues nothing, and
/// the model is told of it once with the next turn that runs, whether that
/// message was held in the paused queue or sent fresh afterward.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_tells_the_model_once_of_a_process_that_ended_after_a_stop() {
    let stack = E2eStack::start().await;
    for holds in [false, true] {
        let from = stack.gateway.state.accounts.requests().len();
        let mut app = stopped_turn_and_process(&stack, holds).await;
        if holds {
            app.control(Control::ResumeQueue);
        } else {
            while app.step().await {}
            assert_eq!(app.queue(), [""; 0]);
            app.send("next", false);
        }
        app.until("reply", |app| app.replied("echo next") && !app.running())
            .await;
        app.send("last", false);
        app.until("last reply", |app| app.replied("echo last"))
            .await;
        let asked = asked(&stack, from);
        let asked: Vec<_> = asked.iter().map(|(text, n)| (&**text, *n)).collect();
        let first = ("follow process", 0);
        let expected = [first, first, ("work", 0), ("next", 1), ("last", 1)];
        assert_eq!(asked, expected, "holds={holds}");
        assert_eq!(app.failed, []);
    }
    stack.shutdown().await;
}

/// The user stops a background process while no turn runs. Its end starts a
/// turn, and every device says above it what the user stopped, without the
/// secret in its command. So does one that opens the session later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_says_that_the_user_stopped_a_process() {
    let stack = E2eStack::start().await;
    let (_control, id, _) = session(&stack).await;
    let mut apps = two(&stack, &id).await;
    apps[0].send("follow process", false);
    both(&mut apps, "reply", |app| {
        app.replied("started") && !app.running()
    })
    .await;
    apps[0].control(Control::StopProcesses);
    both(&mut apps, "woken turn", |app| {
        rows(app).last() != Some(&"started")
            && rows(app).last() != Some(&STOPPED[1])
            && !app.running()
    })
    .await;
    let late = App::open(&stack.client_host, &id).await;
    let shown = rows(&apps[0]);
    assert_eq!(
        shown[..3],
        ["follow process", "started", STOPPED[1]],
        "{shown:?}"
    );
    assert!(shown.len() > 3, "{shown:?}");
    assert_eq!(rows(&apps[1]), shown);
    assert_eq!(rows(&late), shown);
    stack.shutdown().await;
}

/// The user stops a background process while a turn runs. Every device says so
/// at once, and once, above what the turn says after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_says_during_a_turn_that_the_user_stopped_a_process() {
    let stack = E2eStack::start().await;
    let (_control, id, _) = session(&stack).await;
    let mut apps = two(&stack, &id).await;
    apps[0].send("follow process", false);
    both(&mut apps, "reply", |app| {
        app.replied("started") && !app.running()
    })
    .await;
    apps[0].send("follow stop-in-turn", false);
    both(&mut apps, "tool", |app| At::of(app) == At::ToolRuns).await;
    apps[0].control(Control::StopProcesses);
    both(&mut apps, "stopped process", |app| {
        app.running() && rows(app).contains(&STOPPED[1])
    })
    .await;
    fs::write(stack.workspace.join("stop-in-turn"), "").unwrap();
    both(&mut apps, "end", |app| {
        !app.running()
            && rows(app)
                .last()
                .is_some_and(|text| text.starts_with("Second"))
    })
    .await;
    let late = App::open(&stack.client_host, &id).await;
    // A device that opens the session later gets less of a long reply.
    let shown = |app: &App| -> Vec<String> {
        let texts = rows(app).into_iter();
        texts.map(|text| text.chars().take(80).collect()).collect()
    };
    let texts = shown(&apps[0]);
    let [first, second] = replies();
    let expected = [
        "follow process",
        "started",
        "follow stop-in-turn",
        &first[..80],
        STOPPED[1],
        &second[..80],
    ];
    assert_eq!(texts, expected);
    assert_eq!(shown(&apps[1]), texts);
    assert_eq!(shown(&late), texts);
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_shows_the_same_text_from_two_devices_as_what_it_is() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    for _ in 0..5 {
        let (_control, id, _) = session(&stack).await;
        let mut apps = two(&stack, &id).await;
        for app in &mut apps {
            while app.step().await {}
        }
        // Both see an idle root and prompt it.
        hold.arm();
        for app in &mut apps {
            app.send("same", false);
        }
        held(&stack).await;
        both(&mut apps, "turn", |app| {
            app.running() && app.said() == ["same"]
        })
        .await;
        // One ran. The other comes back to its own device, with the reason,
        // once the host says whose the row is.
        let verdict = async {
            while apps.iter().flat_map(App::messages).count() != 1
                || apps
                    .iter()
                    .flat_map(App::messages)
                    .any(|(_, state)| *state == SendState::Sending)
            {
                for app in &mut apps {
                    app.step().await;
                }
            }
        };
        let ended = timeout(LIMIT, verdict).await.is_ok();
        let refused: Vec<_> = apps.iter().flat_map(App::messages).collect();
        assert!(ended, "{refused:?}");
        let [("same", SendState::Refused { reason })] = refused[..] else {
            panic!("{refused:?}");
        };
        assert!(reason.contains("another turn is running"), "{reason}");

        // In the queue both stand, each once.
        for app in &mut apps {
            app.send("next", false);
        }
        both(&mut apps, "queue", |app| {
            app.queue() == ["next", "next"] && app.messages().all(|(text, _)| text != "next")
        })
        .await;
        hold.release_now();
        both(&mut apps, "end", |app| {
            app.said() == ["same", "next", "next"] && !app.running()
        })
        .await;
    }
    stack.shutdown().await;
}

/// Another device's message has the same words, and this one was refused while
/// its device was away. It comes back with its reason, whatever ran since.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_gives_a_refused_message_back_that_another_device_sent_too() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, _) = session(&stack).await;
    let [mut app, mut other] = two(&stack, &id).await;
    for app in [&mut app, &mut other] {
        while app.step().await {}
    }
    hold.arm();
    other.send("same", false);
    held(&stack).await;
    // This device was not told yet that the root works.
    app.send_and_drop("same", false, true).await;
    let message = app.unsure();
    hold.release_now();
    other.until("reply", |app| app.replied("echo same")).await;
    other.send("later", false);
    other.until("reply", |app| app.replied("echo later")).await;

    app.connect().await;
    while app.step().await {}
    assert_eq!(app.said(), ["same", "later"]);
    let mine: Vec<_> = app.client.messages(&id).collect();
    let [mine] = mine[..] else {
        panic!("{mine:?}");
    };
    assert_eq!((mine.id, &*mine.text), (message, "same"));
    let SendState::Refused { reason } = &mine.state else {
        panic!("{mine:?}");
    };
    assert!(reason.contains("another turn is running"), "{reason}");
    assert_eq!(other.messages().count(), 0);
    stack.shutdown().await;
}

/// A host that names no message leaves the app to guess by the words. What it
/// guessed never hides a refusal, and is over once the host names messages.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_keeps_what_a_host_that_names_no_message_may_have_refused() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, _) = session(&stack).await;
    let [mut app, mut other] = two(&stack, &id).await;
    app.cut();
    app.connect_with(&[]).await;

    // Two turns go by while the app is away.
    app.send("red", false);
    let answer = timeout(LIMIT, app.answers.recv()).await.unwrap().unwrap();
    app.act(answer);
    app.cut();
    other
        .until("reply", |app| app.replied("echo red") && !app.running())
        .await;
    other.send("blue", false);
    other
        .until("reply", |app| app.replied("echo blue") && !app.running())
        .await;
    app.connect_with(&[]).await;
    assert_eq!(
        (app.said(), app.messages().count()),
        (vec!["red", "blue"], 0)
    );

    // A third device's prompt is refused. For all this one is told, "red" was
    // the other's, and its own is refused only now.
    while other.step().await {}
    let mut third = App::open(&stack.client_host, &id).await;
    let refused = |app: &App| {
        let mut messages = app.client.messages(app.session());
        messages.any(|message| matches!(message.state, SendState::Refused { .. }))
    };
    hold.arm();
    other.send("busy", false);
    held(&stack).await;
    third.send("too late", false);
    third.until("refusal", refused).await;
    hold.release_now();
    app.until("reply", |app| app.replied("echo busy") && !app.running())
        .await;
    while app.step().await {}
    let messages: Vec<_> = app.messages().collect();
    assert!(
        matches!(messages[..], [("red", SendState::Unsure { .. })]),
        "{messages:?}"
    );

    // Now this device's is, while the other's with the same words runs.
    while other.step().await {}
    hold.arm();
    other.send("same", false);
    held(&stack).await;
    app.send("same", false);
    let message = app.client.messages(&id).last().unwrap().id;
    let answer = timeout(LIMIT, app.answers.recv()).await.unwrap().unwrap();
    app.act(answer);
    app.until("the other's row", |app| app.said().contains(&"same"))
        .await;
    app.cut();
    hold.release_now();
    other
        .until("reply", |app| app.replied("echo same") && !app.running())
        .await;

    app.connect().await;
    let mine: Vec<_> = app.client.messages(&id).collect();
    assert_eq!(mine.len(), 1, "{mine:?}");
    assert_eq!((mine[0].id, &*mine[0].text), (message, "same"));
    assert!(refused(&app), "{mine:?}");
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_neither_loses_nor_repeats_a_message_whose_answer_was_lost() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, _) = session(&stack).await;
    let [mut app, mut other] = two(&stack, &id).await;

    // The host has it and says so to the next connection.
    app.send_and_drop("arrived", false, true).await;
    app.connect().await;
    app.until("reply", |app| app.replied("echo arrived")).await;
    assert_eq!((app.said(), app.messages().count()), (vec!["arrived"], 0));

    // The host never had it: it stays, and goes once the user says so.
    app.send_and_drop("lost", false, false).await;
    app.connect().await;
    while app.step().await {}
    let message = app.unsure();
    assert_eq!(app.said(), ["arrived"]);
    app.act(Action::SendAgain(message));
    app.until("reply", |app| app.replied("echo lost")).await;
    assert_eq!(
        (app.said(), app.messages().count()),
        (vec!["arrived", "lost"], 0)
    );

    // The host names it also when another prompt followed.
    app.send_and_drop("early", false, true).await;
    other.until("reply", |app| app.replied("echo early")).await;
    other.send("late", false);
    other.until("reply", |app| app.replied("echo late")).await;
    app.connect().await;
    app.until("proof", |app| app.messages().next().is_none())
        .await;

    // A queued one is named by the queue.
    hold.arm();
    app.send("work", false);
    held(&stack).await;
    app.until("turn", |app| {
        app.running() && app.messages().next().is_none()
    })
    .await;
    app.send_and_drop("queued", false, true).await;
    app.connect().await;
    app.until("queue", |app| app.queue() == ["queued"]).await;
    assert_eq!(app.messages().count(), 0);
    hold.release_now();
    app.until("reply", |app| app.replied("echo queued")).await;

    // A steer is named by its row.
    app.send("follow dropped", false);
    app.until("tool", tool_runs).await;
    app.send_and_drop("steer", true, true).await;
    fs::write(stack.workspace.join("dropped"), "").unwrap();
    app.connect().await;
    app.until("reply", |app| app.replied("echo steer") && !app.running())
        .await;
    assert_eq!(app.messages().count(), 0);

    let said = [
        "arrived",
        "lost",
        "early",
        "late",
        "work",
        "queued",
        "follow dropped",
        "steer",
    ];
    assert_eq!(app.said(), said);
    let fresh = App::open(&stack.client_host, &id).await;
    assert_eq!(fresh.said(), said);
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_sends_images_and_gives_refused_ones_back() {
    let stack = E2eStack::start().await;
    let (_control, id, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    // The largest the host takes, and as many as fit in one message.
    let image = |bytes: usize| {
        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01".to_vec();
        png.resize(bytes, 7);
        DraftImage {
            name: "a.png".to_owned(),
            media_type: "image/png".to_owned(),
            bytes: png,
            source_dimensions: None,
        }
    };
    let most = 3_932_160;
    app.act(Action::Send {
        text: "look".to_owned(),
        images: vec![image(most); 3],
        steer: false,
    });
    app.until("prompt", |app| app.messages().next().is_none())
        .await;
    let said = app.said();
    assert_eq!(said.len(), 1);
    assert_eq!(said[0].matches("[image: png").count(), 3, "{said:?}");
    app.until("end of the turn", |app| !app.running()).await;

    let images = vec![image(most + 1)];
    app.act(Action::Send {
        text: "again".to_owned(),
        images: images.clone(),
        steer: false,
    });
    let reason = "an image is too large".to_owned();
    let refused = SendState::Refused { reason };
    app.until("refusal", |app| app.messages().eq([("again", &refused)]))
        .await;
    let message = app.client.messages(&id).next().unwrap();
    assert_eq!((&*message.text, &message.images), ("again", &images));
    assert_eq!(app.said().len(), 1);
    stack.shutdown().await;
}

/// A message with only an image shows as sent in both clients, and the model
/// gets the image without the name of its file.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_message_with_only_an_image_settles_and_never_names_its_file() {
    const CHIP: &str = "[image: png 1x1 1 KB]";
    let stack = E2eStack::start().await;
    let (mut control, id, node) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    let picture_alone = |steer| Action::Send {
        text: String::new(),
        images: vec![picture()],
        steer,
    };
    let settled = |app: &App| app.messages().next().is_none();
    app.act(picture_alone(false));
    app.until("prompt", settled).await;
    app.until("reply", |app| app.replied("echo ")).await;

    // One is queued behind a turn, and one steers it.
    app.send("follow pictures", false);
    app.until("tool", tool_runs).await;
    app.act(picture_alone(false));
    app.until("queue", |app| app.queue() == [""]).await;
    app.act(picture_alone(true));
    fs::write(stack.workspace.join("pictures"), "").unwrap();
    app.until("messages", |app| {
        let last = app.entries().last();
        let answered =
            matches!(last, Some(Entry::Row { key, .. }) if app.row(*key).text() == Some("echo "));
        settled(app) && app.said().len() == 4 && answered && !app.running()
    })
    .await;
    assert_eq!(app.said(), [CHIP, "follow pictures", CHIP, CHIP]);

    // The page can cut a long row in the line of its image.
    let long = "x".repeat(24 * 1024 - 4);
    let mut view = control.attach(&node).await.unwrap();
    for (text, reply) in [("", "echo ".to_owned()), (&long, format!("echo {long}"))] {
        let images = vec![picture()];
        let sent = control.submit(&mut view, Mode::Prompt, text.to_owned(), images);
        let sent = Some((sent.await.unwrap(), Until::Ended));
        let deadline = Some(Instant::now() + LIMIT);
        let ended = control.wait(&mut view, sent, deadline, &mut |_| {}).await;
        let ended = ended.unwrap();
        assert!(matches!(ended.outcome, Outcome::Ended { .. }), "{ended:?}");
        let settled = control.settle(&mut view, &ended).await;
        assert_eq!(settled.text, Some(reply));
    }

    let requests = stack.gateway.state.accounts.requests();
    let bodies: Vec<_> = requests.iter().map(|it| it.body.to_string()).collect();
    let last = bodies.last().unwrap();
    assert_eq!(last.matches("data:image/png").count(), 5);
    let name = picture().name;
    assert!(bodies.iter().all(|body| !body.contains(&name)));
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_renames_and_archives_sessions_it_does_not_show() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_first, busy, _) = session(&stack).await;
    let (_second, shown, _) = session(&stack).await;
    // One device keeps the session open that the other archives.
    let mut open = App::open(&stack.client_host, &busy).await;
    let mut app = App::open(&stack.client_host, &shown).await;
    hold.arm();
    open.send("work", false);
    held(&stack).await;
    let runs = |app: &App| {
        app.client
            .sessions()
            .get(&busy)
            .map(plak_ui_core::Session::runs)
    };
    app.until("running session", |app| runs(app) == Some(true))
        .await;

    let rename = |title: &str| Control::Rename {
        session: busy.clone(),
        title: Some(title.to_owned()),
    };
    app.control(rename("New"));
    let title = |app: &App| app.client.sessions().get(&busy)?.row.title.clone();
    app.until("title", |app| title(app).as_deref() == Some("New"))
        .await;
    app.control(rename(""));
    app.until("refusal", |app| !app.failed.is_empty()).await;
    assert_eq!(app.failed[0].0, rename(""));

    // Its turn goes on, but it takes no messages.
    let archive = |archived| Control::Archive {
        session: busy.clone(),
        archived,
    };
    app.control(archive(true));
    app.until("archive", |app| runs(app).is_none()).await;
    open.until("turn", App::running).await;
    open.send("more", false);
    open.until("refusal", |app| {
        app.messages()
            .all(|(_, state)| *state != SendState::Sending)
    })
    .await;
    let message = open.messages().next();
    assert!(
        matches!(message, Some(("more", SendState::Refused { .. }))),
        "{message:?}"
    );
    hold.release_now();
    open.until("reply", |app| app.replied("echo work")).await;

    app.control(archive(false));
    app.until("listed session", |app| runs(app) == Some(false))
        .await;
    assert_eq!(app.session(), shown);
    assert_eq!(app.failed.len(), 1);
    stack.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_waits_for_a_limit_and_moves_while_a_sub_agent_runs() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let accounts = &stack.gateway.state.accounts;
    accounts.others.lock().unwrap().push(SECOND);
    let (_control, session, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &session).await;
    let sent = "send someone to hold the fort";
    app.send(sent, false);
    app.until("sub-agent", |app| {
        app.replied("sent someone to hold the fort")
    })
    .await;
    let holding = stack.workspace.join("holding.flag");
    wait_until(LIMIT, "the sub-agent's command", || holding.exists()).await;

    let resets_at = accounts.limit(GATEWAY_ACCOUNT, 3600);
    app.send("sum it up", false);
    let limited = Standing::Limited {
        resets_at: Some(resets_at),
    };
    app.until("limit", |app| app.standing() == limited).await;
    let choices = app.client.choices(gw_now_ms() / 1000);
    let choices: Vec<_> = choices.iter().map(|choice| choice.name).collect();
    assert_eq!(choices, [SECOND]);

    // Another device still shows that limit when a later turn meets it again.
    // What is decided there does not send the later turn once more.
    let mut late = App::open(&stack.client_host, &session).await;
    late.until("limit", |app| app.standing() == limited).await;
    app.send("once more", false);
    let before = late.account().seen();
    app.until("later limit", |app| {
        app.account().seen() != before && app.standing() == limited
    })
    .await;
    late.decide(AccountStep::Move(SECOND.to_owned()));
    late.until("refusal", |app| app.account().problem().is_some())
        .await;
    let refused = &late.account().problem().unwrap().cause;
    let reason = "another turn came after the stopped one";
    assert_eq!(*refused, Cause::Refused(reason.into()));
    assert_eq!(late.account().name(), GATEWAY_ACCOUNT);

    // It waits, that is taken back, and it waits again with a message. The app
    // sees each of it, and no answer.
    let waits = Standing::Waits { until: resets_at };
    for (step, standing) in [
        (AccountStep::Wait, waits),
        (AccountStep::Cancel, limited),
        (AccountStep::Wait, waits),
    ] {
        app.decide_late(step).await;
        assert_eq!(app.standing(), standing);
    }
    app.send("then this", false);
    app.until("queued message", |app| app.queue() == ["then this"])
        .await;

    app.decide(AccountStep::Move("openai/third".to_owned()));
    app.until("refusal", |app| app.account().problem().is_some())
        .await;
    assert_eq!(app.standing(), waits);
    app.decide(AccountStep::Move(SECOND.to_owned()));
    app.until("reply on the new account", |app| {
        app.free_on(SECOND) && app.replied("echo then this")
    })
    .await;
    assert_eq!(app.account().problem(), None);
    let said = [sent, "sum it up", "once more", "once more", "then this"];
    assert_eq!(app.said(), said);

    // The sub-agent ran through it all on the first account, and its end wakes
    // the root on the second.
    accounts.limit(GATEWAY_ACCOUNT, 0);
    fs::write(stack.workspace.join("relief.flag"), "").unwrap();
    app.until("end of the sub-agent", |app| {
        app.replied("the fort was held")
    })
    .await;
    // Without a limit, it moves there and back again without an answer.
    for account in [GATEWAY_ACCOUNT, SECOND] {
        app.until("end of the turn", |app| !app.running()).await;
        app.decide_late(AccountStep::Move(account.to_owned())).await;
        assert!(app.free_on(account));
    }
    // A message sent on the way back runs once it is there, and only there.
    app.decide(AccountStep::Move(GATEWAY_ACCOUNT.to_owned()));
    app.send("carry on", false);
    let asked = || {
        let mut asked = accounts.requests();
        asked.retain(|request| request.body.to_string().contains("carry on"));
        let asked = asked.into_iter().map(|request| request.account);
        asked.collect::<Vec<_>>()
    };
    app.until("reply after the message", |app| {
        app.said().last() == Some(&"carry on") && !app.running() && !asked().is_empty()
    })
    .await;
    assert_eq!(asked(), [GATEWAY_ACCOUNT]);
    assert!(app.free_on(GATEWAY_ACCOUNT));
    assert_eq!(app.account().problem(), None);
    stack.shutdown().await;
}

/// A limit stops a prompt whose turn first told the model of an ended process.
/// The other account is sent the user's words again, not asked to go on with
/// them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_sends_a_prompt_again_that_followed_a_process_notice() {
    let stack = E2eStack::start().await;
    let accounts = &stack.gateway.state.accounts;
    accounts.others.lock().unwrap().push(SECOND);
    let mut app = stopped_turn_and_process(&stack, false).await;
    let resets_at = accounts.limit(GATEWAY_ACCOUNT, 3600);
    app.send("sum it up", false);
    let limited = Standing::Limited {
        resets_at: Some(resets_at),
    };
    app.until("limit", |app| app.standing() == limited).await;
    let from = accounts.requests().len();
    app.decide(AccountStep::Move(SECOND.to_owned()));
    app.until("reply on the other account", |app| {
        app.free_on(SECOND) && !app.running() && accounts.requests().len() > from
    })
    .await;
    assert_eq!(app.account().problem(), None);
    let said = ["follow process", "work", "sum it up", "sum it up"];
    assert_eq!(app.said(), said);
    let asked = asked(&stack, from);
    let [(text, 1)] = &asked[..] else {
        panic!("{asked:?}")
    };
    assert!(text.starts_with("sum it up"), "{text}");
    stack.shutdown().await;
}

/// After an account limit, a stopped background process, a failed compaction
/// (which records the job's terminal into the checkpoint without committing a
/// notice), and an account move, the new account is told once that the process
/// ended, with no duplicate wake turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_delivers_ended_process_notice_after_limit_failed_compaction_and_move() {
    let stack = E2eStack::start().await;
    let accounts = &stack.gateway.state.accounts;
    accounts.others.lock().unwrap().push(SECOND);
    let (mut control, id, node) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    app.send("follow process", false);
    app.until("reply", |app| app.replied("started") && !app.running())
        .await;

    // Limit the account so the next turn hits a limit while the process still runs.
    let resets_at = accounts.limit(GATEWAY_ACCOUNT, 3600);
    app.send("work", false);
    let limited = Standing::Limited {
        resets_at: Some(resets_at),
    };
    app.until("limit", |app| app.standing() == limited).await;

    // Stop the background process; the stopped turn keeps it from waking here.
    app.control(Control::StopProcesses);
    app.until("stopped process", |app| rows(app).contains(&STOPPED[1]))
        .await;

    // Trigger manual compaction while still limited: the line opens the session
    // (seeing the stopped process), compaction fails under the limit, and
    // cleanup records the job terminal into the checkpoint without committing
    // `<process_notice>`.
    let view = control.attach(&node).await.unwrap();
    control
        .control(&view, SessionIntent::Compact)
        .await
        .unwrap();
    app.until("failed compaction", |app| {
        rows(app)
            .iter()
            .any(|text| text.to_ascii_lowercase().contains("compact"))
    })
    .await;

    // Move to the second account: the carried terminal notice must reach the
    // model once on the first turn there, and never repeat on the next turn.
    let from = accounts.requests().len();
    app.decide(AccountStep::Move(SECOND.to_owned()));
    app.until("reply on the other account", |app| {
        app.free_on(SECOND) && !app.running() && accounts.requests().len() > from
    })
    .await;
    app.send("last", false);
    app.until("last reply", |app| {
        app.replied("echo last") && !app.running()
    })
    .await;

    let requests = accounts.requests().split_off(from);
    assert_eq!(requests.len(), 2, "{requests:?}");
    let first_users = requests[0].users();
    let notices: Vec<_> = first_users
        .iter()
        .filter(|text| text.contains("<process_notice"))
        .collect();
    assert_eq!(notices.len(), 1, "{first_users:?}");
    assert!(
        notices[0].contains("status=\"stopped\" by=\"user\"") && notices[0].contains("sleep 300"),
        "{notices:?}"
    );
    let asked = asked(&stack, from);
    let [(first_text, 1), (second_text, 1)] = &asked[..] else {
        panic!("{asked:?}")
    };
    assert!(first_text.starts_with("work"), "{first_text}");
    assert_eq!(second_text, "last");
    assert_eq!(app.failed, []);
    stack.shutdown().await;
}

/// A decision that never reached the host stays in doubt while things stand as
/// they did, and is forgotten once another device went on with something else.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_forgets_a_lost_step_only_once_something_replaced_it() {
    let stack = E2eStack::start().await;
    let accounts = &stack.gateway.state.accounts;
    accounts.others.lock().unwrap().push(SECOND);
    let (_control, session, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &session).await;
    let mut other = App::open(&stack.client_host, &session).await;
    // The other turn is told before the connection ends, or after it.
    for told_first in [true, false] {
        let resets_at = accounts.limit(GATEWAY_ACCOUNT, 3600);
        app.send("one", false);
        let limited = Standing::Limited {
            resets_at: Some(resets_at),
        };
        for app in [&mut app, &mut other] {
            app.until("limit", |app| app.standing() == limited).await;
        }
        app.lose(AccountStep::Move(SECOND.to_owned()));
        let seen = app.account().seen();
        if !told_first {
            app.cut();
        }
        accounts.limit(GATEWAY_ACCOUNT, 0);
        other.send("two", false);
        other
            .until("another turn", |app| {
                app.said().last() == Some(&"two") && app.free_on(GATEWAY_ACCOUNT) && !app.running()
            })
            .await;
        if told_first {
            app.until("the other turn", |app| {
                app.account().seen() != seen && app.replied("echo two") && !app.running()
            })
            .await;
            app.cut();
        }
        app.connect().await;
        assert!(app.free_on(GATEWAY_ACCOUNT));
        assert_eq!(app.account().problem(), None, "{told_first}");
    }

    let resets_at = accounts.limit(GATEWAY_ACCOUNT, 3600);
    app.send("three", false);
    app.until("limit", |app| {
        matches!(app.standing(), Standing::Limited { .. })
    })
    .await;
    app.decide(AccountStep::Wait);
    let waits = Standing::Waits { until: resets_at };
    app.until("wait", |app| {
        !app.account().busy() && app.standing() == waits
    })
    .await;
    app.lose(AccountStep::Cancel);
    app.cut();
    // Only the accounts that it could move to change.
    accounts.others.lock().unwrap().clear();
    app.connect().await;
    assert_eq!(app.standing(), waits);
    let problem = app.account().problem().unwrap();
    assert_eq!(
        (&problem.step, &problem.cause),
        (&AccountStep::Cancel, &Cause::Unanswered)
    );
    stack.shutdown().await;
}

/// [`Connection::edit_queue`] says what became of an edit, whether the host
/// answers that or tells it after its answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_a_queue_edit_over_the_wire_client_says_whether_it_was_done() {
    let stack = E2eStack::start().await;
    let hold = &stack.gateway.state.hold;
    let (_control, id, node) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    hold.arm();
    app.send("work", false);
    held(&stack).await;
    app.until("the turn", App::running).await;
    app.send("one", false);
    app.until("the queue", |app| app.queue() == ["one"]).await;
    for (caps, old, new) in [
        (&[][..], "one", "two"),
        (plak_ui_core::CAPS, "two", "three"),
    ] {
        let mut conn = Connection::open_with(&stack.client_host, "edit", caps)
            .await
            .unwrap();
        let mut view = conn.attach(&node).await.unwrap();
        let (id, revision) = app.queued(old);
        for done in [true, false] {
            // The second time the message has another revision.
            let edit = SessionIntent::EditQueued {
                id: id.clone(),
                revision,
                text: new.to_owned(),
            };
            let told = timeout(QUIET * 100, conn.edit_queue(&mut view, edit, &id)).await;
            assert_eq!(told.unwrap().unwrap(), done, "{caps:?}");
        }
        app.until("the edit", |app| app.queue() == [new]).await;
    }
    hold.release_now();
    stack.shutdown().await;
}

/// The user stops one turn, and the runner restarts under the next one's
/// command. Only that one offers a recovery, on both devices, and so does
/// another cut right after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_recovers_a_turn_cut_short_and_not_a_stopped_one() {
    let mut stack = E2eStack::start().await;
    let (_control, id, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    let mut other = App::open(&stack.client_host, &id).await;
    let listed = |app: &App| app.client.session(app.session()).unwrap().status;

    stack.gateway.state.hold.arm();
    app.send("work", false);
    held(&stack).await;
    app.until("turn", App::running).await;
    app.control(Control::Stop);
    app.until("stop", |app| !app.running()).await;
    stack.gateway.state.hold.release_now();
    app.until("the stopped turn in the list", |app| {
        listed(app) != Status::Working
    })
    .await;
    while app.step().await {}
    assert_eq!(app.client.recovery(), None);

    let needed = Some(Recovery::Needed { problem: None });
    for cut in 1..=2 {
        app.send(recovery::PROMPT, false);
        recovery::cut_short(&mut stack, cut).await;
        for app in [&mut app, &mut other] {
            app.until("need", |app| app.client.recovery().is_some())
                .await;
            assert_eq!(app.client.recovery(), needed, "cut {cut}");
            assert_eq!(listed(app), Status::NeedsYou);
        }
        app.act(Action::Recover);
        assert_eq!(app.client.recovery(), Some(Recovery::UnderWay));
        for app in [&mut app, &mut other] {
            app.until("end of the recovery", |app| app.client.recovery().is_none())
                .await;
        }
    }

    other.send(recovery::NEXT, false);
    for app in [&mut other, &mut app] {
        app.until("reply", |app| app.replied(recovery::REPLY)).await;
        while app.step().await {}
        assert_eq!(app.client.recovery(), None);
    }
    assert_eq!(recovery::ran(&stack), 2);
    stack.shutdown().await;
}

/// The user waits for the reset and lets the queue go on. A job that ends then
/// starts a turn. Cut short, it needs a recovery and the wait goes on: the user
/// can take that back while the recovery is under way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_recovers_a_turn_cut_short_during_a_wait_and_takes_that_back() {
    let mut stack = E2eStack::start().await;
    let state = Arc::clone(&stack.gateway.state);
    let (_control, id, _) = session(&stack).await;
    let mut app = App::open(&stack.client_host, &id).await;
    app.send(recovery::WATCH, false);
    app.until("watch", |app| app.replied(recovery::WATCHING))
        .await;
    let resets_at = state.accounts.limit(GATEWAY_ACCOUNT, 3600);
    app.send("sum it up", false);
    let limited = Standing::Limited {
        resets_at: Some(resets_at),
    };
    app.until("limit", |app| app.standing() == limited).await;
    app.decide(AccountStep::Wait);
    let waits = Standing::Waits { until: resets_at };
    app.until("wait", |app| {
        !app.account().busy() && app.standing() == waits
    })
    .await;

    state.accounts.limit(GATEWAY_ACCOUNT, 0);
    app.control(Control::ResumeQueue);
    app.until("resumed queue", |app| {
        let queue = app.client.open().unwrap().queue();
        queue.is_some_and(|queue| !queue.paused)
    })
    .await;
    fs::write(stack.workspace.join("relief.flag"), "").unwrap();
    recovery::cut_short(&mut stack, 1).await;
    app.until("need", |app| app.client.recovery().is_some())
        .await;
    assert_eq!(app.standing(), waits);

    app.act(Action::Recover);
    app.decide(AccountStep::Cancel);
    assert_eq!(app.client.recovery(), Some(Recovery::UnderWay));
    app.until("end of both", |app| {
        app.client.recovery().is_none() && !app.account().busy() && app.standing() == limited
    })
    .await;
    assert_eq!(app.account().problem(), None);
    app.send(recovery::NEXT, false);
    app.until("reply", |app| app.replied(recovery::REPLY)).await;
    assert_eq!(recovery::ran(&stack), 1);
    stack.shutdown().await;
}

/// The replies that show, in the transcript of sub-agent c1 or the root's.
fn replies_in(app: &App, sub_agent: bool) -> Vec<&str> {
    let client = &app.client;
    let open = if sub_agent {
        client.agents().open()
    } else {
        client.open()
    };
    let Some(open) = open else { return Vec::new() };
    let rows = open.entries().unwrap_or_default().iter();
    let rows = rows.filter_map(|entry| match entry {
        Entry::Row { key, .. } => Some(open.show(*key).unwrap().row),
        Entry::Group(_) => None,
    });
    rows.filter(|row| matches!(row, TranscriptRow::Assistant { .. }))
        .filter_map(TranscriptRow::text)
        .filter(|text| !text.is_empty())
        .collect()
}

/// The provider breaks off in the middle of a reply, and the host asks again.
/// What the first request streamed goes from every device before the second one
/// sends anything, and the reply shows once from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_drops_the_text_of_a_reply_that_is_asked_for_again() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let (_control, session, _) = session(&stack).await;
    let gateway = &stack.gateway.state;
    for (sub_agent, prompt, begun, reply) in [
        (false, "over again", "echo ", "echo over again"),
        (true, "pair up", "Readi", subagents::READING),
    ] {
        let shown = |app: &App| replies_in(app, sub_agent).join("|");
        let mut devices = Vec::new();
        for caps in [plak_ui_core::CAPS, plak_ui_core::CAPS, &["agent_updates"]] {
            let mut app = App::open(&stack.client_host, &session).await;
            app.stops = true;
            app.cut();
            app.connect_with(caps).await;
            devices.push(app);
        }
        if sub_agent {
            devices[0].send(prompt, false);
            for app in &mut devices {
                app.until("sub-agent", |app| app.replied("told: ")).await;
                app.act(Action::Agent(AgentAction::Open("c1".to_owned())));
                app.until("sub-agent's command", |app| {
                    let open = app.client.agents().open();
                    let last = open.and_then(|open| open.entries()?.last());
                    matches!(last, Some(Entry::Group(group)) if group.latest.is_some())
                })
                .await;
            }
        }
        gateway.hold.arm();
        gateway.again.arm();
        if sub_agent {
            fs::write(stack.workspace.join("go"), "").unwrap();
        } else {
            devices[0].send(prompt, false);
        }
        for app in &mut devices {
            app.until("first text", |app| shown(app) == begun).await;
        }
        gateway.hold.release_now();
        timeout(LIMIT, gateway.again.wait_entered()).await.unwrap();
        for app in &mut devices {
            app.until("empty reply", |app| shown(app).is_empty()).await;
        }
        // One connects again and one is new, before the second request answers.
        devices[1].cut();
        devices[1].connect().await;
        devices.push(App::open(&stack.client_host, &session).await);
        let late = devices.last_mut().unwrap();
        if sub_agent {
            late.act(Action::Agent(AgentAction::Open("c1".to_owned())));
            while late.step().await {}
        }
        for app in &devices {
            assert_eq!(shown(app), "");
        }
        gateway.again.release_now();
        for app in &mut devices {
            let wait = async {
                while shown(app) != reply {
                    app.step().await;
                    assert!(reply.starts_with(&shown(app)), "{}", shown(app));
                }
            };
            assert!(timeout(LIMIT, wait).await.is_ok(), "{}", shown(app));
            while app.step().await {}
            assert_eq!(shown(app), reply);
        }
    }
    stack.shutdown().await;
}

/// The user stops a turn, the root's and a sub-agent's, in the middle of a
/// reply. What the reply said stays on every device, above the mark that says
/// the turn was stopped: on one that watched, one that connects again and one
/// that is new, also after the host starts again. The model's next request
/// does not have it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn e2e_ui_core_keeps_what_a_stopped_reply_said() {
    let settings = subagents_settings_json(&["alice@example.test"], false);
    let mut stack = E2eStack::start_with(WorkspaceInit::Git, settings).await;
    let state = Arc::clone(&stack.gateway.state);
    let (_, session, node) = session(&stack).await;
    for (sub_agent, prompt, half) in [(false, "work", "echo "), (true, "pair up", "Readi")] {
        let marked = |app: &App| {
            let client = &app.client;
            let open = if sub_agent {
                client.agents().open()
            } else {
                client.open()
            };
            let open = open.unwrap();
            matches!(open.entries().unwrap().last(), Some(Entry::Row { key, .. })
                if *open.show(*key).unwrap().row == TranscriptRow::Interrupted)
        };
        let shown = |app: &App| replies_in(app, sub_agent).join("|");
        let watch = |app: &mut App| {
            if sub_agent {
                app.act(Action::Agent(AgentAction::Open("c1".to_owned())));
            }
        };
        // The last device is not told which reply a row is.
        let mut devices = Vec::new();
        for caps in [plak_ui_core::CAPS, plak_ui_core::CAPS, &["agent_updates"]] {
            let mut app = App::open(&stack.client_host, &session).await;
            app.stops = caps != plak_ui_core::CAPS;
            app.cut();
            app.connect_with(caps).await;
            devices.push(app);
        }
        if sub_agent {
            devices[0].send(prompt, false);
            for app in &mut devices {
                app.until("sub-agent", |app| app.replied("told: ")).await;
                watch(app);
                app.until("sub-agent's command", |app| {
                    let open = app.client.agents().open();
                    let last = open.and_then(|open| open.entries()?.last());
                    matches!(last, Some(Entry::Group(group)) if group.latest.is_some())
                })
                .await;
            }
        }
        state.hold.arm();
        if sub_agent {
            fs::write(stack.workspace.join("go"), "").unwrap();
        } else {
            devices[0].send(prompt, false);
        }
        for app in &mut devices {
            app.until("first text", |app| shown(app) == half).await;
        }
        if sub_agent {
            let mut control = Connection::open(&stack.client_host, "e2e").await.unwrap();
            let view = control.attach(&node).await.unwrap();
            let agent_id = "c1".to_owned();
            let stop = SessionIntent::InterruptTopologyNode { agent_id };
            control.control(&view, stop).await.unwrap();
        } else {
            devices[1].control(Control::Stop);
        }
        for app in &mut devices {
            // At no time is it gone or there twice.
            let wait = async {
                while !marked(app) {
                    app.step().await;
                    assert_eq!(shown(app), half);
                }
            };
            assert!(timeout(LIMIT, wait).await.is_ok(), "{}", shown(app));
        }
        state.hold.release_now();

        devices[1].cut();
        devices[1].connect().await;
        devices.push(App::open(&stack.client_host, &session).await);
        watch(devices.last_mut().unwrap());
        for app in &mut devices {
            while app.step().await {}
            assert!(marked(app) && shown(app) == half, "{}", shown(app));
        }
        drop(devices);

        restart(&mut stack).await;
        let mut late = App::open(&stack.client_host, &session).await;
        watch(&mut late);
        late.until("the stored transcript", |app| {
            shown(app) == half && marked(app)
        })
        .await;
        if !sub_agent {
            late.send("and on", false);
            late.until("reply", |app| app.replied("echo and on")).await;
            assert_eq!(rows(&late), ["work", "echo ", "-", "and on", "echo and on"]);
            let next = state.accounts.requests().pop().unwrap().body.to_string();
            assert!(next.contains("and on") && !next.contains("echo"), "{next}");
        }
    }
    stack.shutdown().await;
}
