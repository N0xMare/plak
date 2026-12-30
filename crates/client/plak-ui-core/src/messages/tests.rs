//! One client over a scripted host: what becomes of the messages it sends.

use plakd_wire_types::SessionObservation;
use plakd_wire_types::notice_remedy::AccountTarget;
use plakd_wire_types::v14::{self, HostFrameV14, ObservationV14, PageItem};
use plakd_wire_types::views::transcript::{NoticeScope, PROMPT_WITHDRAWN};
use serde_json::json;

use super::*;
use crate::controls::tests::on;
use crate::open::tests::{
    App, LIVE, accepted, attached, draft, event, item, key, lifecycle, lost, messages_of, page,
    reply, stream, user,
};
use crate::tests::{directory, row};
use crate::{Action, Change, Client, Fix, LinkEvent};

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
    assert_eq!(message.state, SendState::Unsure { reason });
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
    // The notice for a steer says why the host may have refused it.
    let why = "the turn it steers is no longer running";
    app.act(page(2, 3, 0, &[dropped(1, why)]));
    let reason = format!("prompt was not admitted: {why}");
    let message = app.client.messages("a").next().unwrap();
    assert_eq!(message.state, SendState::Unsure { reason });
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

    // Another prompt's row makes it likely that the notice is for this one.
    let (mut app, _) = taken("hi");
    app.act(page(1, 2, 0, &[dropped(1, BUSY), user(2, "theirs")]));
    assert_eq!(app.outbox(), [("hi", &*reason)]);
    let message = app.client.messages("a").next().unwrap();
    assert!(matches!(message.state, SendState::Unsure { .. }));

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

/// The host says that a message waits, and why. It is of the message, so it is
/// no step of the transcript, and it lasts as long as the host says so.
#[test]
fn a_message_that_has_not_started_says_why_and_is_not_in_doubt() {
    let login = Some(AccountTarget::from_account("claude/work"));
    let notice = |anchor, reason, login| item(anchor, TranscriptRow::prompt_waiting(reason, login));
    let told = |app: &App| {
        let waiting = app.client.open().unwrap().waiting();
        waiting.map(|it| (it.reason.to_owned(), it.login.map(str::to_owned)))
    };
    let mut app = App::naming();
    app.act(send("hi", false));
    let (_, id, ticket) = app.sent();
    app.answer(ticket, Ok(accepted()));
    let (wait, _) = app.waits.pop().unwrap();
    let changes = app.act(page(
        1,
        2,
        0,
        &[notice(1, "claude/work needs a sign-in", login)],
    ));
    assert!(changes.contains(&Change::Load), "{changes:?}");
    let account = Some("claude/work".to_owned());
    assert_eq!(
        told(&app),
        Some(("claude/work needs a sign-in".into(), account))
    );
    assert_eq!(app.client.open().unwrap().entries(), Some(&[][..]));
    app.act(Action::Waited(wait));
    assert_eq!(app.outbox(), [("hi", "sending")]);

    // The next one goes behind it.
    app.act(send("and", false));
    let (mode, next, ticket) = app.sent();
    assert_eq!(mode, "follow_up");
    app.answer(ticket, Ok(accepted()));
    app.act(queued(1, &[next]));
    assert_eq!(app.outbox(), [("hi", "sending")]);

    // Another reason takes the place of the first.
    let changes = app.act(page(
        1,
        3,
        0,
        &[notice(1, "the gateway does not answer", None)],
    ));
    assert!(changes.contains(&Change::Load), "{changes:?}");
    assert_eq!(
        told(&app),
        Some(("the gateway does not answer".into(), None))
    );

    // It is given up, and comes back.
    let mut given_up = item(2, TranscriptRow::info(NoticeScope::Queue, PROMPT_WITHDRAWN));
    given_up.origin = Some(RowOrigin::Message(id));
    app.act(page(1, 4, 0, &[given_up]));
    assert_eq!(told(&app), None);
    assert_eq!(app.outbox(), [("hi", PROMPT_WITHDRAWN)]);

    // The words of an older host, and a notice of a prompt that started since.
    let mut app = App::idle(&[]);
    let old = "prompt has not started: gateway custody refused. plak keeps retrying";
    let old = |anchor| item(anchor, TranscriptRow::warning(NoticeScope::Retry, old));
    app.act(page(1, 2, 0, &[old(1)]));
    let reason = "gateway custody refused. plak keeps retrying";
    assert_eq!(told(&app), Some((reason.into(), None)));
    app.act(page(1, 3, 0, &[old(1), user(2, "hi")]));
    assert_eq!(told(&app), None);
}

/// While a message waits for a sign-in, an account that the gateway still lists
/// as ready needs one until the wait ends; distinct non-ready statuses are kept
/// as the gateway reported them. The user can ask for a try after one elsewhere.
#[test]
fn an_account_that_a_message_waits_for_overrides_ready_without_clobbering_other_statuses() {
    use crate::AccountStatus;
    let called = |changes: Vec<Change>| {
        changes.into_iter().find_map(|change| match change {
            Change::Call { ticket, call } => Some((ticket, call.path)),
            _ => None,
        })
    };
    let list = |app: &mut App, status: &str, refresh: bool| {
        let action = if refresh {
            Action::RefreshAccounts(None)
        } else {
            Action::LoadAccounts
        };
        let (ticket, _) = called(app.act(action)).unwrap();
        let value = json!({"gateway": "reachable", "accounts": [{"account": "claude/work",
            "provider": "claude", "credential": "subscription", "status": status,
            "ready": status == "ready"}]});
        let answer = Ok(plak_client::Body {
            value,
            revision: None,
        });
        app.act(Action::Called { ticket, answer });
    };
    let state = |app: &App| {
        let account = &app.client.accounts().all()[0];
        let offered = app.client.sign_in("claude/work").is_some();
        (account.status, account.ready, account.fix(), offered)
    };
    let waiting = || {
        let login = Some(AccountTarget::from_account("claude/work"));
        let row = TranscriptRow::prompt_waiting("claude/work needs a sign-in", login);
        page(1, 2, 0, &[item(1, row)])
    };

    // Gateway lists it as ready (stale list or older gateway): overridden until
    // the prompt starts, across refreshes too.
    let mut app = on(App::default(), &[crate::SIGN_INS]);
    app.turn(1, "before", false);
    list(&mut app, "ready", false);
    assert_eq!(state(&app), (AccountStatus::Ready, true, None, false));
    let changes = app.act(waiting());
    assert!(changes.contains(&Change::Accounts), "{changes:?}");
    let (_, path) = called(changes).unwrap();
    assert_eq!(path, "/api/gateway/sign-in/offer");
    let run = Some(Fix::Run("plak-gateway login claude/work".into()));
    let login_required = (AccountStatus::LoginRequired, false, run.clone(), true);
    assert_eq!(state(&app), login_required);
    list(&mut app, "ready", true);
    assert_eq!(state(&app), login_required);
    app.act(Action::Control(crate::Control::TryNow));
    assert_eq!(app.op()["intent"], json!({"kind": "recover"}));
    app.act(page(1, 3, 0, &[user(2, "hi")]));
    assert_eq!(state(&app), (AccountStatus::Ready, true, None, false));

    // Distinct non-ready statuses from the gateway are never clobbered.
    for (raw, status, fix, offered) in [
        (
            "refresh_required",
            AccountStatus::RefreshRequired,
            Some(Fix::Refresh),
            false,
        ),
        (
            "written_by_newer_build",
            AccountStatus::WrittenByNewerBuild,
            run,
            true,
        ),
        ("refreshing", AccountStatus::Refreshing, None, false),
        ("later_status", AccountStatus::Unknown, None, false),
    ] {
        let mut app = on(App::default(), &[crate::SIGN_INS]);
        app.turn(1, "before", false);
        list(&mut app, raw, false);
        let expected = (status, false, fix, offered);
        assert_eq!(state(&app), expected, "{raw}");
        let changes = app.act(waiting());
        assert!(!changes.contains(&Change::Accounts), "{raw}: {changes:?}");
        assert_eq!(state(&app), expected, "{raw}");
    }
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

    // A row the host stored before that names no message still, and hides none.
    let mut app = App::idle(&[]);
    let id = app.taken("same", false);
    app.act(page(1, 2, 0, &[user(1, "same")]));
    assert_eq!(app.outbox(), []);
    app.act(lost());
    app.client.caps = App::naming().client.caps;
    app.again(2, &[user(1, "same")]);
    assert_eq!(app.fate(id), Some(&SendState::Sending));
}

fn doubt(app: &App, id: ClientDraftId) -> bool {
    matches!(app.fate(id), Some(SendState::Unsure { .. }))
}

/// Two devices send the same words, with other pictures or without any. The
/// host refuses this one's, which can take until later turns are over.
#[test]
fn a_late_refusal_gives_a_message_back_that_other_words_hid() {
    for (steer, images) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", steer);
        let image = DraftImage {
            name: "a.png".into(),
            media_type: "image/png".into(),
            bytes: vec![1, 2, 3],
            source_dimensions: None,
        };
        app.act(Action::Send {
            text: "look".into(),
            images: vec![image; images],
            steer,
        });
        let (_, id, ticket) = app.sent();
        app.answer(ticket, Ok(accepted()));
        let text = ["look", "look\n[image: png 1x1 1 KB]"][images];
        let theirs = if steer {
            item(1, TranscriptRow::steer(text))
        } else {
            user(1, text)
        };
        let why = if steer { LATE } else { BUSY };
        let mut rows = vec![theirs, reply(2, "ok")];
        for (at, turn) in [(3, "queued"), (5, "third")] {
            rows.extend([user(at, turn), reply(at + 1, "ok")]);
            app.act(page(1, at, 0, &rows));
            app.turn(1, turn, true);
            app.turn(1, turn, false);
            assert_eq!(app.outbox(), []);
        }
        rows.push(dropped(7, why));
        app.act(page(1, 7, 0, &rows));
        assert!(doubt(&app, id), "{steer} {images}");
        // Also for a device that was away, and with later turns.
        rows.extend([user(8, "more"), reply(9, "ok")]);
        app.act(lost());
        app.again(2, &rows);
        assert!(doubt(&app, id));
        let message = app.client.messages("a").next().unwrap();
        assert_eq!((&*message.text, message.images.len()), ("look", images));
        // The host can say it for certain once it names messages.
        app.act(lost());
        app.client.caps = App::naming().client.caps;
        rows[6] = of(id, dropped(7, why));
        app.again(3, &rows);
        assert!(matches!(app.fate(id), Some(SendState::Refused { .. })));
    }
}

/// The page after a reconnect can lack the refusal, and show another device's
/// message with the same words.
#[test]
fn a_message_is_in_doubt_while_rows_are_missing() {
    let rows = |refused| {
        let second = if refused {
            dropped(2, BUSY)
        } else {
            reply(2, "ok")
        };
        [user(1, "busy"), second, user(3, "same"), reply(4, "ok")]
    };
    for refused in [true, false] {
        let mut app = App::idle(&[]);
        let id = app.taken("same", false);
        app.act(lost());
        app.again(2, &[]);
        app.act(page(2, 3, 2, &rows(refused)[2..]));
        assert!(doubt(&app, id));
        app.act(page(2, 4, 0, &rows(refused)));
        assert_eq!(doubt(&app, id), refused);
        // What this device saw before is not missing.
        let mut later = rows(refused)[3..].to_vec();
        later.push(user(5, "next"));
        app.act(lost());
        app.again(3, &[]);
        app.act(page(3, 5, 3, &later));
        assert_eq!(doubt(&app, id), refused);
    }

    // A refusal that came while the turn it steers still ran was not told
    // apart yet, so it is missing.
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    let id = app.taken("same", true);
    let steer = item(1, TranscriptRow::steer("same"));
    app.act(page(1, 2, 0, &[steer, dropped(2, LATE), reply(3, "ok")]));
    assert_eq!(app.outbox(), []);
    app.act(lost());
    app.again(2, &[]);
    app.act(page(2, 3, 2, &[reply(3, "ok"), user(4, "next")]));
    assert!(doubt(&app, id));
}

/// A refusal is of one message: of one without a row before one that a row can
/// be. But that one's row can still come.
#[test]
fn a_refusal_is_of_a_message_without_a_row_until_that_shows() {
    for (loaded, named_by_host) in [(true, false), (true, true), (false, true)] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", true);
        let first = app.taken("same", true);
        let mut rows = vec![item(1, TranscriptRow::steer("same"))];
        app.act(page(1, 2, 0, &rows));
        app.turn(1, "t", false);
        let second = app.taken("mine", false);
        rows.extend([dropped(2, "the session moved on"), user(3, "theirs")]);
        app.act(page(1, 3, 0, &rows));
        assert!(app.fate(first).is_none());
        assert!(doubt(&app, second));

        // Its row comes, also when the refusal is not loaded any more.
        app.act(lost());
        app.again(2, &[]);
        rows.push(user(4, "mine"));
        let missing = if loaded { 0 } else { 2 };
        app.act(page(2, 3, missing as u64, &rows[missing..]));
        if named_by_host {
            app.act(named(2, 4, second));
        }
        // That can be another device's too, unless the host names it.
        assert_eq!(app.fate(second).is_none(), named_by_host);
        assert!(doubt(&app, first));
    }

    // So it is while the refusal can still be of another device's prompt.
    let mut app = App::idle(&[]);
    app.taken("same", false);
    let mut rows = vec![user(1, "same"), reply(2, "ok")];
    app.act(page(1, 2, 0, &rows));
    app.taken("mine", false);
    rows.push(dropped(3, BUSY));
    app.act(page(1, 3, 0, &rows));
    assert_eq!(app.outbox(), [("mine", "sending")]);

    // The words of a message in doubt are not those of the next one.
    let mut app = App::idle(&[]);
    let first = app.taken("same", false);
    let mut rows = vec![user(1, "same"), dropped(2, BUSY)];
    app.act(page(1, 2, 0, &rows));
    let second = app.taken("same", false);
    rows.push(reply(3, "ok"));
    app.act(page(1, 3, 0, &rows));
    assert!(doubt(&app, first));
    assert_eq!(app.fate(second), Some(&SendState::Sending));
}

#[test]
fn the_refusal_of_one_of_many_steers_brings_no_other_back() {
    let mut app = App::idle(&[]);
    let mut rows = Vec::new();
    let mut steered = |app: &mut App, n: u64| {
        let (turn, text) = (format!("t{n}"), format!("steer{n}"));
        app.turn(1, &turn, true);
        let id = app.taken(&text, true);
        rows.push(item(n * 2 + 1, TranscriptRow::steer(&text)));
        rows.push(reply(n * 2 + 2, "ok"));
        app.act(page(1, n + 2, 0, &rows));
        app.turn(1, &turn, false);
        id
    };
    let ids: Vec<_> = (0..12).map(|n| steered(&mut app, n)).collect();
    assert_eq!(app.outbox(), []);
    // The next ones hide as well, but only so many: the oldest show then.
    let more: Vec<_> = (12..19).map(|n| steered(&mut app, n)).collect();
    let shown = |app: &App| app.client.messages("a").map(|message| message.id).collect();
    let told: Vec<ClientDraftId> = shown(&app);
    assert_eq!(told, ids[..3]);
    assert!(told.iter().all(|id| doubt(&app, *id)));
    // They stay when nothing changed, until the user lets them go.
    app.act(page(1, 21, 0, &rows));
    assert_eq!(shown(&app), told);
    for id in told {
        app.act(Action::Discard(id));
    }
    assert_eq!(app.outbox(), []);

    app.turn(1, "last", true);
    let late = app.taken("too late", true);
    app.turn(1, "last", false);
    rows.push(dropped(39, LATE));
    app.act(page(1, 22, 0, &rows));
    assert_eq!(shown(&app), [late]);
    app.act(Action::Discard(late));
    app.act(page(1, 23, 0, &rows));
    assert_eq!(app.outbox(), []);
    // One of another device can be of each of them.
    rows.push(dropped(40, LATE));
    app.act(page(1, 24, 0, &rows));
    assert_eq!(shown(&app), [&ids[3..], &more].concat());
}

/// A message that the user let go keeps the refusal it took, until it turns
/// out that this was of another one.
#[test]
fn a_refusal_is_given_back_when_a_discarded_message_arrived_after_all() {
    let image = || DraftImage {
        name: "a.png".into(),
        media_type: "image/png".into(),
        bytes: vec![1, 2, 3],
        source_dimensions: None,
    };
    for (loaded, by_name) in [(true, true), (true, false), (false, true), (false, false)] {
        let mut app = App::idle(&[]);
        let first = app.taken("same", false);
        let mut rows = vec![user(1, "same"), reply(2, "ok")];
        app.act(page(1, 2, 0, &rows));
        app.act(Action::Send {
            text: "mine".into(),
            images: vec![image()],
            steer: false,
        });
        let (_, second, ticket) = app.sent();
        app.answer(ticket, Ok(accepted()));
        rows.extend([user(3, "theirs"), dropped(4, BUSY)]);
        app.act(page(1, 3, 0, &rows));
        assert!(doubt(&app, second));
        app.act(Action::Discard(second));
        assert_eq!(app.outbox(), []);
        let kept = app.client.outboxes.values().next().unwrap();
        let images = kept.held.iter().flat_map(|held| &held.message.images);
        assert!(images.clone().count() == 1 && images.clone().all(|image| image.bytes.is_empty()));
        // It is gone for the user.
        app.waits.clear();
        app.act(Action::SendAgain(second));
        app.quiet();

        // Its row comes, also when the refusal is not loaded any more.
        app.act(lost());
        app.again(2, &rows);
        assert_eq!(app.outbox(), []);
        let text = if by_name {
            "cut"
        } else {
            "mine\n[image: png 1x1 1 KB]"
        };
        rows.extend([reply(5, "ok"), user(6, text)]);
        app.act(lost());
        app.again(3, &[]);
        let missing = if loaded { 0 } else { 4 };
        app.act(page(3, 4, missing as u64, &rows[missing..]));
        if by_name {
            app.act(named(3, 6, second));
        }
        assert!(app.fate(second).is_none());
        assert!(doubt(&app, first), "{loaded} {by_name}");
    }

    // One that waits to be sent again is not sent once it was let go.
    let mut app = App::idle(&[]);
    app.taken("same", false);
    let rows = [user(1, "same"), reply(2, "ok")];
    app.act(page(1, 2, 0, &rows));
    let second = app.taken("mine", false);
    let rows = [&rows[..], &[user(3, "theirs"), dropped(4, BUSY)]].concat();
    app.act(page(1, 3, 0, &rows));
    app.act(lost());
    app.act(Action::SendAgain(second));
    app.act(Action::Discard(second));
    app.waits.clear();
    app.again(2, &rows);
    app.quiet();
    assert_eq!(app.outbox(), []);

    // Nothing is left of it once no refusal can be of another message.
    let held = |app: &App| {
        app.client
            .outboxes
            .values()
            .map(|kept| kept.held.len())
            .sum()
    };
    let left: usize = held(&app);
    assert_eq!(left, 2);
    app.act(lost());
    app.client.caps = App::naming().client.caps;
    app.again(3, &rows);
    assert_eq!((app.outbox(), held(&app)), (vec![("same", "sending")], 1));

    let mut app = App::idle(&[]);
    let only = app.taken("mine", false);
    app.act(page(1, 2, 0, &[user(1, "theirs"), dropped(2, BUSY)]));
    app.act(Action::Discard(only));
    assert!(app.client.outboxes.is_empty());
}

/// Also when that row is not loaded any more, or the user let the message go.
#[test]
fn a_row_stays_with_the_message_it_was_taken_for() {
    let mut app = App::idle(&[]);
    app.turn(1, "t", true);
    let first = app.taken("same", true);
    let rows = [item(1, TranscriptRow::steer("same")), reply(2, "ok")];
    app.act(page(1, 2, 0, &rows));
    app.turn(1, "t", false);
    // The refusal of the first can be among the rows that are missing.
    app.act(lost());
    app.again(2, &[]);
    let mut rows = vec![user(4, "next")];
    app.act(page(2, 2, 3, &rows));
    app.turn(2, "next", true);
    assert!(doubt(&app, first));
    // The row of the next one with these words is not the first one's.
    let second = app.taken("same", true);
    rows.push(item(5, TranscriptRow::steer("same")));
    app.act(page(2, 3, 3, &rows));
    assert!(doubt(&app, first));
    assert!(app.fate(second).is_none());

    // Of two with these words one shows, and the user lets that go.
    let mut app = App::idle(&[]);
    let [first, second] = [0; 2].map(|_| app.taken("same", false));
    app.act(lost());
    app.again(2, &[]);
    let rows = [user(1, "theirs"), reply(2, "ok"), user(3, "same")];
    app.act(page(2, 2, 2, &rows[2..]));
    assert!(doubt(&app, first));
    app.act(Action::Discard(first));
    app.act(page(2, 3, 0, &rows));
    assert!(app.fate(first).is_none());
    assert_eq!(app.fate(second), Some(&SendState::Sending));
}

/// The oldest of too many hidden messages can be sent again like any other in
/// doubt, and shows until it is.
#[test]
fn a_message_that_shows_for_the_limit_can_be_sent_again() {
    for connected in [true, false] {
        let mut app = App::idle(&[]);
        app.turn(1, "t", true);
        let mut rows = Vec::new();
        let mut ids = Vec::new();
        for n in 1..=17 {
            let text = format!("steer{n}");
            ids.push(app.taken(&text, true));
            rows.push(item(n, TranscriptRow::steer(&text)));
            app.act(page(1, n + 1, 0, &rows));
        }
        app.turn(1, "t", false);
        assert!(doubt(&app, ids[0]));
        assert_eq!(app.outbox().len(), 1);
        if !connected {
            app.act(lost());
        }
        app.act(Action::SendAgain(ids[0]));
        if !connected {
            assert_eq!(app.fate(ids[0]), Some(&SendState::Sending));
            app.again(2, &rows);
        }
        let (_, id, ticket) = app.sent();
        assert_eq!(id, ids[0]);
        app.answer(ticket, Ok(accepted()));
        assert!(doubt(&app, ids[0]));
        assert_eq!(app.outbox().len(), 1);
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
