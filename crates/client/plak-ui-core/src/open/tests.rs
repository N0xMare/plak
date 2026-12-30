//! One client over a scripted host: what it asks for and what it shows.

use std::time::Duration;

use plakd_wire_types::observation::{
    ObservationClass, SessionObservation, TurnLifecycle, TurnPhase,
};
use plakd_wire_types::v14::{
    Baseline, HistoryCursor, HostFrame, HostFrameV14, ObservationV14, PageItem, TranscriptStream,
};
use plakd_wire_types::views::transcript::{Lane, TranscriptRow, TranscriptScope};
use plakd_wire_types::wire::FramedTranscriptRow;
use serde_json::{Value, json};

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Client, LinkEvent, Message, ReadState, RowId, Splice, StepKind};

pub(crate) const LIVE: u64 = 1 << 63;

pub(crate) fn key(anchor: u64) -> RowKey {
    RowKey::new(anchor, Lane::Runtime, 0)
}

pub(crate) fn user(anchor: u64, text: &str) -> PageItem {
    item(anchor, TranscriptRow::user(text))
}

pub(crate) fn reply(anchor: u64, text: &str) -> PageItem {
    item(anchor, TranscriptRow::assistant(text))
}

pub(crate) fn item(anchor: u64, row: TranscriptRow) -> PageItem {
    PageItem {
        key: key(anchor),
        row: FramedTranscriptRow(row),
        truncated_bytes: None,
        origin: None,
        turn: None,
    }
}

pub(crate) fn draft(frame: HostFrameV14) -> Action {
    Action::Frame(HostFrame::Draft(Box::new(frame)))
}

/// The newest rows, with `older` before them on the host.
pub(crate) fn page(attachment: u64, revision: u64, older: u64, items: &[PageItem]) -> Action {
    draft(HostFrameV14::Snapshot(Baseline {
        attachment,
        scope: TranscriptScope::Root,
        revision: v14::RetainedRevision {
            host_generation: 1,
            revision,
            token: "t".into(),
        },
        part: 0,
        last: true,
        items: items.to_vec(),
        has_older: older > 0,
        older_rows: older,
        older_bytes: 0,
        older_cursor: (older > 0).then(|| HistoryCursor(format!("before {}", items[0].key.anchor))),
        live_rows: Vec::new(),
    }))
}

/// The older page that request `id` asked for.
fn history(attachment: u64, id: u64, older: u64, items: &[PageItem]) -> Action {
    draft(HostFrameV14::HistoryPage {
        attachment,
        id,
        part: 0,
        last: true,
        items: items.to_vec(),
        has_older: older > 0,
        older_rows: older,
        older_bytes: 0,
        older_cursor: (older > 0).then(|| HistoryCursor("older".into())),
    })
}

pub(crate) fn event(attachment: u64, observation: v14::Observation) -> Action {
    draft(HostFrameV14::Event {
        attachment,
        seq: 1,
        class: ObservationClass::State,
        observation: Box::new(observation),
        client_id: None,
        blobs: Vec::new(),
    })
}

pub(crate) fn lifecycle(attachment: u64, turn: &str, runs: bool) -> Action {
    let lifecycle = SessionObservation::TurnLifecycle(TurnLifecycle {
        turn_id: turn.into(),
        phase: if runs {
            TurnPhase::Admitted
        } else {
            TurnPhase::Completed
        },
        model_error_kind: None,
        http_status: None,
        usage_limit: None,
    });
    event(attachment, v14::Observation::unchanged(lifecycle).unwrap())
}

pub(crate) fn stream(attachment: u64, offset: u64, text: &str) -> Action {
    let stream = TranscriptStream {
        row: key(LIVE),
        offset,
        end: offset + text.len() as u64,
        text: text.into(),
    };
    event(
        attachment,
        v14::Observation::Draft(ObservationV14::TranscriptStream(stream)),
    )
}

fn shared(frame: Value) -> Action {
    Action::Frame(serde_json::from_value(frame).unwrap())
}

fn skipped(kind: Option<&str>, attachment: Option<u64>, id: Option<u64>) -> Action {
    Action::Skipped(Skipped {
        kind: kind.map(Into::into),
        attachment,
        scope: None,
        id,
        problem: "why".into(),
    })
}

pub(crate) fn attached(attachment: u64) -> Answer {
    Answer::V14(AnswerV14::Attached {
        attachment,
        transcript: v14::AttachTranscript::FirstPage,
    })
}

pub(crate) fn accepted() -> Answer {
    Answer::Wire(wire::Answer::Accepted { duplicate: false })
}

const STARTED: Answer = Answer::V14(AnswerV14::HistoryStarted);

/// The answer that request `id` asks for an older page.
fn started(ticket: Ticket, id: u64) -> Action {
    Action::Answered {
        ticket,
        id: Some(id),
        answer: Ok(STARTED),
    }
}

fn refused() -> Result<Answer, NoAnswer> {
    Err(NoAnswer::Refused("refused".into()))
}

pub(crate) fn lost() -> Action {
    Action::Link(LinkEvent::Lost("cut".into()))
}

pub(crate) fn connected() -> Action {
    Action::Link(LinkEvent::Connected(Vec::new()))
}

pub(crate) fn messages_of(session: &str) -> Change {
    let session = session.to_owned();
    let agent = None;
    Change::Messages { session, agent }
}

/// The host says that `turn` starts, or ended.
fn turn(attachment: u64, turn: &str, runs: bool) -> [Action; 2] {
    let busy = v14::Observation::unchanged(SessionObservation::SetBusy(runs));
    let busy = event(attachment, busy.unwrap());
    [lifecycle(attachment, turn, runs), busy]
}

type Drawn = (Option<RowId>, String);

/// An app that redraws only what the changes name; every action checks that
/// it then shows what the client holds.
#[derive(Default)]
pub(crate) struct App {
    pub client: Client,
    /// The requests and waits asked for and not taken yet.
    pub asked: Vec<(Ticket, Value)>,
    pub waits: Vec<(Ticket, Duration)>,
    drawn: Vec<Drawn>,
    /// How many entries were drawn again.
    redrawn: usize,
    /// Whether the host is too old for the extensions.
    pub plain: bool,
}

/// What [`Change::Load`] tells of.
type State = (
    Load,
    Older,
    bool,
    Option<(String, bool)>,
    Option<String>,
    Option<u64>,
);

impl App {
    /// It has `a` open on a connection and the host answered its attach.
    fn attached() -> Self {
        let mut app = Self::default();
        app.act(connected());
        app.act(directory(true, vec![row("a", json!({}))]));
        app.act(Action::Open("a".into()));
        let attach = app.asked();
        app.answer(attach, Ok(attached(1)));
        app
    }

    /// [`App::attached`], with `items` and `older` rows before them.
    pub fn live(older: u64, items: &[PageItem]) -> Self {
        let mut app = Self::attached();
        app.act(page(1, 1, older, items));
        assert_eq!(*app.open().load(), Load::Live);
        app
    }

    fn open(&self) -> &Open {
        self.client.open().unwrap()
    }

    fn state(&self) -> Option<State> {
        let open = self.client.open()?;
        let (older, outdated) = (open.older(), open.outdated());
        let (load, turn) = (open.load().clone(), open.turn().map(str::to_owned));
        let waiting = open
            .waiting()
            .map(|it| (it.reason.to_owned(), it.login.is_some()));
        Some((load, older, outdated, waiting, turn, open.refreshes()))
    }

    /// Does what the changes say and returns the others.
    pub fn act(&mut self, action: Action) -> Vec<Change> {
        let before = self.state();
        let messages = ["a", "b"].map(|session| self.messages(session));
        let mut rest = Vec::new();
        let mut splices = 0;
        let mut changes = self.client.apply(action, NOW);
        let extensions = v14::Op::Draft(OpV14::EnableExtensions);
        let asks =
            |change: &Change| matches!(change, Change::Request { op, .. } if *op == extensions);
        if let Some(at) = changes.iter().position(asks)
            && let Change::Request { ticket, .. } = changes.remove(at)
        {
            // The host answers this at once.
            let answer = if self.plain {
                refused()
            } else {
                Ok(accepted())
            };
            let id = None;
            let answered = Action::Answered { ticket, id, answer };
            changes.extend(self.client.apply(answered, NOW));
        }
        for change in changes {
            match change {
                Change::Request { ticket, op, .. } => {
                    self.asked.push((ticket, serde_json::to_value(op).unwrap()));
                }
                Change::Wait { ticket, time } => self.waits.push((ticket, time)),
                Change::Transcript(Splice {
                    start,
                    removed,
                    inserted,
                }) => {
                    splices += 1;
                    self.redrawn += inserted;
                    let new = self.held()[start..start + inserted].to_vec();
                    self.drawn.splice(start..start + removed, new);
                }
                Change::Open => {
                    self.drawn.clear();
                    rest.push(Change::Open);
                }
                change => rest.push(change),
            }
        }
        assert!(splices < 2, "only the last entries can be read");
        assert_eq!(self.drawn, self.held(), "a change was left out");
        if !rest.contains(&Change::Open) {
            let told = rest.contains(&Change::Load);
            assert_eq!(self.state() != before, told, "{before:?}");
        }
        for (session, before) in ["a", "b"].into_iter().zip(messages) {
            let told = rest.contains(&messages_of(session));
            assert_eq!(self.messages(session) != before, told, "{before:?}");
        }
        rest
    }

    fn messages(&self, session: &str) -> Vec<Message> {
        self.client.messages(session).cloned().collect()
    }

    /// The host says that `turn` starts, or ended.
    pub fn turn(&mut self, attachment: u64, turn: &str, runs: bool) {
        for action in self::turn(attachment, turn, runs) {
            self.act(action);
        }
    }

    pub fn answer(&mut self, ticket: Ticket, answer: Result<Answer, NoAnswer>) -> Vec<Change> {
        let id = Some(7);
        self.act(Action::Answered { ticket, id, answer })
    }

    /// The one request asked for since the last look.
    pub fn asked(&mut self) -> Ticket {
        let asked = std::mem::take(&mut self.asked);
        assert_eq!(asked.len(), 1, "{asked:?}");
        asked[0].0
    }

    /// The one request asked for, as the host reads it.
    pub fn op(&self) -> &Value {
        assert_eq!(self.asked.len(), 1, "{:?}", self.asked);
        &self.asked[0].1
    }

    fn waits(&mut self) -> Ticket {
        let waits = std::mem::take(&mut self.waits);
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert_eq!(waits[0].1, Duration::from_secs(10));
        waits[0].0
    }

    pub fn quiet(&self) {
        assert!(self.asked.is_empty(), "{:?}", self.asked);
        assert!(self.waits.is_empty(), "{:?}", self.waits);
    }

    fn held(&self) -> Vec<Drawn> {
        let Some(open) = self.client.open() else {
            return Vec::new();
        };
        let text = |key: &RowKey| {
            open.show(*key)
                .unwrap()
                .row
                .text()
                .unwrap_or("-")
                .to_owned()
        };
        let entries = open.entries().unwrap_or_default().iter();
        entries
            .map(|entry| match entry {
                Entry::Row { id, key } => (Some(*id), text(key)),
                Entry::Group(group) => {
                    let steps: Vec<_> = group.steps.iter().map(text).collect();
                    (None, steps.join("|"))
                }
            })
            .collect()
    }

    pub fn texts(&self) -> Vec<&str> {
        self.drawn.iter().map(|(_, text)| &**text).collect()
    }

    fn id_of(&self, text: &str) -> RowId {
        let found = self.drawn.iter().find(|(_, shown)| shown == text);
        found.unwrap().0.unwrap()
    }
}

#[test]
fn a_session_is_attached_once_the_link_is_up_and_the_list_names_it() {
    let mut app = App::default();
    for step in [Action::Open("a".into()), connected()] {
        app.act(step);
        app.quiet();
        assert_eq!(*app.open().load(), Load::Loading);
    }
    app.act(directory(true, vec![row("b", json!({}))]));
    assert_eq!(app.op()["op"], "list_sessions", "it can be archived");
    let archived = app.asked();
    assert_eq!(*app.open().load(), Load::Loading);
    // Nor is it archived, as far as the host tells.
    let changes = app.answer(archived, refused());
    assert!(changes.contains(&Change::Load));
    app.act(Action::Open("a".into()));
    app.quiet();
    assert_eq!(*app.open().load(), Load::Missing);
    app.act(directory(false, vec![row("a", json!({}))]));
    let node = json!({"tree_id": "a", "agent_id": "a"});
    assert_eq!(*app.op(), json!({"op": "attach", "node": node}));
    assert_eq!(*app.open().load(), Load::Loading);
    let attach = app.asked();
    // It is asked for once, before its answer and between that and its page.
    app.act(Action::Tick);
    app.act(Action::Open("a".into()));
    app.answer(attach, Ok(attached(1)));
    app.act(Action::Tick);
    app.quiet();
    assert_eq!(app.open().entries(), None);
    assert_eq!(app.act(page(1, 1, 0, &[user(1, "go")])), [Change::Load]);
    assert_eq!(app.texts(), ["go"]);
    assert_eq!(
        app.state(),
        Some((Load::Live, Older::None, false, None, None, None))
    );
    // The next connection attaches it again, also when the list dropped it.
    app.act(lost());
    app.act(directory(false, vec![row("a", json!({"archived": true}))]));
    app.quiet();
    app.act(connected());
    assert_eq!(app.op()["op"], "attach");
}

#[test]
fn what_the_host_sends_before_the_attach_answer_is_kept_for_it() {
    let mut app = App::default();
    app.act(connected());
    app.act(directory(true, vec![row("a", json!({}))]));
    app.act(Action::Open("a".into()));
    let attach = app.asked();
    app.act(page(1, 1, 0, &[user(1, "go"), reply(LIVE, "He")]));
    app.act(stream(1, 2, "llo"));
    assert_eq!(app.open().entries(), None);
    app.answer(attach, Ok(attached(1)));
    assert_eq!(app.texts(), ["go", "Hello"]);
    assert_eq!(app.redrawn, 2);

    // Each may replace what the one before it brought.
    app.act(connected());
    let attach = app.asked();
    let rows = ["go", "so", "on", "and"];
    let rows: Vec<_> = (1..).zip(rows).map(|(at, text)| user(at, text)).collect();
    app.act(page(3, 3, 0, &rows));
    app.act(page(3, 4, 0, &rows[..2]));
    app.act(page(3, 5, 0, &[&[user(0, "first")], &rows[..2]].concat()));
    app.answer(attach, Ok(attached(3)));
    assert_eq!(app.texts(), ["first", "go", "so"]);
    // Or change entries that come after.
    app.act(connected());
    let attach = app.asked();
    let mut rows = [&[user(0, "1st")], &rows[..2]].concat();
    app.act(page(4, 6, 0, &rows));
    rows.push(user(3, "last"));
    app.act(page(4, 7, 0, &rows));
    app.answer(attach, Ok(attached(4)));
    assert_eq!(app.texts(), ["1st", "go", "so", "last"]);

    // Its first page may be among it, and be unreadable.
    app.act(lost());
    app.act(connected());
    let attach = app.asked();
    app.act(skipped(Some("snapshot"), Some(2), None));
    app.answer(attach, Ok(attached(2)));
    assert!(matches!(app.open().load(), Load::Failed { .. }));
}

#[test]
fn a_reconnect_keeps_the_rows_and_a_reply_that_waits_for_its_tools() {
    let mut app = App::live(0, &[user(1, "go")]);
    app.turn(1, "t", true);
    app.act(page(1, 2, 0, &[user(1, "go"), reply(LIVE, "Let me look.")]));
    let id = app.id_of("Let me look.");

    assert_eq!(app.act(lost()), [Change::Link, Change::Load]);
    assert_eq!(*app.open().load(), Load::Loading);
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(2)));
    // What the old attachment still sends is not this one's.
    app.act(page(1, 9, 0, &[user(9, "old")]));
    assert_eq!(app.texts(), ["go", "Let me look."]);
    // The page comes before the host says which turn runs.
    let redrawn = app.redrawn;
    app.act(page(2, 2, 0, &[user(1, "go")]));
    assert_eq!(app.redrawn, redrawn, "nothing changed");
    assert_eq!(*app.open().load(), Load::Live);
    assert_eq!(app.texts(), ["go", "Let me look."]);
    app.turn(2, "t", true);
    assert_eq!(app.texts(), ["go", "Let me look."]);
    app.act(page(2, 3, 0, &[user(1, "go"), reply(3, "Let me look.")]));
    assert_eq!(app.id_of("Let me look."), id);
}

#[test]
fn what_the_host_says_of_the_turn_waits_for_the_first_page() {
    let mut app = App::live(0, &[user(1, "go")]);
    app.turn(1, "t", true);
    app.act(page(1, 2, 0, &[user(1, "go"), reply(LIVE, "Done")]));
    let id = app.id_of("Done");
    app.act(page(1, 3, 0, &[user(1, "go")]));
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(1)));
    app.turn(1, "t", false);
    assert_eq!(app.texts(), ["go", "Done"]);
    app.act(page(1, 4, 0, &[user(1, "go"), reply(2, "Done.")]));
    assert_eq!(app.id_of("Done."), id);
}

#[test]
fn a_session_without_rows_is_loaded_and_empty() {
    let app = App::live(0, &[]);
    assert_eq!(app.open().entries(), Some(&[][..]));
}

#[test]
fn older_rows_outlive_a_host_that_restarted_and_go_on_from_there() {
    let mut app = App::live(9, &[user(10, "ten")]);
    app.act(Action::LoadOlder);
    let asked = app.asked();
    app.act(started(asked, 1));
    app.act(history(1, 1, 7, &[user(8, "eight"), user(9, "nine")]));
    assert_eq!(app.texts(), ["eight", "nine", "ten"]);
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(1)));
    app.act(Action::LoadOlder);
    app.quiet();
    app.act(page(1, 1, 9, &[user(10, "ten")]));
    assert_eq!(app.texts(), ["eight", "nine", "ten"]);

    // The host no longer knows the place from before, and the next one names
    // a page of rows that are here. The user asked once and sees no error.
    app.act(Action::LoadOlder);
    assert_eq!(app.op()["cursor"], "older");
    let asked = app.asked();
    assert_eq!(app.answer(asked, refused()), []);
    assert_eq!(app.op()["cursor"], "before 10");
    let asked = app.asked();
    app.act(started(asked, 8));
    assert_eq!(
        app.act(history(1, 8, 7, &[user(8, "eight"), user(9, "nine")])),
        []
    );
    assert_eq!(app.op()["cursor"], "older");
    let asked = app.asked();
    app.act(started(asked, 9));
    app.act(history(1, 9, 6, &[user(7, "seven")]));
    assert_eq!(app.texts(), ["seven", "eight", "nine", "ten"]);
    assert_eq!(app.open().older(), Older::More);
    app.quiet();
}

#[test]
fn a_row_the_host_changed_is_drawn_again_alone() {
    let mut app = App::live(0, &[user(1, "one"), user(2, "two"), user(3, "three")]);
    let redrawn = app.redrawn;
    app.act(page(
        1,
        2,
        0,
        &[user(1, "one"), user(2, "two!"), user(3, "three")],
    ));
    assert_eq!(app.texts(), ["one", "two!", "three"]);
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(2)));
    app.act(page(
        2,
        1,
        0,
        &[user(1, "one"), user(2, "two!"), user(3, "four")],
    ));
    assert_eq!(app.texts(), ["one", "two!", "four"]);
    assert_eq!(app.redrawn, redrawn + 2);
}

#[test]
fn a_turn_that_starts_or_ends_is_told_also_when_no_row_changes() {
    let mut app = App::live(0, &[user(1, "go")]);
    assert!(!app.open().running());
    // The last one follows without a pause.
    for (turn, runs) in [("s", true), ("s", false), ("s", true), ("t", true)] {
        let redrawn = app.redrawn;
        app.turn(1, turn, runs);
        assert_eq!(app.open().turn(), runs.then_some(turn));
        assert_eq!(app.redrawn, redrawn);
    }
    // It goes on until the host says otherwise.
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(1)));
    app.act(page(1, 1, 0, &[user(1, "go")]));
    assert!(app.open().running());
    app.turn(1, "t", false);
    assert!(!app.open().running());
}

#[test]
fn a_reply_that_waits_goes_when_a_reconnect_finds_its_turn_over() {
    for next in [None, Some("u")] {
        let mut app = App::live(0, &[user(1, "go")]);
        app.turn(1, "t", true);
        app.act(page(1, 2, 0, &[user(1, "go"), reply(LIVE, "Let me")]));
        app.act(connected());
        let attach = app.asked();
        app.answer(attach, Ok(attached(2)));
        app.act(page(2, 2, 0, &[user(1, "go")]));
        app.turn(2, next.unwrap_or("t"), next.is_some());
        assert_eq!(app.texts(), ["go"], "{next:?}");
    }
}

#[test]
fn a_gap_asks_for_one_resync_and_a_failed_one_is_asked_for_again_after_a_wait() {
    let gap = || stream(1, 90, "x");
    let mut app = App::live(0, &[user(1, "go")]);
    app.act(gap());
    assert_eq!(app.op()["intent"]["kind"], "resync_transcript");
    let resync = app.asked();
    app.act(gap());
    app.quiet();

    assert_eq!(app.answer(resync, refused()), [Change::Load]);
    assert!(app.open().outdated());
    let wait = app.waits();
    // Neither messages nor an old ticket start another wait or request.
    app.act(gap());
    app.act(Action::Tick);
    app.act(Action::Waited(resync));
    app.quiet();
    assert_eq!(app.act(Action::Waited(wait)), [Change::Load]);
    let resync = app.asked();
    app.act(Action::Waited(wait));
    app.quiet();

    // No answer in time is a failure too, and its wait is a new one.
    app.answer(resync, Err(NoAnswer::Unknown("timeout".into())));
    let wait = app.waits();
    // A snapshot ends the wait.
    app.act(page(1, 2, 0, &[user(1, "go"), reply(LIVE, "Hi")]));
    assert!(!app.open().outdated());
    app.act(Action::Waited(wait));
    app.quiet();
    assert_eq!(app.texts(), ["go", "Hi"]);
}

#[test]
fn a_resync_is_over_after_its_answer_and_its_snapshot_in_either_order() {
    let gap = || stream(1, 90, "x");
    let snapshot = || page(1, 2, 0, &[user(1, "go")]);
    for answer_first in [true, false] {
        let mut app = App::live(0, &[user(1, "go")]);
        app.act(gap());
        let resync = app.asked();
        if answer_first {
            app.answer(resync, Ok(accepted()));
        } else {
            app.act(snapshot());
        }
        app.act(gap());
        app.quiet();
        if answer_first {
            app.act(snapshot());
        } else {
            app.answer(resync, Ok(accepted()));
        }
        app.act(gap());
        app.asked();
    }
}

#[test]
fn what_is_asked_for_ends_with_its_connection() {
    let mut app = App::live(1, &[user(2, "go")]);
    app.act(Action::LoadOlder);
    app.act(lost());
    assert_eq!(app.open().older(), Older::More);

    let mut app = App::live(0, &[user(1, "go")]);
    app.act(stream(1, 90, "x"));
    let resync = app.asked();
    app.answer(resync, refused());
    let wait = app.waits();
    app.act(connected());
    let attach = app.asked();
    app.answer(attach, Ok(attached(2)));
    app.act(page(2, 1, 1, &[user(2, "go")]));
    app.act(Action::Waited(wait));
    app.quiet();
    // Nor does an answer from then end what is asked for now.
    app.act(stream(2, 90, "x"));
    app.asked();
    app.act(Action::LoadOlder);
    app.asked();
    app.answer(resync, refused());
    assert_eq!(app.open().older(), Older::Loading);
    app.quiet();
}

#[test]
fn older_pages_load_one_at_a_time_before_or_after_their_answer() {
    let mut app = App::live(3, &[user(4, "four")]);
    assert_eq!(app.open().older(), Older::More);
    assert_eq!(app.act(Action::LoadOlder), [Change::Load]);
    assert_eq!(
        *app.op(),
        json!({"op": "older_history", "attachment": 1, "cursor": "before 4"})
    );
    let first = app.asked();
    app.act(Action::LoadOlder);
    app.quiet();
    assert_eq!(app.open().older(), Older::Loading);
    assert_eq!(app.answer(first, Ok(STARTED)), []);
    app.act(history(1, 7, 2, &[user(3, "three")]));
    assert_eq!(app.texts(), ["three", "four"]);
    assert_eq!(app.open().older(), Older::More);

    // The page comes first: whose it is, only the answer tells.
    for (id, older, text) in [(8, 1, "two"), (9, 0, "one")] {
        app.act(Action::LoadOlder);
        let asked = app.asked();
        app.act(history(1, id, older, &[user(older + 1, text)]));
        assert_eq!(app.open().older(), Older::Loading);
        app.act(Action::LoadOlder);
        app.quiet();
        app.act(started(asked, id));
        assert_eq!(app.texts()[0], text);
    }
    assert_eq!(app.texts(), ["one", "two", "three", "four"]);
    assert_eq!(app.open().older(), Older::None);
    app.act(Action::LoadOlder);
    app.quiet();
}

#[test]
fn an_older_page_that_does_not_come_says_why_and_can_be_asked_for_again() {
    let mut app = App::live(3, &[user(4, "four")]);
    let failed = |app: &App| match app.open().older() {
        Older::Failed { reason } => reason,
        other => panic!("{other:?}"),
    };
    app.act(Action::LoadOlder);
    let asked = app.asked();
    app.answer(asked, refused());
    assert_eq!(failed(&app), "refused");
    // It came after all, once the next one was asked for.
    app.act(Action::LoadOlder);
    app.act(history(1, 7, 0, &[user(1, "late")]));
    assert_eq!(app.texts(), ["four"]);
    let asked = app.asked();
    app.answer(asked, refused());

    // Skipped before its answer and after it, with and without its number.
    for (number, answered, told) in [
        (8, false, true),
        (9, true, true),
        (10, true, false),
        (11, false, false),
    ] {
        app.act(Action::LoadOlder);
        assert_eq!(app.open().older(), Older::Loading);
        let asked = app.asked();
        let id = told.then_some(number);
        let answer = started(asked, number);
        if answered {
            app.act(answer.clone());
        }
        let kind = id.map(|_| "history_page");
        app.act(skipped(kind, Some(1), id));
        if !answered {
            app.act(answer);
        }
        assert_eq!(failed(&app), UNREADABLE);
        assert!(matches!(app.open().load(), Load::Live));
        // Its page is not taken for the next one.
        app.act(Action::LoadOlder);
        app.act(history(1, number, 0, &[user(1, "late")]));
        assert_eq!(app.texts(), ["four"]);
        let asked = app.asked();
        app.act(Action::Answered {
            ticket: asked,
            id: Some(number),
            answer: refused(),
        });
    }
    app.act(Action::LoadOlder);
    let asked = app.asked();
    app.act(started(asked, 12));
    app.act(history(1, 12, 2, &[user(3, "three")]));
    assert_eq!(app.texts(), ["three", "four"]);
    assert_eq!(app.open().older(), Older::More);
}

#[test]
fn the_page_of_a_request_given_up_before_its_number_is_known_never_joins() {
    // The message names no request, or another one.
    for named in [None, Some(3)] {
        for page_first in [false, true] {
            let mut app = App::live(4, &[user(5, "five")]);
            app.act(Action::LoadOlder);
            let first = app.asked();
            app.act(skipped(None, None, named));
            app.act(page(1, 2, 19, &[user(20, "twenty")]));
            assert!(matches!(app.open().older(), Older::Failed { .. }));
            // The next one need not wait for what becomes of it.
            app.act(Action::LoadOlder);
            let second = app.asked();
            let late = history(1, 7, 0, &[user(4, "four")]);
            let steps = if page_first {
                [late, started(first, 7)]
            } else {
                [started(first, 7), late]
            };
            for step in steps {
                app.act(step);
                assert_eq!(app.texts(), ["twenty"]);
            }
            app.act(history(1, 8, 18, &[user(19, "nineteen")]));
            app.act(started(second, 8));
            assert_eq!(app.texts(), ["nineteen", "twenty"]);
            assert_eq!(app.open().older(), Older::More);
        }
    }
}

#[test]
fn an_attach_that_fails_says_why_and_waits_for_the_user_or_a_new_connection() {
    let mut app = App::default();
    app.act(connected());
    app.act(directory(true, vec![row("a", json!({}))]));
    app.act(Action::Open("a".into()));
    let mut attach = app.asked();
    let retries = [Action::Open("a".into()), connected()];
    for (retry, answer) in retries.into_iter().zip([refused(), Ok(accepted())]) {
        let reason = answer.as_ref().err().map(ToString::to_string);
        let reason = reason.unwrap_or_else(|| UNEXPECTED.into());
        app.answer(attach, answer);
        assert_eq!(*app.open().load(), Load::Failed { reason });
        app.act(Action::Tick);
        app.quiet();
        app.act(retry);
        assert_eq!(*app.open().load(), Load::Loading);
        attach = app.asked();
    }
}

#[test]
fn an_unreadable_snapshot_fails_a_load_and_marks_an_open_transcript_outdated() {
    for kind in [Some("snapshot"), None] {
        let mut app = App::attached();
        app.act(skipped(kind, Some(1), None));
        let reason = UNREADABLE.into();
        assert_eq!(*app.open().load(), Load::Failed { reason });
        app.act(page(1, 1, 0, &[user(1, "late")]));
        assert_eq!(app.open().entries(), None);
        app.quiet();
    }

    let mut app = App::live(0, &[user(1, "go")]);
    app.act(skipped(Some("snapshot"), Some(1), None));
    assert_eq!(
        app.state(),
        Some((Load::Live, Older::None, true, None, None, None))
    );
    // The next would be as unreadable, so none is asked for.
    app.act(stream(1, 90, "x"));
    app.quiet();
    app.act(page(1, 2, 0, &[user(1, "go"), reply(2, "Hi")]));
    assert!(!app.open().outdated());
    assert_eq!(app.texts(), ["go", "Hi"]);
    // A message without a name may have been one.
    app.act(skipped(None, None, None));
    assert!(app.open().outdated());
    app.quiet();
    app.act(page(1, 3, 0, &[user(1, "go"), reply(2, "Hi")]));
    assert!(!app.open().outdated());
    // Another attachment's says nothing of this one.
    app.act(skipped(Some("snapshot"), Some(9), None));
    assert!(!app.open().outdated());
}

#[test]
fn a_message_the_client_does_not_know_is_told_once_until_a_new_connection() {
    let unknown = || skipped(Some("news"), None, None);
    let mut app = App::live(0, &[user(1, "go")]);
    assert!(!app.client.skipped());
    assert_eq!(app.act(unknown()), [Change::Skipped]);
    assert_eq!(app.act(unknown()), []);
    assert_eq!(
        app.state(),
        Some((Load::Live, Older::None, false, None, None, None))
    );
    app.act(lost());
    assert!(app.client.skipped());
    assert!(app.act(connected()).contains(&Change::Skipped));
    assert!(!app.client.skipped());
}

#[test]
fn an_attachment_the_host_ends_is_made_again_only_where_that_helps() {
    let mut app = App::live(0, &[user(1, "go")]);
    app.act(shared(json!({"frame": "resync_required", "attachment": 1})));
    assert_eq!(*app.open().load(), Load::Loading);
    let attach = app.asked();
    app.answer(attach, Ok(attached(2)));
    app.act(page(2, 1, 0, &[user(1, "go")]));

    // Attaching a released session would load it on the host again.
    app.act(shared(json!({"frame": "detached", "attachment": 2})));
    assert_eq!(*app.open().load(), Load::Ended);
    app.act(connected());
    app.quiet();
    assert_eq!(app.texts(), ["go"]);
    app.act(Action::Open("a".into()));
    assert_eq!(app.op()["op"], "attach");
}

#[test]
fn an_answer_for_an_earlier_session_or_connection_changes_nothing() {
    let mut app = App::default();
    app.act(connected());
    let rows = vec![row("a", json!({})), row("b", json!({}))];
    app.act(directory(true, rows));
    app.act(Action::Open("a".into()));
    let a = app.asked();
    app.act(Action::Open("b".into()));
    let before = app.asked();
    app.act(connected());
    let b = app.asked();
    app.answer(a, Ok(attached(1)));
    app.answer(before, refused());
    app.answer(b, Ok(attached(3)));
    app.act(page(1, 1, 0, &[user(1, "of a")]));
    assert_eq!(app.open().entries(), None);
    app.act(page(3, 1, 0, &[user(1, "of b")]));
    assert_eq!(app.texts(), ["of b"]);
}

#[test]
fn a_cut_row_is_read_from_its_attachment_and_shown_whole() {
    let cut = PageItem {
        truncated_bytes: Some(6),
        origin: None,
        turn: None,
        ..reply(2, "All")
    };
    let mut app = App::live(0, &[user(1, "go"), cut]);
    let changes = app.act(Action::ReadRow(key(2)));
    let [
        Change::ReadRow {
            attachment: 1,
            agent: None,
            row,
        },
    ] = &changes[..]
    else {
        panic!("{changes:?}");
    };
    assert_eq!(
        **row,
        Row {
            key: key(2),
            row: TranscriptRow::assistant("All"),
            truncated: Some(6),
            origin: None,
            turn: None,
            caught_up: false,
        }
    );
    assert_eq!(app.act(Action::ReadRow(key(2))), []);
    let read = |app: &App| {
        app.open()
            .show(key(2))
            .unwrap()
            .cut
            .map(|cut| cut.read.clone())
    };
    assert_eq!(read(&app), Some(ReadState::Reading));
    let answer = |session: &str| Action::RowRead {
        session: session.into(),
        agent: None,
        key: key(2),
        row: Box::new(Ok(Row {
            row: TranscriptRow::assistant("All of it"),
            ..(**row).clone()
        })),
    };
    app.act(answer("b"));
    assert_eq!(app.texts(), ["go", "All"]);
    app.act(answer("a"));
    assert_eq!((app.texts(), read(&app)), (vec!["go", "All of it"], None));
}

#[test]
fn a_cut_row_is_read_only_from_an_attachment_the_host_sends_to() {
    let rows = |text: &str| {
        let cut = PageItem {
            truncated_bytes: Some(6),
            origin: None,
            turn: None,
            ..reply(2, text)
        };
        [user(1, "go"), cut]
    };
    let mut app = App::live(0, &rows("All"));
    let ask = || Action::ReadRow(key(2));
    app.act(lost());
    assert_eq!(app.act(ask()), []);
    app.act(connected());
    assert_eq!(app.act(ask()), []);
    let attach = app.asked();
    app.answer(attach, Ok(attached(4)));
    assert_eq!(app.act(ask()), []);
    app.act(page(4, 1, 0, &rows("All")));
    assert!(matches!(
        app.act(ask())[..],
        [Change::ReadRow { attachment: 4, .. }]
    ));
    app.act(shared(json!({"frame": "detached", "attachment": 4})));
    app.act(Action::RowRead {
        session: "a".into(),
        agent: None,
        key: key(2),
        row: Box::new(Err("cut".into())),
    });
    assert_eq!(app.act(ask()), []);
}

#[test]
fn a_clone_that_failed_says_why() {
    let clone = |state: &str, name: &str| {
        let row = json!({"kind": "tool", "call_id": "c", "name": name, "activity_kind": "tool",
            "state": state, "subject": "https://example.com/plak", "detail": "no access"});
        item(1, serde_json::from_value(row).unwrap())
    };
    let failed = |older, items: &[PageItem]| {
        let app = App::live(older, items);
        app.open().clone_failed().map(str::to_owned)
    };
    let why = Some("no access".to_owned());
    let first = clone("failed", "clone_repository");
    assert_eq!(failed(0, &[first.clone(), reply(2, "no")]), why);
    assert_eq!(failed(0, &[clone("done", "clone_repository")]), None);
    assert_eq!(failed(0, &[clone("failed", "bash")]), None);
    // Only the host's own first step.
    assert_eq!(failed(0, &[user(0, "yes"), first.clone()]), None);
    assert_eq!(failed(3, &[first]), None);
}

#[test]
fn a_group_says_what_its_steps_did() {
    use StepKind::{
        Command, Edit, List, Other, Plan, Read, Search, StartAgent, WaitForAgents, Web,
    };
    let tool = |name: &str, state: &str, subject: Option<&str>| {
        json!({"kind": "tool", "call_id": "c", "name": name, "activity_kind": "tool",
            "state": state, "subject": subject})
    };
    let process = |outcome: Value| json!({"kind": "process", "job_id": "p", "outcome": outcome});
    let exited = |code: Option<i32>| process(json!({"exited": {"code": code}}));
    let work = |rows: Vec<Value>| {
        let rows = (1..).zip(rows);
        let rows: Vec<_> = rows
            .map(|(anchor, row)| item(anchor, serde_json::from_value(row).unwrap()))
            .collect();
        let app = App::live(0, &rows);
        let [Entry::Group(group)] = app.open().entries().unwrap() else {
            panic!("one group");
        };
        let work = app.open().work(group);
        let done = work.done.iter();
        let done: Vec<_> = done
            .map(|done| (done.kind, done.times, done.subjects))
            .collect();
        (done, work.failed)
    };
    // By kind in the order they first came. A file read twice is one file, and
    // the same name counts for each kind.
    assert_eq!(
        work(vec![
            tool("bash", "done", Some("ls")),
            tool("read", "done", Some("a.rs")),
            tool("edit", "failed:no match", Some("a.rs")),
            tool("read", "done:2s", Some("b.rs")),
            tool("write", "done", Some("a.rs")),
            tool("read", "interrupted", Some("a.rs")),
            tool("bash", "done", Some("ls")),
        ]),
        (vec![(Command, 2, 1), (Read, 3, 2), (Edit, 2, 1)], 1)
    );
    assert_eq!(
        work(vec![
            tool("grep", "done", None),
            tool("ls", "done", None),
            tool("web_search", "done", Some("a")),
            tool("web_fetch", "done", Some("b")),
            tool("spawn_agent", "done", None),
            tool("wait_agents", "done", None),
            tool("update_plan", "done", None),
            tool("mcp__linear__get_issue", "overflow", None),
            tool("grep", "rejected", None),
        ]),
        (
            vec![
                (Search, 2, 1),
                (List, 1, 1),
                (Web, 2, 2),
                (StartAgent, 1, 1),
                (WaitForAgents, 1, 1),
                (Plan, 1, 1),
                (Other, 1, 1),
            ],
            2
        )
    );
    // Only a process that is known to have gone wrong did.
    for (row, failed) in [
        (exited(Some(1)), 1),
        (exited(Some(-1)), 1),
        (exited(Some(0)), 0),
        (exited(None), 0),
        (process(json!("stopped")), 0),
    ] {
        assert_eq!(
            work(vec![row.clone()]),
            (vec![(Other, 1, 1)], failed),
            "{row}"
        );
    }
}

#[test]
fn only_a_queue_the_host_sends_costs_a_look_at_it() {
    let queue = || {
        let (items, drain) = (Vec::new(), QueueDrainState::LiveAutoDrain);
        let queue = ObservationV14::QueueSnapshot { items, drain };
        event(1, v14::Observation::Draft(queue))
    };
    let mut app = App::live(0, &[]);
    app.act(queue());
    assert!(app.open().queue().is_some());
    // Only a look can bring it back.
    app.client.open.as_mut().unwrap().queue = None;
    app.turn(1, "t", true);
    assert!(app.open().queue().is_none());
    app.act(queue());
    assert!(app.open().queue().is_some());
}

#[test]
fn the_folder_is_read_again_when_a_turn_or_a_step_that_may_write_ends() {
    // How often the folder is read, which the host answers.
    let reads = |app: &mut App, actions: Vec<Action>| {
        let mut asked: Vec<_> = actions.into_iter().flat_map(|act| app.act(act)).collect();
        asked.retain(|change| matches!(change, Change::Call { .. }));
        for change in &asked {
            if let Change::Call { ticket, .. } = change {
                let (ticket, answer) = (*ticket, Err(NoAnswer::Refused("no".into())));
                app.act(Action::Called { ticket, answer });
            }
        }
        asked.len()
    };
    let tool = |anchor, name: &str, state: &str| {
        let row = json!({"kind": "tool", "call_id": "c", "name": name,
            "activity_kind": "tool", "state": state});
        item(anchor, serde_json::from_value(row).unwrap())
    };
    let mut app = App::live(1, &[user(5, "go")]);
    let shown = Action::Folder(crate::FolderAction::ShowFiles(true));
    assert_eq!(reads(&mut app, vec![shown]), 1);
    assert_eq!(reads(&mut app, turn(1, "t", true).into()), 0);
    let mut rows = vec![user(5, "go")];
    for (revision, name, state, times) in [
        (2, "edit", "running", 0),
        (3, "edit", "done", 1),
        (4, "read", "done", 0),
        // It was over before the client heard of it.
        (5, "bash", "failed:exit 1", 1),
    ] {
        let at = 5 + revision.max(3);
        rows.retain(|row| row.key != key(at));
        rows.push(tool(at, name, state));
        let page = page(1, revision, 1, &rows);
        assert_eq!(reads(&mut app, vec![page]), times, "{name} {state}");
    }
    assert_eq!(reads(&mut app, turn(1, "t", false).into()), 1);
    app.act(Action::LoadOlder);
    let older = app.asked();
    app.answer(older, Ok(STARTED));
    let old = history(1, 7, 0, &[tool(1, "edit", "done")]);
    assert_eq!(reads(&mut app, vec![old]), 0);
}

#[test]
fn the_transcript_tells_which_sub_agents_there_are() {
    let told = |anchor, agent: &str, event: &str| {
        let row = json!({"kind": "milestone", "agent_id": agent, "event": event});
        item(anchor, serde_json::from_value(row).unwrap())
    };
    let mut app = App::live(1, &[user(5, "go"), told(6, "c2", "spawned")]);
    let agents = |app: &App| app.client.open().unwrap().agents().to_vec();
    assert_eq!(agents(&app), ["c2"]);
    let rows = [told(7, "c2", "finished"), told(8, "c1", "spawned")];
    app.act(page(1, 2, 1, &rows));
    assert_eq!(agents(&app), ["c2", "c1"]);
}
