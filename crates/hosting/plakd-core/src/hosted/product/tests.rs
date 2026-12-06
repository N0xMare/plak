use std::collections::BTreeMap;
use std::path::Path;

use plakous::sessions::{AgentSessions, SessionLocator, SessionOperationId, feed::FeedSeq};
use plakous_host_protocol::topology::WriterMode;

use crate::hosted::binding::{CompositionSelection, TargetSelection};
use crate::hosted::cloud::sql::{self, Bind, NativeDatabase, Sql};
use crate::hosted::sessions::SessionNode;
use crate::hosted::sessions::projector::{Lane, RowKey, SubmissionKind};
use crate::orchestration::epoch::OrchestrationSnapshot;
use crate::orchestration::tree::{AgentCommand, NodeLineId, PersistedTree, TreeStore};

use super::*;

const ROOT: &str = "00000000-0000-4000-8000-000000000001";
const ROOT_LINE: &str = "00000000-0000-4000-8000-000000000002";
const CHILD_LINE: &str = "00000000-0000-4000-8000-000000000003";
const CHILD: &str = "child";

fn locator(operation: &str) -> SessionLocator {
    AgentSessions::genesis_locator_for(&SessionOperationId::new(operation).unwrap()).unwrap()
}

fn open(path: &Path) -> DoTreeStore<NativeDatabase> {
    let connection = rusqlite::Connection::open(path).unwrap();
    connection
        .pragma_update(None, "foreign_keys", true)
        .unwrap();
    let (store, ()) = DoTreeStore::open_with(
        ROOT.to_owned(), NativeDatabase::new(connection), 10, &["test_outbox"],
        |tx| {
            tx.run("CREATE TABLE IF NOT EXISTS test_outbox(seq INTEGER PRIMARY KEY,command_id TEXT UNIQUE NOT NULL,body TEXT NOT NULL)", &[])?;
            Ok(())
        },
    ).unwrap();
    store
}

async fn fixture(path: &Path) -> (ProductAgentTree, SessionRow, Submission, String) {
    let root = ProductAgentTree::bootstrap_root(
        ROOT,
        ROOT,
        "fixture",
        path.to_path_buf(),
        "initial",
        WriterMode::SingleLease,
    )
    .await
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
    let (tree, row, submission, _) = fixture(directory.path()).await;
    let store = open(&path);
    let (_, staged) = store
        .save_product_with(&tree, store.claim(), |product| {
            assert_eq!(product.save_session(&row)?, 1);
            product.submit(ROOT, &submission)?;
            let staged = [
                product.command_effect(&submission.command_id, Some(ROOT))?,
                product.command_effect("a-child", None)?,
            ];
            // Conformance sink for the transaction boundary; W3 owns the
            // transport outbox in production. Persist its encoded bodies here.
            for effect in &staged {
                let body = serde_json::to_string(effect).unwrap();
                product.transport_sql().run(
                    "INSERT INTO test_outbox(command_id,body) VALUES(?1,?2)",
                    &[Bind::Text(&effect.command.command_id), Bind::Text(&body)],
                )?;
            }
            Ok(staged)
        })
        .unwrap();
    let reopened = open(&path);
    assert!(store.product_session(ROOT).is_err());
    let replayed = reopened
        .read_with(|tx| {
            let mut effects = Vec::new();
            tx.visit("SELECT body FROM test_outbox ORDER BY seq", &[], |row| {
                effects.push(
                    serde_json::from_str::<CommandEffect>(row.text(0)?)
                        .map_err(|_| sql::Error::Shape)?,
                );
                Ok(())
            })?;
            Ok(effects)
        })
        .unwrap();
    assert_eq!(replayed, staged);
    assert_eq!(staged[0].line_id.as_str(), ROOT_LINE);
    assert_eq!(staged[1].line_id.as_str(), CHILD_LINE);
    assert_eq!(
        staged[0].expected_locator,
        row.locator.map(|locator| locator.to_string())
    );
    assert_ne!(staged[0].expected_locator, staged[1].expected_locator);
    assert_eq!(
        reopened.product_intents(ROOT).unwrap().submissions,
        [submission]
    );
}

#[tokio::test]
async fn coordinator_store_rolls_back_tree_and_product_on_cursor_or_receipt_conflicts() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("coordinator.sqlite3");
    let (mut tree, row, submission, child) = fixture(directory.path()).await;
    let store = open(&path);
    let mut view = SessionViews::empty();
    view.cursor = FeedSeq::new(9_007_199_254_740_993);
    // Over the DO cell limit, but within the product transcript row limit.
    view.rows.insert(
        RowKey::new(view.cursor.get(), Lane::Runtime, 0),
        plakous_host_protocol::views::transcript::TranscriptRow::assistant("é".repeat(1_100_000)),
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
    let store = open(&path);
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
