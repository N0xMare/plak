//! A child's saved views are a reader-folded cache; an open turn left there
//! by a mid-turn read must not outlive the node's terminal.

use crate::home::paths::PlakPaths;
use crate::hosted::sessions::SessionRecord;
use crate::hosted::sessions::projector::{OpenTurn, SessionViews, ViewWrites};
use crate::orchestration::hub::test_support::bootstrap;
use crate::orchestration::tree::ProductAgentTree;
use crate::store::ProductStore;
use crate::store::tree::{open_tree_store, save_tree};
use plakous::sessions::SessionLocator;
use plakous::sessions::feed::FeedSeq;
use plakous_host_protocol::topology::{
    AttemptScopedRequest, MessagePurpose, SendAgentMessageRequest, SpawnAgentRequest,
};

const NONE: [&str; 0] = [];

fn child_locator(session: u8) -> SessionLocator {
    format!(
        "00000000-0000-0000-0000-0000000000{session:02}/00000000-0000-0000-0000-000000000002/00000000-0000-0000-0000-000000000003"
    )
    .parse()
    .unwrap()
}

struct Fixture {
    _root: tempfile::TempDir,
    paths: PlakPaths,
    store: ProductStore,
    tree: ProductAgentTree,
}

fn fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let paths = PlakPaths::explicit(root.path().join("home"));
    let mut store = ProductStore::open(&paths).unwrap();
    let mut record = SessionRecord::new(root.path().to_path_buf());
    store.commit(&mut record).unwrap();
    let mut tree = bootstrap(&record.id, root.path().to_path_buf());
    save_tree(&paths, &mut tree).unwrap();
    Fixture {
        _root: root,
        paths,
        store,
        tree,
    }
}

impl Fixture {
    fn spawn_active(&mut self, session: u8) -> String {
        let child = self
            .tree
            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
            .unwrap()
            .agent_id;
        self.tree
            .bind_session_locator(&child, child_locator(session).to_string())
            .unwrap();
        self.tree.set_active_turn(&child, true).unwrap();
        self.save();
        child
    }

    fn save(&mut self) {
        save_tree(&self.paths, &mut self.tree).unwrap();
    }

    /// What an attached reader commits when it folds the child's feed
    /// through a checkpoint inside a turn.
    fn read_mid_turn(&mut self, child: &str, session: u8, turn: &str) -> String {
        let locator = child_locator(session);
        let (id, before) = self
            .store
            .load_child_projection(&self.tree.tree_id, child, locator)
            .unwrap();
        let mut after = before.clone();
        after.cursor = FeedSeq::new(before.cursor.get() + 1);
        after.state.open_turns.insert(
            turn.to_owned(),
            OpenTurn {
                command_id: format!("plak:spawn-start:{}:{child}", self.tree.tree_id),
                host_wake: false,
                round_anchor: None,
                cancel_requested: false,
            },
        );
        let writes = ViewWrites::between(&before, &after);
        assert_eq!(
            self.store
                .commit_child_projection(&id, locator, &writes, &after.state)
                .unwrap(),
            crate::hosted::sessions::projector::ProjectionCommit::Applied
        );
        id
    }

    fn open_turns(&mut self, id: &str) -> Vec<String> {
        let connection = self.store.connection.lock().unwrap();
        let mut statement = connection
            .prepare("SELECT turn_id FROM session_open_turn_views WHERE session_id=?1")
            .unwrap();
        statement
            .query_map([id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn has_cursor(&mut self, id: &str) -> bool {
        self.store
            .connection
            .lock()
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM projector_cursors WHERE session_id=?1)",
                [id],
                |row| row.get(0),
            )
            .unwrap()
    }
}

#[test]
fn each_followup_terminal_and_close_clear_a_mid_turn_child_read() {
    let mut f = fixture();
    let child = f.spawn_active(1);
    let id = f.read_mid_turn(&child, 1, "turn-a1");
    // A save that keeps the turn active leaves the reader's view alone.
    f.tree
        .advance_session_locator(&child, child_locator(1).to_string())
        .unwrap();
    f.save();
    assert_eq!(f.open_turns(&id), ["turn-a1"]);

    f.tree.record_turn_completed(&child).unwrap();
    assert!(!f.tree.node(&child).unwrap().active_turn);
    f.save();
    assert_eq!(f.open_turns(&id), NONE);
    assert!(!f.has_cursor(&id), "the whole cache goes, not just its row");

    let mut followup = SendAgentMessageRequest {
        acknowledge_recovery: None,
        refresh: None,
        agent_id: child.clone(),
        message: "another task".into(),
        purpose: Some(MessagePurpose::Followup),
        priority: None,
        in_reply_to: None,
        output_schema_json: None,
    };
    for turn in ["turn-a2", "turn-a3"] {
        f.tree.send_agent_message("root", &followup, None).unwrap();
        f.tree.set_active_turn(&child, true).unwrap();
        f.save();
        // The rebuilt cache starts from an empty view.
        assert_eq!(f.read_mid_turn(&child, 1, turn), id);
        f.tree.record_turn_completed(&child).unwrap();
        f.save();
        assert_eq!(f.open_turns(&id), NONE, "{turn}");
        followup.message.push('.');
    }

    // A read that raced the last terminal is cleared by the close.
    f.read_mid_turn(&child, 1, "turn-a3-late");
    let attempt = f.tree.attempt(&child).unwrap().attempt_id.clone();
    f.tree
        .close_agent(
            "root",
            &AttemptScopedRequest {
                agent_id: child.clone(),
                expected_attempt_id: Some(attempt),
            },
            None,
        )
        .unwrap();
    f.save();
    assert_eq!(f.open_turns(&id), NONE);
}

#[test]
fn host_start_repair_clears_only_settled_children() {
    let mut f = fixture();
    let settled = f.spawn_active(1);
    let running = f.spawn_active(2);
    f.tree.record_turn_completed(&settled).unwrap();
    f.save();
    // Stale rows written before this repair existed: a read that landed
    // after the node had already settled.
    let stale = f.read_mid_turn(&settled, 1, "turn-settled");
    let live = f.read_mid_turn(&running, 2, "turn-running");
    let trees = open_tree_store(&f.paths).unwrap();
    assert_eq!(trees.discard_settled_child_views().unwrap(), 1);
    assert_eq!(f.open_turns(&stale), NONE);
    assert!(!f.has_cursor(&stale));
    assert_eq!(f.open_turns(&live), ["turn-running"]);
    assert_eq!(trees.discard_settled_child_views().unwrap(), 0);
    // Views are a cache: the next read rebuilds from an empty view.
    let (_, rebuilt) = f
        .store
        .load_child_projection(&f.tree.tree_id, &settled, child_locator(1))
        .unwrap();
    assert_eq!(rebuilt.cursor, SessionViews::empty().cursor);
}
