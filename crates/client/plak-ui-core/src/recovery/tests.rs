use serde_json::{Value, json};

use super::*;
use crate::open::tests::{App, accepted, attached, connected, item, lost, page};
use crate::tests::{directory, row};
use crate::{Action, Change, Load};

/// The attention of a session that needs a recovery since `since`.
fn cut_short(since: u64) -> Value {
    json!({"attention": [{"reason": "recovery_required", "since": since}]})
}

/// The host lists the open session with `changes`. The wait before the user
/// is told of it is not of interest.
fn list(app: &mut App, changes: Value) -> Vec<Change> {
    let told = app.act(directory(false, vec![row("a", changes)]));
    app.waits.retain(|(_, time)| *time == PATIENCE);
    told
}

/// The open session needs a recovery.
fn needing() -> App {
    let mut app = App::live(0, &[]);
    let told = list(&mut app, cut_short(5));
    assert_eq!(told, [Change::Sessions, Change::Recovery]);
    app
}

fn failed(problem: &str) -> Recovery {
    let problem = Some(problem.into());
    Recovery::Needed { problem }
}

fn unsure(reason: &str) -> Recovery {
    let reason = reason.into();
    Recovery::Unsure { reason }
}

const NEEDED: Option<Recovery> = Some(Recovery::Needed { problem: None });

#[test]
fn only_a_session_whose_last_turn_is_in_doubt_offers_a_recovery() {
    let mut app = App::live(0, &[]);
    let limit = json!({"reason": "usage_limit", "account": "claude/one", "since": 1});
    let doubt = json!({"reason": "recovery_required", "since": 5});
    // Its transcript shows no end of a turn: the list alone tells.
    for (changes, offered) in [
        (cut_short(5), NEEDED),
        (json!({}), None),
        (json!({"activity": "stopped"}), None),
        (json!({"attention": [limit]}), None),
        (json!({"attention": [limit, doubt]}), NEEDED),
    ] {
        list(&mut app, changes.clone());
        assert_eq!(app.client.recovery(), offered, "{changes}");
        app.act(Action::Recover);
        assert_eq!(app.asked.len(), usize::from(offered.is_some()), "{changes}");
        if offered.is_some() {
            let ticket = app.asked();
            app.answer(ticket, Err(NoAnswer::Refused("busy".into())));
        }
    }

    // One that works, or that is off the list, has nothing to recover.
    app.turn(1, "next", true);
    assert_eq!(app.client.recovery(), None);
    app.act(Action::Recover);
    app.quiet();
    app.turn(1, "next", false);
    assert_eq!(app.client.recovery(), NEEDED);
    app.act(directory(true, Vec::new()));
    assert_eq!(app.client.recovery(), None);
    let archived = app.asked();
    let mut gone = row("a", cut_short(5));
    gone.archived = true;
    let rows = vec![gone];
    let answer = Answer::V14(plakd_wire_types::v14::AnswerV14::Sessions { rows });
    app.answer(archived, Ok(answer));
    assert!(app.client.session("a").unwrap().row.archived);
    assert_eq!(app.client.recovery(), None);
    app.act(Action::Recover);
    app.quiet();
}

#[test]
fn a_recovery_is_asked_for_once_until_the_list_shows_its_end() {
    let mut app = needing();
    assert_eq!(app.act(Action::Recover), [Change::Recovery]);
    assert_eq!(app.op()["intent"], json!({"kind": "recover"}));
    assert_eq!(app.op()["attachment"], 1);
    let ticket = app.asked();
    assert_eq!(app.act(Action::Recover), []);
    app.quiet();

    // The answer alone does not end it, and the list can take its time.
    assert_eq!(app.answer(ticket, Ok(accepted())), []);
    assert_eq!(app.client.recovery(), Some(Recovery::UnderWay));
    app.act(Action::Recover);
    assert_eq!(app.asked.len(), 0);
    let told = list(&mut app, json!({}));
    assert_eq!(told, [Change::Sessions, Change::Recovery]);
    assert_eq!(app.client.recovery(), None);
    let (wait, time) = app.waits.remove(0);
    assert_eq!(time, PATIENCE);
    assert_eq!(app.act(Action::Waited(wait)), []);

    // The next turn that is cut short starts anew.
    list(&mut app, cut_short(9));
    assert_eq!(app.client.recovery(), NEEDED);
    app.act(Action::Recover);
    app.asked();
}

#[test]
fn a_recovery_that_changes_nothing_says_so_and_can_be_asked_for_again() {
    let mut app = needing();
    app.act(Action::Recover);
    let ticket = app.asked();
    app.answer(ticket, Ok(accepted()));
    let (wait, _) = app.waits.remove(0);
    assert_eq!(app.act(Action::Waited(wait)), [Change::Recovery]);
    assert_eq!(app.client.recovery(), Some(Recovery::Unfinished));
    assert_eq!(app.act(Action::Recover), [Change::Recovery]);
    assert_eq!(app.client.recovery(), Some(Recovery::UnderWay));
    let ticket = app.asked();
    app.answer(ticket, Ok(accepted()));
    let (wait, _) = app.waits.remove(0);
    app.act(Action::Waited(wait));

    // The next message ends the need, and what was said is not about another.
    list(&mut app, json!({}));
    assert_eq!(app.client.recovery(), None);
    list(&mut app, cut_short(9));
    assert_eq!(app.client.recovery(), NEEDED);
}

/// The list can end one cut and show the next before the first one's answer
/// or timer comes. Neither is about the next one.
#[test]
fn a_second_cut_is_not_taken_for_the_first() {
    for clears in [true, false] {
        for taken in [true, false] {
            let mut app = needing();
            app.act(Action::Recover);
            let first = app.asked();
            if taken {
                app.answer(first, Ok(accepted()));
            }
            if clears {
                list(&mut app, json!({}));
            }
            list(&mut app, cut_short(9));
            assert_eq!(app.client.recovery(), NEEDED, "{clears} {taken}");
            app.act(Action::Recover);
            let second = app.asked();

            if taken {
                let (wait, _) = app.waits.remove(0);
                app.act(Action::Waited(wait));
            } else {
                app.answer(first, Err(NoAnswer::Refused("refused".into())));
            }
            let under_way = Some(Recovery::UnderWay);
            assert_eq!(app.client.recovery(), under_way, "{clears} {taken}");
            assert_eq!(app.waits, []);
            app.answer(second, Ok(accepted()));
            assert_eq!(app.waits.len(), 1);
        }
    }
}

#[test]
fn a_session_whose_clone_failed_offers_no_recovery() {
    // The host lists it as one that needs a recovery, and refuses any.
    for (state, offered) in [("failed", None), ("done", NEEDED)] {
        let clone = json!({"kind": "tool", "call_id": "c", "name": "clone_repository",
            "activity_kind": "tool", "state": state, "subject": "https://example.com/plak",
            "detail": "no access"});
        let mut app = App::live(0, &[item(1, serde_json::from_value(clone).unwrap())]);
        list(&mut app, cut_short(5));
        assert_eq!(app.client.recovery(), offered, "{state}");
    }
}

#[test]
fn a_refused_recovery_failed_and_one_without_an_answer_may_be_done() {
    let refused = NoAnswer::Refused("session_unavailable (detail=…)".into());
    let empty_refusal = NoAnswer::Refused(String::new());
    let blank_refusal = NoAnswer::Refused("   ".into());
    let unknown = NoAnswer::Unknown("timed out waiting for the answer".into());
    for (answer, told) in [
        (Err(refused), failed("session_unavailable (detail=…)")),
        (Err(empty_refusal), failed("the host refused")),
        (Err(blank_refusal), failed("the host refused")),
        (Err(unknown), unsure("timed out waiting for the answer")),
        (Ok(attached(1)), unsure(UNEXPECTED)),
    ] {
        let mut app = needing();
        app.act(Action::Recover);
        let ticket = app.asked();
        assert_eq!(app.answer(ticket, answer), [Change::Recovery]);
        assert_eq!(app.client.recovery(), Some(told));
        app.quiet();
        // It is asked for again only when the user wants it.
        app.act(Action::Recover);
        assert_eq!(app.client.recovery(), Some(Recovery::UnderWay));
        app.asked();
    }
}

#[test]
fn without_the_host_nothing_is_asked_for_and_the_next_list_tells() {
    for done in [false, true] {
        let mut app = needing();
        app.act(Action::Recover);
        let ticket = app.asked();
        app.act(lost());
        let ended = Some(unsure("the connection ended before the host answered"));
        assert_eq!(app.client.recovery(), ended);
        app.act(Action::Recover);
        app.quiet();

        // An answer of the old connection is for nothing that still waits.
        app.answer(ticket, Ok(accepted()));
        app.act(connected());
        let changes = if done { json!({}) } else { cut_short(5) };
        app.act(directory(true, vec![row("a", changes)]));
        let attach = app.asked();
        app.answer(attach, Ok(attached(2)));
        app.act(page(2, 1, 0, &[]));
        assert_eq!(*app.client.open().unwrap().load(), Load::Live);
        let expected = ended.filter(|_| !done);
        assert_eq!(app.client.recovery(), expected);
        app.act(Action::Recover);
        assert_eq!(app.asked.len(), usize::from(!done));
    }
}

#[test]
fn a_recovery_by_another_device_ends_what_this_one_said() {
    let mut app = needing();
    app.act(Action::Recover);
    let ticket = app.asked();
    // The host finds nothing left to do for the later one.
    app.answer(ticket, Err(NoAnswer::Refused("refused".into())));
    let told = list(&mut app, json!({}));
    assert_eq!(told, [Change::Sessions, Change::Recovery]);
    assert_eq!(app.client.recovery(), None);
    app.act(Action::Recover);
    app.quiet();
    list(&mut app, cut_short(9));
    assert_eq!(app.client.recovery(), NEEDED);

    // Another session does not take over what was asked for this one.
    app.act(Action::Recover);
    app.asked();
    app.act(directory(false, vec![row("b", cut_short(9))]));
    app.act(Action::Open("b".into()));
    // Until its first page, it can be one whose clone failed.
    assert_eq!(app.client.recovery(), None);
    let attach = app.asked();
    app.answer(attach, Ok(attached(2)));
    app.act(page(2, 1, 0, &[]));
    assert_eq!(app.client.recovery(), NEEDED);
}
