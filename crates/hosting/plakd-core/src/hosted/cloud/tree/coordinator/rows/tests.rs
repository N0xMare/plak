use std::collections::BTreeMap;
use std::path::Path;

use plakous::sessions::{AgentSessions, SessionLocator, SessionOperationId, feed::FeedSeq};

use crate::hosted::cloud::sql::{self, NativeDatabase, NativeTransaction};
use crate::hosted::cloud::{Acknowledgement, Delivery, Receipt, Settlement};
use crate::hosted::product::{CommandEffect, EffectOutcome, line_object};
use crate::hosted::sessions::SessionNode;
use crate::hosted::sessions::projector::{Lane, RowKey, Submission, SubmissionKind, ViewWrites};
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::protocol::{AttemptId, AttemptStatus};
use crate::orchestration::tree::{
    AgentCommand, AgentCommandKind, AttemptFailure, AttemptRecord, BlockedReason, NodeLineId,
    NodePlacement, PersistedTree, SubmitNudgeBudget, UsageRow,
};
use plakd_wire_types::CompositionSelection;

use super::*;

const ROOT: &str = "00000000-0000-4000-8000-000000000001";
const ROOT_LINE: &str = "00000000-0000-4000-8000-000000000002";
const CHILD_LINE: &str = "00000000-0000-4000-8000-000000000003";
const CHILD: &str = "child";

fn locator(operation: &str) -> SessionLocator {
    AgentSessions::genesis_locator_for(&SessionOperationId::new(operation).unwrap()).unwrap()
}

fn open(path: &Path) -> (DoTreeStore<NativeDatabase>, Object) {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    DoTreeStore::open_object(
        ROOT.to_owned(),
        NativeDatabase::new(connection),
        format!("tree:{ROOT}"),
        RevisionCodec::initial(1),
        10,
    )
    .unwrap()
}

/// A line object on its own database, recording applied effects in order.
struct Line {
    db: NativeDatabase,
    object: Object,
}

impl Line {
    fn open(line: &str) -> Self {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let object = db
            .transaction(|tx| {
                Object::admit(
                    tx,
                    format!("line:{line}"),
                    RevisionCodec::initial(1),
                    0,
                    |tx, step| {
                        if let sql::SchemaStep::Create(_) = step {
                            tx.run("CREATE TABLE applied(command_id TEXT NOT NULL)", &[])?;
                        }
                        Ok(())
                    },
                )
            })
            .unwrap();
        Self { db, object }
    }

    fn receive(&self, envelope: &Envelope) -> Delivery {
        self.db
            .transaction(|tx| {
                self.object.bind(tx)?.receive(
                    envelope,
                    0,
                    |_, expect| Ok(expect.line_head.is_some()),
                    |protocol, envelope, _| {
                        let effect: CommandEffect = serde_json::from_value(envelope.body.clone())?;
                        protocol.sql().run(
                            "INSERT INTO applied VALUES(?1)",
                            &[Text(&effect.command.command_id)],
                        )?;
                        Ok(serde_json::to_value(EffectOutcome::Accepted)?)
                    },
                )
            })
            .unwrap()
    }

    fn applied(&self) -> Vec<String> {
        self.db
            .transaction::<_, sql::Error>(|tx| {
                let mut applied = Vec::new();
                tx.visit(
                    "SELECT command_id FROM applied ORDER BY rowid",
                    &[],
                    |row| {
                        applied.push(row.text(0)?.to_owned());
                        Ok(())
                    },
                )?;
                Ok(applied)
            })
            .unwrap()
    }
}

fn receipt(delivery: Delivery) -> Receipt {
    match delivery {
        Delivery::Receipt(receipt) => receipt,
        other => panic!("expected a receipt, got {other:?}"),
    }
}

fn fixture(path: &Path) -> (ProductAgentTree, SessionRow, Submission, String) {
    let root = ProductAgentTree::bootstrap_root_at(
        ROOT.to_owned(),
        ROOT.to_owned(),
        "fixture".to_owned(),
        path.to_path_buf(),
        "initial".to_owned(),
        NodePlacement {
            runner_id: None,
            workspace: None,
        },
    )
    .unwrap();
    let mut nodes = root.nodes().clone();
    let root_node = nodes.get_mut(ROOT).unwrap();
    root_node.line_id = Some(NodeLineId::parse(ROOT_LINE).unwrap());
    let mut child = root_node.clone();
    child.agent_id = CHILD.to_owned();
    child.parent_agent_id = Some(ROOT.to_owned());
    child.depth = 1;
    child.line_id = Some(NodeLineId::parse(CHILD_LINE).unwrap());
    child.active_turn = true;
    let child_locator = locator("child-create");
    child.session_locator = Some(child_locator.to_string());
    nodes.insert(CHILD.to_owned(), child);
    let mut tree = PersistedTree::from_rows(
        root.tree_id.clone(),
        root.root_agent_id.clone(),
        root.revision,
        root.host_generation,
        root.state,
        root.selected_tuple.clone(),
        root.launch_checkout.clone(),
        root.header_snapshot().clone(),
        nodes,
        root.grants().clone(),
        BTreeMap::new(),
        BTreeMap::new(),
        root.workspaces().clone(),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .rows()
    .clone();
    tree.stored_revision = 0;
    let root_locator = locator("root-create");
    let row = SessionRow {
        id: ROOT.to_owned(),
        revision: 0,
        create_operation_id: "root-create".to_owned(),
        workspace_root: "/checkout".to_owned(),
        workspace_identity: "/checkout".to_owned(),
        created_at: 1,
        updated_at: 1,
        title: None,
        locator: Some(root_locator),
        composition: CompositionSelection::default(),
        node: SessionNode::genesis(ROOT),
        runner: None,
        archived: false,
    };
    let submission = Submission {
        command_id: "z-root".to_owned(),
        kind: SubmissionKind::RootStart,
        queue_item_id: "queue-item".to_owned(),
        queue_item_revision: 1,
        target_turn_id: None,
        canonical_command: "root prompt".to_owned(),
        submitted_at_ms: 1,
    };
    for command in [
        AgentCommand::intent(
            &submission.command_id,
            ROOT,
            None,
            AgentCommandKind::RootBatch,
            &submission.canonical_command,
            vec![],
        ),
        AgentCommand::intent(
            "a-child",
            CHILD,
            None,
            AgentCommandKind::Start,
            "child prompt",
            vec![],
        ),
        AgentCommand::intent(
            "b-child",
            CHILD,
            None,
            AgentCommandKind::MailStart,
            "child mail",
            vec![],
        ),
    ] {
        tree.record_command(command).unwrap();
    }
    let child = crate::orchestration::store::conversations::child_id(
        ROOT,
        CHILD,
        &child_locator.session_id().to_string(),
        &child_locator.branch_id().to_string(),
    );
    (tree, row, submission, child)
}

/// Publishes `tree` and runs `alongside` in one fenced coordinator
/// transaction; any refusal rolls both back.
fn save<T>(
    store: &DoTreeStore<NativeDatabase>,
    tree: &ProductAgentTree,
    alongside: impl FnOnce(&NativeTransaction<'_>) -> std::result::Result<T, TreeStoreError>,
) -> std::result::Result<T, TreeStoreError> {
    store.coordinate(|tx, current| {
        let result = alongside(tx)?;
        *current = Some(tree.clone());
        Ok(result)
    })
}

#[tokio::test]
async fn coordinator_store_replays_ordered_root_and_child_effects_after_reset() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (tree, row, submission, _) = fixture(directory.path());
    let (store, object) = open(&path);
    let staged = save(&store, &tree, |tx| {
        assert_eq!(save_session(tx, &tree, &row)?, 1);
        submit(tx, ROOT, &submission)?;
        let staged = [
            command_effect(tx, &tree, &submission.command_id)?,
            command_effect(tx, &tree, "a-child")?,
            command_effect(tx, &tree, "b-child")?,
        ];
        for effect in &staged {
            enqueue_effect(tx, &object, effect, 50)?;
        }
        Ok(staged)
    })
    .unwrap();
    let (reopened, object) = open(&path);
    assert!(store.product_session(ROOT).is_err());
    assert!(store.outbox_pending(&object, "x", 1).is_err());
    let root_line = line_object(&staged[0].line_id);
    let child_line = line_object(&staged[1].line_id);
    assert_eq!(root_line, format!("line:{ROOT_LINE}"));
    assert_eq!(child_line, format!("line:{CHILD_LINE}"));
    let pending = |dst: &str| reopened.outbox_pending(&object, dst, 10).unwrap().1;
    let decoded = |frames: &[Envelope]| {
        frames
            .iter()
            .map(|frame| serde_json::from_value::<CommandEffect>(frame.body.clone()).unwrap())
            .collect::<Vec<_>>()
    };
    let root_frames = pending(&root_line);
    let child_frames = pending(&child_line);
    assert_eq!(decoded(&root_frames), staged[..1]);
    assert_eq!(decoded(&child_frames), staged[1..]);
    assert_eq!(
        child_frames
            .iter()
            .map(|frame| (frame.seq, frame.msg_id.as_str()))
            .collect::<Vec<_>>(),
        [(1, "a-child"), (2, "b-child")]
    );
    assert_eq!(root_frames[0].expect.line_head, None);
    assert!(child_frames[0].expect.line_head.is_some());

    // Redelivery after the reset reaches a real line object out of order.
    let child = Line::open(CHILD_LINE);
    assert_eq!(
        child.receive(&child_frames[1]),
        Delivery::Gap { expected: 1 }
    );
    let first = receipt(child.receive(&child_frames[0]));
    let second = receipt(child.receive(&child_frames[1]));
    assert_eq!(receipt(child.receive(&child_frames[0])), first);
    assert_eq!(child.applied(), ["a-child", "b-child"]);
    let Settlement::Applied(body) = &first.settlement else {
        panic!("line did not apply the exact command");
    };
    let outcome = serde_json::from_value::<EffectOutcome>(body.clone()).unwrap();
    assert_eq!(outcome, EffectOutcome::Accepted);

    let tree = reopened.load(ROOT).unwrap().unwrap().into_rows();
    let duplicate = save(&reopened, &tree, |tx| {
        enqueue_effect(tx, &object, &staged[1], 50)
    });
    assert_eq!(
        duplicate.unwrap_err().kind,
        crate::orchestration::tree::TreeStoreErrorKind::MessageIdInUse
    );
    let aborted = save(&reopened, &tree, |tx| {
        let result = object
            .bind(tx)?
            .acknowledge(&first, 60, |_, frame, receipt| {
                assert_eq!(
                    settle_effect(tx, &tree, frame, receipt).unwrap(),
                    (staged[1].clone(), outcome)
                );
                Ok(())
            })?;
        assert_eq!(result, Acknowledgement::Settled);
        Err::<(), _>(TreeStoreError::unavailable(
            "publication aborted after receipt settlement",
        ))
    });
    assert!(aborted.is_err());
    let (reopened, object) = open(&path);
    let pending = |dst: &str| reopened.outbox_pending(&object, dst, 10).unwrap().1;
    let has_product_receipt = |id: &str| {
        reopened
            .read_with(|tx| {
                Ok(tx.optional(
                "SELECT identity FROM identity_bindings WHERE identity=?1 AND kind='delivery'",
                &[Text(&format!("plak:effect-receipt:{id}"))], |_| Ok(()),
            )?.is_some())
            })
            .unwrap()
    };
    assert_eq!(
        reopened.outbox_pending(&object, &child_line, 10).unwrap().0,
        0
    );
    assert_eq!(pending(&child_line), child_frames);
    assert!(!has_product_receipt("a-child"));
    let acknowledge = |receipt: &Receipt| {
        save(&reopened, &tree, |tx| {
            Ok(object
                .bind(tx)?
                .acknowledge(receipt, 60, |_, frame, receipt| {
                    settle_effect(tx, &tree, frame, receipt).unwrap();
                    Ok(())
                })?)
        })
        .unwrap()
    };
    assert_eq!(acknowledge(&second), Acknowledgement::Skipped);
    assert!(!has_product_receipt("b-child"));
    assert_eq!(acknowledge(&first), Acknowledgement::Settled);
    assert_eq!(decoded(&pending(&child_line)), staged[2..]);
    assert_eq!(
        reopened.outbox_pending(&object, &child_line, 10).unwrap().0,
        1
    );
    assert!(has_product_receipt("a-child"));
    assert_eq!(acknowledge(&first), Acknowledgement::Skipped);
    let applied_again = save(&reopened, &tree, |tx| {
        acknowledge_effect(tx, &tree, &staged[1], &first.msg_id, outcome)
    })
    .unwrap();
    assert!(!applied_again);
    assert_eq!(acknowledge(&second), Acknowledgement::Settled);
    assert_eq!(pending(&child_line), Vec::<Envelope>::new());
    assert!(has_product_receipt("b-child"));
    assert_eq!(decoded(&pending(&root_line)), staged[..1]);
    assert_eq!(
        reopened.product_intents(ROOT).unwrap().submissions,
        [submission]
    );
}

#[tokio::test]
async fn a_reopened_store_reads_each_attempt_column_into_its_own_field() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (tree, row, _, _) = fixture(directory.path());
    let attempt = AttemptRecord {
        output_schema_json: "{\"type\":\"object\"}".to_owned(),
        schema_digest: "schema-digest".to_owned(),
        attempt_id: AttemptId::new(CHILD, 2),
        agent_id: CHILD.to_owned(),
        retry_of: Some(AttemptId::new(CHILD, 1)),
        request_key: None,
        spawn_identity: None,
        started_at: 100,
        ended_at: Some(200),
        blocked: Some(BlockedReason {
            quota: "requests".to_owned(),
            account: "openai-api".to_owned(),
            resets_at: Some(300),
        }),
        failure: Some(AttemptFailure {
            kind: "line_refused".to_owned(),
            message: "the child's line refused the turn".to_owned(),
        }),
        usage: UsageRow {
            elapsed_ms: 11,
            turns: 12,
            tool_calls: 13,
            input_tokens: 14,
            output_tokens: 15,
        },
        status: AttemptStatus::Failed,
        turn_id: Some("turn-7".to_owned()),
        applied_terminal_read_seqs: [4, 9].into(),
        output_json: None,
        submit_harness_nudge: SubmitNudgeBudget::spent(1).unwrap(),
        candidate_id: None,
    };
    let mut tree = PersistedTree::from_rows(
        tree.tree_id.clone(),
        tree.root_agent_id.clone(),
        tree.revision,
        tree.host_generation,
        tree.state,
        tree.selected_tuple.clone(),
        tree.launch_checkout.clone(),
        tree.header_snapshot().clone(),
        tree.nodes().clone(),
        tree.grants().clone(),
        BTreeMap::from([(attempt.attempt_id.clone(), attempt.clone())]),
        BTreeMap::new(),
        tree.workspaces().clone(),
        BTreeMap::new(),
        BTreeMap::new(),
    )
    .rows()
    .clone();
    tree.stored_revision = 0;
    let (store, _) = open(&path);
    save(&store, &tree, |tx| save_session(tx, &tree, &row)).unwrap();
    drop(store);

    let (reopened, _) = open(&path);
    let loaded = reopened.load(ROOT).unwrap().unwrap().into_rows();
    let reloaded = &loaded.attempts()[&attempt.attempt_id];
    let failure = reloaded.failure.as_ref().unwrap();
    assert_eq!(failure.kind, "line_refused");
    assert_eq!(failure.message, "the child's line refused the turn");
    assert_eq!(reloaded, &attempt);
}

/// A store below the tree's format is refused before admission writes,
/// with both revisions named.
#[test]
fn an_older_tree_store_is_refused_unchanged() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    drop(open(&path));
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE cloud_admission SET schema_revision=?1",
            [2_u64.to_be_bytes().to_vec()],
        )
        .unwrap();
    let dump = |connection: &rusqlite::Connection| {
        let mut rows = Vec::new();
        let names: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for name in names {
            let mut statement = connection
                .prepare(&format!("SELECT * FROM \"{name}\" ORDER BY 1"))
                .unwrap();
            let width = statement.column_count();
            let table: Vec<Vec<rusqlite::types::Value>> = statement
                .query_map([], |row| (0..width).map(|index| row.get(index)).collect())
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            rows.push((name, table));
        }
        rows
    };
    let before = dump(&connection);

    let refused = crate::hosted::cloud::tree::TreeCoordinator::open(
        ROOT.to_owned(),
        NativeDatabase::new(rusqlite::Connection::open(&path).unwrap()),
        10,
    );
    let Err(error) = refused else {
        panic!("an older tree store was admitted");
    };
    assert_eq!(
        error.kind,
        crate::orchestration::tree::TreeStoreErrorKind::OlderRevision {
            stored: 2,
            supported: 3
        }
    );
    assert_eq!(
        error.detail,
        "this tree's storage is at revision 2, older than revision 3, the oldest this build \
         reads; the session must be deleted"
    );
    // Read-only probe for refused trees returns false without writing.
    assert!(
        !crate::hosted::cloud::tree::refused_forgetting(&NativeDatabase::new(
            rusqlite::Connection::open(&path).unwrap()
        ))
        .unwrap()
    );
    assert_eq!(dump(&connection), before);

    // A refused tree that had already been marked deleted reports forgetting without writing.
    connection
        .execute(
            "UPDATE coordinator_tree SET deleted='yes' WHERE singleton=1",
            [],
        )
        .unwrap();
    let before_deleted = dump(&connection);
    assert!(
        crate::hosted::cloud::tree::refused_forgetting(&NativeDatabase::new(
            rusqlite::Connection::open(&path).unwrap()
        ))
        .unwrap()
    );
    assert_eq!(dump(&connection), before_deleted);
}

#[tokio::test]
async fn an_unknown_effect_receipt_is_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (mut tree, row, submission, _) = fixture(directory.path());
    let (store, _) = open(&path);
    let effect = save(&store, &tree, |tx| {
        save_session(tx, &tree, &row)?;
        submit(tx, ROOT, &submission)?;
        let effect = command_effect(tx, &tree, "a-child")?;
        assert!(acknowledge_effect(
            tx,
            &tree,
            &effect,
            "receipt",
            EffectOutcome::OutcomeUnknown
        )?);
        Ok(effect)
    })
    .unwrap();
    tree.stored_revision = tree.revision;
    for outcome in [EffectOutcome::Accepted, EffectOutcome::Rejected] {
        assert!(
            save(&store, &tree, |tx| {
                acknowledge_effect(tx, &tree, &effect, "receipt", outcome)
            })
            .is_err()
        );
    }
    let repeated = save(&store, &tree, |tx| {
        acknowledge_effect(tx, &tree, &effect, "receipt", EffectOutcome::OutcomeUnknown)
    })
    .unwrap();
    assert!(!repeated);
}

#[tokio::test]
async fn coordinator_store_rolls_back_tree_and_product_on_cursor_or_receipt_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (mut tree, row, submission, child) = fixture(directory.path());
    let (store, _) = open(&path);
    let mut view = SessionViews::empty();
    view.cursor = FeedSeq::new(9_007_199_254_740_993);
    // Over the DO cell limit, but within the product transcript row limit.
    view.rows.insert(
        RowKey::new(view.cursor.get(), Lane::Runtime, 0),
        plakd_wire_types::views::transcript::TranscriptRow::assistant("é".repeat(1_100_000)),
    );
    let writes = ViewWrites::between(&SessionViews::empty(), &view);
    // The child's views need its published conversation rows.
    save(&store, &tree, |_| Ok(())).unwrap();
    tree.stored_revision = tree.revision;
    let effect = save(&store, &tree, |tx| {
        save_session(tx, &tree, &row)?;
        submit(tx, ROOT, &submission)?;
        save_views(tx, ROOT, tree.node(ROOT).unwrap(), &writes, &view, false)?;
        save_views(tx, &child, tree.node(CHILD).unwrap(), &writes, &view, false)?;
        let effect = command_effect(tx, &tree, &submission.command_id)?;
        assert!(acknowledge_effect(
            tx,
            &tree,
            &effect,
            "receipt",
            EffectOutcome::Accepted
        )?);
        Ok(effect)
    })
    .unwrap();
    tree.stored_revision = tree.revision;
    drop(store);
    let (store, _) = open(&path);
    assert_eq!(store.product_views(ROOT).unwrap().unwrap(), view);
    assert_eq!(store.product_views(&child).unwrap().unwrap(), view);
    let mut edited = store.product_session(ROOT).unwrap().unwrap();
    edited.title = Some("do not publish".to_owned());
    tree.append_epoch(OrchestrationSnapshot::unpinned("next"))
        .unwrap();
    let stale = save(&store, &tree, |tx| {
        save_session(tx, &tree, &edited)?;
        save_views(tx, ROOT, tree.node(ROOT).unwrap(), &writes, &view, false)
    });
    assert!(stale.is_err());
    let contradiction = save(&store, &tree, |tx| {
        save_session(tx, &tree, &edited)?;
        acknowledge_effect(tx, &tree, &effect, "receipt", EffectOutcome::Rejected)
    });
    assert!(contradiction.is_err());
    // A line projection writes rows only with an advancing cursor: a reader
    // that compares the cursor alone never misses a row change.
    let mut rewrite = ViewWrites::between(&view, &view);
    rewrite.touched.clone_from(&writes.touched);
    let unmoved = save(&store, &tree, |tx| {
        assert_eq!(
            view_state(tx, ROOT)?.map(|(seq, _)| seq.get()),
            Some(view.cursor.get())
        );
        assert_eq!(view_state(tx, "absent")?.map(|(seq, _)| seq.get()), None);
        save_views(tx, ROOT, tree.node(ROOT).unwrap(), &rewrite, &view, false)
    });
    assert!(
        unmoved
            .unwrap_err()
            .to_string()
            .contains("invalid line projection frontier")
    );
    assert_eq!(
        store.load(ROOT).unwrap().unwrap().rows().revision,
        tree.stored_revision
    );
    assert_eq!(store.product_session(ROOT).unwrap().unwrap().title, None);
    assert_eq!(store.product_views(ROOT).unwrap().unwrap(), view);
    let repeated = save(&store, &tree, |tx| {
        acknowledge_effect(tx, &tree, &effect, "receipt", EffectOutcome::Accepted)
    })
    .unwrap();
    assert!(!repeated);
}

#[tokio::test]
async fn settle_effect_unjams_stale_root_frame_after_legacy_synthetic_refusal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (mut tree, row, submission, _) = fixture(directory.path());
    let (store, object) = open(&path);
    let effect = save(&store, &tree, |tx| {
        save_session(tx, &tree, &row)?;
        submit(tx, ROOT, &submission)?;
        let effect = command_effect(tx, &tree, &submission.command_id)?;
        enqueue_effect(tx, &object, &effect, 50)?;
        // Simulate an older tree build (before the `outbox.is_pending` guard)
        // writing a synthetic `rejected` refusal on `LineRefused` while the
        // command's outbox frame remained pending.
        acknowledge_effect(
            tx,
            &tree,
            &effect,
            "line-refused:99",
            EffectOutcome::Rejected,
        )?;
        Ok(effect)
    })
    .unwrap();
    tree.stored_revision = tree.revision;
    let root_line = line_object(&effect.line_id);
    let frame = store
        .outbox_pending(&object, &root_line, 10)
        .unwrap()
        .1
        .into_iter()
        .next()
        .expect("pending root frame");
    let accepted = receipt(Line::open(ROOT_LINE).receive(&frame));

    // Before `withdraw_command`, a contradictory receipt is STILL refused.
    let unwithdrawn = save(&store, &tree, |tx| {
        object
            .bind(tx)?
            .acknowledge(&accepted, 60, |_, frame, receipt| {
                settle_effect(tx, &tree, frame, receipt)
                    .map_err(|e| crate::hosted::cloud::Error::Operation(e.to_string().into()))?;
                Ok(())
            })
            .map_err(TreeStoreError::from)
    });
    assert!(unwithdrawn.is_err());

    // Once the older tree also withdrew the root command, `settle_effect`
    // honors the synthetic refusal so the delayed authoritative receipt pops
    // the stale outbox head instead of wedging `tree -> line` forever.
    assert!(tree.withdraw_command(&submission.command_id));
    let mut settled_outcome = None;
    let ack = save(&store, &tree, |tx| {
        Ok(object
            .bind(tx)?
            .acknowledge(&accepted, 60, |_, frame, receipt| {
                let (_, outcome) = settle_effect(tx, &tree, frame, receipt)
                    .map_err(|e| crate::hosted::cloud::Error::Operation(e.to_string().into()))?;
                settled_outcome = Some(outcome);
                Ok(())
            })?)
    })
    .unwrap();
    assert_eq!(ack, Acknowledgement::Settled);
    assert_eq!(settled_outcome, Some(EffectOutcome::Rejected));
    assert_eq!(
        store.outbox_pending(&object, &root_line, 10).unwrap().1,
        Vec::<Envelope>::new()
    );

    // Even if `hosted_prune_commands` evicted the withdrawn root command above
    // 3,072 entries (`tree.command(id) == None`), the durable `rejected`
    // binding still unjams its stale outbox frame instead of wedging forever.
    let pruned_tree = ProductAgentTree::bootstrap_root_at(
        ROOT.to_owned(),
        ROOT.to_owned(),
        "fixture".to_owned(),
        directory.path().to_path_buf(),
        "initial".to_owned(),
        NodePlacement {
            runner_id: None,
            workspace: None,
        },
    )
    .unwrap();
    assert!(pruned_tree.command(&submission.command_id).is_none());
    let (_, pruned_outcome) = store
        .read_with(|tx| settle_effect(tx, &pruned_tree, &frame, &accepted))
        .unwrap();
    assert_eq!(pruned_outcome, EffectOutcome::Rejected);
}
