use plakd_wire_types::HostedSettings;

use super::*;
use crate::tests::NOW;
use crate::{Action, Change, Client};

/// Settings as a host sends them, with something this client does not know at
/// each level.
fn document() -> Value {
    let template = |account: &str, description: &str| {
        json!({"account": account, "model": format!("{account}-1"), "effort": "high",
            "processing_tier": null, "composition": "direct", "protocol": "auto",
            "description": description, "max_tier": "mutate", "tools": [], "spawns": [],
            "runner": null, "may_adopt": false, "delegation": "explicit", "cost_tier": null,
            "max_turns": null, "compaction_trigger_percent": null,
            "requires_native_mint": false, "show_model": false, "later": {"a": 1}})
    };
    let mut lead = template("claude", "");
    lead["spawns"] = json!(["scout"]);
    let main = json!({"root": "lead", "working_set": ["scout"], "root_composition": null});
    let mut named = main.clone();
    named["later"] = json!(true);
    json!({"revision": 1, "default_profile": main,
        "profiles": {"main": named,
            "solo": {"root": "lead", "working_set": [], "root_composition": null}},
        "templates": {"lead": lead, "scout": template("codex", "Finds things"),
            "spare": template("codex", "")},
        "prompts": {"variant": "parity"},
        "tools": {"web_search_max_uses": 5, "web_search_allowed_domains": [],
            "web_search_blocked_domains": [], "x_search_allowed_handles": []},
        "principals": ["me@home"], "subagents": true, "max_model_rounds": 100,
        "compaction_enabled": true, "compaction_trigger_percent": null,
        "line_tools": {"templates": {"spare": {"mcp": []}}}, "later": [1, 2]})
}

/// A host's settings, and a client that read them.
struct Host {
    client: Client,
    document: Value,
    revision: u32,
}

impl Host {
    fn new() -> Self {
        let mut host = Self {
            client: Client::default(),
            document: document(),
            revision: 7,
        };
        let asked = host.act(SettingsAction::Load);
        host.tell(asked);
        host
    }

    fn act(&mut self, action: SettingsAction) -> Option<(Ticket, Call)> {
        let changes = self.client.apply(Action::Settings(action), NOW);
        assert!(changes.contains(&Change::Settings));
        asked(changes)
    }

    fn set(&mut self, part: &Part, path: &'static str, to: &str) {
        let (part, to) = (part.clone(), Input::Text(to.into()));
        assert!(self.act(SettingsAction::Set { part, path, to }).is_none());
    }

    fn list(&mut self, part: &Part, path: &'static str, to: &[&str]) {
        let to = Input::List(to.iter().map(ToString::to_string).collect());
        let part = part.clone();
        self.act(SettingsAction::Set { part, path, to });
    }

    /// Edits `part` as `sets` say and saves it.
    fn saves(&mut self, part: &Part, sets: Sets) -> Option<(Ticket, Call)> {
        self.act(SettingsAction::Edit(part.clone()));
        for (path, to) in sets {
            let mut fields = part.fields().iter();
            let list = |field: &Field| field.path == *path && matches!(field.kind, Kind::List(..));
            if fields.any(list) {
                self.list(part, path, to);
            } else {
                self.set(part, path, to[0]);
            }
        }
        self.act(SettingsAction::Save(part.clone()))
    }

    fn answer(&mut self, ticket: Ticket, answer: Result<Body, NoAnswer>) -> Option<(Ticket, Call)> {
        asked(self.client.apply(Action::Called { ticket, answer }, NOW))
    }

    fn body(&self) -> Body {
        Body {
            value: json!({"revision": self.revision.to_string(), "document": self.document}),
            revision: None,
        }
    }

    /// Answers a read.
    fn tell(&mut self, asked: Option<(Ticket, Call)>) {
        let (ticket, call) = asked.unwrap();
        assert_eq!((call.method, &*call.path), ("GET", "/api/settings"));
        let body = self.body();
        assert!(self.answer(ticket, Ok(body)).is_none());
    }

    /// Takes a save as the real host does, and answers it.
    fn take(&mut self, asked: Option<(Ticket, Call)>) {
        let (ticket, call) = asked.expect("a save");
        assert_eq!(call.revision, Some(self.revision.to_string()));
        self.document = call.body.unwrap();
        self.revision += 1;
        let mut known = self.document.clone();
        without_later(&mut known);
        serde_json::from_value::<HostedSettings>(known).expect("a document the host takes");
        let body = self.body();
        assert!(self.answer(ticket, Ok(body)).is_none());
    }

    fn draft(&self, part: &Part) -> &Draft {
        self.client.settings().draft(part).expect("an edit")
    }
}

fn asked(changes: Vec<Change>) -> Option<(Ticket, Call)> {
    changes.into_iter().find_map(|change| match change {
        Change::Call { ticket, call } => Some((ticket, call)),
        _ => None,
    })
}

fn without_later(value: &mut Value) {
    if let Value::Object(fields) = value {
        fields.remove("later");
        fields.values_mut().for_each(without_later);
    }
}

fn profile(name: &str) -> Part {
    Part::Profile(Some(name.into()))
}

fn template(name: &str) -> Part {
    Part::Template(Some(name.into()))
}

#[test]
fn a_save_changes_what_was_edited_and_nothing_else() {
    let mut host = Host::new();
    let (scout, mut expected) = (template("scout"), document());
    host.act(SettingsAction::Edit(Part::Host));
    host.act(SettingsAction::Edit(scout.clone()));
    assert!(!host.draft(&Part::Host).changed());
    host.set(&Part::Host, "/max_model_rounds", " 250 ");
    host.set(&Part::Host, "/orchestration/max_depth", "2");
    host.set(&scout, "/max_turns", "9");

    let saved = host.act(SettingsAction::Save(Part::Host));
    assert!(host.client.settings().saving());
    // One save at a time: its revision would be out of date.
    assert!(host.act(SettingsAction::Save(scout.clone())).is_none());
    host.take(saved);
    expected["max_model_rounds"] = json!(250);
    expected["orchestration"] = json!({"max_depth": 2});
    assert_eq!(host.document, expected);
    assert!(host.client.settings().draft(&Part::Host).is_none());

    // The other edit is still there, on top of the first.
    let saved = host.act(SettingsAction::Save(scout));
    host.take(saved);
    expected["templates"]["scout"]["max_turns"] = json!(9);
    assert_eq!(host.document, expected);

    // A table without a value of its own is left out, for the host's defaults.
    host.act(SettingsAction::Edit(Part::Host));
    host.set(&Part::Host, "/orchestration/max_depth", "");
    let saved = host.act(SettingsAction::Save(Part::Host));
    host.take(saved);
    expected.as_object_mut().unwrap().remove("orchestration");
    assert_eq!(host.document, expected);
}

#[test]
fn an_edit_moves_onto_what_another_device_saved_first() {
    let mut host = Host::new();
    host.act(SettingsAction::Edit(Part::Host));
    host.set(&Part::Host, "/max_model_rounds", "250");
    host.set(&Part::Host, "/tools/web_search_max_uses", "9");
    host.set(&Part::Host, "/compaction_trigger_percent", "80");
    host.document["max_model_rounds"] = json!(50);
    host.document["compaction_trigger_percent"] = json!(80);
    host.document["subagents"] = json!(false);
    host.revision = 8;

    let (ticket, call) = host.act(SettingsAction::Save(Part::Host)).unwrap();
    assert_eq!(call.revision.as_deref(), Some("7"));
    let again = host.answer(ticket, Err(NoAnswer::Outdated("changed".into())));
    host.tell(again);
    let draft = host.draft(&Part::Host);
    assert_eq!(draft.failed(), Some(&NotSaved::Outdated));
    assert_eq!(draft.value("/max_model_rounds"), Some(&json!(250)));
    assert_eq!(draft.value("/subagents"), Some(&json!(false)));
    // Not the one that only this device changed, nor the one both chose alike.
    let both: Vec<_> = draft.both().collect();
    assert_eq!(both, [("/max_model_rounds", Some(&json!(50)))]);

    let mut expected = host.document.clone();
    let saved = host.act(SettingsAction::Save(Part::Host));
    host.take(saved);
    expected["max_model_rounds"] = json!(250);
    expected["tools"]["web_search_max_uses"] = json!(9);
    assert_eq!(host.document, expected);
}

#[test]
fn an_edit_of_what_another_device_deleted_can_make_it_again() {
    let mut host = Host::new();
    let solo = profile("solo");
    host.act(SettingsAction::Edit(solo.clone()));
    host.set(&solo, "/summary", "Alone");
    host.document["profiles"]
        .as_object_mut()
        .unwrap()
        .remove("solo");
    let asked = host.act(SettingsAction::Load);
    host.tell(asked);
    assert!(host.draft(&solo).gone() && host.draft(&solo).changed());
    let saved = host.act(SettingsAction::Save(solo));
    host.take(saved);
    assert_eq!(host.document["profiles"]["solo"]["summary"], "Alone");
}

#[test]
fn a_save_without_an_answer_is_over_once_the_host_has_it() {
    let mut host = Host::new();
    for arrives in [false, true] {
        host.act(SettingsAction::Edit(Part::Host));
        host.set(&Part::Host, "/max_model_rounds", "250");
        let (ticket, call) = host.act(SettingsAction::Save(Part::Host)).unwrap();
        let again = host.answer(ticket, Err(NoAnswer::Unknown("no answer".into())));
        let failed = host.draft(&Part::Host).failed();
        assert_eq!(failed, Some(&NotSaved::Unsure("no answer".into())));
        if arrives {
            host.document = call.body.unwrap();
        }
        host.tell(again);
        let settings = host.client.settings();
        assert_eq!(settings.draft(&Part::Host).is_none(), arrives);
    }
}

fn no_answer() -> Result<Body, NoAnswer> {
    Err(NoAnswer::Unknown("no answer".into()))
}

const ROUNDS: &str = "/max_model_rounds";

#[test]
fn what_is_typed_after_a_save_without_an_answer_is_held_against_what_the_host_has() {
    // The host has 100 and is sent 250. Whether it takes that, what another
    // device then makes of it, what is typed here, and what is left to save.
    type Case = (
        bool,
        Option<u64>,
        Option<&'static str>,
        Option<u64>,
        &'static str,
    );
    let cases: [Case; 11] = [
        (true, None, None, None, "it is saved"),
        (true, None, Some("100"), Some(100), "a correction"),
        (true, None, Some("300"), Some(300), "a correction"),
        (false, None, None, Some(250), "lost"),
        (false, None, Some("100"), None, "nothing is left of it"),
        (false, None, Some("300"), Some(300), "lost"),
        // Nobody can tell whether the host ever had 250.
        (true, Some(50), None, Some(250), "both"),
        (true, Some(50), Some("100"), Some(100), "both"),
        (false, Some(50), Some("100"), Some(100), "both"),
        (false, Some(50), Some("300"), Some(300), "both"),
        (true, Some(50), Some("50"), None, "both chose the same"),
    ];
    for (lands, theirs, typed, left, why) in cases {
        let case = format!("{lands} {theirs:?} {typed:?}: {why}");
        let mut host = Host::new();
        let (ticket, call) = host.saves(&Part::Host, &[(ROUNDS, &["250"])]).unwrap();
        let again = host.answer(ticket, no_answer());
        if let Some(typed) = typed {
            host.set(&Part::Host, ROUNDS, typed);
        }
        assert!(host.draft(&Part::Host).changed(), "not known yet, {case}");
        if lands {
            host.document = call.body.unwrap();
            host.revision += 1;
        }
        if let Some(theirs) = theirs {
            host.document["max_model_rounds"] = json!(theirs);
            host.revision += 1;
        }
        // Something else that changed is no part of this.
        host.document["subagents"] = json!(false);
        host.tell(again);
        let Some(left) = left else {
            assert!(host.client.settings().drafts().is_empty(), "{case}");
            continue;
        };
        let draft = host.draft(&Part::Host);
        assert!(draft.changed(), "{case}");
        assert_eq!(draft.value(ROUNDS), Some(&json!(left)), "{case}");
        assert_eq!(draft.value("/subagents"), Some(&json!(false)), "{case}");
        let both: Vec<_> = draft.both().map(|(_, theirs)| theirs.cloned()).collect();
        let theirs: Vec<_> = theirs
            .map(|theirs| Some(json!(theirs)))
            .into_iter()
            .collect();
        assert_eq!(both, theirs, "{case}");
        let warned = draft.failed().is_some();
        assert_eq!(warned, why != "a correction", "{case}");
        let saved = host.act(SettingsAction::Save(Part::Host));
        host.take(saved);
        assert_eq!(host.document["max_model_rounds"], json!(left), "{case}");
        assert!(host.client.settings().drafts().is_empty(), "{case}");
    }
}

#[test]
fn a_new_name_whose_save_got_no_answer_is_found_at_the_host() {
    for (part, name) in [
        (Part::Profile(None), "new"),
        (profile("solo"), "alone"),
        (Part::Template(None), "new"),
        (template("scout"), "finder"),
    ] {
        let (path, lead): (_, Sets) = match part {
            Part::Profile(_) => ("/summary", &[("/root", &["lead"])]),
            _ => (
                "/description",
                &[("/account", &["codex"]), ("/model", &["m"])],
            ),
        };
        let saved = match part {
            Part::Profile(_) => profile(name),
            _ => template(name),
        };
        for (lands, theirs, typed) in [
            (true, false, false),
            (true, false, true),
            (true, true, true),
            (false, false, false),
            (false, false, true),
        ] {
            let case = format!("{part:?} {lands} {theirs} {typed}");
            let mut host = Host::new();
            host.act(SettingsAction::Edit(part.clone()));
            host.set(&part, NAME, name);
            host.set(&part, path, "One");
            let (ticket, call) = host.saves(&part, lead).unwrap();
            let again = host.answer(ticket, no_answer());
            if typed {
                host.set(&part, path, "Two");
            }
            if lands {
                host.document = call.body.unwrap();
                host.revision += 1;
            }
            if theirs {
                let table = part.table().trim_start_matches('/');
                host.document[table][name][path.trim_start_matches('/')] = json!("Three");
            }
            host.tell(again);
            if lands && !typed {
                assert!(host.client.settings().drafts().is_empty(), "{case}");
                continue;
            }
            // It is an edit of what the host has now, under its new name.
            let now = if lands { &saved } else { &part };
            let draft = host.draft(now);
            assert_eq!(host.client.settings().drafts().len(), 1, "{case}");
            let wanted = if typed { "Two" } else { "One" };
            assert_eq!(draft.value(path), Some(&json!(wanted)), "{case}");
            assert_eq!(draft.name(), name, "{case}");
            assert_eq!(draft.both().count(), usize::from(theirs), "{case}");
            assert_eq!(draft.failed().is_none(), lands, "{case}");
            let asked = host.act(SettingsAction::Save(now.clone()));
            host.take(asked);
            let has = saved.of(&host.document, name).unwrap();
            assert_eq!(text(has, path), wanted, "{case}");
            assert!(host.client.settings().drafts().is_empty(), "{case}");
        }
    }
}

#[test]
fn a_save_without_an_answer_stays_open_until_a_read_works() {
    let mut host = Host::new();
    let (ticket, call) = host.saves(&Part::Host, &[(ROUNDS, &["250"])]).unwrap();
    let (read, _) = host.answer(ticket, no_answer()).unwrap();
    host.set(&Part::Host, ROUNDS, "100");
    host.document = call.body.unwrap();
    host.revision += 1;
    host.answer(read, Err(NoAnswer::Refused("busy".into())));
    let draft = host.draft(&Part::Host);
    assert!(draft.changed() && matches!(draft.failed(), Some(NotSaved::Unsure(_))));
    let asked = host.act(SettingsAction::Load);
    host.tell(asked);
    let draft = host.draft(&Part::Host);
    assert!(draft.changed() && draft.failed().is_none());
    assert_eq!(draft.value(ROUNDS), Some(&json!(100)));
}

#[test]
fn a_correction_outlives_a_second_save() {
    let outdated = || Err(NoAnswer::Outdated("changed".into()));
    let refused = || Err(NoAnswer::Refused("no".into()));
    // The first save landed without an answer, and the second did not land.
    for second in [outdated, no_answer, refused] {
        let mut host = Host::new();
        let (ticket, call) = host.saves(&Part::Host, &[(ROUNDS, &["250"])]).unwrap();
        host.answer(ticket, no_answer());
        host.document = call.body.unwrap();
        host.revision += 1;
        let (ticket, _) = host.saves(&Part::Host, &[(ROUNDS, &["100"])]).unwrap();
        let again = host.answer(ticket, second());
        host.tell(again);
        let draft = host.draft(&Part::Host);
        assert!(draft.changed() && draft.both().count() == 0);
        assert_eq!(draft.value(ROUNDS), Some(&json!(100)));
    }
}

#[test]
fn a_save_that_is_tried_again_undoes_nothing_of_another_device() {
    let scout = template("scout");
    let cases: [(&Part, &'static str, &str, Sets); 2] = [
        (&Part::Host, ROUNDS, "100", &[(ROUNDS, &["250"])]),
        (&scout, "/max_turns", "", &[("/max_turns", &["9"])]),
    ];
    // When the client asks for the settings: before the save, or while it runs.
    for (part, path, was, sets) in cases {
        for (before, answer) in [
            (true, no_answer()),
            (false, no_answer()),
            (false, Err(NoAnswer::Refused("no".into()))),
        ] {
            let refused = matches!(answer, Err(NoAnswer::Refused(_)));
            let mut host = Host::new();
            let early = before.then(|| host.act(SettingsAction::Load)).flatten();
            let (ticket, call) = host.saves(part, sets).unwrap();
            host.set(part, path, was);
            if !refused {
                host.document = call.body.unwrap();
                host.revision += 1;
            }
            host.document["templates"]["lead"]["description"] = json!("Theirs");
            host.document["later"] = json!([3]);
            host.revision += 1;
            let late = host.act(SettingsAction::Load);
            for (ticket, _) in early.into_iter().chain(late) {
                let body = host.body();
                host.answer(ticket, Ok(body));
            }
            assert!(host.draft(part).changed(), "it is not known yet");
            let (read, _) = host.answer(ticket, answer).unwrap();
            host.answer(read, Err(NoAnswer::Refused("busy".into())));
            // It was made for what the client knew then, and the host says so.
            if let Some((ticket, call)) = host.act(SettingsAction::Save(part.clone())) {
                assert_eq!(call.revision.as_deref(), Some("7"));
                let again = host.answer(ticket, Err(NoAnswer::Outdated("changed".into())));
                host.tell(again);
            }
            if !refused {
                assert!(host.draft(part).changed());
                let saved = host.act(SettingsAction::Save(part.clone()));
                host.take(saved);
            }
            let has = part.of(&host.document, "scout").unwrap();
            assert_eq!(at(has, path).map_or(String::new(), Value::to_string), was);
            let theirs = &host.document["templates"]["lead"]["description"];
            assert_eq!(
                (theirs, &host.document["later"]),
                (&json!("Theirs"), &json!([3]))
            );
        }
    }
}

#[test]
fn a_read_that_is_asked_for_during_a_save_comes_once_after_it() {
    for (before, answer) in [
        (false, None),
        (true, None),
        (false, Some(no_answer())),
        (false, Some(Err(NoAnswer::Refused("no".into())))),
    ] {
        let mut host = Host::new();
        // One that still runs when the save starts, or two while it runs.
        let early = before.then(|| host.act(SettingsAction::Load)).flatten();
        let (ticket, call) = host.saves(&Part::Host, &[(ROUNDS, &["250"])]).unwrap();
        if !before {
            assert!(host.act(SettingsAction::Load).is_none());
            assert!(host.act(SettingsAction::Load).is_none());
        }
        host.document = call.body.unwrap();
        host.revision += 1;
        let saved = host.body();
        host.document["templates"]["scout"]["description"] = json!("Theirs");
        host.revision += 1;
        let answer = answer.unwrap_or(Ok(saved));
        let changes = host.client.apply(Action::Called { ticket, answer }, NOW);
        let calls = changes
            .iter()
            .filter(|change| matches!(change, Change::Call { .. }));
        assert_eq!(calls.count(), 1);
        let read = asked(changes);
        if let Some((ticket, _)) = early {
            let body = host.body();
            host.answer(ticket, Ok(body));
        }
        host.tell(read);
        let scout = template("scout");
        let has = scout.of(host.client.settings().document().unwrap(), "scout");
        assert_eq!(text(has.unwrap(), "/description"), "Theirs");
        // The next save has nothing to put off.
        let saved = host.saves(&Part::Host, &[(ROUNDS, &["300"])]);
        host.take(saved);
    }
}

#[test]
fn an_answer_that_cannot_be_read_tells_nothing_of_a_save() {
    let mut host = Host::new();
    let unreadable = || Body {
        value: json!({"revision": "8"}),
        revision: None,
    };
    let (ticket, _) = host.saves(&Part::Host, &[(ROUNDS, &["250"])]).unwrap();
    let (read, _) = host.answer(ticket, no_answer()).unwrap();
    host.set(&Part::Host, ROUNDS, "100");
    host.answer(read, Ok(unreadable()));
    let draft = host.draft(&Part::Host);
    assert!(draft.changed() && matches!(draft.failed(), Some(NotSaved::Unsure(_))));
    // Nor of what is saved without an edit.
    let (ticket, _) = host.act(SettingsAction::Delete(profile("solo"))).unwrap();
    let (read, _) = host.answer(ticket, no_answer()).unwrap();
    host.answer(read, Ok(unreadable()));
    let failed = host.client.settings().failed();
    assert!(matches!(failed, Some(NotSaved::Unsure(_))));
}

#[test]
fn what_is_typed_while_a_save_runs_is_kept() {
    let mut host = Host::new();
    for (part, saved) in [
        (Part::Host, Part::Host),
        (profile("solo"), profile("alone")),
        (Part::Profile(None), profile("new")),
    ] {
        let (path, first, second) = match &part {
            Part::Host => ("/max_model_rounds", "250", "300"),
            _ => ("/summary", "One", "One more"),
        };
        host.act(SettingsAction::Edit(part.clone()));
        host.set(&part, NAME, saved.name().unwrap_or_default());
        host.set(&part, "/root", "lead");
        host.set(&part, path, first);
        let asked = host.act(SettingsAction::Save(part.clone()));
        host.set(&part, path, second);
        host.take(asked);
        let draft = host.draft(&saved);
        assert!(draft.changed());
        assert_eq!(draft.both().count(), 0);
        let asked = host.act(SettingsAction::Save(saved.clone()));
        host.take(asked);
        assert!(host.client.settings().drafts().is_empty());
        let name = saved.name().unwrap_or_default();
        let has = saved.of(&host.document, name).unwrap();
        assert_eq!(shown(at(has, path)), second);
    }
    assert!(host.document["profiles"].get("solo").is_none());
}

/// A text or a number as it was typed.
fn shown(value: Option<&Value>) -> String {
    let value = value.unwrap();
    value.as_str().map_or(value.to_string(), str::to_owned)
}

#[test]
fn the_default_profile_is_a_copy_that_follows_only_its_own() {
    let mut host = Host::new();
    assert_eq!(host.client.settings().default_profile(), Some("main"));
    for (name, set, default) in [
        ("solo", "plakous-default", json!(null)),
        ("main", "direct", json!("direct")),
    ] {
        host.act(SettingsAction::Edit(profile(name)));
        host.set(&profile(name), "/root_composition", set);
        let saved = host.act(SettingsAction::Save(profile(name)));
        host.take(saved);
        let held = &host.document["default_profile"]["root_composition"];
        assert_eq!(*held, default, "{name}");
        assert_eq!(host.client.settings().default_profile(), Some("main"));
    }
    let saved = host.act(SettingsAction::SetDefault("solo".into()));
    host.take(saved);
    let (default, solo) = (
        &host.document["default_profile"],
        &host.document["profiles"]["solo"],
    );
    assert_eq!(default["working_set"], solo["working_set"]);
    assert_eq!(host.client.settings().default_profile(), Some("solo"));
    // It stays what new sessions use.
    let before = default.clone();
    let saved = host.act(SettingsAction::Delete(profile("solo")));
    host.take(saved);
    assert_eq!(host.document["default_profile"], before);
    assert_eq!(host.client.settings().default_profile(), None);
}

#[test]
fn the_default_keeps_what_only_the_host_knows() {
    let mut host = Host::new();
    let main = profile("main");
    host.act(SettingsAction::Edit(main.clone()));
    host.set(&main, "/summary", "Everyday work");
    host.document["default_profile"]["later"] = json!(42);
    host.revision += 1;
    let (ticket, _) = host.act(SettingsAction::Save(main.clone())).unwrap();
    let again = host.answer(ticket, Err(NoAnswer::Outdated("changed".into())));
    host.tell(again);
    let saved = host.act(SettingsAction::Save(main));
    host.take(saved);
    let default = &host.document["default_profile"];
    assert_eq!(default["summary"], "Everyday work");
    assert_eq!(default["later"], 42);
    let saved = host.act(SettingsAction::SetDefault("solo".into()));
    host.take(saved);
    let default = &host.document["default_profile"];
    assert_eq!(
        *default,
        json!({"root": "lead", "working_set": [], "later": 42})
    );
}

#[test]
fn an_edit_goes_with_its_profile_only_once_the_host_deleted_that() {
    let unknown = || NoAnswer::Unknown("no answer".into());
    for (answer, deletes, kept) in [
        (None, true, false),
        (Some(NoAnswer::Refused("no".into())), false, true),
        (Some(NoAnswer::Outdated("changed".into())), false, true),
        (Some(unknown()), false, true),
        (Some(unknown()), true, false),
    ] {
        let (mut host, solo) = (Host::new(), profile("solo"));
        host.act(SettingsAction::Edit(solo.clone()));
        host.set(&solo, "/summary", "Alone");
        let (ticket, call) = host.act(SettingsAction::Delete(solo.clone())).unwrap();
        assert!(host.draft(&solo).changed());
        if deletes {
            host.document = call.body.unwrap();
        }
        let case = format!("{answer:?}, {deletes}");
        let answer = answer.map_or_else(|| Ok(host.body()), Err);
        if let Some(again) = host.answer(ticket, answer) {
            host.tell(Some(again));
        }
        let settings = host.client.settings();
        assert_eq!(settings.draft(&solo).is_some(), kept, "{case}");
        // One that another device deletes later is not what was asked here.
        if kept {
            let profiles = host.document["profiles"].as_object_mut();
            profiles.unwrap().remove("solo");
            let asked = host.act(SettingsAction::Load);
            host.tell(asked);
            assert!(host.draft(&solo).gone(), "{case}");
        }
    }
}

#[test]
fn an_edit_outlives_a_delete_that_another_device_made_void() {
    let (mut host, solo) = (Host::new(), profile("solo"));
    host.act(SettingsAction::Edit(solo.clone()));
    host.set(&solo, "/summary", "Alone");
    let (ticket, _) = host.act(SettingsAction::Delete(solo.clone())).unwrap();
    // It got another name there, and nothing was deleted here.
    let profiles = host.document["profiles"].as_object_mut().unwrap();
    let renamed = profiles.remove("solo").unwrap();
    profiles.insert("alone".into(), renamed);
    let again = host.answer(ticket, Err(NoAnswer::Outdated("changed".into())));
    host.tell(again);
    let draft = host.draft(&solo);
    assert!(draft.gone());
    assert_eq!(draft.value("/summary"), Some(&json!("Alone")));
}

#[test]
fn what_is_typed_after_a_delete_was_confirmed_is_kept() {
    for unsure in [false, true] {
        let (mut host, solo) = (Host::new(), profile("solo"));
        host.act(SettingsAction::Edit(solo.clone()));
        host.set(&solo, "/summary", "Alone");
        let (ticket, call) = host.act(SettingsAction::Delete(solo.clone())).unwrap();
        host.document = call.body.unwrap();
        let mut again = None;
        if unsure {
            again = host.answer(ticket, Err(NoAnswer::Unknown("no answer".into())));
        }
        host.set(&solo, "/summary", "Not so fast");
        if unsure {
            host.tell(again);
        } else {
            let body = host.body();
            host.answer(ticket, Ok(body));
        }
        let draft = host.draft(&solo);
        assert!(draft.gone() && draft.changed(), "{unsure}");
        assert_eq!(draft.value("/summary"), Some(&json!("Not so fast")));
    }
}

#[test]
fn what_no_session_can_start_with_is_not_made_default() {
    type Break = fn(&mut Value);
    let cases: [(Break, &str); 5] = [
        (
            |all| all["profiles"]["solo"]["root"] = json!(null),
            "Choose one",
        ),
        (
            |all| all["profiles"]["solo"]["root"] = json!("gone"),
            "“gone”",
        ),
        (
            |all| all["profiles"]["solo"]["working_set"] = json!(["gone"]),
            "“gone”",
        ),
        (
            |all| all["templates"]["lead"]["spawns"] = json!(["gone"]),
            "“gone”",
        ),
        (
            |all| {
                all["templates"]["scout"]["protocol"] = json!("chat");
                all["profiles"]["solo"]["working_set"] = json!(["scout"]);
            },
            "scout cannot start",
        ),
    ];
    for (breaks, said) in cases {
        let mut host = Host::new();
        breaks(&mut host.document);
        let asked = host.act(SettingsAction::Load);
        host.tell(asked);
        let saved = host.act(SettingsAction::SetDefault("solo".into()));
        assert!(saved.is_none(), "{said}");
        let failed = host.client.settings().failed();
        let told = matches!(failed, Some(NotSaved::Unfit(why)) if why.contains(said));
        assert!(told, "{said}: {failed:?}");
    }
}

#[test]
fn a_lead_that_got_another_name_meanwhile_is_not_saved() {
    let (mut host, new, scout) = (Host::new(), Part::Profile(None), template("scout"));
    host.act(SettingsAction::Edit(new.clone()));
    host.set(&new, NAME, "quick");
    host.set(&new, "/root", "scout");
    host.act(SettingsAction::Edit(scout.clone()));
    host.set(&scout, NAME, "finder");
    let saved = host.act(SettingsAction::Save(scout));
    host.take(saved);
    assert!(host.act(SettingsAction::Save(new.clone())).is_none());
    let problem = host.draft(&new).problem("/root");
    assert_eq!(problem, Some("There is no agent template “scout”."));
}

#[test]
fn a_new_name_of_a_template_is_followed_and_a_used_one_is_not_deleted() {
    let mut host = Host::new();
    let scout = template("scout");
    let uses = [Use::Profile("main"), Use::Template("lead")];
    assert_eq!(host.client.settings().uses("scout"), uses);
    assert!(host.act(SettingsAction::Delete(scout.clone())).is_none());

    host.act(SettingsAction::Edit(scout.clone()));
    host.set(&scout, NAME, "finder");
    let saved = host.act(SettingsAction::Save(scout));
    host.take(saved);
    let document = &host.document;
    assert_eq!(
        document["default_profile"]["working_set"],
        json!(["finder"])
    );
    assert_eq!(
        document["profiles"]["main"]["working_set"],
        json!(["finder"])
    );
    assert_eq!(document["templates"]["lead"]["spawns"], json!(["finder"]));
    assert!(document["templates"].get("scout").is_none());

    // The owner's tools name this one, and only the owner changes those.
    let spare = template("spare");
    assert_eq!(host.client.settings().uses("spare"), [Use::OwnerTools]);
    host.act(SettingsAction::Edit(spare.clone()));
    host.set(&spare, NAME, "other");
    assert!(host.act(SettingsAction::Save(spare.clone())).is_none());
    assert!(host.draft(&spare).problem(NAME).is_some());
}

#[test]
fn a_copy_and_a_new_part_get_a_name_that_is_free() {
    let mut host = Host::new();
    let new = Part::Template(None);
    for name in ["scout-copy", "scout-copy-2"] {
        host.act(SettingsAction::Duplicate(template("scout")));
        assert_eq!(host.draft(&new).name(), name);
        let saved = host.act(SettingsAction::Save(new.clone()));
        host.take(saved);
        assert_eq!(
            host.document["templates"][name],
            document()["templates"]["scout"]
        );
    }
    host.act(SettingsAction::Edit(new.clone()));
    assert!(!host.draft(&new).changed());
    assert!(host.act(SettingsAction::Save(new.clone())).is_none());
    for path in [NAME, "/account", "/model"] {
        assert!(host.draft(&new).problem(path).is_some(), "{path}");
    }
    host.set(&new, NAME, "scout");
    host.set(&new, "/account", "claude");
    host.set(&new, "/model", "opus");
    assert!(host.draft(&new).changed());
    assert!(host.act(SettingsAction::Save(new.clone())).is_none());
    let problem = host.draft(&new).problem(NAME);
    assert_eq!(problem, Some("This name is in use."));
    host.set(&new, NAME, "writer");
    let saved = host.act(SettingsAction::Save(new));
    host.take(saved);
    let models = host.client.settings().models("claude");
    assert_eq!(models.into_iter().collect::<Vec<_>>(), ["claude-1", "opus"]);
}

#[test]
fn values_are_checked_before_a_save_at_both_ends_of_their_range() {
    let (host, main, scout) = (Part::Host, profile("main"), template("scout"));
    let long = "é".repeat(65);
    for (part, path, good, bad) in [
        (&host, "/max_model_rounds", "1024", "1025"),
        (&host, "/max_model_rounds", "1", "0"),
        (&host, "/max_model_rounds", "1", ""),
        (&host, "/max_model_rounds", "1", "many"),
        (&host, "/compaction_trigger_percent", "", "101"),
        (&host, "/tools/web_search_max_uses", "20", "21"),
        (&host, "/orchestration/max_depth", "4", "5"),
        (&host, "/orchestration/max_children", "64", "65"),
        (&host, "/orchestration/max_nodes", "65", "66"),
        (&main, "/display_name", &long[2..], &long),
        (&main, "/summary", "One line", "Two\tcolumns"),
        (&main, NAME, "Main.2", "-main"),
        (&scout, NAME, "scout-2", "Scout"),
        (&scout, NAME, "scout-2", "root"),
        (&scout, "/max_turns", "", "0"),
        (&scout, "/cost_tier", "0", "256"),
        (&scout, "/description", "Finds", " "),
    ] {
        for (to, fine) in [(good, true), (bad, false)] {
            let mut host = Host::new();
            host.act(SettingsAction::Edit(part.clone()));
            host.set(part, path, to);
            let saved = host.act(SettingsAction::Save(part.clone()));
            assert_eq!(saved.is_some(), fine, "{path}: {to:?}");
            if !fine {
                assert!(host.draft(part).problem(path).is_some(), "{path}: {to:?}");
                host.set(part, path, good);
                assert_eq!(host.draft(part).problem(path), None, "{path}");
            }
        }
    }
}

/// Fields and what the user puts into them.
type Sets = &'static [(&'static str, &'static [&'static str])];

#[test]
fn values_that_do_not_go_together_are_found_before_a_save() {
    let (host, main, scout) = (Part::Host, profile("main"), template("scout"));
    let (new, lead) = (Part::Profile(None), template("lead"));
    let cases: [(&Part, Sets, Option<&str>); 24] = [
        // No session could start with these, though the host takes them.
        (&new, &[(NAME, &["new"])], Some("/root")),
        (&new, &[(NAME, &["new"]), ("/root", &["lead"])], None),
        (&main, &[("/root", &["gone"])], Some("/root")),
        (&main, &[("/working_set", &["gone"])], Some("/working_set")),
        (&lead, &[("/spawns", &["scout", "gone"])], Some("/spawns")),
        (&lead, &[("/protocol", &["chat"])], Some("/protocol")),
        (
            &lead,
            &[("/processing_tier", &["priority"])],
            Some("/processing_tier"),
        ),
        (&scout, &[("/processing_tier", &["priority"])], None),
        (
            &scout,
            &[("/account", &["openrouter"]), ("/protocol", &["chat"])],
            None,
        ),
        (
            &scout,
            &[
                ("/account", &["openrouter"]),
                ("/processing_tier", &["priority"]),
            ],
            Some("/processing_tier"),
        ),
        // Of a provider that only a newer client knows.
        (
            &scout,
            &[("/account", &["later"]), ("/protocol", &["chat"])],
            None,
        ),
        (
            &host,
            &[
                ("/tools/web_search_allowed_domains", &["a.org"]),
                ("/tools/web_search_blocked_domains", &["b.org"]),
            ],
            Some("/tools/web_search_blocked_domains"),
        ),
        (&main, &[("/working_set", &["spare"])], Some("/working_set")),
        (
            &main,
            &[("/working_set", &["scout", "scout"])],
            Some("/working_set"),
        ),
        (&main, &[("/tags", &["a", "b"])], None),
        (
            &main,
            &[("/tags", &["1", "2", "3", "4", "5", "6", "7", "8", "9"])],
            Some("/tags"),
        ),
        (&scout, &[("/spawns", &["spare"])], Some("/spawns")),
        (&scout, &[("/tools", &["image_gen"])], None),
        (&scout, &[("/tools", &["x_search"])], Some("/tools")),
        (&scout, &[("/account", &["openai-compat"])], Some("/effort")),
        (
            &scout,
            &[("/account", &["openai-compat"]), ("/effort", &[""])],
            Some("/account"),
        ),
        (
            &host,
            &[("/openai_compat/context_window", &["8192"])],
            Some("/openai_compat/base_url"),
        ),
        (
            &host,
            &[
                ("/openai_compat/base_url", &["http://10.0.0.2:80/v1"]),
                ("/openai_compat/context_window", &["4096"]),
            ],
            Some("/openai_compat/context_window"),
        ),
        (
            &host,
            &[
                ("/openai_compat/base_url", &["http://10.0.0.2:80/v1"]),
                ("/openai_compat/context_window", &["4097"]),
            ],
            None,
        ),
    ];
    for (part, sets, problem) in cases {
        let mut host = Host::new();
        let saved = host.saves(part, sets);
        assert_eq!(saved.is_none(), problem.is_some(), "{sets:?}");
        if let Some(path) = problem {
            assert!(host.draft(part).problem(path).is_some(), "{sets:?}");
        } else {
            host.take(saved);
        }
    }
}

fn compat(all: &mut Value, template: &str) {
    all["openai_compat"] = json!({"base_url": "http://10.0.0.2/v1", "context_window": 8192});
    all["templates"][template]["account"] = json!("openai-compat");
    all["templates"][template]["effort"] = json!(null);
}

fn searches(all: &mut Value, account: &str) {
    all["templates"]["scout"]["account"] = json!(account);
    all["templates"]["scout"]["tools"] = json!(["web_search"]);
}

/// Lets every profile start its lead agent this way.
fn composed(all: &mut Value, composition: &str) {
    all["default_profile"]["root_composition"] = json!(composition);
    for name in ["main", "solo"] {
        all["profiles"][name]["root_composition"] = json!(composition);
    }
}

/// What the host has, the part that is changed and how, and its problem.
type Case<'a> = (
    fn(&mut Value),
    &'a Part,
    Sets,
    Option<(&'static str, &'static str)>,
);

const LOCAL: Sets = &[("/account", &["openai-compat"]), ("/effort", &[""])];
const NO_SERVER: Sets = &[
    ("/openai_compat/base_url", &[""]),
    ("/openai_compat/context_window", &[""]),
];
const BLOCKS: Sets = &[("/tools/web_search_blocked_domains", &["b.org"])];
const MORE: Sets = &[("/tools/web_search_max_uses", &["6"])];

fn try_all(cases: &[Case<'_>]) {
    for (at, (before, part, sets, problem)) in cases.iter().enumerate() {
        let mut host = Host::new();
        before(&mut host.document);
        let asked = host.act(SettingsAction::Load);
        host.tell(asked);
        let saved = host.saves(part, sets);
        assert_eq!(saved.is_none(), problem.is_some(), "case {at}: {sets:?}");
        if let Some((path, said)) = problem {
            let told = host.draft(part).problem(path);
            assert!(
                told.is_some_and(|told| told.contains(said)),
                "case {at}: {told:?}"
            );
        }
    }
}

/// The rules are those of `resolve_line` in `plakd-core`, which the host
/// applies only when a session starts.
#[test]
fn a_save_keeps_no_profile_from_starting_that_could() {
    let (host, lead, scout) = (Part::Host, template("lead"), template("scout"));
    try_all(&[
        (|_| {}, &lead, LOCAL, Some(("/account", "no address"))),
        (|all| compat(all, "spare"), &lead, LOCAL, None),
        (
            |all| {
                compat(all, "spare");
                all["profiles"]["main"]["root_composition"] = json!("code-mode-js");
            },
            &lead,
            LOCAL,
            Some(("/account", "Profile main")),
        ),
        (
            |all| {
                compat(all, "spare");
                all["default_profile"]["root_composition"] = json!("code-mode-py");
            },
            &lead,
            LOCAL,
            Some(("/account", "The default profile")),
        ),
        // Only a lead agent gets the composition of the profile.
        (
            |all| {
                compat(all, "spare");
                all["profiles"]["main"]["root_composition"] = json!("code-mode-js");
            },
            &scout,
            LOCAL,
            None,
        ),
        // It could not start before either, and this is not what repairs it.
        (
            |all| {
                compat(all, "lead");
                all["profiles"]["main"]["root_composition"] = json!("code-mode-js");
            },
            &lead,
            &[("/model", &["other"])],
            None,
        ),
        (
            |all| compat(all, "scout"),
            &host,
            NO_SERVER,
            Some(("/openai_compat/base_url", "scout")),
        ),
        // No profile uses that one.
        (|all| compat(all, "spare"), &host, NO_SERVER, None),
        (
            |all| searches(all, "codex"),
            &host,
            BLOCKS,
            Some(("/tools/web_search_blocked_domains", "scout")),
        ),
        (|all| searches(all, "claude"), &host, BLOCKS, None),
        (
            |all| searches(all, "grok"),
            &host,
            MORE,
            Some(("/tools/web_search_max_uses", "scout")),
        ),
        (|all| searches(all, "codex"), &host, MORE, None),
        (
            |all| {
                searches(all, "grok");
                all["tools"]["web_search_max_uses"] = json!(6);
            },
            &host,
            &[("/max_model_rounds", &["7"])],
            None,
        ),
        (
            |all| all["tools"]["web_search_blocked_domains"] = json!(["b.org"]),
            &scout,
            &[("/tools", &["web_search"])],
            Some(("/tools", "block domains")),
        ),
        (
            |all| all["tools"]["web_search_max_uses"] = json!(6),
            &scout,
            &[("/tools", &["web_search"])],
            None,
        ),
    ]);
}

/// The host takes all of these: what no session can start with is only told
/// here, and this edit is not why.
#[test]
fn what_was_wrong_before_does_not_keep_an_edit_from_being_saved() {
    /// The helper of `lead` cannot search with this limit.
    fn helper(all: &mut Value) {
        searches(all, "grok");
        all["tools"]["web_search_max_uses"] = json!(6);
    }
    fn cells(all: &mut Value) {
        compat(all, "lead");
        composed(all, "code-mode-js");
    }
    fn chain(all: &mut Value) {
        compat(all, "spare");
        all["templates"]["spare"]["description"] = json!("Helps");
        all["templates"]["scout"]["spawns"] = json!(["spare"]);
    }
    const TURNS: Sets = &[("/max_turns", &["9"])];
    const ABOUT: Sets = &[("/summary", &["Alone"])];
    const SERVER: &str = "/openai_compat/base_url";
    let (host, lead, scout) = (Part::Host, template("lead"), template("scout"));
    let (main, solo, new) = (profile("main"), profile("solo"), Part::Profile(None));
    try_all(&[
        (helper, &lead, &[("/description", &["Leads"])], None),
        (helper, &lead, &[(NAME, &["chief"])], None),
        (helper, &main, ABOUT, None),
        (helper, &scout, TURNS, None),
        (helper, &scout, &[(NAME, &["finder"])], None),
        // One that is chosen here has to start, whoever else has it.
        (
            helper,
            &solo,
            &[("/working_set", &["scout"])],
            Some(("/working_set", "scout")),
        ),
        (
            helper,
            &solo,
            &[("/root", &["scout"])],
            Some(("/root", "scout")),
        ),
        // A lead agent has the helpers of its profile, not those of its template.
        (
            helper,
            &new,
            &[(NAME, &["new"]), ("/root", &["lead"])],
            None,
        ),
        (
            helper,
            &new,
            &[
                (NAME, &["new"]),
                ("/root", &["lead"]),
                ("/working_set", &["scout"]),
            ],
            Some(("/working_set", "scout")),
        ),
        (
            |all| {
                compat(all, "scout");
                all["default_profile"]["working_set"] = json!([]);
                all["profiles"]["main"]["working_set"] = json!([]);
            },
            &host,
            NO_SERVER,
            None,
        ),
        (
            |all| {
                compat(all, "lead");
                all["templates"]["lead"]["spawns"] = json!(["gone"]);
            },
            &host,
            NO_SERVER,
            None,
        ),
        (
            helper,
            &scout,
            &[("/account", &["openai"])],
            Some(("/tools", "5 searches")),
        ),
        (
            |all| {
                helper(all);
                all["templates"]["spare"]["description"] = json!("Helps");
                all["templates"]["spare"]["protocol"] = json!("chat");
            },
            &lead,
            &[("/spawns", &["scout", "spare"])],
            Some(("/spawns", "spare")),
        ),
        // Another thing that is wrong with the same agent.
        (
            helper,
            &scout,
            &[("/processing_tier", &["priority"])],
            Some(("/processing_tier", "")),
        ),
        (
            |all| all["templates"]["scout"]["tools"] = json!(["x_search"]),
            &scout,
            &[("/tools", &["x_search", "later"])],
            Some(("/tools", "later")),
        ),
        // A lead that it got, or had, without Code Mode or with it.
        (cells, &main, ABOUT, None),
        (
            |all| {
                cells(all);
                compat(all, "spare");
            },
            &main,
            &[("/root", &["spare"])],
            Some(("/root_composition", "Code Mode")),
        ),
        (
            |all| compat(all, "lead"),
            &main,
            &[("/root_composition", &["code-mode-js"])],
            Some(("/root_composition", "Code Mode")),
        ),
        (
            |all| all["profiles"]["solo"]["root"] = json!(null),
            &solo,
            ABOUT,
            None,
        ),
        (
            |all| all["profiles"]["solo"]["working_set"] = json!(["gone"]),
            &solo,
            ABOUT,
            None,
        ),
        // What never started does not need the server.
        (cells, &host, NO_SERVER, None),
        (
            |all| {
                cells(all);
                all["profiles"]["solo"]["root_composition"] = json!(null);
            },
            &host,
            NO_SERVER,
            Some((SERVER, "lead")),
        ),
        (
            |all| {
                compat(all, "scout");
                all["templates"]["lead"]["protocol"] = json!("chat");
            },
            &host,
            NO_SERVER,
            None,
        ),
        (
            |all| {
                compat(all, "scout");
                all["templates"]["scout"]["effort"] = json!("high");
            },
            &host,
            NO_SERVER,
            None,
        ),
        (chain, &host, NO_SERVER, Some((SERVER, "spare"))),
        (
            |all| {
                chain(all);
                all["templates"]["scout"]["protocol"] = json!("chat");
            },
            &host,
            NO_SERVER,
            None,
        ),
        // The profile chooses how its lead runs tools, before the template.
        (
            |all| {
                compat(all, "lead");
                all["templates"]["lead"]["composition"] = json!("code-mode-js");
            },
            &host,
            NO_SERVER,
            None,
        ),
        (
            |all| {
                compat(all, "lead");
                all["templates"]["lead"]["composition"] = json!("code-mode-js");
                composed(all, "direct");
            },
            &host,
            NO_SERVER,
            Some((SERVER, "lead")),
        ),
        // The host starts no session of a profile that names an agent it lacks.
        (
            |all| {
                compat(all, "lead");
                all["default_profile"]["working_set"] = json!(["gone"]);
                all["profiles"]["main"]["working_set"] = json!(["gone"]);
                all["profiles"]["solo"]["working_set"] = json!(["gone"]);
            },
            &host,
            NO_SERVER,
            None,
        ),
    ]);
}

/// As `resolve_line` has it: a profile's choice stands in for its lead agent's
/// own, and a helper always has its own.
#[test]
fn a_lead_agent_is_judged_by_the_composition_it_gets() {
    /// It could not run its own, and every profile chooses another.
    fn replaced(all: &mut Value) {
        compat(all, "lead");
        all["templates"]["lead"]["composition"] = json!("code-mode-js");
        all["templates"]["lead"]["description"] = json!("Leads");
        composed(all, "direct");
    }
    const OWN: Sets = &[("/root_composition", &[""])];
    const CELLS: Sets = &[("/composition", &["code-mode-py"])];
    let (lead, scout, spare) = (template("lead"), template("scout"), template("spare"));
    let (main, solo, new) = (profile("main"), profile("solo"), Part::Profile(None));
    let profile = Some(("/root_composition", "Code Mode"));
    let own = Some(("/composition", "Code Mode"));
    try_all(&[
        (replaced, &main, OWN, profile),
        (replaced, &solo, OWN, profile),
        (
            replaced,
            &main,
            &[("/root_composition", &["plakous-default"])],
            None,
        ),
        (replaced, &main, &[("/summary", &["Main"])], None),
        (
            replaced,
            &new,
            &[(NAME, &["new"]), ("/root", &["lead"])],
            profile,
        ),
        (
            replaced,
            &new,
            &[
                (NAME, &["new"]),
                ("/root", &["lead"]),
                ("/root_composition", &["direct"]),
            ],
            None,
        ),
        (replaced, &lead, &[("/max_turns", &["9"])], None),
        (replaced, &lead, CELLS, None),
        // As a helper it has its own.
        (
            replaced,
            &solo,
            &[("/root", &["spare"]), ("/working_set", &["lead"])],
            Some(("/working_set", "lead cannot start")),
        ),
        (
            replaced,
            &scout,
            &[("/spawns", &["lead"])],
            Some(("/spawns", "lead cannot start")),
        ),
        (
            |all| {
                replaced(all);
                all["templates"]["lead"]["composition"] = json!("direct");
                all["templates"]["scout"]["spawns"] = json!(["lead"]);
            },
            &lead,
            CELLS,
            own,
        ),
        (|all| compat(all, "lead"), &lead, CELLS, own),
        (
            |all| {
                compat(all, "lead");
                all["default_profile"]["root_composition"] = json!("direct");
                all["profiles"]["main"]["root_composition"] = json!("direct");
            },
            &lead,
            CELLS,
            own,
        ),
        (
            |all| {
                replaced(all);
                all["templates"]["scout"]["spawns"] = json!(["lead"]);
                all["default_profile"]["working_set"] = json!([]);
                all["profiles"]["main"]["working_set"] = json!([]);
                all["templates"]["lead"]["composition"] = json!("direct");
            },
            &lead,
            CELLS,
            None,
        ),
        // No profile has it yet, so nothing stands in for its own.
        (|all| compat(all, "spare"), &spare, CELLS, own),
        (
            |all| {
                replaced(all);
                all["templates"]["lead"]["account"] = json!("claude");
            },
            &lead,
            &[("/account", &["openai-compat"])],
            None,
        ),
        (
            |all| {
                replaced(all);
                all["templates"]["lead"]["account"] = json!("claude");
                all["profiles"]["solo"]["root_composition"] = json!(null);
            },
            &lead,
            &[("/account", &["openai-compat"])],
            own,
        ),
    ]);

    let mut host = Host::new();
    replaced(&mut host.document);
    let asked = host.act(SettingsAction::Load);
    host.tell(asked);
    host.act(SettingsAction::Duplicate(main));
    let saved = host.act(SettingsAction::Save(new));
    host.take(saved);
    assert_eq!(host.document["profiles"]["main-copy"]["root"], "lead");
    let saved = host.act(SettingsAction::SetDefault("solo".into()));
    host.take(saved);
}

#[test]
fn the_hosts_own_reason_is_told_at_the_field_it_names() {
    let (host, scout) = (Part::Host, template("scout"));
    for (part, reason, path) in [
        (
            &host,
            "web_search max_uses is out of range",
            Some("/tools/web_search_max_uses"),
        ),
        (
            &host,
            "orchestration.max_nodes must be in 1..=65",
            Some("/orchestration/max_nodes"),
        ),
        (
            &host,
            "openai_compat context_window must exceed max_output_tokens (4096)",
            Some("/openai_compat/context_window"),
        ),
        (
            &host,
            "openai_compat needs HTTPS",
            Some("/openai_compat/base_url"),
        ),
        (
            &scout,
            "template `scout` max_turns must be positive",
            Some("/max_turns"),
        ),
        (
            &scout,
            "template `scout` compaction trigger_percent must be in 1..=100",
            Some("/compaction_trigger_percent"),
        ),
        (&scout, "template `lead` max_turns must be positive", None),
        (
            &scout,
            "line_tools template `x` is not a settings template",
            None,
        ),
        (&host, "invalid or duplicate principal at index 1", None),
    ] {
        let mut host = Host::new();
        host.act(SettingsAction::Edit(part.clone()));
        let (ticket, _) = host.act(SettingsAction::Save(part.clone())).unwrap();
        let said = format!("HTTP 400 from /api/settings: {reason}");
        let again = host.answer(ticket, Err(NoAnswer::Refused(said)));
        host.tell(again);
        let draft = host.draft(part);
        if let Some(path) = path {
            assert_eq!(draft.problem(path), Some(reason));
            assert_eq!(draft.failed(), None);
        } else {
            let refused = NotSaved::Refused(reason.into());
            assert_eq!(draft.failed(), Some(&refused), "{reason}");
        }
    }
}

#[test]
fn a_host_without_settings_is_told_from_one_that_cannot_tell_them() {
    let mut host = Host::new();
    let (ticket, _) = host.act(SettingsAction::Load).unwrap();
    let old = "this host has no /api/settings".to_owned();
    host.answer(ticket, Err(NoAnswer::Missing(old)));
    assert!(host.client.settings().unsupported());
    // What was read stays.
    assert!(host.client.settings().document().is_some());

    host.document = Value::Null;
    let asked = host.act(SettingsAction::Load);
    host.tell(asked);
    let settings = host.client.settings();
    assert!(settings.unset() && !settings.unsupported());
    host.act(SettingsAction::Edit(Part::Host));
    assert!(host.client.settings().drafts().is_empty());
}
