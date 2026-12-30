use std::sync::Arc;

use plakd_wire_types::v14::SessionRow;
use serde_json::{Value, json};

use super::*;

/// Noon, in Unix seconds, on a day the tests agree on.
pub(crate) const NOW: u64 = 1_800_000_000;

/// An idle session last active a minute ago, with `changes`.
pub(crate) fn row(session: &str, changes: Value) -> SessionRow {
    let mut row = json!({"session": session, "node": {"tree_id": session, "agent_id": session},
        "workspace": "/work/plak", "runner": {"name": "mac", "runner_id": "m"},
        "runner_status": {"status": "unknown"}, "attention": [],
        "cost_root": {"status": "unknown"},
        "cost_tree": {"cost": {"status": "unknown"}, "complete": false}, "activity_seq": 1,
        "archived": false, "superseded_by": null, "differences": [],
        "created_at": NOW - 90, "updated_at": NOW - 60, "residency": "resident",
        "activity": "idle", "live_work": {"children": 0, "processes": 0, "held_children": 0},
        "environment": "host"});
    let Value::Object(changes) = changes else {
        panic!("changes are an object");
    };
    row.as_object_mut().unwrap().extend(changes);
    serde_json::from_value(row).unwrap()
}

pub(crate) fn directory(snapshot: bool, rows: Vec<SessionRow>) -> Action {
    Action::Frame(HostFrame::Draft(Box::new(HostFrameV14::Directory {
        attachment: 1,
        seq: 1,
        snapshot,
        rows,
    })))
}

/// The list as each group's key and its session IDs.
fn listed(client: &Client) -> Vec<(GroupKey, Vec<&str>)> {
    let groups = client.sessions().groups().unwrap().iter();
    groups
        .map(|group| {
            let ids = group.sessions.iter().map(|session| &*session.row.session);
            (group.key.clone(), ids.collect())
        })
        .collect()
}

fn folder(name: &str) -> GroupKey {
    GroupKey::Folder(name.into())
}

#[test]
fn a_session_needs_you_before_it_works_and_works_while_anything_in_it_runs() {
    let work = |children, processes, held| {
        json!({"live_work": {"children": children, "processes": processes,
            "held_children": held}})
    };
    let mut client = Client::default();
    for (changes, status) in [
        (json!({}), Status::Idle),
        (json!({"activity": "stopped"}), Status::Stopped),
        (json!({"activity": "busy"}), Status::Working),
        (json!({"activity": "continuing"}), Status::Working),
        (work(2, 0, 0), Status::Working),
        (work(0, 1, 0), Status::Working),
        (work(1, 0, 1), Status::NeedsYou),
        (json!({"activity": "held_after_loss"}), Status::NeedsYou),
        (
            json!({"activity": "busy", "attention": [{"reason": "context_capacity", "since": 1}]}),
            Status::NeedsYou,
        ),
        // A note, not a request.
        (
            json!({"attention": [{"reason": "interrupted_by_upgrade", "since": 1}]}),
            Status::Idle,
        ),
    ] {
        client.apply(directory(true, vec![row("a", changes.clone())]), NOW);
        let session = client.sessions().get("a").unwrap();
        assert_eq!(session.status, status, "{changes}");
    }
    // What needs the user can run all the same, and archiving would not stop it.
    for (changes, runs) in [
        (work(0, 0, 1), false),
        (work(1, 0, 1), true),
        (work(0, 1, 1), true),
        (json!({"activity": "busy"}), true),
        (json!({"activity": "stopped"}), false),
    ] {
        client.apply(directory(true, vec![row("a", changes.clone())]), NOW);
        assert_eq!(
            client.sessions().get("a").unwrap().runs(),
            runs,
            "{changes}"
        );
    }
}

#[test]
fn a_session_that_needs_you_says_why() {
    let limit = json!({"reason": "usage_limit", "account": "claude/one", "since": 5});
    let because = |reason: &str| json!({"attention": [{"reason": reason, "since": 7}]});
    let mut client = Client::default();
    for (changes, need) in [
        (json!({}), None),
        (because("interrupted_by_upgrade"), None),
        (because("approval_needed"), Some(Need::Approval)),
        (because("credential_wait"), Some(Need::SignIn)),
        (because("context_capacity"), Some(Need::ContextFull)),
        (because("recovery_required"), Some(Need::Recovery)),
        (because("runner_unavailable"), Some(Need::MachineOffline)),
        (because("child_needs_operator"), Some(Need::SubAgent)),
        // The one that waits longest, and a note does not wait.
        (
            json!({"attention": [
                {"reason": "interrupted_by_upgrade", "since": 1},
                {"reason": "recovery_required", "since": 9},
                limit,
                {"reason": "context_capacity", "since": 7}]}),
            Some(Need::UsageLimit {
                account: "claude/one",
            }),
        ),
        // Without a reason from the host the row itself tells, and with a note
        // too.
        (
            json!({"attention": [{"reason": "interrupted_by_upgrade", "since": 1}],
                "live_work": {"children": 1, "processes": 0, "held_children": 1},
                "activity": "held_after_loss"}),
            Some(Need::SubAgent),
        ),
        (json!({"activity": "held_after_loss"}), Some(Need::HostLost)),
        (
            json!({"attention": [limit], "activity": "held_after_loss",
                "live_work": {"children": 1, "processes": 0, "held_children": 1}}),
            Some(Need::UsageLimit {
                account: "claude/one",
            }),
        ),
    ] {
        client.apply(directory(true, vec![row("a", changes.clone())]), NOW);
        let session = client.sessions().get("a").unwrap();
        assert_eq!(session.need(), need, "{changes}");
        assert_eq!(session.status == Status::NeedsYou, need.is_some());
    }
}

#[test]
fn a_session_is_called_by_its_title_or_what_was_last_said() {
    let mut client = Client::default();
    for (changes, title) in [
        (json!({}), None),
        (json!({"preview": "Done."}), Some("Done.")),
        (
            json!({"title": "Fix it", "preview": "Done."}),
            Some("Fix it"),
        ),
    ] {
        client.apply(directory(true, vec![row("a", changes)]), NOW);
        assert_eq!(client.sessions().get("a").unwrap().title(), title);
    }
}

#[test]
fn the_list_groups_by_folder_or_by_status_with_inactive_last() {
    let mut client = Client::default();
    let old = NOW - INACTIVE_AFTER;
    let rows = vec![
        row("idle", json!({"updated_at": NOW - 5})),
        // The same project in another place on another machine.
        row(
            "busy",
            json!({"workspace": "/Users/me/dev/plak/", "activity": "busy"}),
        ),
        row("web", json!({"workspace": "/work/clients"})),
        row("root", json!({"workspace": "/"})),
        row("old", json!({"updated_at": old})),
    ];
    assert_eq!(client.apply(directory(true, rows), NOW), [Change::Sessions]);
    assert_eq!(
        listed(&client),
        [
            (folder("/"), vec!["root"]),
            (folder("clients"), vec!["web"]),
            (folder("plak"), vec!["busy", "idle"]),
            (GroupKey::Inactive, vec!["old"]),
        ]
    );
    let by_status = Action::GroupBy(GroupBy::Status);
    let mut empty = Client::default();
    assert_eq!(empty.apply(by_status.clone(), NOW), [Change::Sessions]);
    assert_eq!(empty.sessions().grouped_by(), GroupBy::Status);
    assert_eq!(client.apply(by_status.clone(), NOW), [Change::Sessions]);
    assert_eq!(client.apply(by_status.clone(), NOW), []);
    assert_eq!(
        listed(&client),
        [
            (GroupKey::Status(Status::Working), vec!["busy"]),
            (GroupKey::Status(Status::Idle), vec!["idle", "root", "web"]),
            (GroupKey::Inactive, vec!["old"]),
        ]
    );
    // Each session still names its project.
    let name = |session| client.sessions().get(session).unwrap().project();
    assert_eq!(["busy", "web", "root"].map(name), ["plak", "clients", "/"]);
    // The switch also takes the time.
    let later = NOW + INACTIVE_AFTER;
    assert_eq!(client.apply(by_status, later), [Change::Sessions]);
    let quiet = vec!["idle", "root", "web", "old"];
    assert_eq!(
        listed(&client),
        [
            (GroupKey::Status(Status::Working), vec!["busy"]),
            (GroupKey::Inactive, quiet),
        ]
    );
}

#[test]
fn sessions_of_one_project_are_one_group_whatever_their_folders_are_named() {
    let of = |session: &str, workspace: &str, id: &str, name: &str| {
        let project = json!({"id": id, "name": name});
        row(session, json!({"workspace": workspace, "project": project}))
    };
    let named = |client: &Client| -> Vec<_> {
        let groups = client.sessions().groups().unwrap().iter();
        groups
            .map(|group| group.project().unwrap().to_owned())
            .collect()
    };
    let mut client = Client::default();
    let rows = vec![
        of("server", "/work/repo", "2", "api"),
        of("server-mac", "/Users/me/api-copy", "2", "api"),
        of("site", "/srv/repo", "1", "web"),
        row("none", json!({"workspace": "/tmp/repo"})),
    ];
    client.apply(directory(true, rows), NOW);
    let project = |id: &str| GroupKey::Project(id.into());
    assert_eq!(
        listed(&client),
        [
            (project("2"), vec!["server", "server-mac"]),
            (folder("repo"), vec!["none"]),
            (project("1"), vec!["site"]),
        ]
    );
    assert_eq!(named(&client), ["api", "repo", "web"]);
    // A new name moves the group and leaves it the same one.
    let mut renamed = of("server", "/work/repo", "2", "zeta");
    renamed.updated_at += 1;
    client.apply(directory(false, vec![renamed]), NOW);
    assert_eq!(named(&client), ["repo", "web", "zeta"]);
    let both = vec!["server", "server-mac"];
    assert_eq!(listed(&client)[2], (project("2"), both));
}

#[test]
fn only_a_quiet_session_becomes_inactive_and_only_after_a_day() {
    let since = |changes: Value| {
        let mut changes = changes;
        changes["updated_at"] = json!(NOW);
        changes
    };
    let mut client = Client::default();
    let rows = vec![
        row("idle", since(json!({}))),
        row("stopped", since(json!({"activity": "stopped"}))),
        row("busy", since(json!({"activity": "busy"}))),
        row(
            "needs",
            since(json!({"attention": [{"reason": "recovery_required", "since": 1}]})),
        ),
    ];
    assert_eq!(client.apply(Action::Tick, NOW), [], "nothing is loaded");
    assert!(client.sessions().groups().is_none());
    client.apply(directory(true, rows), NOW);
    assert_eq!(client.apply(Action::Tick, NOW + INACTIVE_AFTER - 1), []);
    // The host's clock can be ahead of this one.
    assert_eq!(client.apply(Action::Tick, NOW - 5), []);
    assert_eq!(
        client.apply(Action::Tick, NOW + INACTIVE_AFTER),
        [Change::Sessions]
    );
    assert_eq!(
        listed(&client),
        [
            (folder("plak"), vec!["needs", "busy"]),
            (GroupKey::Inactive, vec!["stopped", "idle"]),
        ]
    );
    // A clock that is set back makes them active again.
    assert_eq!(
        client.apply(Action::Tick, NOW + INACTIVE_AFTER - 1),
        [Change::Sessions]
    );
}

#[test]
fn the_list_is_arranged_again_only_when_a_session_turns_inactive() {
    let mut client = Client::default();
    let quiet = |session, since: u64| row(session, json!({"updated_at": NOW - since}));
    let rows = [("old", INACTIVE_AFTER + 9), ("next", 50), ("last", 20)];
    let rows = rows.map(|(session, since)| quiet(session, since));
    client.apply(directory(true, rows.into()), NOW);
    let place = |client: &Client| client.sessions().groups().unwrap().as_ptr();
    let mut was = place(&client);
    for (after, moved) in [
        (1, false),
        (INACTIVE_AFTER - 51, false),
        (INACTIVE_AFTER - 50, true),
        (INACTIVE_AFTER - 21, false),
        (INACTIVE_AFTER - 20, true),
        (9 * INACTIVE_AFTER, false),
    ] {
        let changes = client.apply(Action::Tick, NOW + after);
        assert_eq!(changes == [Change::Sessions], moved, "{after}");
        assert_eq!(place(&client) != was, moved, "{after}");
        was = place(&client);
    }
}

#[test]
fn a_directory_update_that_changes_nothing_does_not_arrange_the_list_again() {
    let mut client = Client::default();
    let place = |client: &Client| client.sessions().groups().unwrap().as_ptr();
    let rows = || ["a", "b"].map(|session| row(session, json!({})));
    let archived = || row("c", json!({"archived": true}));
    client.apply(directory(true, rows().into()), NOW);
    let was = place(&client);
    for (snapshot, told) in [
        (false, vec![row("b", json!({}))]),
        (false, vec![archived()]),
        (false, vec![]),
        (true, rows().into()),
    ] {
        assert_eq!(client.apply(directory(snapshot, told), NOW), []);
        assert_eq!(place(&client), was, "snapshot: {snapshot}");
    }
    // Each of these changes it: a session is gone, back, or inactive by now.
    let [a, b] = rows();
    for (snapshot, told, now, listed_as) in [
        (true, vec![a.clone()], NOW, GroupKey::Folder("plak".into())),
        (false, vec![b], NOW, GroupKey::Folder("plak".into())),
        (false, vec![a], NOW + INACTIVE_AFTER, GroupKey::Inactive),
    ] {
        let told = client.apply(directory(snapshot, told), now);
        assert_eq!(told, [Change::Sessions], "{now}");
        assert_eq!(listed(&client)[0].0, listed_as);
    }
}

#[test]
fn sessions_are_known_by_the_account_they_run_on() {
    let on = |id, account: Value, status: &str, quiet: u64| {
        let changes = json!({"account": account, "activity": status, "updated_at": NOW - quiet});
        row(id, changes)
    };
    let mut client = Client::default();
    let rows = vec![
        on("quiet", json!("claude/one"), "idle", 90),
        on("recent", json!("claude/one"), "idle", 10),
        on("works", json!("claude/one"), "busy", 500),
        on("other", json!("claude"), "idle", 5),
        // From a host, or since a time, that does not tell it.
        row("untold", json!({})),
    ];
    client.apply(directory(true, rows), NOW);
    let all = |client: &Client| -> Vec<(Option<String>, Vec<String>)> {
        let all = client.sessions().by_account().into_iter();
        let ids = |on: Vec<Arc<Session>>| on.iter().map(|at| at.row.session.clone()).collect();
        all.map(|(account, on)| (account, ids(on))).collect()
    };
    let told = |account: &str, on: &[&str]| {
        let on = on.iter().map(ToString::to_string).collect();
        (Some(account.to_owned()), on)
    };
    let untold = (None, vec!["untold".to_owned()]);
    assert_eq!(
        all(&client),
        [
            untold.clone(),
            told("claude", &["other"]),
            told("claude/one", &["works", "recent", "quiet"]),
        ]
    );
    // One of them moves.
    let moved = on("recent", json!("claude"), "idle", 1);
    client.apply(directory(false, vec![moved]), NOW);
    assert_eq!(
        all(&client),
        [
            untold,
            told("claude", &["recent", "other"]),
            told("claude/one", &["works", "quiet"]),
        ]
    );
}

#[test]
fn a_directory_update_changes_only_its_rows_and_a_snapshot_replaces_all() {
    let mut client = Client::default();
    client.apply(
        directory(true, vec![row("a", json!({})), row("b", json!({}))]),
        NOW,
    );
    assert_eq!(
        client.apply(directory(false, vec![row("b", json!({}))]), NOW),
        []
    );
    let titled = row("b", json!({"title": "New"}));
    assert_eq!(
        client.apply(directory(false, vec![titled]), NOW),
        [Change::Sessions]
    );
    assert_eq!(
        client.sessions().get("b").unwrap().row.title.as_deref(),
        Some("New")
    );
    let archived = row("a", json!({"archived": true}));
    client.apply(directory(false, vec![archived]), NOW);
    assert_eq!(listed(&client), [(folder("plak"), vec!["b"])]);
    client.apply(directory(true, vec![]), NOW);
    assert_eq!(listed(&client), []);
}

#[test]
fn working_sessions_do_not_swap_places_with_each_turn() {
    let mut client = Client::default();
    let busy = |session, created: u64, updated: u64| {
        let changes = json!({"activity": "busy", "created_at": created, "updated_at": updated});
        row(session, changes)
    };
    client.apply(
        directory(true, vec![busy("old", 1, 50), busy("new", 2, 40)]),
        NOW,
    );
    assert_eq!(listed(&client), [(folder("plak"), vec!["new", "old"])]);
    client.apply(directory(false, vec![busy("old", 1, 60)]), NOW);
    assert_eq!(listed(&client), [(folder("plak"), vec!["new", "old"])]);
}

#[test]
fn a_host_offers_what_its_latest_welcome_names() {
    let mut client = Client::default();
    let mut offers = |event| {
        let before = client.caps.clone();
        let changes = client.apply(Action::Link(event), NOW);
        let told = changes.contains(&Change::Link);
        assert!(
            told || client.caps == before,
            "a UI is told to read it again"
        );
        (client.offers("one"), client.offers("two"))
    };
    assert_eq!(offers(LinkEvent::Connecting), (false, false));
    let named =
        |caps: &[&str]| LinkEvent::Connected(caps.iter().map(|&cap| cap.to_owned()).collect());
    assert_eq!(offers(named(&["one"])), (true, false));
    assert_eq!(
        offers(LinkEvent::Lost("cut".into())),
        (true, false),
        "a page does not lose its parts while the app reconnects"
    );
    assert_eq!(offers(LinkEvent::Connecting), (true, false));
    assert_eq!(offers(named(&["two"])), (false, true));
    assert_eq!(offers(named(&[])), (false, false));
}

#[test]
fn only_what_cannot_have_happened_is_told_as_refused() {
    use plak_client::{Error, Refusal};
    let http = |status| Error::Http {
        status,
        path: "/api/settings".into(),
        body: String::new(),
    };
    let refusal =
        |refusal: Value| Error::Refused(Refusal(serde_json::from_value(refusal).unwrap()));
    let connect = Error::Connect {
        url: "http://plak".into(),
        source: "no route".into(),
    };
    for error in [
        Error::Auth { status: 401 },
        Error::Auth { status: 403 },
        connect,
        http(400),
        http(409),
        http(422),
        refusal(json!({"refusal": "malformed", "detail": "no such field"})),
    ] {
        let told = error.to_string();
        assert_eq!(NoAnswer::from(error), NoAnswer::Refused(told));
    }
    let told = http(404).to_string();
    assert_eq!(NoAnswer::from(http(404)), NoAnswer::Missing(told));
    let told = http(412).to_string();
    assert_eq!(NoAnswer::from(http(412)), NoAnswer::Outdated(told));
    for error in [
        http(408),
        http(499),
        http(500),
        http(502),
        http(503),
        http(504),
        Error::Timeout("the host's answer"),
        Error::Closed("the connection ended".into()),
        Error::Decode("not JSON".into()),
    ] {
        let told = error.to_string();
        assert_eq!(NoAnswer::from(error), NoAnswer::Unknown(told));
    }
    for pending in [
        json!({"refusal": "draft_pending", "client_id": ClientDraftId::new()}),
        json!({"refusal": "creation_pending"}),
    ] {
        let error = refusal(pending);
        let told = error.to_string();
        assert_eq!(NoAnswer::from(error), NoAnswer::Known(told));
    }
    let unknown = refusal(json!({"refusal": "session_unavailable",
        "detail": "outcome unknown; read state before retrying"}));
    let told = unknown.to_string();
    assert_eq!(NoAnswer::from(unknown), NoAnswer::Unknown(told));
    // The host has the message, sent another way.
    let bound = wire::REQUEST_ID_BOUND;
    let bound = refusal(json!({"refusal": "malformed", "detail": bound}));
    let told = bound.to_string();
    assert_eq!(NoAnswer::from(bound), NoAnswer::Bound(told));
}

#[test]
fn an_offline_link_stays_offline_since_the_loss_until_an_attempt_succeeds() {
    let mut client = Client::default();
    let mut link = |event, now| {
        let changed = client
            .apply(Action::Link(event), now)
            .contains(&Change::Link);
        (changed, client.link().clone())
    };
    let offline = |since, reason: &str| Link::Offline {
        since,
        reason: reason.into(),
    };
    let connected = || LinkEvent::Connected(Vec::new());
    assert_eq!(link(LinkEvent::Connecting, 1), (false, Link::Connecting));
    assert_eq!(link(connected(), 2), (true, Link::Connected));
    assert_eq!(
        link(LinkEvent::Lost("cut".into()), 3),
        (true, offline(3, "cut"))
    );
    assert_eq!(link(LinkEvent::Connecting, 4), (false, offline(3, "cut")));
    assert_eq!(
        link(LinkEvent::Lost("no route".into()), 5),
        (true, offline(3, "no route"))
    );
    assert_eq!(
        link(LinkEvent::Lost("no route".into()), 6),
        (false, offline(3, "no route"))
    );
    assert_eq!(link(LinkEvent::SignInNeeded, 7), (true, Link::SignInNeeded));
    assert_eq!(link(LinkEvent::Connecting, 8), (true, Link::Connecting));
    assert_eq!(
        link(LinkEvent::Lost("cut".into()), 9),
        (true, offline(9, "cut"))
    );
    assert_eq!(link(connected(), 10), (true, Link::Connected));
    let failed = Link::Failed {
        reason: "version".into(),
    };
    assert_eq!(
        link(LinkEvent::Failed("version".into()), 11),
        (true, failed)
    );
}

#[test]
fn opening_another_session_replaces_the_open_one() {
    let mut client = Client::default();
    let mut open = |session: &str| client.apply(Action::Open(session.into()), NOW);
    assert_eq!(open("a"), [Change::Open]);
    assert_eq!(open("a"), []);
    assert_eq!(open("b"), [Change::Open]);
    assert_eq!(client.open().unwrap().session(), "b");
}

#[test]
fn the_user_chooses_when_a_session_becomes_inactive() {
    let mut client = Client::default();
    let quiet = json!({"updated_at": NOW - 2 * INACTIVE_AFTER});
    client.apply(directory(true, vec![row("a", quiet)]), NOW);
    for (after, key, changes) in [
        (Some(INACTIVE_AFTER), GroupKey::Inactive, vec![]),
        (None, folder("plak"), vec![Change::Sessions]),
        (
            Some(2 * INACTIVE_AFTER),
            GroupKey::Inactive,
            vec![Change::Sessions],
        ),
        (
            Some(2 * INACTIVE_AFTER + 1),
            folder("plak"),
            vec![Change::Sessions],
        ),
    ] {
        assert_eq!(client.apply(Action::InactiveAfter(after), NOW), changes);
        assert_eq!(listed(&client), [(key, vec!["a"])], "{after:?}");
        assert_eq!(client.sessions().inactive_after(), after);
    }
}

#[test]
fn a_read_keeps_what_was_read_before_and_only_the_last_one_counts() {
    let read = |client: &mut Client| {
        let changes = client.apply(Action::Settings(SettingsAction::Load), NOW);
        let [Change::Call { ticket, call }, Change::Settings] = &changes[..] else {
            panic!("{changes:?}");
        };
        assert_eq!((call.method, &*call.path), ("GET", "/api/settings"));
        *ticket
    };
    let told = |name: &str| {
        let value = json!({"revision": "1", "document": {"templates": {name: {}}}});
        Ok(Body {
            value,
            revision: None,
        })
    };
    let state = |client: &Client| {
        let settings = client.settings();
        let first = settings.templates().next().map(|(name, _)| name.clone());
        (first, settings.error().is_some(), settings.loading())
    };
    let mut client = Client::default();
    let (first, second) = (read(&mut client), read(&mut client));
    assert_eq!(state(&client), (None, false, true));
    let called =
        |client: &mut Client, ticket, answer| client.apply(Action::Called { ticket, answer }, NOW);
    assert_eq!(called(&mut client, first, told("old")), []);
    assert_eq!(state(&client), (None, false, true));
    assert_eq!(called(&mut client, second, told("mac")), [Change::Settings]);
    assert_eq!(state(&client), (Some("mac".into()), false, false));

    let third = read(&mut client);
    called(&mut client, third, Err(NoAnswer::Unknown("timeout".into())));
    assert_eq!(state(&client), (Some("mac".into()), true, false));
    let fourth = read(&mut client);
    let unreadable = Ok(Body {
        value: json!({"document": {}}),
        revision: None,
    });
    called(&mut client, fourth, unreadable);
    assert_eq!(state(&client), (Some("mac".into()), true, false));
    let fifth = read(&mut client);
    called(&mut client, fifth, told("tars1"));
    assert_eq!(state(&client), (Some("tars1".into()), false, false));
}
