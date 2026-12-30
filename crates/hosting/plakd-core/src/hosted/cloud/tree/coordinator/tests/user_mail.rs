//! The user's messages to sub-agents and what the agent that started each
//! is told (spec 03 §15.1).

use super::*;
use crate::hosted::sessions::TranscriptRow;
use crate::hosted::sessions::projector::{ReadActor, ReadItem, ReadPart};
use crate::orchestration::protocol::{MAX_MAILBOX_RECORDS, NodeStatus};

type Tree = TreeCoordinator<NativeDatabase>;

/// The user's message to `target`, as Home's delivery `seq`.
fn message(tree: &Tree, seq: i64, target: &str, words: &str) -> Settlement {
    let request = TreeRequest::MessageNode {
        target: target.to_owned(),
        text: words.to_owned(),
        sent_at_ms: 1_000 + seq.unsigned_abs(),
    };
    send(tree, "home", seq, request, 200).settlement
}

fn is_accepted(settlement: &Settlement) -> bool {
    *settlement == Settlement::Applied(encode(ControlReply::Accepted).unwrap())
}

/// `node`'s commands no fact or withdrawal has settled, as kind, id and text.
fn unresolved(tree: &Tree, node: &str) -> Vec<(AgentCommandKind, String, String)> {
    let mut commands = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .filter(|command| command.recipient == node && command.unresolved())
                .cloned()
                .collect::<Vec<_>>())
        })
        .unwrap();
    commands.sort_by_key(|command| (command.command_id.len(), command.command_id.clone()));
    commands
        .into_iter()
        .map(|command| (command.kind, command.command_id, command.text))
        .collect()
}

fn transcript(tree: &Tree, node: &str) -> Vec<TranscriptRow> {
    tree.attach(node, None).unwrap().unwrap().transcript
}

/// The notice rows of `node`'s transcript that say what the user wrote.
fn told(tree: &Tree, node: &str) -> Vec<String> {
    transcript(tree, node)
        .iter()
        .map(|row| serde_json::to_value(row).unwrap())
        .filter(|row| row["kind"] == "notice")
        .filter_map(|row| Some(row["text"].as_str()?.to_owned()))
        .filter(|text| text.starts_with("message from the user"))
        .collect()
}

/// `node`'s record `seq`: `text` entered its history as the user's.
pub(super) fn heard(node: &str, seq: u64, turn: TurnId, steer: bool, text: &str) -> TreeRequest {
    let TreeRequest::Facts(mut page) = says_and_ends(node, seq, "unused", turn, "") else {
        unreachable!()
    };
    let mut fact = page.records[0].facts()[0].clone();
    if let FeedFact::HistoryAppended { segment, .. } = &mut fact {
        *segment = if steer {
            HistorySegmentKind::Steering
        } else {
            HistorySegmentKind::RecentIntent
        };
    }
    page.records = vec![feed(node, seq, vec![fact])];
    page.reads.truncate(1);
    page.reads[0].1 = ReadValue::Items(Some(vec![ReadItem {
        actor: ReadActor::User,
        harness_authored: false,
        parts: vec![ReadPart::Text(text.to_owned())],
    }]));
    TreeRequest::Facts(page)
}

/// c1's running turn 1 ends in `outcome`, as its record and delivery `seq`.
fn ends(tree: &Tree, child: &str, seq: u8, command: &str, n: u8, outcome: FeedTurnOutcome) {
    let request = facts("c1", seq.into(), vec![ended(command, turn(n), outcome)]);
    send(tree, child, seq.into(), request, 210);
}

/// As [`ends`], with a steer the runtime took and never applied.
fn ends_unapplied(
    tree: &Tree,
    child: &str,
    seq: u8,
    command: &str,
    n: u8,
    outcome: FeedTurnOutcome,
) {
    let mut end = ended(command, turn(n), outcome);
    if let FeedFact::TurnTerminal {
        steering_settled_unapplied,
        ..
    } = &mut end
    {
        *steering_settled_unapplied = true;
    }
    send(
        tree,
        child,
        seq.into(),
        facts("c1", seq.into(), vec![end]),
        210,
    );
}

const STOPPED: FeedTurnOutcome = FeedTurnOutcome::Cancelled {
    cause: plakous::sessions::feed::FeedCancelCause::Requested,
};

/// c1's one unresolved command: its kind, id and the last line of its text.
fn only(tree: &Tree) -> (AgentCommandKind, String, String) {
    let commands = unresolved(tree, "c1");
    assert_eq!(commands.len(), 1, "{commands:?}");
    let (kind, id, text) = commands[0].clone();
    (kind, id, text.lines().last().unwrap().to_owned())
}

/// A line's runtime took steer `command` for turn `n`.
fn took(command: &str, n: u8) -> FeedFact {
    FeedFact::CommandAccepted {
        command_id: CommandId::new(command).unwrap(),
        kind: FeedCommandKind::Steer,
        turn_id: Some(turn(n)),
        sequence: 2,
        operation_id: None,
    }
}

fn start_of(tree: &Tree) -> String {
    tree.store
        .update_with(|_, rows| {
            Ok(rows
                .commands()
                .values()
                .find(|command| command.kind == AgentCommandKind::Start)
                .unwrap()
                .command_id
                .clone())
        })
        .unwrap()
}

/// Messages steer the turn a sub-agent is running, in the order they came,
/// and its own transcript shows the user's words with their time.
#[test]
fn messages_join_a_running_turn_in_the_order_they_arrive() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    assert!(is_accepted(&message(&tree, 3, "c1", "from the phone")));
    assert!(is_accepted(&message(&tree, 4, "c1", "from the laptop")));
    let steers = unresolved(&tree, "c1");
    let words: Vec<_> = steers
        .iter()
        .map(|(kind, _, text)| (*kind, text.lines().last().unwrap()))
        .collect();
    assert_eq!(
        words,
        [
            (AgentCommandKind::Wake, "from the phone"),
            (AgentCommandKind::Wake, "from the laptop")
        ]
    );
    // The line gets them in that order too.
    let sent: Vec<_> = {
        let mut sent = Vec::new();
        while let Some(delivery) = tree
            .alarm(210)
            .unwrap()
            .into_iter()
            .find(|delivery| delivery.envelope.stream.dst == child)
        {
            // The first message moves the session on, which must not make the
            // second one stale: it is bound to the attempt alone.
            let expect = &delivery.envelope.expect;
            assert!(expect.attempt.is_some() && expect.line_head.is_none());
            sent.push(delivery.envelope.msg_id.clone());
            tree.acknowledge(&fake_line(dir.path(), &delivery, true, false), 210)
                .unwrap();
        }
        sent
    };
    assert_eq!(sent, [steers[0].1.clone(), steers[1].1.clone()]);

    let steer = took(&steers[0].1, 1);
    send(&tree, &child, 2, facts("c1", 2, vec![steer]), 220);
    let request = heard("c1", 3, turn(1), true, &steers[0].2);
    send(&tree, &child, 3, request, 221);
    assert_eq!(
        transcript(&tree, "c1").last(),
        Some(&TranscriptRow::Steer {
            text: "from the phone".to_owned(),
            sent_at_ms: Some(1_003),
        })
    );
}

/// A message to a finished sub-agent opens its next attempt on the same
/// conversation. One that came while it was starting joins that turn, and
/// one its turn ended without taking starts another.
#[test]
fn a_message_starts_a_finished_sub_agent_again_and_none_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    let start = start_of(&tree);
    ends(&tree, &child, 2, &start, 1, FeedTurnOutcome::Refused);
    assert_eq!(status(&tree, "c1"), NodeStatus::Failed);

    assert!(is_accepted(&message(
        &tree,
        3,
        "c1",
        "try the other parser"
    )));
    let started = unresolved(&tree, "c1");
    assert_eq!(started.len(), 1, "{started:?}");
    let (kind, command, text) = &started[0];
    assert_eq!(
        (*kind, command.as_str()),
        (AgentCommandKind::Followup, "followup:c1-a2")
    );
    assert!(text.contains("The user wrote to you directly"), "{text}");
    assert!(text.ends_with("try the other parser"), "{text}");
    // It waits for the turn that is starting.
    message(&tree, 4, "c1", "and add a test");
    assert_eq!(unresolved(&tree, "c1").len(), 1);
    send(
        &tree,
        &child,
        3,
        facts("c1", 3, vec![accepted(command, turn(2))]),
        220,
    );
    let joined = unresolved(&tree, "c1");
    assert_eq!(joined.len(), 1, "{joined:?}");
    assert!(joined[0].2.ends_with("and add a test"));
    send(&tree, &child, 4, heard("c1", 4, turn(2), false, text), 221);
    assert_eq!(
        transcript(&tree, "c1").last(),
        Some(&TranscriptRow::User {
            text: "try the other parser".to_owned(),
            sent_at_ms: Some(1_003),
        })
    );
    // The turn ends before the line took the second one: it starts a third
    // attempt instead of being dropped.
    ends(&tree, &child, 5, command, 2, FeedTurnOutcome::Refused);
    let again = unresolved(&tree, "c1");
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0].1, "followup:c1-a3");
    assert!(again[0].2.ends_with("and add a test"), "{}", again[0].2);
}

/// The runtime can take a steer and end the turn without applying it. What
/// reached the conversation is done; the rest starts the next turn, unless
/// the user stopped the agent.
#[test]
fn a_message_its_turn_took_but_never_applied_is_not_lost() {
    for stopped in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (tree, child, _) = root_turn_with_child(dir.path());
        for (seq, words) in (3..).zip(["again", "again", "last"]) {
            message(&tree, seq, "c1", words);
        }
        let steers = unresolved(&tree, "c1");
        let all = steers.iter().map(|(_, command, _)| took(command, 1));
        send(&tree, &child, 2, facts("c1", 2, all.collect()), 205);
        assert_eq!(unresolved(&tree, "c1"), []);
        // Only the first of the two alike reached the conversation.
        let request = heard("c1", 3, turn(1), true, &steers[0].2);
        send(&tree, &child, 3, request, 206);
        let outcome = if stopped {
            let stop = TreeRequest::InterruptNode {
                caller: ID.to_owned(),
                target: "c1".to_owned(),
            };
            send(&tree, "home", 6, stop, 207);
            STOPPED
        } else {
            FeedTurnOutcome::Refused
        };
        ends_unapplied(&tree, &child, 4, &start_of(&tree), 1, outcome);
        let rows = serde_json::to_string(&transcript(&tree, "c1")).unwrap();
        assert!(!rows.contains("not applied"), "{rows}");
        if stopped {
            assert_eq!(unresolved(&tree, "c1"), []);
            message(&tree, 7, "c1", "go on");
        }
        let started = unresolved(&tree, "c1");
        assert_eq!(started.len(), 1, "{started:?}");
        assert_eq!(started[0].0, AgentCommandKind::Followup);
        assert!(started[0].2.ends_with("again"), "{}", started[0].2);
        let accept = vec![accepted(&started[0].1, turn(2))];
        send(&tree, &child, 5, facts("c1", 5, accept), 220);
        let joined: Vec<_> = unresolved(&tree, "c1")
            .into_iter()
            .map(|(_, _, text)| text.lines().last().unwrap().to_owned())
            .collect();
        assert_eq!(
            joined,
            if stopped {
                vec!["last", "go on"]
            } else {
                vec!["last"]
            }
        );
    }
}

/// Two messages with the same words are two messages: a turn reading the
/// second does not settle the first's old steer in its place, which would
/// deliver the second again.
#[test]
fn a_message_like_an_earlier_one_is_read_once() {
    // The feed says that a turn took a message and read it, on one page or
    // on two.
    for pages in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let (tree, child, _) = root_turn_with_child(dir.path());
        message(&tree, 3, "c1", "continue");
        let first = only(&tree).1;
        send(&tree, &child, 2, facts("c1", 2, vec![took(&first, 1)]), 205);
        let start = start_of(&tree);
        ends_unapplied(&tree, &child, 3, &start, 1, FeedTurnOutcome::Refused);
        let second_turn = only(&tree).1;
        let request = facts("c1", 4, vec![accepted(&second_turn, turn(2))]);
        send(&tree, &child, 4, request, 215);

        message(&tree, 4, "c1", "continue");
        let again = unresolved(&tree, "c1").remove(0);
        let taken = took(&again.1, 2);
        let mut read = heard("c1", 6, turn(2), true, &again.2);
        if pages == 1 {
            let TreeRequest::Facts(page) = &mut read else {
                unreachable!()
            };
            page.records.insert(0, feed("c1", 5, vec![taken]));
        } else {
            send(&tree, &child, 5, facts("c1", 5, vec![taken]), 220);
        }
        let delivery = 4 + pages;
        send(&tree, &child, delivery, read, 225);
        message(&tree, 5, "c1", "one more");
        let more = only(&tree).1;
        let request = facts("c1", 7, vec![took(&more, 2)]);
        send(&tree, &child, delivery + 1, request, 230);
        let mut end = ended(&second_turn, turn(2), FeedTurnOutcome::Refused);
        if let FeedFact::TurnTerminal {
            steering_settled_unapplied,
            ..
        } = &mut end
        {
            *steering_settled_unapplied = true;
        }
        send(&tree, &child, delivery + 2, facts("c1", 8, vec![end]), 235);
        let (kind, _, words) = only(&tree);
        assert_eq!(
            (kind, words.as_str()),
            (AgentCommandKind::Followup, "one more")
        );
    }
}

/// Each message's row has its own send time, in the order they came, though
/// two devices sent theirs in the same millisecond.
#[test]
fn messages_of_one_millisecond_keep_their_own_times() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    for (seq, (text, sent_at_ms)) in (3..).zip([("one", 1_000), ("again", 1_000), ("again", 1_001)])
    {
        let request = TreeRequest::MessageNode {
            target: "c1".to_owned(),
            text: text.to_owned(),
            sent_at_ms,
        };
        send(&tree, "home", seq, request, 200);
    }
    for (seq, (_, command, text)) in (1..).zip(unresolved(&tree, "c1")) {
        let request = facts("c1", 2 * seq, vec![took(&command, 1)]);
        send(&tree, &child, 2 * seq.cast_signed(), request, 205);
        let request = heard("c1", 2 * seq + 1, turn(1), true, &text);
        send(&tree, &child, 2 * seq.cast_signed() + 1, request, 206);
    }
    let times: Vec<_> = transcript(&tree, "c1")
        .into_iter()
        .filter_map(|row| match row {
            TranscriptRow::Steer { sent_at_ms, .. } => sent_at_ms,
            _ => None,
        })
        .collect();
    assert_eq!(times, [1_000, 1_001, 1_002]);
}

/// A message sent after a stop, while the stopped turn still ends, starts the
/// next turn. The one from before the stop goes first.
#[test]
fn a_message_sent_after_a_stop_starts_the_next_turn() {
    for taken in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (tree, child, _) = root_turn_with_child(dir.path());
        message(&tree, 3, "c1", "before");
        let before = only(&tree).1;
        let mut seq = 2;
        let mut take = |command: &str| {
            let request = facts("c1", seq, vec![took(command, 1)]);
            send(&tree, &child, seq.cast_signed(), request, 205);
            seq += 1;
        };
        take(&before);
        let stop = TreeRequest::InterruptNode {
            caller: ID.to_owned(),
            target: "c1".to_owned(),
        };
        send(&tree, "home", 4, stop, 206);
        message(&tree, 5, "c1", "after");
        // The line may still hand the new one to the turn that is stopping.
        if taken {
            take(&only(&tree).1);
        }
        let seq = u8::try_from(seq).unwrap();
        ends_unapplied(&tree, &child, seq, &start_of(&tree), 1, STOPPED);
        let (kind, command, words) = only(&tree);
        assert_eq!(
            (kind, words.as_str()),
            (AgentCommandKind::Followup, "before"),
            "{taken}"
        );
        let seq = seq + 1;
        let request = facts("c1", seq.into(), vec![accepted(&command, turn(2))]);
        send(&tree, &child, seq.into(), request, 220);
        assert_eq!(only(&tree).2, "after");
    }
}

/// The message that started a stopped sub-agent again keeps the right to
/// start it: the older one rode that start, and the turn ended without it.
#[test]
fn a_message_that_started_an_older_one_is_not_left_unread() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    message(&tree, 3, "c1", "held");
    let held = only(&tree).1;
    send(&tree, &child, 2, facts("c1", 2, vec![took(&held, 1)]), 205);
    let stop = TreeRequest::InterruptNode {
        caller: ID.to_owned(),
        target: "c1".to_owned(),
    };
    send(&tree, "home", 4, stop, 206);
    ends_unapplied(&tree, &child, 3, &start_of(&tree), 1, STOPPED);
    assert_eq!(unresolved(&tree, "c1"), []);

    message(&tree, 5, "c1", "new");
    let (_, start, words) = only(&tree);
    assert_eq!(words, "held");
    let request = facts("c1", 4, vec![accepted(&start, turn(2))]);
    send(&tree, &child, 4, request, 215);
    let new = only(&tree).1;
    send(&tree, &child, 5, facts("c1", 5, vec![took(&new, 2)]), 220);
    ends_unapplied(&tree, &child, 6, &start, 2, FeedTurnOutcome::Refused);
    let (kind, _, words) = only(&tree);
    assert_eq!((kind, words.as_str()), (AgentCommandKind::Followup, "new"));
}

/// A line that refuses every start is not asked forever: the held message and
/// the new one start the sub-agent once each, and then only another can.
#[test]
fn a_start_the_line_keeps_refusing_is_not_repeated() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    message(&tree, 3, "c1", "held");
    let stop = TreeRequest::InterruptNode {
        caller: ID.to_owned(),
        target: "c1".to_owned(),
    };
    send(&tree, "home", 4, stop, 205);
    ends(&tree, &child, 2, &start_of(&tree), 1, STOPPED);
    let (mut seq, mut record) = (3, 3);
    let mut refuse = || {
        // An attempt after one that never started waits for the line.
        if unresolved(&tree, "c1").is_empty() {
            recovered(&tree, &child, seq, "c1", Some(2), 220);
            seq += 1;
        }
        let (kind, command_id, words) = only(&tree);
        assert_eq!((kind, words.as_str()), (AgentCommandKind::Followup, "held"));
        let refused = FeedFact::CommandRejected {
            command_id: CommandId::new(command_id).unwrap(),
            kind: FeedCommandKind::Root {
                origin: TurnOrigin::UserPrompt,
            },
            error: plakous::agent::ControlErrorKind::StoragePressure,
        };
        send(&tree, &child, seq, facts("c1", record, vec![refused]), 220);
        (seq, record) = (seq + 1, record + 1);
    };
    message(&tree, 5, "c1", "new");
    refuse();
    refuse();
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
    message(&tree, 6, "c1", "newer");
    refuse();
    assert_eq!(status(&tree, "c1"), NodeStatus::RecoveryRequired);
    assert_eq!(unresolved(&tree, "c1"), []);
}

/// Stopping a sub-agent also stops the message it had not read from
/// starting it again. The next message starts it, with the older one first.
#[test]
fn a_stopped_sub_agent_stays_stopped_until_the_next_message() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    message(&tree, 3, "c1", "first");
    let interrupt = TreeRequest::InterruptNode {
        caller: ID.to_owned(),
        target: "c1".to_owned(),
    };
    let stopped = send(&tree, "home", 4, interrupt, 205).settlement;
    assert!(is_accepted(&stopped), "{stopped:?}");
    let cancelled = FeedTurnOutcome::Cancelled {
        cause: plakous::sessions::feed::FeedCancelCause::Requested,
    };
    ends(&tree, &child, 2, &start_of(&tree), 1, cancelled);
    assert_eq!(status(&tree, "c1"), NodeStatus::Interrupted);
    assert_eq!(unresolved(&tree, "c1"), []);

    message(&tree, 5, "c1", "second");
    let started = unresolved(&tree, "c1");
    assert_eq!(started.len(), 1, "{started:?}");
    assert!(started[0].2.ends_with("first"), "{}", started[0].2);
    send(
        &tree,
        &child,
        3,
        facts("c1", 3, vec![accepted(&started[0].1, turn(2))]),
        220,
    );
    let joined = unresolved(&tree, "c1");
    assert!(joined[0].2.ends_with("second"), "{joined:?}");
}

/// A working root gets the notice at its next step. A turn that ends before
/// taking it starts no other, and the next prompt carries it.
#[test]
fn a_working_parent_is_told_at_its_next_step_and_an_idle_one_with_its_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, _, root) = root_turn_with_child(dir.path());
    message(&tree, 3, "c1", "use the other parser");
    let steers = unresolved(&tree, ID);
    assert_eq!(steers.len(), 1, "{steers:?}");
    assert_eq!(steers[0].0, AgentCommandKind::Wake);
    for part in [
        "your sub-agent c1",
        "for your information only",
        "use the other parser",
    ] {
        assert!(steers[0].2.contains(part), "{}", steers[0].2);
    }
    let effect = effects(&tree, 205)
        .into_iter()
        .find(|effect| effect.command.recipient == ID)
        .unwrap();
    assert_eq!((effect.root, effect.expected_locator), (None, None));

    send(
        &tree,
        &root,
        3,
        facts(ID, 2, vec![ended("first", turn(50), completed())]),
        210,
    );
    assert_eq!(unresolved(&tree, ID), []);
    // A message while the root is idle leaves it idle.
    message(&tree, 4, "c1", "and the tests");
    assert_eq!(unresolved(&tree, ID), []);
    assert_eq!(host_wake_texts(&tree), [] as [String; 0]);

    send(&tree, "home", 5, root_submission("next", "go on"), 220);
    let prompt = unresolved(&tree, ID).remove(0).2;
    assert!(prompt.starts_with("go on\n\n"), "{prompt}");
    let first = prompt.find("use the other parser").unwrap();
    assert!(first < prompt.find("and the tests").unwrap(), "{prompt}");
    // One line for each message, written when it was sent.
    assert_eq!(
        told(&tree, ID),
        [
            "message from the user to c1 · use the other parser",
            "message from the user to c1 · and the tests"
        ]
    );
}

/// A sub-agent's result starts the idle root's next turn, which carries the
/// notice that alone started none.
#[test]
fn a_result_brings_the_notice_to_an_idle_parent() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, root) = root_turn_with_child(dir.path());
    send(
        &tree,
        &root,
        3,
        facts(ID, 2, vec![ended("first", turn(50), completed())]),
        205,
    );
    message(&tree, 3, "c1", "use the other parser");
    assert_eq!(host_wake_texts(&tree), [] as [String; 0]);
    let start = start_of(&tree);
    ends(&tree, &child, 2, &start, 1, FeedTurnOutcome::Refused);
    let woken = unresolved(&tree, ID);
    assert_eq!(woken.len(), 1, "{woken:?}");
    assert!(woken[0].2.contains("use the other parser"), "{woken:?}");
}

/// A parent waiting for its sub-agents is not interrupted: the notice comes
/// with what ends the wait.
#[test]
fn a_waiting_parent_is_told_when_its_wait_ends() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    let wait = TopologyTool::WaitAgents(WaitAgentsRequest {
        agent_ids: Some(vec!["c1".to_owned()]),
        timeout_ms: Some(60_000),
    });
    let parked = tool(&tree, 3, "wait", wait);
    assert_eq!(
        parked,
        Settlement::Applied(encode(TopologyReply::Pending).unwrap())
    );
    message(&tree, 3, "c1", "use the other parser");
    assert_eq!(unresolved(&tree, ID), []);
    // The message itself is not in the inbox, so nothing ends the wait yet.
    let results = |tree: &Tree| -> Vec<Value> {
        tree.store
            .outbox_pending(
                &tree.object,
                &line_object(&line_for_node(ID, ID).unwrap()),
                32,
            )
            .unwrap()
            .1
            .into_iter()
            .filter(|envelope| envelope.body["op"] == "wait_result")
            .map(|envelope| envelope.body["result"].clone())
            .collect()
    };
    assert_eq!(results(&tree), [] as [Value; 0]);
    child_submits_and_ends(&tree, &child, 210);
    let ended = results(&tree);
    assert_eq!(ended.len(), 1, "{ended:?}");
    let mail = ended[0]["mail"].as_array().unwrap();
    assert!(
        mail.iter().any(|mail| mail["from"] == "user"
            && mail["body"]
                .as_str()
                .unwrap()
                .contains("use the other parser")),
        "{mail:?}"
    );
}

/// The notice goes to the sub-agent that started the recipient, not to the
/// root, and that sub-agent's own transcript has the line.
#[test]
fn only_the_agent_that_started_the_sub_agent_is_told() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    let mut roster = RosterInput::test_working_set("fixture-tuple");
    roster.bounds.max_depth = 2;
    create_with(&tree, None, roster);
    drain(&tree, dir, 110);
    let named = |template: &str| {
        let request = SpawnAgentRequest::test_named(template, Tier::ReadOnly, "look", "look");
        TopologyTool::SpawnAgent(request.freeform())
    };
    let (child, _) = running(&tree, dir, 110, named("orchestrate"));
    let below = child_call(1, "below", named("review"));
    let spawned = send(&tree, &child, 2, below, 150).settlement;
    assert_eq!(refusal(&spawned), "", "{spawned:?}");
    let before = tree.attach("c1", None).unwrap().unwrap().sequence;
    assert!(is_accepted(&message(&tree, 2, "c2", "line one\nline two")));
    assert_eq!(told(&tree, ID), [] as [String; 0]);
    assert_eq!(
        told(&tree, "c1"),
        ["message from the user to c2 · line one line two"]
    );
    assert!(tree.attach("c1", Some(before)).unwrap().is_some());
    assert_eq!(unresolved(&tree, ID), []);
    let steers = unresolved(&tree, "c1");
    assert_eq!(steers.len(), 1, "{steers:?}");
    assert!(steers[0].2.contains("your sub-agent c2"), "{steers:?}");
}

/// A parent whose inbox is full never blocks the message. It is not told,
/// and its line says so. The user's own messages do not fill an inbox.
#[test]
fn a_full_inbox_drops_the_notice_and_never_the_message() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    for n in 0..MAX_MAILBOX_RECORDS {
        let note = TopologyTool::MessageAgent(mail_to(ID, "note"));
        let seq = i64::try_from(n).unwrap() + 2;
        send(
            &tree,
            &child,
            seq,
            child_call(1, &format!("note-{n}"), note),
            120,
        );
    }
    assert!(is_accepted(&message(&tree, 2, "c1", "still heard")));
    assert!(unresolved(&tree, "c1")[0].2.ends_with("still heard"));
    let line = "message from the user to c1 · still heard · this agent was not told: \
                its inbox is full";
    assert_eq!(told(&tree, ID), [line]);
    let notices = tree
        .store
        .update_with(|_, rows| {
            Ok(rows
                .messages()
                .values()
                .filter(|mail| mail.is_user_notice())
                .count())
        })
        .unwrap();
    assert_eq!(notices, 0);
}

/// A closed or closing sub-agent, the root and an unknown id take no
/// message, nor does a session being deleted, and nobody is told of one.
#[test]
fn a_refused_message_saves_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let tree = reopen(dir, 10);
    create(&tree, None);
    drain(&tree, dir, 110);
    let child = running_child(&tree, dir, 110);
    let close = TreeRequest::CloseNode {
        caller: ID.to_owned(),
        target: "c1".to_owned(),
    };
    send(&tree, "home", 2, close, 150);
    drain(&tree, dir, 160);
    // Its turn has yet to end, so it still shows as interrupted.
    assert_eq!(status(&tree, "c1"), NodeStatus::Interrupted);
    let settled = message(&tree, 3, "c1", "hello");
    assert_eq!(refusal(&settled), "recipient_closed", "{settled:?}");
    ends(&tree, &child, 2, &start_of(&tree), 1, STOPPED);
    assert_eq!(status(&tree, "c1"), NodeStatus::Closed);
    let refused = [
        ("c1", "recipient_closed"),
        (ID, "grant_denied"),
        ("c9", "grant_denied"),
    ];
    for (seq, (target, code)) in (4..).zip(refused) {
        let settled = message(&tree, seq, target, "hello");
        assert_eq!(refusal(&settled), code, "{target}: {settled:?}");
    }
    let deleted = tempfile::tempdir().unwrap();
    let (session, _, _) = root_turn_with_child(deleted.path());
    let begun = session.store.update_with(|_, rows| {
        rows.begin_teardown(500);
        Ok(())
    });
    begun.unwrap();
    let settled = message(&session, 3, "c1", "hello");
    assert_eq!(refusal(&settled), "recipient_closed", "{settled:?}");
    assert_eq!(told(&session, ID), [] as [String; 0]);
    let saved = tree
        .store
        .update_with(|_, rows| Ok(rows.messages().len()))
        .unwrap();
    assert_eq!((saved, told(&tree, ID)), (0, Vec::new()));
}

/// An open child's view names its line, whose text Home streams, and tells
/// whether a reply is still live: only while the child runs its turn.
#[test]
fn an_open_childs_reply_is_live_while_its_turn_runs() {
    use crate::hosted::cloud::home::wire::AgentRead;

    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    let read = |turn: TurnId, shown: bool| {
        let reply = json!({"start": 7, "turn": turn.to_string(), "after": 1});
        let read = json!({"attachment": 1, "generation": "1", "seq": 4, "mark": null,
            "live": reply, "shown": shown.then_some(&reply)});
        let read: AgentRead = serde_json::from_value(read).unwrap();
        let view = tree.wire_agent("c1", &read).unwrap().unwrap();
        serde_json::to_value(view).unwrap()
    };
    let view = read(turn(1), false);
    assert_eq!(
        (&view["line"], &view["live"]),
        (&json!(child), &json!(true))
    );
    assert_eq!(read(turn(9), false)["live"], false);

    let cancelled = FeedTurnOutcome::Cancelled {
        cause: plakous::sessions::feed::FeedCancelCause::Requested,
    };
    ends(&tree, &child, 2, &start_of(&tree), 1, cancelled);
    let view = read(turn(1), true);
    assert_eq!(
        (&view["live"], &view["dropped"]),
        (&json!(false), &json!(true))
    );
}

/// An idle agent that a result starts again shows that result in its chat. A
/// copy of the same mail in a message to another agent stays what it is, words.
#[test]
fn a_wake_shows_the_mail_it_carries_and_a_message_cannot_fake_it() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, root) = root_turn_with_child(dir.path());
    let end = ended("first", turn(50), completed());
    send(&tree, &root, 3, facts(ID, 2, vec![end]), 205);
    ends(
        &tree,
        &child,
        2,
        &start_of(&tree),
        1,
        FeedTurnOutcome::Refused,
    );
    let woken = unresolved(&tree, ID);
    assert_eq!(woken.len(), 1, "{woken:?}");
    let (_, wake, text) = &woken[0];
    drain(&tree, dir.path(), 215);

    let mut fact = accepted(wake, turn(51));
    if let FeedFact::CommandAccepted { kind, .. } = &mut fact {
        *kind = FeedCommandKind::Root {
            origin: TurnOrigin::HostWake,
        };
    }
    send(&tree, &root, 4, facts(ID, 3, vec![fact]), 220);
    let mut page = heard(ID, 4, turn(51), false, text);
    if let TreeRequest::Facts(page) = &mut page
        && let ReadValue::Items(Some(items)) = &mut page.reads[0].1
    {
        items[0].harness_authored = true;
    }
    send(&tree, &root, 5, page, 221);
    let results = |tree: &Tree, node: &str| -> Vec<_> {
        let shown = transcript(tree, node).into_iter();
        shown
            .filter_map(|row| match row {
                TranscriptRow::Notice(notice) if notice.text.starts_with("result") => {
                    Some(notice.text)
                }
                _ => None,
            })
            .collect()
    };
    let told = results(&tree, ID);
    assert!(
        matches!(&told[..], [line] if line.starts_with("result · #c1 · a1 · failed")),
        "{told:?}"
    );
    let rows = serde_json::to_string(&transcript(&tree, ID)).unwrap();
    assert!(!rows.contains("while you were idle"), "{rows}");

    let copied = text.strip_prefix(topology::WAKE_PROMPT).unwrap();
    let again = TopologyTool::MessageAgent(mail_to("c1", &format!("go on{copied}")));
    tool(&tree, 6, "again", again);
    let (kind, command, text) = unresolved(&tree, "c1").remove(0);
    assert_eq!(kind, AgentCommandKind::Followup);
    assert!(text.ends_with(copied), "{text}");
    drain(&tree, dir.path(), 230);
    let accept = vec![accepted(&command, turn(2))];
    send(&tree, &child, 3, facts("c1", 3, accept), 231);
    send(&tree, &child, 4, heard("c1", 4, turn(2), false, &text), 232);
    assert_eq!(results(&tree, "c1"), Vec::<String>::new());
    assert_eq!(
        transcript(&tree, "c1").last(),
        Some(&TranscriptRow::User {
            text,
            sent_at_ms: None
        })
    );

    // Nor does the user, once the order of the steers is lost: the first one's
    // text is not there to read.
    for (seq, id, words) in [(3, "lost", "lost"), (4, "copy", &*woken[0].2)] {
        let mut request = root_submission(id, words);
        if let TreeRequest::Submit { submission } = &mut request {
            submission.kind = SubmissionKind::SendNowSteer;
            submission.target_turn_id = Some(turn(51).to_string());
        }
        send(&tree, "home", seq, request, 233);
        drain(&tree, dir.path(), 234);
        let n = 2 * seq + 1;
        let accept = facts(ID, n.unsigned_abs() - 2, vec![took(id, 51)]);
        send(&tree, &root, n, accept, 235);
        let mut page = heard(ID, n.unsigned_abs() - 1, turn(51), true, words);
        if let TreeRequest::Facts(page) = &mut page
            && id == "lost"
        {
            page.reads[0].1 = ReadValue::Items(None);
        }
        send(&tree, &root, n + 1, page, 236);
    }
    let copy = TranscriptRow::Steer {
        text: woken[0].2.clone(),
        sent_at_ms: None,
    };
    assert_eq!(transcript(&tree, ID).last(), Some(&copy));

    drop(tree);
    let tree = reopen(dir.path(), 240);
    assert_eq!(results(&tree, ID), told);
    assert_eq!(results(&tree, "c1"), Vec::<String>::new());
}

/// What an agent writes to its sub-agent stands in the sub-agent's chat as a
/// notice, whether a running turn took it or it rode along with a followup,
/// whose own words stay part of the assignment.
#[test]
fn a_sub_agents_chat_shows_the_mail_that_reached_it() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    let write = |seq, words: &str| {
        let mail = TopologyTool::MessageAgent(mail_to("c1", words));
        tool(&tree, seq, &format!("mail-{seq}"), mail);
    };
    let shown = |words: &str| {
        let from = crate::hosted::projection_text::short_agent(ID);
        TranscriptRow::info(NoticeScope::Tree, format!("coordinate · {from} · {words}"))
    };
    write(3, "use the fixture");
    write(4, "and the docs");
    let steers = unresolved(&tree, "c1");
    assert_eq!(steers.len(), 2, "{steers:?}");
    let refused = FeedFact::CommandRejected {
        command_id: CommandId::new(&steers[1].1).unwrap(),
        kind: FeedCommandKind::Steer,
        error: plakous::agent::ControlErrorKind::StoragePressure,
    };
    let page = facts("c1", 2, vec![took(&steers[0].1, 1), refused]);
    send(&tree, &child, 2, page, 205);
    let page = heard("c1", 3, turn(1), true, &steers[0].2);
    send(&tree, &child, 3, page, 206);
    assert_eq!(
        transcript(&tree, "c1").last(),
        Some(&shown("use the fixture"))
    );

    // The turn did not take the other one, so the next one brings it.
    let refused = FeedTurnOutcome::Refused;
    ends(&tree, &child, 4, &start_of(&tree), 1, refused);
    write(5, "go on");
    let (kind, command, text) = unresolved(&tree, "c1").remove(0);
    assert_eq!(kind, AgentCommandKind::Followup);
    let accept = vec![accepted(&command, turn(2))];
    send(&tree, &child, 5, facts("c1", 5, accept), 220);
    send(&tree, &child, 6, heard("c1", 6, turn(2), false, &text), 221);
    let rows = transcript(&tree, "c1");
    let [.., TranscriptRow::User { text, .. }, mail] = &rows[..] else {
        panic!("{rows:?}")
    };
    assert!(text.ends_with("go on"), "{text}");
    assert_eq!(*mail, shown("and the docs"));
}

/// The user's words to a working sub-agent stay their words, also when they
/// paste the mail of another one. An agent's message stays a notice when the
/// order of the steers is lost.
#[test]
fn a_steer_is_mail_only_when_an_agent_wrote_it() {
    let dir = tempfile::tempdir().unwrap();
    let (tree, child, _) = root_turn_with_child(dir.path());
    let frame = crate::hosted::projection_text::CHILD_MAIL_FRAME;
    let block = r#"<child_message message_id="m1" from="c9" purpose="result">"#;
    let words = format!("look\n\n{frame}\n\n{block}\n{{}}\n</child_message>");
    assert!(is_accepted(&message(&tree, 3, "c1", &words)));
    let carried = tree.store.load(ID).unwrap().unwrap();
    let mut carried = carried.rows().commands().values();
    assert!(carried.any(|command| command.message_ids == ["m1"]));
    let (_, command, text) = unresolved(&tree, "c1").remove(0);
    let accept = facts("c1", 2, vec![took(&command, 1)]);
    send(&tree, &child, 2, accept, 205);
    send(&tree, &child, 3, heard("c1", 3, turn(1), true, &text), 206);
    let user = TranscriptRow::Steer {
        text: words,
        sent_at_ms: Some(1_003),
    };
    assert_eq!(transcript(&tree, "c1").last(), Some(&user));

    for (seq, words) in [(3, "one"), (4, "two")] {
        let mail = TopologyTool::MessageAgent(mail_to("c1", words));
        tool(&tree, seq, words, mail);
    }
    let steers = unresolved(&tree, "c1");
    assert_eq!(steers.len(), 2, "{steers:?}");
    let all = steers.iter().map(|(_, id, _)| took(id, 1)).collect();
    send(&tree, &child, 4, facts("c1", 4, all), 207);
    let mut page = heard("c1", 5, turn(1), true, &steers[0].2);
    if let TreeRequest::Facts(page) = &mut page {
        page.reads[0].1 = ReadValue::Items(None);
    }
    send(&tree, &child, 5, page, 208);
    let page = heard("c1", 6, turn(1), true, &steers[1].2);
    send(&tree, &child, 6, page, 209);
    let from = crate::hosted::projection_text::short_agent(ID);
    let two = TranscriptRow::info(NoticeScope::Tree, format!("coordinate · {from} · two"));
    assert_eq!(transcript(&tree, "c1").last(), Some(&two));
}

/// The parent is told of the user's message to a sub-agent, without a line of
/// its own. When the user repeats that notice as a steer, alone or with the
/// notice of a move behind it, all of it shows.
#[test]
fn a_steer_that_repeats_a_notice_is_shown_whole() {
    let moved = crate::orchestration::tree::account_notice("claude", "claude/next");
    for behind in ["", &moved] {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _, root) = root_turn_with_child(dir.path());
        assert!(is_accepted(&message(&tree, 3, "c1", "look")));
        let (_, notice, text) = unresolved(&tree, ID).remove(0);
        let copy = format!("{text}{behind}");
        let mut request = root_submission("copy", &copy);
        if let TreeRequest::Submit { submission } = &mut request {
            submission.kind = SubmissionKind::SendNowSteer;
            submission.target_turn_id = Some(turn(50).to_string());
        }
        send(&tree, "home", 4, request, 210);
        let both = vec![took(&notice, 50), took("copy", 50)];
        send(&tree, &root, 3, facts(ID, 2, both), 211);
        let mut page = heard(ID, 3, turn(50), true, &text);
        if let TreeRequest::Facts(page) = &mut page {
            page.reads[0].1 = ReadValue::Items(None);
        }
        send(&tree, &root, 4, page, 212);
        send(&tree, &root, 5, heard(ID, 4, turn(50), true, &copy), 213);
        let copy = TranscriptRow::Steer {
            text: copy,
            sent_at_ms: None,
        };
        assert_eq!(transcript(&tree, ID).last(), Some(&copy));
    }
}
