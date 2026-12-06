#![allow(clippy::unwrap_used, reason = "unit tests")]

use std::cell::RefCell;

use plakd_wire_types::HostedSettings;
use plakous_host_protocol::wire::RunnerLabel;
use rusqlite::Connection;
use serde_json::json;

use super::super::Receipt;
use super::super::sql::{Database, NativeDatabase, NativeTransaction};
use super::*;

const REQUEST: &str = "00000000-0000-4000-8000-000000000001";
const TREE: &str = "00000000-0000-4000-8000-000000000002";
const OTHER_TREE: &str = "00000000-0000-4000-8000-000000000003";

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
    let home = db.transaction(|tx| Home::admit(tx, "home-id", 0)).unwrap();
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
    let home = db.transaction(|tx| Home::admit(tx, "home-id", 0)).unwrap();
    let sockets = FakeSockets::default();
    assert_eq!(operation(&db, &home, |tx| tx.settings()).revision, 0);
    operation(&db, &home, |tx| {
        tx.put_settings(0, &settings(&["keep", "remove"]))
    })
    .revoke(&sockets);
    let stale = operation(&db, &home, |tx| tx.put_settings(0, &settings(&[])));
    assert!(matches!(stale, SettingsUpdate::Stale));
    stale.revoke(&sockets);
    assert!(sockets.0.borrow().is_empty());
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
    let home = db.transaction(|tx| Home::admit(tx, "home-id", 0)).unwrap();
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
    let first = db.transaction(|tx| Home::admit(tx, "first-id", 0)).unwrap();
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
            tx.new_session(&identity, &request, TREE, 0)?,
            SessionCreation::Pending {
                tree_id: TREE.into()
            }
        );
        Ok(tx.protocol().pending(&dst, 1)?.remove(0))
    });
    let second = db
        .transaction(|tx| Home::admit(tx, "discarded-id", 10))
        .unwrap();
    assert_eq!(second.id(), first.id());
    assert_eq!(second.generation(), first.generation() + 1);
    assert!(matches!(
        db.transaction(|tx| first.bind(tx).map(|_| ())),
        Err(Error::StaleGeneration)
    ));
    operation(&db, &second, |tx| {
        assert_eq!(
            tx.new_session(&identity, &request, OTHER_TREE, 10)?,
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
            settlement: super::super::Settlement::Applied(json!({"kind":"created"})),
        };
        tx.settle_creation(&receipt, 10)?;
        assert!(tx.protocol().pending(&dst, 1)?.is_empty());
        Ok(())
    });
    let third = db
        .transaction(|tx| Home::admit(tx, "still-discarded", 20))
        .unwrap();
    operation(&db, &third, |tx| {
        assert_eq!(
            tx.new_session(&identity, &request, OTHER_TREE, 20)?,
            SessionCreation::Created {
                tree_id: TREE.into(),
                session_id: REQUEST.into()
            }
        );
        request.workspace = "/different".into();
        assert_eq!(
            tx.new_session(&identity, &request, OTHER_TREE, 20)?,
            SessionCreation::Refused
        );
        assert!(tx.protocol().next_alarm()?.is_none());
        Ok(())
    });
}

#[test]
fn an_allowlisted_browser_is_not_the_admin_owner() {
    assert!(!identity("browser").is_owner("owner", 0));
    assert!(!identity("owner").is_owner("owner", 3_000));
    assert!(identity("owner").is_owner("owner", 2_999));
}
