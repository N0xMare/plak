//! One client that watches the machines of a scripted host.

use serde_json::{Value, json};

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Change, Client, LinkEvent};

/// The host's clock is not this client's.
const HOST: u64 = (NOW + 500) * 1000;
const MISSING: NoAnswer = NoAnswer::Missing(String::new());

/// A client on a connected host, and what it asked last.
struct App {
    client: Client,
    now: u64,
    asked: Vec<(Ticket, String)>,
    waits: Vec<(Ticket, Duration)>,
}

impl App {
    fn new() -> Self {
        let mut app = Self {
            client: Client::default(),
            now: NOW,
            asked: Vec::new(),
            waits: Vec::new(),
        };
        app.act(Action::Link(LinkEvent::Connected(Vec::new())));
        app
    }

    fn watching(watch: Watch) -> Self {
        let mut app = Self::new();
        app.act(Action::Watch(Some(watch)));
        app
    }

    /// Whether `action` changed the readings.
    fn act(&mut self, action: Action) -> bool {
        let mut changed = false;
        for change in self.client.apply(action, self.now) {
            match change {
                Change::Call { ticket, call } => {
                    assert_eq!(call.method, "GET");
                    self.asked.push((ticket, call.path));
                }
                Change::Wait { ticket, time } => self.waits.push((ticket, time)),
                Change::Monitor => changed = true,
                _ => {}
            }
        }
        changed
    }

    /// What was asked since the last look.
    fn paths(&self) -> Vec<&str> {
        self.asked.iter().map(|(_, path)| path.as_str()).collect()
    }

    /// Answers the one call there is, for `path`.
    fn answer(&mut self, path: &str, value: Value) -> bool {
        let revision = None;
        self.end(path, Ok(Body { value, revision }))
    }

    fn fail(&mut self, path: &str, why: NoAnswer) -> bool {
        self.end(path, Err(why))
    }

    fn end(&mut self, path: &str, answer: Result<Body, NoAnswer>) -> bool {
        assert_eq!(self.paths(), [path]);
        let (ticket, _) = self.asked.remove(0);
        self.act(Action::Called { ticket, answer })
    }

    /// Lets the last wait pass, which is `seconds` long.
    fn wait(&mut self, seconds: u64) {
        let (ticket, time) = self.waits.pop().unwrap();
        assert_eq!(time, Duration::from_secs(seconds));
        self.now += seconds;
        self.act(Action::Waited(ticket));
    }

    fn get(&self, name: &str) -> &Monitored {
        self.client.monitor().get(name).unwrap()
    }

    fn cpu(&self, name: &str) -> Option<f32> {
        self.get(name).last.as_ref()?.readings.cpu_percent
    }
}

/// A live machine with readings taken `ago` seconds before the host answered.
fn machine(name: &str, cpu: impl Into<Value>, ago: u64) -> Value {
    let cpu = cpu.into();
    json!({"name": name, "runner_id": format!("id-{name}"), "online": true, "live": true,
        "working_sessions": 3, "readings": {"sampled_at": HOST - ago * 1000, "cpu_percent": cpu,
            "load": [1.5, 2.5, 3.5], "a_later_field": 1}})
}

fn offline(name: &str) -> Value {
    json!({"name": name, "runner_id": format!("id-{name}"), "online": false, "live": false,
        "working_sessions": 0, "readings": null})
}

fn detailed(name: &str, cpu: u64, ago: u64) -> Value {
    let mut machine = machine(name, cpu, ago);
    machine["detail"] = json!({"process_count": cpu, "history": []});
    machine
}

fn all(machines: &[Value]) -> Value {
    json!({"checked_at": HOST, "machines": machines})
}

/// What an older host tells.
fn status(name: &str, load: &Value) -> Value {
    json!({"checked_at": HOST, "runners": [{"name": name, "runner_id": format!("id-{name}"),
        "online": !load.is_null(), "channels": 0, "channel_cap": null, "load": load,
        "roots": null}]})
}

#[test]
fn it_asks_every_two_seconds_while_watched_and_never_twice_at_once() {
    let mut app = App::new();
    app.act(Action::Tick);
    assert!(app.paths().is_empty(), "nobody watches");
    app.act(Action::Watch(Some(Watch::All)));
    app.act(Action::Watch(Some(Watch::All)));
    assert!(app.answer("/api/machines", all(&[machine("mac", 4, 0)])));
    assert!(app.paths().is_empty(), "the two seconds are not over");
    app.wait(2);
    let (late, _) = app.asked[0].clone();
    // The answer takes longer than the wait.
    app.wait(2);
    assert_eq!(app.paths(), ["/api/machines"]);
    assert!(app.answer("/api/machines", all(&[machine("mac", 5, 0)])));
    assert_eq!(app.paths(), ["/api/machines"], "it is late, so at once");

    app.act(Action::Watch(None));
    let (ticket, _) = app.asked.remove(0);
    let body = Body {
        value: all(&[]),
        revision: None,
    };
    for ticket in [late, ticket] {
        let answer = Ok(body.clone());
        assert!(!app.act(Action::Called { ticket, answer }));
    }
    app.wait(2);
    assert!(app.paths().is_empty(), "nobody watches any more");
    assert_eq!(app.cpu("mac"), Some(5.0));
}

#[test]
fn it_asks_once_for_who_does_not_watch() {
    let mut app = App::new();
    app.act(Action::LoadMachines);
    app.fail("/api/machines", MISSING);
    app.answer("/api/runners/status", status("mac", &Value::Null));
    app.wait(10);
    assert!(app.paths().is_empty(), "nobody watches");
    // The connection takes the question with it.
    app.act(Action::LoadMachines);
    assert_eq!(app.paths(), ["/api/runners/status"], "at once");
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    app.asked.clear();
    app.act(Action::Link(LinkEvent::Connected(Vec::new())));
    app.answer("/api/machines", all(&[machine("mac", 4, 0)]));
    app.wait(10);
    assert!(app.paths().is_empty(), "nobody watches");
}

#[test]
fn it_asks_only_over_a_connection_and_at_once_after_a_new_one() {
    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("mac", 4, 0)]));
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    app.wait(2);
    assert_eq!(app.paths(), [""; 0]);
    assert_eq!(app.cpu("mac"), Some(4.0));
    app.act(Action::Link(LinkEvent::Connected(Vec::new())));
    assert_eq!(app.paths(), ["/api/machines"]);
}

#[test]
fn a_reading_the_machine_does_not_give_is_unknown() {
    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("mac", Value::Null, 0)]));
    let last = app.get("mac").last.as_ref().unwrap();
    let readings = &last.readings;
    assert_eq!((readings.cpu_percent, readings.memory_used), (None, None));
    assert!(readings.gpus.is_none() && readings.state.is_none());
    assert_eq!(last.load, [1.5, 2.5, 3.5]);
    assert_eq!(app.client.working_sessions(app.get("mac")), Some(3));
}

#[test]
fn an_offline_machine_keeps_its_readings_and_their_age() {
    let mut app = App::watching(Watch::All);
    // The first is live, so its clock is what is wrong.
    let mut idle = machine("tars1", 7, 40);
    idle["live"] = json!(false);
    let mut never = offline("tars2");
    never["online"] = json!(null);
    let first = [machine("mac", 4, 9000), idle.clone(), never];
    app.answer("/api/machines", all(&first));
    for name in ["mac", "tars1", "tars2"] {
        assert_eq!(app.get(name).age(app.now), None, "{name} is current");
    }
    app.wait(2);
    let gone = [offline("mac"), idle.clone(), offline("tars2")];
    assert!(app.answer("/api/machines", all(&gone)));
    assert_eq!(app.cpu("mac"), Some(4.0));
    assert_eq!(app.get("mac").age(app.now), Some(2));
    assert_eq!(app.get("tars2").age(app.now), None, "it never had any");
    app.wait(2);
    assert!(
        !app.answer("/api/machines", all(&gone)),
        "nothing to redraw"
    );
    assert_eq!(app.get("mac").age(app.now), Some(4));
    // The same report again, 90 and 91 seconds after it was taken.
    assert_eq!(app.get("tars1").age(NOW + 50), None);
    assert_eq!(app.get("tars1").age(NOW + 51), Some(91));

    app.wait(2);
    let back = [machine("mac", 8, 9000 - 60)];
    assert!(app.answer("/api/machines", all(&back)));
    assert_eq!(
        (app.cpu("mac"), app.get("mac").age(app.now)),
        (Some(8.0), None)
    );
    assert!(
        app.client.monitor().get("tars1").is_none(),
        "it was unpaired"
    );
}

#[test]
fn another_machine_under_the_same_name_starts_without_readings() {
    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("mac", 4, 0)]));
    app.wait(2);
    let mut other = offline("mac");
    other["runner_id"] = json!("other");
    app.answer("/api/machines", all(&[other]));
    assert!(app.get("mac").last.is_none());
}

#[test]
fn a_failed_read_says_why_and_keeps_what_was_read() {
    let mut app = App::watching(Watch::All);
    let failed = || NoAnswer::Unknown("timeout".into());
    assert!(app.fail("/api/machines", failed()));
    assert!(app.client.monitor().machines().is_none());
    app.wait(2);
    assert!(!app.fail("/api/machines", failed()), "it says so already");
    app.wait(2);
    let unchanged = all(&[machine("mac", 4, 0)]);
    assert!(app.answer("/api/machines", unchanged.clone()));
    assert_eq!(app.client.monitor().error(), None);
    app.wait(2);
    app.answer("/api/machines", json!({"machines": 1}));
    assert_eq!(app.client.monitor().error(), Some(UNREADABLE));
    assert_eq!(app.cpu("mac"), Some(4.0));
    app.wait(2);
    assert!(app.answer("/api/machines", unchanged), "the error is over");
}

#[test]
fn an_older_host_tells_less_until_it_is_updated() {
    let mut app = App::watching(Watch::All);
    let on = |name: &str, activity: &str| {
        let runner = json!({"name": "mac", "runner_id": format!("id-{name}")});
        json!({"runner": runner, "activity": activity})
    };
    assert!(app.fail("/api/machines", MISSING));
    assert!(app.client.monitor().older());
    let load = json!({"jobs": 2, "load1": 0.5, "mem_used": 3, "mem_total": null,
        "sampled_at": HOST - 100_000});
    assert!(app.answer("/api/runners/status", status("mac", &load)));
    let mac = app.get("mac");
    let last = mac.last.as_ref().unwrap();
    assert_eq!(last.load, [0.5]);
    let readings = &last.readings;
    let memory = (readings.memory_used, readings.memory_total);
    assert_eq!(memory, (Some(3), None));
    let jobs = (readings.jobs, last.background_jobs);
    assert_eq!(jobs, (None, Some(2)), "it does not count every command");
    assert_eq!(readings.cpu_percent, None);
    assert_eq!(mac.age(app.now), Some(100));

    // Its session list tells who works.
    assert_eq!(app.client.working_sessions(app.get("mac")), None);
    let rows = vec![
        row("a", on("mac", "busy")),
        row("b", on("mac", "idle")),
        row("c", on("tars1", "busy")),
    ];
    app.act(directory(true, rows));
    assert_eq!(app.client.working_sessions(app.get("mac")), Some(1));

    app.wait(10);
    assert!(!app.answer("/api/runners/status", status("mac", &load)));
    app.act(Action::Watch(Some(Watch::One("mac".into()))));
    app.answer("/api/runners/status", status("mac", &Value::Null));
    assert_eq!(app.get("mac").last.as_ref().unwrap().load, [0.5]);
    app.wait(10);
    assert_eq!(app.paths(), ["/api/runners/status"]);
    app.asked.clear();

    // An update of the host ends the connection.
    app.act(Action::Link(LinkEvent::Lost("cut".into())));
    app.act(Action::Link(LinkEvent::Connected(Vec::new())));
    assert!(app.client.monitor().older(), "not known to be over");
    assert!(app.answer("/api/machines", all(&[machine("mac", 4, 0)])));
    assert!(!app.client.monitor().older());
    app.wait(10);
    assert_eq!(app.paths(), ["/api/machines/mac"]);
}

#[test]
fn one_machine_keeps_its_detail_until_there_is_a_newer_one() {
    let detail = |app: &App| {
        let last = app.get("mac").last.as_ref().unwrap();
        let count = last.detail.as_ref().map(|detail| detail.process_count);
        (last.readings.cpu_percent, count.flatten())
    };
    let mut app = App::watching(Watch::All);
    let both = [machine("mac", 1, 9), machine("tars1", 1, 9)];
    app.answer("/api/machines", all(&both));
    app.act(Action::Watch(Some(Watch::One("mac".into()))));
    let one = "/api/machines/mac";
    // It is not live yet.
    app.answer(one, machine("mac", 2, 8));
    assert_eq!(detail(&app), (Some(2.0), None));
    app.wait(2);
    assert!(app.answer(one, detailed("mac", 3, 6)));
    assert_eq!(detail(&app), (Some(3.0), Some(3)));
    app.wait(2);
    assert!(!app.answer(one, machine("mac", 4, 4)));
    assert_eq!(detail(&app), (Some(3.0), Some(3)), "both of one moment");
    app.wait(2);
    assert!(app.answer(one, offline("mac")));
    assert_eq!(detail(&app), (Some(3.0), Some(3)));
    assert_eq!(app.get("mac").age(app.now), Some(4));
    assert_eq!(app.cpu("tars1"), Some(1.0), "the others stay");
    // A newer reading in the list does not go with an old detail.
    app.act(Action::Watch(Some(Watch::All)));
    app.answer("/api/machines", all(&[machine("mac", 5, 0)]));
    assert_eq!(detail(&app), (Some(5.0), None));
}

#[test]
fn a_minute_report_does_not_replace_later_live_readings() {
    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("mac", 4, 0)]));
    app.act(Action::Watch(None));
    app.now += 20;
    app.act(Action::Watch(Some(Watch::All)));
    let report = |cpu, age| {
        let mut idle = machine("mac", cpu, age);
        idle["live"] = json!(false);
        all(&[idle])
    };
    app.answer("/api/machines", report(9, 30));
    assert_eq!(app.cpu("mac"), Some(4.0), "taken 10 seconds before");
    app.wait(2);
    app.answer("/api/machines", report(7, 5));
    assert_eq!(app.cpu("mac"), Some(7.0));
    app.wait(2);
    app.now -= 3600;
    app.answer("/api/machines", all(&[machine("mac", 8, 0)]));
    assert_eq!(
        app.cpu("mac"),
        Some(8.0),
        "this client's clock was set back"
    );
}

#[test]
fn a_machine_that_the_host_no_longer_knows_leaves_the_list() {
    let mut app = App::watching(Watch::One("mac".into()));
    app.answer("/api/machines", all(&[machine("mac", 1, 0)]));
    app.wait(2);
    assert!(!app.fail("/api/machines/mac", MISSING));
    assert!(!app.client.monitor().older());
    assert!(app.answer("/api/machines", all(&[])));
    assert!(app.client.monitor().get("mac").is_none());
    app.wait(2);
    assert!(app.answer("/api/machines/mac", detailed("mac", 2, 0)));
    assert_eq!(app.cpu("mac"), Some(2.0), "it is paired again");
}

#[test]
fn processes_list_by_either_figure_with_the_unknown_last() {
    let process = |pid, cpu_percent, memory, plak| Process {
        pid,
        cpu_percent,
        memory,
        plak: bool::then(plak, Default::default),
        ..Process::default()
    };
    let processes = [
        process(1, None, Some(9), true),
        process(2, Some(0.0), None, false),
        process(3, Some(250.0), Some(1), true),
        process(5, Some(0.0), Some(4), false),
        process(4, Some(0.0), Some(4), false),
    ];
    let pids = |by, plak| -> Vec<_> {
        let listed = listed_processes(&processes, by, plak).into_iter();
        listed.map(|at| processes[at].pid).collect()
    };
    assert_eq!(pids(ProcessOrder::Cpu, false), [3, 4, 5, 2, 1]);
    assert_eq!(pids(ProcessOrder::Memory, false), [1, 4, 5, 3, 2]);
    assert_eq!(pids(ProcessOrder::Memory, true), [1, 3]);
}

#[test]
fn memory_is_tight_below_a_quarter() {
    assert!(tight(76, 100) && tight(120, 100));
    assert!(!tight(75, 100) && !tight(0, 0));
}

#[test]
fn direct_snapshots_merge_skip_host_detail_polls_and_fall_back_on_disconnect() {
    use plakd_wire_types::machines::{Detail, DirectSnapshot, Readings};

    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("tars1", 10, 0)]));
    assert_eq!(app.get("tars1").source, TelemetrySource::Host);
    assert_eq!(app.get("tars1").working_sessions, Some(3));

    // Focus tars1 and deliver a direct snapshot: merges runner_id/working_sessions
    // and switches source to Direct.
    app.act(Action::Watch(Some(Watch::One("tars1".into()))));
    app.asked.clear();
    let snap = DirectSnapshot {
        runner_id: "id-tars1".into(),
        live: true,
        readings: Readings {
            sampled_at: HOST + 5_000,
            cpu_percent: Some(42.5),
            memory_used: Some(40),
            memory_total: Some(100),
            swap_used: Some(2),
            swap_total: Some(16),
            ..Readings::default()
        },
        detail: Some(Detail {
            process_count: Some(18),
            ..Detail::default()
        }),
    };
    let changed = app.act(Action::DirectSnapshot {
        name: "tars1".into(),
        snapshot: Box::new(snap),
    });
    assert!(changed);
    let tars1 = app.get("tars1");
    assert_eq!(tars1.source, TelemetrySource::Direct);
    assert_eq!(tars1.online, Some(true));
    assert_eq!(tars1.working_sessions, Some(3));
    assert_eq!(app.cpu("tars1"), Some(42.5));
    assert_eq!(
        tars1
            .last
            .as_ref()
            .and_then(|l| l.detail.as_ref())
            .and_then(|d| d.process_count),
        Some(18)
    );

    // While direct telemetry is live on the focused machine, host detail polling is suppressed.
    app.wait(2);
    assert!(
        app.paths().is_empty(),
        "expected zero host polls while direct is live, got {:?}",
        app.paths()
    );

    // Disconnect direct link -> falls back to Host and immediately resumes `/api/machines/tars1`.
    let changed = app.act(Action::DirectDisconnected {
        runner_id: "id-tars1".into(),
        name: "tars1".into(),
    });
    assert!(changed);
    assert_eq!(app.get("tars1").source, TelemetrySource::Host);
    assert_eq!(app.paths(), ["/api/machines/tars1"]);
}

#[test]
fn direct_identity_stale_samples_host_offline_and_stall_expiry_behave_safely() {
    use plakd_wire_types::machines::{Detail, DirectSnapshot, Readings};

    let mut app = App::watching(Watch::All);
    app.answer("/api/machines", all(&[machine("tars1", 10, 0)]));

    // 1. Different runner_id claiming the same name MUST NOT hijack host-paired tars1.
    let impostor = DirectSnapshot {
        runner_id: "id-impostor".into(),
        live: true,
        readings: Readings {
            sampled_at: HOST + 20_000,
            cpu_percent: Some(99.0),
            ..Readings::default()
        },
        detail: None,
    };
    assert!(!app.act(Action::DirectSnapshot {
        name: "tars1".into(),
        snapshot: Box::new(impostor),
    }));
    assert_eq!(app.get("tars1").runner_id, "id-tars1");
    assert_eq!(app.get("tars1").source, TelemetrySource::Host);
    assert_eq!(app.cpu("tars1"), Some(10.0));

    // 2. Valid runner_id under a different local alias STILL merges and disconnects by runner_id!
    app.act(Action::Watch(Some(Watch::One("tars1".into()))));
    app.asked.clear();
    let valid_detail = DirectSnapshot {
        runner_id: "id-tars1".into(),
        live: true,
        readings: Readings {
            sampled_at: HOST + 20_000,
            cpu_percent: Some(55.0),
            ..Readings::default()
        },
        detail: Some(Detail {
            process_count: Some(12),
            ..Detail::default()
        }),
    };
    assert!(app.act(Action::DirectSnapshot {
        name: "my-alias".into(),
        snapshot: Box::new(valid_detail),
    }));
    assert_eq!(app.get("tars1").source, TelemetrySource::Direct);
    assert_eq!(app.cpu("tars1"), Some(55.0));

    // 3. Stale/older direct snapshot is dropped and does not regress CPU or mix detail.
    let older = DirectSnapshot {
        runner_id: "id-tars1".into(),
        live: true,
        readings: Readings {
            sampled_at: HOST + 10_000,
            cpu_percent: Some(1.0),
            ..Readings::default()
        },
        detail: None,
    };
    assert!(!app.act(Action::DirectSnapshot {
        name: "my-alias".into(),
        snapshot: Box::new(older),
    }));
    assert_eq!(app.cpu("tars1"), Some(55.0));

    // 4. Host reporting offline is NEVER overridden by direct reachability.
    app.act(Action::Watch(Some(Watch::All)));
    let mut offline = machine("tars1", 10, 0);
    offline["online"] = json!(false);
    app.answer("/api/machines", all(&[offline]));
    assert_eq!(app.get("tars1").online, Some(false));

    // 5. Silent stall expires after DIRECT_STALE (10s) and resumes `/api/machines/tars1`.
    app.act(Action::Watch(Some(Watch::One("tars1".into()))));
    app.asked.clear();
    // Advance clock past DIRECT_STALE (10s) via 2s live ticks without calling DirectDisconnected.
    for _ in 0..6 {
        app.wait(2);
    }
    assert_eq!(app.get("tars1").source, TelemetrySource::Host);
    assert_eq!(app.paths(), ["/api/machines/tars1"]);
}
