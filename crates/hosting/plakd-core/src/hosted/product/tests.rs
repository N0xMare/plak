use std::collections::BTreeMap;
use std::path::Path;

use plakd_wire_types::topology::WriterMode;
use plakous::sessions::{AgentSessions, SessionLocator, SessionOperationId, feed::FeedSeq};

use crate::hosted::binding::{CompositionSelection, TargetSelection};
use crate::hosted::cloud::Delivery;
use crate::hosted::cloud::sql::{self, Bind, Database as _, NativeDatabase, Sql};
use crate::hosted::sessions::SessionNode;
use crate::hosted::sessions::projector::{Lane, RowKey, SubmissionKind};
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::tree::{AgentCommand, NodeLineId, NodePlacement, PersistedTree};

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
                            &[Bind::Text(&effect.command.command_id)],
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
        WriterMode::SingleLease,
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
        root.writer_mode,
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
        account: None,
        model: None,
        effort: None,
        title: None,
        source_session_id: None,
        source_operation_id: None,
        locator: Some(root_locator),
        composition: CompositionSelection::default(),
        target: TargetSelection::default(),
        frozen_tools: None,
        carry_intent: None,
        node: SessionNode::genesis(ROOT),
        root_profile: None,
        runner: None,
        title_override: None,
        archived: false,
        account_choices: BTreeMap::new(),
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
            AgentCommandKind::Wake,
            "child wake",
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

#[tokio::test]
async fn coordinator_store_replays_ordered_root_and_child_effects_after_reset() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (tree, row, submission, _) = fixture(directory.path());
    let (store, object) = open(&path);
    let (_, staged) = store
        .save_product_with(&tree, store.claim(), |product| {
            assert_eq!(product.save_session(&row)?, 1);
            product.submit(ROOT, &submission)?;
            let staged = [
                product.command_effect(&submission.command_id, Some(ROOT))?,
                product.command_effect("a-child", None)?,
                product.command_effect("b-child", None)?,
            ];
            for effect in &staged {
                product.enqueue_effect(&object, effect, 50)?;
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
    assert_eq!(
        root_frames[0].expect.line_head,
        row.locator.map(|locator| locator.to_string())
    );
    assert_ne!(
        root_frames[0].expect.line_head,
        child_frames[0].expect.line_head
    );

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
    let duplicate = reopened.save_product_with(&tree, reopened.claim(), |product| {
        product.enqueue_effect(&object, &staged[1], 50)
    });
    assert_eq!(
        duplicate.unwrap_err().kind,
        crate::orchestration::tree::TreeStoreErrorKind::MessageIdInUse
    );
    let aborted = reopened.save_product_with(&tree, reopened.claim(), |product| {
        let (result, effect) = product.acknowledge_receipt(&object, &first, 60)?;
        assert_eq!(result, Acknowledgement::Settled);
        assert_eq!(effect, Some((staged[1].clone(), outcome)));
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
                &[Bind::Text(&format!("plak:effect-receipt:{id}"))], |_| Ok(()),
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
        reopened
            .save_product_with(&tree, reopened.claim(), |product| {
                product.acknowledge_receipt(&object, receipt, 60)
            })
            .unwrap()
            .1
            .0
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
    let (_, applied_again) = reopened
        .save_product_with(&tree, reopened.claim(), |product| {
            product.acknowledge_effect(&staged[1], &first.msg_id, outcome)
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
async fn an_unknown_effect_receipt_is_terminal() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (mut tree, row, submission, _) = fixture(directory.path());
    let (store, _) = open(&path);
    let (revision, effect) = store
        .save_product_with(&tree, store.claim(), |product| {
            product.save_session(&row)?;
            product.submit(ROOT, &submission)?;
            let effect = product.command_effect("a-child", None)?;
            assert!(product.acknowledge_effect(
                &effect,
                "receipt",
                EffectOutcome::OutcomeUnknown
            )?);
            Ok(effect)
        })
        .unwrap();
    tree.acknowledge_revision(revision);
    for outcome in [EffectOutcome::Accepted, EffectOutcome::Rejected] {
        assert!(
            store
                .save_product_with(&tree, store.claim(), |product| {
                    product.acknowledge_effect(&effect, "receipt", outcome)
                })
                .is_err()
        );
    }
    let (_, repeated) = store
        .save_product_with(&tree, store.claim(), |product| {
            product.acknowledge_effect(&effect, "receipt", EffectOutcome::OutcomeUnknown)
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
    let (revision, effect) = store
        .save_product_with(&tree, store.claim(), |product| {
            product.save_session(&row)?;
            product.submit(ROOT, &submission)?;
            product.save_views(ROOT, &writes, &view.state)?;
            product.save_views(&child, &writes, &view.state)?;
            let effect = product.command_effect(&submission.command_id, Some(ROOT))?;
            assert!(product.acknowledge_effect(&effect, "receipt", EffectOutcome::Accepted)?);
            Ok(effect)
        })
        .unwrap();
    tree.acknowledge_revision(revision);
    drop(store);
    let (store, _) = open(&path);
    assert_eq!(store.product_views(ROOT).unwrap().unwrap(), view);
    assert_eq!(store.product_views(&child).unwrap().unwrap(), view);
    let mut edited = store.product_session(ROOT).unwrap().unwrap();
    edited.title = Some("do not publish".to_owned());
    tree.append_epoch(OrchestrationSnapshot::unpinned("next"))
        .unwrap();
    let stale = store.save_product_with(&tree, store.claim(), |product| {
        product.save_session(&edited)?;
        product.save_views(ROOT, &writes, &view.state)
    });
    assert!(stale.is_err());
    let contradiction = store.save_product_with(&tree, store.claim(), |product| {
        product.save_session(&edited)?;
        product.acknowledge_effect(&effect, "receipt", EffectOutcome::Rejected)
    });
    assert!(contradiction.is_err());
    // A line projection writes rows only with an advancing cursor: a reader
    // that compares the cursor alone never misses a row change.
    let mut rewrite = ViewWrites::between(&view, &view);
    rewrite.upserts.clone_from(&writes.upserts);
    let unmoved = store.save_product_with(&tree, store.claim(), |product| {
        assert_eq!(product.view_cursor(ROOT)?, Some(view.cursor.get()));
        assert_eq!(product.view_cursor("absent")?, None);
        product.save_line_views(ROOT, ROOT, &rewrite, &view.state)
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
    let (_, repeated) = store
        .save_product_with(&tree, store.claim(), |product| {
            product.acknowledge_effect(&effect, "receipt", EffectOutcome::Accepted)
        })
        .unwrap();
    assert!(!repeated);
}
