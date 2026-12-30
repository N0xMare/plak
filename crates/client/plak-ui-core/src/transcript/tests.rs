use std::collections::{BTreeMap, HashMap, HashSet};

use plakd_wire_types::v14::RowOrigin;
use plakd_wire_types::views::presentation::ActivityKind;
use plakd_wire_types::views::transcript::{
    AgentMilestone, AutoContinue, Lane, MilestoneEvent, NoticeScope, ProcessNotice, ProcessOutcome,
    RetryItem, ThinkingRow, ToolItem,
};

use super::*;

type Rows = BTreeMap<RowKey, (TranscriptRow, Option<u64>)>;

fn key(anchor: u64) -> RowKey {
    RowKey::new(anchor, Lane::Runtime, 0)
}

/// The key of the `segment`th streamed reply. The host hashes it, so a later
/// one can sort first.
fn live_key(segment: u32) -> RowKey {
    RowKey::new(1 << 63, Lane::Runtime, 900 - segment)
}

fn plain(anchor: u64) -> RowId {
    RowId {
        key: key(anchor),
        reuse: 0,
    }
}

fn streaming(segment: u32) -> RowId {
    RowId {
        key: live_key(segment),
        reuse: 0,
    }
}

fn assistant(text: &str) -> TranscriptRow {
    TranscriptRow::assistant(text)
}

fn thinking(text: &str) -> TranscriptRow {
    TranscriptRow::Thinking(ThinkingRow {
        location_key: "l".into(),
        text: text.into(),
        elapsed_ms: None,
    })
}

fn tool(name: &str, state: &str) -> TranscriptRow {
    TranscriptRow::Tool(ToolItem {
        wire_operation: None,
        call_id: name.into(),
        name: name.into(),
        exposed_name: None,
        kind: ActivityKind::Tool,
        state: state.into(),
        subject: None,
        detail: None,
        started_at_ms: None,
        finished_at_ms: None,
        parent_call_id: None,
        cell_id: None,
        wait: None,
    })
}

fn text(row: &TranscriptRow) -> String {
    match row {
        TranscriptRow::Tool(tool) => format!("{} {}", tool.name, tool.state),
        row => row.text().unwrap_or("-").to_owned(),
    }
}

/// `row` as a page carries it.
fn page(row: &TranscriptRow) -> (TranscriptRow, Option<u64>) {
    let mut row = row.clone();
    let body = bodies::body_mut(&mut row);
    let omitted = body.map_or(0, |body| body.split_off(body.len().min(24 << 10)).len());
    (row, (omitted > 0).then_some(omitted as u64))
}

/// `kib` KiB of text that repeats nowhere.
fn long(kib: usize) -> String {
    let words: Vec<_> = (0..kib * 300).map(|n| n.to_string()).collect();
    let mut text = words.join(" ");
    text.truncate(kib << 10);
    assert_eq!(text.len(), kib << 10);
    text
}

/// An entry as a UI draws it: its text, and the missing bytes and read state of
/// each row in it.
type Drawn = (Entry, String, Vec<Option<(u64, ReadState)>>);

/// One UI over one view. It redraws only what a splice names, and every
/// update checks that this drew the whole list right.
#[derive(Default)]
struct Screen {
    transcript: Transcript,
    rows: Rows,
    drawn: Vec<Drawn>,
    /// The replies that rows name, where the host tells.
    origins: BTreeMap<RowKey, u32>,
    /// Whether the host says that all before the live reply is stored.
    caught_up: bool,
}

impl Screen {
    /// The view holds `rows` now.
    fn update(&mut self, rows: Rows, turn: Option<&str>) -> Option<Splice> {
        let before = std::mem::replace(&mut self.rows, rows);
        let rows = self.rows.iter().map(|(key, (row, truncated))| Row {
            key: *key,
            row: row.clone(),
            truncated: *truncated,
            turn: None,
            origin: self
                .origins
                .get(key)
                .map(|n| RowOrigin::Reply(n.to_string())),
            caught_up: self.caught_up && key.anchor == 1 << 63,
        });
        let changed = self.rows.iter();
        let changed = changed.filter(|(key, held)| before.get(key) != Some(held));
        let changed: Vec<_> = changed.map(|(key, _)| *key).collect();
        let rows: Vec<_> = rows.collect();
        let splice = self.transcript.update(&rows, &changed, turn);
        self.draw(splice);
        splice
    }

    fn set(&mut self, rows: &[(RowKey, TranscriptRow)], turn: Option<&str>) -> Option<Splice> {
        let rows = rows.iter().map(|(key, row)| (*key, (row.clone(), None)));
        self.update(rows.collect(), turn)
    }

    fn grow(&mut self, key: RowKey, more: &str) -> Option<Splice> {
        let Some((TranscriptRow::Assistant { text }, _)) = self.rows.get_mut(&key) else {
            panic!("no live row");
        };
        text.push_str(more);
        let splice = self.transcript.grow(key, text);
        self.draw(splice);
        splice
    }

    fn ask(&mut self, key: RowKey) -> Option<Splice> {
        let splice = self.transcript.ask(key);
        self.draw(splice);
        splice
    }

    fn answer(&mut self, key: RowKey, text: Result<String, String>) -> Option<Splice> {
        let page = &self.rows[&key].0;
        let whole = text.map(|text| {
            let mut whole = page.clone();
            *bodies::body_mut(&mut whole).unwrap() = text;
            whole
        });
        let splice = self.transcript.answer(key, page, whole);
        self.draw(splice);
        splice
    }

    fn draw(&mut self, splice: Option<Splice>) {
        let now: Vec<Drawn> = self
            .transcript
            .entries()
            .unwrap()
            .iter()
            .map(|entry| {
                let keys = match entry {
                    Entry::Row { key, .. } => std::slice::from_ref(key),
                    Entry::Group(group) => &group.steps,
                };
                let rows = keys.iter().map(|key| self.show(*key).unwrap());
                let cut = |cut: Cut<'_>| (cut.missing, cut.read.clone());
                let (texts, cuts): (Vec<_>, _) = rows
                    .map(|shown| (text(shown.row), shown.cut.map(cut)))
                    .unzip();
                (entry.clone(), texts.join("|"), cuts)
            })
            .collect();
        if let Some(Splice {
            start,
            removed,
            inserted,
        }) = splice
        {
            let new = now[start..start + inserted].to_vec();
            self.drawn.splice(start..start + removed, new);
        }
        assert!(self.drawn == now, "{splice:?} left out a change");
        let mut names = HashSet::new();
        assert!(now.iter().all(|(entry, ..)| match entry {
            Entry::Row { id, .. } => names.insert((Some(*id), None)),
            Entry::Group(group) => names.insert((None, Some(group.id))),
        }));
    }

    fn show(&self, key: RowKey) -> Option<Shown<'_>> {
        let row = self.rows.get(&key).map(|(row, _)| row);
        self.transcript.show(key, row)
    }

    /// Each row on its own with its identity, and each group as its steps.
    fn shown(&self) -> Vec<(Option<RowId>, String)> {
        self.drawn
            .iter()
            .map(|(entry, text, _)| match entry {
                Entry::Row { id, .. } => (Some(*id), text.clone()),
                Entry::Group(_) => (None, text.clone()),
            })
            .collect()
    }

    fn texts(&self) -> Vec<String> {
        self.drawn.iter().map(|(_, text, _)| text.clone()).collect()
    }

    fn id_of(&self, text: &str) -> RowId {
        let found = self.shown().into_iter().find(|(_, shown)| shown == text);
        found.unwrap().0.unwrap()
    }

    fn groups(&self) -> Vec<ToolGroup> {
        let groups = self.drawn.iter().filter_map(|(entry, ..)| match entry {
            Entry::Group(group) => Some(group.clone()),
            Entry::Row { .. } => None,
        });
        groups.collect()
    }
}

/// What happens in the host.
enum Step {
    Begin(&'static str),
    /// Text of the reply that streams, or of a new one.
    Say(String),
    /// The reply is complete: no later snapshot carries it as live.
    Settle,
    Store(Vec<(RowKey, TranscriptRow)>),
    /// The turn's last rows, then its end.
    End(Vec<(RowKey, TranscriptRow)>),
}

fn say(text: &str) -> Step {
    Step::Say(text.into())
}

/// The most of a live reply the host keeps.
const LIVE: usize = 64 << 10;

/// The host as `home/socket/refresh.rs` behaves: a commit sends a snapshot
/// with the reply that streams; an attach sends one without it, and the next
/// text brings it back.
#[derive(Default)]
struct Host {
    stored: Rows,
    segment: u32,
    live: Option<String>,
    settled: bool,
    turn: Option<&'static str>,
    /// Where the live row starts for a client that resynced.
    from: usize,
}

impl Host {
    fn snapshot(&self, live: bool) -> Rows {
        let mut rows = self.stored.clone();
        if let Some(text) = self.live.as_ref().filter(|_| live && !self.settled) {
            rows.insert(live_key(self.segment), (assistant(text), None));
        }
        rows
    }

    /// Runs `step`, sending what it sends to `screen` when one is attached.
    fn run(&mut self, step: &Step, screen: Option<&mut Screen>) {
        match step {
            Step::Begin(turn) => self.turn = Some(turn),
            Step::Say(more) => {
                if self.live.is_none() || self.settled {
                    self.segment += 1;
                    self.settled = false;
                    self.live = Some(String::new());
                    self.from = 0;
                }
                let key = live_key(self.segment);
                let text = self.live.as_mut().unwrap();
                let more = &more[..more.len().min(LIVE - text.len())];
                text.push_str(more);
                let Some(screen) = screen else { return };
                if screen.rows.contains_key(&key) {
                    screen.grow(key, more);
                } else {
                    let mut rows = self.stored.clone();
                    let rest = &self.live.as_ref().unwrap()[self.from..];
                    rows.insert(key, (assistant(rest), None));
                    screen.update(rows, self.turn);
                }
                return;
            }
            Step::Settle => {
                self.settled = true;
                return;
            }
            Step::Store(rows) => self.store(rows),
            Step::End(rows) => {
                self.store(rows);
                self.live = None;
                if let Some(screen) = screen {
                    screen.update(self.snapshot(false), self.turn);
                    screen.update(self.snapshot(false), None);
                }
                self.turn = None;
                return;
            }
        }
        if let Some(screen) = screen {
            screen.update(self.snapshot(true), self.turn);
        }
    }

    fn store(&mut self, rows: &[(RowKey, TranscriptRow)]) {
        self.stored
            .extend(rows.iter().map(|(key, row)| (*key, page(row))));
    }

    fn attach(&self, screen: &mut Screen) {
        screen.update(self.snapshot(false), self.turn);
    }

    /// Answers a resync with the whole reply, or as older hosts do: without
    /// it, and later only with the text that follows.
    fn resync(&mut self, screen: &mut Screen, whole: bool) {
        if !whole {
            self.from = self.live.as_ref().map_or(0, String::len);
        }
        screen.update(self.snapshot(whole), self.turn);
    }
}

/// A turn with two tool rounds, whose prose is stored late and ahead of its
/// tool rows, the second below thinking that never streamed; a commit while the
/// last reply streams; a turn interrupted in a reply, and one in a tool; a turn
/// whose next replies start before the ones ahead of them are stored.
fn script() -> Vec<Step> {
    let above = |anchor, slot| RowKey::new(anchor, Lane::Runtime, (1_u32 << 31) + slot);
    vec![
        Step::Begin("t1"),
        Step::Store(vec![(key(1), TranscriptRow::user("look"))]),
        say("Look"),
        say("ing around."),
        Step::Settle,
        Step::Store(vec![(key(3), tool("read", "running"))]),
        Step::Store(vec![
            (above(2, 0), assistant("Looking around.")),
            (key(3), tool("read", "done")),
        ]),
        say("Look"),
        say("ing closer."),
        Step::Settle,
        Step::Store(vec![(key(5), tool("grep", "running"))]),
        Step::Store(vec![
            (above(4, 0), thinking("Where is it?")),
            (above(4, 1), assistant("Looking closer.")),
            (key(5), tool("grep", "done")),
        ]),
        say("Found"),
        Step::Store(vec![(
            key(6),
            TranscriptRow::info(NoticeScope::Host, "note"),
        )]),
        say(" it."),
        Step::Settle,
        Step::End(vec![(key(7), assistant("Found it."))]),
        Step::Begin("t2"),
        Step::Store(vec![(key(8), TranscriptRow::user("more"))]),
        say("Let me"),
        Step::End(vec![(key(9), TranscriptRow::Interrupted)]),
        Step::Begin("t3"),
        Step::Store(vec![(key(10), TranscriptRow::user("again"))]),
        say("Trying."),
        Step::Settle,
        Step::Store(vec![(key(11), tool("write", "running"))]),
        Step::End(vec![
            (key(11), tool("write", "interrupted")),
            (key(12), TranscriptRow::Interrupted),
        ]),
        Step::Begin("t4"),
        Step::Store(vec![(key(13), TranscriptRow::user("go"))]),
        say("One."),
        Step::Settle,
        Step::Store(vec![(key(15), tool("read", "running"))]),
        say("Two"),
        say("."),
        Step::Settle,
        Step::Store(vec![(key(17), tool("grep", "running"))]),
        say("Three"),
        Step::Store(vec![
            (above(14, 0), assistant("One.")),
            (key(15), tool("read", "done")),
            (above(16, 0), assistant("Two.")),
            (key(17), tool("grep", "done")),
        ]),
        say("."),
        Step::Settle,
        Step::End(vec![(key(18), assistant("Three."))]),
    ]
}

/// A screen on a host that names the replies of [`script`], and one on a host
/// that does not.
fn screens() -> [fn() -> Screen; 2] {
    let naming = || {
        let above = |anchor, slot| RowKey::new(anchor, Lane::Runtime, (1_u32 << 31) + slot);
        let stored = [
            (key(3), 1),
            (above(2, 0), 1),
            (key(5), 2),
            (above(4, 1), 2),
            (key(7), 3),
            (key(11), 5),
            (key(15), 6),
            (above(14, 0), 6),
            (key(17), 7),
            (above(16, 0), 7),
            (key(18), 8),
        ];
        let live = (1..=8).map(|n| (live_key(n), n));
        Screen {
            origins: stored.into_iter().chain(live).collect(),
            ..Screen::default()
        }
    };
    [Screen::default, naming]
}

/// What an uninterrupted UI shows after each step.
fn uninterrupted(script: &[Step]) -> Vec<Vec<(Option<RowId>, String)>> {
    let [plain, naming] = screens().map(|screen| {
        let (mut host, mut screen) = (Host::default(), screen());
        host.attach(&mut screen);
        let steps = script.iter().map(|step| {
            host.run(step, Some(&mut screen));
            screen.shown()
        });
        steps.collect::<Vec<_>>()
    });
    assert_eq!(plain, naming);
    plain
}

#[test]
fn a_reply_keeps_its_identity_and_its_place_from_its_first_text_to_its_stored_row() {
    let trace = uninterrupted(&script());
    let row = |id, text: &str| (Some(id), text.to_owned());
    let step = |text: &str| (None, text.to_owned());
    let mut shown = vec![row(plain(1), "look"), row(streaming(1), "Looking around.")];
    let and = |shown: &[_], more: &[_]| [shown, more].concat();
    // While its tool runs the host has the reply in neither place.
    assert_eq!(trace[5], and(&shown, &[step("read running")]));
    shown.push(step("read done"));
    assert_eq!(trace[6], shown);
    let closer = row(streaming(2), "Looking closer.");
    assert_eq!(
        trace[10],
        and(&shown, &[closer.clone(), step("grep running")])
    );
    // Thinking that never streamed is stored above the reply.
    let thought = RowKey::new(4, Lane::Runtime, 1 << 31);
    let thought = RowId {
        key: thought,
        reuse: 0,
    };
    shown.extend([row(thought, "Where is it?"), closer, step("grep done")]);
    assert_eq!(trace[11], shown);
    shown.extend([row(plain(6), "note"), row(streaming(3), "Found it.")]);
    assert_eq!(trace[16], shown);
    // An interrupted reply is never stored, so it goes with its turn, in the
    // middle of its text or while it waits for a tool.
    assert_eq!(trace[19].last(), Some(&row(streaming(4), "Let me")));
    shown.extend([row(plain(8), "more"), row(plain(9), "-")]);
    assert_eq!(trace[20], shown);
    shown.push(row(plain(10), "again"));
    let waiting = [row(streaming(5), "Trying."), step("write running")];
    assert_eq!(trace[25], and(&shown, &waiting));
    shown.extend([step("write interrupted"), row(plain(12), "-")]);
    assert_eq!(trace[26], shown);
    // The next replies do not take away those that still wait to be stored.
    shown.push(row(plain(13), "go"));
    let last = |state: &str, three: &str| {
        vec![
            row(streaming(6), "One."),
            step(&format!("read {state}")),
            row(streaming(7), "Two."),
            step(&format!("grep {state}")),
            row(streaming(8), three),
        ]
    };
    assert_eq!(trace[33], and(&shown, &last("running", "")[..3]));
    assert_eq!(trace[36], and(&shown, &last("running", "Three")));
    assert_eq!(trace[37], and(&shown, &last("done", "Three")));
    assert_eq!(trace[40], and(&shown, &last("done", "Three.")));
}

#[test]
fn a_reconnect_after_any_message_shows_what_an_uninterrupted_run_shows() {
    let script = script();
    let expected = uninterrupted(&script);
    for screen in screens() {
        for cut in 0..script.len() {
            let (mut host, mut screen) = (Host::default(), screen());
            host.attach(&mut screen);
            for (at, step) in script.iter().enumerate() {
                host.run(step, Some(&mut screen));
                if at == cut {
                    host.attach(&mut screen);
                }
                assert_eq!(screen.shown(), expected[at], "cut {cut}, step {at}");
            }
        }
    }
}

#[test]
fn a_reconnect_that_missed_messages_keeps_every_identity_already_shown() {
    let script = script();
    let expected = uninterrupted(&script);
    let last = expected.last().unwrap();
    for screen in screens() {
        for cut in 0..script.len() {
            for back in cut + 1..script.len() {
                let (mut host, mut screen) = (Host::default(), screen());
                let mut seen = HashSet::new();
                host.attach(&mut screen);
                for (at, step) in script.iter().enumerate() {
                    let attached = at <= cut || at > back;
                    host.run(step, attached.then_some(&mut screen));
                    if at == back {
                        host.attach(&mut screen);
                    }
                    seen.extend(screen.shown().into_iter().filter_map(|(id, _)| id));
                }
                let shown = screen.shown();
                assert_eq!(shown.len(), last.len(), "cut {cut}, back {back}");
                for ((id, text), (wanted, same)) in shown.iter().zip(last) {
                    assert_eq!(text, same, "cut {cut}, back {back}");
                    if wanted.is_some_and(|wanted| seen.contains(&wanted)) {
                        assert_eq!(id, wanted, "cut {cut}, back {back}: {text}");
                    }
                }
            }
        }
    }
}

#[test]
fn a_resync_after_any_message_shows_what_an_uninterrupted_run_shows() {
    let script = script();
    let expected = uninterrupted(&script);
    for screen in screens() {
        for cut in 0..script.len() {
            let (mut host, mut screen) = (Host::default(), screen());
            host.attach(&mut screen);
            for (at, step) in script.iter().enumerate() {
                host.run(step, Some(&mut screen));
                if at == cut {
                    host.resync(&mut screen, true);
                }
                assert_eq!(screen.shown(), expected[at], "cut {cut}, step {at}");
            }
        }
    }
}

#[test]
fn a_resync_with_an_older_host_takes_no_text_back_and_ends_the_same() {
    let script = script();
    let expected = uninterrupted(&script);
    for screen in screens() {
        for cut in 0..script.len() {
            let (mut host, mut screen) = (Host::default(), screen());
            let mut read: HashMap<RowId, String> = HashMap::new();
            host.attach(&mut screen);
            for (at, step) in script.iter().enumerate() {
                host.run(step, Some(&mut screen));
                if at == cut {
                    host.resync(&mut screen, false);
                }
                let shown = screen.shown();
                assert_eq!(shown.len(), expected[at].len(), "cut {cut}, step {at}");
                for ((id, text), (same, whole)) in shown.into_iter().zip(&expected[at]) {
                    assert_eq!(id, *same, "cut {cut}, step {at}");
                    assert!(whole.starts_with(&text), "cut {cut}, step {at}: {text}");
                    let before = id.and_then(|id| read.insert(id, text.clone()));
                    let before = before.unwrap_or_default();
                    assert!(text.starts_with(&before), "cut {cut}, step {at}: {text}");
                }
            }
            assert_eq!(&screen.shown(), expected.last().unwrap(), "cut {cut}");
        }
    }
}

#[test]
fn a_reply_longer_than_a_page_never_loses_text_already_shown() {
    for kib in [25, 64, 80] {
        let reply = long(kib);
        let chunk = |n: usize| &reply[reply.len() * n / 5..reply.len() * (n + 1) / 5];
        let mut script = vec![
            Step::Begin("t"),
            Step::Store(vec![(key(1), TranscriptRow::user("go"))]),
        ];
        script.extend((0..5).map(|n| say(chunk(n))));
        script.extend([
            Step::Settle,
            Step::Store(vec![(key(3), tool("read", "running"))]),
            Step::Store(vec![
                (key(2), assistant(&reply)),
                (key(3), tool("read", "done")),
            ]),
            Step::End(vec![]),
        ]);
        // The connection drops after step `cut` and is back after step `back`;
        // where they are the same, no message is lost.
        for cut in 0..script.len() {
            for back in cut..script.len() {
                let (mut host, mut screen) = (Host::default(), Screen::default());
                let mut read = 0;
                host.attach(&mut screen);
                for (at, step) in script.iter().enumerate() {
                    let attached = at <= cut || at > back;
                    host.run(step, attached.then_some(&mut screen));
                    if at == back {
                        host.attach(&mut screen);
                    }
                    let texts = screen.texts();
                    let shown = texts.get(1).filter(|text| !text.starts_with("read"));
                    let shown = shown.map_or("", String::as_str);
                    let case = format!("{kib} KiB, cut {cut}, back {back}, step {at}");
                    assert!(reply.starts_with(shown), "{case}");
                    assert!(shown.len() >= read, "{case}: {} of {read}", shown.len());
                    read = shown.len();
                }
                // What streamed while away is only in the stored row, whose
                // page carries 24 KiB.
                let streamed = (2..7).filter(|at| *at <= cut || *at > back);
                let held = streamed.max().map_or(0, |at| reply.len() * (at - 1) / 5);
                let whole = held.clamp(24 << 10, LIVE);
                let shown = screen.show(key(2)).unwrap();
                assert_eq!(shown.row, &assistant(&reply[..whole]));
                let missing = shown.cut.map_or(0, |cut| cut.missing);
                assert_eq!(missing, (reply.len() - whole) as u64);
            }
        }
    }
}

#[test]
fn a_view_that_catches_up_with_the_held_reply_shows_its_text_again() {
    let mut screen = Screen::default();
    let live = |text: &str| [(live_key(1), assistant(text))];
    screen.set(&live("One two"), Some("t"));
    // It has less than was shown, from the start, then the same, then more.
    assert_eq!(screen.set(&live("One"), Some("t")), None);
    assert_eq!(screen.texts(), ["One two"]);
    assert_eq!(screen.grow(live_key(1), " tw"), None);
    screen.grow(live_key(1), "o three");
    assert_eq!(screen.texts(), ["One two three"]);
}

/// A user row, then `text` streaming, then a snapshot without it.
fn waiting(text: &str) -> Screen {
    let mut screen = Screen::default();
    let user = (key(10), TranscriptRow::user("go"));
    screen.set(&[user.clone(), (live_key(1), assistant(text))], Some("t"));
    assert_eq!(screen.set(&[user], Some("t")), None, "it stays as it was");
    assert_eq!(screen.texts(), ["go", text]);
    screen
}

#[test]
fn a_reply_takes_the_first_new_row_of_its_kind_that_starts_with_it() {
    let mut screen = waiting("The answer");
    screen.set(
        &[
            (key(10), TranscriptRow::user("go")),
            (key(11), thinking("The answer needs a look")),
            (key(12), assistant("An earlier reply")),
            (key(13), assistant("The answer is 4")),
            (key(14), assistant("The answer is final")),
        ],
        Some("t"),
    );
    let ids: Vec<_> = screen
        .shown()
        .into_iter()
        .filter_map(|(id, _)| id)
        .collect();
    assert_eq!(
        ids,
        [plain(10), plain(11), plain(12), streaming(1), plain(14)]
    );
}

#[test]
fn an_older_page_is_never_the_reply_that_was_streaming() {
    let mut screen = waiting("Yes");
    let older = [
        (key(1), TranscriptRow::user("before")),
        (key(2), assistant("Yes, before")),
        (key(10), TranscriptRow::user("go")),
    ];
    let splice = screen.set(&older, Some("t")).unwrap();
    assert_eq!((splice.start, splice.removed, splice.inserted), (0, 0, 2));
    assert_eq!(screen.id_of("Yes, before"), plain(2));
    assert_eq!(screen.id_of("Yes"), streaming(1));
}

#[test]
fn an_empty_reply_hands_its_identity_to_no_row() {
    let mut screen = waiting("");
    screen.set(
        &[
            (key(10), TranscriptRow::user("go")),
            (key(11), assistant("Anything")),
        ],
        Some("t"),
    );
    assert_eq!(screen.texts(), ["go", "Anything"]);
    assert_eq!(screen.id_of("Anything"), plain(11));
}

#[test]
fn a_stored_reply_the_page_cut_is_compared_as_far_as_it_goes() {
    for (stored, omitted, same) in [
        ("A long", 6, true),
        ("A long", 7, true),
        // The whole stored text is shorter than what streamed.
        ("A long", 5, false),
        ("A wrong", 60, false),
        ("A long", 0, false),
    ] {
        let mut screen = waiting("A long reply");
        let rows = [
            (key(10), (TranscriptRow::user("go"), None)),
            (key(11), (assistant(stored), Some(omitted))),
        ];
        screen.update(rows.into(), Some("t"));
        // The text that streamed stays when it is longer than the page's.
        let (id, text) = if same {
            (streaming(1), "A long reply")
        } else {
            (plain(11), stored)
        };
        assert_eq!(screen.id_of(text), id, "{stored} and {omitted} more");
        let cut = screen.show(key(11)).unwrap().cut;
        let missing = cut.map_or(0, |cut| cut.missing);
        assert_eq!(missing, stored.len() as u64 + omitted - text.len() as u64);
    }
}

#[test]
fn a_missing_reply_goes_when_its_turn_ends_or_another_reply_starts() {
    let user = (key(10), TranscriptRow::user("go"));
    for turn in [None, Some("next")] {
        let mut screen = waiting("Hm");
        screen.set(std::slice::from_ref(&user), turn);
        assert_eq!(screen.texts(), ["go"]);
        assert!(screen.show(live_key(1)).is_none());
    }
    // Nor is one held that streamed when no turn was known.
    let mut screen = Screen::default();
    let live = (live_key(1), assistant("Hm"));
    screen.set(&[user.clone(), live], None);
    screen.set(std::slice::from_ref(&user), None);
    assert_eq!(screen.texts(), ["go"]);
    let mut screen = waiting("Hm");
    let next = (live_key(2), assistant("So"));
    screen.set(&[user.clone(), next.clone()], Some("t"));
    assert_eq!(screen.texts(), ["go", "So"]);
    // It called no tool, so the other can be this one sent anew. A tool that
    // ran before it says nothing.
    let mut screen = Screen::default();
    let ran = [user.clone(), (key(11), tool("read", "running"))];
    let live = [(live_key(1), assistant("Hm"))];
    screen.set(&[&ran[..], &live].concat(), Some("t"));
    screen.set(&[&ran[..], std::slice::from_ref(&next)].concat(), Some("t"));
    assert_eq!(screen.texts(), ["go", "read running", "So"]);
    // One that called a tool stays, until its turn ends without storing it.
    let mut screen = waiting("Hm");
    screen.set(&[&ran[..], &[next]].concat(), Some("t"));
    assert_eq!(screen.texts(), ["go", "Hm", "read running", "So"]);
    screen.set(&ran, None);
    assert_eq!(screen.texts(), ["go", "read running"]);
}

#[test]
fn a_reply_stored_with_other_text_while_the_next_one_streams_is_not_shown_twice() {
    let mut screen = waiting("the key is abc");
    let mut rows = vec![
        (key(10), TranscriptRow::user("go")),
        (key(13), tool("read", "running")),
        (live_key(2), assistant("So")),
    ];
    screen.set(&rows, Some("t"));
    assert_eq!(
        screen.texts(),
        ["go", "the key is abc", "read running", "So"]
    );
    rows.insert(1, (key(12), assistant("the key is [REDACTED]")));
    screen.set(&rows, Some("t"));
    assert_eq!(
        screen.texts(),
        ["go", "the key is [REDACTED]", "read running", "So"]
    );
}

#[test]
fn a_reply_stored_with_other_text_is_not_shown_twice() {
    let mut screen = waiting("the key is abc");
    let stored = (key(11), assistant("the key is [REDACTED]"));
    screen.set(&[(key(10), TranscriptRow::user("go")), stored], Some("t"));
    assert_eq!(screen.texts(), ["go", "the key is [REDACTED]"]);
}

#[test]
fn a_reply_sent_anew_after_a_tool_row_it_did_not_call_shows_once() {
    let of = |kind, parent: Option<&str>, cell: Option<&str>| {
        let TranscriptRow::Tool(mut row) = tool("other", "running") else {
            unreachable!()
        };
        row.kind = kind;
        row.parent_call_id = parent.map(Into::into);
        row.cell_id = cell.map(Into::into);
        TranscriptRow::Tool(row)
    };
    // It did not fit, so the host drops it and compacts. Or a cell that an
    // earlier reply started goes on calling, which not always names its call.
    for (row, stays) in [
        (of(ActivityKind::Compact, None, None), false),
        (of(ActivityKind::Tool, Some("exec"), Some("cell")), false),
        (of(ActivityKind::Tool, None, Some("cell")), false),
        (of(ActivityKind::Compose, None, None), true),
        (of(ActivityKind::Agent, None, None), true),
        (of(ActivityKind::Process, None, None), true),
    ] {
        let mut screen = waiting("Let me");
        let mut rows = vec![(key(10), TranscriptRow::user("go")), (key(11), row)];
        screen.set(&rows, Some("t"));
        assert_eq!(screen.texts(), ["go", "Let me", "other running"]);
        rows.push((live_key(2), assistant("Let me see")));
        screen.set(&rows, Some("t"));
        let shown = screen.texts().contains(&"Let me".to_owned());
        assert_eq!(shown, stays, "{:?}", rows[1].1);
    }
}

#[test]
fn a_reply_stored_with_other_text_takes_no_later_one_away() {
    fn shown(first: &str) -> [&str; 5] {
        ["go", first, "read running", "Now the rest", "grep running"]
    }

    let mut screen = waiting("the key is abc");
    let user = (key(10), TranscriptRow::user("go"));
    let first = (key(13), tool("read", "running"));
    let second = (key(15), tool("grep", "running"));
    let mut rows = vec![
        user,
        first.clone(),
        (live_key(2), assistant("Now the rest")),
    ];
    screen.set(&rows, Some("t"));
    rows[2] = second;
    screen.set(&rows, Some("t"));
    assert_eq!(screen.texts(), shown("the key is abc"));
    // The first is stored while both wait.
    rows.insert(1, (key(12), assistant("the key is [REDACTED]")));
    screen.set(&rows, Some("t"));
    assert_eq!(screen.texts(), shown("the key is [REDACTED]"));
    rows.insert(3, (key(14), assistant("Now the rest")));
    screen.set(&rows, Some("t"));
    assert_eq!(screen.texts(), shown("the key is [REDACTED]"));
    assert_eq!(screen.id_of("Now the rest"), streaming(2));

    // Both are stored at once, the second with other text.
    let mut screen = waiting("One");
    rows[1] = (live_key(2), assistant("a secret"));
    let mut waits = vec![rows[0].clone(), first, rows[1].clone()];
    screen.set(&waits, Some("t"));
    waits.pop();
    waits.insert(1, (key(12), assistant("One")));
    waits.push((key(14), assistant("a [REDACTED]")));
    screen.set(&waits, Some("t"));
    assert_eq!(
        screen.texts(),
        ["go", "One", "read running", "a [REDACTED]"]
    );
    assert_eq!(screen.id_of("One"), streaming(1));

    // The second starts like the first, which has other text.
    let mut screen = waiting("One");
    waits.truncate(1);
    waits.push((key(13), tool("read", "running")));
    waits.push((live_key(2), assistant("One more")));
    screen.set(&waits, Some("t"));
    waits.pop();
    waits.insert(1, (key(12), assistant("[REDACTED]")));
    waits.push((key(14), assistant("One more")));
    screen.set(&waits, Some("t"));
    assert_eq!(
        screen.texts(),
        ["go", "[REDACTED]", "read running", "One more"]
    );
    assert_eq!(screen.id_of("One more"), streaming(2));

    // The first is stored with text that starts like the second.
    let mut screen = waiting("the key is abc");
    waits.truncate(1);
    waits.push((key(13), tool("read", "running")));
    waits.push((live_key(2), assistant("the key")));
    screen.set(&waits, Some("t"));
    waits[2] = (key(15), tool("grep", "running"));
    waits.insert(1, (key(12), assistant("the key is [REDACTED]")));
    screen.set(&waits, Some("t"));
    assert_eq!(
        screen.texts(),
        [
            "go",
            "the key is [REDACTED]",
            "read running",
            "the key",
            "grep running"
        ]
    );
}

/// Every order of `0..count`.
fn orders(count: usize) -> Vec<Vec<usize>> {
    (0..count).fold(vec![vec![]], |orders, next| {
        let longer = orders.into_iter().flat_map(|order| {
            (0..=order.len()).map(move |at| {
                let mut order = order.clone();
                order.insert(at, next);
                order
            })
        });
        longer.collect()
    })
}

/// What of a reply that calls a tool, and of the next one, can arrive.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Part {
    Text,
    LastText,
    /// Its text is complete, so no later snapshot carries it.
    Settled,
    Tool,
    Stored,
    Next,
}

#[test]
fn a_reply_shows_once_above_its_tool_in_whatever_order_its_parts_arrive() {
    use Part::{LastText, Next, Settled, Stored, Text, Tool};
    const PARTS: [Part; 6] = [Text, LastText, Settled, Tool, Stored, Next];
    // Unchanged or not when it is stored, and before a reply that starts like
    // it or not.
    let texts = [
        ("Let me look.", ("Let me", " see.")),
        ("Let me look.", ("So", " it is.")),
        ("[REDACTED] look.", ("Let me", " see.")),
        ("[REDACTED] look.", ("So", " it is.")),
    ];
    let user = (key(10), TranscriptRow::user("go"));
    let cases = orders(PARTS.len()).into_iter();
    // The parts of one text arrive in their order.
    let cases = cases.filter(|order| order.iter().filter(|part| **part < 3).is_sorted());
    // Several parts can come in one snapshot: `cut` has a bit for each that
    // ends one.
    let cases = cases.flat_map(|order| (0..32_u32).map(move |cut| (order.clone(), cut)));
    for ((order, cut), (stored, (next, more))) in
        cases.flat_map(|case| texts.map(|text| (case.clone(), text)))
    {
        let mut snapshots = vec![vec![]];
        for (at, part) in order.iter().enumerate() {
            snapshots.last_mut().unwrap().push(PARTS[*part]);
            if at + 1 < order.len() && cut & (1 << at) != 0 {
                snapshots.push(vec![]);
            }
        }
        let case = format!("{snapshots:?}, {stored}, {next}");
        let mut screen = Screen::default();
        screen.set(std::slice::from_ref(&user), Some("t"));
        let mut has = Vec::new();
        // The text of the first reply once it was seen, whether its tool was
        // seen before it, and whether the next one replaced it.
        let (mut seen, mut below, mut gone) = (None, false, false);
        for parts in snapshots {
            let tool_before = has.contains(&Tool);
            has.extend(&parts);
            let has = |part| has.contains(&part);
            // The host sends no live text of a reply that is stored.
            let streams = has(Text) && ![Settled, Next, Stored].into_iter().any(has);
            if streams {
                below |= seen.is_none() && tool_before;
                seen = Some(if has(LastText) {
                    "Let me look."
                } else {
                    "Let me"
                });
            }
            // It called no tool yet, so the next one can be it sent anew.
            gone |= has(Next) && (below || !has(Tool));
            let waits = seen.filter(|_| !streams && !gone && !has(Stored));

            let mut rows = vec![user.clone()];
            let mut shown = vec!["go"];
            if has(Stored) {
                rows.push((key(12), assistant(stored)));
                shown.push(stored);
            }
            shown.extend(waits.filter(|_| !below));
            if has(Tool) {
                rows.push((key(13), tool("read", "running")));
                shown.push("read running");
            }
            shown.extend(waits.filter(|_| below));
            if let Some(text) = seen.filter(|_| streams) {
                rows.push((live_key(1), assistant(text)));
                shown.push(text);
            }
            if has(Next) {
                rows.push((live_key(2), assistant(next)));
                shown.push(next);
            }
            if streams && parts == [LastText] {
                screen.grow(live_key(1), " look.");
            } else {
                screen.set(&rows, Some("t"));
            }
            // Nothing tells whose a changed text is when the tool came first.
            if !below || stored == "Let me look." {
                assert_eq!(screen.texts(), shown, "{case}");
            }
        }
        if below && stored != "Let me look." {
            continue;
        }
        // The next one goes on, waits for its tool and is stored.
        screen.grow(live_key(2), more);
        let next = format!("{next}{more}");
        let mut rows = vec![
            user.clone(),
            (key(12), assistant(stored)),
            (key(13), tool("read", "done")),
        ];
        let mut shown = vec!["go", stored, "read done", &next];
        screen.set(&rows, Some("t"));
        assert_eq!(screen.texts(), shown, "{case}");
        rows.push((key(15), tool("grep", "running")));
        shown.push("grep running");
        screen.set(&rows, Some("t"));
        assert_eq!(screen.texts(), shown, "{case}");
        rows.insert(3, (key(14), assistant(&next)));
        screen.set(&rows, Some("t"));
        assert_eq!(screen.texts(), shown, "{case}");
        assert_eq!(screen.id_of(&next), streaming(2), "{case}");
    }
}

#[test]
fn a_reply_already_stored_gives_a_later_one_neither_its_text_nor_its_identity() {
    let user = (key(10), (TranscriptRow::user("go"), None));
    let start = long(24);
    let first = format!("{start} secret, and the end of the first");
    let redacted = format!("[REDACTED]{first}");
    let second = format!("{start} and a longer end that belongs to the second");
    // Stored with its text changed once it stopped, or unchanged while it still
    // streamed.
    for (stored, streams) in [(&redacted, false), (&first, true)] {
        let live = (live_key(1), (assistant(&first), None));
        let mut rows = Rows::from([user.clone(), live.clone()]);
        let mut screen = Screen::default();
        screen.update(rows.clone(), Some("t"));
        rows.insert(key(11), page(&assistant(stored)));
        if !streams {
            rows.remove(&live.0);
        }
        screen.update(rows.clone(), Some("t"));
        rows.remove(&live.0);
        rows.insert(key(12), page(&assistant(&second)));
        screen.update(rows, Some("t"));
        let ids: Vec<_> = screen.shown().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, [plain(10), plain(11), plain(12)].map(Some));
        let shown = screen.show(key(12)).unwrap();
        assert_eq!(shown.row, &assistant(&start), "streams: {streams}");
        assert_eq!(
            shown.cut.unwrap().missing,
            (second.len() - start.len()) as u64
        );
    }
}

#[test]
fn a_reply_stored_while_it_still_streams_is_not_shown_after_it_stops() {
    let mut screen = Screen::default();
    let stored = [
        (key(1), TranscriptRow::user("go")),
        (key(2), assistant("Done.")),
    ];
    screen.set(
        &[stored[0].clone(), (live_key(1), assistant("Done"))],
        Some("t"),
    );
    // It is still there in the snapshot after the one that stored it.
    for _ in 0..2 {
        let live = [(live_key(1), assistant("Done"))];
        screen.set(&[&stored[..], &live].concat(), Some("t"));
    }
    screen.set(&stored, Some("t"));
    assert_eq!(screen.texts(), ["go", "Done."]);
}

#[test]
fn a_reply_first_seen_with_its_stored_row_is_not_shown_after_it_stops() {
    let mut screen = Screen::default();
    let user = (key(1), TranscriptRow::user("go"));
    let stored = [user.clone(), (key(2), assistant("Done."))];
    let live = [(live_key(1), assistant("Done"))];
    screen.set(&[user], Some("t"));
    screen.set(&[&stored[..], &live].concat(), Some("t"));
    screen.set(&stored, Some("t"));
    assert_eq!(screen.texts(), ["go", "Done."]);

    // The first stored row that starts like it is another reply.
    let mut screen = Screen::default();
    let mut rows = vec![stored[0].clone()];
    screen.set(&rows, Some("t"));
    rows.push((key(2), assistant("Done early.")));
    screen.set(&[&rows[..], &live].concat(), Some("t"));
    screen.grow(live_key(1), " late");
    rows.push((key(3), assistant("Done late.")));
    let live = [(live_key(1), assistant("Done late"))];
    screen.set(&[&rows[..], &live].concat(), Some("t"));
    screen.set(&rows, Some("t"));
    assert_eq!(screen.texts(), ["go", "Done early.", "Done late."]);

    // Both come in the snapshot that brings it.
    let mut screen = Screen::default();
    screen.set(&rows[..1], Some("t"));
    let live = [(live_key(1), assistant("Done"))];
    screen.set(&[&rows[..], &live].concat(), Some("t"));
    screen.grow(live_key(1), " late");
    screen.set(&rows, Some("t"));
    assert_eq!(screen.texts(), ["go", "Done early.", "Done late."]);
}

#[test]
fn a_reply_that_starts_like_another_stored_one_is_held_and_keeps_its_identity() {
    let user = (key(1), TranscriptRow::user("go"));
    let earlier = (key(2), assistant("Let me look."));
    let stored = [user.clone(), earlier];
    // What the view had before the snapshot that brings both, and what this
    // one says after it. The first page's replies and the one that streamed
    // before are other replies, even when this one stays the start of theirs.
    for (case, (before, more)) in [
        (None, ""),
        (Some(vec![user.clone()]), " write."),
        (
            Some(vec![user.clone(), (live_key(1), assistant("Let me"))]),
            "",
        ),
        (Some(vec![user, (live_key(2), assistant("Let"))]), " write."),
    ]
    .into_iter()
    .enumerate()
    {
        let mut screen = Screen::default();
        if let Some(before) = before {
            screen.set(&before, Some("t"));
        }
        let live = [(live_key(2), assistant("Let me"))];
        screen.set(&[&stored[..], &live].concat(), Some("t"));
        screen.grow(live_key(2), more);
        let text = format!("Let me{more}");
        screen.set(&stored, Some("t"));
        assert_eq!(screen.texts(), ["go", "Let me look.", &text], "case {case}");
        let later = [(key(3), assistant("Let me write."))];
        screen.set(&[&stored[..], &later].concat(), Some("t"));
        assert_eq!(screen.id_of("Let me write."), streaming(2), "case {case}");
        assert_eq!(screen.texts().len(), 3, "case {case}");
    }
}

#[test]
fn a_live_key_used_again_names_another_reply() {
    let mut screen = Screen::default();
    let stored = [
        (key(1), TranscriptRow::user("go")),
        (key(2), assistant("One")),
    ];
    screen.set(
        &[stored[0].clone(), (live_key(1), assistant("One"))],
        Some("t"),
    );
    screen.set(&stored, Some("t"));
    screen.set(
        &[&stored[..], &[(live_key(1), assistant("Two"))]].concat(),
        Some("t"),
    );
    assert_eq!(screen.id_of("One"), streaming(1));
    assert_ne!(screen.id_of("Two"), streaming(1));
}

/// `rows` at anchors 1, 2, ….
fn numbered(rows: Vec<TranscriptRow>) -> Vec<(RowKey, TranscriptRow)> {
    (1..).map(key).zip(rows).collect()
}

#[test]
fn groups_hold_steps_and_end_at_every_other_row() {
    let process = TranscriptRow::Process(ProcessNotice {
        job_id: "p1".into(),
        outcome: ProcessOutcome::Stopped,
        duration_ms: None,
        subject: None,
    });
    let retry = TranscriptRow::Retry(RetryItem {
        attempt: 2,
        max_attempts: 4,
        cause: "busy".into(),
    });
    let mut screen = Screen::default();
    screen.set(
        &numbered(vec![
            TranscriptRow::Truncated,
            tool("a", "done"),
            process,
            retry,
            TranscriptRow::info(NoticeScope::Clipped, "clipped"),
            // Neither is shown, and neither ends the group.
            TranscriptRow::AutoContinue(AutoContinue::default()),
            TranscriptRow::info(NoticeScope::Diagnostic, "log"),
            tool("b", "done"),
            thinking("hm"),
            tool("c", "done"),
            tool("compact", "done"),
            tool("d", "done"),
            TranscriptRow::error(NoticeScope::Diagnostic, "broken"),
        ]),
        None,
    );
    let steps: Vec<_> = screen
        .groups()
        .into_iter()
        .map(|group| group.steps)
        .collect();
    let wanted = [vec![2, 3, 4, 5, 8], vec![10], vec![12]];
    assert_eq!(
        steps,
        wanted.map(|steps| steps.into_iter().map(key).collect::<Vec<_>>())
    );
    let rows: Vec<_> = screen
        .shown()
        .into_iter()
        .filter_map(|(id, _)| id)
        .collect();
    assert_eq!(rows, [1, 9, 11, 13].map(plain));
}

#[test]
fn a_group_shows_its_latest_step_only_while_it_runs() {
    let latest = |rows: Vec<TranscriptRow>, turn| {
        let mut screen = Screen::default();
        screen.set(&numbered(rows), turn);
        screen.groups()[0].latest
    };
    let done = || vec![tool("a", "done"), tool("b", "done")];
    // Between two tools the turn may go on in the same group.
    assert_eq!(latest(done(), Some("t")), Some(key(2)));
    assert_eq!(latest(done(), None), None);
    let closed = |rows: Vec<TranscriptRow>| [rows, vec![assistant("so")]].concat();
    assert_eq!(latest(closed(done()), Some("t")), None);
    let running = || vec![tool("a", "running"), tool("b", "done")];
    assert_eq!(latest(closed(running()), Some("t")), Some(key(2)));
    // A lost turn can leave a tool marked as running.
    assert_eq!(latest(closed(running()), None), None);
}

#[test]
fn a_group_keeps_its_name_while_it_holds_the_step_that_named_it() {
    let mut screen = Screen::default();
    let step = |anchor| (key(anchor), tool("a", "done"));
    let say = |anchor| (key(anchor), assistant("so"));
    let names = |screen: &Screen| -> Vec<u64> {
        let groups = screen.groups().into_iter();
        groups.map(|group| group.id.0.anchor).collect()
    };
    screen.set(&[step(20), step(21)], Some("t"));
    screen.set(
        &[step(20), step(21), step(22), say(23), step(24)],
        Some("t"),
    );
    assert_eq!(names(&screen), [20, 24]);
    // Two older pages that both cut the group.
    screen.set(
        &[step(15), step(20), step(21), step(22), say(23), step(24)],
        Some("t"),
    );
    screen.set(
        &[
            step(9),
            say(10),
            step(15),
            step(20),
            step(22),
            say(23),
            step(24),
        ],
        Some("t"),
    );
    assert_eq!(names(&screen), [9, 20, 24]);
    // A row stored into the middle splits it.
    screen.set(
        &[
            step(9),
            say(10),
            step(15),
            say(16),
            step(20),
            say(23),
            step(24),
        ],
        Some("t"),
    );
    assert_eq!(names(&screen), [9, 15, 20, 24]);
    // The first group goes, and the next one gets an earlier step.
    let rest = [step(20), say(23), step(24)];
    screen.set(
        &[&[say(10), step(14), step(15), say(16)], &rest[..]].concat(),
        Some("t"),
    );
    assert_eq!(names(&screen), [15, 20, 24]);
    // Two groups become one, and the next one gets an earlier step.
    screen.set(
        &[step(14), step(15), step(20), say(21), step(23), step(24)],
        Some("t"),
    );
    assert_eq!(names(&screen), [15, 24]);
}

#[test]
fn a_splice_names_only_the_entries_that_changed() {
    let splice = |start, removed, inserted| {
        Some(Splice {
            start,
            removed,
            inserted,
        })
    };
    let mut screen = Screen::default();
    assert_eq!(screen.transcript.entries(), None);
    assert_eq!(screen.set(&[], None), splice(0, 0, 0), "it is loaded now");
    let mut rows = numbered(vec![
        TranscriptRow::user("go"),
        tool("a", "running"),
        assistant("so"),
        tool("b", "running"),
    ]);
    assert_eq!(screen.set(&rows, Some("t")), splice(0, 0, 4));
    assert_eq!(screen.set(&rows, Some("t")), None);
    // A step's own state changes; its group and the rows around it do not.
    rows[3].1 = tool("b", "done");
    assert_eq!(screen.set(&rows, Some("t")), splice(3, 1, 1));
    rows.push((live_key(1), assistant("Al")));
    assert_eq!(screen.set(&rows, Some("t")), splice(3, 1, 2));
    assert_eq!(screen.grow(live_key(1), "l"), splice(4, 1, 1));
    // The stored reply replaces the live one in place.
    rows[4] = (key(5), assistant("All done"));
    assert_eq!(screen.set(&rows, Some("t")), splice(4, 1, 1));
}

/// Rows of every kind that has a body, with `body` in it.
fn bodied(body: &str) -> Vec<TranscriptRow> {
    let mut rows = vec![
        TranscriptRow::user(body),
        TranscriptRow::Steer {
            text: body.into(),
            sent_at_ms: None,
        },
        assistant(body),
        thinking(body),
        TranscriptRow::info(NoticeScope::Host, body),
        tool("a", "done"),
        TranscriptRow::Process(ProcessNotice {
            job_id: "p".into(),
            outcome: ProcessOutcome::Stopped,
            duration_ms: None,
            subject: Some(body.into()),
        }),
        TranscriptRow::Retry(RetryItem {
            attempt: 1,
            max_attempts: 2,
            cause: body.into(),
        }),
        TranscriptRow::Milestone(AgentMilestone {
            agent_id: "c1".into(),
            event: MilestoneEvent::Finished,
            template: None,
            text: Some(body.into()),
            duration_ms: None,
            candidate: None,
            files: None,
            paths: Vec::new(),
        }),
    ];
    if let TranscriptRow::Tool(tool) = &mut rows[5] {
        tool.detail = Some(body.into());
    }
    rows
}

/// A screen with `rows` as a page carries them, at anchors 1, 2, ….
fn paged(rows: &[TranscriptRow]) -> Screen {
    let mut screen = Screen::default();
    let rows = (1..).map(key).zip(rows.iter().map(page));
    screen.update(rows.collect(), None);
    screen
}

#[test]
fn a_cut_row_of_any_kind_is_read_in_full() {
    let rows = bodied(&long(30));
    let mut screen = paged(&rows);
    for (key, row) in (1..).map(key).zip(&rows) {
        let entry = screen.transcript.redraw(key).unwrap();
        let cut = |screen: &Screen| {
            let cut = screen.show(key).unwrap().cut;
            cut.map(|cut| (cut.missing, cut.read.clone()))
        };
        assert_eq!(cut(&screen), Some((6 << 10, ReadState::Unread)));
        // Until it is read there is no copy of it.
        let shown = screen.show(key).unwrap().row;
        assert!(std::ptr::eq(shown, &raw const screen.rows[&key].0));
        assert_eq!(screen.ask(key), Some(entry));
        assert_eq!(cut(&screen), Some((6 << 10, ReadState::Reading)));
        assert_eq!(screen.ask(key), None, "one read at a time");

        let failed = Err("cut".to_owned());
        assert_eq!(screen.answer(key, failed.clone()), Some(entry));
        let reason = "cut".to_owned();
        let state = ReadState::Failed { reason };
        assert_eq!(cut(&screen), Some((6 << 10, state)));
        assert_eq!(screen.answer(key, failed), None, "none runs");

        assert_eq!(screen.ask(key), Some(entry));
        assert_eq!(screen.answer(key, Ok(long(30))), Some(entry));
        assert_eq!(screen.show(key), Some(Shown { row, cut: None }));
        assert_eq!(screen.ask(key), None, "it is whole");
        // The next page has less of it, which changes nothing.
        let rows = screen.rows.clone();
        assert_eq!(screen.update(rows, None), None);
        assert_eq!(screen.show(key), Some(Shown { row, cut: None }));
    }
}

#[test]
fn a_row_that_is_not_listed_is_not_read() {
    let log = TranscriptRow::info(NoticeScope::Diagnostic, long(30));
    let mut screen = paged(&[log]);
    assert_eq!(screen.texts(), [""; 0]);
    assert_eq!(screen.ask(key(1)), None);
    let read = screen.show(key(1)).unwrap().cut.unwrap().read;
    assert_eq!(read, &ReadState::Unread);
}

#[test]
fn a_reply_that_still_streams_is_not_read() {
    let live = |omitted| (live_key(1), (assistant("Al"), omitted));
    let mut screen = Screen::default();
    screen.update([live(Some(7))].into(), Some("t"));
    assert_eq!(screen.show(live_key(1)).unwrap().cut, None);
    assert_eq!(screen.ask(live_key(1)), None);
    // Once it is stored it is.
    screen.update([(key(1), (assistant("Al"), Some(7)))].into(), Some("t"));
    assert!(screen.ask(key(1)).is_some());
}

#[test]
fn a_read_shows_only_text_that_can_be_the_body_and_takes_none_back() {
    let whole = long(30);
    for (texts, shown) in [
        (vec![long(30).replacen('1', "x", 1)], 24),
        (vec![long(31)], 24),
        (vec![long(23)], 24),
        (vec![long(28)], 28),
        // A later read with less takes nothing back.
        (vec![long(28), long(26)], 28),
    ] {
        let mut screen = paged(&[assistant(&whole)]);
        for text in texts {
            screen.ask(key(1));
            screen.answer(key(1), Ok(text));
        }
        let cut = Cut {
            missing: (30 - shown as u64) << 10,
            read: &ReadState::Unread,
        };
        let row = &assistant(&whole[..shown << 10]);
        assert_eq!(
            screen.show(key(1)),
            Some(Shown {
                row,
                cut: Some(cut)
            })
        );
    }
}

#[test]
fn a_cut_row_that_changes_keeps_only_text_it_still_starts() {
    let mut row = bodied(&long(30))[5].clone();
    let mut screen = paged(std::slice::from_ref(&row));
    // The tool's state changes and its detail does not, first during the read
    // and then after it.
    screen.ask(key(1));
    for state in ["running", "error"] {
        if let TranscriptRow::Tool(tool) = &mut row {
            tool.state = state.into();
        }
        screen.update([(key(1), page(&row))].into(), None);
        screen.answer(key(1), Ok(long(30)));
    }
    let shown = screen.show(key(1)).unwrap();
    assert_eq!(
        shown,
        Shown {
            row: &row,
            cut: None
        }
    );
    // Now the detail is another text.
    let other = long(30).replace('1', "x");
    if let TranscriptRow::Tool(tool) = &mut row {
        tool.detail = Some(other);
    }
    screen.update([(key(1), page(&row))].into(), None);
    let shown = screen.show(key(1)).unwrap();
    assert_eq!(shown.row, &page(&row).0);
    assert_eq!(shown.cut.unwrap().missing, 6 << 10);
}

/// Two rounds of one turn, where the rows of `first` and `second` name their
/// replies: the live ones, the stored ones and the tool each called.
fn rounds() -> Screen {
    let origins = [
        (live_key(1), 1),
        (key(12), 1),
        (key(13), 1),
        (live_key(2), 2),
        (key(14), 2),
        (key(15), 2),
    ];
    Screen {
        origins: origins.into(),
        ..Screen::default()
    }
}

/// Where rows name their reply, it shows once and in its place from its first
/// text on, whatever its text and whenever its tool shows.
#[test]
fn a_reply_goes_by_the_rows_that_name_it() {
    let user = (key(10), TranscriptRow::user("go"));
    let [read, grep] = [
        (key(13), tool("read", "running")),
        (key(15), tool("grep", "running")),
    ];
    let texts = [
        // The host stored the first one with other text.
        ("raw", "edited", "next"),
        // Both say the same.
        ("same", "same", "same"),
        ("First", "First of all", "First"),
    ];
    for (live, first, second) in texts {
        let stored = [(key(12), assistant(first)), (key(14), assistant(second))];
        // Replies are stored in their order; their tools can come first.
        let place = |order: &[usize], part| order.iter().position(|at| *at == part);
        let possible = |order: &Vec<usize>| place(order, 0) < place(order, 2);
        for order in orders(4).into_iter().filter(possible) {
            let mut screen = rounds();
            screen.set(&[user.clone(), (live_key(1), assistant(live))], Some("t"));
            // The next reply streams before anything of the first is stored.
            let next = [user.clone(), (live_key(2), assistant(second))];
            screen.set(&next, Some("t"));
            assert_eq!(screen.texts(), ["go", live, second]);
            let ids = [streaming(1), streaming(2)];

            let parts = [&stored[0], &read, &stored[1], &grep];
            let mut rows = vec![user.clone()];
            for at in &order {
                rows.push(parts[*at].clone());
                rows.sort_by_key(|(key, _)| *key);
                screen.set(&rows, Some("t"));
                let has = |part| {
                    order
                        .iter()
                        .take_while(|n| *n != at)
                        .chain([at])
                        .any(|n| *n == part)
                };
                let mut wanted = vec!["go", if has(0) { first } else { live }];
                wanted.extend(has(1).then_some("read running"));
                wanted.push(second);
                wanted.extend(has(3).then_some("grep running"));
                assert_eq!(screen.texts(), wanted, "{live}: {order:?} at {at}");
                let shown = screen.shown().into_iter().filter_map(|(id, _)| id);
                assert_eq!(shown.skip(1).collect::<Vec<_>>(), ids, "{order:?} at {at}");
            }
            screen.set(&rows, None);
            assert_eq!(
                screen.texts(),
                ["go", first, "read running", second, "grep running"]
            );
        }
    }
}

/// A reply that was given up goes once the host says that all before the next
/// one is stored. Until then it can be only late.
#[test]
fn a_reply_that_is_only_late_is_not_taken_for_one_given_up() {
    let user = (key(10), TranscriptRow::user("go"));
    let next = (live_key(2), assistant("Again"));
    for late in [true, false] {
        let mut screen = rounds();
        screen.set(&[user.clone(), (live_key(1), assistant("Once"))], Some("t"));
        screen.set(&[user.clone(), next.clone()], Some("t"));
        // Another commit, still from before the next reply started.
        let note = (key(11), TranscriptRow::info(NoticeScope::Host, "note"));
        screen.set(&[user.clone(), note.clone(), next.clone()], Some("t"));
        assert_eq!(screen.texts(), ["go", "Once", "note", "Again"]);
        let mut rows = vec![user.clone(), note];
        if late {
            rows.extend([
                (key(12), assistant("Once")),
                (key(13), tool("read", "done")),
            ]);
        }
        rows.push(next.clone());
        screen.caught_up = true;
        screen.set(&rows, Some("t"));
        let shown = screen.texts();
        if late {
            assert_eq!(shown, ["go", "note", "Once", "read done", "Again"]);
            assert_eq!(screen.id_of("Once"), streaming(1));
        } else {
            assert_eq!(shown, ["go", "note", "Again"]);
        }
        assert_eq!(screen.id_of("Again"), streaming(2));
    }
}

/// A provider request that is sent again streams the same reply anew. Its text
/// from before goes at once, also while the host has more to say of the rows
/// before it, and an earlier reply that can still be stored stays.
#[test]
fn a_reply_asked_for_again_shows_only_its_new_text() {
    let user = (key(10), TranscriptRow::user("go"));
    for again in ["", "Se", "Second", "Other"] {
        let mut screen = rounds();
        screen.origins.insert(live_key(3), 2);
        for (live, text) in [(1, "First"), (2, "Second")] {
            screen.set(
                &[user.clone(), (live_key(live), assistant(text))],
                Some("t"),
            );
        }
        assert_eq!(screen.texts(), ["go", "First", "Second"]);
        let next = (live_key(3), assistant(again));
        screen.set(&[user.clone(), next.clone()], Some("t"));
        assert_eq!(screen.texts(), ["go", "First", again]);
        // The first one is stored after that.
        let first = (key(12), assistant("First"));
        screen.set(&[user.clone(), first, next], Some("t"));
        assert_eq!(screen.texts(), ["go", "First", again]);
        assert_eq!(screen.id_of("First"), streaming(1));
    }
}
