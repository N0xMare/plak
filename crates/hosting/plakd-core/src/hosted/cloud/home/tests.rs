use std::cell::RefCell;

use plakd_wire_types::HostedSettings;
use plakd_wire_types::wire::RunnerLabel;
use rusqlite::Connection;
use serde_json::json;

use super::super::runner::workspace::WorkspaceVerdict;
use super::super::sql::{Database, NativeDatabase, NativeTransaction};
use super::super::{Acknowledgement, Envelope, Receipt, Settlement};
use super::diagnostics::{RunnerDiagnostics, SessionDiagnostics};
use super::lifecycle::{BLOB_CHUNK_BYTES, LifecycleResult};
use super::mcp::{MAX_MCP_LISTING_BYTES, MAX_MCP_LISTINGS, MCP_FAILURE_TTL_MS, MCP_LISTING_TTL_MS};
use super::settings::SocketRegistry;
use super::*;

const REQUEST: &str = "00000000-0000-4000-8000-000000000001";
const TREE: &str = "00000000-0000-4000-8000-000000000002";
const OTHER_TREE: &str = "00000000-0000-4000-8000-000000000003";
const STOP: &str = "00000000-0000-4000-8000-000000000004";
const SESSION: &str = "00000000-0000-4000-8000-000000000005";

fn database() -> NativeDatabase {
    NativeDatabase::hosted(Connection::open_in_memory().unwrap())
}

fn operation<T>(
    db: &NativeDatabase,
    home: &Home,
    run: impl FnOnce(HomeTransaction<'_, NativeTransaction<'_>>) -> Result<T>,
) -> T {
    db.transaction(|tx| run(home.bind(tx)?)).unwrap()
}

pub(super) fn settings(principals: &[&str]) -> HostedSettings {
    serde_json::from_value(json!({
        "revision": 1, "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {}, "templates": { "coder": {
            "account": "openai", "model": "example-model",
            "composition": "direct", "protocol": "auto", "description": "Root",
            "max_tier": "mutate", "tools": [], "spawns": [], "may_adopt": false,
            "delegation": "explicit", "requires_native_mint": false, "show_model": false,
        }}, "prompts": { "variant": "parity" },
        "tools": { "web_search_max_uses": 1, "web_search_allowed_domains": [],
          "web_search_blocked_domains": [], "x_search_allowed_handles": [] },
        "principals": principals, "subagents": false, "max_model_rounds": 1,
        "compaction_enabled": false,
    }))
    .unwrap()
}

pub(super) fn pin() -> RunnerPin {
    RunnerPin {
        machine: "machine".into(),
        runner_key: "runner-public".into(),
        host_key: "host-public".into(),
    }
}

fn identity(principal: &str) -> IngressIdentity {
    IngressIdentity {
        principal: principal.into(),
        exp: 3,
    }
}

#[test]
fn directory_reordering_does_not_resurrect_a_tombstone() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    operation(&db, &home, |home| {
        let frame = |src: &str, revision, body| DirectoryProjection {
            proto: 1,
            stream: Stream {
                src: src.into(),
                dst: "home".into(),
            },
            revision,
            body,
        };
        assert_eq!(
            home.project_directory(&frame("tree:a", 10, Some(json!("new"))))?,
            ProjectionResult::Applied
        );
        assert_eq!(
            home.project_directory(&frame("tree:a", 10, Some(json!("new"))))?,
            ProjectionResult::Current
        );
        assert_eq!(
            home.project_directory(&frame("tree:a", 9, Some(json!("old"))))?,
            ProjectionResult::Unchanged
        );
        assert_eq!(
            home.project_directory(&frame("tree:a", 10, Some(json!("different"))))?,
            ProjectionResult::Unchanged
        );
        assert_eq!(home.directory()?[0].body, Some(json!("new")));
        home.project_directory(&frame("tree:a", u64::MAX, None))?;
        home.project_directory(&frame("tree:a", 11, Some(json!("resurrected"))))?;
        home.project_directory(&frame("tree:b", 1, Some(json!("independent"))))?;
        let rows = home.directory()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].body, Some(json!("independent")));
        Ok(())
    });
}

#[derive(Default)]
struct FakeSockets(RefCell<Vec<String>>);

impl SocketRegistry for FakeSockets {
    fn close_principal(&self, principal: &str) {
        self.0.borrow_mut().push(principal.to_owned());
    }
}

#[test]
fn settings_cas_only_revokes_after_a_committed_update() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let sockets = FakeSockets::default();
    assert_eq!(operation(&db, &home, |tx| tx.settings()).revision, 0);
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["keep", "remove"]))
    })
    .revoke(&sockets);
    let stale = operation(&db, &home, |tx| tx.put_settings(0, &settings(&[])));
    assert!(matches!(stale, SettingsUpdate::Stale));
    stale.revoke(&sockets);
    assert_eq!(sockets.0.borrow().as_slice(), &[] as &[String]);
    operation(&db, &home, |tx| tx.put_settings(1, &settings(&["keep"]))).revoke(&sockets);
    assert_eq!(*sockets.0.borrow(), ["remove"]);
    operation(&db, &home, |tx| {
        assert_eq!(tx.settings()?.revision, 2);
        assert!(tx.allows(&identity("keep"), 2_999)?);
        assert!(!tx.allows(&identity("keep"), 3_000)?);
        assert!(!tx.allows(&identity("remove"), 0)?);
        Ok(())
    });
}

#[test]
fn owner_can_replace_settings_with_obsolete_template_spellings() {
    use super::super::sql::Bind::{Text, U64};

    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    operation(&db, &home, |tx| {
        let mut old = serde_json::to_value(settings(&["keep", "remove"]))?;
        old["templates"]["coder"]["max_tier"] = json!("execute");
        old["templates"]["coder"]["composition"] = json!("native-ptc");
        tx.object.sql().run(
            "INSERT INTO home_settings VALUES(?1,?2)",
            &[U64(5), Text(&old.to_string())],
        )?;
        assert!(tx.settings().is_err());
        assert_eq!(tx.stored_settings()?, (5, Some(old.to_string())));
        let clean = settings(&["keep"]);
        assert!(matches!(tx.put_settings(4, &clean)?, SettingsUpdate::Stale));
        assert!(matches!(tx.put_settings(5, &clean)?,
            SettingsUpdate::Updated { revision: 6, removed } if removed == ["remove"]));
        assert_eq!(tx.settings()?.revision, 6);
        Ok(())
    });
}

#[test]
fn pin_changes_require_proof_outside_settings() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let current = pin();
    let pair = PairingChange::Pair("remote");
    let unpair = PairingChange::Unpair("remote");
    operation(&db, &home, |tx| {
        assert!(tx.apply_pairing_proof(pair, None, &PairingProof::Bound(current.clone()))?);
        let attempted = RunnerPin {
            runner_key: "other-public".into(),
            ..current.clone()
        };
        let mut push = serde_json::to_value(settings(&[]))?;
        push["runner_pins"] = json!({"remote": attempted});
        assert!(serde_json::from_value::<HostedSettings>(push).is_err());
        tx.put_settings(0, &settings(&[]))?;
        assert!(!tx.apply_pairing_proof(pair, Some(&current), &PairingProof::Bound(attempted))?);
        assert!(!tx.apply_pairing_proof(
            unpair,
            Some(&current),
            &PairingProof::Bound(current.clone())
        )?);
        assert_eq!(tx.runner_pin("remote")?, Some(current.clone()));
        assert!(tx.apply_pairing_proof(
            unpair,
            Some(&current),
            &PairingProof::TerminalJobs(current.clone())
        )?);
        assert!(tx.runner_pin("remote")?.is_none());
        Ok(())
    });
}

/// One machine holds at most one runner alias, so no two aliases on a
/// machine can ever consent to nested or equal roots. The same roots on
/// another machine are another runner's and pair cleanly.
#[test]
fn a_second_alias_on_a_paired_machine_is_refused_and_another_machine_pairs() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let pair = |tx: &HomeTransaction<'_, NativeTransaction<'_>>, name, pin: &RunnerPin| {
        tx.apply_pairing_proof(
            PairingChange::Pair(name),
            None,
            &PairingProof::Bound(pin.clone()),
        )
    };
    let same_machine = RunnerPin {
        runner_key: "nested-public".into(),
        ..pin()
    };
    let other_machine = RunnerPin {
        machine: "other-machine".into(),
        ..pin()
    };
    operation(&db, &home, |tx| {
        assert!(pair(&tx, "remote", &pin())?);
        // Its own key and alias, on the machine `remote` already holds.
        assert!(!pair(&tx, "nested", &same_machine)?);
        assert_eq!(tx.runner_pin("nested")?, None);
        // The same daemon, workspace roots and keys on another machine.
        assert!(pair(&tx, "twin", &other_machine)?);
        assert_eq!(
            tx.runner_pins()?,
            vec![
                ("remote".to_owned(), pin()),
                ("twin".to_owned(), other_machine)
            ]
        );
        Ok(())
    });
}

#[test]
fn new_session_retains_both_pending_and_created_identity_over_resets() {
    let db = database();
    let first = Home::open(&db, "first-id", 0).unwrap();
    let identity = identity("browser");
    let mut request = NewSession {
        request_id: REQUEST.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    let dst = format!("tree:{TREE}");
    let original = operation(&db, &first, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        assert_eq!(
            tx.new_session(
                &identity,
                &request,
                &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                TREE,
                SESSION,
                0
            )?,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        Ok(tx.protocol().pending(&dst, 1)?.remove(0))
    });
    let second = Home::open(&db, "discarded-id", 10).unwrap();
    assert_eq!(second.id(), first.id());
    assert_eq!(second.generation(), first.generation() + 1);
    assert!(matches!(
        db.transaction(|tx| first.bind(tx).map(|_| ())),
        Err(Error::StaleGeneration)
    ));
    operation(&db, &second, |tx| {
        assert_eq!(
            tx.new_session(
                &identity,
                &request,
                &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                OTHER_TREE,
                OTHER_TREE,
                10
            )?,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        assert_eq!(
            tx.protocol().pending(&dst, 2)?,
            std::slice::from_ref(&original)
        );
        assert_eq!(tx.protocol().due_timers(10, 1)?.len(), 1);
        tx.put_settings(1, &settings(&["browser", "added"]))?;
        assert_eq!(tx.settings_at(1)?.unwrap().principals, ["browser"]);
        let receipt = Receipt {
            proto: original.proto,
            admitted_revision: 1,
            stream: original.stream,
            seq: original.seq,
            msg_id: original.msg_id,
            settlement: Settlement::Applied(json!({"kind":"created"})),
        };
        tx.settle_delivery(&receipt, 10)?;
        assert_eq!(tx.protocol().pending(&dst, 1)?, Vec::<Envelope>::new());
        Ok(())
    });
    let third = Home::open(&db, "still-discarded", 20).unwrap();
    operation(&db, &third, |tx| {
        assert_eq!(
            tx.new_session(
                &identity,
                &request,
                &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                OTHER_TREE,
                OTHER_TREE,
                20
            )?,
            SessionCreation::Created {
                tree_id: TREE.into(),
                session_id: SESSION.into()
            }
        );
        request.workspace = "/different".into();
        assert_eq!(
            tx.new_session(
                &identity,
                &request,
                &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                OTHER_TREE,
                OTHER_TREE,
                20
            )?,
            SessionCreation::Refused {
                code: None,
                message: None
            }
        );
        assert!(tx.protocol().next_alarm()?.is_none());
        Ok(())
    });
}

#[test]
fn a_session_is_listed_under_the_profile_or_template_it_was_created_from() {
    use super::super::tree::TreeRequest;
    use plakd_wire_types::wire::CreationModel;
    const TEMPLATE: &str = "00000000-0000-4000-8000-000000000031";
    const TEMPLATE_TREE: &str = "00000000-0000-4000-8000-000000000032";
    const MODEL: &str = "00000000-0000-4000-8000-000000000033";
    const MODEL_TREE: &str = "00000000-0000-4000-8000-000000000034";
    const UNNAMED: &str = "00000000-0000-4000-8000-000000000035";
    const UNNAMED_TREE: &str = "00000000-0000-4000-8000-000000000036";
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let identity = identity("browser");
    let request = |id: &str, profile: Option<&str>| NewSession {
        request_id: id.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: profile.map(str::to_owned),
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    // The default is the named `main`; `other` binds something else.
    let mut named = settings(&["browser"]);
    named.templates.get_mut("coder").unwrap().account = "claude".into();
    let mut main = named.default_profile.clone();
    main.display_name = Some("Main".into());
    named.profiles.insert("main".into(), main);
    let mut other = named.default_profile.clone();
    other.working_set = vec!["coder".into()];
    named.profiles.insert("other".into(), other);
    let row = |tree: &str, revision, profile: Option<&str>| DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree}"),
            dst: "home".into(),
        },
        revision,
        body: Some(json!({"session": tree, "profile": profile})),
    };
    let listed = |tx: &HomeTransaction<'_, NativeTransaction<'_>>| -> Result<Vec<_>> {
        Ok(tx
            .directory()?
            .into_iter()
            .map(|row| {
                let body = row.body.unwrap();
                (body["session"].clone(), body["profile"].clone())
            })
            .collect())
    };
    operation(&db, &home, |tx| {
        tx.put_settings(0, &named)?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        // Home passes the tree what the session was created from: its
        // profile, its root template, or else the default's name, also
        // under a root model override.
        let model = CreationModel {
            account: "claude/other".into(),
            model: "example-model".into(),
        };
        for (id, tree, profile, template, model, expected) in [
            (REQUEST, TREE, None, None, None, "main"),
            (STOP, OTHER_TREE, Some("other"), None, None, "other"),
            (TEMPLATE, TEMPLATE_TREE, None, Some("coder"), None, "coder"),
            (UNNAMED, UNNAMED_TREE, None, Some("coder"), None, "coder"),
            (MODEL, MODEL_TREE, None, None, Some(model), "main"),
        ] {
            let mut request = request(id, profile);
            request.template = template.map(str::to_owned);
            request.model = model;
            let created = tx.new_session(
                &identity,
                &request,
                &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                tree,
                tree,
                0,
            )?;
            assert!(
                matches!(created, SessionCreation::Pending { .. }),
                "{id}: {created:?}"
            );
            let envelope = tx.protocol().pending(&format!("tree:{tree}"), 1)?.remove(0);
            let TreeRequest::CreateTree(create) = serde_json::from_value(envelope.body)? else {
                panic!("expected a create");
            };
            assert_eq!(create.profile.name.as_deref(), Some(expected));
        }
        // A tree created before that recorded no name for the default.
        // Home names it from the settings revision its creation pinned.
        tx.project_directory(&row(TREE, 1, None))?;
        tx.project_directory(&row(OTHER_TREE, 1, Some("other")))?;
        // A tree Home has no creation record of stays unnamed.
        tx.project_directory(&row(SESSION, 1, None))?;
        // A template creation names its template, also when its tree
        // recorded the default's name or no name.
        tx.project_directory(&row(TEMPLATE_TREE, 1, Some("main")))?;
        tx.project_directory(&row(UNNAMED_TREE, 1, None))?;
        tx.project_directory(&row(MODEL_TREE, 1, None))?;
        let expected = vec![
            (json!(TREE), json!("main")),
            (json!(OTHER_TREE), json!("other")),
            (json!(SESSION), json!(null)),
            (json!(TEMPLATE_TREE), json!("coder")),
            (json!(MODEL_TREE), json!("main")),
            (json!(UNNAMED_TREE), json!("coder")),
        ];
        assert_eq!(listed(&tx)?, expected);
        // A later default does not rename a session that froze the old one.
        let mut changed = named.clone();
        changed.default_profile.working_set = vec!["coder".into()];
        tx.put_settings(1, &changed)?;
        assert_eq!(listed(&tx)?, expected);
        for (tree, kind) in [(TEMPLATE_TREE, "template"), (OTHER_TREE, "profile")] {
            let rows = tx.directory_rows(
                Some(tree),
                RowFields {
                    extended: true,
                    projects: false,
                },
            )?;
            assert_eq!(rows.len(), 1);
            let body = rows[0].body.as_ref().unwrap();
            assert_eq!(body["source_kind"], kind);
            assert_eq!(body["settings_revision"], 1);
        }
        Ok(())
    });
}

#[test]
fn terminal_creation_refusals_settle_and_replay() {
    use crate::orchestration::protocol::TopologyErrorCode;

    for (settlement, expected, invalid) in [
        (
            Settlement::Applied(json!({
                "kind":"refused", "code":"schema_mismatch", "message":"invalid tree genesis",
            })),
            SessionCreation::Refused {
                code: Some(TopologyErrorCode::SchemaMismatch),
                message: Some("invalid tree genesis".into()),
            },
            false,
        ),
        (
            Settlement::Applied(json!({"kind":"pending"})),
            SessionCreation::Refused {
                code: None,
                message: None,
            },
            true,
        ),
        (
            Settlement::Applied(json!(null)),
            SessionCreation::Refused {
                code: None,
                message: None,
            },
            true,
        ),
        (
            Settlement::Fenced,
            SessionCreation::Refused {
                code: None,
                message: None,
            },
            false,
        ),
    ] {
        let db = database();
        let home = Home::open(&db, "home-id", 0).unwrap();
        let browser = identity("browser");
        let request = NewSession {
            request_id: REQUEST.into(),
            runner: RunnerLabel {
                name: "remote".into(),
                runner_id: pin().machine,
            },
            workspace: "/work".into(),
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
            project: None,
        };
        let dst = format!("tree:{TREE}");
        operation(&db, &home, |tx| {
            tx.put_settings(0, &settings(&["browser"]))?;
            tx.apply_pairing_proof(
                PairingChange::Pair("remote"),
                None,
                &PairingProof::Bound(pin()),
            )?;
            assert_eq!(
                tx.new_session(
                    &browser,
                    &request,
                    &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                    TREE,
                    SESSION,
                    0
                )?,
                SessionCreation::Pending {
                    tree_id: TREE.into()
                },
            );
            let frame = tx.protocol().pending(&dst, 1)?.remove(0);
            assert_eq!(
                tx.settle_delivery(
                    &Receipt {
                        proto: frame.proto,
                        admitted_revision: 1,
                        stream: frame.stream,
                        seq: frame.seq,
                        msg_id: frame.msg_id,
                        settlement,
                    },
                    1
                )?,
                (Acknowledgement::Settled, invalid)
            );
            assert_eq!(tx.protocol().pending(&dst, 1)?, Vec::<Envelope>::new());
            assert!(tx.protocol().next_alarm()?.is_none());
            Ok(())
        });
        let reopened = Home::open(&db, "discarded-id", 2).unwrap();
        operation(&db, &reopened, |tx| {
            assert_eq!(
                tx.new_session(
                    &browser,
                    &request,
                    &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                    OTHER_TREE,
                    OTHER_TREE,
                    2
                )?,
                expected
            );
            tx.put_settings(1, &settings(&["browser"]))?;
            assert!(tx.settings_at(1)?.is_none());
            tx.sweep(1 + lifecycle::CONTROL_REPLAY_MS)?;
            assert!(tx.recorded_creation(REQUEST, "")?.is_some());
            tx.sweep(2 + lifecycle::CONTROL_REPLAY_MS)?;
            assert!(tx.recorded_creation(REQUEST, "")?.is_none());
            Ok(())
        });
    }
}

#[test]
fn root_stop_retains_exact_turn_and_typed_receipt_across_reset() {
    let db = database();
    let home = Home::open(&db, "first-id", 0).unwrap();
    let browser = identity("browser");
    let mut request = StopSession {
        request_id: STOP.into(),
        tree_id: TREE.into(),
        turn: "turn-1".into(),
    };
    let dst = format!("tree:{TREE}");
    let frame = operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        assert_eq!(
            tx.stop_session(&browser, &request, 0)?,
            SessionStop::Refused
        );
        let created = serde_json::to_string(&SessionCreation::Created {
            tree_id: TREE.into(),
            session_id: REQUEST.into(),
        })?;
        tx.protocol().sql().run(
            "INSERT INTO home_new_session VALUES(?1,'{}',?2,?3,?4)",
            &[Text(REQUEST), Text(TREE), U64(1), Text(&created)],
        )?;
        assert_eq!(
            tx.stop_session(&browser, &request, 0)?,
            SessionStop::Pending
        );
        let frame = tx.protocol().pending(&dst, 1)?.remove(0);
        assert_eq!(frame.msg_id, STOP);
        assert_eq!(frame.body, json!({"kind":"interrupt_root","turn":"turn-1"}));
        Ok(frame)
    });
    let reopened = Home::open(&db, "discarded-id", 10).unwrap();
    operation(&db, &reopened, |tx| {
        assert_eq!(
            tx.stop_session(&browser, &request, 10)?,
            SessionStop::Pending
        );
        assert_eq!(
            tx.protocol().pending(&dst, 2)?,
            std::slice::from_ref(&frame)
        );
        tx.settle_delivery(
            &Receipt {
                proto: frame.proto,
                admitted_revision: 1,
                stream: frame.stream,
                seq: frame.seq,
                msg_id: frame.msg_id,
                settlement: Settlement::Applied(json!("outcome_unknown")),
            },
            10,
        )?;
        assert_eq!(
            tx.stop_session(&browser, &request, 10)?,
            SessionStop::Settled {
                outcome: super::super::tree::ControlReply::OutcomeUnknown,
            },
        );
        request.turn = "turn-2".into();
        assert_eq!(
            tx.stop_session(&browser, &request, 10)?,
            SessionStop::Conflict
        );
        // A request id is one control: a stop cannot reuse a creation's id,
        // and a creation cannot reuse a stop's.
        let reused = StopSession {
            request_id: REQUEST.into(),
            tree_id: TREE.into(),
            turn: "turn-1".into(),
        };
        assert_eq!(
            tx.stop_session(&browser, &reused, 10)?,
            SessionStop::Conflict
        );
        let creation = NewSession {
            request_id: STOP.into(),
            runner: RunnerLabel {
                name: "remote".into(),
                runner_id: pin().machine,
            },
            workspace: "/work".into(),
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
            project: None,
        };
        assert_eq!(
            tx.new_session(
                &browser,
                &creation,
                &SessionPlace::folder(&creation.workspace, WorkspaceVerdict::Unchecked, None),
                OTHER_TREE,
                SESSION,
                10
            )?,
            SessionCreation::Refused {
                code: None,
                message: None,
            }
        );
        assert_eq!(tx.protocol().pending(&dst, 1)?, Vec::<Envelope>::new());
        Ok(())
    });
}

#[test]
fn socket_expiry_replaces_and_cancels_the_registry_timer() {
    let db = database();
    let home = Home::open(&db, "first-id", 0).unwrap();
    operation(&db, &home, |tx| {
        assert_eq!(tx.schedule_socket_expiry(Some(5_000))?, Some(5_000));
        assert_eq!(tx.schedule_socket_expiry(Some(7_000))?, Some(7_000));
        assert_eq!(
            tx.protocol().due_timers(6_000, 1)?,
            Vec::<super::super::Timer>::new()
        );
        let timers = tx.protocol().due_timers(7_000, 1)?;
        assert_eq!(
            timers
                .iter()
                .map(|timer| timer.effect.clone())
                .collect::<Vec<_>>(),
            [super::super::DueTimer::Local {
                kind: super::super::LocalTimerKind::SocketExpiry,
                key: "browser".into(),
            }]
        );
        assert_eq!(tx.schedule_socket_expiry(None)?, None);
        Ok(())
    });
}

#[test]
fn an_allowlisted_browser_is_not_the_admin_owner() {
    assert!(!identity("browser").is_owner("owner", 0));
    assert!(!identity("owner").is_owner("owner", 3_000));
    assert!(identity("owner").is_owner("owner", 2_999));
}

/// A revision-5 store, before the KV-to-SQLite cut, is refused without a
/// write.
#[test]
fn a_home_below_revision_six_is_refused_unchanged() {
    let db = database();
    let home = Home::open(&db, "prod-home-id", 0).unwrap();
    operation(&db, &home, |tx| {
        let sql = tx.protocol().sql();
        sql.run("DROP TABLE home_runner_roots", &[])?;
        sql.run("DROP TABLE home_redelivery_failures", &[])?;
        sql.run("DROP TABLE home_import_hold", &[])?;
        sql.run("DROP TABLE home_import_chunk", &[])?;
        sql.run("DROP TABLE home_import_stage", &[])?;
        sql.run("UPDATE cloud_admission SET schema_revision=?1", &[U64(5)])?;
        Ok(())
    });
    let catalog = || {
        db.transaction(|tx| {
            let mut rows = Vec::new();
            tx.visit(
                "SELECT name, sql, (SELECT hex(schema_revision) || hex(generation) FROM cloud_admission)
                 FROM sqlite_schema ORDER BY name",
                &[],
                |row| {
                    rows.push(format!("{}|{}|{}", row.text(0)?, row.text(1).unwrap_or(""), row.text(2)?));
                    Ok(())
                },
            )?;
            Ok::<_, Error>(rows)
        })
        .unwrap()
    };
    let before = catalog();
    let Err(refused) = Home::open(&db, "ignored-id", 10) else {
        panic!("a revision-5 home was admitted");
    };
    assert!(
        matches!(
            refused,
            Error::Sql(crate::hosted::cloud::sql::Error::OlderRevision {
                stored: 5,
                supported: 6
            })
        ),
        "{refused:?}"
    );
    assert_eq!(
        refused.to_string(),
        "object SQL: hosted SQLite: storage at revision 5 is older than revision 6, the oldest \
         this build reads"
    );
    assert_eq!(catalog(), before);
}

/// A revision-6 store gains the project tables in place and keeps the rest.
#[test]
fn a_home_at_revision_six_gains_the_project_tables() {
    let db = database();
    let home = Home::open(&db, "prod-home-id", 0).unwrap();
    operation(&db, &home, |tx| tx.put_settings(0, &settings(&["browser"])));
    db.transaction(|tx| {
        for (name, _) in projects::V7_SCHEMA {
            tx.run(&format!("DROP TABLE {name}"), &[])?;
        }
        tx.run("UPDATE cloud_admission SET schema_revision=?1", &[U64(6)])
            .map_err(Error::from)
    })
    .unwrap();
    let home = Home::open(&db, "ignored-id", 10).unwrap();
    assert_eq!((home.id(), home.schema_revision()), ("prod-home-id", 7));
    operation(&db, &home, |tx| {
        assert_eq!(tx.settings()?.revision, 1);
        assert_eq!(tx.projects()?.projects, []);
        Ok(())
    });
}

#[test]
fn lifecycle_overrides_survive_later_tree_projections_and_usage_and_blobs_work() {
    let db = database();
    let home = Home::open(&db, "home-1", 0).unwrap();
    let tree_id = "00000000-0000-4000-8000-000000000020";
    let projection = |rev: u64, title: &str| DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree_id}"),
            dst: "home".into(),
        },
        revision: rev,
        body: Some(serde_json::json!({
            "session": "sess-life",
            "title": title,
            "archived": false
        })),
    };
    operation(&db, &home, |tx| {
        tx.project_directory(&projection(1, "auto title"))?;
        assert_eq!(
            tx.rename_session("sess-life", Some("   "), 99)?,
            LifecycleResult::InvalidTitle {
                reason: plakd_wire_types::wire::InvalidTitleKind::Empty,
            }
        );
        assert_eq!(
            tx.rename_session("sess-life", Some("My custom title"), 100)?,
            LifecycleResult::Renamed {
                tree_id: tree_id.into(),
                session: "sess-life".into(),
                title: Some("My custom title".into()),
            }
        );
        assert_eq!(
            tx.archive_session("sess-life", true, 101)?,
            LifecycleResult::ArchiveUpdated {
                tree_id: tree_id.into(),
                session: "sess-life".into(),
                archived: true,
            }
        );
        // Later Tree projection with a newer revision must NOT clobber user rename or archive.
        tx.project_directory(&projection(2, "generated again"))?;
        let rows = tx.directory()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0].body.as_ref().unwrap()["title"].as_str(),
            Some("My custom title")
        );
        assert_eq!(
            rows[0].body.as_ref().unwrap()["archived"].as_bool(),
            Some(true)
        );
        // Clearing title reveals Tree's generated title again.
        assert_eq!(
            tx.rename_session("sess-life", None, 102)?,
            LifecycleResult::Renamed {
                tree_id: tree_id.into(),
                session: "sess-life".into(),
                title: Some("generated again".into()),
            }
        );
        // Deleting hides from directory and revokes owns_tree.
        assert_eq!(
            tx.delete_session("sess-life", 103)?,
            LifecycleResult::Deleted {
                tree_id: tree_id.into(),
                session: "sess-life".into(),
            }
        );
        assert_eq!(tx.directory()?.len(), 0);
        assert!(!tx.owns_tree(tree_id)?);

        // Usage rollups aggregate idempotently across 24h, 7d, 30d windows.
        let now = 40 * 86_400_000_i64;
        let ev1 = UsageEvent {
            id: "line1:turn1".into(),
            account: "openai".into(),
            recorded_at: now - 3_600_000, // 1h ago -> in 24h, 7d, 30d
            input_tokens: 100,
            output_tokens: 50,
            reasoning_tokens: 10,
            cached_input_tokens: 20,
            cache_write_tokens: 0,
            model_calls: 2,
            cost_micros: Some(1_500),
        };
        let ev2 = UsageEvent {
            id: "line1:turn2".into(),
            account: "openai".into(),
            recorded_at: now - 3 * 86_400_000, // 3d ago -> in 7d, 30d only
            input_tokens: 200,
            output_tokens: 100,
            reasoning_tokens: 0,
            cached_input_tokens: 0,
            cache_write_tokens: 5,
            model_calls: 1,
            cost_micros: Some(2_500),
        };
        // Its provider reported no cost.
        let ev3 = UsageEvent {
            id: "line1:turn3".into(),
            cost_micros: None,
            ..ev2.clone()
        };
        assert!(tx.record_usage(&ev1, now)?);
        assert!(!tx.record_usage(&ev1, now)?); // idempotent duplicate
        assert!(tx.record_usage(&ev2, now)?);
        assert!(tx.record_usage(&ev3, now)?);
        let rollups = tx.usage_rollups(now)?;
        assert_eq!(rollups.h24["openai"].turns, 1);
        assert_eq!(rollups.h24["openai"].input_tokens, 100);
        assert_eq!(rollups.h24["openai"].cost_micros, Some(1_500));
        assert_eq!(rollups.d7["openai"].turns, 3);
        assert_eq!(rollups.d7["openai"].input_tokens, 500);
        assert_eq!(rollups.d7["openai"].cost_micros, Some(4_000));
        assert_eq!(rollups.d7["openai"].costed_turns, 2);
        assert_eq!(rollups.d30["openai"].turns, 3);

        // Multi-chunk image staging & reassembly.
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(std::iter::repeat_n(0x42u8, BLOB_CHUNK_BYTES + 123));
        assert!(tx.stage_command_images(
            "cmd-img",
            &[StagedImageInput {
                name: "shot.png".into(),
                media_type: "image/png".into(),
                bytes: png.clone(),
            }],
            now,
        )?);
        let read = tx.read_command_images("cmd-img")?;
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].name, "shot.png");
        assert_eq!(read[0].media_type, "image/png");
        assert_eq!(read[0].bytes, png);
        // StoredImage serializes bytes as compact base64, not a JSON integer array.
        let encoded = serde_json::to_string(&read).unwrap();
        assert!(encoded.len() < png.len() * 2);
        tx.protocol().sql().run(
            "INSERT INTO home_stop_session VALUES('cmd-img','draft','accepted',1)",
            &[],
        )?;
        tx.sweep(now + 172_800_000)?;
        assert_eq!(tx.read_command_images("cmd-img")?[0].bytes, png);
        // Re-staging under the same command_id is refused so chunks cannot mix.
        assert!(!tx.stage_command_images(
            "cmd-img",
            &[StagedImageInput {
                name: "other.png".into(),
                media_type: "image/png".into(),
                bytes: png.clone(),
            }],
            now + 172_800_000,
        )?);
        // Deleting staged images reclaims storage cleanly.
        tx.delete_command_images("cmd-img")?;
        assert_eq!(tx.read_command_images("cmd-img")?.len(), 0);
        // Invalid magic bytes refused.
        assert!(!tx.stage_command_images(
            "cmd-bad",
            &[StagedImageInput {
                name: "fake.png".into(),
                media_type: "image/png".into(),
                bytes: b"not-a-png".to_vec(),
            }],
            now,
        )?);
        Ok(())
    });
}

/// The rows a live session pins, for the retention tests.
fn created_session(
    tx: &HomeTransaction<'_, NativeTransaction<'_>>,
    tree: &str,
    session: &str,
    settings: u64,
) -> Result<()> {
    let created = serde_json::to_string(&SessionCreation::Created {
        tree_id: tree.into(),
        session_id: session.into(),
    })?;
    tx.protocol().sql().run(
        "INSERT INTO home_new_session VALUES(?1,'{}',?2,?3,?4)",
        &[Text(session), Text(tree), U64(settings), Text(&created)],
    )?;
    tx.project_directory(&DirectoryProjection {
        proto: 1,
        stream: Stream {
            src: format!("tree:{tree}"),
            dst: "home".into(),
        },
        revision: 1,
        body: Some(json!({ "session": session, "title": "t" })),
    })?;
    Ok(())
}

#[test]
fn settled_control_fences_age_out_instead_of_filling_the_registry() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = IngressIdentity {
        principal: "browser".into(),
        exp: i64::MAX / 1000,
    };
    let window = lifecycle::CONTROL_REPLAY_MS;
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        created_session(&tx, TREE, REQUEST, 1)?;
        // A full registry of controls that settled at time zero.
        for n in 0..sessions::CONTROL_LIMIT {
            tx.protocol().sql().run(
                "INSERT INTO home_stop_session VALUES(?1,'r','{\"kind\":\"refused\"}',0)",
                &[Text(&format!("settled-{n}"))],
            )?;
        }
        let stop = |id: &str| StopSession {
            request_id: id.into(),
            tree_id: TREE.into(),
            turn: "turn-1".into(),
        };
        assert_eq!(
            tx.stop_session(&browser, &stop(STOP), window)?,
            SessionStop::Full
        );
        // One millisecond later every settled fence has aged out.
        assert_eq!(
            tx.stop_session(&browser, &stop(STOP), window + 1)?,
            SessionStop::Pending
        );
        let rows = tx.protocol().sql().optional(
            concat!(
                "SELECT ",
                crate::sql_i64!("count(*)"),
                " FROM home_stop_session"
            ),
            &[],
            |row| row.i64(0),
        )?;
        assert_eq!(rows, Some(1));
        Ok(())
    });
    // A settled receipt is replayed within the window, then forgotten.
    operation(&db, &home, |tx| {
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let settled_at = window + 10;
        tx.settle_delivery(
            &Receipt {
                proto: frame.proto,
                admitted_revision: 1,
                stream: frame.stream,
                seq: frame.seq,
                msg_id: frame.msg_id,
                settlement: Settlement::Applied(json!("accepted")),
            },
            settled_at,
        )?;
        let stop = StopSession {
            request_id: STOP.into(),
            tree_id: TREE.into(),
            turn: "turn-1".into(),
        };
        assert!(matches!(
            tx.stop_session(&browser, &stop, settled_at + window)?,
            SessionStop::Settled { .. }
        ));
        tx.sweep(settled_at + window + 1)?;
        assert_eq!(
            tx.protocol()
                .sql()
                .optional("SELECT 1 FROM home_stop_session", &[], |_| Ok(()))?,
            None
        );
        // What a session was sent stays, and takes none of the room.
        let next = StopSession {
            request_id: OTHER_TREE.into(),
            ..stop
        };
        tx.protocol().sql().run(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<?1)
             INSERT INTO home_stop_session SELECT 'sent-' || i,?2,'{\"kind\":\"refused\"}',0 FROM n",
            &[
                super::super::sql::Bind::I64(i64::try_from(sessions::CONTROL_LIMIT).unwrap()),
                Text(&format!("tree:{TREE}:sent")),
            ],
        )?;
        assert_eq!(
            tx.stop_session(&browser, &next, settled_at + window + 2)?,
            SessionStop::Pending
        );
        Ok(())
    });
}

#[test]
fn deleting_one_session_releases_only_its_accepted_images() {
    check_image_cleanup(false);
}

#[test]
fn legacy_image_fences_recover_ownership_before_the_delivery_log_rolls_over() {
    check_image_cleanup(true);
}

#[test]
fn upgraded_held_blob_without_a_pruned_receipt_survives_sweep_and_reclaims_on_delete() {
    for subsequent_settlements in [255_i64, 256_i64] {
        let db = database();
        let home = Home::open(&db, "home-id", 0).unwrap();
        let images = [StagedImageInput {
            name: "shot.png".into(),
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
        }];
        operation(&db, &home, |tx| {
            tx.put_settings(0, &settings(&["browser"]))?;
            created_session(&tx, TREE, REQUEST, 1)?;
            let request = SubmitSession {
                request_id: STOP.into(),
                tree_id: TREE.into(),
                text: "held".into(),
                mode: SubmitMode::FollowUp,
                target_turn_id: None,
                has_images: true,
                images_digest: None,
                mail: None,
            };
            assert_eq!(
                tx.submit_session_with_images(&identity("browser"), &request, &images, 1)?,
                SessionStop::Reserved
            );
            let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
            tx.settle_delivery(
                &Receipt {
                    proto: frame.proto,
                    admitted_revision: 1,
                    stream: frame.stream,
                    seq: frame.seq,
                    msg_id: frame.msg_id,
                    settlement: Settlement::Applied(json!(STOP)),
                },
                2,
            )?;
            // Push 255 (still retained) vs 256 (rolled off the 256-entry
            // object_protocol_settled window) subsequent same-tree settlements.
            for idx in 0..subsequent_settlements {
                let req_id = format!("00000000-0000-4000-8000-10000000{idx:04x}");
                let extra = SubmitSession {
                    request_id: req_id.clone(),
                    tree_id: TREE.into(),
                    text: "plain".into(),
                    mode: SubmitMode::FollowUp,
                    target_turn_id: None,
                    has_images: false,
                    images_digest: None,
                    mail: None,
                };
                assert_eq!(
                    tx.submit_session_with_images(&identity("browser"), &extra, &[], 10 + idx)?,
                    SessionStop::Reserved
                );
                let next = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
                tx.settle_delivery(
                    &Receipt {
                        proto: next.proto,
                        admitted_revision: 1,
                        stream: next.stream,
                        seq: next.seq,
                        msg_id: next.msg_id,
                        settlement: Settlement::Applied(json!(req_id)),
                    },
                    11 + idx,
                )?;
            }
            // Simulate base-version 24h control pruning while the held blob survives.
            assert!(
                tx.object.sql().run(
                    "DELETE FROM home_stop_session WHERE settled_at IS NOT NULL AND settled_at < ?1",
                    &[super::super::sql::Bind::I64(86_400_005)],
                )? >= 1
            );
            Ok(())
        });

        // Reopening after upgrade must preserve the held blob across both sweep
        // and new staging at both 255 and 256 subsequent settlements, while an
        // ordinary unsubmitted staged upload still expires after retention even
        // across a Home reopen, and terminal refused creations do not block
        // reclaiming the unknown-owner blob once the only real tree is deleted.
        let home = Home::open(&db, "ignored", 86_400_010).unwrap();
        let refused_req = "00000000-0000-4000-8000-999999999999";
        let refused_json = serde_json::to_string(&SessionCreation::Refused {
            code: Some(crate::orchestration::protocol::TopologyErrorCode::SchemaMismatch),
            message: Some("schema_mismatch".into()),
        })
        .unwrap();
        operation(&db, &home, |tx| {
            tx.object.sql().run(
                "INSERT INTO home_new_session VALUES(?1,'{}','00000000-0000-4000-8000-999999999998',1,?2)",
                &[Text(refused_req), Text(&refused_json)],
            )?;
            tx.sweep(365 * 86_400_000)?;
            assert_eq!(
                tx.read_command_images(STOP)?.len(),
                1,
                "sweep dropped held blob at {subsequent_settlements} subsequent settlements"
            );
            assert!(tx.stage_command_images("fresh-stage", &images, 365 * 86_400_000)?);
            assert_eq!(
                tx.read_command_images(STOP)?.len(),
                1,
                "new staging dropped held blob at {subsequent_settlements} subsequent settlements"
            );
            Ok(())
        });

        // Reopen between standalone staging and expiry: `fresh-stage` must
        // still expire after BLOB_RETENTION_MS rather than turning into a hold.
        let home = Home::open(&db, "ignored", 365 * 86_400_000 + 10).unwrap();
        operation(&db, &home, |tx| {
            tx.sweep(367 * 86_400_000)?;
            assert_eq!(tx.read_command_images("fresh-stage")?, []);
            assert_eq!(tx.read_command_images(STOP)?.len(), 1);
            // Deleting the only real tree reclaims the held blob and its hold row.
            assert!(matches!(
                tx.delete_session(REQUEST, 367 * 86_400_000)?,
                LifecycleResult::Deleted { .. }
            ));
            tx.finish_cleanup(TREE)?;
            tx.sweep(368 * 86_400_000)?;
            assert_eq!(tx.read_command_images(STOP)?, []);
            assert!(
                tx.object
                    .sql()
                    .optional(
                        "SELECT request_id FROM home_stop_session WHERE request_id=?1",
                        &[Text(STOP)],
                        |_| Ok(()),
                    )?
                    .is_none()
            );
            assert_eq!(
                tx.object.sql().optional(
                    "SELECT result FROM home_new_session WHERE request_id=?1",
                    &[Text(refused_req)],
                    |row| Ok(row.text(0)?.to_owned()),
                )?,
                None
            );
            Ok(())
        });
    }
}

fn check_image_cleanup(legacy: bool) {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let other = "00000000-0000-4000-8000-000000000006";
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        let images = [StagedImageInput {
            name: "shot.png".into(),
            media_type: "image/png".into(),
            bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
        }];
        for (tree, session, id) in [(TREE, REQUEST, STOP), (OTHER_TREE, SESSION, other)] {
            created_session(&tx, tree, session, 1)?;
            let request = SubmitSession {
                request_id: id.into(),
                tree_id: tree.into(),
                text: "held".into(),
                mode: SubmitMode::FollowUp,
                target_turn_id: None,
                has_images: true,
                images_digest: None,
                mail: None,
            };
            let submit =
                || tx.submit_session_with_images(&identity("browser"), &request, &images, 1);
            assert_eq!(submit()?, SessionStop::Reserved);
            let frame = tx.protocol().pending(&format!("tree:{tree}"), 1)?.remove(0);
            tx.settle_delivery(
                &Receipt {
                    proto: frame.proto,
                    admitted_revision: 1,
                    stream: frame.stream,
                    seq: frame.seq,
                    msg_id: frame.msg_id,
                    settlement: Settlement::Applied(json!(id)),
                },
                2,
            )?;
            assert!(matches!(
                submit()?,
                SessionStop::Settled {
                    outcome: super::super::tree::ControlReply::Accepted
                }
            ));
        }
        if legacy {
            assert_eq!(tx.object.sql().run(
                "UPDATE home_stop_session SET request=substr(request,-64) WHERE request LIKE 'tree:%'",
                &[],
            )?, 2);
        }
        Ok(())
    });
    let home = Home::open(&db, "ignored", 3).unwrap();
    operation(&db, &home, |tx| {
        tx.object
            .sql()
            .run("DELETE FROM object_protocol_settled", &[])?;
        if legacy {
            // The second tree's delivery evidence had already aged out at
            // upgrade. Keep its unknown draft until the last tree is gone.
            tx.object.sql().run(
                "UPDATE home_stop_session SET request=substr(request,-64) WHERE request_id=?1",
                &[Text(other)],
            )?;
        }
        tx.sweep(365 * 86_400_000)?;
        assert_eq!(tx.read_command_images(STOP)?.len(), 1);
        assert!(matches!(
            tx.delete_session(REQUEST, 365 * 86_400_000)?,
            LifecycleResult::Deleted { .. }
        ));
        tx.finish_cleanup(TREE)?;
        tx.sweep(730 * 86_400_000)?;
        assert_eq!(tx.read_command_images(STOP)?, []);
        assert_eq!(tx.read_command_images(other)?.len(), 1);
        assert!(
            tx.object
                .sql()
                .optional(
                    "SELECT request_id FROM home_stop_session WHERE request_id=?1",
                    &[Text(STOP)],
                    |_| Ok(())
                )?
                .is_none()
        );
        tx.delete_session(SESSION, 730 * 86_400_000)?;
        tx.finish_cleanup(OTHER_TREE)?;
        tx.sweep(731 * 86_400_000)?;
        assert_eq!(tx.read_command_images(other)?, []);
        Ok(())
    });
}

#[test]
fn deleting_a_session_drops_the_rows_only_it_needed() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        created_session(&tx, TREE, REQUEST, 1)?;
        tx.put_settings(1, &settings(&["browser", "other"]))?;
        created_session(&tx, OTHER_TREE, SESSION, 2)?;
        tx.put_settings(2, &settings(&["browser"]))?;
        tx.rename_session(REQUEST, Some("named"), 5)?;
        // Revisions 1 and 2 are pinned by the two sessions, 3 is current.
        assert!(tx.settings_at(1)?.is_some());
        assert!(matches!(
            tx.delete_session(REQUEST, 10)?,
            LifecycleResult::Deleted { .. }
        ));
        assert!(tx.settings_at(1)?.is_none());
        assert!(tx.settings_at(2)?.is_some());
        assert!(tx.settings_at(3)?.is_some());
        assert_eq!(tx.lifecycle_work()?, [(TREE.to_owned(), None, true)]);
        tx.finish_cleanup(TREE)?;
        for (table, column) in [
            ("home_new_session", "tree_id"),
            ("home_session_override", "tree"),
        ] {
            let key = if column == "tree" {
                format!("tree:{TREE}")
            } else {
                TREE.into()
            };
            assert_eq!(
                tx.protocol().sql().optional(
                    &format!("SELECT 1 FROM {table} WHERE {column}=?1"),
                    &[Text(&key)],
                    |_| Ok(())
                )?,
                None,
                "{table}"
            );
        }
        // The tombstone keeps the session gone: a delayed Tree projection
        // and late history are refused, and the other session is untouched.
        assert_eq!(
            tx.project_directory(&DirectoryProjection {
                proto: 1,
                stream: Stream {
                    src: format!("tree:{TREE}"),
                    dst: "home".into()
                },
                revision: u64::MAX - 1,
                body: Some(json!({ "session": REQUEST })),
            })?,
            ProjectionResult::Unchanged
        );
        assert_eq!(
            tx.index_history(&HistoryBatch {
                tree: format!("tree:{TREE}"),
                entries: vec![HistoryEntry {
                    turn_id: "turn".into(),
                    ord: 0,
                    role: HistoryRole::User,
                    text: "late".into(),
                    created_at: 11,
                }],
            })?,
            0
        );
        assert!(!tx.owns_tree(TREE)?);
        assert!(tx.owns_tree(OTHER_TREE)?);
        assert_eq!(
            tx.delete_session(REQUEST, 12)?,
            LifecycleResult::UnknownSession
        );
        let rows = tx.directory()?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].stream.src, format!("tree:{OTHER_TREE}"));
        Ok(())
    });
}

#[test]
fn unpair_waits_for_live_sessions_and_frees_the_name_for_a_new_key() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let rekeyed = RunnerPin {
        runner_key: "rekeyed-public".into(),
        ..pin()
    };
    let project = |tx: &HomeTransaction<'_, NativeTransaction<'_>>, revision, busy| {
        tx.project_directory(&DirectoryProjection {
            proto: 1,
            stream: Stream {
                src: format!("tree:{TREE}"),
                dst: "home".into(),
            },
            revision,
            body: Some(json!({ "session": SESSION, "runner": { "name": "remote" }, "busy": busy })),
        })
    };
    operation(&db, &home, |tx| {
        assert!(tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin())
        )?);
        // A different key cannot replace a live pin without an unpair.
        assert!(!tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            Some(&pin()),
            &PairingProof::Bound(rekeyed.clone())
        )?);
        project(&tx, 1, true)?;
        assert!(tx.runner_has_live_sessions("remote")?);
        assert!(!tx.runner_has_live_sessions("other")?);
        project(&tx, 2, false)?;
        assert!(!tx.runner_has_live_sessions("remote")?);
        // A busy session on another runner with an open child placed on
        // this one, by the stable id its pin proves, holds the pin too.
        let remote_child = |revision, runners: Value| {
            tx.project_directory(&DirectoryProjection {
                proto: 1,
                stream: Stream {
                    src: format!("tree:{TREE}"),
                    dst: "home".into(),
                },
                revision,
                body: Some(json!({ "session": SESSION, "runner": { "name": "mac" },
                    "busy": true, "remote_runners": runners })),
            })
        };
        remote_child(3, json!([pin().machine]))?;
        assert!(tx.runner_has_live_sessions("remote")?);
        // Naming the runner, not its proven id, is no placement.
        remote_child(4, json!(["remote"]))?;
        assert!(!tx.runner_has_live_sessions("remote")?);
        project(&tx, 5, false)?;
        // Unpair evidence names the exact current pin.
        assert!(!tx.apply_pairing_proof(
            PairingChange::Unpair("remote"),
            Some(&pin()),
            &PairingProof::TerminalJobs(rekeyed.clone())
        )?);
        assert!(tx.apply_pairing_proof(
            PairingChange::Unpair("remote"),
            Some(&pin()),
            &PairingProof::TerminalJobs(pin())
        )?);
        assert_eq!(tx.runner_pin("remote")?, None);
        assert!(tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(rekeyed.clone())
        )?);
        assert_eq!(tx.runner_pin("remote")?, Some(rekeyed));
        Ok(())
    });
}

#[test]
fn new_session_freezes_inline_account_template_and_model_choices() {
    use super::super::tree::TreeRequest;
    use crate::orchestration::protocol::{TemplateName, TopologyErrorCode};
    use plakd_wire_types::wire::{AccountChoice, CreationModel};

    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = identity("browser");
    // `coder` and `reviewer` both bind the claude kind; `helper` binds codex.
    let mut document = settings(&["browser"]);
    let coder = document.templates["coder"].clone();
    let card = |account: &str, model: &str| {
        let mut card = coder.clone();
        card.account = account.into();
        card.model = model.into();
        card.description = "Card".into();
        card
    };
    document
        .templates
        .insert("coder".into(), card("claude", "claude-sonnet-5"));
    document
        .templates
        .insert("reviewer".into(), card("claude", "claude-sonnet-5"));
    document
        .templates
        .insert("helper".into(), card("codex", "gpt-5.6-luna"));
    document.default_profile.working_set = vec!["reviewer".into(), "helper".into()];
    let ids = [
        "00000000-0000-4000-8000-000000000011",
        "00000000-0000-4000-8000-000000000012",
        "00000000-0000-4000-8000-000000000013",
        "00000000-0000-4000-8000-000000000014",
        "00000000-0000-4000-8000-000000000015",
    ];
    let request = |id: &str| NewSession {
        request_id: id.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    let choice = |kind: &str, account: &str| AccountChoice {
        kind: kind.into(),
        account: account.into(),
    };
    operation(&db, &home, |tx| {
        tx.put_settings(0, &document)?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        let epoch = |request: &NewSession| -> Result<_> {
            assert!(matches!(
                tx.new_session(
                    &browser,
                    request,
                    &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
                    &request.request_id,
                    SESSION,
                    0
                )?,
                SessionCreation::Pending { .. }
            ));
            let dst = format!("tree:{}", request.request_id);
            let envelope = tx.protocol().pending(&dst, 1)?.remove(0);
            let TreeRequest::CreateTree(create) = serde_json::from_value(envelope.body)? else {
                panic!("expected a create");
            };
            Ok(create.profile.epoch)
        };
        let account = |epoch: &crate::orchestration::epoch::OrchestrationSnapshot, name: &str| {
            epoch
                .binding(&TemplateName::parse(name).unwrap())
                .unwrap()
                .account
                .clone()
        };
        // A placement-only request binds each template's own account.
        let plain = epoch(&request(ids[0]))?;
        assert_eq!(
            (
                plain.root_account.as_str(),
                account(&plain, "reviewer"),
                account(&plain, "helper")
            ),
            ("claude", "claude".into(), "codex".into())
        );
        // One choice per kind rebinds every template of that kind, only.
        let mut accounts = request(ids[1]);
        accounts.accounts = vec![choice("claude", "claude/work")];
        let chosen = epoch(&accounts)?;
        assert_eq!(
            (
                chosen.root_account.as_str(),
                account(&chosen, "coder"),
                account(&chosen, "reviewer"),
                account(&chosen, "helper")
            ),
            (
                "claude/work",
                "claude/work".into(),
                "claude/work".into(),
                "codex".into()
            )
        );
        assert_ne!(chosen.digest, plain.digest);
        // An inline root template and root account; the working set stays.
        let mut inline = request(ids[2]);
        inline.template = Some("reviewer".into());
        inline.model = Some(CreationModel {
            account: "claude/other".into(),
            model: "claude-sonnet-5".into(),
        });
        let inline = epoch(&inline)?;
        assert_eq!(
            (
                inline.root_template.as_deref(),
                inline.root_account.as_str(),
                account(&inline, "reviewer"),
                account(&inline, "helper")
            ),
            (
                Some("reviewer"),
                "claude/other",
                "claude".into(),
                "codex".into()
            )
        );
        // Choices a hosted line cannot bind are refused with a reason.
        for (id, change) in [
            (ids[3], (Some(choice("claude", "codex/work")), None)),
            (
                ids[4],
                (
                    None,
                    Some(CreationModel {
                        account: "claude".into(),
                        model: "another-model".into(),
                    }),
                ),
            ),
        ] {
            let mut refused = request(id);
            refused.accounts.extend(change.0);
            refused.model = change.1;
            let outcome = tx.new_session(
                &browser,
                &refused,
                &SessionPlace::folder(&refused.workspace, WorkspaceVerdict::Unchecked, None),
                id,
                SESSION,
                0,
            )?;
            assert!(
                matches!(
                    &outcome,
                    SessionCreation::Refused {
                        code: Some(TopologyErrorCode::SchemaMismatch),
                        message: Some(_),
                    }
                ),
                "{outcome:?}"
            );
            assert_eq!(
                tx.protocol().pending(&format!("tree:{id}"), 1)?,
                Vec::<Envelope>::new()
            );
        }
        Ok(())
    });
}

#[test]
fn a_fork_copies_its_sources_binding_and_seed_and_replays_by_request_id() {
    use super::super::tree::{ForkSource, TreeRequest};
    use crate::orchestration::tree::hosted::line_for_node;

    const FORK: &str = "00000000-0000-4000-8000-000000000021";
    const FORK_TREE: &str = "00000000-0000-4000-8000-000000000022";
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = identity("browser");
    let created = NewSession {
        request_id: REQUEST.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        tx.new_session(
            &browser,
            &created,
            &SessionPlace::folder(&created.workspace, WorkspaceVerdict::Unchecked, None),
            TREE,
            SESSION,
            0,
        )?;
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(source_create) = serde_json::from_value(frame.body.clone())?
        else {
            panic!("expected a create");
        };
        tx.settle_delivery(
            &Receipt {
                proto: frame.proto,
                admitted_revision: 1,
                stream: frame.stream,
                seq: frame.seq,
                msg_id: frame.msg_id,
                settlement: Settlement::Applied(json!({"kind":"created"})),
            },
            1,
        )?;
        // A later settings change does not rebind the fork.
        tx.put_settings(1, &settings(&["browser", "later"]))?;
        let source = ForkSource {
            source_line: line_for_node(TREE, TREE).unwrap(),
            source_head: "fixture-head".into(),
            settings_revision: source_create.settings_revision,
            profile: source_create.profile.clone(),
            runner: source_create.runner.clone(),
            imported_rows: Vec::new(),
        };
        let fork = |tree_id: &str, account: Option<&str>, head: &str| ForkSession {
            request_id: FORK.into(),
            tree_id: tree_id.into(),
            account: account.map(str::to_owned),
            source: ForkSource {
                source_head: head.into(),
                ..source.clone()
            },
            history_digest: "ab".repeat(32),
        };
        // Another tree, or another account, is refused before any write.
        assert_eq!(
            tx.fork(
                &browser,
                &fork(OTHER_TREE, None, "h"),
                FORK_TREE,
                FORK_TREE,
                2
            )?,
            SessionCreation::Refused {
                code: None,
                message: None
            }
        );
        assert!(matches!(
            tx.fork(
                &browser,
                &fork(TREE, Some("codex"), "h"),
                FORK_TREE,
                FORK_TREE,
                2
            )?,
            SessionCreation::Refused { code: Some(_), .. }
        ));
        assert_eq!(
            tx.protocol().pending(&format!("tree:{FORK_TREE}"), 1)?,
            Vec::<Envelope>::new()
        );
        assert_eq!(
            tx.fork(
                &browser,
                &fork(TREE, Some("openai"), "h1"),
                FORK_TREE,
                FORK_TREE,
                2
            )?,
            SessionCreation::Pending {
                tree_id: FORK_TREE.into()
            }
        );
        let frame = tx
            .protocol()
            .pending(&format!("tree:{FORK_TREE}"), 1)?
            .remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(frame.body)? else {
            panic!("expected a create");
        };
        assert_eq!(
            (
                &create.profile,
                &create.runner,
                create.settings_revision,
                &create.seed
            ),
            (
                &source_create.profile,
                &source_create.runner,
                1,
                &Some(super::super::tree::HistorySeed {
                    source_line: source.source_line.clone(),
                    source_head: "h1".into(),
                    history_digest: "ab".repeat(32),
                    moved: None,
                })
            )
        );
        // A retry after the source moved answers the fork already reserved.
        assert_eq!(
            tx.fork(
                &browser,
                &fork(TREE, Some("openai"), "h2"),
                OTHER_TREE,
                OTHER_TREE,
                3
            )?,
            SessionCreation::Pending {
                tree_id: FORK_TREE.into()
            }
        );
        assert_eq!(
            tx.protocol().pending(&format!("tree:{OTHER_TREE}"), 1)?,
            Vec::<Envelope>::new()
        );
        Ok(())
    });
}

#[test]
fn new_session_freezes_settings_bounds_and_refuses_a_workspace_its_runner_refused() {
    use super::super::tree::TreeRequest;
    use plakd_wire_types::wire::WorkspaceRefusalKind;

    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = identity("browser");
    let mut document = settings(&["browser"]);
    document.orchestration.max_depth = 3;
    document.orchestration.max_children = 16;
    document.orchestration.max_nodes = 40;
    document.orchestration.workspace_idle_seconds = 120;
    let request = |id: &str| NewSession {
        request_id: id.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    let refused = WorkspaceVerdict::Refused {
        refusal: WorkspaceRefusalKind::NotCanonical,
        canonical: Some("/real/work".into()),
    };
    let refused = SessionPlace::folder("/work", refused, None);
    operation(&db, &home, |tx| {
        tx.put_settings(0, &document)?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        // The runner's refusal reaches the client and reserves nothing.
        let outcome = tx.new_session(&browser, &request(STOP), &refused, TREE, SESSION, 0)?;
        assert!(
            matches!(
                &outcome,
                SessionCreation::Refused { code: None, message: Some(message) }
                    if message.contains("not_canonical") && message.contains("`/real/work`")
            ),
            "{outcome:?}"
        );
        assert_eq!(
            tx.protocol().pending(&format!("tree:{TREE}"), 1)?,
            Vec::<Envelope>::new()
        );
        // A valid workspace freezes the settings' bounds into the epoch.
        assert!(matches!(
            tx.new_session(
                &browser,
                &request(REQUEST),
                &SessionPlace::folder("/work", WorkspaceVerdict::Valid, None),
                TREE,
                SESSION,
                0
            )?,
            SessionCreation::Pending { .. }
        ));
        let envelope = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(envelope.body)? else {
            panic!("expected a create");
        };
        let epoch = create.profile.epoch;
        assert_eq!(
            (
                epoch.max_depth,
                epoch.max_children,
                epoch.max_nodes,
                epoch.workspace_idle_seconds
            ),
            (3, 16, 40, 120)
        );
        assert!(epoch.digest_matches());
        // A replay answers the reservation it made, whatever the runner says now.
        assert_eq!(
            tx.new_session(
                &browser,
                &request(REQUEST),
                &refused,
                OTHER_TREE,
                OTHER_TREE,
                1
            )?,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        Ok(())
    });
}

#[test]
fn default_settings_freeze_the_same_epoch_as_before_the_orchestration_table() {
    use super::super::tree::TreeRequest;
    use crate::orchestration::epoch::{OrchestrationSnapshot, RosterInput};

    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = identity("browser");
    let request = NewSession {
        request_id: REQUEST.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        tx.new_session(
            &browser,
            &request,
            &SessionPlace::folder(&request.workspace, WorkspaceVerdict::Unchecked, None),
            TREE,
            SESSION,
            0,
        )?;
        let envelope = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(envelope.body)? else {
            panic!("expected a create");
        };
        let unpinned = OrchestrationSnapshot::freeze(RosterInput::unpinned("example-model"));
        let epoch = create.profile.epoch;
        assert_eq!(
            (
                epoch.max_depth,
                epoch.max_children,
                epoch.max_nodes,
                epoch.workspace_idle_seconds
            ),
            (
                unpinned.max_depth,
                unpinned.max_children,
                unpinned.max_nodes,
                unpinned.workspace_idle_seconds
            )
        );
        Ok(())
    });
}

/// A session's export carries its root's head and binding; Home restores
/// it only in this home, on the pinned machine and a workspace the runner
/// still admits, through the same seeded creation a fork makes.
#[test]
fn an_exported_session_restores_through_a_seeded_creation_only_where_it_still_fits() {
    use super::super::line::{ExportReply, LineExport, LineHistory, seed_fixture};
    use super::super::tree::{ForkSource, HistorySeed, TreeRequest};
    use crate::orchestration::tree::hosted::line_for_node;
    use plakd_wire_types::wire::WorkspaceRefusalKind;

    const IMPORT: &str = "00000000-0000-4000-8000-000000000031";
    const IMPORT_TREE: &str = "00000000-0000-4000-8000-000000000032";
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let browser = identity("browser");
    let owner = identity("owner");
    let created = NewSession {
        request_id: REQUEST.into(),
        runner: RunnerLabel {
            name: "remote".into(),
            runner_id: pin().machine,
        },
        workspace: "/work".into(),
        profile: None,
        template: None,
        model: None,
        accounts: Vec::new(),
        project: None,
    };
    let (history, _, _) = seed_fixture().unwrap();
    let line = line_for_node(TREE, TREE).unwrap();
    let export = LineExport {
        line: line.clone(),
        head: "fixture-head".into(),
        history: LineHistory::from_portable(&history).unwrap(),
        history_digest: "cd".repeat(32),
    };
    let reply = |export: &LineExport| {
        serde_json::to_string(&ExportReply::Export(Box::new(export.clone()))).unwrap()
    };
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        tx.new_session(
            &browser,
            &created,
            &SessionPlace::folder(&created.workspace, WorkspaceVerdict::Unchecked, None),
            TREE,
            SESSION,
            0,
        )?;
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(source_create) = serde_json::from_value(frame.body.clone())?
        else {
            panic!("expected a create");
        };
        let source = ForkSource {
            source_line: line.clone(),
            source_head: "fixture-head".into(),
            settings_revision: source_create.settings_revision,
            profile: source_create.profile.clone(),
            runner: source_create.runner.clone(),
            imported_rows: Vec::new(),
        };

        // Assembly: the line's export of exactly the head the binding names.
        let assemble = |source: &ForkSource, reply: &str| {
            SessionExport::assemble("home-id", SESSION, Some("t".into()), source.clone(), reply)
                .unwrap()
        };
        let text = assemble(&source, &reply(&export)).unwrap();
        let moved = LineExport {
            head: "later-head".into(),
            ..export.clone()
        };
        assert!(matches!(
            assemble(&source, &reply(&moved)),
            Err(DocumentRefusal::Invalid(_))
        ));
        let busy = serde_json::to_string(&ExportReply::Refused {
            reason: "unsettled".into(),
            processes: true,
        })?;
        assert_eq!(
            assemble(&source, &busy),
            Err(DocumentRefusal::Unexportable {
                reason: "unsettled".into(),
                processes: true
            })
        );

        // Reading: version 16 round-trips; 15 predates the cut and 14 is
        // not admitted; a mismatched history or a malformed commitment is
        // refused.
        let document = SessionExport::read(&text).unwrap();
        assert_eq!(
            (&document.source, &document.export, document.version),
            (&source, &export, 16)
        );
        let edited = |edit: &dyn Fn(&mut Value)| {
            let mut value: Value = serde_json::from_str(&text).unwrap();
            edit(&mut value);
            SessionExport::read(&value.to_string())
        };
        assert!(matches!(
            edited(&|value| value["version"] = json!(15)),
            Err(DocumentRefusal::Invalid(message)) if message.contains("before the runtime format cut")
        ));
        assert!(matches!(
            edited(&|value| value["version"] = json!(14)),
            Err(DocumentRefusal::Invalid(message)) if message.contains("version 16 or 15")
        ));
        for edit in [
            &(|value: &mut Value| value["export"]["head"] = json!("other")) as &dyn Fn(&mut Value),
            &|value| value["export"]["history_digest"] = json!("AB".repeat(32)),
            &|value| value["kind"] = json!("host_upgrade"),
            &|value| value["extra"] = json!(1),
        ] {
            assert!(edited(edit).is_err());
        }

        // Import refusals reserve nothing.
        let import = |document: &SessionExport, verdict: &WorkspaceVerdict| {
            tx.import_session(
                &owner,
                IMPORT,
                document,
                verdict,
                IMPORT_TREE,
                IMPORT_TREE,
                2,
            )
        };
        let refusal = |outcome: SessionCreation| match outcome {
            SessionCreation::Refused {
                code: None,
                message: Some(message),
            } => message,
            other => panic!("expected a refusal, got {other:?}"),
        };
        let mut elsewhere = document.clone();
        elsewhere.home_id = "other-home".into();
        assert!(refusal(import(&elsewhere, &WorkspaceVerdict::Valid)?).contains("`other-home`"));
        let mut repinned = document.clone();
        repinned.source.runner.runner_id = "other-machine".into();
        assert!(refusal(import(&repinned, &WorkspaceVerdict::Valid)?).contains("no longer paired"));
        let mut unknown = document.clone();
        unknown.source.settings_revision = 9;
        assert!(refusal(import(&unknown, &WorkspaceVerdict::Valid)?).contains("revision 9"));
        let gone = WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::NotFound,
            canonical: None,
        };
        let detail = refusal(import(&document, &gone)?);
        assert!(detail.contains("refused the workspace: not_found") && !detail.contains("/work"));
        assert_eq!(
            tx.protocol().pending(&format!("tree:{IMPORT_TREE}"), 1)?,
            Vec::<Envelope>::new()
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // An admitted import enqueues the fork's seeded create and stages its history atomically.
        assert_eq!(
            import(&document, &WorkspaceVerdict::Unchecked)?,
            SessionCreation::Pending {
                tree_id: IMPORT_TREE.into()
            }
        );
        assert_eq!(
            tx.read_import_stage(&document.stage_key())?,
            Some(reply(&export))
        );
        let frame = tx
            .protocol()
            .pending(&format!("tree:{IMPORT_TREE}"), 1)?
            .remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(frame.body)? else {
            panic!("expected a create");
        };
        assert_eq!(
            (
                &create.profile,
                &create.runner,
                create.settings_revision,
                &create.seed
            ),
            (
                &source_create.profile,
                &source_create.runner,
                source_create.settings_revision,
                &Some(HistorySeed {
                    source_line: line.clone(),
                    source_head: "fixture-head".into(),
                    history_digest: "cd".repeat(32),
                    moved: None,
                })
            )
        );
        assert_eq!(document.staged_reply()?, reply(&export));
        assert_eq!(document.staged_reply_len()?, document.staged_reply()?.len());
        assert_eq!(
            document.stage_key(),
            stage_key(line.as_str(), "fixture-head", &"cd".repeat(32))
        );
        // A replay answers the reservation it made.
        assert_eq!(
            tx.import_session(&owner, IMPORT, &document, &gone, TREE, TREE, 3)?,
            SessionCreation::Pending {
                tree_id: IMPORT_TREE.into()
            }
        );

        // Diagnostics list the source session with its undelivered create.
        tx.project_directory(&DirectoryProjection {
            proto: 1,
            stream: Stream {
                src: format!("tree:{TREE}"),
                dst: "home".into(),
            },
            revision: 4,
            body: Some(
                json!({"session": SESSION, "status": "running", "busy": false,
                "archived": false, "runner": {"name": "remote"}, "workspace": "/work",
                "node": "hidden"}),
            ),
        })?;
        let diagnostics = tx.diagnostics()?;
        assert_eq!(diagnostics.settings_revision, 1);
        assert_eq!(
            diagnostics.runners,
            vec![RunnerDiagnostics {
                name: "remote".into(),
                machine: "machine".into()
            }]
        );
        assert_eq!(
            diagnostics.sessions,
            vec![SessionDiagnostics {
                session: SESSION.into(),
                tree_id: TREE.into(),
                revision: 4,
                row: json!({"status": "running", "busy": false, "archived": false,
                    "runner": {"name": "remote"}, "workspace": "/work"}),
                undelivered: true,
            }]
        );
        Ok(())
    });
}

/// A line's MCP listing is kept and served fresh, then stale past its TTL;
/// a failure marks the server degraded without dropping the listing; a
/// settings save forgets every listing; a revision-4 store gains the table
/// in place.
#[test]
fn mcp_listings_are_kept_aged_marked_degraded_and_forgotten_on_settings_save() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let listing = json!([{ "name": "search", "inputSchema": { "type": "object" } }]);
    operation(&db, &home, |tx| {
        assert_eq!(tx.mcp_listing("lebop:abc", 0)?, None);
        assert!(tx.record_mcp_listing(
            "lebop:abc",
            &McpListingReport::Listed {
                listing: listing.clone()
            },
            1_000,
        )?);
        let entry = tx.mcp_listing("lebop:abc", 1_000 + MCP_LISTING_TTL_MS - 1)?;
        assert_eq!(
            entry,
            Some(McpListingEntry {
                listing: Some(listing.clone()),
                fetched_at: Some(1_000),
                fresh: true,
                failure: None,
                failed_at: None,
                failure_fresh: false,
            })
        );
        let stale = tx
            .mcp_listing("lebop:abc", 1_000 + MCP_LISTING_TTL_MS)?
            .unwrap();
        assert!(!stale.fresh);
        // A failed refresh keeps the last listing and redacts the reason.
        let token = "sk-proj-0123456789abcdefghijklmnop0123456789";
        assert!(tx.record_mcp_listing(
            "lebop:abc",
            &McpListingReport::Failed {
                failure: format!("connect refused for {token}")
            },
            2_000,
        )?);
        let degraded = tx.mcp_listing("lebop:abc", 2_000)?.unwrap();
        assert_eq!(degraded.listing, Some(listing.clone()));
        assert_eq!(degraded.failed_at, Some(2_000));
        assert!(!degraded.failure.as_deref().unwrap().contains(token));
        // A server never listed is degraded with no listing.
        tx.record_mcp_listing(
            "down:def",
            &McpListingReport::Failed {
                failure: "timed out".into(),
            },
            2_000,
        )?;
        let down = tx.mcp_listing("down:def", 2_000)?.unwrap();
        assert_eq!(
            (down.listing, down.fresh, down.failure_fresh),
            (None, false, true)
        );
        let expired_down = tx
            .mcp_listing("down:def", 2_000 + MCP_FAILURE_TTL_MS)?
            .unwrap();
        assert!(!expired_down.failure_fresh);
        // A later listing clears the failure.
        tx.record_mcp_listing(
            "lebop:abc",
            &McpListingReport::Listed {
                listing: listing.clone(),
            },
            3_000,
        )?;
        assert_eq!(tx.mcp_listing("lebop:abc", 3_000)?.unwrap().failure, None);
        // A listing that is no array or is over its bound is not kept.
        assert!(!tx.record_mcp_listing(
            "odd:1",
            &McpListingReport::Listed { listing: json!({}) },
            3_000
        )?);
        let huge = json!(["x".repeat(MAX_MCP_LISTING_BYTES)]);
        assert!(!tx.record_mcp_listing(
            "odd:1",
            &McpListingReport::Listed { listing: huge },
            3_000
        )?);
        assert_eq!(tx.mcp_listing("odd:1", 3_000)?, None);
        assert!(tx.mcp_listing("", 0).is_err());
        // Only the most recently recorded listings are kept.
        for index in 0..MAX_MCP_LISTINGS {
            tx.record_mcp_listing(
                &format!("bulk:{index}"),
                &McpListingReport::Listed { listing: json!([]) },
                4_000 + index,
            )?;
        }
        assert_eq!(tx.mcp_listing("lebop:abc", 5_000)?, None);
        assert!(tx.mcp_listing("bulk:0", 5_000)?.is_some());
        tx.put_settings(0, &settings(&["browser"]))?;
        assert_eq!(tx.mcp_listing("bulk:0", 5_000)?, None);
        Ok(())
    });
    let reopened = Home::open(&db, "ignored", 6_000).unwrap();
    assert_eq!(reopened.schema_revision(), 7);
    operation(&db, &reopened, |tx| {
        tx.record_mcp_listing("lebop:abc", &McpListingReport::Listed { listing }, 6_000)?;
        assert!(tx.mcp_listing("lebop:abc", 6_000)?.unwrap().fresh);
        Ok(())
    });
    assert_eq!(
        Home::open(&db, "ignored", 6_001).unwrap().schema_revision(),
        7
    );
}

/// A version 15 document the epoch-41 build wrote (`3b932c28b`) for a session
/// that ran one scripted tool turn, on home `home-id` and runner `remote`.
const EPOCH_41_EXPORT: &str = include_str!("fixtures/export-v15-epoch-41.json");

/// The same document from the epoch-42 build (`beecf73fc`), the last build
/// that writes epoch 42.
const EPOCH_42_EXPORT: &str = include_str!("fixtures/export-v15-epoch-42.json");

/// Sessions do not cross the cut that introduced version 16: a version 15
/// document is still admitted by its envelope, so `plak` carries it, but
/// Home refuses to restore it and says why.
#[test]
fn a_version_15_export_is_admitted_by_its_envelope_and_refused_for_restore() {
    for document in [EPOCH_41_EXPORT, EPOCH_42_EXPORT] {
        let envelope =
            plakd_wire_types::session_export::Envelope::read(document.as_bytes()).unwrap();
        assert_eq!(envelope.version, 15);
        assert!(envelope.admitted());
        let Err(DocumentRefusal::Invalid(message)) = SessionExport::read(document) else {
            panic!("a version 15 document must not restore");
        };
        assert_eq!(
            message,
            "version 15 documents were written before the runtime format cut, and this host \
             cannot restore them"
        );
    }
}

#[test]
fn home_import_stages_chunk_refcount_release_and_detect_missing_chunks() {
    let db = database();
    let home = Home::open(&db, "home-import", 0).unwrap();
    // Crosses the 128 KiB chunk boundary in the middle of a multi-byte scalar.
    let payload = format!(
        "{}💡{}",
        "a".repeat(export::IMPORT_CHUNK_BYTES - 1),
        "b".repeat(export::IMPORT_CHUNK_BYTES * 2 + 17)
    );
    let key = stage_key("line-1", "head-1", &"ab".repeat(32));
    operation(&db, &home, |tx| {
        assert_eq!(tx.read_import_stage(&key)?, None);
        tx.stage_import("tree-a", &key, payload.as_bytes())?;
        tx.stage_import("tree-b", &key, payload.as_bytes())?;
        assert_eq!(
            tx.read_import_stage(&key)?.as_deref(),
            Some(payload.as_str())
        );
        // Releasing one tree keeps the stage for the remaining tree.
        assert!(tx.release_import("tree-a")?);
        assert!(!tx.release_import("tree-a")?);
        assert_eq!(
            tx.read_import_stage(&key)?.as_deref(),
            Some(payload.as_str())
        );
        Ok(())
    });

    // Persists across Home reopen.
    let reopened = Home::open(&db, "ignored", 10).unwrap();
    operation(&db, &reopened, |tx| {
        assert_eq!(
            tx.read_import_stage(&key)?.as_deref(),
            Some(payload.as_str())
        );
        // Releasing the last holding tree drops both chunks and stage metadata.
        assert!(tx.release_import("tree-b")?);
        assert_eq!(tx.read_import_stage(&key)?, None);
        let chunks = tx.protocol().sql().optional(
            "SELECT stage_key FROM home_import_chunk LIMIT 1",
            &[],
            |_| Ok(()),
        )?;
        assert!(chunks.is_none());

        // Missing chunk corruption is refused explicitly.
        tx.stage_import("tree-c", &key, payload.as_bytes())?;
        tx.protocol().sql().run(
            "DELETE FROM home_import_chunk WHERE stage_key=?1 AND chunk_idx=1",
            &[Text(&key)],
        )?;
        let Err(Error::Protocol("missing import chunk")) = tx.read_import_stage(&key) else {
            panic!("expected missing import chunk error");
        };
        assert!(tx.release_import("tree-c")?);
        assert_eq!(tx.read_import_stage(&key)?, None);
        Ok(())
    });
}

#[test]
fn home_runner_roots_persist_and_unpair_deletes_them_atomically() {
    let db = database();
    let home = Home::open(&db, "home-roots", 0).unwrap();
    let pin = RunnerPin {
        machine: "machine-1".into(),
        runner_key: "rk-1".into(),
        host_key: "hk-1".into(),
    };
    operation(&db, &home, |tx| {
        // Unpaired runner cannot record cached roots.
        assert!(!tx.set_runner_roots("mac", "machine-1", &["/work".into()])?);
        assert!(tx.runner_roots()?.is_empty());

        assert!(tx.apply_pairing_proof(
            PairingChange::Pair("mac"),
            None,
            &PairingProof::Bound(pin.clone()),
        )?);
        assert!(tx.runner_roots()?.is_empty());
        // Mismatched machine is ignored.
        assert!(!tx.set_runner_roots("mac", "other-machine", &["/work".into()])?);
        assert!(tx.runner_roots()?.is_empty());
        assert!(tx.set_runner_roots("mac", "machine-1", &["/work".into(), "/repo".into()])?);
        // Identical write is a no-op.
        assert!(!tx.set_runner_roots("mac", "machine-1", &["/work".into(), "/repo".into()])?);
        // Changed roots update in place.
        assert!(tx.set_runner_roots("mac", "machine-1", &["/work".into()])?);
        let roots = tx.runner_roots()?;
        assert_eq!(
            roots.get("mac"),
            Some(&RunnerRoots {
                machine: "machine-1".into(),
                roots: vec!["/work".into()],
            })
        );
        Ok(())
    });

    // Persists across reopen and is deleted atomically by unpair; a racing
    // listing write after unpair cannot re-insert stale roots.
    let reopened = Home::open(&db, "ignored", 10).unwrap();
    operation(&db, &reopened, |tx| {
        assert_eq!(
            tx.runner_roots()?.get("mac").map(|r| r.roots.as_slice()),
            Some(&["/work".to_owned()][..])
        );
        assert!(tx.apply_pairing_proof(
            PairingChange::Unpair("mac"),
            Some(&pin),
            &PairingProof::TerminalJobs(pin.clone()),
        )?);
        assert!(tx.runner_roots()?.is_empty());
        assert!(!tx.set_runner_roots("mac", "machine-1", &["/stale".into()])?);
        assert!(tx.runner_roots()?.is_empty());
        Ok(())
    });
}

#[test]
fn home_redelivery_failures_persist_and_reset_on_settle_or_delete() {
    let db = database();
    let home = Home::open(&db, "home-backoff", 0).unwrap();
    operation(&db, &home, |tx| {
        assert!(tx.redelivery_failure_counts()?.is_empty());
        assert_eq!(tx.delivery_failed("tree:a")?, 1);
        assert_eq!(tx.delivery_failed("tree:a")?, 2);
        assert_eq!(tx.delivery_failed("tree:b")?, 1);
        Ok(())
    });

    let reopened = Home::open(&db, "ignored", 10).unwrap();
    operation(&db, &reopened, |tx| {
        assert_eq!(tx.delivery_failed("tree:a")?, 3);
        let counts = tx.redelivery_failure_counts()?;
        assert_eq!(counts.get("tree:a"), Some(&3));
        assert_eq!(counts.get("tree:b"), Some(&1));
        tx.delivery_settled("tree:a")?;
        assert_eq!(tx.redelivery_failure_counts()?.get("tree:a"), None);
        assert_eq!(tx.delivery_failed("tree:a")?, 1);
        tx.delivery_settled("tree:a")?;
        tx.delivery_settled("tree:b")?;
        assert!(tx.redelivery_failure_counts()?.is_empty());

        // Settling a refused CreateTree releases its staged import and clears redelivery failures.
        tx.put_settings(0, &settings(&["browser"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        let create = NewSession {
            request_id: REQUEST.into(),
            runner: RunnerLabel {
                name: "remote".into(),
                runner_id: pin().machine,
            },
            workspace: "/work".into(),
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
            project: None,
        };
        assert_eq!(
            tx.new_session(
                &identity("browser"),
                &create,
                &SessionPlace::folder(&create.workspace, WorkspaceVerdict::Unchecked, None),
                TREE,
                SESSION,
                11,
            )?,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        let key = stage_key("line-refused", "head-refused", &"ef".repeat(32));
        tx.stage_import(TREE, &key, b"{\"export\":{}}")?;
        assert_eq!(tx.delivery_failed(&format!("tree:{TREE}"))?, 1);
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let receipt = Receipt {
            proto: frame.proto,
            admitted_revision: 1,
            stream: frame.stream,
            seq: frame.seq,
            msg_id: frame.msg_id,
            settlement: Settlement::Fenced,
        };
        assert_eq!(
            tx.settle_delivery(&receipt, 12)?,
            (Acknowledgement::Settled, false)
        );
        assert_eq!(tx.read_import_stage(&key)?, None);
        assert!(tx.redelivery_failure_counts()?.is_empty());
        Ok(())
    });
}

/// The tree applied and accepted Home's next delivery to it.
fn accept(tx: &HomeTransaction<'_, impl Sql>, answer: Value, now: i64) {
    let mut frames = tx.protocol().pending(&format!("tree:{TREE}"), 1).unwrap();
    let frame = frames.remove(0);
    let receipt = Receipt {
        proto: frame.proto,
        admitted_revision: 1,
        stream: frame.stream,
        seq: frame.seq,
        msg_id: frame.msg_id,
        settlement: Settlement::Applied(answer),
    };
    tx.settle_delivery(&receipt, now).unwrap();
}

const ACCEPTED: SessionStop = SessionStop::Settled {
    outcome: super::super::tree::ControlReply::Accepted,
};

/// What the user sent a session is known by its id for as long as the
/// session exists: after a day, many later messages and its archive too. An
/// archived session takes nothing new, and a deleted one leaves no record.
#[test]
fn a_message_sent_again_much_later_is_still_one_delivery() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    let prompt = "00000000-0000-4000-8000-0000000000b1";
    let mut user = identity("browser");
    user.exp = i64::from(u32::MAX);
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        created_session(&tx, TREE, REQUEST, 1)?;
        let mail = |id: &str, now| {
            let message = MessageNode {
                request_id: id.into(),
                tree_id: TREE.into(),
                target: "c1".into(),
                text: "once".into(),
            };
            tx.message_node(&user, &message, now)
        };
        let submit = |id: &str, now| {
            let request = SubmitSession {
                request_id: id.into(),
                tree_id: TREE.into(),
                text: "once".into(),
                mode: SubmitMode::Prompt,
                target_turn_id: None,
                has_images: false,
                images_digest: None,
                mail: None,
            };
            tx.submit_session_with_images(&user, &request, &[], now)
        };
        assert_eq!(submit(prompt, 5)?, SessionStop::Reserved);
        accept(&tx, json!(prompt), 5);
        for n in 0..=256 {
            let id = format!("00000000-0000-4000-8000-10000000{n:04x}");
            assert_eq!(mail(&id, 10 + n)?, SessionStop::Reserved);
            accept(&tx, json!("accepted"), 10 + n);
        }
        let first = "00000000-0000-4000-8000-100000000000";
        let later = 3 * lifecycle::CONTROL_REPLAY_MS;
        tx.sweep(later)?;
        for archived in [false, true] {
            tx.archive_session(REQUEST, archived, later)?;
            assert_eq!(mail(first, later)?, ACCEPTED);
            assert_eq!(submit(prompt, later)?, ACCEPTED);
        }
        assert_eq!(mail(STOP, later)?, SessionStop::Refused);
        assert_eq!(submit(OTHER_TREE, later)?, SessionStop::Refused);
        let queued = tx.protocol().pending(&format!("tree:{TREE}"), 1)?;
        assert_eq!(queued, []);

        tx.delete_session(REQUEST, later)?;
        let known = tx.protocol().sql().optional(
            "SELECT request_id FROM home_stop_session LIMIT 1",
            &[],
            |row| Ok(row.text(0)?.to_owned()),
        )?;
        assert_eq!(known, None);
        assert_eq!(mail(first, later)?, SessionStop::Refused);
        Ok(())
    });
}

/// Mail to the root goes as what the root does asks for. The same mail sent
/// again after that changed is one delivery; more urgent mail is other mail.
#[test]
fn mail_to_the_root_sent_again_is_one_delivery_whatever_the_root_does() {
    use SubmitMode::{FollowUp, Prompt, Steer};
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        created_session(&tx, TREE, REQUEST, 1)?;
        let cases = [
            (Some(false), Prompt, FollowUp),
            (Some(false), FollowUp, Prompt),
            (Some(true), Prompt, Steer),
            (Some(true), Steer, Prompt),
        ];
        for (n, (mail, first, again)) in cases.into_iter().enumerate() {
            let id = format!("00000000-0000-4000-8000-20000000{n:04x}");
            let send = |mail, mode| {
                let request = SubmitSession {
                    request_id: id.clone(),
                    tree_id: TREE.into(),
                    text: "look".into(),
                    mode,
                    target_turn_id: (mode != Prompt).then(|| "turn".into()),
                    has_images: false,
                    images_digest: None,
                    mail,
                };
                tx.submit_session_with_images(&identity("browser"), &request, &[], 7)
            };
            assert_eq!(send(mail, first)?, SessionStop::Reserved);
            assert_eq!(send(mail, again)?, SessionStop::Pending);
            accept(&tx, json!(id), 8);
            assert_eq!(send(mail, again)?, ACCEPTED);
            // A prompt is not mail: it says itself how it goes.
            assert_eq!(send(None, again)?, SessionStop::Conflict);
            let queued = tx.protocol().pending(&format!("tree:{TREE}"), 1)?;
            assert_eq!(queued, []);
        }
        Ok(())
    });
}

/// A message to a sub-agent sent again under its id, before or after the
/// tree answered, is one delivery. Other words under that id are refused.
#[test]
fn a_message_to_a_sub_agent_sent_again_is_one_delivery() {
    let db = database();
    let home = Home::open(&db, "home-id", 0).unwrap();
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["browser"]))?;
        created_session(&tx, TREE, REQUEST, 1)?;
        let message = |text: &str| MessageNode {
            request_id: STOP.into(),
            tree_id: TREE.into(),
            target: "c1".into(),
            text: text.into(),
        };
        let send = |text: &str, now| tx.message_node(&identity("browser"), &message(text), now);
        assert_eq!(send("look", 7)?, SessionStop::Reserved);
        assert_eq!(send("look", 8)?, SessionStop::Pending);
        let frames = tx.protocol().pending(&format!("tree:{TREE}"), 8)?;
        assert_eq!(frames.len(), 1);
        let frame = frames.into_iter().next().unwrap();
        assert_eq!(
            frame.body,
            json!({"kind": "message_node", "target": "c1", "text": "look", "sent_at_ms": 7})
        );
        tx.settle_delivery(
            &Receipt {
                proto: frame.proto,
                admitted_revision: 1,
                stream: frame.stream,
                seq: frame.seq,
                msg_id: frame.msg_id,
                settlement: Settlement::Applied(json!("accepted")),
            },
            9,
        )?;
        assert!(matches!(send("look", 10)?, SessionStop::Settled { .. }));
        assert_eq!(send("look again", 11)?, SessionStop::Conflict);
        assert_eq!(tx.protocol().pending(&format!("tree:{TREE}"), 8)?, []);
        Ok(())
    });
}

#[test]
fn adopt_session_rebinds_home_runner_and_settings_while_preserving_guards() {
    use super::super::line::{ExportReply, LineExport, LineHistory, seed_fixture};
    use super::super::tree::{ForkSource, HistorySeed, TreeRequest};
    use crate::orchestration::tree::hosted::line_for_node;
    use plakd_wire_types::wire::WorkspaceRefusalKind;

    const ADOPT_REQ: &str = "00000000-0000-4000-8000-000000000041";
    const ADOPT_TREE: &str = "00000000-0000-4000-8000-000000000042";
    const ADOPT_SESSION: &str = "00000000-0000-4000-8000-000000000043";

    // Export a settled session from Home A (home-a, runner machine-a, settings rev 1).
    let db_a = database();
    let home_a = Home::open(&db_a, "home-a", 0).unwrap();
    let browser_a = identity("alice");
    let owner = identity("owner");
    let line = line_for_node(TREE, TREE).unwrap();
    let (history, _, _) = seed_fixture().unwrap();
    let export = LineExport {
        line: line.clone(),
        head: "fixture-head".into(),
        history: LineHistory::from_portable(&history).unwrap(),
        history_digest: "ab".repeat(32),
    };
    let export_reply = serde_json::to_string(&ExportReply::Export(Box::new(export))).unwrap();
    let (document, source_profile) = operation(&db_a, &home_a, |tx| {
        tx.put_settings(0, &settings(&["alice"]))?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        let created = NewSession {
            request_id: REQUEST.into(),
            runner: RunnerLabel {
                name: "remote".into(),
                runner_id: pin().machine,
            },
            workspace: "/work".into(),
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
            project: None,
        };
        tx.new_session(
            &browser_a,
            &created,
            &SessionPlace::folder(&created.workspace, WorkspaceVerdict::Unchecked, None),
            TREE,
            SESSION,
            0,
        )?;
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(source_create) = serde_json::from_value(frame.body)? else {
            panic!("expected a create");
        };
        let source = ForkSource {
            source_line: line.clone(),
            source_head: "fixture-head".into(),
            settings_revision: 9,
            profile: source_create.profile.clone(),
            runner: source_create.runner,
            imported_rows: Vec::new(),
        };
        let text = SessionExport::assemble("home-a", SESSION, None, source, &export_reply)?
            .expect("export assembly");
        Ok((SessionExport::read(&text).unwrap(), source_create.profile))
    });

    // Target Home B has a distinct home_id, distinct runner machine_id, and settings rev 2.
    let db_b = database();
    let home_b = Home::open(&db_b, "home-b", 0).unwrap();
    let target_pin = RunnerPin {
        machine: "machine-b".into(),
        runner_key: "runner-b-public".into(),
        host_key: "host-b-public".into(),
    };
    let refusal = |outcome: SessionCreation| match outcome {
        SessionCreation::Refused {
            code: None,
            message: Some(message),
        } => message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    operation(&db_b, &home_b, |tx| {
        // Strict default import refuses cross-home document.
        let strict_err = refusal(tx.import_session(
            &owner,
            ADOPT_REQ,
            &document,
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(strict_err.contains("`home-a`"), "{strict_err}");

        // Adopt refuses when runner.name is not paired on target home.
        let unpaired = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            None,
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(unpaired.contains("not paired"), "{unpaired}");

        // Pair target runner, but target home still has no settings revision (rev 0).
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(target_pin.clone()),
        )?;
        let no_settings = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(
            no_settings.contains("no settings revision"),
            "{no_settings}"
        );

        // Push settings to rev 2 on target home.
        tx.put_settings(0, &settings(&["bob"]))?;
        tx.put_settings(1, &settings(&["bob", "carol"]))?;

        // Checked machine mismatch (TOCTOU guard) refuses cleanly.
        let drifted = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("stale-machine"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(drifted.contains("pairing changed"), "{drifted}");

        // Unconsented workspace root is still refused under --adopt.
        let refused_ws = WorkspaceVerdict::Refused {
            refusal: WorkspaceRefusalKind::OutsideRoots,
            canonical: None,
        };
        let ws_err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &refused_ws,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(
            ws_err.contains("refused the workspace: outside_roots"),
            "{ws_err}"
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // Adopt succeeds: rebinds home_id, runner.runner_id, settings_revision while
        // preserving frozen profile binding and seed commitment.
        assert_eq!(
            tx.adopt_session(
                &owner,
                ADOPT_REQ,
                &document,
                Some("machine-b"),
                &WorkspaceVerdict::Valid,
                ADOPT_TREE,
                ADOPT_SESSION,
                2,
            )?,
            SessionCreation::Pending {
                tree_id: ADOPT_TREE.into()
            }
        );
        assert_eq!(
            tx.read_import_stage(&document.stage_key())?,
            Some(export_reply.clone())
        );
        let frame = tx
            .protocol()
            .pending(&format!("tree:{ADOPT_TREE}"), 2)?
            .remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(frame.body)? else {
            panic!("expected CreateTree");
        };
        assert_eq!(create.home_id, "home-b");
        assert_eq!(create.runner.name, "remote");
        assert_eq!(create.runner.runner_id, "machine-b");
        assert_eq!(create.settings_revision, 2);
        assert_eq!(create.profile, source_profile);
        assert_eq!(
            create.seed,
            Some(HistorySeed {
                source_line: line.clone(),
                source_head: "fixture-head".into(),
                history_digest: "ab".repeat(32),
                moved: None,
            })
        );

        // Replaying with the same request_id under adopt mode returns the reservation.
        assert_eq!(
            tx.adopt_session(
                &owner,
                ADOPT_REQ,
                &document,
                Some("machine-b"),
                &refused_ws,
                OTHER_TREE,
                OTHER_TREE,
                3,
            )?,
            SessionCreation::Pending {
                tree_id: ADOPT_TREE.into()
            }
        );

        // Reusing the same request_id under non-adopt mode is refused because input fences mode.
        assert_eq!(
            tx.import_session(
                &owner,
                ADOPT_REQ,
                &document,
                &WorkspaceVerdict::Valid,
                OTHER_TREE,
                OTHER_TREE,
                3,
            )?,
            SessionCreation::REFUSED
        );
        Ok(())
    });
}

#[test]
fn adopt_session_refuses_incompatible_target_settings_templates() {
    use super::super::line::{ExportReply, LineExport, LineHistory, seed_fixture};
    use super::super::tree::{ForkSource, TreeRequest};
    use crate::orchestration::tree::hosted::line_for_node;

    const ADOPT_REQ: &str = "00000000-0000-4000-8000-000000000051";
    const ADOPT_TREE: &str = "00000000-0000-4000-8000-000000000052";
    const ADOPT_SESSION: &str = "00000000-0000-4000-8000-000000000053";

    let mut source_settings = settings(&["alice"]);
    let base_template = source_settings.templates["coder"].clone();
    let card = |account: &str, model: &str| {
        let mut card = base_template.clone();
        card.account = account.into();
        card.model = model.into();
        card.description = "Card".into();
        card
    };
    source_settings
        .templates
        .insert("coder".into(), card("openai", "gpt-5.4"));
    source_settings
        .templates
        .insert("reviewer".into(), card("claude", "claude-sonnet-5"));
    source_settings.default_profile.working_set = vec!["reviewer".into()];

    let db_a = database();
    let home_a = Home::open(&db_a, "home-a", 0).unwrap();
    let browser_a = identity("alice");
    let owner = identity("owner");
    let line = line_for_node(TREE, TREE).unwrap();
    let (history, _, _) = seed_fixture().unwrap();
    let export = LineExport {
        line: line.clone(),
        head: "fixture-head".into(),
        history: LineHistory::from_portable(&history).unwrap(),
        history_digest: "cd".repeat(32),
    };
    let export_reply = serde_json::to_string(&ExportReply::Export(Box::new(export))).unwrap();
    let document = operation(&db_a, &home_a, |tx| {
        tx.put_settings(0, &source_settings)?;
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(pin()),
        )?;
        let created = NewSession {
            request_id: REQUEST.into(),
            runner: RunnerLabel {
                name: "remote".into(),
                runner_id: pin().machine,
            },
            workspace: "/work".into(),
            profile: None,
            template: None,
            model: None,
            accounts: Vec::new(),
            project: None,
        };
        tx.new_session(
            &browser_a,
            &created,
            &SessionPlace::folder(&created.workspace, WorkspaceVerdict::Unchecked, None),
            TREE,
            SESSION,
            0,
        )?;
        let frame = tx.protocol().pending(&format!("tree:{TREE}"), 1)?.remove(0);
        let TreeRequest::CreateTree(source_create) = serde_json::from_value(frame.body)? else {
            panic!("expected a create");
        };
        let source = ForkSource {
            source_line: line.clone(),
            source_head: "fixture-head".into(),
            settings_revision: 1,
            profile: source_create.profile,
            runner: source_create.runner,
            imported_rows: Vec::new(),
        };
        let text = SessionExport::assemble("home-a", SESSION, None, source, &export_reply)?
            .expect("export assembly");
        Ok(SessionExport::read(&text).unwrap())
    });

    let db_b = database();
    let home_b = Home::open(&db_b, "home-b", 0).unwrap();
    let target_pin = RunnerPin {
        machine: "machine-b".into(),
        runner_key: "runner-b-public".into(),
        host_key: "host-b-public".into(),
    };
    let refusal = |outcome: SessionCreation| match outcome {
        SessionCreation::Refused {
            code: None,
            message: Some(message),
        } => message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    operation(&db_b, &home_b, |tx| {
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(target_pin.clone()),
        )?;

        // 1. Target settings lacks root template `coder`.
        let mut missing_root = settings(&["bob"]);
        missing_root.templates.remove("coder");
        missing_root
            .templates
            .insert("other".into(), card("openai", "gpt-5.4"));
        missing_root.default_profile.root = Some("other".into());
        tx.put_settings(0, &missing_root)?;
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(
            err.contains("does not define root template `coder`"),
            "{err}"
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // 2. Target settings defines `coder` with a different model.
        let mut wrong_root_model = source_settings.clone();
        wrong_root_model.principals = vec!["bob".into()];
        wrong_root_model
            .templates
            .insert("coder".into(), card("openai", "gpt-5.3"));
        tx.put_settings(1, &wrong_root_model)?;
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            2,
        )?);
        assert!(
            err.contains("root template `coder`")
                && err.contains("`gpt-5.3`")
                && err.contains("`gpt-5.4`"),
            "{err}"
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // 3. Target settings defines `coder` with same model but wrong provider kind.
        let mut wrong_root_kind = source_settings.clone();
        wrong_root_kind.principals = vec!["bob".into()];
        wrong_root_kind
            .templates
            .insert("coder".into(), card("claude", "gpt-5.4"));
        tx.put_settings(2, &wrong_root_kind)?;
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            3,
        )?);
        assert!(
            err.contains("root template `coder`")
                && err.contains("`claude`")
                && err.contains("`openai`"),
            "{err}"
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // 4. Target settings matches `coder` but lacks frozen roster template `reviewer`.
        let mut missing_subagent = source_settings.clone();
        missing_subagent.principals = vec!["bob".into()];
        missing_subagent.default_profile.working_set.clear();
        missing_subagent.templates.remove("reviewer");
        tx.put_settings(3, &missing_subagent)?;
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            4,
        )?);
        assert!(err.contains("does not define template `reviewer`"), "{err}");
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // 5. Target settings defines `reviewer` with a different model.
        let mut wrong_subagent_model = source_settings.clone();
        wrong_subagent_model.principals = vec!["bob".into()];
        wrong_subagent_model
            .templates
            .insert("reviewer".into(), card("claude", "claude-sonnet-4"));
        tx.put_settings(4, &wrong_subagent_model)?;
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &document,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            5,
        )?);
        assert!(
            err.contains("template `reviewer`")
                && err.contains("`claude-sonnet-4`")
                && err.contains("`claude-sonnet-5`"),
            "{err}"
        );
        assert_eq!(tx.read_import_stage(&document.stage_key())?, None);

        // 6. Once target settings defines matching `coder` and `reviewer`, adopt succeeds.
        let mut matching = source_settings.clone();
        matching.principals = vec!["bob".into()];
        tx.put_settings(5, &matching)?;
        assert_eq!(
            tx.adopt_session(
                &owner,
                ADOPT_REQ,
                &document,
                Some("machine-b"),
                &WorkspaceVerdict::Valid,
                ADOPT_TREE,
                ADOPT_SESSION,
                6,
            )?,
            SessionCreation::Pending {
                tree_id: ADOPT_TREE.into()
            }
        );
        let frame = tx
            .protocol()
            .pending(&format!("tree:{ADOPT_TREE}"), 6)?
            .remove(0);
        let TreeRequest::CreateTree(create) = serde_json::from_value(frame.body)? else {
            panic!("expected CreateTree");
        };
        assert_eq!(create.settings_revision, 6);
        Ok(())
    });
}

#[test]
fn adopt_session_refuses_matching_unrecognized_account_identities() {
    use super::super::line::{ExportReply, LineExport, LineHistory, seed_fixture};
    use super::super::tree::{ForkSource, TreeRequest};
    use crate::orchestration::tree::hosted::line_for_node;

    const ADOPT_REQ: &str = "00000000-0000-4000-8000-000000000061";
    const ADOPT_TREE: &str = "00000000-0000-4000-8000-000000000062";
    const ADOPT_SESSION: &str = "00000000-0000-4000-8000-000000000063";

    let mut legacy_settings = settings(&["alice"]);
    legacy_settings.templates.get_mut("coder").unwrap().account = "openai-api".into();

    let db_a = database();
    let home_a = Home::open(&db_a, "home-a", 0).unwrap();
    let browser_a = identity("alice");
    let owner = identity("owner");
    let line = line_for_node(TREE, TREE).unwrap();
    let (history, _, _) = seed_fixture().unwrap();
    let export = LineExport {
        line: line.clone(),
        head: "fixture-head".into(),
        history: LineHistory::from_portable(&history).unwrap(),
        history_digest: "ef".repeat(32),
    };
    let export_reply = serde_json::to_string(&ExportReply::Export(Box::new(export))).unwrap();
    let export_doc = |doc_settings: &HostedSettings| {
        operation(&db_a, &home_a, |tx| {
            let current = tx.settings()?.revision;
            tx.put_settings(current, doc_settings)?;
            if tx.runner_pin("remote")?.is_none() {
                tx.apply_pairing_proof(
                    PairingChange::Pair("remote"),
                    None,
                    &PairingProof::Bound(pin()),
                )?;
            }
            let req_id = if current == 0 {
                REQUEST
            } else {
                "00000000-0000-4000-8000-000000000069"
            };
            let tree_id = if current == 0 { TREE } else { OTHER_TREE };
            let created = NewSession {
                request_id: req_id.into(),
                runner: RunnerLabel {
                    name: "remote".into(),
                    runner_id: pin().machine,
                },
                workspace: "/work".into(),
                profile: None,
                template: None,
                model: None,
                accounts: Vec::new(),
                project: None,
            };
            tx.new_session(
                &browser_a,
                &created,
                &SessionPlace::folder(&created.workspace, WorkspaceVerdict::Unchecked, None),
                tree_id,
                SESSION,
                0,
            )?;
            let frame = tx
                .protocol()
                .pending(&format!("tree:{tree_id}"), 1)?
                .remove(0);
            let TreeRequest::CreateTree(source_create) = serde_json::from_value(frame.body)? else {
                panic!("expected a create");
            };
            let source = ForkSource {
                source_line: line.clone(),
                source_head: "fixture-head".into(),
                settings_revision: current + 1,
                profile: source_create.profile,
                runner: source_create.runner,
                imported_rows: Vec::new(),
            };
            let text = SessionExport::assemble("home-a", SESSION, None, source, &export_reply)?
                .expect("export assembly");
            Ok(SessionExport::read(&text).unwrap())
        })
    };

    let unrecognized_doc = export_doc(&legacy_settings);
    let valid_doc = export_doc(&settings(&["alice"]));

    let db_b = database();
    let home_b = Home::open(&db_b, "home-b", 0).unwrap();
    let target_pin = RunnerPin {
        machine: "machine-b".into(),
        runner_key: "runner-b-public".into(),
        host_key: "host-b-public".into(),
    };
    let refusal = |outcome: SessionCreation| match outcome {
        SessionCreation::Refused {
            code: None,
            message: Some(message),
        } => message,
        other => panic!("expected a refusal, got {other:?}"),
    };

    operation(&db_b, &home_b, |tx| {
        tx.apply_pairing_proof(
            PairingChange::Pair("remote"),
            None,
            &PairingProof::Bound(target_pin),
        )?;
        // Target settings also carries the matching unrecognized account `openai-api`.
        let mut target_legacy = legacy_settings.clone();
        target_legacy.principals = vec!["bob".into()];
        tx.put_settings(0, &target_legacy)?;

        // Matching unrecognized account identities fail closed before staging.
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &unrecognized_doc,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            1,
        )?);
        assert!(err.contains("unrecognized account `openai-api`"), "{err}");
        assert_eq!(tx.read_import_stage(&unrecognized_doc.stage_key())?, None);

        // Valid source account against unrecognized target account also fails closed.
        let err = refusal(tx.adopt_session(
            &owner,
            ADOPT_REQ,
            &valid_doc,
            Some("machine-b"),
            &WorkspaceVerdict::Valid,
            ADOPT_TREE,
            ADOPT_SESSION,
            2,
        )?);
        assert!(
            err.contains("unrecognized account `openai-api`")
                && err.contains("push matching settings first"),
            "{err}"
        );
        assert_eq!(tx.read_import_stage(&valid_doc.stage_key())?, None);
        Ok(())
    });
}
