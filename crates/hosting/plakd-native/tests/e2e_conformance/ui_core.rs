//! `plak-ui-core` follows a live turn on the real host, over the real wire
//! client. The connection is cut after each message that changes the
//! transcript, one per turn, and the result must be what a fresh load shows.

use std::collections::{HashMap, HashSet};

use plak_client::connection::{Events, Requests};
use plak_client::wire::Event;
use plak_ui_core::{Action, Change, Client, Entry, LinkEvent, Load, NoAnswer, RowId};
use plakd_wire_types::views::transcript::RowKey;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::*;

/// How long the host sends nothing once it waits for the test.
const QUIET: Duration = Duration::from_millis(50);
const LIMIT: Duration = Duration::from_secs(30);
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
pub(super) fn script(tag: &str, begins: bool) -> ScriptStep {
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

/// An app without a window: it does what the changes say.
struct App {
    client: Client,
    host: ClientHost,
    link: Option<(Requests, Events)>,
    sender: mpsc::UnboundedSender<Action>,
    answers: mpsc::UnboundedReceiver<Action>,
    /// What each row showed last, and every tool step seen.
    seen: HashMap<RowId, String>,
    steps: HashSet<RowKey>,
    /// How often the transcript changed.
    redraws: usize,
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
        };
        app.act(Action::Open(session.to_owned()));
        app.connect().await;
        app
    }

    /// Connects and waits until the transcript follows the host.
    async fn connect(&mut self) {
        let mut connection = Connection::open_with(&self.host, "ui-core", plak_ui_core::CAPS)
            .await
            .unwrap();
        connection.watch(false).await.unwrap();
        let caps = connection.welcome().caps.clone();
        self.link = Some(connection.split());
        self.act(Action::Link(LinkEvent::Connected(caps)));
        self.until("the first page", |app| *app.load() == Load::Live)
            .await;
    }

    fn cut(&mut self) {
        self.link = None;
        self.act(Action::Link(LinkEvent::Lost("cut".to_owned())));
    }

    fn load(&self) -> &Load {
        self.client.open().unwrap().load()
    }

    fn act(&mut self, action: Action) {
        for change in self.client.apply(action, gw_now_ms() / 1000) {
            let requests = self.link.as_ref().map(|(requests, _)| requests.clone());
            let sender = self.sender.clone();
            match change {
                Change::Request { ticket, blobs, op } => {
                    let requests = requests.unwrap();
                    tokio::spawn(async move {
                        for blob in blobs {
                            // The request after it fails too.
                            let _ = requests.blob(blob).await;
                        }
                        let (id, answer) = match requests.send(op).await {
                            Ok(mut pending) => (Some(pending.id()), pending.answer().await),
                            Err(error) => (None, Err(error)),
                        };
                        let answer = answer.map_err(NoAnswer::from);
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
                    assert!(now.insert(*id, text).is_none(), "twice: {id:?}");
                }
                Entry::Group(group) => steps.extend(&group.steps),
            }
        }
        for (id, before) in &self.seen {
            let text = now.get(id).unwrap_or_else(|| panic!("gone: {id:?}"));
            assert!(text.starts_with(before), "lost text: {id:?}");
        }
        for start in ["First", "Second"] {
            let count = now.values().filter(|text| text.starts_with(start)).count();
            assert!(count < 2, "{start} is shown twice");
        }
        assert!(self.steps.is_subset(&steps), "a step is gone");
        (self.seen, self.steps) = (now, steps);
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
            answer = self.answers.recv() => answer.unwrap(),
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
        assert!(timeout(LIMIT, wait).await.is_ok(), "no {what}");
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

/// Runs the scripted turn in a new session and cuts the connection once, when
/// `when` first says so, with the host going on while the client is `away` or
/// not. Answers where that was, if the turn came there.
async fn cut_turn(
    stack: &E2eStack,
    tag: &str,
    away: bool,
    when: impl Fn(&App) -> bool,
) -> Option<At> {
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
    let mut app = App::open(&stack.client_host, &session).await;
    while app.step().await {}
    app.redraws = 0;

    stack.gateway.state.hold.arm();
    let mut gates = Gates {
        stack,
        file: stack.workspace.join(tag),
        opened: 0,
    };
    let view = control.attach(&node).await.unwrap();
    let prompt = format!("follow {tag}");
    control
        .submit(&view, Mode::Prompt, prompt.clone(), Vec::new())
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
