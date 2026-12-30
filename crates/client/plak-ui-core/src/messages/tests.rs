//! One client over a scripted host: what becomes of the messages it sends.

use plakd_wire_types::SessionObservation;
use plakd_wire_types::v14::{self, HostFrameV14, ObservationV14, PageItem};
use plakd_wire_types::views::transcript::NoticeScope;
use serde_json::json;

use super::*;
use crate::controls::tests::on;
use crate::open::tests::{
    App, LIVE, accepted, attached, draft, event, item, key, lifecycle, lost, messages_of, page,
    reply, stream, user,
};
use crate::tests::{directory, row};
use crate::{Action, Change, Client, LinkEvent};

const REASON: &str = "the connection ended before the host answered";
const BOUND: &str = "the host has it, but does not say what became of it";
const BUSY: &str = "another turn is running or queued; send it as a follow-up";

fn send(text: &str, steer: bool) -> Action {
    let (text, images) = (text.into(), Vec::new());
    Action::Send {
        text,
        images,
        steer,
    }
}

/// The host names the message of the prompt row at `anchor`.
fn named(attachment: u64, anchor: u64, client_id: ClientDraftId) -> Action {
    let row = key(anchor);
    let named = ObservationV14::TranscriptAdmission { row, client_id };
    event(attachment, v14::Observation::Draft(named))
}

fn queued(attachment: u64, ids: &[ClientDraftId]) -> Action {
    let items = ids.iter().map(|id| {
        json!({"id": id.to_string(), "revision": 1, "rejected": false, "text": "x", "images": []})
    });
    let items = items.map(|item| serde_json::from_value(item).unwrap());
    let queue = ObservationV14::QueueSnapshot {
        items: items.collect(),
        drain: plakd_wire_types::observation::QueueDrainState::LiveAutoDrain,
    };
    event(attachment, v14::Observation::Draft(queue))
}

/// The host takes back the prompt that had not started.
fn withdrawn() -> Action {
    let reset = SessionObservation::PromptCorrelationReset;
    event(1, v14::Observation::unchanged(reset).unwrap())
}

fn dropped(anchor: u64, why: &str) -> PageItem {
    let text = format!("prompt was not admitted: {why}");
    item(anchor, TranscriptRow::warning(NoticeScope::Queue, text))
}

/// `row` came from the message `id`.
fn of(id: ClientDraftId, row: PageItem) -> PageItem {
    let origin = Some(RowOrigin::Message(id));
    PageItem { origin, ..row }
}

impl App {
    /// [`App::idle`] without rows, on a host that says where rows came from.
    fn naming() -> Self {
        let mut app = on(Self::default(), &[v14::ROW_ORIGINS]);
        app.turn(1, "before", false);
        app
    }

    /// `a` is live with `items` and its root is idle.
    fn idle(items: &[PageItem]) -> Self {
        let mut app = Self::live(0, items);
        app.turn(1, "before", false);
        app
    }

    /// Connects again; the host then shows `items` and an idle root.
    fn again(&mut self, attachment: u64, items: &[PageItem]) {
        let caps = self.client.caps.clone();
        self.act(Action::Link(LinkEvent::Connected(caps)));
        let attach = self.asked();
        self.answer(attach, Ok(attached(attachment)));
        self.act(page(attachment, attachment, 0, items));
        self.turn(attachment, "before", false);
    }

    /// The request that carries a message: its intent, its UUID and itself.
    fn sent(&mut self) -> (String, ClientDraftId, Ticket) {
        let op = self.op().clone();
        assert_eq!(op["op"], "intent", "{op}");
        let mode = op["intent"]["kind"].as_str().unwrap().to_owned();
        let id = op["client_id"].as_str().unwrap().parse().unwrap();
        (mode, id, self.asked())
    }

    /// The messages of `a` as their text and how far they came.
    fn outbox(&self) -> Vec<(&str, &str)> {
        let messages = self.client.messages("a");
        let shown = messages.map(|message| {
            let state = match &message.state {
                SendState::Sending => "sending",
                SendState::Unsure { reason } | SendState::Refused { reason } => reason,
            };
            (&*message.text, state)
        });
        shown.collect()
    }

    fn refuse(&mut self, ticket: Ticket, reason: &str) {
        self.answer(ticket, Err(NoAnswer::Refused(reason.into())));
    }
}

#[test]
fn a_message_goes_the_way_that_fits_the_root() {
    let mut app = App::live(0, &[user(1, "hi")]);
    app.act(send("early", false));
    // The host did not say yet whether the root works.
    app.quiet();
    app.turn(1, "t", true);
    let (mode, _, ticket) = app.sent();
    assert_eq!(mode, "follow_up");
    // The next one goes after the answer, so the order stays.
    app.act(send("now", true));
    app.quiet();
    app.answer(ticket, Ok(accepted()));
    let (mode, _, ticket) = app.sent();
    assert_eq!(mode, "steer");
    app.answer(ticket, Ok(accepted()));

    let mut app = App::idle(&[]);
    app.act(send("first", true));
    let (mode, _, ticket) = app.sent();
    assert_eq!(mode, "prompt");
    app.act(send("second", true));
    app.answer(ticket, Ok(accepted()));
    // The first one's turn is about to start.
    assert_eq!(app.sent().0, "follow_up");

    // So is that of a queued message, between two turns.
    let mut app = App::live(0, &[]);
    app.act(queued(1, &[ClientDraftId::new()]));
    app.turn(1, "t", false);
    app.act(send("later", false));
    assert_eq!(app.sent().0, "follow_up");

    // The host says that a turn starts or ends before it says so of the root.
    for (runs, steer, mode) in [
        (true, false, "follow_up"),
        (true, true, "steer"),
        (false, true, "follow_up"),
    ] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", !runs);
        app.act(lifecycle(1, "t", runs));
        app.act(send("now", steer));
        assert_eq!(app.sent().0, mode, "{runs} {steer}");
    }
}

#[test]
fn a_message_shows_as_sending_until_its_row_and_never_twice() {
    let mut app = App::idle(&[]);
    let told = app.act(send("hi", false));
    assert_eq!(told, [messages_of("a")]);
    assert_eq!(app.outbox(), [("hi", "sending")]);
    let (_, id, ticket) = app.sent();
    // Its row can come before its answer.
    for before in [true, false] {
        let mut app = App::idle(&[]);
        app.act(send("hi", false));
        let (_, id, ticket) = app.sent();
        if !before {
            app.answer(ticket, Ok(accepted()));
        }
        app.act(page(1, 2, 0, &[user(1, "hi")]));
        assert_eq!(app.texts(), ["hi"]);
        assert_eq!(app.outbox(), []);
        if before {
            app.answer(ticket, Ok(accepted()));
        }
        app.act(named(1, 1, id));
        assert_eq!(app.outbox(), []);
    }
    app.answer(ticket, Ok(accepted()));
    // Another device's row with the same text is not this message.
    app.act(page(1, 2, 0, &[user(1, "hi")]));
    app.act(named(1, 1, ClientDraftId::new()));
    assert_eq!(app.outbox(), [("hi", "sending")]);
    app.act(page(1, 3, 0, &[user(1, "hi"), user(2, "hi")]));
    app.act(named(1, 2, id));
    assert_eq!(app.outbox(), []);
}

#[test]
fn a_queued_message_leaves_when_the_queue_shows_it() {
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    app.act(send("next", false));
    let (_, id, ticket) = app.sent();
    app.act(queued(1, &[ClientDraftId::new()]));
    app.answer(ticket, Ok(accepted()));
    assert_eq!(app.outbox(), [("next", "sending")]);
    app.act(queued(1, &[id]));
    assert_eq!(app.outbox(), []);
}

#[test]
fn a_message_without_an_answer_is_unsure_until_the_host_proves_it() {
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, id, ticket) = app.sent();
    app.act(lost());
    assert_eq!(app.outbox(), [("hi", REASON)]);
    // The same text proves nothing, and nothing goes by itself.
    app.again(2, &[user(1, "hi")]);
    assert_eq!(app.outbox(), [("hi", REASON)]);
    app.quiet();
    app.act(named(2, 1, id));
    assert_eq!(app.outbox(), []);
    app.answer(ticket, Err(NoAnswer::Unknown("closed".into())));
    assert_eq!(app.outbox(), []);

    // A slow host answers nothing on a connection that lives.
    app.turn(2, "t", true);
    app.act(send("next", false));
    let (_, id, ticket) = app.sent();
    app.answer(ticket, Err(NoAnswer::Unknown("timed out".into())));
    assert_eq!(app.outbox(), [("next", "timed out")]);
    app.quiet();
    app.act(queued(2, &[id]));
    assert_eq!(app.outbox(), []);
}

#[test]
fn sending_again_keeps_the_uuid_and_the_host_may_know_it() {
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    app.act(send("left", true));
    let (mode, id, _) = app.sent();
    assert_eq!(mode, "steer");
    app.act(lost());
    let steer = item(1, TranscriptRow::steer("left"));
    app.again(2, &[steer]);
    assert_eq!(app.outbox(), [("left", REASON)]);

    app.act(Action::SendAgain(id));
    assert_eq!(app.outbox(), [("left", "sending")]);
    let (mode, again, ticket) = app.sent();
    assert_eq!((mode.as_str(), again), ("prompt", id));
    // It has the steer, so it does not take the prompt.
    app.answer(ticket, Err(NoAnswer::Bound("bound".into())));
    // It can have refused the steer, and the row can be another device's.
    assert_eq!(app.outbox(), [("left", BOUND)]);
    app.quiet();
    app.act(Action::Discard(id));
    assert_eq!(app.outbox(), []);
}

#[test]
fn a_message_sent_again_goes_as_it_first_went() {
    // Only so the host answers what it did with it.
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, id, _) = app.sent();
    app.act(lost());
    app.again(2, &[]);
    app.turn(2, "t", true);
    app.act(Action::SendAgain(id));
    let (mode, _, ticket) = app.sent();
    assert_eq!(mode, "prompt");
    app.answer(ticket, Ok(accepted()));
    app.act(page(2, 3, 0, &[user(1, "theirs"), dropped(2, BUSY)]));
    let reason = format!("prompt was not admitted: {BUSY}");
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.state, SendState::Refused { reason });
}

#[test]
fn a_message_the_host_knows_from_another_way_is_not_taken_for_accepted() {
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    app.act(send("left", true));
    let (_, id, _) = app.sent();
    app.act(lost());
    app.again(2, &[]);
    app.waits.clear();
    // The host takes no steer now, so it goes as a prompt.
    for _ in 0..2 {
        app.act(Action::SendAgain(id));
        let (mode, _, ticket) = app.sent();
        assert_eq!(mode, "prompt");
        app.answer(ticket, Err(NoAnswer::Bound("bound".into())));
        let message = app.client.messages("a").next().unwrap();
        let reason = BOUND.into();
        assert_eq!(message.state, SendState::Unsure { reason });
        app.quiet();
    }
    // The notice for a steer tells that the host refused it.
    let why = "the turn it steers is no longer running";
    app.act(page(2, 3, 0, &[dropped(1, why)]));
    let reason = format!("prompt was not admitted: {why}");
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.state, SendState::Refused { reason });
}

#[test]
fn a_refusal_of_a_message_sent_again_says_nothing_of_the_first_time() {
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, id, _) = app.sent();
    app.act(lost());
    app.again(2, &[]);
    app.act(Action::SendAgain(id));
    let (_, _, ticket) = app.sent();
    app.refuse(ticket, "archived");
    let state = &app.client.messages("a").next().unwrap().state;
    let reason = "archived".into();
    assert_eq!(*state, SendState::Unsure { reason });
}

#[test]
fn a_refused_message_keeps_its_text_and_images_until_it_is_discarded() {
    let mut app = App::idle(&[]);
    let image = DraftImage {
        name: "a.png".into(),
        media_type: "image/png".into(),
        bytes: vec![1, 2, 3],
        source_dimensions: None,
    };
    app.act(Action::Send {
        text: "look".into(),
        images: vec![image.clone()],
        steer: false,
    });
    let (_, id, ticket) = app.sent();
    app.act(Action::Discard(id));
    assert_eq!(app.outbox(), [("look", "sending")], "it is on its way");
    app.refuse(ticket, "archived");
    let message = app.client.messages("a").next().unwrap();
    let reason = "archived".into();
    assert_eq!(message.state, SendState::Refused { reason });
    assert_eq!(message.images, [image]);
    app.act(page(1, 2, 0, &[user(1, "look\n[image: a.png]")]));
    assert_eq!(app.outbox(), [("look", "archived")]);
    app.act(Action::Discard(id));
    assert_eq!(app.outbox(), []);
}

#[test]
fn a_refused_image_is_the_reason_whether_it_is_named_before_the_answer_or_after() {
    for before in [true, false] {
        let mut app = App::idle(&[]);
        app.act(send("look", false));
        let (_, id, ticket) = app.sent();
        let named = draft(HostFrameV14::BlobRefused {
            id: format!("{id}.1.0"),
            reason: BlobRefusal::TooLarge,
        });
        if before {
            app.act(named.clone());
            assert_eq!(app.outbox(), [("look", "sending")]);
        }
        app.refuse(ticket, "malformed");
        if !before {
            app.act(named);
        }
        assert_eq!(app.outbox(), [("look", "an image is too large")]);
    }
}

#[test]
fn a_message_the_host_drops_after_taking_it_comes_back() {
    // Another device's prompt with the same text runs instead. The host had
    // not decided on this one yet when it answered.
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, _, ticket) = app.sent();
    app.answer(ticket, Err(NoAnswer::Known("draft_pending".into())));
    assert_eq!(app.outbox(), [("hi", "sending")]);
    app.act(page(1, 2, 0, &[user(1, "hi"), dropped(2, BUSY)]));
    app.act(named(1, 1, ClientDraftId::new()));
    let reason = format!("prompt was not admitted: {BUSY}");
    assert_eq!(app.outbox(), [("hi", &*reason)]);

    // The user stopped it before it started, which can be read before the
    // answer. Another device's prompt that was stopped before says nothing.
    for before in [true, false] {
        let mut app = App::idle(&[]);
        app.act(withdrawn());
        app.act(send("hi", false));
        let (_, _, ticket) = app.sent();
        if before {
            app.act(withdrawn());
            assert_eq!(app.outbox(), [("hi", "sending")]);
        }
        app.answer(ticket, Ok(accepted()));
        if !before {
            assert_eq!(app.outbox(), [("hi", "sending")]);
            app.act(withdrawn());
        }
        assert_eq!(app.outbox(), [("hi", "it was stopped before it started")]);
    }
}

#[test]
fn a_prompt_that_runs_is_not_refused_by_the_notice_for_another() {
    let taken = |text: &str| {
        let mut app = App::idle(&[]);
        app.act(send(text, false));
        let (_, id, ticket) = app.sent();
        app.answer(ticket, Ok(accepted()));
        (app, id)
    };
    let reason = format!("prompt was not admitted: {BUSY}");
    // The notice for another device's prompt comes before this one's row.
    let (mut app, id) = taken("hi");
    app.act(page(1, 2, 0, &[dropped(1, BUSY)]));
    app.turn(1, "t", true);
    assert_eq!(app.outbox(), [("hi", "sending")]);
    // The row can be the other's as well, until the host names it.
    app.act(page(1, 3, 0, &[dropped(1, BUSY), user(2, "hi")]));
    assert_eq!(app.outbox(), [("hi", &*reason)]);
    app.act(named(1, 2, id));
    assert_eq!(app.outbox(), []);

    // Another prompt's row proves that the notice is for this one.
    let (mut app, _) = taken("hi");
    app.act(page(1, 2, 0, &[dropped(1, BUSY), user(2, "theirs")]));
    assert_eq!(app.outbox(), [("hi", &*reason)]);
    let message = app.client.messages("a").next().unwrap();
    assert!(matches!(message.state, SendState::Refused { .. }));

    // Without a proof it does not stay sending, but is not refused either.
    let (mut app, _) = taken("hi");
    app.turn(1, "t", true);
    app.act(page(1, 2, 0, &[dropped(1, BUSY)]));
    let (wait, _) = app.waits.pop().unwrap();
    app.act(Action::Waited(wait));
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.state, SendState::Unsure { reason });
}

#[test]
fn a_message_whose_outcome_the_host_does_not_know_is_not_refused() {
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, _, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    app.act(page(1, 2, 0, &[dropped(1, "its outcome is unknown")]));
    let message = app.client.messages("a").next().unwrap();
    assert!(matches!(message.state, SendState::Unsure { .. }));
}

#[test]
fn a_taken_message_that_never_shows_does_not_stay_sending() {
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, id, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    let (wait, time) = app.waits.pop().unwrap();
    assert_eq!(time, SHOWN_WITHIN);
    app.act(Action::Waited(wait));
    let reason = "the host has it, but the session does not show it";
    assert_eq!(app.outbox(), [("hi", reason)]);
    app.act(page(1, 2, 0, &[user(1, "hi")]));
    app.act(named(1, 1, id));
    assert_eq!(app.outbox(), []);

    // A steer waits for its turn as long as that takes, but for no other.
    app.turn(1, "t", true);
    app.act(send("left", true));
    let (_, _, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    app.quiet();
    app.turn(1, "next", true);
    let (wait, _) = app.waits.pop().unwrap();
    app.act(Action::Waited(wait));
    assert_eq!(app.outbox(), [("left", reason)]);

    // Another device took it off the queue before this one saw it there.
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    app.act(send("later", false));
    let (mode, _, ticket) = app.sent();
    assert_eq!(mode, "follow_up");
    app.answer(ticket, Ok(accepted()));
    app.act(queued(1, &[]));
    app.turn(1, "next", true);
    let (wait, _) = app.waits.pop().unwrap();
    app.act(Action::Waited(wait));
    assert_eq!(app.outbox(), [("later", reason)]);
}

#[test]
fn an_idle_root_is_sent_a_prompt_also_when_the_end_of_its_turn_was_not_told() {
    // Of a turn and the queued one after it the host tells only the last end.
    let ended = |app: &mut App| {
        app.act(lifecycle(1, "queued", false));
        let idle = SessionObservation::SetBusy(false);
        app.act(event(1, v14::Observation::unchanged(idle).unwrap()));
    };
    for steer in [true, false] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", true);
        ended(&mut app);
        app.act(send("hi", steer));
        assert_eq!(app.sent().0, "prompt");
    }

    // Nor does a steer that never shows wait for that turn.
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    app.act(send("left", true));
    let (_, _, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    app.quiet();
    ended(&mut app);
    assert_eq!(app.waits.len(), 1);
}

#[test]
fn a_message_the_host_took_is_not_discarded_before_it_shows() {
    let mut app = App::idle(&[]);
    app.act(send("hi", false));
    let (_, id, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    app.act(Action::Discard(id));
    assert_eq!(app.outbox(), [("hi", "sending")]);
    // Once it is not known to come, the user can let it go.
    let (wait, _) = app.waits.pop().unwrap();
    app.act(Action::Waited(wait));
    app.act(Action::Discard(id));
    assert_eq!(app.outbox(), []);
}

#[test]
fn an_image_sent_again_is_not_joined_to_what_the_host_holds_of_the_first() {
    let mut client = App::idle(&[]).client;
    let blobs = |client: &mut Client, action| {
        let changes = client.apply(action, 0);
        let sent = changes.into_iter().find_map(|change| match change {
            Change::Request { ticket, blobs, .. } if !blobs.is_empty() => Some((ticket, blobs)),
            _ => None,
        });
        sent.map(|(ticket, blobs)| (ticket, blobs[0].id.clone()))
    };
    let image = DraftImage {
        name: "a.png".into(),
        media_type: "image/png".into(),
        bytes: vec![1, 2, 3],
        source_dimensions: None,
    };
    let send = Action::Send {
        text: "look".into(),
        images: vec![image],
        steer: false,
    };
    let (ticket, first) = blobs(&mut client, send).unwrap();
    let (id, answer) = (None, Err(NoAnswer::Unknown("timeout".into())));
    blobs(&mut client, Action::Answered { ticket, id, answer });
    let id = client.messages("a").next().unwrap().id;
    let (_, again) = blobs(&mut client, Action::SendAgain(id)).unwrap();
    assert_ne!(first, again);
}

#[test]
fn only_a_frame_that_can_tell_of_a_message_costs_a_look_at_them() {
    let busy = || v14::Observation::unchanged(SessionObservation::SetBusy(true)).unwrap();
    let told: [(bool, fn() -> Action); 4] = [
        (false, || stream(1, 0, "more")),
        (true, || queued(1, &[ClientDraftId::new()])),
        (true, || named(1, 1, ClientDraftId::new())),
        (true, || page(1, 3, 0, &[user(1, "said")])),
    ];
    for (looks, frame) in told {
        let mut app = App::idle(&[]);
        app.act(page(1, 2, 0, &[user(1, "said"), reply(LIVE, "")]));
        app.turn(1, "t", true);
        app.act(send("left", true));
        let (_, _, ticket) = app.sent();
        app.answer(ticket, Ok(accepted()));
        // Only a look can find this out.
        app.client.outbox().unwrap().held[0].withdrawn = true;
        app.client.apply(event(1, busy()), 0);
        assert_eq!(app.outbox(), [("left", "sending")]);
        app.client.apply(frame(), 0);
        let looked = app.outbox() != [("left", "sending")];
        assert_eq!(looked, looks, "{:?}", frame());
    }
}

/// Two devices can send the same words, and one of them is refused. Where the
/// host does not say which, neither device gives its message up.
#[test]
fn the_same_words_never_prove_that_a_message_arrived() {
    let taken = |app: &mut App, steer| {
        app.act(send("same", steer));
        let (_, id, ticket) = app.sent();
        app.answer(ticket, Ok(accepted()));
        id
    };
    // The other device's prompt ran, and so did its next one.
    let mut app = App::idle(&[]);
    let id = taken(&mut app, false);
    app.act(lost());
    let rows = [
        user(1, "same"),
        dropped(2, BUSY),
        reply(3, "ok"),
        user(4, "later"),
    ];
    app.again(2, &rows);
    app.act(named(2, 4, ClientDraftId::new()));
    let reason = format!("prompt was not admitted: {BUSY}");
    assert_eq!(app.outbox(), [("same", &*reason)]);
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.id, id);
    assert!(matches!(message.state, SendState::Unsure { .. }));

    // The other device's steer was applied, and this one came too late.
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    let id = taken(&mut app, true);
    let theirs = item(1, TranscriptRow::steer("same"));
    app.act(page(1, 2, 0, std::slice::from_ref(&theirs)));
    assert_eq!(app.outbox(), []);
    app.turn(1, "t", false);
    let late = dropped(2, "the turn it steers is no longer running");
    app.act(page(1, 3, 0, &[theirs, late]));
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.id, id);
    assert!(matches!(message.state, SendState::Unsure { .. }));
}

/// Where the host says which message each row is, nothing else counts: not the
/// same words, and not another message's refusal.
#[test]
fn a_message_goes_by_the_rows_that_name_it() {
    let theirs = ClientDraftId::new();
    for steer in [false, true] {
        let row = |anchor| {
            if steer {
                item(anchor, TranscriptRow::steer("same"))
            } else {
                user(anchor, "same")
            }
        };
        for (answered, dropped_first) in [(true, false), (false, false), (true, true)] {
            let mut app = App::naming();
            app.turn(1, "t", steer);
            app.act(send("same", steer));
            let (_, id, ticket) = app.sent();
            if answered {
                app.answer(ticket, Ok(accepted()));
            } else {
                app.act(lost());
                app.again(1, &[]);
            }
            let waits = [("same", if answered { "sending" } else { REASON })];
            app.act(page(1, 2, 0, &[row(1)]));
            assert_eq!(app.outbox(), waits, "a row that names nothing");
            let mut rows = vec![of(theirs, row(1)), of(theirs, dropped(2, BUSY))];
            app.act(page(1, 3, 0, &rows));
            assert_eq!(app.outbox(), waits, "another message's rows");

            if dropped_first {
                rows.push(of(id, dropped(3, BUSY)));
                app.act(page(1, 4, 0, &rows));
                let reason = format!("prompt was not admitted: {BUSY}");
                assert_eq!(app.outbox(), [("same", &*reason)]);
                let message = app.client.messages("a").next().unwrap();
                assert!(matches!(message.state, SendState::Refused { .. }));
                app.act(Action::Discard(id));
            } else {
                rows.push(of(id, row(3)));
                app.act(page(1, 4, 0, &rows));
            }
            assert_eq!(app.outbox(), []);
            assert!(app.client.outboxes.is_empty());
        }
    }
}

/// A message the host did not know what became of can be sent again, and then
/// its first notice says nothing of the second time.
#[test]
fn a_notice_counts_once_for_a_message_that_is_sent_again() {
    let mut app = App::naming();
    app.act(send("hi", false));
    let (_, id, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    let notice = of(id, dropped(1, "its outcome is unknown"));
    app.act(page(1, 2, 0, std::slice::from_ref(&notice)));
    let unknown = "prompt was not admitted: its outcome is unknown";
    assert_eq!(app.outbox(), [("hi", unknown)]);
    app.act(Action::SendAgain(id));
    let (_, again, ticket) = app.sent();
    assert_eq!(again, id);
    app.answer(ticket, Ok(accepted()));
    assert_eq!(app.outbox(), [("hi", "sending")]);
    app.act(page(1, 3, 0, &[notice, of(id, user(2, "hi"))]));
    assert_eq!(app.outbox(), []);
}

/// Where the host names no message, the row with its words is all that shows of
/// one it took.
#[test]
fn a_taken_message_is_shown_once_by_a_host_that_names_none() {
    let mut app = App::idle(&[]);
    app.client.extended = false;
    app.act(send("hi", false));
    let (_, _, ticket) = app.sent();
    app.act(page(1, 2, 0, &[user(1, "hi")]));
    app.answer(ticket, Ok(accepted()));
    assert_eq!(app.outbox(), []);
    app.act(page(1, 3, 0, &[user(1, "hi"), reply(2, "yes")]));
    app.turn(1, "t", false);
    assert_eq!(app.outbox(), []);
}

const LATE: &str = "the turn it steers is no longer running";

impl App {
    /// Sends `text`, which the host takes.
    fn taken(&mut self, text: &str, steer: bool) -> ClientDraftId {
        self.act(send(text, steer));
        let (_, id, ticket) = self.sent();
        self.answer(ticket, Ok(accepted()));
        id
    }

    fn fate(&self, id: ClientDraftId) -> Option<&SendState> {
        let mut messages = self.client.messages("a");
        Some(&messages.find(|message| message.id == id)?.state)
    }
}

/// What was guessed on a host that names no message counts no more once it
/// does: the row was another device's, and the refusal is of this message.
#[test]
fn a_guess_does_not_hide_a_refusal_that_names_the_message() {
    for refused_before in [false, true] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", true);
        let id = app.taken("same", true);
        let theirs = item(1, TranscriptRow::steer("same"));
        app.act(page(1, 2, 0, std::slice::from_ref(&theirs)));
        assert_eq!(app.outbox(), []);
        if refused_before {
            app.turn(1, "t", false);
            app.act(page(1, 3, 0, &[theirs.clone(), dropped(2, LATE)]));
            assert!(matches!(app.fate(id), Some(SendState::Unsure { .. })));
        }
        app.act(lost());
        app.client.caps = App::naming().client.caps;
        app.again(2, &[theirs, of(id, dropped(2, LATE))]);
        assert!(matches!(app.fate(id), Some(SendState::Refused { .. })));
    }
}

/// Where the host names no message, a refusal is of one that can still be
/// refused then. An old one that shows does not come back, and is not kept.
#[test]
fn a_refusal_brings_no_message_of_an_older_turn_back() {
    // Two turns went by while this device was away. A third runs when another
    // device's prompt is refused, before this one is back or after that.
    let rows = [
        user(1, "red"),
        reply(2, "ok"),
        user(3, "blue"),
        reply(4, "ok"),
        user(5, "busy"),
        dropped(6, BUSY),
    ];
    for back in [3, 4, 5, 6] {
        let mut app = App::idle(&[]);
        app.taken("red", false);
        app.act(lost());
        app.again(2, &rows[..back]);
        assert_eq!(app.outbox(), []);
        app.turn(2, "busy", true);
        app.act(page(2, 3, 0, &rows));
        assert_eq!(app.outbox(), []);
        assert!(app.client.outboxes.is_empty());
    }

    // The last of many steers comes too late. The turns before it are over
    // also when no row says how they began.
    for prompts in [true, false] {
        many_steers(prompts);
    }
}

fn many_steers(prompts: bool) {
    let mut app = App::idle(&[]);
    let mut rows = Vec::new();
    for n in 0..12 {
        let turn = format!("t{n}");
        app.turn(1, &turn, true);
        if prompts {
            rows.push(user(n * 3 + 1, &format!("go{n}")));
        }
        app.act(page(1, n * 2 + 2, 0, &rows));
        let text = format!("steer{n}");
        app.taken(&text, true);
        rows.push(item(n * 3 + 2, TranscriptRow::steer(&text)));
        rows.push(reply(n * 3 + 3, "ok"));
        app.act(page(1, n * 2 + 3, 0, &rows));
        app.turn(1, &turn, false);
        assert_eq!(app.outbox(), []);
        let kept = app.client.outboxes.values().next().unwrap();
        assert!(kept.held.len() <= 1 && kept.told.len() <= 1, "{kept:?}");
    }
    app.turn(1, "last", true);
    let id = app.taken("too late", true);
    app.turn(1, "last", false);
    if prompts {
        rows.push(user(37, "go"));
    }
    rows.push(dropped(38, LATE));
    app.act(page(1, 40, 0, &rows));
    assert_eq!(app.client.messages("a").count(), 1);
    assert!(matches!(app.fate(id), Some(SendState::Refused { .. })));
}

/// A refusal that can be of the message leaves it in doubt, whatever turns
/// come after that.
#[test]
fn a_refusal_in_time_keeps_a_message_in_doubt() {
    let doubt = |app: &App, id| matches!(app.fate(id), Some(SendState::Unsure { .. }));
    // The turn of the prompt that shows runs.
    let mut app = App::idle(&[]);
    let id = app.taken("same", false);
    let mut rows = vec![user(1, "same")];
    app.act(page(1, 2, 0, &rows));
    app.turn(1, "t", true);
    assert_eq!(app.outbox(), []);
    rows.push(dropped(2, BUSY));
    app.act(page(1, 3, 0, &rows));
    assert!(doubt(&app, id));
    app.turn(1, "t", false);
    rows.extend([user(3, "next"), dropped(4, BUSY), user(5, "more")]);
    app.act(page(1, 4, 0, &rows));
    assert!(doubt(&app, id));
    // Also when the host sends only the end of the transcript.
    app.act(lost());
    app.again(2, &rows[3..]);
    assert!(doubt(&app, id));

    // So it is for one whose row can be among those not loaded yet.
    for older in [1, 0] {
        let mut app = App::idle(&[]);
        let id = app.taken("ran", false);
        app.act(lost());
        app.again(2, &[]);
        app.act(page(2, 3, older, &[user(5, "busy"), dropped(6, BUSY)]));
        let (wait, _) = app.waits.pop().unwrap();
        app.act(Action::Waited(wait));
        assert_eq!(doubt(&app, id), older > 0);
    }

    // The queued turn after the one it steers can run before the refusal
    // comes. Once that is over, another steer can come too late for it, and
    // the one after can run already.
    for (in_time, third) in [(true, false), (false, false), (false, true)] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", true);
        let id = app.taken("same", true);
        let mut rows = vec![item(1, TranscriptRow::steer("same"))];
        app.act(page(1, 2, 0, &rows));
        app.act(lifecycle(1, "t", false));
        rows.push(user(2, "queued"));
        app.act(page(1, 3, 0, &rows));
        app.act(lifecycle(1, "queued", true));
        assert_eq!(app.outbox(), []);
        if third {
            app.act(lifecycle(1, "queued", false));
            rows.push(user(3, "third"));
            app.act(page(1, 4, 0, &rows));
            app.act(lifecycle(1, "third", true));
        } else if !in_time {
            app.turn(1, "queued", false);
        }
        rows.push(dropped(4, LATE));
        app.act(page(1, 5, 0, &rows));
        assert_eq!(doubt(&app, id), in_time);
        app.turn(1, "queued", false);
        rows.push(user(5, "next"));
        app.act(page(1, 6, 0, &rows));
        assert_eq!(doubt(&app, id), in_time);
        assert_eq!(app.client.outboxes.is_empty(), !in_time);
    }
}

#[test]
fn each_session_keeps_its_messages_while_another_is_open() {
    let mut app = App::idle(&[]);
    app.act(directory(
        true,
        vec![row("a", json!({})), row("b", json!({}))],
    ));
    app.act(send("sent", false));
    let (_, _, ticket) = app.sent();
    app.act(send("waits", false));
    app.act(Action::Open("b".into()));
    let attach = app.asked();
    app.refuse(ticket, "no");
    assert_eq!(app.outbox(), [("sent", "no"), ("waits", "sending")]);
    assert_eq!(app.client.messages("b").count(), 0);

    app.answer(attach, Ok(attached(2)));
    app.act(page(2, 1, 0, &[user(1, "sent"), reply(2, "yes")]));
    app.turn(2, "t", false);
    app.quiet();
    app.act(Action::Open("a".into()));
    let attach = app.asked();
    app.answer(attach, Ok(attached(3)));
    app.act(page(3, 1, 0, &[]));
    app.turn(3, "t", false);
    assert_eq!(app.sent().0, "prompt");
    assert_eq!(app.outbox(), [("sent", "no"), ("waits", "sending")]);
}
