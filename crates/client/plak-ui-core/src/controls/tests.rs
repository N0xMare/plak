use plakd_wire_types::observation::QueueDrainState;
use plakd_wire_types::v14::{ObservationV14, QueueItem};
use serde_json::json;

use super::*;
use crate::open::tests::{App, accepted, attached, connected, event, lost, page};
use crate::tests::{directory, row};
use crate::{Action, LinkEvent};

fn queued(id: &str, revision: u64, text: &str, truncated: bool) -> QueueItem {
    serde_json::from_value(json!({"id": id, "revision": revision, "rejected": false,
        "text": text, "images": [], "truncated": truncated}))
    .unwrap()
}

fn queue(items: Vec<QueueItem>, drain: QueueDrainState) -> Action {
    let queue = ObservationV14::QueueSnapshot { items, drain };
    event(1, v14::Observation::Draft(queue))
}

fn verdict(applied: bool, id: &str) -> Action {
    let id = id.into();
    let verdict = if applied {
        SessionObservation::QueueEditApplied { id }
    } else {
        SessionObservation::QueueEditRefused { id }
    };
    event(1, v14::Observation::unchanged(verdict).unwrap())
}

fn edit(revision: u64) -> Control {
    let (id, text) = ("one".into(), "new".into());
    Control::EditQueued { id, revision, text }
}

fn delete(revision: u64) -> Control {
    let id = "one".into();
    Control::DeleteQueued { id, revision }
}

/// `app` has `a` open on a host with these optional functions.
pub(crate) fn on(mut app: App, caps: &[&str]) -> App {
    let caps = caps.iter().map(|cap| (*cap).to_owned()).collect();
    app.act(Action::Link(LinkEvent::Connected(caps)));
    app.act(directory(true, vec![row("a", json!({}))]));
    app.act(Action::Open("a".into()));
    let attach = app.asked();
    app.answer(attach, Ok(attached(1)));
    app.act(page(1, 1, 0, &[]));
    app
}

/// What was asked for in session `a` was not done.
fn failed(control: &Control, reason: &str) -> Vec<Change> {
    told(control, reason, true)
}

/// What was asked for in session `a` may have been done.
fn unsure(control: &Control, reason: &str) -> Vec<Change> {
    told(control, reason, false)
}

fn told(control: &Control, reason: &str, known: bool) -> Vec<Change> {
    vec![Change::Failed {
        session: Some("a".into()),
        control: control.clone(),
        reason: reason.into(),
        known,
    }]
}

/// The host did the [`edit`] asked for in session `a`.
fn edited() -> Vec<Change> {
    let (session, id) = ("a".into(), "one".into());
    vec![Change::Edited { session, id }]
}

#[test]
fn an_edit_against_an_old_revision_fails_and_says_so() {
    let live = QueueDrainState::LiveAutoDrain;
    let mut app = App::live(0, &[]);
    let told = app.act(queue(vec![queued("one", 1, "old", false)], live));
    assert_eq!(told, [Change::Queue]);

    app.act(Action::Control(edit(1)));
    let intent =
        json!({"kind": "edit_queued", "body": {"id": "one", "revision": 1, "text": "new"}});
    assert_eq!(app.op()["intent"], intent);
    let ticket = app.asked();
    // A verdict names only the message, so a second change must wait.
    let told = app.act(Action::Control(edit(1)));
    assert_eq!(
        told,
        failed(&edit(1), "another change of the message is not over")
    );
    assert_eq!(app.answer(ticket, Ok(accepted())), []);
    let told = app.act(queue(vec![queued("one", 2, "theirs", false)], live));
    assert_eq!(told, [Change::Queue]);
    assert_eq!(app.act(verdict(false, "one")), failed(&edit(1), CHANGED));

    app.act(Action::Control(edit(2)));
    let ticket = app.asked();
    // The verdict can come first.
    assert_eq!(app.act(verdict(true, "one")), edited());
    assert_eq!(app.answer(ticket, Ok(accepted())), []);
    assert_eq!(app.act(lost()), [Change::Link, Change::Load]);
}

#[test]
fn a_change_is_told_by_its_own_answer() {
    let live = QueueDrainState::LiveAutoDrain;
    let mut app = on(App::default(), &[v14::QUEUE_ANSWERS]);
    app.act(queue(vec![queued("one", 1, "old", false)], live));
    app.act(Action::Control(edit(1)));
    let ticket = app.asked();
    let told = app.answer(ticket, Err(NoAnswer::Unknown("timed out".into())));
    assert_eq!(told, unsure(&edit(1), "timed out"));

    // The next change of the same revision does not wait for the lost one.
    app.act(Action::Control(delete(1)));
    let deleted = app.asked();
    app.act(queue(vec![queued("one", 2, "new", false)], live));
    let told = app.answer(deleted, Err(NoAnswer::Outdated("changed".into())));
    assert_eq!(told, failed(&delete(1), CHANGED));
    // Another session is open by the time of the answer.
    let asked = [(); 2].map(|()| {
        app.act(Action::Control(edit(2)));
        app.asked()
    });
    app.act(Action::Open("b".into()));
    let told = app.answer(asked[0], Err(NoAnswer::Outdated("changed".into())));
    assert_eq!(told, failed(&edit(2), CHANGED));
    assert_eq!(app.answer(asked[1], Ok(accepted())), edited());
    // Nothing is left to be told.
    assert_eq!(app.act(lost()), [Change::Link]);
}

/// An older host can take a change and never say what became of it.
#[test]
fn a_change_without_a_verdict_ends_as_unknown_and_a_late_one_is_not_the_next_ones() {
    let live = QueueDrainState::LiveAutoDrain;
    for taken in [true, false] {
        let mut app = App::live(0, &[]);
        app.act(queue(vec![queued("one", 1, "old", false)], live));
        app.act(Action::Control(edit(1)));
        let edited = app.asked();
        let told = if taken {
            assert_eq!(app.answer(edited, Ok(accepted())), []);
            let [(ticket, _)] = app.waits[..] else {
                panic!("{:?}", app.waits);
            };
            app.act(Action::Waited(ticket))
        } else {
            app.answer(edited, Err(NoAnswer::Unknown("timed out".into())))
        };
        let reason = if taken { UNTOLD } else { "timed out" };
        assert!(told.contains(&unsure(&edit(1), reason)[0]), "{told:?}");

        // The session is attached again, and shows its queue as it is.
        assert_eq!(app.op()["op"], "attach");
        let attach = app.asked();
        app.answer(attach, Ok(attached(2)));
        app.act(page(2, 1, 0, &[]));
        let items = vec![queued("one", 1, "old", false)];
        let now = ObservationV14::QueueSnapshot { items, drain: live };
        app.act(event(2, v14::Observation::Draft(now)));
        app.act(Action::Control(delete(1)));
        assert_eq!(app.op()["attachment"], 2);
        let deleted = app.asked();
        // The host's word on the first change is not that on the second.
        assert_eq!(app.act(verdict(false, "one")), []);
        assert_eq!(app.answer(deleted, Ok(accepted())), []);
        let id = "one".into();
        let refused = SessionObservation::QueueEditRefused { id };
        let refused = v14::Observation::unchanged(refused).unwrap();
        let told = app.act(event(2, refused));
        assert_eq!(told, failed(&delete(1), "the host refused the change"));
    }
}

/// The wait for a verdict that came is over.
#[test]
fn a_verdict_in_time_ends_the_wait_for_it() {
    let live = QueueDrainState::LiveAutoDrain;
    let mut app = App::live(0, &[]);
    app.act(queue(vec![queued("one", 1, "old", false)], live));
    app.act(Action::Control(edit(1)));
    let ticket = app.asked();
    app.answer(ticket, Ok(accepted()));
    assert_eq!(app.act(verdict(true, "one")), edited());
    let [(wait, _)] = app.waits[..] else {
        panic!("{:?}", app.waits);
    };
    app.act(Action::Control(delete(2)));
    app.asked();
    assert_eq!(app.act(Action::Waited(wait)), []);
    assert_eq!(app.client.open().unwrap().attachment(), Some(1));
}

#[test]
fn a_cut_queued_message_is_read_whole_before_it_is_edited() {
    // An older host cuts it and does not say so.
    for plain in [false, true] {
        let mut app = App::default();
        app.plain = plain;
        edits_only_what_is_whole(on(app, &[]), !plain);
    }
}

fn edits_only_what_is_whole(mut app: App, says: bool) {
    let cut = || {
        queue(
            vec![queued("one", 1, "lo", says)],
            QueueDrainState::RestoredPaused,
        )
    };
    app.act(cut());
    assert!(app.client.open().unwrap().queue().unwrap().paused);
    let told = app.act(Action::Control(edit(1)));
    assert_eq!(
        told,
        failed(&edit(1), "only a part of the message is loaded")
    );

    app.act(Action::Control(Control::ReadQueued { id: "one".into() }));
    for (offset, text) in [(0, "lon"), (3, "g")] {
        let op = app.op();
        assert_eq!(
            (&op["op"], &op["offset"]),
            (&json!("queue_item_read"), &json!(offset))
        );
        let ticket = app.asked();
        let end = offset + text.len() as u64;
        let part = Answer::V14(AnswerV14::QueueItem {
            id: "one".into(),
            revision: 1,
            offset,
            end,
            text: text.into(),
            last: offset > 0,
        });
        app.answer(ticket, Ok(part));
    }
    // The host still sends the message cut.
    app.act(cut());
    let shown = |app: &App| app.client.open().unwrap().queue().unwrap().items.clone();
    assert_eq!(shown(&app), [queued("one", 1, "long", false)]);
    app.act(Action::Control(edit(1)));
    assert_eq!(app.op()["intent"]["kind"], "edit_queued");
    app.asked();
    // What was read is not the next revision's text.
    let next = vec![queued("one", 2, "lo", says)];
    app.act(queue(next, QueueDrainState::RestoredPaused));
    assert_eq!(shown(&app), [queued("one", 2, "lo", true)]);
}

#[test]
fn a_read_of_a_queued_message_ends_once_that_changed() {
    let cut = |revision| {
        let items = vec![queued("one", revision, "lo", true)];
        queue(items, QueueDrainState::LiveAutoDrain)
    };
    let part = |revision, last| {
        Ok(Answer::V14(AnswerV14::QueueItem {
            id: "one".into(),
            revision,
            offset: 0,
            end: 4,
            text: "long".into(),
            last,
        }))
    };
    let read = || Action::Control(Control::ReadQueued { id: "one".into() });
    // What comes of the first read, after another device changed the message.
    for late in [
        Err(NoAnswer::Outdated("changed".into())),
        Err(NoAnswer::Unknown("closed".into())),
        part(1, false),
        part(1, true),
    ] {
        let mut app = App::live(0, &[]);
        app.act(cut(1));
        app.act(read());
        let first = app.asked();
        // Nothing is read twice.
        assert_eq!(app.act(read()), []);
        app.quiet();

        app.act(cut(2));
        app.act(read());
        assert_eq!(app.op()["revision"], 2);
        let second = app.asked();
        assert_eq!(app.answer(first, late), []);
        app.quiet();
        app.answer(second, part(2, true));
        let shown = app.client.open().unwrap().queue().unwrap();
        assert_eq!(shown.items, [queued("one", 2, "long", false)]);
    }

    // One that failed can be asked for again.
    let mut app = App::live(0, &[]);
    app.act(cut(1));
    app.act(read());
    let ticket = app.asked();
    let read_one = Control::ReadQueued { id: "one".into() };
    let told = app.answer(ticket, Err(NoAnswer::Refused("busy".into())));
    assert_eq!(told, failed(&read_one, "busy"));
    app.act(read());
    app.asked();
}

#[test]
fn a_queued_read_whose_cursor_does_not_advance_fails_instead_of_looping() {
    let cut = || {
        queue(
            vec![queued("one", 1, "lo", true)],
            QueueDrainState::LiveAutoDrain,
        )
    };
    let read_one = Control::ReadQueued { id: "one".into() };
    let page = |offset, end, text: &str, last| {
        Ok(Answer::V14(AnswerV14::QueueItem {
            id: "one".into(),
            revision: 1,
            offset,
            end,
            text: text.into(),
            last,
        }))
    };
    // Stalled on the first page.
    let mut app = App::live(0, &[]);
    app.act(cut());
    app.act(Action::Control(read_one.clone()));
    let ticket = app.asked();
    assert_eq!(
        app.answer(ticket, page(0, 0, "", false)),
        unsure(&read_one, UNEXPECTED)
    );
    app.quiet();
    let shown = &app.client.open().unwrap().queue().unwrap().items;
    assert_eq!(*shown, [queued("one", 1, "lo", true)]);
    // It can be asked again cleanly after failing.
    app.act(Action::Control(read_one.clone()));
    app.asked();

    // Stalled, backwards, or mismatched offset on a later page.
    for bad in [
        page(3, 3, "", false),
        page(3, 2, "", false),
        page(0, 4, "long", false),
    ] {
        let mut app = App::live(0, &[]);
        app.act(cut());
        app.act(Action::Control(read_one.clone()));
        let first = app.asked();
        assert_eq!(app.answer(first, page(0, 3, "lon", false)), []);
        let second = app.asked();
        assert_eq!(app.answer(second, bad), unsure(&read_one, UNEXPECTED));
        app.quiet();
        let shown = &app.client.open().unwrap().queue().unwrap().items;
        assert_eq!(*shown, [queued("one", 1, "lo", true)]);
    }
}

#[test]
fn a_queued_read_rejects_mismatched_item_revision_or_byte_end() {
    let cut = || {
        queue(
            vec![queued("one", 1, "lo", true)],
            QueueDrainState::LiveAutoDrain,
        )
    };
    let read_one = Control::ReadQueued { id: "one".into() };
    let answer = |id: &str, revision, offset, end, text: &str, last| {
        Ok(Answer::V14(AnswerV14::QueueItem {
            id: id.into(),
            revision,
            offset,
            end,
            text: text.into(),
            last,
        }))
    };
    for bad in [
        answer("two", 1, 0, 3, "lon", false),
        answer("one", 2, 0, 3, "lon", false),
        answer("one", 1, 0, 2, "lon", false),
        answer("one", 1, 0, 4, "lon", false),
        answer("one", 1, 0, 9, "long", true),
    ] {
        let mut app = App::live(0, &[]);
        app.act(cut());
        app.act(Action::Control(read_one.clone()));
        let ticket = app.asked();
        assert_eq!(app.answer(ticket, bad), unsure(&read_one, UNEXPECTED));
        app.quiet();
        let shown = &app.client.open().unwrap().queue().unwrap().items;
        assert_eq!(*shown, [queued("one", 1, "lo", true)]);
    }

    // A `QueueItem` answer to a non-read control is rejected as unexpected.
    let mut app = App::live(0, &[]);
    app.act(Action::Control(Control::Stop));
    let ticket = app.asked();
    assert_eq!(
        app.answer(ticket, answer("one", 1, 0, 4, "long", true)),
        unsure(&Control::Stop, UNEXPECTED)
    );
}

#[test]
fn a_control_that_was_not_done_is_told_once_and_never_asked_again() {
    let mut app = App::live(0, &[]);
    app.act(Action::Control(Control::StopProcesses));
    let processes = json!({"kind": "stop_processes", "body": {"id": null, "interrupt": false}});
    assert_eq!(app.op()["intent"], processes);
    let ticket = app.asked();
    assert_eq!(app.answer(ticket, Ok(accepted())), []);
    app.act(Action::Control(Control::Stop));
    assert_eq!(app.op()["intent"], json!({"kind": "interrupt"}));
    let ticket = app.asked();
    let told = app.act(lost());
    let reason = "the connection ended before the host answered; it may be done";
    assert!(
        told.contains(&unsure(&Control::Stop, reason)[0]),
        "{told:?}"
    );
    assert_eq!(
        app.answer(ticket, Err(NoAnswer::Unknown("closed".into()))),
        []
    );
    let told = app.act(Action::Control(Control::Stop));
    assert_eq!(
        told,
        failed(&Control::Stop, "there is no connection to the host")
    );
    app.act(connected());
    app.asked();
    let told = app.act(Action::Control(Control::Stop));
    assert_eq!(told, failed(&Control::Stop, "the session is not loaded"));
}

#[test]
fn a_change_whose_verdict_can_no_longer_come_does_not_block_the_next() {
    let items = || vec![queued("one", 1, "old", false)];
    let mut app = App::live(0, &[]);
    app.act(queue(items(), QueueDrainState::LiveAutoDrain));
    app.act(Action::Control(edit(1)));
    let ticket = app.asked();
    app.answer(ticket, Ok(accepted()));
    let told = app.act(Action::Open("b".into()));
    // That session is not on the list, so the archived ones are read.
    let left = |control: &Control| {
        let unsure = unsure(control, LEFT)[0].clone();
        [Change::Open, unsure, Change::ArchivedList]
    };
    assert_eq!(told, left(&edit(1)));

    // Nor does a read go on.
    let mut app = App::live(0, &[]);
    let cut = vec![queued("one", 1, "lo", true)];
    app.act(queue(cut, QueueDrainState::LiveAutoDrain));
    let read = Control::ReadQueued { id: "one".into() };
    app.act(Action::Control(read.clone()));
    let ticket = app.asked();
    let told = app.act(Action::Open("b".into()));
    assert_eq!(told, left(&read));
    app.asked();
    app.answer(
        ticket,
        Ok(Answer::V14(AnswerV14::QueueItem {
            id: "one".into(),
            revision: 1,
            offset: 0,
            end: 3,
            text: "lon".into(),
            last: false,
        })),
    );
    app.quiet();
}

#[test]
fn the_host_tells_how_often_it_sent_all_of_a_session() {
    let status = |attachment, sent: u64| {
        let frame = json!({"frame": "attachment_status", "attachment": attachment,
            "request_id": 9, "states_replaced": 0, "events_dropped": 0, "deltas_evicted": 0,
            "patches_skipped": 0, "baselines_sent": sent, "seq_gaps": 0, "bytes_queued": 0,
            "queue_len": 0});
        Action::Frame(serde_json::from_value(frame).unwrap())
    };
    let refreshes = |app: &App| app.client.open().unwrap().refreshes();
    let mut app = App::live(0, &[]);
    let attachment = app.client.open().unwrap().attachment().unwrap();
    assert_eq!(refreshes(&app), None, "nobody asked");
    app.act(Action::Control(Control::ReadDelivery));
    assert_eq!(
        *app.op(),
        json!({"op": "attachment_status", "attachment": attachment})
    );
    let ticket = app.asked();
    let requested = Answer::V14(AnswerV14::AttachmentStatusRequested);
    assert_eq!(app.answer(ticket, Ok(requested)), []);
    assert_eq!(app.act(status(attachment, 2)), [Change::Load]);
    app.act(status(attachment + 1, 5));
    assert_eq!(refreshes(&app), Some(2), "of the open session");
    // The host counts anew for the next connection.
    app.act(lost());
    assert_eq!(refreshes(&app), None);
}

#[test]
fn a_session_is_renamed_and_archived_without_being_open() {
    let mut app = App::default();
    app.act(connected());
    let session = || "b".to_owned();
    let title = Some("New".to_owned());
    let rename = Control::Rename {
        session: session(),
        title,
    };
    app.act(Action::Control(rename.clone()));
    assert_eq!(
        *app.op(),
        json!({"op": "rename_session", "session": "b", "title": "New"})
    );
    let ticket = app.asked();
    let told = app.answer(ticket, Err(NoAnswer::Refused("too long".into())));
    let (session_open, reason) = (None, "too long".into());
    let failed = Change::Failed {
        session: session_open,
        control: rename,
        reason,
        known: true,
    };
    assert_eq!(told, [failed]);

    for archived in [true, false] {
        app.act(Action::Control(Control::Archive {
            session: session(),
            archived,
        }));
        let op = json!({"op": "archive_session", "session": "b", "archived": archived});
        assert_eq!(*app.op(), op);
        let ticket = app.asked();
        let updated = wire::Answer::ArchiveUpdated {
            session: session(),
            archived,
        };
        let told = app.answer(ticket, Ok(Answer::Wire(updated)));
        let left = Change::Archived { session: session() };
        assert_eq!(told, if archived { vec![left] } else { Vec::new() });
    }
}
