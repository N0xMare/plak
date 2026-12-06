#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::cell::RefCell;

use plakd_wire_types::HostedSettings;
use plakous_host_protocol::wire::RunnerLabel;
use rusqlite::Connection;
use serde_json::json;

use super::super::sql::{Database, NativeDatabase, NativeTransaction};
use super::super::{Acknowledgement, Envelope, Receipt, Settlement};
use super::*;

const REQUEST: &str = "00000000-0000-4000-8000-000000000001";
const TREE: &str = "00000000-0000-4000-8000-000000000002";
const OTHER_TREE: &str = "00000000-0000-4000-8000-000000000003";
const STOP: &str = "00000000-0000-4000-8000-000000000004";
const SESSION: &str = "00000000-0000-4000-8000-000000000005";

fn database() -> NativeDatabase {
    NativeDatabase::new(Connection::open_in_memory().unwrap())
}

fn operation<T>(
    db: &NativeDatabase,
    home: &Home,
    run: impl FnOnce(HomeTransaction<'_, NativeTransaction<'_>>) -> Result<T>,
) -> T {
    db.transaction(|tx| run(home.bind(tx)?)).unwrap()
}

fn settings(principals: &[&str]) -> HostedSettings {
    serde_json::from_value(json!({
        "revision": 1, "default_profile": { "root": "coder", "working_set": [] },
        "profiles": {}, "templates": { "coder": {
            "account": "openai-api", "model": "example-model",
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

fn pin() -> RunnerPin {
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
            tx.new_session(&identity, &request, TREE, SESSION, 0)?,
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
            tx.new_session(&identity, &request, OTHER_TREE, OTHER_TREE, 10)?,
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
            tx.new_session(&identity, &request, OTHER_TREE, OTHER_TREE, 20)?,
            SessionCreation::Created {
                tree_id: TREE.into(),
                session_id: SESSION.into()
            }
        );
        request.workspace = "/different".into();
        assert_eq!(
            tx.new_session(&identity, &request, OTHER_TREE, OTHER_TREE, 20)?,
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
                tx.new_session(&browser, &request, TREE, SESSION, 0)?,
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
                tx.new_session(&browser, &request, OTHER_TREE, OTHER_TREE, 2)?,
                expected
            );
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
