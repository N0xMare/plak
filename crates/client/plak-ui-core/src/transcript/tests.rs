use std::collections::{BTreeMap, HashSet};

use plakd_wire_types::views::presentation::ActivityKind;
use plakd_wire_types::views::transcript::{
    AutoContinue, Lane, NoticeScope, ProcessNotice, ProcessOutcome, RetryItem, ThinkingRow,
    ToolItem,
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

/// One UI over one view. It redraws only what a splice names, and every
/// update checks that this drew the whole list right.
#[derive(Default)]
struct Screen {
    transcript: Transcript,
    rows: Rows,
    drawn: Vec<(Entry, String)>,
}

impl Screen {
    /// The view holds `rows` now.
    fn update(&mut self, rows: Rows, turn: Option<&str>) -> Option<Splice> {
        let before = std::mem::replace(&mut self.rows, rows);
        let rows = self.rows.iter().map(|(key, held)| Row {
            key: *key,
            row: &held.0,
            truncated: held.1,
            changed: before.get(key) != Some(held),
        });
        let splice = self.transcript.update(rows, turn);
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

    fn draw(&mut self, splice: Option<Splice>) {
        let content = |key: &RowKey| {
            let row = self.rows.get(key).map(|(row, _)| row);
            text(row.or_else(|| self.transcript.held(*key)).unwrap())
        };
        let now: Vec<(Entry, String)> = self
            .transcript
            .entries()
            .unwrap()
            .iter()
            .map(|entry| {
                let text = match entry {
                    Entry::Row { key, .. } => content(key),
                    Entry::Group(group) => group
                        .steps
                        .iter()
                        .map(content)
                        .collect::<Vec<_>>()
                        .join("|"),
                };
                (entry.clone(), text)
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
        assert_eq!(self.drawn, now);
        let mut names = HashSet::new();
        assert!(now.iter().all(|(entry, _)| match entry {
            Entry::Row { id, .. } => names.insert((Some(*id), None)),
            Entry::Group(group) => names.insert((None, Some(group.id))),
        }));
    }

    /// Each row on its own with its identity, and each group as its steps.
    fn shown(&self) -> Vec<(Option<RowId>, String)> {
        self.drawn
            .iter()
            .map(|(entry, text)| match entry {
                Entry::Row { id, .. } => (Some(*id), text.clone()),
                Entry::Group(_) => (None, text.clone()),
            })
            .collect()
    }

    fn texts(&self) -> Vec<String> {
        self.drawn.iter().map(|(_, text)| text.clone()).collect()
    }

    fn id_of(&self, text: &str) -> RowId {
        let found = self.shown().into_iter().find(|(_, shown)| shown == text);
        found.unwrap().0.unwrap()
    }

    fn groups(&self) -> Vec<ToolGroup> {
        let groups = self.drawn.iter().filter_map(|(entry, _)| match entry {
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
    Say(&'static str),
    /// The reply is complete: no later snapshot carries it as live.
    Settle,
    Store(Vec<(RowKey, TranscriptRow)>),
    /// The turn's last rows, then its end.
    End(Vec<(RowKey, TranscriptRow)>),
}

/// The host as `home/socket/refresh.rs` behaves: a commit sends a snapshot
/// with the reply that streams; an attach or a resync sends one without it,
/// and the next text brings it back.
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
        let rows = rows.iter().map(|(key, row)| (*key, (row.clone(), None)));
        self.stored.extend(rows);
    }

    fn attach(&self, screen: &mut Screen) {
        screen.update(self.snapshot(false), self.turn);
    }
}

/// A turn with a tool round, whose prose is stored late and ahead of its tool
/// row, a commit while the second reply streams, and an interrupted turn.
fn script() -> Vec<Step> {
    let prose = RowKey::new(2, Lane::Runtime, 1 << 31);
    vec![
        Step::Begin("t1"),
        Step::Store(vec![(key(1), TranscriptRow::user("look"))]),
        Step::Say("Look"),
        Step::Say("ing around."),
        Step::Settle,
        Step::Store(vec![(key(3), tool("read", "running"))]),
        Step::Store(vec![
            (key(3), tool("read", "done")),
            (prose, assistant("Looking around.")),
        ]),
        Step::Say("Found"),
        Step::Store(vec![(
            key(5),
            TranscriptRow::info(NoticeScope::Host, "note"),
        )]),
        Step::Say(" it."),
        Step::Settle,
        Step::End(vec![(key(6), assistant("Found it."))]),
        Step::Begin("t2"),
        Step::Store(vec![(key(7), TranscriptRow::user("more"))]),
        Step::Say("Let me"),
        Step::End(vec![(key(8), TranscriptRow::Interrupted)]),
    ]
}

/// What an uninterrupted UI shows after each step.
fn uninterrupted(script: &[Step]) -> Vec<Vec<(Option<RowId>, String)>> {
    let (mut host, mut screen) = (Host::default(), Screen::default());
    host.attach(&mut screen);
    let steps = script.iter().map(|step| {
        host.run(step, Some(&mut screen));
        screen.shown()
    });
    steps.collect()
}

#[test]
fn a_reply_keeps_its_identity_and_its_place_from_its_first_text_to_its_stored_row() {
    let trace = uninterrupted(&script());
    let row = |id, text: &str| (Some(id), text.to_owned());
    let look = row(plain(1), "look");
    let around = row(streaming(1), "Looking around.");
    // While its tool runs the host has the reply in neither place.
    assert_eq!(
        trace[5],
        [look.clone(), around.clone(), (None, "read running".into())]
    );
    assert_eq!(
        trace[6],
        [look.clone(), around.clone(), (None, "read done".into())]
    );
    let end = [
        look,
        around,
        (None, "read done".into()),
        row(plain(5), "note"),
        row(streaming(2), "Found it."),
    ];
    assert_eq!(trace[11], end);
    // The interrupted reply was never stored, so it goes with its turn.
    assert_eq!(trace[14].last(), Some(&row(streaming(3), "Let me")));
    let after = [row(plain(7), "more"), row(plain(8), "-")];
    assert_eq!(trace[15], [end.as_slice(), &after].concat());
}

#[test]
fn a_reconnect_after_any_message_shows_what_an_uninterrupted_run_shows() {
    let script = script();
    let expected = uninterrupted(&script);
    for cut in 0..script.len() {
        let (mut host, mut screen) = (Host::default(), Screen::default());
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

#[test]
fn a_reconnect_that_missed_messages_keeps_every_identity_already_shown() {
    let script = script();
    let expected = uninterrupted(&script);
    let last = expected.last().unwrap();
    for cut in 0..script.len() {
        for back in cut + 1..script.len() {
            let (mut host, mut screen) = (Host::default(), Screen::default());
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
fn several_replies_stored_at_once_keep_their_order() {
    let mut screen = Screen::default();
    let user = (key(1), TranscriptRow::user("go"));
    // Both start with the same text, and the second sorts first as live rows.
    let (first, second) = (live_key(1), live_key(2));
    screen.set(&[user.clone(), (first, assistant("I"))], Some("t"));
    screen.set(
        &[
            user.clone(),
            (second, assistant("I")),
            (first, assistant("I")),
        ],
        Some("t"),
    );
    screen.set(
        &[
            user,
            (key(2), assistant("I see")),
            (key(3), assistant("I will")),
        ],
        Some("t"),
    );
    assert_eq!(screen.id_of("I see"), streaming(1));
    assert_eq!(screen.id_of("I will"), streaming(2));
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
        let id = if same { streaming(1) } else { plain(11) };
        assert_eq!(screen.id_of(stored), id, "{stored} and {omitted} more");
    }
}

#[test]
fn a_missing_reply_goes_when_its_turn_ends_or_another_reply_starts() {
    let user = (key(10), TranscriptRow::user("go"));
    for turn in [None, Some("next")] {
        let mut screen = waiting("Hm");
        screen.set(std::slice::from_ref(&user), turn);
        assert_eq!(screen.texts(), ["go"]);
        assert!(screen.transcript.held(live_key(1)).is_none());
    }
    let mut screen = waiting("Hm");
    screen.set(&[user, (live_key(2), assistant("So"))], Some("t"));
    assert_eq!(screen.texts(), ["go", "So"]);
}

#[test]
fn a_reply_stored_with_other_text_is_not_shown_twice() {
    let mut screen = waiting("the key is abc");
    let stored = (key(11), assistant("the key is [REDACTED]"));
    screen.set(&[(key(10), TranscriptRow::user("go")), stored], Some("t"));
    assert_eq!(screen.texts(), ["go", "the key is [REDACTED]"]);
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
    screen.set(
        &[&stored[..], &[(live_key(1), assistant("Done"))]].concat(),
        Some("t"),
    );
    screen.set(&stored, Some("t"));
    assert_eq!(screen.texts(), ["go", "Done."]);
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
