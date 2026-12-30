//! New sessions of a host with projects.

use plakd_wire_types::projects::{CAPABILITY, Repository};

use super::*;

const PLAK: &str = "0a0a0a0a-0000-4000-8000-000000000001";
const WEB: &str = "0a0a0a0a-0000-4000-8000-000000000002";
const API: &str = "0a0a0a0a-0000-4000-8000-000000000003";

fn project(id: &str, name: &str, folders: &[(&str, &str)]) -> Value {
    let folders = folders
        .iter()
        .map(|(machine, path)| json!({"runner_id": format!("{machine}-id"), "path": path}));
    json!({"id": id, "revision": 4, "name": name, "needs": [], "created_at": 1, "updated_at": 1,
        "repository": format!("git@github.com:N0xMare/{name}.git"),
        "folders": folders.collect::<Vec<_>>()})
}

/// `plak` was used last, on the Mac, and is on tars1 too. `web` was used on
/// tars1, and `api` never.
fn projects() -> Value {
    let mut plak = project(
        PLAK,
        "plak",
        &[("tars1", "/work/plak"), ("mac", "/Users/me/plak")],
    );
    plak["profile"] = json!("alone");
    let web = project(WEB, "web", &[("tars1", "/work/web")]);
    json!({"projects": [project(API, "api", &[]), plak, web]})
}

/// Like [`offered`], on a host with `projects`.
fn with_projects(projects: Value) -> (Client, Vec<(Ticket, Call)>) {
    let mut client = Client::default();
    let connected = LinkEvent::Connected(vec![CAPABILITY.into()]);
    let asked = requests(&client.apply(Action::Link(connected), NOW));
    accepted(&mut client, asked[0].0);
    let mut options = options();
    // So that no profile decides where it runs.
    options["templates"][0]
        .as_object_mut()
        .unwrap()
        .remove("runner");
    let mut asked = offer(&mut client, options);
    asked.extend(tell(&mut client, &asked, "/api/projects", projects));
    (client, asked)
}

fn paths(asked: &[(Ticket, Call)]) -> Vec<&str> {
    asked.iter().map(|(_, call)| &*call.path).collect()
}

fn answered(answer: &Value) -> Value {
    json!({"kind": "answered", "answer": answer})
}

fn clones(clones: &[(&str, &str)]) -> Value {
    let clones = clones.iter().map(|(path, address)| {
        json!({"path": path, "remotes": [{"name": "origin", "repository": address}],
            "checkouts": []})
    });
    answered(&json!({"clones": clones.collect::<Vec<_>>(), "truncated": false}))
}

/// Picks something, and returns the calls that followed.
fn picks(client: &mut Client, pick: Pick) -> Vec<(Ticket, Call)> {
    calls(&client.apply(Action::Pick(pick), NOW))
}

/// Fails the first call of `asked`, and returns the calls that followed.
fn fail(client: &mut Client, asked: &[(Ticket, Call)], error: NoAnswer) -> Vec<(Ticket, Call)> {
    let (ticket, answer) = (asked[0].0, Err(error));
    calls(&client.apply(Action::Called { ticket, answer }, NOW))
}

/// Whether the client asks for a session when it is told to start one.
fn starts(client: &mut Client) -> bool {
    let text = "Fix it".into();
    !requests(&client.apply(Action::Start { text }, NOW)).is_empty()
}

fn rex() -> Repository {
    Repository::parse("https://github.com/n0xmare/rex.git").unwrap()
}

/// Makes a project of [`rex`], with its folder on `machine` if any.
fn add(client: &mut Client, machine: Option<&str>) -> Vec<(Ticket, Call)> {
    let place = machine.map(|name| Place {
        runner: RunnerLabel {
            name: name.into(),
            runner_id: format!("{name}-id"),
        },
        path: "/work/rex".into(),
    });
    let repository = rex();
    calls(&client.apply(Action::AddProject { repository, place }, NOW))
}

/// The project of a call that saves one, as the host stores it.
fn stored(call: &Call) -> Value {
    let mut project = call.body.clone().unwrap();
    let id = call.path.rsplit('/').next().unwrap();
    let more = json!({"id": id, "revision": 5, "created_at": 1, "updated_at": 1});
    let more = more.as_object().unwrap().clone();
    project.as_object_mut().unwrap().extend(more);
    project
}

fn planned(client: &Client) -> (&str, Option<&str>, bool) {
    let plan = client.new_session().plan();
    let runner = plan.runner.as_ref().unwrap();
    (&runner.name, plan.path.as_deref(), plan.starts())
}

#[test]
fn a_host_without_projects_is_never_asked_for_them() {
    let (mut client, asked) = offered(options());
    assert!(!paths(&asked).contains(&"/api/projects"));
    assert_eq!(client.apply(Action::FindRepositories, NOW), []);
    assert_eq!(client.new_session().projects().list(), None);
    let picked = picks(&mut client, Pick::Machine("tars3-id".into()));
    assert_eq!(picked, [], "a folder's state is a part of projects");
}

#[test]
fn the_project_used_last_is_filled_in_with_its_profile_and_machine() {
    let (mut client, asked) = with_projects(projects());
    assert_eq!(planned(&client), ("mac", Some("/Users/me/plak"), true));
    let new = client.new_session();
    assert_eq!(new.plan().project.as_ref().unwrap().name, "plak");
    assert_eq!(new.plan().profile.as_deref(), Some("alone"));
    let names: Vec<_> = new.projects_by_use().iter().map(|row| &*row.name).collect();
    assert_eq!(names, ["plak", "web", "api"]);

    // What git says of the folder is read once for each.
    let folder = "/api/runners/mac/folder";
    let state = answered(
        &json!({"path": "/Users/me/plak", "main": "/Users/me/plak", "remotes": [],
        "branch": "main", "uncommitted": 3}),
    );
    let (_, call) = asked.iter().find(|(_, call)| call.path == folder).unwrap();
    assert_eq!(call.body, Some(json!({"path": "/Users/me/plak"})));
    assert_eq!(tell(&mut client, &asked, folder, state), []);
    let new = client.new_session();
    let [here, other, ..] = &new.recent()[..] else {
        panic!("{:?}", new.recent());
    };
    let state = new.projects().folder(here);
    assert_eq!(state.and_then(|state| state.uncommitted), Some(3));
    assert_eq!(new.projects().folder(other), None);

    let (_, op) = start(&mut client);
    let mut sent = serde_json::to_value(op).unwrap();
    sent.as_object_mut().unwrap().remove("request_id").unwrap();
    assert_eq!(
        sent,
        json!({"op": "new_project_session", "project": PLAK, "profile": "alone",
            "runner": {"name": "mac", "runner_id": "mac-id"},
            "accounts": [{"kind": "claude", "account": "claude"}]})
    );
}

#[test]
fn a_picked_project_runs_where_it_was_used_last_and_a_folder_stays_a_folder() {
    let (mut client, _) = with_projects(projects());
    let asked = picks(&mut client, Pick::Project(WEB.into()));
    assert_eq!(planned(&client), ("tars1", Some("/work/web"), true));
    assert_eq!(paths(&asked)[..], ["/api/runners/tars1/folder"]);
    let new = client.new_session();
    assert_eq!(new.plan().profile.as_deref(), Some("team"), "the host's");
    let place = new.recent().pop().unwrap();
    picks(&mut client, Pick::Folder(place));
    assert_eq!(planned(&client), ("tars3", Some("/work/other"), true));
    assert_eq!(client.new_session().plan().project, None);

    // The user's profile comes before the project's.
    picks(&mut client, Pick::Project(PLAK.into()));
    picks(&mut client, Pick::Profile(Some("team".into())));
    let profile = client.new_session().plan().profile.as_deref();
    assert_eq!(profile, Some("team"));

    // Nothing takes the place of one that somebody removed.
    picks(&mut client, Pick::Project(WEB.into()));
    let mut reload = |projects: Value| {
        let asked = calls(&client.apply(Action::LoadNewSession, NOW));
        tell(&mut client, &asked, "/api/projects", projects);
        let gone = client.new_session().plan().gone.clone();
        (gone, starts(&mut client))
    };
    let mut left = projects();
    left["projects"].as_array_mut().unwrap().pop();
    assert_eq!(reload(left), (vec![Gone::Project("web".into())], false));
    assert_eq!(reload(projects()), (Vec::new(), true));
}

#[test]
fn the_plan_is_what_was_sent_until_its_answer_is_known() {
    let (mut client, _) = with_projects(projects());
    picks(&mut client, Pick::Project(WEB.into()));
    let sent = client.new_session().plan().clone();
    let (_, op) = start(&mut client);
    lose(&mut client);
    let connected = LinkEvent::Connected(vec![CAPABILITY.into()]);
    let asked = requests(&client.apply(Action::Link(connected), NOW));
    accepted(&mut client, asked[0].0);
    // The project and its machine are gone meanwhile.
    let mut less = options();
    less["runners"].as_array_mut().unwrap().remove(0);
    let asked = offer(&mut client, less);
    let mut left = projects();
    left["projects"].as_array_mut().unwrap().pop();
    tell(&mut client, &asked, "/api/projects", left);
    let shared = uses("other", "tars1", "/work/web");
    client.apply(directory(true, vec![shared]), NOW);
    assert_eq!(client.new_session().plan(), &sent);
    let again = requests(&client.apply(Action::StartAgain, NOW));
    assert_eq!(again[0].1, op);
    assert_eq!(client.new_session().plan(), &sent);
    let late = Err(NoAnswer::Unknown("late".into()));
    answer_with(&mut client, again[0].0, late);
    assert_eq!(client.new_session().plan(), &sent);
    // The user can change it only when that is what they ask for.
    client.apply(Action::ForgetStart, NOW);
    let gone = &client.new_session().plan().gone;
    assert_eq!(gone, &[Gone::Project("web".into())]);
}

#[test]
fn nothing_starts_until_the_picked_project_is_saved() {
    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, Some("tars3"));
    let plan = client.new_session().plan();
    assert!(plan.saving);
    assert_eq!(plan.gone, [Gone::Project("rex".into())]);
    assert_eq!(plan.runner.as_ref().unwrap().name, "tars3");
    assert!(!starts(&mut client));
    // Another machine that is picked meanwhile stays.
    picks(&mut client, Pick::Machine("tars1-id".into()));
    tell(&mut client, &asked, &asked[0].1.path, stored(&asked[0].1));
    assert_eq!(planned(&client).0, "tars1");
    let project = client.new_session().plan().project.as_ref();
    assert_eq!(project.unwrap().name, "rex");

    // So does other work, which need not wait.
    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, Some("tars3"));
    picks(&mut client, Pick::Project(WEB.into()));
    let web = ("tars1", Some("/work/web"), true);
    assert_eq!(planned(&client), web);
    tell(&mut client, &asked, &asked[0].1.path, stored(&asked[0].1));
    assert_eq!(planned(&client), web);
    let saved = client.new_session().projects().list().unwrap().iter();
    assert!(saved.map(|project| &project.name).any(|name| name == "rex"));

    // Of two that are saved at once, the last one is meant, and the first one
    // failing says nothing of it.
    let (mut client, _) = with_projects(projects());
    let first = add(&mut client, Some("tars3"));
    let second = add(&mut client, None);
    tell(
        &mut client,
        &second,
        &second[0].1.path,
        stored(&second[0].1),
    );
    let list = fail(&mut client, &first, NoAnswer::Refused("taken".into()));
    let mut all = projects();
    all["projects"]
        .as_array_mut()
        .unwrap()
        .push(stored(&second[0].1));
    tell(&mut client, &list, "/api/projects", all);
    let plan = client.new_session().plan();
    let id = &plan.project.as_ref().unwrap().id;
    assert!(second[0].1.path.ends_with(id));
    assert!(!plan.saving && plan.gone.is_empty());
    assert_eq!(client.new_session().not_saved(), None);
}

#[test]
fn a_machine_without_the_project_clones_it_unless_a_clone_is_in_the_way() {
    let (mut client, _) = with_projects(projects());
    let of_tars3 = "/api/runners/tars3/clones";
    let asked = picks(&mut client, Pick::Machine("tars3-id".into()));
    assert_eq!(paths(&asked), [of_tars3]);
    assert_eq!(planned(&client), ("tars3", None, false), "not known yet");
    picks(&mut client, Pick::Profile(Some("team".into())));
    assert_eq!(planned(&client), ("tars3", None, false), "still not");
    let found = |client: &Client| client.new_session().plan().found.clone();

    // Over HTTPS it is the same repository, and another one is not.
    let other = ("/work/fork", "https://github.com/someone/plak");
    let old = ("/work/old/plak", "https://github.com/n0xmare/plak");
    tell(&mut client, &asked, of_tars3, clones(&[other, old]));
    assert_eq!(planned(&client), ("tars3", Some("/work/plak"), true));
    assert!(client.new_session().plan().clones);
    assert_eq!(found(&client), ["/work/old/plak"]);

    // Confirming one keeps the folders on the other machines.
    let confirm = |client: &mut Client| {
        let path = "/work/old/plak".into();
        calls(&client.apply(Action::ConfirmFolder(path), NOW))
    };
    let saves = confirm(&mut client);
    let [(_, save), ..] = &saves[..] else {
        panic!("{saves:?}");
    };
    let old = "/work/old/plak";
    assert_eq!(planned(&client), ("tars3", Some(old), false));
    assert!(!starts(&mut client));
    let to = format!("/api/projects/{PLAK}");
    assert_eq!((save.method, &save.path), ("PUT", &to));
    assert_eq!(save.revision.as_deref(), Some("4"));
    let body = save.body.clone().unwrap();
    assert_eq!(body["profile"], "alone");
    let machines = body["folders"].as_array().unwrap().iter();
    let machines: Vec<_> = machines.map(|folder| &folder["runner_id"]).collect();
    assert_eq!(machines, ["tars1-id", "mac-id", "tars3-id"]);
    // The project is there also when saving its folder failed.
    let list = fail(&mut client, &saves, NoAnswer::Refused("taken".into()));
    tell(&mut client, &list, "/api/projects", projects());
    assert_eq!(client.new_session().not_saved(), Some("taken"));
    assert_eq!(found(&client), [old]);
    // What was asked for stays, in place of a clone elsewhere.
    let gone = vec![Gone::Folder(old.into())];
    assert_eq!(client.new_session().plan().gone, gone);
    assert_eq!(planned(&client), ("tars3", Some(old), false));
    assert!(!starts(&mut client));
    // Nor does it start in the folder that another device gave it.
    let mut other = projects();
    let theirs = json!({"runner_id": "tars3-id", "path": "/work/theirs"});
    let folders = other["projects"][1]["folders"].as_array_mut().unwrap();
    folders.push(theirs);
    let asked = calls(&client.apply(Action::LoadNewSession, NOW));
    tell(&mut client, &asked, "/api/projects", other);
    assert_eq!(client.new_session().plan().gone, gone);
    assert!(!starts(&mut client));
    // Only when the user picks again.
    let again = ("tars3", Some("/work/theirs"), true);
    picks(&mut client, Pick::Machine("tars3-id".into()));
    assert_eq!(planned(&client), again);
    assert_eq!(client.new_session().not_saved(), None);
    let asked = calls(&client.apply(Action::LoadNewSession, NOW));
    tell(&mut client, &asked, "/api/projects", projects());
    let saves = confirm(&mut client);
    // It would clone while the folder is on its way.
    picks(&mut client, Pick::Machine("tars3-id".into()));
    assert!(client.new_session().plan().clones && !starts(&mut client));
    tell(&mut client, &saves, &to, stored(&saves[0].1));
    assert_eq!(planned(&client), ("tars3", Some("/work/old/plak"), true));
    let plan = client.new_session().plan();
    assert!(!plan.clones && plan.found.is_empty());

    // The host refuses to clone over one that is there.
    let (mut client, _) = with_projects(projects());
    let asked = picks(&mut client, Pick::Machine("tars3-id".into()));
    let there = ("/work/plak", "https://github.com/N0xMare/plak.git");
    tell(&mut client, &asked, of_tars3, clones(&[there]));
    assert_eq!(planned(&client), ("tars3", None, false));
    assert_eq!(found(&client), ["/work/plak"]);

    // A machine too old to tell can still be tried.
    let (mut client, _) = with_projects(projects());
    let asked = picks(&mut client, Pick::Machine("tars3-id".into()));
    tell(
        &mut client,
        &asked,
        of_tars3,
        json!({"kind": "unsupported"}),
    );
    assert_eq!(planned(&client), ("tars3", Some("/work/plak"), true));
}

#[test]
fn choose_for_me_clones_a_project_only_where_no_machine_has_it() {
    let (mut client, asked) = with_projects(projects());
    let all = [("tars3", 99, true), ("mac", 20, true), ("tars1", 60, true)];
    memory(&mut client, &asked, &all);
    let suits = |client: &Client| client.new_session().plan().suits;
    picks(&mut client, Pick::AnyMachine);
    assert_eq!(planned(&client).0, "tars1");
    assert_eq!(suits(&client), Some(Suits::Unused));

    let (mut client, asked) = with_projects(json!({"projects": [project(WEB, "web", &[])]}));
    memory(&mut client, &asked, &all);
    picks(&mut client, Pick::Project(WEB.into()));
    picks(&mut client, Pick::AnyMachine);
    assert_eq!(planned(&client).0, "tars3");
    assert_eq!(suits(&client), Some(Suits::New));
}

#[test]
fn choose_for_me_takes_no_machine_that_lacks_what_the_project_needs() {
    let mut projects = projects();
    let plak = &mut projects["projects"][1];
    assert_eq!(plak["name"], "plak");
    plak["needs"] = json!(["macos"]);
    let (mut client, asked) = with_projects(projects.clone());
    let none = ["tars1", "mac", "tars3"].map(|name| (name, true, Value::Null));
    reports(&mut client, &asked, &none);
    let met = |client: &Client| -> Vec<_> {
        let needs = client.new_session().plan().needs.iter();
        needs.map(|need| need.met).collect()
    };
    picks(&mut client, Pick::AnyMachine);
    assert_eq!(met(&client), [None], "no machine told what it is");

    // One that is known to have it comes before one that may, however busy.
    let os = |os: &str| json!({"system": {"os": os}});
    let mut busy = readings(10, "busy");
    busy["system"] = json!({"os": "macOS"});
    let asked = calls(&client.apply(Action::LoadNewSession, NOW));
    let told = [("mac", true, busy), ("tars1", true, readings(90, "free"))];
    reports(&mut client, &asked, &told);
    assert_eq!(planned(&client).0, "mac");
    assert_eq!(met(&client), [Some(true)]);
    // The user can still pick another one, and is told.
    let asked = calls(&client.apply(Action::LoadNewSession, NOW));
    reports(&mut client, &asked, &[("tars1", true, os("Ubuntu"))]);
    picks(&mut client, Pick::Machine("tars1-id".into()));
    assert_eq!(met(&client), [Some(false)]);

    projects["projects"][1]["needs"] = json!(["linux", "nvidia-gpu", "big-disk"]);
    let (mut client, asked) = with_projects(projects);
    let gpu = |name: &str| json!({"system": {"os": "Ubuntu"}, "gpus": [{"name": name}]});
    let told = [
        ("tars1", true, gpu("NVIDIA GeForce RTX 5090")),
        ("mac", true, gpu("AMD Radeon")),
    ];
    reports(&mut client, &asked, &told);
    picks(&mut client, Pick::AnyMachine);
    assert_eq!(planned(&client).0, "tars1");
    assert_eq!(met(&client), [Some(true), Some(true), None]);
    picks(&mut client, Pick::Machine("mac-id".into()));
    assert_eq!(met(&client), [Some(true), Some(false), None]);
}

#[test]
fn repositories_that_are_no_project_are_found_on_every_machine_and_of_one_login() {
    let (mut client, asked) = with_projects(projects());
    memory(
        &mut client,
        &asked,
        &[("tars1", 1, true), ("mac", 1, true), ("tars3", 1, false)],
    );
    let asked = calls(&client.apply(Action::FindRepositories, NOW));
    let repositories = |name| format!("/api/runners/{name}/repositories");
    let (first, second) = (repositories("tars1"), repositories("mac"));
    let read = [
        "/api/runners/tars1/clones",
        "/api/runners/mac/clones",
        &first,
    ];
    assert_eq!(paths(&asked), read);
    // Once is enough until all is read again.
    assert_eq!(calls(&client.apply(Action::FindRepositories, NOW)), []);

    let new = ("/work/handz", "git@github.com:N0xMare/handz.git");
    let known = ("/work/plak-2", "ssh://git@github.com/N0xMare/plak");
    let mut there = clones(&[known, new]);
    let remotes = &mut there["answer"]["clones"][1]["remotes"];
    let upstream = json!({"name": "upstream", "repository": "https://github.com/them/hands"});
    remotes.as_array_mut().unwrap().insert(0, upstream);
    tell(&mut client, &asked, read[0], there);
    let next = tell(
        &mut client,
        &asked,
        &first,
        answered(&json!({"kind": "not_logged_in"})),
    );
    assert_eq!(paths(&next), [&second]);
    assert!(!client.new_session().projects().has_github());
    let row = |name: &str| {
        json!({"name": name, "https": format!("https://github.com/{name}"),
            "ssh": format!("git@github.com:{name}.git"), "private": true})
    };
    let rows = [row("n0xmare/web"), row("n0xmare/rex")];
    let listed = json!({"kind": "listed", "repositories": rows, "truncated": false});
    assert_eq!(tell(&mut client, &next, &second, answered(&listed)), []);
    let projects = client.new_session().projects();
    assert!(projects.has_github() && projects.looking());
    let found = projects.found().iter();
    let found: Vec<_> = found.map(|row| (&*row.name, row.place.is_some())).collect();
    assert_eq!(found, [("handz", true), ("n0xmare/rex", false)]);

    // One login is enough.
    client.apply(Action::LoadNewSession, NOW);
    let asked = calls(&client.apply(Action::FindRepositories, NOW));
    assert_eq!(paths(&asked), [&first]);
    assert_eq!(tell(&mut client, &asked, &first, answered(&listed)), []);
}

#[test]
fn a_repository_becomes_a_project_and_is_picked() {
    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, Some("tars3"));
    let [(_, call)] = &asked[..] else {
        panic!("{asked:?}");
    };
    assert_eq!(call.revision.as_deref(), Some("0"));
    assert_eq!(call.body.as_ref().unwrap()["name"], "rex");
    tell(&mut client, &asked, &call.path, stored(call));
    assert_eq!(planned(&client), ("tars3", Some("/work/rex"), true));

    // A list from before it was saved says nothing of it.
    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, None);
    let machine = planned(&client).0.to_owned();
    let before = calls(&client.apply(Action::LoadNewSession, NOW));
    let (_, call) = &asked[0];
    let list = tell(&mut client, &asked, &call.path, stored(call));
    assert_eq!(paths(&list)[0], "/api/projects");
    tell(&mut client, &before, "/api/projects", projects());
    let plan = client.new_session().plan();
    assert_eq!(plan.project.as_ref().unwrap().name, "rex");
    assert_eq!(planned(&client).0, machine, "as it said while saving");

    // The list tells whether one without an answer worked.
    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, None);
    let list = fail(&mut client, &asked, NoAnswer::Unknown("late".into()));
    assert_eq!(paths(&list), ["/api/projects"]);
    assert!(client.new_session().plan().saving);
    let mut all = projects();
    all["projects"]
        .as_array_mut()
        .unwrap()
        .push(stored(&asked[0].1));
    tell(&mut client, &list, "/api/projects", all);
    let new = client.new_session();
    assert_eq!(new.plan().project.as_ref().unwrap().name, "rex");
    assert_eq!((new.not_saved(), new.plan().saving), (None, false));

    // Somebody else made one of the same repository, which does when it has
    // the folder that was asked for.
    for (machine, folders, does) in [
        (Some("tars3"), &[("tars3", "/work/rex")][..], true),
        (Some("tars3"), &[("tars3", "/work/not-mine")], false),
        (Some("tars3"), &[("tars1", "/work/rex")], false),
        (Some("tars3"), &[], false),
        (None, &[], true),
    ] {
        let (mut client, _) = with_projects(projects());
        let asked = add(&mut client, machine);
        let list = fail(&mut client, &asked, NoAnswer::Refused("taken".into()));
        let mut other = project("other", "theirs", folders);
        other["repository"] = json!("git@github.com:N0xMare/rex.git");
        let mut all = projects();
        all["projects"].as_array_mut().unwrap().push(other);
        tell(&mut client, &list, "/api/projects", all);
        let new = client.new_session();
        let theirs = new.plan().project.as_ref().map(|project| &*project.name);
        assert_eq!(theirs, does.then_some("theirs"), "{folders:?}");
        assert_eq!(new.not_saved(), (!does).then_some("taken"), "{folders:?}");
        if let Some(machine) = machine {
            assert_eq!(planned(&client).0, machine);
            assert_eq!(starts(&mut client), does, "{folders:?}");
        }
    }

    let (mut client, _) = with_projects(projects());
    let asked = add(&mut client, None);
    let said = format!("HTTP 409 from {}: taken", asked[0].1.path);
    let list = fail(&mut client, &asked, NoAnswer::Refused(said));
    tell(&mut client, &list, "/api/projects", projects());
    let new = client.new_session();
    assert_eq!(new.not_saved(), Some("taken"));
    assert_eq!(new.plan().gone, [Gone::Project("rex".into())]);
    assert!(!starts(&mut client));
}

#[test]
fn a_session_whose_clone_failed_can_be_prepared_again_as_it_was() {
    let (mut client, _) = with_projects(projects());
    let choose = |client: &mut Client| {
        let asked = picks(client, Pick::Machine("tars3-id".into()));
        if let [(_, call), ..] = &asked[..] {
            tell(client, &asked, &call.path, clones(&[]));
        }
    };
    choose(&mut client);
    picks(&mut client, Pick::Profile(Some("team".into())));
    let (kind, account) = ("claude".into(), "claude/two".into());
    picks(&mut client, Pick::Account(AccountChoice { kind, account }));
    let as_it_was = client.new_session().plan().clone();
    assert!(as_it_was.clones);
    let (ticket, _) = start(&mut client);
    answer_with(&mut client, ticket, Ok(created("failed")));
    let mut session = uses("failed", "tars3", "/work/plak");
    session.profile = Some("team".into());
    let project = json!({"id": PLAK, "name": "plak"});
    session.project = Some(serde_json::from_value(project).unwrap());
    client.apply(directory(true, vec![session]), NOW);

    // What was picked since makes way.
    picks(&mut client, Pick::Project(WEB.into()));
    let again = |client: &mut Client| {
        let session = "failed".into();
        client.apply(Action::PickAgain { session }, NOW)
    };
    again(&mut client);
    assert_eq!(client.new_session().plan(), &as_it_was);
    assert_eq!(client.new_session().task("failed"), Some("Fix it"));

    // Not over a start that may have worked.
    picks(&mut client, Pick::Project(WEB.into()));
    start(&mut client);
    lose(&mut client);
    assert_eq!(again(&mut client), []);
    let plan = client.new_session().plan();
    assert_eq!(plan.project.as_ref().unwrap().name, "web");
}

#[test]
fn saved_projects_stay_in_case_insensitive_order_with_id_tie_breaks() {
    let initial = json!({"projects": [
        project(API, "alpha", &[]),
        project(PLAK, "Beta", &[]),
        project(WEB, "zeta", &[]),
    ]});
    let (mut client, _) = with_projects(initial);
    let save = |client: &mut Client, url: &str, id: Option<&str>| {
        let repository = Repository::parse(url).unwrap();
        let asked = calls(&client.apply(
            Action::AddProject {
                repository,
                place: None,
            },
            NOW,
        ));
        let mut saved = stored(&asked[0].1);
        if let Some(id) = id {
            saved["id"] = json!(id);
        }
        tell(client, &asked, &asked[0].1.path, saved);
    };
    save(&mut client, "https://github.com/n0xmare/ant.git", None);
    save(&mut client, "https://github.com/n0xmare/Delta.git", None);
    let names = |client: &Client| {
        client
            .new_session()
            .projects()
            .list()
            .unwrap()
            .iter()
            .map(|project| project.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&client), ["alpha", "ant", "Beta", "Delta", "zeta"]);

    let low = "00000000-0000-4000-8000-000000000000";
    let high = "ffffffff-ffff-4000-8000-000000000000";
    save(&mut client, "https://github.com/other/beta.git", Some(low));
    save(&mut client, "https://github.com/third/BETA.git", Some(high));
    let pairs: Vec<_> = client
        .new_session()
        .projects()
        .list()
        .unwrap()
        .iter()
        .map(|project| (&*project.name, &*project.id))
        .collect();
    let betas: Vec<_> = pairs
        .into_iter()
        .filter(|(name, _)| name.eq_ignore_ascii_case("beta"))
        .collect();
    assert_eq!(betas, [("beta", low), ("Beta", PLAK), ("BETA", high)]);
}
