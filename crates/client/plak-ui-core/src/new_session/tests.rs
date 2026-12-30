use plakd_wire_types::v14::OpV14;
use serde_json::json;

mod projects;

use super::*;
use crate::tests::{NOW, directory, row};
use crate::{Action, Change, Client, FolderAction, LinkEvent, Load, SendState};

fn runner(name: &str, recent: &[(&str, u64)]) -> Value {
    let recent = recent.iter();
    let recent = recent.map(|(path, at)| json!({"path": path, "updated_at": at}));
    json!({"runner": {"name": name, "runner_id": format!("{name}-id")}, "aliases": [],
        "status": {"status": "ready"}, "checked_at": null, "blocked_since": null,
        "roots": ["/work"], "default_workspace": "/work",
        "recent_workspaces": recent.collect::<Vec<_>>(),
        "discovered_workspaces": [], "discovery_truncated": false})
}

fn profile(id: &str, template: &str, kinds: &[&str]) -> Value {
    json!({"id": id, "differences": [], "aliases": [], "cards": [], "account_kinds": kinds,
        "root": {"label": template, "template": template, "account": kinds[0], "model": "m",
            "effort": "high", "service_tier": null, "depth": 0}})
}

fn template(name: &str, runner: Option<&str>) -> Value {
    let mut row = json!({"name": name, "account": "claude", "model": "m", "effort": null,
        "composition": "direct", "service_tier": null, "readiness": {"state": "ready"}});
    if let Some(runner) = runner {
        row["runner"] = json!(runner);
    }
    row
}

/// Two machines with a folder `plak`, last used on `mac`.
fn options() -> Value {
    json!({
        "runners": [
            runner("tars1", &[("/work/plak", 50), ("/work/web", 40)]),
            runner("mac", &[("/Users/me/plak", 60)]),
            runner("tars3", &[("/work/other", 10)]),
        ],
        "models": {"accounts": []},
        "profiles": {"rows": [profile("alone", "solo", &["claude"]),
            profile("team", "lead", &["claude", "codex"])],
            "current": "team", "diagnostics": []},
        "templates": [template("solo", Some("tars3")), template("lead", None)],
        "workspace": null,
        "accounts": [
            {"kind": "claude", "rows": [{"account": "claude/one", "ready": true},
                {"account": "claude", "ready": true}, {"account": "claude/two", "ready": true},
                {"account": "claude/out", "ready": false}]},
            {"kind": "codex", "rows": [{"account": "codex/a", "ready": true}]},
            {"kind": "grok", "rows": [{"account": "grok", "ready": true}]},
        ],
    })
}

fn accepted(client: &mut Client, ticket: Ticket) -> Vec<Change> {
    let answer = Ok(Answer::Wire(wire::Answer::Accepted { duplicate: false }));
    answer_with(client, ticket, answer)
}

fn answer_with(
    client: &mut Client,
    ticket: Ticket,
    answer: Result<Answer, NoAnswer>,
) -> Vec<Change> {
    let id = Some(1);
    client.apply(Action::Answered { ticket, id, answer }, NOW)
}

fn requests(changes: &[Change]) -> Vec<(Ticket, v14::Op)> {
    let request = |change: &Change| match change {
        Change::Request { ticket, op, .. } => Some((*ticket, op.clone())),
        _ => None,
    };
    changes.iter().filter_map(request).collect()
}

fn calls(changes: &[Change]) -> Vec<(Ticket, Call)> {
    let call = |change: &Change| match change {
        Change::Call { ticket, call } => Some((*ticket, call.clone())),
        _ => None,
    };
    changes.iter().filter_map(call).collect()
}

/// Connects, and returns what is asked once the host took the connection.
fn connect(client: &mut Client) -> Vec<(Ticket, v14::Op)> {
    let asked = requests(&client.apply(Action::Link(LinkEvent::Connected(Vec::new())), NOW));
    let [(ticket, v14::Op::Draft(OpV14::EnableExtensions))] = asked[..] else {
        panic!("{asked:?}");
    };
    requests(&accepted(client, ticket))
}

/// Tells `options` to a client that is connected, and returns its calls.
fn offer(client: &mut Client, options: Value) -> Vec<(Ticket, Call)> {
    let changes = client.apply(Action::LoadNewSession, NOW);
    let [(ticket, _)] = requests(&changes)[..] else {
        panic!("{changes:?}");
    };
    let mut asked = calls(&changes);
    let options = serde_json::from_value(options).unwrap();
    let answer = Ok(Answer::V14(AnswerV14::Options { options }));
    asked.extend(calls(&answer_with(client, ticket, answer)));
    asked
}

fn lose(client: &mut Client) {
    client.apply(Action::Link(LinkEvent::Lost("cut".into())), NOW);
}

/// A connected client that got `options`, and the calls it made for them.
fn offered(options: Value) -> (Client, Vec<(Ticket, Call)>) {
    let mut client = Client::default();
    connect(&mut client);
    let asked = offer(&mut client, options);
    (client, asked)
}

/// Answers the call of `path`, and returns the calls that followed.
fn tell(
    client: &mut Client,
    asked: &[(Ticket, Call)],
    path: &str,
    value: Value,
) -> Vec<(Ticket, Call)> {
    let (ticket, _) = asked.iter().find(|(_, call)| call.path == path).unwrap();
    let answer = Ok(Body {
        value,
        revision: None,
    });
    let ticket = *ticket;
    calls(&client.apply(Action::Called { ticket, answer }, NOW))
}

/// Each machine's free memory and whether it is online, from an older host.
fn memory(client: &mut Client, asked: &[(Ticket, Call)], machines: &[(&str, u64, bool)]) {
    let machine = |(name, free, online): &(&str, u64, bool)| {
        json!({"name": name, "runner_id": format!("{name}-id"), "online": online, "roots": null,
            "load": {"jobs": 0, "load1": 0.5, "mem_used": 100 - free, "mem_total": 100,
                "sampled_at": 1}})
    };
    let runners: Vec<_> = machines.iter().map(machine).collect();
    let told = json!({"checked_at": 1, "runners": runners});
    let (ticket, _) = asked
        .iter()
        .find(|(_, call)| call.path == "/api/machines")
        .unwrap();
    let (ticket, answer) = (*ticket, Err(NoAnswer::Missing("no such route".into())));
    let asked = calls(&client.apply(Action::Called { ticket, answer }, NOW));
    tell(client, &asked, "/api/runners/status", told);
}

fn pick(client: &mut Client, pick: Pick) {
    client.apply(Action::Pick(pick), NOW);
}

fn place(client: &Client) -> (Option<&str>, Option<&str>) {
    let plan = client.new_session().plan();
    let runner = plan.runner.as_ref().map(|runner| &*runner.name);
    (runner, plan.path.as_deref())
}

fn accounts(client: &Client) -> Vec<&str> {
    let accounts = client.new_session().plan().accounts.iter();
    accounts.map(|choice| &*choice.account).collect()
}

fn uses(session: &str, machine: &str, workspace: &str) -> SessionRow {
    let runner = json!({"name": machine, "runner_id": format!("{machine}-id")});
    row(session, json!({"runner": runner, "workspace": workspace}))
}

fn start(client: &mut Client) -> (Ticket, v14::Op) {
    let text = "Fix it".into();
    let mut asked = requests(&client.apply(Action::Start { text }, NOW));
    assert_eq!(asked.len(), 1);
    asked.remove(0)
}

fn created(session: &str) -> Answer {
    let answer = json!({"answer": "created", "session": session, "environment": "host",
        "node": {"tree_id": session, "agent_id": session}});
    Answer::Wire(serde_json::from_value(answer).unwrap())
}

fn unsure(client: &Client) -> bool {
    matches!(client.new_session().start(), Some(Start::Unsure { .. }))
}

fn refused(client: &Client) -> bool {
    matches!(client.new_session().start(), Some(Start::Refused { .. }))
}

#[test]
fn the_place_used_last_and_the_default_profile_are_filled_in() {
    let (client, _) = offered(options());
    assert_eq!(place(&client), (Some("mac"), Some("/Users/me/plak")));
    let new = client.new_session();
    assert_eq!(new.plan().profile.as_deref(), Some("team"));
    let recent: Vec<_> = new.recent().into_iter().map(|place| place.path).collect();
    assert_eq!(
        recent,
        ["/Users/me/plak", "/work/plak", "/work/web", "/work/other"]
    );

    // Nothing ran anywhere yet.
    let mut fresh = options();
    fresh["runners"] = json!([runner("tars1", &[])]);
    let (mut client, _) = offered(fresh);
    assert_eq!(place(&client), (Some("tars1"), Some("/work")));
    pick(&mut client, Pick::AnyMachine);
    assert_eq!(place(&client), (Some("tars1"), Some("/work")));
}

#[test]
fn a_default_without_a_name_is_left_to_the_host() {
    let mut all = options();
    all["profiles"]["current"] = Value::Null;
    // So that no profile is bound to a machine without the folder.
    all["templates"] = json!([]);
    let (mut client, _) = offered(all);
    let sent = |client: &mut Client| {
        let (ticket, op) = start(client);
        answer_with(client, ticket, Err(NoAnswer::Refused("no".into())));
        serde_json::to_value(&op).unwrap()
    };
    let op = sent(&mut client);
    assert_eq!(
        (op.get("profile"), op.get("accounts")),
        (None, None),
        "{op}"
    );
    pick(&mut client, Pick::Profile(Some("alone".into())));
    assert_eq!(sent(&mut client)["profile"], "alone");
    pick(&mut client, Pick::Profile(None));
    assert_eq!(client.new_session().plan().gone, []);
    assert_eq!(sent(&mut client).get("profile"), None);
}

#[test]
fn another_machine_keeps_the_folders_name_and_never_guesses_one() {
    let (mut client, _) = offered(options());
    pick(&mut client, Pick::Machine("tars1-id".into()));
    assert_eq!(place(&client), (Some("tars1"), Some("/work/plak")));
    pick(&mut client, Pick::Machine("tars3-id".into()));
    assert_eq!(place(&client), (Some("tars3"), None));
    let text = "Fix it".into();
    assert_eq!(client.apply(Action::Start { text }, NOW), []);
    // A folder brings its own machine.
    let runner = RunnerLabel {
        name: "tars1".into(),
        runner_id: "tars1-id".into(),
    };
    let path = "/work/new".into();
    pick(&mut client, Pick::Folder(Place { runner, path }));
    assert_eq!(place(&client), (Some("tars1"), Some("/work/new")));
}

#[test]
fn a_profile_bound_to_a_machine_runs_there() {
    let (mut client, _) = offered(options());
    assert_eq!(client.new_session().plan().bound, None);
    pick(&mut client, Pick::Profile(Some("alone".into())));
    assert_eq!(client.new_session().plan().bound.as_deref(), Some("tars3"));
    assert_eq!(place(&client).0, Some("tars3"));
    // It has no folder of that name, and no other machine will do.
    pick(&mut client, Pick::AnyMachine);
    assert_eq!(place(&client), (None, None));
}

#[test]
fn choose_for_me_takes_an_unused_folder_first() {
    let mut all = options();
    all["runners"].as_array_mut().unwrap().extend([
        runner("tars4", &[("/work/plak", 5)]),
        runner("tars5", &[("/work/plak", 5)]),
    ]);
    all["runners"][4]["status"] =
        json!({"status": "blocked", "reason": {"reason": "runner_not_paired"}});
    let (mut client, asked) = offered(all);
    // The first has no such folder, and the last two cannot be reached.
    let told = [
        ("tars3", true, readings(99, "free")),
        ("mac", true, readings(20, "busy")),
        ("tars1", true, readings(60, "free")),
        ("tars4", false, readings(90, "free")),
        ("tars5", true, readings(95, "free")),
    ];
    reports(&mut client, &asked, &told);
    pick(&mut client, Pick::AnyMachine);
    let suits = |client: &Client| client.new_session().plan().suits;
    assert_eq!(place(&client), (Some("tars1"), Some("/work/plak")));
    assert_eq!(suits(&client), Some(Suits::Unused));

    let busy = uses("a", "tars1", "/work/plak");
    client.apply(directory(true, vec![busy.clone()]), NOW);
    assert_eq!(place(&client), (Some("mac"), Some("/Users/me/plak")));
    assert_eq!(suits(&client), Some(Suits::Unused));

    let both = vec![busy, uses("b", "mac", "/Users/me/plak")];
    client.apply(directory(true, both), NOW);
    assert_eq!(place(&client).0, Some("tars1"));
    assert_eq!(suits(&client), Some(Suits::InUse));
}

/// Whether each machine is online, and what it last reported.
fn reports(client: &mut Client, asked: &[(Ticket, Call)], machines: &[(&str, bool, Value)]) {
    let machine = |(name, online, readings): &(&str, bool, Value)| {
        json!({"name": name, "runner_id": format!("{name}-id"), "online": online, "live": false,
            "working_sessions": 0, "readings": readings})
    };
    let machines: Vec<_> = machines.iter().map(machine).collect();
    let told = json!({"checked_at": 1, "machines": machines});
    tell(client, asked, "/api/machines", told);
}

/// The readings of a machine with this much memory free, and its state if any.
fn readings(free: u64, state: &str) -> Value {
    let state = (!state.is_empty()).then(|| json!({"kind": state, "reason": "why"}));
    json!({"sampled_at": 1, "memory_used": 100 - free, "memory_total": 100, "state": state})
}

#[test]
fn choose_for_me_skips_a_strained_machine_and_takes_the_least_busy_one() {
    let mut all = options();
    let more = [
        runner("tars4", &[("/work/plak", 5)]),
        runner("tars5", &[("/work/plak", 5)]),
    ];
    all["runners"].as_array_mut().unwrap().extend(more);
    let (mut client, asked) = offered(all.clone());
    let free = [
        ("tars1", 90, true),
        ("mac", 80, true),
        ("tars4", 70, true),
        ("tars5", 60, true),
    ];
    memory(&mut client, &asked, &free);
    pick(&mut client, Pick::AnyMachine);
    assert_eq!(place(&client).0, Some("tars1"), "memory alone decides");
    let (mut client, asked) = offered(all);
    reports(&mut client, &asked, &[]);
    pick(&mut client, Pick::AnyMachine);
    let mut told = |states: [&str; 4]| {
        let asked = calls(&client.apply(Action::LoadNewSession, NOW));
        let states = free.iter().zip(states);
        let states = states.map(|((name, free, _), kind)| (*name, true, readings(*free, kind)));
        reports(&mut client, &asked, &states.collect::<Vec<_>>());
        place(&client).0.map(ToOwned::to_owned)
    };
    let chosen = |name: &str| Some(name.to_owned());
    // By memory, the first one always came first.
    assert_eq!(
        told(["strained", "busy", "bursts", "free"]),
        chosen("tars5")
    );
    assert_eq!(
        told(["strained", "busy", "bursts", "busy"]),
        chosen("tars4")
    );
    assert_eq!(told(["strained", "busy", "", "busy"]), chosen("mac"));
    assert_eq!(told(["strained", "strained", "", ""]), chosen("tars4"));
    assert_eq!(told(["strained"; 4]), None);
}

#[test]
fn it_names_the_other_sessions_in_the_same_folder_of_the_same_machine() {
    let (mut client, _) = offered(options());
    let sharing = |client: &Client| -> Vec<_> {
        let sharing = client.new_session().plan().sharing.iter();
        sharing.map(|session| session.row.session.clone()).collect()
    };
    let rows = vec![
        uses("same", "mac", "/Users/me/plak/"),
        uses("elsewhere", "tars1", "/Users/me/plak"),
        uses("beside", "mac", "/Users/me/plak-web"),
    ];
    let changes = client.apply(directory(true, rows), NOW);
    assert!(changes.contains(&Change::NewSession));
    assert_eq!(sharing(&client), ["same"]);
    let mut later = uses("used-later", "mac", "/Users/me/plak");
    later.updated_at += 1;
    client.apply(directory(false, vec![later.clone()]), NOW);
    assert_eq!(sharing(&client), ["used-later", "same"]);
    later.archived = true;
    client.apply(directory(false, vec![later]), NOW);
    // What changes nothing here is not worth a redraw.
    let other = uses("another", "mac", "/Users/me/web");
    let changes = client.apply(directory(false, vec![other]), NOW);
    assert_eq!(changes, [Change::Sessions]);
    let mut archived = uses("same", "mac", "/Users/me/plak");
    archived.archived = true;
    client.apply(directory(false, vec![archived]), NOW);
    assert_eq!(sharing(&client), Vec::<String>::new());
}

/// Tells the gateway's accounts and what is left of the limits of each.
fn limits(client: &mut Client, asked: &[(Ticket, Call)], accounts: &[(&str, &[u8])]) {
    let row = |name: &str| {
        json!({"account": name, "provider": "claude", "status": "ready",
            "ready": true})
    };
    let rows: Vec<_> = accounts.iter().map(|(name, _)| row(name)).collect();
    let list = json!({"gateway": "reachable", "accounts": rows});
    let asked = tell(client, asked, "/api/gateway/accounts", list);
    for (name, left) in accounts {
        let meters = left
            .iter()
            .map(|left| json!({"label": "l", "percent_left": left}));
        let mut row = row(name);
        row["allowance"] = json!({"meters": meters.collect::<Vec<_>>()});
        let path = format!("/api/gateway/account/{name}");
        tell(client, &asked, &path, json!({"account": row}));
    }
}

#[test]
fn the_ready_account_with_the_most_left_of_its_tightest_limit_is_filled_in() {
    let (mut client, asked) = offered(options());
    // Nothing is known, so it is the host's default.
    assert_eq!(accounts(&client), ["claude", "codex/a"]);
    // The host does not offer the last one for sessions.
    let told: [(&str, &[u8]); 3] = [
        ("claude/one", &[95, 10]),
        ("claude/two", &[40, 45]),
        ("claude/out", &[99]),
    ];
    limits(&mut client, &asked, &told);
    assert_eq!(accounts(&client), ["claude/two", "codex/a"]);

    let choice = |account: &str| {
        let (kind, account) = ("claude".into(), account.into());
        Pick::Account(AccountChoice { kind, account })
    };
    pick(&mut client, choice("claude/one"));
    assert_eq!(accounts(&client), ["claude/one", "codex/a"]);
    pick(&mut client, Pick::Profile(Some("alone".into())));
    assert_eq!(accounts(&client), ["claude/one"]);
}

#[test]
fn a_kind_without_a_ready_account_is_named() {
    const NOBODY: [&str; 0] = [];
    let unready = |ready: bool, rows: &[&str], profile: &str| {
        let mut options = options();
        let rows = rows.iter();
        options["accounts"][1]["rows"] = rows
            .map(|account| json!({"account": account, "ready": ready}))
            .collect();
        let (mut client, _) = offered(options);
        pick(&mut client, Pick::Profile(Some(profile.into())));
        client.new_session().plan().unready.clone()
    };
    assert_eq!(unready(false, &["codex/a", "codex/b"], "team"), ["codex"]);
    assert_eq!(unready(true, &["codex/a"], "team"), NOBODY);
    // The profile uses none, and the host has none to sign in to.
    assert_eq!(unready(false, &["codex/a"], "alone"), NOBODY);
    assert_eq!(unready(false, &[], "team"), NOBODY);
}

#[test]
fn nothing_takes_the_place_of_a_pick_that_is_gone() {
    let runner = RunnerLabel {
        name: "tars1".into(),
        runner_id: "tars1-id".into(),
    };
    let path = "/work/web".into();
    let folder = Pick::Folder(Place { runner, path });
    let (kind, account) = ("claude".into(), "claude/two".into());
    let two = Pick::Account(AccountChoice { kind, account });
    let mut all = options();
    // So that no profile decides where it runs.
    all["templates"][0]
        .as_object_mut()
        .unwrap()
        .remove("runner");
    all["runners"][2] = self::runner("tars3", &[("/work/plak", 10)]);
    let without = |list: &str, at: usize| {
        let mut less = all.clone();
        let list = less.pointer_mut(list).unwrap();
        list.as_array_mut().unwrap().remove(at);
        less
    };
    let mut not_ready = all.clone();
    not_ready["accounts"][0]["rows"][2]["ready"] = json!(false);
    let machine = Pick::Machine("tars1-id".into());
    let profile = Pick::Profile(Some("alone".into()));
    let [no_tars1, no_two] = [
        Gone::Machine("tars1".into()),
        Gone::Account("claude/two".into()),
    ];
    for (picked, less, gone) in [
        (machine, without("/runners", 0), no_tars1.clone()),
        (folder, without("/runners", 0), no_tars1),
        (
            profile,
            without("/profiles/rows", 0),
            Gone::Profile("alone".into()),
        ),
        (two.clone(), not_ready, no_two.clone()),
        (two, without("/accounts", 0), no_two),
    ] {
        let (mut client, _) = offered(all.clone());
        pick(&mut client, picked.clone());
        let before = client.new_session().plan().clone();
        assert!(before.starts(), "{picked:?}");
        offer(&mut client, less);
        let plan = client.new_session().plan();
        assert_eq!(plan.gone, [gone], "{picked:?}");
        assert_eq!(plan.profile, before.profile, "{picked:?}");
        assert!(plan.path.is_some(), "{picked:?}");
        let text = "Fix it".into();
        assert_eq!(client.apply(Action::Start { text }, NOW), [], "{picked:?}");
        // It counts again once it is back.
        offer(&mut client, all.clone());
        assert_eq!(client.new_session().plan(), &before, "{picked:?}");
    }
}

#[test]
fn an_account_with_nothing_left_comes_after_one_whose_limits_are_unknown() {
    let (mut client, asked) = offered(options());
    limits(
        &mut client,
        &asked,
        &[("claude", &[0, 80]), ("claude/one", &[0])],
    );
    assert_eq!(accounts(&client)[0], "claude/two");
}

#[test]
fn picks_stay_while_other_sessions_are_open_and_go_once_the_session_starts() {
    let (mut client, _) = offered(options());
    pick(&mut client, Pick::Machine("tars1-id".into()));
    client.apply(Action::Open("other".into()), NOW);
    lose(&mut client);
    let asked = connect(&mut client);
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(place(&client).0, Some("tars1"));
    let (ticket, _) = start(&mut client);
    answer_with(&mut client, ticket, Ok(created("new")));
    assert_eq!(place(&client).0, Some("mac"));
}

#[test]
fn a_started_session_opens_and_gets_its_first_message() {
    let (mut client, _) = offered(options());
    client.apply(directory(true, Vec::new()), NOW);
    let asked = requests(&client.apply(Action::LoadArchived, NOW));
    let none = Answer::V14(AnswerV14::Sessions { rows: Vec::new() });
    answer_with(&mut client, asked[0].0, Ok(none));
    pick(&mut client, Pick::Machine("tars1-id".into()));
    let (ticket, op) = start(&mut client);
    let mut sent = serde_json::to_value(&op).unwrap();
    let id = sent.as_object_mut().unwrap().remove("request_id").unwrap();
    assert!(id.as_str().unwrap().parse::<ClientDraftId>().is_ok());
    assert_eq!(
        sent,
        json!({"op": "new_session", "runner": {"name": "tars1", "runner_id": "tars1-id"},
            "workspace": "/work/plak", "profile": "team",
            "accounts": [{"kind": "claude", "account": "claude"},
                {"kind": "codex", "account": "codex/a"}]})
    );
    // Neither another start nor another pick while it is on its way.
    let text = "Fix it".into();
    assert_eq!(client.apply(Action::Start { text }, NOW), []);
    pick(&mut client, Pick::Machine("mac-id".into()));
    assert_eq!(place(&client).0, Some("tars1"));

    client.apply(Action::Folder(FolderAction::ShowFiles(true)), NOW);
    let changes = answer_with(&mut client, ticket, Ok(created("new")));
    assert!(changes.contains(&Change::Started) && changes.contains(&Change::Open));
    // The views beside the chat are of it too.
    let read = |change: &Change| {
        matches!(change, Change::Call { call, .. }
        if call.path.starts_with("/api/sessions/new/"))
    };
    assert!(changes.iter().any(read), "{changes:?}");
    // It is not missing while the lists do not name it yet.
    let open = client.open().unwrap();
    assert_eq!((open.session(), open.load()), ("new", &Load::Loading));
    let message = client.messages("new").next().unwrap();
    assert_eq!(
        (&*message.text, &message.state),
        ("Fix it", &SendState::Sending)
    );
    assert_eq!(client.new_session().start(), None);

    let mut told = |rows| client.apply(directory(false, rows), NOW);
    assert_eq!(requests(&told(vec![row("other", json!({}))])), []);
    let asked = requests(&told(vec![row("new", json!({}))]));
    let attach = |(_, op): &(Ticket, v14::Op)| matches!(op, v14::Op::Draft(OpV14::Attach { .. }));
    assert!(asked.iter().any(attach), "{asked:?}");
}

#[test]
fn a_start_without_an_answer_is_sent_again_unchanged() {
    let (mut client, _) = offered(options());
    let (_, first) = start(&mut client);
    lose(&mut client);
    assert!(unsure(&client));
    assert_eq!(client.apply(Action::StartAgain, NOW), [], "not connected");
    // Nothing is sent by itself, and nothing picked or started meanwhile counts.
    assert_eq!(connect(&mut client), []);
    pick(&mut client, Pick::Machine("tars1-id".into()));
    let text = "Something else".into();
    assert_eq!(client.apply(Action::Start { text }, NOW), []);

    let again = requests(&client.apply(Action::StartAgain, NOW));
    let [(ticket, second)] = &again[..] else {
        panic!("{again:?}");
    };
    assert_eq!(*second, first);
    // A refusal now does not tell whether the first one worked.
    let no = Err(NoAnswer::Refused("one at a time".into()));
    answer_with(&mut client, *ticket, no);
    assert!(unsure(&client));
    let again = requests(&client.apply(Action::StartAgain, NOW));
    assert_eq!(again[0].1, first);
    answer_with(&mut client, again[0].0, Ok(created("new")));
    assert_eq!(client.messages("new").next().unwrap().text, "Fix it");
}

#[test]
fn an_answer_after_the_connection_ended_still_counts() {
    let (mut client, _) = offered(options());
    let (ticket, _) = start(&mut client);
    lose(&mut client);
    answer_with(&mut client, ticket, Ok(created("new")));
    assert_eq!(client.open().unwrap().session(), "new");
}

#[test]
fn a_refused_start_made_nothing_and_the_next_one_is_a_new_one() {
    let (mut client, _) = offered(options());
    let (ticket, first) = start(&mut client);
    let no = Err(NoAnswer::Refused("no such folder".into()));
    answer_with(&mut client, ticket, no);
    assert!(refused(&client));
    let (ticket, second) = start(&mut client);
    assert_ne!(first, second);
    answer_with(&mut client, ticket, Err(NoAnswer::Unknown("late".into())));
    assert!(unsure(&client));
    client.apply(Action::ForgetStart, NOW);
    assert_eq!(client.new_session().start(), None);

    // One that never left cannot exist.
    lose(&mut client);
    let text = "Fix it".into();
    assert_eq!(requests(&client.apply(Action::Start { text }, NOW)), []);
    assert!(refused(&client));
}

#[test]
fn options_asked_for_without_a_connection_are_read_with_the_next_one() {
    let mut client = Client::default();
    assert_eq!(requests(&client.apply(Action::LoadNewSession, NOW)), []);
    let asked = connect(&mut client);
    assert_eq!(asked.len(), 1);
    lose(&mut client);
    let asked = connect(&mut client);
    assert_eq!(
        asked.len(),
        1,
        "the lost connection took the answer with it"
    );
    let no = Err(NoAnswer::Unknown("timeout".into()));
    answer_with(&mut client, asked[0].0, no);
    assert_eq!(client.new_session().error(), Some("timeout"));
}

#[test]
fn typed_text_looks_below_a_folder_of_the_machine_or_for_a_name() {
    let roots = ["/work/".to_owned(), "/srv/data".to_owned()];
    for (text, body) in [
        ("", json!({})),
        (" pl ", json!({"query": "pl"})),
        ("/work", json!({"query": "work"})),
        ("/work/", json!({"prefix": "/work"})),
        (
            "/work/dev/pl",
            json!({"prefix": "/work/dev", "query": "pl"}),
        ),
        ("/srv/data/", json!({"prefix": "/srv/data"})),
        // Outside the roots, also where the name only starts the same.
        ("/srv/data2/x", json!({"query": "x"})),
        ("/etc/", json!({})),
    ] {
        assert_eq!(search(text, &roots), body, "{text}");
    }
    assert_eq!(
        search("/etc/a", &["/".to_owned()]),
        json!({"prefix": "/etc", "query": "a"})
    );
}

#[test]
fn folders_are_looked_up_once_typing_rests() {
    let (mut client, _) = offered(options());
    let find = |client: &mut Client, runner: &str, text: &str| {
        let (runner, text) = (runner.into(), text.into());
        client.apply(Action::FindFolders { runner, text }, NOW)
    };
    let first = calls(&find(&mut client, "tars1", ""));
    assert_eq!(first[0].1.path, "/api/runners/tars1/dirs");
    let entry = |name| {
        json!({"path": format!("/work/{name}"), "name": name, "root": "/work", "is_git": true,
            "is_jj": false})
    };
    let entries = [entry("web"), entry("Plak")];
    let found = json!({"runner": "tars1", "roots": ["/work"], "entries": entries,
        "truncated": true});
    assert!(client.new_session().looking());
    tell(&mut client, &first, "/api/runners/tars1/dirs", found);
    assert!(!client.new_session().looking());

    let waits = |changes: &[Change]| match changes {
        [Change::Wait { ticket, .. }, Change::NewSession] => *ticket,
        _ => panic!("{changes:?}"),
    };
    let old = waits(&find(&mut client, "tars1", "p"));
    let new = waits(&find(&mut client, "tars1", "/work/pl"));
    assert_eq!(client.apply(Action::Waited(old), NOW), []);
    let asked = calls(&client.apply(Action::Waited(new), NOW));
    let body = json!({"prefix": "/work", "query": "pl"});
    assert_eq!(asked[0].1.body, Some(body));
    // What was found and fits stays meanwhile, but not for another machine.
    assert!(client.new_session().looking());
    let folders = |client: &Client| client.new_session().folders().value().cloned();
    let Some(Folders::Found {
        folders: found,
        truncated: true,
    }) = folders(&client)
    else {
        panic!("{:?}", folders(&client));
    };
    let found: Vec<_> = found.iter().map(|folder| &folder.path).collect();
    assert_eq!(found, ["/work/Plak"]);
    let other = calls(&find(&mut client, "mac", ""));
    assert_eq!(folders(&client), None);
    for (told, means) in [
        (
            json!({"refused": "outside_roots"}),
            Folders::Refused("outside_roots".into()),
        ),
        (json!({"unsupported": true}), Folders::Unsupported),
        (json!({"unavailable": true}), Folders::Unavailable),
    ] {
        let mut client = offered(options()).0;
        let asked = calls(&find(&mut client, "mac", ""));
        tell(&mut client, &asked, "/api/runners/mac/dirs", told);
        assert_eq!(folders(&client), Some(means));
    }
    assert_eq!(other.len(), 1);
}
