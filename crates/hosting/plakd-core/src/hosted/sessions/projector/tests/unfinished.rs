//! What a turn had said of the reply it ended without.

use plakd_wire_types::v14::RowOrigin;

use super::*;
use crate::hosted::cloud::tree::{LineFacts, UnfinishedReply};

const TURN: u64 = 900;
const REPLY: u64 = 60;

fn left(reply: u64) -> UnfinishedReply {
    UnfinishedReply {
        turn: uuid(TURN),
        reply: uuid(reply),
        text: "Half a".to_owned(),
    }
}

/// The provider's reply `n` came to `state`.
fn attempt(n: u64, state: FeedOperationState) -> FeedFact {
    FeedFact::OperationAdvanced {
        operation_id: n,
        turn_id: Some(id(TURN)),
        kind: FeedOperationKind::ProviderAttempt { attempt_id: id(n) },
        state,
    }
}

fn terminal(outcome: FeedTurnOutcome) -> FeedFact {
    FeedFact::TurnTerminal {
        turn_id: id(TURN),
        command_id: CommandId::new("cmd").unwrap(),
        outcome,
        closed_exchange: true,
        steering_settled_unapplied: false,
        usage: TurnUsage::default(),
    }
}

fn stopped() -> FeedTurnOutcome {
    FeedTurnOutcome::Cancelled {
        cause: FeedCancelCause::Requested,
    }
}

/// A turn that asked for `REPLY`.
fn asked() -> Feed {
    let mut feed = Feed::new();
    feed.begin_turn(id(TURN), "cmd", 1, TurnOrigin::UserPrompt, "go");
    let sent = attempt(REPLY, FeedOperationState::Dispatched);
    feed.advance(vec![sent], Reads::default());
    feed
}

fn said(feed: &mut Feed, text: &str) -> (FeedFact, Option<Vec<ReadItem>>) {
    let items = vec![text_item(ReadActor::Assistant, text)];
    let segment = HistorySegmentKind::Conversation;
    feed.history(Some(id(TURN)), segment, items, Vec::new())
}

fn end(feed: &mut Feed, outcome: FeedTurnOutcome) {
    feed.advance(vec![terminal(outcome)], Reads::default());
}

/// The views of `feed` with `left` on the page of its last record. A page that
/// also has the earlier records, and one that comes again, change nothing.
fn with(feed: &Feed, left: &UnfinishedReply) -> SessionViews {
    let read = |views, records: &[_], left: Option<&UnfinishedReply>| {
        let page = LineFacts {
            reads: feed.reads.clone().into_iter().collect(),
            unfinished: left.cloned(),
            ..LineFacts::default()
        };
        project(views, &feed.intents, records, &page).unwrap().views
    };
    let (before, last) = feed.records.split_at(feed.records.len() - 1);
    let views = read(SessionViews::empty(), before, None);
    let views = read(views, last, Some(left));
    let whole = read(SessionViews::empty(), &feed.records, Some(left));
    assert_eq!(whole, views);
    assert_eq!(read(views.clone(), last, Some(left)), views);
    views
}

fn answers(views: &SessionViews) -> Vec<&str> {
    let texts = views.rows.values().filter_map(|row| match row {
        TranscriptRow::Assistant { text } => Some(text.as_str()),
        _ => None,
    });
    texts.collect()
}

/// The text stands between the turn's rows and its marker, and names its
/// reply. A tree that never gets it gives every other row the same key.
#[test]
fn an_unfinished_reply_moves_no_other_row() {
    let mut feed = asked();
    end(&mut feed, stopped());
    let plain = project_all(&feed).views;
    let mut views = with(&feed, &left(REPLY));
    let rows: Vec<_> = views.rows.iter().map(|(key, row)| (*key, row)).collect();
    let [_, (key, kept), (_, TranscriptRow::Interrupted)] = rows[..] else {
        panic!("{rows:?}")
    };
    assert_eq!(kept, &TranscriptRow::assistant("Half a"));
    let origin = Origin::of(RowOrigin::Reply(uuid(REPLY)));
    assert_eq!(views.origins.get(&key), Some(&origin));
    views.rows.remove(&key);
    assert_eq!(views.rows, plain.rows);
}

/// A reply the turn's history has is whole there, also when the record that
/// has it ends the turn. What an earlier reply said is no copy of this one.
#[test]
fn a_reply_in_the_history_is_not_kept_twice() {
    for together in [false, true] {
        let mut feed = asked();
        let done = attempt(REPLY, FeedOperationState::Completed);
        feed.advance(vec![done], Reads::default());
        let (fact, items) = said(&mut feed, "Half a reply.");
        let reads = Reads {
            items: vec![(0, items)],
            ..Reads::default()
        };
        if together {
            feed.advance(vec![fact, terminal(stopped())], reads);
        } else {
            feed.advance(vec![fact], reads);
            end(&mut feed, stopped());
        }
        assert_eq!(answers(&with(&feed, &left(REPLY))), ["Half a reply."]);
    }

    let mut feed = asked();
    let (fact, items) = said(&mut feed, "Half a");
    let reads = Reads {
        items: vec![(0, items)],
        ..Reads::default()
    };
    feed.advance(vec![fact], reads);
    let next = attempt(REPLY + 1, FeedOperationState::Dispatched);
    feed.advance(vec![next], Reads::default());
    end(&mut feed, stopped());
    assert_eq!(answers(&with(&feed, &left(REPLY + 1))), ["Half a"; 2]);
}

/// Only the last reply of the turn that ends can be unfinished, and only if no
/// row says that the turn succeeded or never ran.
#[test]
fn only_a_marked_turns_last_reply_is_kept() {
    let finish = FinishReason::Stop;
    for (outcome, left, kept) in [
        (FeedTurnOutcome::Completed { finish }, left(REPLY), false),
        (FeedTurnOutcome::Refused, left(REPLY), false),
        (stopped(), left(REPLY + 1), false),
        (
            stopped(),
            UnfinishedReply {
                turn: uuid(TURN + 1),
                ..left(REPLY)
            },
            false,
        ),
        (FeedTurnOutcome::RecoveryRequired, left(REPLY), true),
    ] {
        let mut feed = asked();
        let named = format!("{outcome:?} {left:?}");
        end(&mut feed, outcome);
        assert_eq!(
            answers(&with(&feed, &left)).len(),
            usize::from(kept),
            "{named}"
        );
    }
}
