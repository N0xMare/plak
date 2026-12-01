#![allow(clippy::unwrap_used, reason = "test assertions")]
use crate::hosted::runtime::test_kit::BlockOn as _;

use super::{
    AgentCommand, AgentCommandKind, TreeDriver, acknowledge, command_attempt, duplicate_consumed,
    persist_context,
};
use crate::hosted::agent::ledger::ChildLedger;
use crate::hosted::agent_tree::{MailDurableState, ProductAgentTree, TreeStore as _};
use crate::hosted::agent_tree_protocol::{SpawnAgentRequest, SubmitResultRequest, WriterMode};
use crate::hosted::driver::ledger::Settlement;
use crate::hosted::driver::ledger::{BatchRule, CommandIntent, CommandKind, CommandLedger};

#[test]
fn explicit_child_intents_match_pre_port_rows_and_prompts() {
    use super::ChildLedger;
    use crate::hosted::driver::ledger::{BatchRule, CommandIntent, CommandKind, CommandLedger};

    // These are the exact pre-port spellings and batch rules, including
    // follow-up and steer's shared stored kind. Each runs against a fresh
    // mailbox so selection order cannot hide a dropped primary envelope.
    for (id, kind, stored, all_mail, mail_start, delivered) in [
        (
            "plak:spawn-start:ledger-bytes:c1",
            CommandKind::Start,
            AgentCommandKind::Start,
            false,
            false,
            false,
        ),
        (
            "plak:park-wake:c1:1:attempt:2",
            CommandKind::Wake,
            AgentCommandKind::Wake,
            true,
            false,
            false,
        ),
        (
            "plak:resume-transient:c1:attempt:1",
            CommandKind::Resume,
            AgentCommandKind::Resume,
            true,
            false,
            false,
        ),
        (
            "plak:submit-harness:c1:1:attempt:2",
            CommandKind::Corrective,
            AgentCommandKind::Corrective,
            false,
            false,
            false,
        ),
        (
            "plak:mail:m1:start",
            CommandKind::MailStart,
            AgentCommandKind::MailStart,
            false,
            true,
            true,
        ),
        (
            "plak:mail:m1:follow-up",
            CommandKind::Followup,
            AgentCommandKind::Followup,
            false,
            false,
            true,
        ),
        (
            "plak:mail:m1:steer",
            CommandKind::Followup,
            AgentCommandKind::Followup,
            false,
            false,
            true,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, child) = root_with_child(dir.path(), "ledger-bytes");
        tree.send_agent_message("root", &parent_mail(&child, "standing instruction"), None)
            .unwrap();
        let attempt = if matches!(
            kind,
            CommandKind::Wake | CommandKind::Resume | CommandKind::Corrective
        ) {
            Some(
                crate::hosted::agent_tree_protocol::AttemptId::from_persisted("attempt".to_owned()),
            )
        } else {
            tree.attempt(&child)
                .map(|attempt| attempt.attempt_id.clone())
        };
        let driver = TreeDriver::new(
            std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
            std::sync::Arc::new(crate::hosted::agent_tree::MemoryTreeStore::new()),
            tree.vcs_port(),
            None,
        );
        let batch = if all_mail {
            BatchRule::WakeAll
        } else if mail_start {
            BatchRule::MailStart("m1")
        } else if delivered {
            BatchRule::Delivered("m1")
        } else {
            BatchRule::Results
        };
        let prepared = ChildLedger::new(&driver, &child)
            .prepare(CommandIntent {
                command_id: id,
                kind,
                base_text: "continue",
                batch,
            })
            .block()
            .unwrap();
        let expected_text = if all_mail {
            "continue\n\nMessage:\nstanding instruction"
        } else {
            "continue"
        };
        let ids = if all_mail || delivered {
            vec!["m1".to_owned()]
        } else {
            Vec::new()
        };
        assert_eq!(prepared.prompt.as_bytes(), expected_text.as_bytes());
        let expected = AgentCommand::intent(id, &child, attempt, stored, expected_text, ids);
        assert_eq!(
            driver
                .read(|tree| tree.command(id).unwrap().clone())
                .unwrap(),
            expected
        );
    }
}

#[test]
fn mail_start_batched_command_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        "mail-start-bytes",
        "root",
        "owner",
        dir.path().to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut snapshot = tree.current_epoch().clone();
    snapshot.max_depth = 2;
    snapshot.digest = snapshot.compute_digest();
    tree.install_snapshot(snapshot);
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_orchestrate(), None)
        .unwrap()
        .agent_id;
    tree.send_agent_message("root", &parent_mail(&child, "resume"), None)
        .unwrap();
    tree.send_agent_message("root", &parent_mail(&child, "standing instruction"), None)
        .unwrap();
    let grandchild = tree
        .spawn_agent(&child, &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.submit_result(
        &grandchild,
        &SubmitResultRequest {
            turn_token: 1,
            output_json: r#"{"ok":true}"#.into(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&grandchild).unwrap();
    tree.settle_for_test();
    let driver = TreeDriver::new(
        std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
        std::sync::Arc::new(crate::hosted::agent_tree::MemoryTreeStore::new()),
        tree.vcs_port(),
        None,
    );
    let id = "plak:mail:m1:start";
    let prepared = ChildLedger::new(&driver, &child)
        .prepare(CommandIntent {
            command_id: id,
            kind: CommandKind::MailStart,
            base_text: "assignment\n\nMessage:\nresume",
            batch: BatchRule::MailStart("m1"),
        })
        .block()
        .unwrap();
    let bytes = driver
        .read(|tree| {
            let row = tree.command(id).unwrap();
            serde_json::to_string(&serde_json::json!({
                "command_id": row.command_id, "recipient": row.recipient,
                "attempt_id": row.attempt_id, "kind": row.kind, "text": row.text,
                "message_ids": row.message_ids, "withdrawn": row.withdrawn,
                "fact": row.fact, "turn_id": row.turn_id, "accepted_seq": row.accepted_seq,
            }))
            .unwrap()
        })
        .unwrap();
    assert_eq!(
        bytes.as_bytes(),
        include_str!("fixtures/mail-start-batch.json")
            .trim_end()
            .as_bytes()
    );
    assert_eq!(prepared.message_ids, ["m1", "m2", "m3"]);
}

#[test]
fn child_ledger_prechange_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let (mut tree, child) = root_with_child(dir.path(), "ledger-bytes");
    tree.send_agent_message("root", &parent_mail(&child, "standing instruction"), None)
        .unwrap();
    let driver = TreeDriver::new(
        std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
        std::sync::Arc::new(crate::hosted::agent_tree::MemoryTreeStore::new()),
        tree.vcs_port(),
        None,
    );
    let id = format!(
        "{}{child}:1:attempt:2",
        crate::hosted::driver::wake::WakeIdentity::CHILD_PREFIX
    );
    let prepared = ChildLedger::new(&driver, &child)
        .prepare(CommandIntent {
            command_id: &id,
            kind: CommandKind::Wake,
            base_text: "continue",
            batch: BatchRule::WakeAll,
        })
        .block()
        .unwrap();
    let bytes = driver
        .read(|tree| {
            let row = tree.command(&id).unwrap();
            serde_json::to_string(&serde_json::json!({
                "command_id": row.command_id, "recipient": row.recipient,
                "attempt_id": row.attempt_id, "kind": row.kind, "text": row.text,
                "message_ids": row.message_ids, "withdrawn": row.withdrawn,
                "fact": row.fact, "turn_id": row.turn_id, "accepted_seq": row.accepted_seq,
            }))
            .unwrap()
        })
        .unwrap();
    assert_eq!(
        prepared.prompt,
        "continue\n\nMessage:\nstanding instruction"
    );
    assert_eq!(
        bytes,
        r#"{"accepted_seq":null,"attempt_id":"attempt","command_id":"plak:park-wake:c1:1:attempt:2","fact":null,"kind":"wake","message_ids":["m1"],"recipient":"c1","text":"continue\n\nMessage:\nstanding instruction","turn_id":null,"withdrawn":false}"#
    );
}

#[test]
fn child_integrity_refusals_preserve_the_intent() {
    use crate::hosted::driver::ledger::LedgerError;
    let dir = tempfile::tempdir().unwrap();
    let (tree, child) = root_with_child(dir.path(), "integrity");
    let driver = TreeDriver::new(
        std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
        std::sync::Arc::new(crate::hosted::agent_tree::MemoryTreeStore::new()),
        tree.vcs_port(),
        None,
    );
    ChildLedger::new(&driver, &child)
        .prepare(CommandIntent {
            command_id: "intent",
            kind: CommandKind::Start,
            base_text: "work",
            batch: BatchRule::Results,
        })
        .block()
        .unwrap();
    let before = driver
        .read(|tree| (tree.revision, tree.command("intent").cloned()))
        .unwrap();
    let conflict = ChildLedger::new(&driver, &child)
        .prepare(CommandIntent {
            command_id: "intent",
            kind: CommandKind::Start,
            base_text: "changed",
            batch: BatchRule::Results,
        })
        .block();
    assert!(matches!(conflict, Err(LedgerError::Integrity(_))));
    for settlement in [
        Settlement::Recorded,
        Settlement::Refused {
            pause: Some(
                crate::hosted::sessions::projector::HostPauseCause::UnrecordedRefusal {
                    reason: "refused".into(),
                },
            ),
        },
    ] {
        assert!(matches!(
            ChildLedger::settlement_only(&driver)
                .settle("intent", settlement)
                .block(),
            Err(LedgerError::Integrity(_))
        ));
    }
    assert_eq!(
        before,
        driver
            .read(|tree| (tree.revision, tree.command("intent").cloned()))
            .unwrap()
    );
}

#[test]
fn interrupted_tree_capacity_refusal_keeps_exact_child_intents_retryable() {
    use crate::hosted::driver::ledger::LedgerError;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (mut tree, child) = root_with_child(dir.path(), "ledger-capacity");
    tree.send_agent_message("root", &parent_mail(&child, "continue"), None)
        .unwrap();
    let store = std::sync::Arc::new(SecondSaveStore {
        inner: crate::hosted::agent_tree::MemoryTreeStore::new(),
        saves: AtomicUsize::new(0),
        stale: false,
        full: true,
    });
    let driver = TreeDriver::new(
        std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
        store.clone(),
        tree.vcs_port(),
        None,
    );
    // A host shutting down ends the capacity park at once.
    let host = crate::hosted::agent_tree_tools::HostShutdown::new();
    host.signal();
    driver.bind_host_shutdown(host);
    let command = format!(
        "{}{child}:1:c1-a1:1",
        crate::hosted::driver::wake::WakeIdentity::CHILD_PREFIX
    );
    let mut ledger = ChildLedger::new(&driver, &child);
    let prepare = |ledger: &mut ChildLedger<'_>| {
        ledger
            .prepare(CommandIntent {
                command_id: &command,
                kind: CommandKind::Wake,
                base_text: "wake",
                batch: BatchRule::WakeAll,
            })
            .block()
    };
    assert!(
        matches!(prepare(&mut ledger), Err(LedgerError::TreeStorageFull(error))
        if error.code == crate::hosted::agent_tree_protocol::TopologyErrorCode::RecoveryStorageUnavailable)
    );
    driver
        .read(|tree| {
            assert!(tree.command(&command).is_none());
            assert_eq!(tree.mail("m1").unwrap().durable, MailDurableState::Accepted);
        })
        .unwrap();
    let prepared = prepare(&mut ledger).unwrap();
    assert_eq!(prepared.message_ids, ["m1"]);
    let before = driver.read(|tree| tree.command(&command).cloned()).unwrap();
    store.saves.store(1, Ordering::SeqCst);
    let refused = ledger
        .settle(&command, Settlement::Refused { pause: None })
        .block();
    let Err(LedgerError::TreeStorageFull(error)) = refused else {
        panic!("tree capacity refusal must remain typed")
    };
    let product =
        crate::hosted::session_store::RecordStoreError::from(LedgerError::TreeStorageFull(error));
    assert_eq!(
        product.refusal(),
        Some(crate::hosted::error::StoreRefusal::StorageFull)
    );
    assert_eq!(
        before,
        driver.read(|tree| tree.command(&command).cloned()).unwrap()
    );
    ledger
        .settle(&command, Settlement::Refused { pause: None })
        .block()
        .unwrap();
    driver
        .read(|tree| {
            assert!(tree.command(&command).unwrap().withdrawn);
            assert_eq!(tree.mail("m1").unwrap().durable, MailDurableState::Accepted);
        })
        .unwrap();
}

struct SecondSaveStore {
    inner: crate::hosted::agent_tree::MemoryTreeStore,
    saves: std::sync::atomic::AtomicUsize,
    stale: bool,
    full: bool,
}

impl crate::hosted::agent_tree::TreeStore for SecondSaveStore {
    fn exists(&self, id: &str) -> Result<bool, crate::hosted::agent_tree::TreeStoreError> {
        self.inner.exists(id)
    }
    fn ids(&self) -> Result<Vec<String>, crate::hosted::agent_tree::TreeStoreError> {
        self.inner.ids()
    }
    fn load(
        &self,
        id: &str,
    ) -> Result<
        Option<crate::hosted::agent_tree::PersistedTree>,
        crate::hosted::agent_tree::TreeStoreError,
    > {
        self.inner.load(id)
    }
    fn save(
        &self,
        tree: &ProductAgentTree,
        claim: &crate::hosted::agent_tree::CustodyClaim,
    ) -> Result<crate::hosted::agent_tree::Revision, crate::hosted::agent_tree::TreeStoreError>
    {
        if self.saves.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
            return Err(if self.full {
                crate::hosted::agent_tree::TreeStoreError::storage_full()
            } else if self.stale {
                crate::hosted::agent_tree::TreeStoreError::stale(
                    tree.stored_revision + 1,
                    tree.revision,
                )
            } else {
                crate::hosted::agent_tree::TreeStoreError::unavailable("second save refused")
            });
        }
        self.inner.save(tree, claim)
    }

    fn custody_port(&self) -> &dyn crate::hosted::agent_tree::TreeCustody {
        self.inner.custody_port()
    }
}

#[test]
fn duplicate_projection_second_save_refusal_restores_command_and_cursor() {
    use plakous::sessions::feed::{FeedFact, FeedRecord};
    for stale in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, child) = root_with_child(dir.path(), "duplicate-second-save");
        tree.record_command(AgentCommand::intent(
            "duplicate",
            &child,
            tree.attempt(&child)
                .map(|attempt| attempt.attempt_id.clone()),
            AgentCommandKind::Start,
            "assignment".to_owned(),
            Vec::new(),
        ))
        .unwrap();
        let store = std::sync::Arc::new(SecondSaveStore {
            inner: crate::hosted::agent_tree::MemoryTreeStore::new(),
            saves: std::sync::atomic::AtomicUsize::new(0),
            stale,
            full: false,
        });
        let driver = TreeDriver::new(
            std::sync::Arc::new(std::sync::Mutex::new(tree.clone())),
            store,
            tree.vcs_port(),
            None,
        );
        let header = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-4000-8000-000000000001", "seq": 1,
            "branch_id": "00000000-0000-4000-8000-000000000002", "committed_at_ms": 1000,
            "change": {"created": {"genesis": "00000000-0000-4000-8000-000000000003", "revision": 1, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
        })).unwrap();
        let record = FeedRecord::from_store(
            header,
            vec![FeedFact::CommandAccepted {
                command_id: plakous::agent::CommandId::new("duplicate").unwrap(),
                kind: plakous::sessions::feed::FeedCommandKind::Root {
                    origin: plakous::model::TurnOrigin::UserPrompt,
                },
                turn_id: None,
                sequence: 1,
                operation_id: None,
            }],
        );
        // Intent publication is the first save; the duplicate's projection is the second.
        driver
            .save(&mut driver.tree_handle_for_test().lock().unwrap())
            .unwrap();
        let (projected, record) = (child.clone(), record.clone());
        let project = move |tree: &mut ProductAgentTree| {
            tree.project_feed(
                &projected,
                "00000000-0000-4000-8000-000000000001",
                std::slice::from_ref(&record),
                &crate::hosted::agent_tree::TreeFeedReads::default(),
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        };
        assert!(matches!(
            persist_context(&driver, project.clone()).block(),
            Err(crate::hosted::driver::ledger::LedgerError::Unavailable(_))
        ));
        driver
            .read(|restored| {
                assert_eq!(restored.command("duplicate"), tree.command("duplicate"));
                assert_eq!(restored.node(&child), tree.node(&child));
                assert_eq!(
                    restored.feed_cursor("00000000-0000-4000-8000-000000000001"),
                    0
                );
            })
            .unwrap();
        persist_context(&driver, project).block().unwrap();
        assert_eq!(
            driver
                .read(|tree| tree.command("duplicate").unwrap().fact)
                .unwrap(),
            Some(crate::hosted::agent_tree::CommandFact::Accepted)
        );
    }
}

fn project_acceptance(
    runtime: &crate::hosted::topology_runtime::ProductTopologyRuntime,
    recipient: &str,
    command: &str,
) {
    use plakous::sessions::feed::{FeedFact, FeedRecord};
    let header = serde_json::from_value(serde_json::json!({
        "session_id": "00000000-0000-4000-8000-000000000001", "seq": 1,
        "branch_id": "00000000-0000-4000-8000-000000000002", "committed_at_ms": 1000,
        "change": {"created": {"genesis": "00000000-0000-4000-8000-000000000003", "revision": 1, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
    }))
    .unwrap();
    let record = FeedRecord::from_store(
        header,
        vec![FeedFact::CommandAccepted {
            command_id: plakous::agent::CommandId::new(command).unwrap(),
            kind: plakous::sessions::feed::FeedCommandKind::Root {
                origin: plakous::model::TurnOrigin::UserPrompt,
            },
            turn_id: None,
            sequence: 1,
            operation_id: None,
        }],
    );
    let recipient = recipient.to_owned();
    runtime
        .mutate_then_emit(false, move |tree| {
            tree.project_feed(
                &recipient,
                "00000000-0000-4000-8000-000000000001",
                &[record],
                &crate::hosted::agent_tree::TreeFeedReads::default(),
            )
            .map(|_| ())
            .map_err(|error| error.to_string())
        })
        .block()
        .unwrap();
}

#[test]
fn duplicate_child_commands_settle_from_views_without_ack_feed_sequences() {
    use crate::hosted::agent_tree::CommandFact;
    for retained_from in [0, 1, 100] {
        assert_eq!(
            duplicate_consumed(Some(CommandFact::Accepted), retained_from),
            Ok(false)
        );
        assert_eq!(
            duplicate_consumed(Some(CommandFact::Returned), retained_from),
            Ok(false)
        );
        assert!(duplicate_consumed(Some(CommandFact::Rejected), retained_from).is_err());
    }
    assert!(duplicate_consumed(None, 0).is_err());
    assert_eq!(duplicate_consumed(None, 1), Ok(true));
    assert_eq!(duplicate_consumed(None, 100), Ok(true));
}

fn complete(tree: &mut ProductAgentTree) {
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap();
    tree.submit_result(
        &child.agent_id,
        &SubmitResultRequest {
            turn_token: 1,
            output_json: r#"{"ok":true}"#.to_owned(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&child.agent_id).unwrap();
    tree.settle_for_test();
}

#[tokio::test]
async fn prepared_child_context_is_exact_with_new_mail_and_requires_ack_before_new_command() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        &id,
        "root",
        "owner",
        dir.path().to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    complete(&mut tree);
    let store = std::sync::Arc::new(crate::hosted::agent_tree::MemoryTreeStore::new());
    let runtime =
        crate::hosted::topology_runtime::insert_root_with(id.clone(), tree, store.clone(), None)
            .await
            .unwrap();
    let prepared = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-one",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    runtime
        .mutate_then_emit(false, |tree| {
            complete(tree);
            Ok(())
        })
        .await
        .unwrap();
    crate::hosted::topology_runtime::force_release(&id).await;
    let persisted = store.load(&id).unwrap().unwrap();
    let runtime = crate::hosted::topology_runtime::insert_root_with(
        id.clone(),
        ProductAgentTree::reopen(persisted),
        store,
        None,
    )
    .await
    .unwrap();
    let replay = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-one",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    assert_eq!(prepared.prompt, replay.prompt);
    assert_eq!(replay.message_ids.len(), 1);
    assert!(
        ChildLedger::new(runtime.driver(), "root")
            .prepare(CommandIntent {
                command_id: "command-one",
                kind: CommandKind::Followup,
                base_text: "changed",
                batch: BatchRule::Results
            })
            .await
            .is_err()
    );
    assert!(
        ChildLedger::new(runtime.driver(), "root")
            .prepare(CommandIntent {
                command_id: "command-two",
                kind: CommandKind::Followup,
                base_text: "continue",
                batch: BatchRule::Results
            })
            .await
            .is_err()
    );
    project_acceptance(&runtime, "root", "command-one");
    acknowledge(runtime.driver(), "command-one", Settlement::Recorded)
        .await
        .unwrap();
    acknowledge(runtime.driver(), "command-one", Settlement::Recorded)
        .await
        .unwrap();
    let second = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-two",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    assert_eq!(second.message_ids.len(), 1);
    assert_ne!(second.message_ids, prepared.message_ids);
    acknowledge(
        runtime.driver(),
        "command-two",
        Settlement::Refused { pause: None },
    )
    .await
    .unwrap();
    let third = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-three",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    assert_eq!(
        third.message_ids, second.message_ids,
        "definitively rejected commands do not consume results"
    );
    assert!(
        acknowledge(runtime.driver(), "command-two", Settlement::Recorded)
            .await
            .is_err(),
        "a terminal rejected context cannot change outcome"
    );
    crate::hosted::topology_runtime::force_release(&id).await;
}

fn parent_mail(
    agent_id: &str,
    message: &str,
) -> crate::hosted::agent_tree_protocol::SendAgentMessageRequest {
    crate::hosted::agent_tree_protocol::SendAgentMessageRequest {
        acknowledge_recovery: None,
        refresh: None,
        agent_id: agent_id.to_owned(),
        message: message.to_owned(),
        purpose: None,
        priority: None,
        in_reply_to: None,
        output_schema_json: None,
    }
}

fn root_with_child(dir: &std::path::Path, id: &str) -> (ProductAgentTree, String) {
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        id,
        "root",
        "owner",
        dir.to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    (tree, child)
}

/// A mail Start also carries the other mail still unread for the child
/// (an interrupted child's mail has no wake to carry it), and its
/// accepted settlement acknowledges all of it.
#[tokio::test]
async fn a_mail_start_carries_other_unread_mail_and_acknowledges_it() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let (mut tree, child) = root_with_child(dir.path(), &id);
    let earlier = tree
        .send_agent_message("root", &parent_mail(&child, "use the v2 schema"), None)
        .unwrap();
    let started = tree
        .send_agent_message("root", &parent_mail(&child, "resume"), None)
        .unwrap();
    let runtime = crate::hosted::topology_runtime::insert_root(id.clone(), tree, None)
        .await
        .unwrap();
    let command = format!("plak:mail:{}:start", started.message_id);
    let prepared = ChildLedger::new(runtime.driver(), &child)
        .prepare(CommandIntent {
            command_id: &command,
            kind: CommandKind::MailStart,
            base_text: "assignment\n\nMessage:\nresume",
            batch: BatchRule::MailStart(&started.message_id),
        })
        .await
        .unwrap();
    assert_eq!(
        prepared.prompt,
        "assignment\n\nMessage:\nresume\n\nMessage:\nuse the v2 schema"
    );
    assert_eq!(
        prepared.message_ids,
        [started.message_id.clone(), earlier.message_id.clone()]
    );
    project_acceptance(&runtime, &child, &command);
    acknowledge(runtime.driver(), &command, Settlement::Recorded)
        .await
        .unwrap();
    assert!(
        runtime
            .read(|tree| tree.wake_mail(&child).is_empty())
            .unwrap()
    );
    crate::hosted::topology_runtime::force_release(&id).await;
}

#[tokio::test]
async fn followup_and_steer_primary_mail_acknowledgement_requires_a_feed_fact() {
    for kind in ["follow-up", "steer"] {
        let dir = tempfile::tempdir().unwrap();
        let id = uuid::Uuid::new_v4().to_string();
        let (mut tree, child) = root_with_child(dir.path(), &id);
        let sent = tree
            .send_agent_message("root", &parent_mail(&child, "status?"), None)
            .unwrap();
        let runtime = crate::hosted::topology_runtime::insert_root(id.clone(), tree, None)
            .await
            .unwrap();
        let command = format!("plak:mail:{}:{kind}", sent.message_id);
        let prepared = ChildLedger::new(runtime.driver(), &child)
            .prepare(CommandIntent {
                command_id: &command,
                kind: CommandKind::Followup,
                base_text: "status?",
                batch: BatchRule::Delivered(&sent.message_id),
            })
            .await
            .unwrap();
        assert_eq!(prepared.message_ids, std::slice::from_ref(&sent.message_id));
        assert!(
            acknowledge(runtime.driver(), &command, Settlement::Recorded)
                .await
                .is_err()
        );
        assert_eq!(
            runtime
                .read(|tree| tree.mail(&sent.message_id).unwrap().durable)
                .unwrap(),
            MailDurableState::Accepted
        );
        project_acceptance(&runtime, &child, &command);
        acknowledge(runtime.driver(), &command, Settlement::Recorded)
            .await
            .unwrap();
        assert_eq!(
            runtime
                .read(|tree| tree.mail(&sent.message_id).unwrap().durable)
                .unwrap(),
            MailDurableState::Acknowledged
        );
        crate::hosted::topology_runtime::force_release(&id).await;
    }
}

/// A batch left prepared by an earlier attempt's wake never blocks the
/// current attempt's commands; one of the current attempt still does.
#[tokio::test]
async fn another_attempts_prepared_wake_does_not_block_a_new_command() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let (mut tree, child) = root_with_child(dir.path(), &id);
    tree.send_agent_message("root", &parent_mail(&child, "status?"), None)
        .unwrap();
    let attempt = tree.attempt(&child).unwrap().attempt_id.as_str().to_owned();
    let runtime = crate::hosted::topology_runtime::insert_root(id.clone(), tree, None)
        .await
        .unwrap();
    let stale = format!(
        "{}{child}:1:{child}-a9:3",
        crate::hosted::driver::wake::WakeIdentity::CHILD_PREFIX
    );
    assert_eq!(
        command_attempt(&stale),
        Some(format!("{child}-a9").as_str())
    );
    let held = ChildLedger::new(runtime.driver(), &child)
        .prepare(CommandIntent {
            command_id: &stale,
            kind: CommandKind::Wake,
            base_text: "wake",
            batch: BatchRule::WakeAll,
        })
        .await
        .unwrap();
    // The attempt that journaled it ended; the current one carries on.
    assert_eq!(held.message_ids.len(), 1, "the stale wake holds the mail");
    ChildLedger::new(runtime.driver(), &child)
        .prepare(CommandIntent {
            command_id: "plak:spawn-start:t:c",
            kind: CommandKind::Start,
            base_text: "assignment",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    let current = format!(
        "{}{child}:1:{attempt}:3",
        crate::hosted::driver::wake::WakeIdentity::CHILD_PREFIX
    );
    assert_eq!(command_attempt(&current), Some(attempt.as_str()));
    let blocking = ChildLedger::new(runtime.driver(), &child)
        .prepare(CommandIntent {
            command_id: &current,
            kind: CommandKind::Wake,
            base_text: "wake",
            batch: BatchRule::WakeAll,
        })
        .await
        .unwrap();
    assert_eq!(blocking.message_ids.len(), 1);
    assert!(
        ChildLedger::new(runtime.driver(), &child)
            .prepare(CommandIntent {
                command_id: "plak:other:command",
                kind: CommandKind::Followup,
                base_text: "assignment",
                batch: BatchRule::Results
            })
            .await
            .is_err(),
        "a prepared batch of the current attempt still blocks"
    );
    crate::hosted::topology_runtime::force_release(&id).await;
}

#[tokio::test]
async fn command_prepared_without_results_does_not_gain_new_results_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let tree = ProductAgentTree::bootstrap_root_for_test(
        &id,
        "root",
        "owner",
        dir.path().to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    let runtime = crate::hosted::topology_runtime::insert_root(id.clone(), tree, None)
        .await
        .unwrap();
    let prepared = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-one",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    runtime
        .mutate_then_emit(false, |tree| {
            complete(tree);
            Ok(())
        })
        .await
        .unwrap();
    let replay = ChildLedger::new(runtime.driver(), "root")
        .prepare(CommandIntent {
            command_id: "command-one",
            kind: CommandKind::Followup,
            base_text: "continue",
            batch: BatchRule::Results,
        })
        .await
        .unwrap();
    assert_eq!(prepared.prompt, replay.prompt);
    assert_eq!(replay.message_ids, [] as [String; 0]);
    assert_eq!(
        runtime
            .read(|tree| tree.pending_result_mail("root").len())
            .unwrap(),
        1
    );
    crate::hosted::topology_runtime::force_release(&id).await;
}

/// A child that is itself a parent: its next command names the grandchild
/// a lost host interrupted, a re-prepare under the same id returns the
/// identical text, and the command after it does not name it again.
#[tokio::test]
async fn a_child_parents_next_command_names_its_held_grandchild_once() {
    let dir = tempfile::tempdir().unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        &id,
        "root",
        "owner",
        dir.path().to_owned(),
        "selected",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut snapshot = tree.current_epoch().clone();
    snapshot.max_depth = 2;
    snapshot.digest = snapshot.compute_digest();
    tree.install_snapshot(snapshot);
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_orchestrate(), None)
        .unwrap()
        .agent_id;
    let grandchild = tree
        .spawn_agent(&child, &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.bind_session_locator(&grandchild, "locator".to_owned())
        .unwrap();
    tree.set_active_turn(&grandchild, true).unwrap();
    tree.bind_attempt_turn(&grandchild, "00000000-0000-0000-0000-000000000001")
        .unwrap();
    tree.release_attempt_turn(&grandchild).unwrap();
    tree.park_child(&grandchild, Vec::new()).unwrap();
    tree.mark_owner_lost(&grandchild);
    let runtime = crate::hosted::topology_runtime::insert_root(id.clone(), tree, None)
        .await
        .unwrap();
    let prepare = |command_id: &'static str| {
        let driver = runtime.driver().clone();
        let child = child.clone();
        async move {
            ChildLedger::new(&driver, &child)
                .prepare(CommandIntent {
                    command_id,
                    kind: CommandKind::Followup,
                    base_text: "continue",
                    batch: BatchRule::Results,
                })
                .await
                .unwrap()
        }
    };
    let first = prepare("command-one").await;
    assert!(
        first.prompt.starts_with(&format!(
            "continue\n\n[harness]\n<agent_notice agent_id=\"{grandchild}\" cause=\"owner_lost\" \
             continuation=\"held\">"
        )),
        "{}",
        first.prompt
    );
    assert_eq!(
        runtime
            .read(|tree| tree.command("command-one").unwrap().text.clone())
            .unwrap(),
        first.prompt,
        "the recorded text carries the notice"
    );
    let again = prepare("command-one").await;
    assert_eq!(
        again.prompt, first.prompt,
        "an exact re-prepare is identical"
    );
    let next = prepare("command-two").await;
    assert_eq!(next.prompt, "continue", "named once per host generation");
    crate::hosted::topology_runtime::force_release(&id).await;
}

/// A child turn's start folds its feed through the record that accepted its
/// command and leaves what the running turn committed after it: how far the
/// fold reaches never depends on how far the turn got. With no such
/// acceptance in the feed the whole feed is folded.
#[test]
fn a_start_fold_stops_at_its_turns_acceptance() {
    use plakous::sessions::feed::{FeedCommandKind, FeedFact, FeedRecord};
    let turn = |n| plakous::model::TurnId::try_from(uuid::Uuid::from_u128(n)).unwrap();
    let record = |seq: u64, accepted: Option<plakous::model::TurnId>| {
        let header = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-4000-8000-000000000001", "seq": seq,
            "branch_id": "00000000-0000-4000-8000-000000000002", "committed_at_ms": 1000,
            "change": {"created": {"genesis": "00000000-0000-4000-8000-000000000003", "revision": 1, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
        }))
        .unwrap();
        let facts = accepted
            .map(|turn_id| FeedFact::CommandAccepted {
                command_id: plakous::agent::CommandId::new(format!("command-{seq}")).unwrap(),
                kind: FeedCommandKind::Root {
                    origin: plakous::model::TurnOrigin::UserPrompt,
                },
                turn_id: Some(turn_id),
                sequence: seq,
                operation_id: None,
            })
            .into_iter()
            .collect();
        FeedRecord::from_store(header, facts)
    };
    let feed = |records| {
        std::sync::Arc::new(crate::hosted::agent_tree::TreeFeed {
            session_id: "00000000-0000-4000-8000-000000000001".into(),
            retained_from: 1,
            below_retained: None,
            heads: Vec::new(),
            head_turns: std::collections::BTreeMap::new(),
            records,
            reads: crate::hosted::agent_tree::TreeFeedReads::default(),
        })
    };
    let running = feed(vec![
        record(1, None),
        record(2, Some(turn(7))),
        record(3, None),
        record(4, None),
    ]);
    let bounded = crate::hosted::agent::feed_projection::through_acceptance(
        std::sync::Arc::clone(&running),
        turn(7),
    );
    assert_eq!(
        bounded
            .records
            .iter()
            .map(|record| record.header().seq.get())
            .collect::<Vec<_>>(),
        [1, 2],
        "the fold went past the turn's acceptance"
    );
    assert_eq!(
        crate::hosted::agent::feed_projection::through_acceptance(
            std::sync::Arc::clone(&running),
            turn(8)
        )
        .records,
        running.records,
        "a feed without the acceptance is folded whole"
    );
    let accepted_last = feed(vec![record(1, None), record(2, Some(turn(7)))]);
    assert_eq!(
        crate::hosted::agent::feed_projection::through_acceptance(
            std::sync::Arc::clone(&accepted_last),
            turn(7)
        )
        .records,
        accepted_last.records
    );
}

/// A child turn's end folds its feed through the record that ended the
/// turn and leaves what the child committed after it (a parked job's
/// records, a next turn): how far the fold reaches never depends on how far
/// the child got. With no such terminal in the feed the whole feed is
/// folded.
#[test]
fn a_turn_end_fold_stops_at_its_terminal() {
    use plakous::sessions::feed::{FeedFact, FeedRecord, FeedTurnOutcome};
    let turn = |n| plakous::model::TurnId::try_from(uuid::Uuid::from_u128(n)).unwrap();
    let record = |seq: u64, ended: Option<plakous::model::TurnId>| {
        let header = serde_json::from_value(serde_json::json!({
            "session_id": "00000000-0000-4000-8000-000000000001", "seq": seq,
            "branch_id": "00000000-0000-4000-8000-000000000002", "committed_at_ms": 1000,
            "change": {"created": {"genesis": "00000000-0000-4000-8000-000000000003", "revision": 1, "line": "00000000-0000-4000-8000-00000000c0de", "generation": 1}}
        }))
        .unwrap();
        let facts = ended
            .map(|turn_id| FeedFact::TurnTerminal {
                turn_id,
                command_id: plakous::agent::CommandId::new(format!("command-{seq}")).unwrap(),
                outcome: FeedTurnOutcome::Refused,
                closed_exchange: false,
                steering_settled_unapplied: false,
                usage: plakous::agent::TurnUsage::default(),
            })
            .into_iter()
            .collect();
        FeedRecord::from_store(header, facts)
    };
    let feed = |records| {
        std::sync::Arc::new(crate::hosted::agent_tree::TreeFeed {
            session_id: "00000000-0000-4000-8000-000000000001".into(),
            retained_from: 1,
            below_retained: None,
            heads: Vec::new(),
            head_turns: std::collections::BTreeMap::new(),
            records,
            reads: crate::hosted::agent_tree::TreeFeedReads::default(),
        })
    };
    let after = feed(vec![
        record(1, None),
        record(2, Some(turn(7))),
        record(3, None),
    ]);
    let bounded = crate::hosted::agent::feed_projection::through_terminal(
        std::sync::Arc::clone(&after),
        turn(7),
    );
    assert_eq!(
        bounded
            .records
            .iter()
            .map(|record| record.header().seq.get())
            .collect::<Vec<_>>(),
        [1, 2],
        "the fold went past the turn's terminal"
    );
    assert_eq!(
        crate::hosted::agent::feed_projection::through_terminal(
            std::sync::Arc::clone(&after),
            turn(8)
        )
        .records,
        after.records,
        "a feed without the terminal is folded whole"
    );
}
