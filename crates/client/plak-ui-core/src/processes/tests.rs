//! The processes of one session over a scripted host.

use serde_json::Value;

use super::*;
use crate::agents::tests::App;
use crate::{Action, LinkEvent};

/// Answers the one read asked for.
fn answer(app: &mut App, value: Value) -> Vec<Change> {
    assert_eq!(app.calls.len(), 1, "{:?}", app.calls);
    let (ticket, _) = app.calls.remove(0);
    let revision = None;
    app.act(Action::Called {
        ticket,
        answer: Ok(Body { value, revision }),
    })
}

fn wait(app: &mut App) {
    assert_eq!(app.waits.len(), 1);
    let (ticket, time) = app.waits.remove(0);
    assert_eq!(time, PAUSE);
    app.act(Action::Waited(ticket));
}

fn quiet(app: &App) {
    assert!(app.calls.is_empty() && app.waits.is_empty());
}

fn process(id: &str, started: u64, elapsed_ms: u64, status: &Value) -> Value {
    json!({"id": id, "command": "just fast", "owner": "root", "started_at": started,
        "elapsed_ms": elapsed_ms, "status": status, "output": ""})
}

#[test]
fn processes_are_read_again_and_again_only_while_looked_at_on_a_connection() {
    let mut app = App::live();
    quiet(&app);
    app.act(Action::WatchProcesses(true));
    let call = Call::post("/api/sessions/a/processes", json!({}));
    assert_eq!(app.calls[0].1, call);
    app.act(Action::WatchProcesses(true));
    assert_eq!(
        answer(&mut app, json!({"processes": []})),
        [Change::Processes]
    );
    wait(&mut app);
    answer(&mut app, json!({"processes": []}));

    // Looked away and back: at once, and the old wait is for nobody.
    app.act(Action::WatchProcesses(false));
    let (old, _) = app.waits.remove(0);
    app.act(Action::Waited(old));
    quiet(&app);
    app.act(Action::WatchProcesses(true));
    app.act(Action::WatchProcesses(false));
    answer(&mut app, json!({"processes": []}));
    quiet(&app);

    // Without a connection a read would fail each time.
    app.act(Action::WatchProcesses(true));
    answer(&mut app, json!({"processes": []}));
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    wait(&mut app);
    quiet(&app);
    app.connect();
    answer(&mut app, json!({"processes": []}));

    app.waits.clear();
    app.act(Action::Open("b".into()));
    quiet(&app);
    assert!(app.client.processes().value().is_none());
}

#[test]
fn running_processes_keep_their_places_and_the_last_to_end_leads_the_rest() {
    let mut app = App::live();
    app.act(Action::WatchProcesses(true));
    answer(
        &mut app,
        json!({"processes": [
            process("late", 50, 1000, &json!("running")),
            // It started first and ended last.
            process("long", 10, 60_000, &json!({"exited": 0})),
            process("early", 20, 1000, &json!("stopping")),
            process("short", 40, 5000, &json!("outcome_unknown")),
        ]}),
    );
    let list = app.client.processes().value().unwrap();
    let ids = |list: &[ProcessView]| list.iter().map(|held| held.id.clone()).collect::<Vec<_>>();
    assert_eq!(ids(&list.running), ["early", "late"]);
    assert_eq!(ids(&list.finished), ["long", "short"]);
}

#[test]
fn huge_process_timestamps_do_not_overflow() {
    let mut app = App::live();
    app.act(Action::WatchProcesses(true));
    answer(
        &mut app,
        json!({"processes": [
            process("normal", 10, 5000, &json!({"exited": 0})),
            process("max", u64::MAX, u64::MAX, &json!({"exited": 0})),
            process("near", u64::MAX / 1000 + 1, 1, &json!({"exited": 0})),
        ]}),
    );
    let list = app.client.processes().value().unwrap();
    let ids: Vec<_> = list.finished.iter().map(|held| &*held.id).collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids.last(), Some(&"normal"));
}

#[test]
fn a_process_is_stopping_from_the_press_until_the_host_says_more() {
    let mut app = App::live();
    app.act(Action::WatchProcesses(true));
    let runs = || json!({"processes": [process("p1", 10, 1000, &json!("running"))]});
    answer(&mut app, runs());
    let stop = |id: &str, owner: &str| {
        Action::Control(Control::StopProcess {
            id: id.into(),
            owner: owner.into(),
        })
    };
    assert_eq!(app.act(stop("p1", "root")), [Change::Processes]);
    let body = json!({"id": "p1", "interrupt": false});
    assert_eq!(*app.body("stop_processes"), body);
    app.accept("stop_processes");
    wait(&mut app);
    // This read left before the stop arrived.
    answer(&mut app, runs());
    assert!(app.client.stopping("p1"));
    wait(&mut app);
    answer(
        &mut app,
        json!({"processes": [process("p1", 10, 1000, &json!("stopped"))]}),
    );
    assert!(!app.client.stopping("p1"));

    // One of a sub-agent is stopped by the agent's name.
    app.act(stop("p1", "c1"));
    let body = json!({"agent_id": "c1", "id": "p1"});
    assert_eq!(*app.body("stop_topology_node_processes"), body);
    app.act(stop("p2", "c1"));
    assert!(app.client.stopping("p1") && app.client.stopping("p2"));
    // Nobody knows whether these arrived: each can be pressed again.
    let changes = app.act(Action::Link(LinkEvent::Lost("cut".into())));
    assert!(changes.contains(&Change::Processes), "{changes:?}");
    assert!(!app.client.stopping("p1") && !app.client.stopping("p2"));
}
