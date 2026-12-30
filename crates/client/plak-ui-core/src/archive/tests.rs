use plakd_wire_types::v14::SessionRow;
use plakd_wire_types::wire::Answer as Shared;
use serde_json::{Value, json};

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Client, Control, LinkEvent, Load};

/// A connected client whose list has the idle session `a`.
fn client() -> Client {
    let mut client = Client::default();
    let changes = client.apply(Action::Link(LinkEvent::Connected(Vec::new())), NOW);
    let extensions = asked(&changes)[0].0;
    answer(
        &mut client,
        extensions,
        Shared::Accepted { duplicate: false },
    );
    client.apply(directory(true, vec![row("a", json!({}))]), NOW);
    client
}

fn asked(changes: &[Change]) -> Vec<(Ticket, Value)> {
    let requests = changes.iter().filter_map(|change| match change {
        Change::Request { ticket, op, .. } => Some((*ticket, serde_json::to_value(op).unwrap())),
        _ => None,
    });
    requests.collect()
}

fn answered(client: &mut Client, ticket: Ticket, answer: Answer) -> Vec<Change> {
    let (id, answer) = (None, Ok(answer));
    client.apply(Action::Answered { ticket, id, answer }, NOW)
}

fn answer(client: &mut Client, ticket: Ticket, answer: Shared) -> Vec<Change> {
    answered(client, ticket, Answer::Wire(answer))
}

/// Archives `a`; the call for its processes, and the wait for them.
fn archive(client: &mut Client) -> (Ticket, Ticket) {
    let changes = client.apply(Action::Archive("a".into()), NOW);
    let [
        Change::Call { ticket, call },
        Change::Wait { ticket: wait, time },
    ] = &changes[..]
    else {
        panic!("{changes:?}");
    };
    assert_eq!(
        (call.method, &*call.path),
        ("POST", "/api/sessions/a/processes")
    );
    assert_eq!((&call.body, *time), (&Some(json!({})), PATIENCE));
    (*ticket, *wait)
}

/// The processes of a session, by their states.
fn processes(states: &[Value]) -> Body {
    let all = states.iter().map(|status| {
        json!({"id": "p1", "owner": "root", "command": "make", "status": status,
            "started_at": NOW, "elapsed_ms": 5, "output": ""})
    });
    Body {
        value: json!({"processes": all.collect::<Vec<_>>()}),
        revision: None,
    }
}

fn told(client: &mut Client, ticket: Ticket, answer: Result<Body, NoAnswer>) -> Vec<Change> {
    client.apply(Action::Called { ticket, answer }, NOW)
}

const ARCHIVE: &str = r#"{"op":"archive_session","session":"a","archived":true}"#;

fn archives(changes: &[Change]) -> Ticket {
    let asked = asked(changes);
    assert_eq!((changes.len(), asked.len()), (1, 1), "{changes:?}");
    assert_eq!(asked[0].1, serde_json::from_str::<Value>(ARCHIVE).unwrap());
    asked[0].0
}

fn still_runs(known: bool) -> Vec<Change> {
    let session = "a".into();
    vec![Change::StillRuns { session, known }]
}

#[test]
fn a_session_in_which_nothing_runs_is_archived_at_once_and_that_is_told() {
    for states in [vec![], vec![json!("stopped"), json!({"exited": 0})]] {
        let mut client = client();
        let (call, wait) = archive(&mut client);
        // A second press asks for nothing more.
        assert_eq!(client.apply(Action::Archive("a".into()), NOW), []);
        let request = archives(&told(&mut client, call, Ok(processes(&states))));
        assert_eq!(client.apply(Action::Waited(wait), NOW), []);
        let (session, archived) = ("a".to_owned(), true);
        let done = Shared::ArchiveUpdated { session, archived };
        let session = "a".into();
        assert_eq!(
            answer(&mut client, request, done),
            [Change::Archived { session }]
        );
    }
}

#[test]
fn a_session_in_which_something_runs_stays_until_the_user_decides() {
    let mut client = client();
    for status in ["running", "stopping"] {
        let (call, wait) = archive(&mut client);
        let states = Ok(processes(&[json!({"exited": 1}), json!(status)]));
        assert_eq!(told(&mut client, call, states), still_runs(true));
        assert_eq!(client.apply(Action::Waited(wait), NOW), []);
    }

    // A turn that starts while the machine is asked.
    let (call, _) = archive(&mut client);
    let busy = row("a", json!({"activity": "busy"}));
    client.apply(directory(false, vec![busy]), NOW);
    assert_eq!(
        told(&mut client, call, Ok(processes(&[]))),
        still_runs(true)
    );

    // The list alone tells of it, and the user archives it anyway.
    let ask = Action::Archive("a".into());
    assert_eq!(client.apply(ask, NOW), still_runs(true));
    let (session, archived) = ("a".into(), true);
    let anyway = Action::Control(Control::Archive { session, archived });
    archives(&client.apply(anyway, NOW));
}

#[test]
fn a_session_whose_machine_does_not_name_its_processes_stays_until_the_user_decides() {
    let mut client = client();
    let strange = Body {
        value: json!({"processes": [{"status": "paused"}]}),
        revision: None,
    };
    let offline = Err(NoAnswer::Unknown("runner unavailable".into()));
    for answer in [offline, Ok(strange)] {
        let (call, _) = archive(&mut client);
        assert_eq!(told(&mut client, call, answer), still_runs(false));
    }

    let (call, wait) = archive(&mut client);
    let changes = client.apply(Action::Waited(wait), NOW);
    assert_eq!(changes, still_runs(false));
    // Its answer comes too late to matter.
    let late = Ok(processes(&[json!("running")]));
    assert_eq!(told(&mut client, call, late), []);

    let (call, _) = archive(&mut client);
    client.apply(Action::Link(LinkEvent::Lost("cut".into())), NOW);
    let changes = told(&mut client, call, Ok(processes(&[])));
    assert!(
        matches!(&changes[..], [Change::Failed { .. }]),
        "{changes:?}"
    );
}

/// The IDs of the archived sessions.
fn archived(client: &Client) -> Option<Vec<&str>> {
    let held = client.archived().value()?.iter();
    Some(held.map(|session| &*session.row.session).collect())
}

fn list(client: &mut Client, ticket: Ticket, rows: Vec<SessionRow>) -> Vec<Change> {
    answered(client, ticket, Answer::V14(AnswerV14::Sessions { rows }))
}

/// The one request in `changes`, which reads the archived sessions.
fn reads(changes: &[Change]) -> Ticket {
    let asked = asked(changes);
    assert_eq!(asked.len(), 1, "{changes:?}");
    assert_eq!(
        asked[0].1,
        json!({"op": "list_sessions", "include_archived": true})
    );
    assert!(changes.contains(&Change::ArchivedList));
    asked[0].0
}

fn off(session: &str) -> SessionRow {
    row(session, json!({"archived": true}))
}

#[test]
fn the_archived_sessions_follow_the_list_once_they_were_read() {
    let mut client = client();
    let snapshot = || directory(true, vec![row("a", json!({}))]);
    assert_eq!(client.apply(snapshot(), NOW), [], "nobody asked for them");
    let read = reads(&client.apply(Action::LoadArchived, NOW));
    assert_eq!(archived(&client), None);
    let rows = vec![off("new"), row("a", json!({})), off("old")];
    assert_eq!(list(&mut client, read, rows), [Change::ArchivedList]);
    assert_eq!(archived(&client), Some(vec!["new", "old"]));

    // Any device put one back.
    let back = directory(false, vec![row("new", json!({}))]);
    let changes = client.apply(back, NOW);
    assert_eq!(changes, [Change::ArchivedList, Change::Sessions]);
    assert_eq!(archived(&client), Some(vec!["old"]));

    // Any device took one off: the host sends all of the list. What was read
    // stays meanwhile, and after a read that failed.
    let read = reads(&client.apply(snapshot(), NOW));
    let (id, answer) = (None, Err(NoAnswer::Unknown("cut".into())));
    let ticket = read;
    client.apply(Action::Answered { ticket, id, answer }, NOW);
    assert_eq!(client.archived().error(), Some("cut"));
    assert_eq!(archived(&client), Some(vec!["old"]));
    reads(&client.apply(snapshot(), NOW));
}

#[test]
fn an_archived_session_can_be_opened_and_is_known_as_one() {
    let mut client = client();
    let read = reads(&client.apply(Action::Open("z".into()), NOW));
    let changes = list(&mut client, read, vec![off("z")]);
    let node = json!({"tree_id": "z", "agent_id": "z"});
    assert_eq!(asked(&changes)[0].1, json!({"op": "attach", "node": node}));
    assert_eq!(*client.open().unwrap().load(), Load::Loading);
    assert!(client.session("z").unwrap().row.archived);
    assert!(!client.session("a").unwrap().row.archived);
    assert_eq!(client.session("b"), None);
    // One that exists nowhere is known as such, also while all is read again.
    client.apply(Action::Open("b".into()), NOW);
    let missing = |client: &Client| *client.open().unwrap().load() == Load::Missing;
    assert!(missing(&client));
    let read = reads(&client.apply(directory(true, vec![row("a", json!({}))]), NOW));
    assert!(missing(&client));
    list(&mut client, read, vec![off("z")]);
    assert!(missing(&client));
}
