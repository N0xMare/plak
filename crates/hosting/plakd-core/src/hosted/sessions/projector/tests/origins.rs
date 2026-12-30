//! What each transcript row says it came from.

use plakd_wire_types::v14::RowOrigin;

use super::*;

const TURN: u64 = 900;

/// Of the row of message `n`, which started or joined the turn.
fn message(n: u64) -> Option<Origin> {
    let turn = Some(uuid(TURN));
    refused(n).map(|refused| Origin { turn, ..refused })
}

fn refused(n: u64) -> Option<Origin> {
    RowOrigin::message(&uuid(n)).map(Origin::of)
}

fn reply(n: u64) -> Origin {
    Origin::of(RowOrigin::Reply(uuid(n)))
}

/// A turn that message `n` starts, as the runtime commits its prompt.
fn begin(feed: &mut Feed, command: &str, origin: TurnOrigin, text: &str) {
    let (prompt, items) = feed.history(
        Some(id(TURN)),
        HistorySegmentKind::RecentIntent,
        vec![text_item(ReadActor::User, text)],
        Vec::new(),
    );
    feed.advance(
        vec![root_accepted(command, id(TURN), 1, origin), prompt],
        Reads {
            items: vec![(1, items)],
            ..Reads::default()
        },
    );
}

fn accept_steer(feed: &mut Feed, n: u64) {
    feed.advance(
        vec![FeedFact::CommandAccepted {
            command_id: CommandId::new(uuid(n)).unwrap(),
            kind: FeedCommandKind::Steer,
            turn_id: Some(id(TURN)),
            sequence: n,
            operation_id: None,
        }],
        Reads::default(),
    );
}

fn steering(feed: &mut Feed, items: Vec<ReadItem>) {
    let turn = Some(id(TURN));
    feed.append(turn, HistorySegmentKind::Steering, items, Vec::new());
}

fn attempt(feed: &mut Feed, n: u64, state: FeedOperationState) {
    let kind = FeedOperationKind::ProviderAttempt { attempt_id: id(n) };
    let fact = FeedFact::OperationAdvanced {
        operation_id: n,
        turn_id: Some(id(TURN)),
        kind,
        state,
    };
    feed.advance(vec![fact], Reads::default());
}

/// Each row with its words and its origin. A reader that takes one record at a
/// time stores the same.
fn origins(feed: &Feed) -> Vec<(String, Option<Origin>)> {
    let views = project_all(feed).views;
    let (paged, _) = project_paged(feed, &[1], 0);
    assert_eq!(paged, views);
    let words = |row: &TranscriptRow| match row {
        TranscriptRow::User { text, .. }
        | TranscriptRow::Steer { text, .. }
        | TranscriptRow::Assistant { text } => text.clone(),
        TranscriptRow::Thinking(_) => "thinking".to_owned(),
        TranscriptRow::Tool(tool) => tool.call_id.clone(),
        _ => "notice".to_owned(),
    };
    let origin = |key| views.origins.get(key).cloned();
    let rows = views.rows.iter();
    rows.map(|(key, row)| (words(row), origin(key))).collect()
}

/// Steers with the same words each name their own message, in the order they
/// were accepted, and the turn they joined. A note the host adds between them
/// takes none. A refused message is named by the notice that says so, which has
/// no turn.
#[test]
fn a_row_names_the_message_it_shows_or_refuses() {
    let mut feed = Feed::new();
    begin(&mut feed, &uuid(50), TurnOrigin::UserPrompt, "go");
    accept_steer(&mut feed, 51);
    accept_steer(&mut feed, 52);
    accept_steer(&mut feed, 53);
    let same = || text_item(ReadActor::User, "go on");
    let note = ReadItem {
        harness_authored: true,
        ..text_item(ReadActor::User, "a note")
    };
    steering(&mut feed, vec![same(), note, same()]);
    feed.advance(
        vec![FeedFact::CommandRejected {
            command_id: CommandId::new(uuid(54)).unwrap(),
            kind: FeedCommandKind::Steer,
            error: plakous::agent::ControlErrorKind::StoragePressure,
        }],
        Reads::default(),
    );
    steering(&mut feed, vec![same()]);
    let named: Vec<_> = origins(&feed)
        .into_iter()
        .filter(|(words, _)| words != "a note")
        .collect();
    let row = |words: &str, n| (words.to_owned(), message(n));
    assert_eq!(
        named,
        [
            row("go", 50),
            row("go on", 51),
            row("go on", 52),
            ("notice".to_owned(), refused(54)),
            row("go on", 53),
        ]
    );
}

/// What the host says of ended processes can come before the prompt, in the
/// record that starts the turn or in one of its own. The row of the prompt
/// still names its message, and its words are what a limit sends again.
#[test]
fn a_prompt_after_a_notice_names_its_message() {
    for apart in [false, true] {
        let mut feed = Feed::new();
        let notice = ReadItem {
            harness_authored: true,
            ..text_item(ReadActor::User, "[harness]\n<process_notice id=\"p1\">")
        };
        let turn = Some(id(TURN));
        let (noted, note) =
            feed.history(turn, HistorySegmentKind::Steering, vec![notice], Vec::new());
        let words = vec![text_item(ReadActor::User, "go")];
        let (prompted, prompt) =
            feed.history(turn, HistorySegmentKind::RecentIntent, words, Vec::new());
        let start = root_accepted(&uuid(50), id(TURN), 1, TurnOrigin::UserPrompt);
        let reads = |items| Reads {
            items,
            ..Reads::default()
        };
        if apart {
            feed.advance(vec![start, noted], reads(vec![(1, note)]));
            feed.advance(vec![prompted], reads(vec![(0, prompt)]));
        } else {
            let items = vec![(1, note), (2, prompt)];
            feed.advance(vec![start, noted, prompted], reads(items));
        }
        let named = ("go".to_owned(), message(50));
        assert_eq!(origins(&feed).last(), Some(&named), "apart={apart}");
        let last = |feed: &Feed| project_all(feed).views.state.last_root_turn.unwrap();
        let read = last(&feed);
        assert_eq!(read.prompt.as_deref(), Some("go"));
        assert!(read.history_seen && !read.committed_after_prompt);
        let reply = vec![text_item(ReadActor::Assistant, "Looking.")];
        feed.append(turn, HistorySegmentKind::Conversation, reply, Vec::new());
        assert!(last(&feed).committed_after_prompt);
    }
}

/// A host wake is no message of the user's.
#[test]
fn a_wake_names_no_message() {
    let mut feed = Feed::new();
    begin(&mut feed, "wake:1", TurnOrigin::HostWake, "wake up");
    assert!(origins(&feed).iter().all(|(_, origin)| origin.is_none()));
}

/// Once a steer could not be read, which one the next row shows is not known.
#[test]
fn a_steer_after_one_that_could_not_be_read_names_nothing() {
    let mut feed = Feed::new();
    begin(&mut feed, &uuid(50), TurnOrigin::UserPrompt, "go");
    accept_steer(&mut feed, 51);
    accept_steer(&mut feed, 52);
    let (gone, _) = feed.history(
        Some(id(TURN)),
        HistorySegmentKind::Steering,
        vec![text_item(ReadActor::User, "gone")],
        Vec::new(),
    );
    let reads = Reads {
        items: vec![(0, None)],
        ..Reads::default()
    };
    feed.advance(vec![gone], reads);
    steering(&mut feed, vec![text_item(ReadActor::User, "go on")]);
    accept_steer(&mut feed, 55);
    steering(&mut feed, vec![text_item(ReadActor::User, "and then")]);
    let named = origins(&feed);
    let of = |words: &str| named.iter().find(|(text, _)| text == words).unwrap();
    assert_eq!(of("go").1, message(50));
    assert_eq!(of("go on").1, None);
    assert_eq!(of("and then").1, None);
}

/// The stored text of a reply and the tools it called name it, also when two
/// replies say the same. A call that a program made is not the reply's own,
/// and what the model thought never streamed as text.
#[test]
fn the_rows_of_a_reply_name_it() {
    let mut feed = Feed::new();
    begin(&mut feed, &uuid(50), TurnOrigin::UserPrompt, "go");
    let (direct, nested) = (id::<CallId>(70), id::<CallId>(71));
    attempt(&mut feed, 60, FeedOperationState::Dispatched);
    attempt(&mut feed, 60, FeedOperationState::Completed);
    let program = FeedCallerLineage::LocalProgrammatic {
        evaluation_operation_id: 80,
        parent_call_id: None,
        cell_id: "cell-1".to_owned(),
        request_sequence: 1,
        depth: 1,
    };
    for (operation, call, lineage) in [
        (80, direct, FeedCallerLineage::Direct),
        (81, nested, program),
    ] {
        let sent = FeedOperationState::Dispatched;
        let read = bash_read(Some(LS_ARGUMENTS), None);
        feed.advance(
            vec![effect(operation, id(TURN), call, lineage, sent)],
            Reads {
                calls: vec![(CallTarget::Operation(operation), read)],
                ..Reads::default()
            },
        );
    }
    feed.append(
        Some(id(TURN)),
        HistorySegmentKind::ToolExchange,
        vec![assistant_item(vec![
            ReadPart::Reasoning("hm".to_owned()),
            ReadPart::Text("Looking.".to_owned()),
            bash_call_part(direct),
        ])],
        vec![(direct, bash_read(Some(LS_ARGUMENTS), Some((true, "a.rs"))))],
    );
    attempt(&mut feed, 61, FeedOperationState::Dispatched);
    feed.append(
        Some(id(TURN)),
        HistorySegmentKind::Conversation,
        vec![text_item(ReadActor::Assistant, "Looking.")],
        Vec::new(),
    );
    let row = |words: &str, origin| (words.to_owned(), origin);
    assert_eq!(
        origins(&feed),
        [
            row("go", message(50)),
            row("thinking", None),
            row("Looking.", Some(reply(60))),
            row(&direct.to_string(), Some(reply(60))),
            row(&nested.to_string(), None),
            row("Looking.", Some(reply(61))),
        ]
    );
}

/// A row that leaves the transcript takes what it came from along.
#[test]
fn a_dropped_row_leaves_no_origin() {
    let mut feed = Feed::new();
    begin(&mut feed, &uuid(50), TurnOrigin::UserPrompt, "go");
    let mut views = project_all(&feed).views;
    fill_to_bound(&mut views, feed.seq);
    accept_steer(&mut feed, 51);
    steering(&mut feed, vec![text_item(ReadActor::User, "go on")]);
    let views = project(views, &feed.intents, &feed.records, &feed.reads)
        .unwrap()
        .views;
    assert!(views.state.truncated);
    assert_eq!(
        views.origins.values().cloned().collect::<Vec<_>>(),
        [message(51).unwrap()]
    );
}
