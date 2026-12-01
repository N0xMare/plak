use super::test_support;
use super::test_support::{bootstrap, memory_store, unique_tree_id};
use super::*;

use crate::orchestration::tree::ProductAgentTree;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct UsageObserver(Mutex<Vec<crate::orchestration::tree::ProjectedChildTurnUsage>>);

impl TopologyObserver for UsageObserver {
    fn turn_usage(&self, terminal: crate::orchestration::tree::ProjectedChildTurnUsage) {
        self.0.lock().unwrap().push(terminal);
    }
    fn node_spawned(&self, _: &str, _: &str, _: Option<&str>, _: &str) {}
    fn node_detached(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: crate::orchestration::tree::NodeDetach,
    ) {
    }
    fn epoch_advanced(&self, _: &str) {}
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_locator_is_derived_from_its_feed_not_its_returned_locator() {
    use crate::orchestration::protocol::SpawnAgentRequest;
    use crate::orchestration::tree::{TreeFeed, TreeFeedReads};
    use plakous::sessions::feed::{FeedFact, FeedHeader, FeedRecord, FeedTurnOutcome};

    let root = tempfile::tempdir().unwrap();
    let observer = Arc::new(UsageObserver::default());
    let runtime = ProductTopologyRuntime::new(
        bootstrap("release-feed", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        Some(observer.clone()),
    );
    let session = "00000000-0000-4000-8000-0000000000c1";
    let branch = "00000000-0000-4000-8000-00000000000b";
    let head = "00000000-0000-4000-8000-000000003001";
    let locator = format!("{session}/{branch}/{head}");
    let child = runtime
        .mutate_then_emit(false, {
            let locator = locator.clone();
            move |tree| {
                let child = tree
                    .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                    .map_err(|error| error.message)?
                    .agent_id;
                tree.record_child_session(&child, &locator)
                    .map_err(|error| error.message)?;
                Ok(child)
            }
        })
        .await
        .unwrap();
    publish_release(
        runtime.driver(),
        &child,
        LiveRelease {
            locator: Some("not-feed-authority".to_owned()),
            ..LiveRelease::default()
        },
    )
    .await
    .unwrap();
    runtime
        .read(|tree| assert!(tree.node(&child).unwrap().session_locator.is_none()))
        .unwrap();

    let header: FeedHeader = serde_json::from_value(serde_json::json!({
        "session_id": session,
        "seq": 1,
        "branch_id": branch,
        "committed_at_ms": 1000,
        "change": {"lease_released": {"head": head, "fence": 1}},
    }))
    .unwrap();
    let feed = TreeFeed {
        session_id: session.to_owned(),
        retained_from: 1,
        below_retained: None,
        heads: Vec::new(),
        head_turns: std::collections::BTreeMap::default(),
        records: vec![FeedRecord::from_store(
            header,
            vec![FeedFact::TurnTerminal {
                turn_id: "00000000-0000-4000-8000-000000001001".parse().unwrap(),
                command_id: CommandId::new("release-usage").unwrap(),
                outcome: FeedTurnOutcome::Completed {
                    finish: plakous::model::FinishReason::Stop,
                },
                closed_exchange: true,
                steering_settled_unapplied: false,
                usage: plakous::agent::TurnUsage::new(
                    plakous::model::Usage::new(123, 45, 0, 0, 0),
                    1,
                    1,
                    0,
                )
                .unwrap(),
            }],
        )],
        reads: TreeFeedReads::default(),
    };
    publish_release(
        runtime.driver(),
        &child,
        LiveRelease {
            locator: Some("still-not-feed-authority".to_owned()),
            feed: Some(feed.clone()),
            failure: None,
        },
    )
    .await
    .unwrap();
    let emitted = observer.0.lock().unwrap().clone();
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].usage.model().input_tokens(), 123);
    assert_eq!(emitted[0].committed_at_ms, 1000);
    publish_release(
        runtime.driver(),
        &child,
        LiveRelease {
            feed: Some(feed.clone()),
            ..LiveRelease::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(*observer.0.lock().unwrap(), emitted);
    runtime
        .read(|tree| {
            assert_eq!(
                tree.node(&child).unwrap().session_locator.as_deref(),
                Some(locator.as_str())
            );
            assert_eq!(tree.feed_cursor(session), 1);
            let mut rebuilt = tree.clone();
            rebuilt.clear_feed_views();
            assert_eq!(feed.apply(&mut rebuilt, &child).unwrap().applied, 1);
            assert_eq!(
                rebuilt.node(&child).unwrap().session_locator,
                tree.node(&child).unwrap().session_locator
            );
            assert_eq!(feed.apply(&mut rebuilt, &child).unwrap().applied, 0);
        })
        .unwrap();
}

#[tokio::test]
async fn lookup_returns_the_same_tree_arc() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let first = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let second = lookup(&tree_id).expect("hub should occupy after insert");
    assert!(Arc::ptr_eq(
        first.tree_handle_for_test(),
        second.tree_handle_for_test()
    ));
    assert!(Arc::ptr_eq(&first.live, &second.live));
    force_release(&tree_id).await;
    assert!(lookup(&tree_id).is_none());
}

/// A hub hit — root or child, attaching or not
/// — asks for no store and loads nothing.
#[tokio::test]
async fn hub_hit_asks_for_no_store() {
    let root = tempfile::tempdir().unwrap();
    test_support::hub_hit_opens_no_store(root.path().to_path_buf()).await;
}

#[tokio::test]
async fn child_resolve_does_not_load_or_pause() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let generation = runtime
        .driver()
        .locked_for_test(|tree| tree.host_generation);
    let state = runtime.driver().locked_for_test(|tree| tree.state);
    let loaded = AtomicBool::new(false);
    let resolved = resolve_topology_runtime(
        &tree_id,
        false,
        TopologyHubAttach::LookupOnly,
        || Ok(memory_store()),
        None,
        |_| {
            std::future::ready({
                loaded.store(true, Ordering::SeqCst);
                Err(TreeRuntimeError::new("child compile must not load_tree"))
            })
        },
    )
    .await
    .unwrap();
    assert!(!loaded.load(Ordering::SeqCst));
    assert!(Arc::ptr_eq(
        runtime.tree_handle_for_test(),
        resolved.tree_handle_for_test()
    ));
    {
        let tree = resolved.tree_handle_for_test().lock().unwrap();
        assert_eq!(tree.host_generation, generation);
        assert_eq!(tree.state, state);
    }
    force_release(&tree_id).await;
}

#[tokio::test]
async fn missing_hub_child_fails_closed_without_bootstrap() {
    let tree_id = unique_tree_id();
    let loaded = AtomicBool::new(false);
    let error = resolve_topology_runtime(
        &tree_id,
        false,
        TopologyHubAttach::LookupOnly,
        || Ok(memory_store()),
        None,
        |_| {
            std::future::ready({
                loaded.store(true, Ordering::SeqCst);
                Err(TreeRuntimeError::new("must not bootstrap"))
            })
        },
    )
    .await
    .err()
    .expect("a child brings up only a durable tree, and there is none");
    assert!(!loaded.load(Ordering::SeqCst), "a child never bootstraps");
    assert!(
        error
            .message()
            .contains("only a root attach bootstraps a tree")
    );
    assert!(lookup(&tree_id).is_none());
}

#[tokio::test]
async fn missing_hub_root_lookup_does_not_bootstrap() {
    let tree_id = unique_tree_id();
    let loaded = AtomicBool::new(false);
    let error = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::LookupOnly,
        || Ok(memory_store()),
        None,
        |_| {
            std::future::ready({
                loaded.store(true, Ordering::SeqCst);
                Err(TreeRuntimeError::new("must not bootstrap"))
            })
        },
    )
    .await
    .err()
    .expect("a root that is not attaching brings up only a durable tree");
    assert!(!loaded.load(Ordering::SeqCst));
    assert!(
        error
            .message()
            .contains("only a root attach bootstraps a tree")
    );
    assert!(lookup(&tree_id).is_none());
}

#[tokio::test]
async fn missing_hub_child_does_not_clobber_durable_tree() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let mut tree = bootstrap(&tree_id, root.path().to_path_buf());
    tree.spawn_agent(
        "root",
        &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
        None,
    )
    .unwrap();
    tree.acknowledge_revision(store.save_in_custody(&tree).unwrap());

    // Any node may bring the hub up, but a child only from the durable rows:
    // the bootstrap a root would run is never asked for, even when attach is
    // requested.
    let bootstrapped = AtomicBool::new(false);
    let runtime = resolve_topology_runtime(
        &tree_id,
        false,
        TopologyHubAttach::AttachRoot,
        || Ok(Arc::clone(&store)),
        None,
        |_| {
            bootstrapped.store(true, Ordering::SeqCst);
            std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf())))
        },
    )
    .await
    .unwrap();
    assert!(!bootstrapped.load(Ordering::SeqCst));
    assert!(runtime.read(|tree| tree.node("c1").is_ok()).unwrap());

    let loaded = ProductAgentTree::reopen(store.load(&tree_id).unwrap().unwrap());
    assert!(
        loaded.node("c1").is_ok(),
        "the durable tree was not clobbered"
    );
    force_release(&tree_id).await;
}

#[tokio::test]
async fn attach_root_load_runs_once_then_lookup_shares() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let loads = AtomicUsize::new(0);
    let first = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(memory_store()),
        None,
        |_| {
            std::future::ready({
                loads.fetch_add(1, Ordering::SeqCst);
                Ok(bootstrap(&tree_id, root.path().to_path_buf()))
            })
        },
    )
    .await
    .unwrap();
    let second = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(memory_store()),
        None,
        |_| {
            std::future::ready({
                loads.fetch_add(1, Ordering::SeqCst);
                Err(TreeRuntimeError::new("second attach must not reload"))
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(loads.load(Ordering::SeqCst), 1);
    assert!(Arc::ptr_eq(
        first.tree_handle_for_test(),
        second.tree_handle_for_test()
    ));
    force_release(&tree_id).await;
}

#[tokio::test]
async fn attach_root_resolve_acquires_one_lease() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(memory_store()),
        None,
        |_| std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf()))),
    )
    .await
    .unwrap();
    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_none());
}

#[tokio::test]
async fn overlapping_root_leases_keep_the_hub() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_some());
    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_none());
}

/// The executor a caller outside the tree starts work on is the first root
/// lease's: a lease taken beside it on a short-lived executor does not
/// replace it.
#[tokio::test]
async fn the_trees_executor_is_its_first_root_leases() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let runtime = lookup(&tree_id).unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let brief = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                brief.block_on(async { process_hub().acquire_root_lease(&tree_id).unwrap() });
            })
            .join()
            .unwrap();
    });
    let held = runtime.executor().unwrap();
    assert_eq!(
        held.spawn(async { 7 }).await.unwrap(),
        7,
        "the first lease's executor is still the tree's"
    );
    release_root_lease(&tree_id).await.unwrap();
    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_none());
}

/// The tree's task set ends with the tree, not with a root: releasing one
/// root lease (as a rebind predecessor does once its successor holds one)
/// leaves the tree's child tasks running, and the last lease's shutdown
/// aborts and joins them before it returns.
#[tokio::test]
async fn the_trees_tasks_end_with_its_last_root_lease_not_with_a_root() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    let tasks = runtime.driver().tasks();
    let child = tasks.spawn(std::future::pending::<()>());

    release_root_lease(&tree_id).await.unwrap();
    tokio::task::yield_now().await;
    assert!(lookup(&tree_id).is_some());
    assert!(
        !child.is_finished(),
        "a root's release never aborts the tree's children"
    );
    assert!(!tasks.is_closed());

    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_none());
    assert!(
        tasks.is_closed() && tasks.is_empty(),
        "the last lease joined the tree's tasks"
    );
    assert!(child.await.unwrap_err().is_cancelled());
}

#[tokio::test]
async fn child_release_does_not_drop_hub() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    process_hub().acquire_root_lease(&tree_id).unwrap();
    release_unleased(&tree_id).await;
    assert!(lookup(&tree_id).is_some());
    release_root_lease(&tree_id).await.unwrap();
    assert!(lookup(&tree_id).is_none());
}

#[tokio::test]
async fn failed_attach_release_unleased_removes_hub() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    release_unleased(&tree_id).await;
    assert!(lookup(&tree_id).is_none());
}

/// Every child cancel is bounded by the same settle window as the root's.
///
/// `TurnControl::cancel` waits until the runtime settles, so a bare `await`
/// on it lets a child whose provider ignores the token hang stop-all and
/// the host loop with it. A `TurnControl` cannot be
/// constructed offline, so the law is pinned at the source: this module has
/// no unbounded `control.cancel()` await left.
#[test]
fn child_cancels_are_bounded_by_the_host_settle_timeout() {
    let source = concat!(
        include_str!("../hub.rs"),
        include_str!("registry.rs"),
        include_str!("runtime.rs"),
        include_str!("shutdown.rs")
    );
    assert!(
        source.contains("plakous_host_protocol::limits::HOST_CANCEL_SETTLE_TIMEOUT"),
        "the child cancel must go through the shared settle window"
    );
    assert!(
        !source.contains(".cancel()\n            .await"),
        "an unbounded child cancel await is back"
    );
}

#[tokio::test]
async fn cancel_live_missing_agent_is_idempotent() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    // Nothing was ever live here, so every cancel is `NotLive` — not a
    // failure, and not a cancel either. Folding both into `Ok(())` is
    // what hid the difference from the close path.
    assert_eq!(
        runtime.cancel_live("c1").await.unwrap(),
        LiveCancelOutcome::NotLive
    );
    let report = runtime.cancel_live_many(&["c1".into(), "c2".into()]).await;
    assert!(report.is_clean(), "a missing agent is not a failure");
    assert!(report.cancelled.is_empty(), "nothing was running to stop");
    assert_eq!(report.not_live, vec!["c1".to_owned(), "c2".to_owned()]);
    force_release(&tree_id).await;
}

#[tokio::test]
async fn a_recovery_claim_excludes_a_second_run_and_a_recycle() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let held = runtime.claim_recovery("c1").unwrap();
    let shared = lookup(&tree_id).expect("hub remains");
    assert_eq!(
        shared.claim_recovery("c1").err(),
        Some(RecoveryClaimRefusal::Recovering)
    );
    assert!(
        shared.claim_recovery("c2").is_ok(),
        "a claim holds one child only"
    );
    drop(held);
    let again = runtime.claim_recovery("c1").unwrap();
    drop(again);
    let recycling = runtime.mark_recycling("c1");
    assert_eq!(
        runtime.claim_recovery("c1").err(),
        Some(RecoveryClaimRefusal::Recycling)
    );
    drop(recycling);
    assert!(runtime.claim_recovery("c1").is_ok());
    force_release(&tree_id).await;
}

/// Quit releases every child of the tree in one bounded wait, not
/// one after another. Timing-free: the release futures are handed to a
/// single `join_all` under one timeout, so the teardown's worst case is
/// the slowest child rather than their sum.
/// The live table keeps the same invariant when handed
/// to the product: the closed flag and the live map are one lock, so a
/// turn racing a shutdown is either in the set the drain takes or refused
/// by the flag the drain already set — never left running with nothing
/// holding it.
///
/// Driven against the real map: the test holds the live lock, which is
/// exactly the window a racing shutdown would try to use, and asserts the
/// decision flips under it.
#[tokio::test]
async fn a_turn_racing_shutdown_is_drained_or_refused_but_never_orphaned() {
    let tree_id = unique_tree_id();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, std::env::temp_dir()),
        None,
    )
    .await
    .unwrap();

    {
        let live = runtime.live.lock().await;
        assert!(
            runtime.admits_live(&live, "c1"),
            "an idle agent on a live tree is admitted"
        );
    }

    // The shutdown sets the flag before it takes the lock to drain. Hold
    // the lock across the flag so the racing window is real, then assert
    // the decision a racing admission would take inside it.
    let held = runtime.live.lock().await;
    runtime.close_for_shutdown();
    assert!(
        !runtime.admits_live(&held, "c1"),
        "an admission that wins the lock after the flag is set must refuse"
    );
    drop(held);

    assert!(
        runtime.live.lock().await.is_empty(),
        "no child was admitted before shutdown"
    );
    assert!(
        runtime.is_closed(),
        "the flag stays set: nothing is admitted after a drain"
    );
    force_release(&tree_id).await;
}

/// The closed flag is not consulted beside the map: `try_occupy_live`
/// re-reads it *inside* the lock it inserts under, so a check that
/// happened before the lock cannot be the one the insert relies on.
#[test]
fn the_closed_flag_is_read_under_the_lock_the_insert_takes() {
    let source = include_str!("runtime.rs");
    let admits = source
        .split("fn admits_live(")
        .nth(1)
        .expect("admits_live is the one admission decision");
    let body = &admits[..admits.find("\n    }\n").unwrap_or(admits.len())];
    assert!(
        body.contains("self.is_closed()") && body.contains("live.contains_key"),
        "the admission reads the flag and the map together"
    );
    let occupy = source
        .split("pub async fn try_occupy_live_admitted<")
        .nth(1)
        .expect("try_occupy_live_admitted is the admission entry");
    let occupy = &occupy[..occupy.find("\n    }\n").unwrap_or(occupy.len())];
    let lock_at = occupy
        .find("self.live.lock()")
        .expect("the admission takes the live lock");
    let decide_at = occupy
        .find("self.admits_live(")
        .expect("the admission goes through the one decision");
    assert!(
        lock_at < decide_at,
        "the decision must be taken with the live lock held"
    );
    let insert_at = occupy.find("live.reside(").expect("the admission inserts");
    assert!(
        decide_at < insert_at,
        "the decision must precede the insert it guards"
    );
}

struct RefusingStore;
struct AttachProbeStore {
    hub: std::sync::Weak<TopologyHub>,
    inner: crate::orchestration::tree::MemoryTreeStore,
    saves: AtomicUsize,
}

impl TreeStore for AttachProbeStore {
    fn exists(&self, id: &str) -> Result<bool, crate::orchestration::tree::TreeStoreError> {
        self.inner.exists(id)
    }
    fn ids(&self) -> Result<Vec<String>, crate::orchestration::tree::TreeStoreError> {
        self.inner.ids()
    }
    fn load(
        &self,
        id: &str,
    ) -> Result<
        Option<crate::orchestration::tree::PersistedTree>,
        crate::orchestration::tree::TreeStoreError,
    > {
        self.inner.load(id)
    }
    fn save(
        &self,
        tree: &ProductAgentTree,
        claim: &crate::orchestration::tree::CustodyClaim,
    ) -> Result<crate::orchestration::tree::Revision, crate::orchestration::tree::TreeStoreError>
    {
        assert!(
            self.hub.upgrade().unwrap().entries.try_lock().is_ok(),
            "attach saved under the hub entries lock"
        );
        self.saves.fetch_add(1, Ordering::SeqCst);
        self.inner.save(tree, claim)
    }

    fn custody_port(&self) -> &dyn crate::orchestration::tree::TreeCustody {
        self.inner.custody_port()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_startup_is_unlocked_and_skips_an_empty_consequence() {
    let root = tempfile::tempdir().unwrap();
    let hub = Arc::new(TopologyHub::new());
    let store = Arc::new(AttachProbeStore {
        hub: Arc::downgrade(&hub),
        inner: crate::orchestration::tree::MemoryTreeStore::new(),
        saves: AtomicUsize::new(0),
    });
    let vcs = Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new());
    let tree = bootstrap("attach-probe", root.path().to_path_buf());
    let runtime = hub
        .insert_root(
            "attach-probe",
            tree.clone(),
            store.clone(),
            vcs.clone(),
            None,
        )
        .await
        .unwrap();
    assert_eq!(store.saves.load(Ordering::SeqCst), 1);
    let occupant = hub
        .insert_root("attach-probe", tree, store.clone(), vcs, None)
        .await
        .unwrap();
    assert!(Arc::ptr_eq(&runtime, &occupant));
    assert_eq!(store.saves.load(Ordering::SeqCst), 1);
}

impl TreeStore for RefusingStore {
    fn exists(&self, _: &str) -> Result<bool, crate::orchestration::tree::TreeStoreError> {
        Ok(false)
    }
    fn ids(&self) -> Result<Vec<String>, crate::orchestration::tree::TreeStoreError> {
        Ok(vec![])
    }
    fn save(
        &self,
        _: &ProductAgentTree,
        _claim: &crate::orchestration::tree::CustodyClaim,
    ) -> Result<crate::orchestration::tree::Revision, crate::orchestration::tree::TreeStoreError>
    {
        Err(crate::orchestration::tree::TreeStoreError::unavailable(
            "initial publish refused",
        ))
    }
    fn load(
        &self,
        _: &str,
    ) -> Result<
        Option<crate::orchestration::tree::PersistedTree>,
        crate::orchestration::tree::TreeStoreError,
    > {
        Ok(None)
    }

    fn custody_port(&self) -> &dyn crate::orchestration::tree::TreeCustody {
        static CUSTODY: std::sync::LazyLock<crate::orchestration::tree::MemoryTreeStore> =
            std::sync::LazyLock::new(crate::orchestration::tree::MemoryTreeStore::new);
        &*CUSTODY
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_publish_refusal_does_not_mutate_or_dispatch_queued_seal() {
    use crate::orchestration::protocol::{
        AttemptScopedRequest, NodeStatus, SpawnAgentRequest, Tier, WriterMode,
    };
    use crate::workspace::occupancy_vcs::fake::FakeVcs;
    let root = tempfile::tempdir().unwrap();
    let vcs = Arc::new(FakeVcs::new());
    let mut tree = ProductAgentTree::bootstrap_root_for_test_with(
        vcs.clone(),
        "refused-seal",
        "root",
        "owner",
        root.path().to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut binding =
        crate::orchestration::epoch::RosterBinding::leaf("test-account", "selected-tuple");
    binding.max_tier = Tier::Mutate;
    tree.pin_template("implement", binding);
    let child = tree
        .spawn_agent(
            "root",
            &SpawnAgentRequest::test_named("implement", Tier::Mutate, "impl", "edit").with_fork(),
            None,
        )
        .unwrap()
        .agent_id;
    let runtime = ProductTopologyRuntime::new(tree, Arc::new(RefusingStore), vcs.clone(), None);
    let error = runtime
        .mutate_then_emit(false, {
            let child = child.clone();
            move |tree| {
                tree.close_agent(
                    "root",
                    &AttemptScopedRequest {
                        agent_id: child.clone(),
                        expected_attempt_id: None,
                    },
                    None,
                )
                .map_err(|error| error.message)
            }
        })
        .await
        .unwrap_err();
    assert!(error.contains("initial publish refused"));
    runtime.driver().locked_for_test(|tree| {
        assert_eq!(tree.node(&child).unwrap().status, NodeStatus::Running);
        assert!(tree.attempt(&child).unwrap().candidate_id.is_none());
        assert!(
            vcs.calls_of(crate::workspace::occupancy_vcs::fake::FakeOp::Seal)
                .is_empty()
        );
        assert!(
            tree.take_effects().is_empty(),
            "no cleanup may remain stranded"
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_publish_refusal_dispatches_no_hook_or_removal() {
    use crate::orchestration::protocol::{NodeStatus, SpawnAgentRequest, Tier, WriterMode};
    use crate::workspace::occupancy_vcs::{
        VcsError,
        fake::{FakeOp, FakeVcs},
    };
    let root = tempfile::tempdir().unwrap();
    let vcs = Arc::new(FakeVcs::new());
    let mut tree = ProductAgentTree::bootstrap_root_for_test_with(
        vcs.clone(),
        "refused-hook",
        "root",
        "owner",
        root.path().to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut binding =
        crate::orchestration::epoch::RosterBinding::leaf("test-account", "selected-tuple");
    binding.max_tier = Tier::Mutate;
    binding.on_mint = Some("fixture-hook".into());
    tree.pin_template("implement", binding);
    let child = tree
        .spawn_agent(
            "root",
            &SpawnAgentRequest::test_named("implement", Tier::Mutate, "impl", "edit").with_fork(),
            None,
        )
        .unwrap()
        .agent_id;
    let path = tree.node(&child).unwrap().path.clone();
    vcs.hook_next_with(Err(VcsError::hook_failed("fixture failure")));
    let runtime = ProductTopologyRuntime::new(tree, Arc::new(RefusingStore), vcs.clone(), None);
    assert!(
        runtime
            .mutate_then_emit(false, |_| Ok(()))
            .await
            .unwrap_err()
            .contains("initial publish refused")
    );
    assert!(vcs.calls_of(FakeOp::Hook).is_empty());
    assert!(vcs.calls_of(FakeOp::Unmint).is_empty());
    assert!(path.exists());
    runtime.driver().locked_for_test(|tree| {
        assert_eq!(tree.node(&child).unwrap().status, NodeStatus::Running);
        assert!(
            !tree.take_effects().is_empty(),
            "unpublished hook remains queued"
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn effect_free_mutation_publishes_acknowledged_revision() {
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let runtime = ProductTopologyRuntime::new(
        bootstrap("effect-free", root.path().to_path_buf()),
        store.clone(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    );
    runtime
        .mutate_then_emit(false, |tree| {
            tree.record_fault("root", "durable fault");
            Ok(())
        })
        .await
        .unwrap();
    assert!(store.load("effect-free").unwrap().is_some());
    runtime
        .read(|tree| {
            assert_eq!(tree.revision, tree.stored_revision);
            assert_eq!(tree.fault_reason("root"), Some("durable fault"));
        })
        .unwrap();
}

struct BarrierChild {
    panic_on_release: bool,
    failure: Option<String>,
    turn: TurnId,
    entered: Arc<tokio::sync::Notify>,
    finish: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct DetachObserver(Mutex<Vec<crate::orchestration::tree::NodeDetach>>);

impl TopologyObserver for DetachObserver {
    fn turn_usage(&self, _: crate::orchestration::tree::ProjectedChildTurnUsage) {}
    fn node_spawned(&self, _: &str, _: &str, _: Option<&str>, _: &str) {}
    fn node_detached(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        status: crate::orchestration::tree::NodeDetach,
    ) {
        self.0.lock().unwrap().push(status);
    }
    fn epoch_advanced(&self, _: &str) {}
}

#[tokio::test(start_paused = true)]
async fn retirement_owner_emits_one_recovery_detach_and_notice_despite_late_failure_and_joiners() {
    let root = tempfile::tempdir().unwrap();
    let observer = Arc::new(DetachObserver::default());
    let runtime = ProductTopologyRuntime::new(
        bootstrap("retirement-observer", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        Some(observer.clone()),
    );
    let id = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: Some("release refused".into()),
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone()
                })
            )
            .await
            .is_ok()
    );
    let mut faults = runtime.observe_retirement_faults();
    let first = runtime
        .begin_cancel_live_many(std::slice::from_ref(&id))
        .await;
    let second = runtime
        .begin_cancel_live_many(std::slice::from_ref(&id))
        .await;
    entered.notified().await;
    tokio::time::advance(HOST_RETIRE_JOIN_TIMEOUT + Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    let (agent, message) = tokio::time::timeout(Duration::from_secs(1), faults.recv())
        .await
        .expect("owner fault notice")
        .unwrap();
    assert_eq!(agent, id);
    assert!(message.contains("recovery required"));
    finish.notify_one();
    assert!(!first.await.is_clean());
    assert!(!second.await.is_clean());
    // Join the actual completion, not the expired bounded joiners.
    while runtime.live.lock().await.contains_key(&id) {
        tokio::task::yield_now().await;
    }
    assert!(faults.try_recv().is_err());
    assert_eq!(
        *observer.0.lock().unwrap(),
        [crate::orchestration::tree::NodeDetach::RecoveryRequired]
    );
}
impl LiveChildHandle for BarrierChild {
    fn agent(&self) -> Option<Agent> {
        None
    }
    fn turn_id(&self) -> TurnId {
        self.turn
    }
    fn turn_control(&self) -> TurnControl {
        panic!("control is not used by this fixture")
    }
    fn follow_up(
        &self,
        _: CommandId,
        _: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Err("fixture".into()) })
    }

    fn follow_up_barrier(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        None
    }
    fn restart(
        &mut self,
        _: TreeDriver,
        _: CommandId,
        _: String,
        _delivery: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    ) -> Pin<Box<dyn Future<Output = Result<TurnResultHandle, String>> + Send + '_>> {
        Box::pin(async { Err("fixture".into()) })
    }
    fn release(
        self: Box<Self>,
        driver: TreeDriver,
    ) -> Pin<Box<dyn Future<Output = LiveRelease> + Send>> {
        self.cancel_and_release(driver, None)
    }
    fn cancel_and_release(
        self: Box<Self>,
        _driver: TreeDriver,
        dispatched: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> Pin<Box<dyn Future<Output = LiveRelease> + Send>> {
        if let Some(dispatched) = dispatched {
            let _ = dispatched.send(());
        }
        Box::pin(async move {
            self.entered.notify_one();
            self.finish.notified().await;
            assert!(!self.panic_on_release, "injected child release panic");
            LiveRelease {
                feed: None,
                locator: Some("released-locator".into()),
                failure: self.failure,
            }
        })
    }
}

#[tokio::test(start_paused = true)]
async fn joiner_deadline_does_not_refault_a_settled_release() {
    use crate::orchestration::protocol::{AttemptStatus, SpawnAgentRequest};
    use crate::orchestration::tree::RecoveryResolution;
    use std::task::{Context, Poll};

    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("joiner-race", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let id = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map(|child| child.agent_id)
                .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let child = id.clone();
    let joiner = Box::pin(async move { owner.cancel_live(&child).await });
    let joiner = Arc::new(Mutex::new(Some(joiner)));
    let worker_joiner = joiner.clone();
    let weak = Arc::downgrade(&runtime);
    let child = id.clone();
    runtime
        .set_retirement_recovery(Arc::new(move || {
            let pending = joiner.lock().unwrap().take();
            let Some(mut pending) = pending else {
                return;
            };
            let runtime = weak.upgrade().unwrap();
            let decided = child.clone();
            // The recovery hook is synchronous: run the publication to its end,
            // on its own runtime, before polling the joiner in the gap.
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .unwrap()
                            .block_on(runtime.mutate_then_emit(false, move |tree| {
                                let attempt = tree.attempt(&decided).unwrap().attempt_id.clone();
                                tree.recover_host_decision(
                                    &decided,
                                    &attempt,
                                    RecoveryResolution::RecoveredWithoutTurn {
                                        message: "quiescent".into(),
                                    },
                                )
                                .map_err(|error| error.message)
                            }))
                    })
                    .join()
                    .unwrap()
            })
            .unwrap();
            // Release is published and settled, but the worker has not returned
            // its shared completion yet. Poll the expired joiner in this gap.
            let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
            assert!(matches!(
                pending.as_mut().poll(&mut cx),
                Poll::Ready(Err(_))
            ));
        }))
        .await;
    {
        let mut joiner = worker_joiner.lock().unwrap();
        let mut cx = Context::from_waker(futures_util::task::noop_waker_ref());
        assert!(joiner.as_mut().unwrap().as_mut().poll(&mut cx).is_pending());
    }
    entered.notified().await;
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test(&id)
        .completion
        .clone();
    tokio::time::advance(HOST_RETIRE_JOIN_TIMEOUT).await;
    // The joiner's fault is one tree writer on a blocking worker.
    while runtime
        .read(|tree| tree.attempt(&id).unwrap().status)
        .unwrap()
        != AttemptStatus::RecoveryRequired
    {
        tokio::task::yield_now().await;
    }
    finish.notify_one();
    completion.await.unwrap();
    runtime
        .read(|tree| {
            assert_eq!(tree.attempt(&id).unwrap().status, AttemptStatus::Failed);
            assert_eq!(
                tree.node(&id).unwrap().status,
                crate::orchestration::protocol::NodeStatus::Failed
            );
        })
        .unwrap();
}

/// A completed child's release can join the runtime's own store-bounded
/// shutdown work (an in-flight store call, then the shutdown receipt).
/// A release slower than a cancel settle but within that bound is not a
/// failure: close waits for it, records no fault and keeps the terminal.
#[tokio::test(start_paused = true)]
async fn slow_store_bounded_release_completes_close_without_a_fault() {
    use crate::orchestration::protocol::{
        AttemptStatus, NodeStatus, SpawnAgentRequest, SubmitResultRequest,
    };
    let root = tempfile::tempdir().unwrap();
    let mut tree = bootstrap("slow-release", root.path().to_path_buf());
    let id = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.submit_result(
        &id,
        &SubmitResultRequest {
            turn_token: 1,
            output_json: r#"{"ok":true}"#.into(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&id).unwrap();
    tree.settle_for_test();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        tree,
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let recoveries = Arc::new(AtomicUsize::new(0));
    let triggered = recoveries.clone();
    runtime
        .set_retirement_recovery(Arc::new(move || {
            triggered.fetch_add(1, Ordering::SeqCst);
        }))
        .await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let child = id.clone();
    let mut caller = tokio::spawn(async move { owner.cancel_live(&child).await });
    entered.notified().await;
    // Past a cancel settle plus process-exit release, within the
    // runtime's store-bounded shutdown.
    tokio::time::advance(
        plakous_host_protocol::limits::HOST_CANCEL_SETTLE_TIMEOUT
            + HOST_SHUTDOWN_RELEASE_TIMEOUT
            + Duration::from_secs(13),
    )
    .await;
    tokio::task::yield_now().await;
    assert!(
        tokio::time::timeout(Duration::ZERO, &mut caller)
            .await
            .is_err(),
        "close waits for a release still within its bound"
    );
    runtime
        .read(|tree| {
            assert_eq!(tree.fault_reason(&id), None);
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Completed);
        })
        .unwrap();
    finish.notify_one();
    assert_eq!(caller.await.unwrap(), Ok(LiveCancelOutcome::Cancelled));
    assert_eq!(recoveries.load(Ordering::SeqCst), 0);
    runtime
        .read(|tree| {
            assert_eq!(tree.fault_reason(&id), None);
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Completed);
            assert_ne!(
                tree.attempt(&id).unwrap().status,
                AttemptStatus::RecoveryRequired
            );
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn fast_clean_retirement_does_not_trigger_recovery() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("clean-retirement", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let calls = Arc::new(AtomicUsize::new(0));
    let triggered = calls.clone();
    runtime
        .set_retirement_recovery(Arc::new(move || {
            triggered.fetch_add(1, Ordering::SeqCst);
        }))
        .await;
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    finish.notify_one();
    assert!(
        runtime
            .try_occupy_live(
                "root".into(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered,
                    finish,
                })
            )
            .await
            .is_ok()
    );
    runtime.cancel_live("root").await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test(start_paused = true)]
async fn late_retirement_clears_slot_and_publishes_locator() {
    late_retirement(None).await;
}

#[tokio::test]
async fn completed_terminal_does_not_hide_its_owners_release_failure() {
    use crate::orchestration::protocol::{NodeStatus, SpawnAgentRequest, SubmitResultRequest};
    let root = tempfile::tempdir().unwrap();
    let mut tree = bootstrap("completed-release-failure", root.path().to_path_buf());
    let id = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    tree.submit_result(
        &id,
        &SubmitResultRequest {
            turn_token: 1,
            output_json: r#"{"ok":true}"#.into(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&id).unwrap();
    tree.settle_for_test();
    assert_eq!(tree.node(&id).unwrap().status, NodeStatus::Completed);
    let runtime = Arc::new(ProductTopologyRuntime::new(
        tree,
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: Some("owner release failed".into()),
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    finish.notify_one();
    assert!(matches!(
        runtime.cancel_live(&id).await,
        Err(LiveCancelError::OwnerFailure(_))
    ));
    runtime
        .read(|tree| {
            assert_eq!(tree.node(&id).unwrap().status, NodeStatus::RecoveryRequired);
            assert!(matches!(
                tree.recovery_need(&id).unwrap(),
                crate::orchestration::tree::RecoveryNeed::Session { .. }
            ));
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn startup_join_deadline_records_its_stage() {
    use crate::orchestration::protocol::SpawnAgentRequest;
    let root = tempfile::tempdir().unwrap();
    let runtime = ProductTopologyRuntime::new(
        bootstrap("startup-deadline-stage", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    );
    let id = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .map(|child| child.agent_id)
                .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let startup = runtime.reserve_startup(&id).await.unwrap();
    startup.set_stage(ChildStartupStage::Releasing);
    assert_eq!(
        runtime.cancel_live(&id).await,
        Err(LiveCancelError::JoinExpired)
    );
    runtime
        .read(|tree| {
            let message = &tree.attempt(&id).unwrap().failure.as_ref().unwrap().message;
            assert!(message.contains("startup"), "{message}");
            assert!(message.contains("Releasing"), "{message}");
        })
        .unwrap();
    runtime
        .finish_startup(
            &id,
            &startup,
            LiveRelease {
                feed: None,
                locator: None,
                failure: None,
            },
        )
        .await;
}

#[tokio::test(start_paused = true)]
async fn owner_release_failure_fences_unstarted_followup() {
    use crate::orchestration::protocol::{
        AttemptStatus, MessagePurpose, NodeStatus, SendAgentMessageRequest, SpawnAgentRequest,
        SubmitResultRequest,
    };
    const SESSION: &str = "00000000-0000-4000-8000-000000000100";
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("followup-release-failure", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let id = runtime
        .mutate_then_emit(false, |tree| {
            let id = tree
                .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                .unwrap()
                .agent_id;
            tree.record_child_session(&id,
                "00000000-0000-4000-8000-000000000100/00000000-0000-4000-8000-000000000200/00000000-0000-4000-8000-000000000300").unwrap();
            tree.fold_due(&id).unwrap();
            tree.submit_result(
                &id,
                &SubmitResultRequest {
                    turn_token: 1,
                    output_json: r#"{"ok":true}"#.into(),
                },
                None,
            )
            .unwrap();
            tree.record_turn_completed(&id).unwrap();
            Ok(id)
        })
        .await.unwrap();
    let first = runtime
        .read(|tree| tree.attempt(&id).unwrap().attempt_id.clone())
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: Some("owner release failed".into()),
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let child = id.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live(&child).await });
    entered.notified().await;
    let opener = runtime
        .mutate_then_emit(false, {
            let first = first.clone();
            let id = id.clone();
            move |tree| {
                let opener = tree
                    .send_agent_message(
                        "root",
                        &SendAgentMessageRequest {
                            acknowledge_recovery: None,
                            refresh: None,
                            agent_id: id.clone(),
                            message: "again".into(),
                            purpose: Some(MessagePurpose::Followup),
                            priority: None,
                            in_reply_to: None,
                            output_schema_json: None,
                        },
                        None,
                    )
                    .map_err(|error| error.message)?
                    .message_id;
                assert_ne!(tree.attempt(&id).unwrap().attempt_id, first);
                assert!(tree.attempt(&id).unwrap().turn_id.is_none());
                let mut without_release_failure = tree.clone();
                assert!(
                    without_release_failure
                        .withdraw_unstarted_followup(&id, &opener, SESSION, 0)
                        .is_ok()
                );
                Ok(opener)
            }
        })
        .await
        .unwrap();
    assert!(runtime.reserve_startup(&id).await.is_err());
    finish.notify_one();
    assert!(matches!(
        cancel.await.unwrap(),
        Err(LiveCancelError::OwnerFailure(_))
    ));
    assert!(!runtime.live.lock().await.contains_key(&id));
    runtime
        .mutate_then_emit(false, {
            let id = id.clone();
            let opener = opener.clone();
            move |tree| {
                assert!(
                    tree.withdraw_unstarted_followup(&id, &opener, SESSION, 0)
                        .is_err(),
                    "owner evidence must prevent silent rollback"
                );
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::RecoveryRequired);
                let attempt = tree.attempt(&id).unwrap();
                assert_eq!(attempt.status, AttemptStatus::RecoveryRequired);
                assert_eq!(attempt.failure.as_ref().unwrap().kind, "session_retirement");
                assert!(
                    attempt
                        .failure
                        .as_ref()
                        .unwrap()
                        .message
                        .contains("owner release failed")
                );
                assert!(matches!(
                    tree.recovery_need(&id).unwrap(),
                    crate::orchestration::tree::RecoveryNeed::Session { .. }
                ));
                tree.record_host_materialization(&id)
                    .and_then(|value| tree.fold_due(&id).map(|_| value))
                    .map_err(|error| error.message)?;
                assert_eq!(tree.node(&id).unwrap().status, NodeStatus::RecoveryRequired);
                assert!(
                    tree.attempt(&id)
                        .unwrap()
                        .failure
                        .as_ref()
                        .unwrap()
                        .message
                        .contains("owner release failed")
                );
                Ok(())
            }
        })
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn late_failing_retirement_clears_slot_and_publishes_locator() {
    late_retirement(Some("injected cleanup failure".into())).await;
}

async fn late_retirement(failure: Option<String>) {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("late-retirement", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let recoveries = Arc::new(AtomicUsize::new(0));
    let triggered = recoveries.clone();
    runtime
        .set_retirement_recovery(Arc::new(move || {
            triggered.fetch_add(1, Ordering::SeqCst);
        }))
        .await;
    runtime
        .try_occupy_live(
            "root".into(),
            Box::new(BarrierChild {
                panic_on_release: false,
                failure: failure.clone(),
                turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                entered: entered.clone(),
                finish: finish.clone(),
            }),
        )
        .await
        .unwrap_or_else(|_| panic!("occupied"));
    let owner = runtime.clone();
    let caller = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test("root")
        .completion
        .clone();
    tokio::time::advance(HOST_RETIRE_JOIN_TIMEOUT + Duration::from_secs(1)).await;
    assert!(caller.await.unwrap().is_err(), "joiner is bounded");
    assert!(
        runtime.live.lock().await.contains_key("root"),
        "release still owns slot"
    );
    finish.notify_one();
    let result = completion.await;
    assert!(
        recoveries.load(Ordering::SeqCst) >= 2,
        "both the deadline and the returned late release must trigger recovery"
    );
    assert_eq!(
        result.is_err(),
        failure.is_some(),
        "late release was abandoned: {result:?}"
    );
    assert!(!runtime.live.lock().await.contains_key("root"));
    runtime
        .read(|tree| {
            assert_eq!(tree.node("root").unwrap().session_locator.as_deref(), None);
            assert_eq!(tree.revision, tree.stored_revision);
        })
        .unwrap();
}

#[test]
fn retirement_release_is_not_wrapped_in_timeout() {
    let source = include_str!("registry.rs");
    let worker = source
        .split("let task = owners.spawn(async move {")
        .nth(1)
        .unwrap()
        .split("let retirement = Retirement {")
        .next()
        .unwrap();
    assert!(!worker.contains("tokio::time::timeout("));
}

#[tokio::test]
async fn cancel_reservation_excludes_reoccupation_until_locator_publication() {
    use std::str::FromStr;
    let old = TurnId::from_str("00000000-0000-0000-0000-000000000001").unwrap();
    let new = TurnId::from_str("00000000-0000-0000-0000-000000000002").unwrap();
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("retiring", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let child = |turn| {
        Box::new(BarrierChild {
            panic_on_release: false,
            failure: None,
            turn,
            entered: entered.clone(),
            finish: finish.clone(),
        }) as Box<dyn LiveChildHandle>
    };
    assert!(
        runtime
            .try_occupy_live("root".into(), child(old))
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    assert!(
        runtime.live.try_lock().is_ok(),
        "release must not hold the map mutex"
    );
    assert!(
        runtime
            .try_occupy_live("root".into(), child(new))
            .await
            .is_err()
    );
    let mut overlapping = Box::pin(runtime.cancel_live("root"));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(
            overlapping.as_mut().poll(cx).is_pending()
        ))
        .await
    );
    cancel.abort();
    assert!(cancel.await.unwrap_err().is_cancelled());
    finish.notify_one();
    assert_eq!(overlapping.await.unwrap(), LiveCancelOutcome::Cancelled);
    runtime
        .read(|tree| {
            assert_eq!(tree.node("root").unwrap().session_locator.as_deref(), None);
            assert_eq!(tree.revision, tree.stored_revision);
        })
        .unwrap();
    assert!(
        runtime
            .try_occupy_live("root".into(), child(new))
            .await
            .is_ok()
    );
    let mut live = runtime.live.lock().await;
    assert!(
        live.start_retire(
            runtime.live.clone(),
            runtime.driver.clone(),
            "root",
            Some(old),
            false
        )
        .is_none(),
        "old waiter cannot take replacement"
    );
    assert_eq!(live.get("root").unwrap().turn_id(), new);
}
#[tokio::test]
async fn abandoned_caller_still_records_panicking_release_fault() {
    use std::str::FromStr;
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("panicking-retirement", root.path().to_path_buf()),
        store.clone(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                None,
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let turn = TurnId::from_str("00000000-0000-0000-0000-000000000001").unwrap();
    assert!(
        runtime
            .try_occupy_live(
                "c1".into(),
                Box::new(BarrierChild {
                    panic_on_release: true,
                    failure: None,
                    turn,
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let caller = tokio::spawn(async move { owner.cancel_live("c1").await });
    entered.notified().await;
    caller.abort();
    assert!(caller.await.unwrap_err().is_cancelled());
    // Observe the owned completion without starting a second cancellation.
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test("c1")
        .completion
        .clone();
    finish.notify_one();
    let failure = completion.await.unwrap_err();
    assert_eq!(failure, "child retirement worker panicked");
    assert!(!runtime.live.lock().await.contains_key("c1"));
    runtime
        .read(|tree| {
            assert_eq!(
                tree.node("c1").unwrap().status,
                crate::orchestration::protocol::NodeStatus::RecoveryRequired
            );
            assert_eq!(tree.fault_reason("c1"), Some(failure.as_str()));
        })
        .unwrap();
    let persisted = store.load("panicking-retirement").unwrap().unwrap();
    assert_eq!(
        persisted.rows().node("c1").unwrap().status,
        crate::orchestration::protocol::NodeStatus::RecoveryRequired
    );
    assert_eq!(
        persisted
            .rows()
            .attempt("c1")
            .unwrap()
            .failure
            .as_ref()
            .unwrap()
            .message,
        failure
    );
    assert_eq!(
        runtime.cancel_live("c1").await.unwrap(),
        LiveCancelOutcome::NotLive
    );
}

#[tokio::test]
async fn shutdown_joins_existing_retirement_and_concurrent_active_release() {
    use std::str::FromStr;
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("shutdown-retiring", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let child_id = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let turn = TurnId::from_str("00000000-0000-0000-0000-000000000001").unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let second_entered = Arc::new(tokio::sync::Notify::new());
    let second_finish = Arc::new(tokio::sync::Notify::new());
    for (id, entered, finish) in [
        ("root".to_owned(), entered.clone(), finish.clone()),
        (
            child_id.clone(),
            second_entered.clone(),
            second_finish.clone(),
        ),
    ] {
        assert!(
            runtime
                .try_occupy_live(
                    id,
                    Box::new(BarrierChild {
                        panic_on_release: false,
                        failure: None,
                        turn,
                        entered,
                        finish,
                    })
                )
                .await
                .is_ok()
        );
    }
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    let mut shutdown = Box::pin(shutdown_runtime(runtime.clone()));
    // Drive the shutdown until it starts the second child's retirement.
    tokio::select! {
        biased;
        () = second_entered.notified() => {}
        _ = shutdown.as_mut() => panic!("shutdown finished before the child retired"),
    }
    second_finish.notify_one();
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(shutdown.as_mut().poll(cx).is_pending()))
            .await
    );
    assert!(runtime.live.try_lock().is_ok());
    finish.notify_one();
    shutdown.await.unwrap();
    assert_eq!(cancel.await.unwrap().unwrap(), LiveCancelOutcome::Cancelled);
    assert!(runtime.live.lock().await.is_empty());
    runtime
        .read(|tree| {
            for id in ["root", &child_id] {
                assert_eq!(tree.node(id).unwrap().session_locator.as_deref(), None);
            }
            assert_eq!(tree.revision, tree.stored_revision);
        })
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_deadline_bounds_joiners_but_keeps_release_owner() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("shutdown-stuck", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                "root".into(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test("root")
        .completion
        .clone();
    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();
    assert_eq!(result.cut_short.len(), 1);
    assert!(runtime.live.lock().await.contains_key("root"));
    finish.notify_one();
    completion.await.expect("shutdown must not abandon release");
    cancel.await.unwrap().unwrap();
    assert!(!runtime.live.lock().await.contains_key("root"));
    runtime
        .read(|tree| {
            assert_eq!(tree.node("root").unwrap().session_locator.as_deref(), None);
        })
        .unwrap();
}

/// One line of descent, `root` at depth 0 down to depth `levels - 1`:
/// every node above the last may spawn the next.
async fn line_of_descent(
    label: &str,
    directory: &Path,
    levels: u8,
) -> (Arc<ProductTopologyRuntime>, Vec<String>) {
    use crate::orchestration::protocol::SpawnAgentRequest;
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap(label, directory.to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let line = runtime
        .mutate_then_emit(false, move |tree| {
            tree.pin_max_depth_for_test(levels - 1);
            let mut line = vec!["root".to_owned()];
            for depth in 1..levels {
                let request = if depth + 1 < levels {
                    SpawnAgentRequest::test_orchestrate()
                } else {
                    SpawnAgentRequest::test_review()
                };
                let parent = line.last().cloned().unwrap_or_default();
                let child = tree
                    .spawn_agent(&parent, &request, None)
                    .map_err(|error| error.message)?;
                line.push(child.agent_id);
            }
            Ok(line)
        })
        .await
        .unwrap();
    (runtime, line)
}

/// Occupies each of `ids` with a child that releases behind its own
/// `[entered, finish]` barrier.
async fn occupy_behind_barriers(
    runtime: &ProductTopologyRuntime,
    ids: &[String],
) -> Vec<[Arc<tokio::sync::Notify>; 2]> {
    let mut barriers = Vec::new();
    for id in ids {
        let barrier: [Arc<tokio::sync::Notify>; 2] = Default::default();
        assert!(
            runtime
                .try_occupy_live(
                    id.clone(),
                    Box::new(barrier_child(&barrier[0], &barrier[1]))
                )
                .await
                .is_ok()
        );
        barriers.push(barrier);
    }
    barriers
}

/// Lets every ready task run, then reports whether `notify` was signalled.
async fn signalled_after_yields(notify: &tokio::sync::Notify) -> bool {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    FutureExt::now_or_never(notify.notified()).is_some()
}

/// Shutdown retires by depth, deepest first: a node's release starts only
/// once every live descendant below it has released (spec 03 section 14).
#[tokio::test]
async fn shutdown_retires_the_deepest_level_first() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-leaf-first", directory.path(), 2).await;
    let barriers = occupy_behind_barriers(&runtime, &line).await;
    let [[root_entered, root_finish], [child_entered, child_finish]] = &barriers[..] else {
        unreachable!("two levels")
    };
    let shutdown = tokio::spawn(shutdown_runtime(runtime.clone()));
    child_entered.notified().await;
    assert!(
        !signalled_after_yields(root_entered).await,
        "the parent started releasing while its child still was"
    );
    child_finish.notify_one();
    root_entered.notified().await;
    root_finish.notify_one();
    shutdown.await.unwrap().unwrap();
    assert!(runtime.live.lock().await.is_empty());
}

/// A level is done only once its released turns are folded: the level above
/// starts after the child's turn waiter has left, not when its release
/// returns (spec 03 section 16).
#[tokio::test]
async fn shutdown_waits_for_a_levels_turn_waiters_before_the_level_above() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-level-waiter", directory.path(), 2).await;
    let barriers = occupy_behind_barriers(&runtime, &line).await;
    let [[root_entered, root_finish], [child_entered, child_finish]] = &barriers[..] else {
        unreachable!("two levels")
    };
    let child = line[1].clone();
    runtime
        .mutate_then_emit(false, {
            let child = child.clone();
            move |tree| {
                tree.enter_turn_waiter(&child);
                Ok(())
            }
        })
        .await
        .unwrap();
    child_finish.notify_one();
    let shutdown = tokio::spawn(shutdown_runtime(runtime.clone()));
    child_entered.notified().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !signalled_after_yields(root_entered).await,
        "the parent started releasing before its child's turn waiter folded"
    );
    runtime
        .mutate_then_emit(false, move |tree| {
            tree.leave_turn_waiter(&child);
            Ok(())
        })
        .await
        .unwrap();
    root_entered.notified().await;
    root_finish.notify_one();
    shutdown.await.unwrap().unwrap();
}

/// A child still opening at shutdown is in its depth's level: its parent's
/// release starts only once that cancelled startup has settled.
#[tokio::test]
async fn shutdown_settles_an_opening_grandchild_before_its_parent_retires() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-opening-leaf", directory.path(), 3).await;
    let barriers = occupy_behind_barriers(&runtime, &line[..2]).await;
    let [[root_entered, root_finish], [child_entered, child_finish]] = &barriers[..] else {
        unreachable!("two live levels")
    };
    let grandchild = line[2].clone();
    let startup = runtime.reserve_startup(&grandchild).await.unwrap();
    let shutdown = tokio::spawn(shutdown_runtime(runtime.clone()));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        !signalled_after_yields(child_entered).await,
        "the parent started releasing while its child was still opening"
    );
    runtime
        .finish_startup(
            &grandchild,
            &startup,
            LiveRelease {
                feed: None,
                locator: None,
                failure: None,
            },
        )
        .await;
    child_entered.notified().await;
    assert!(!signalled_after_yields(root_entered).await);
    child_finish.notify_one();
    root_entered.notified().await;
    root_finish.notify_one();
    shutdown.await.unwrap().unwrap();
}

/// Releases each barrier `after` its child entered its release.
fn release_each_after(barriers: &[[Arc<tokio::sync::Notify>; 2]], after: Duration) {
    for [entered, finish] in barriers {
        let (entered, finish) = (Arc::clone(entered), Arc::clone(finish));
        tokio::spawn(async move {
            entered.notified().await;
            tokio::time::sleep(after).await;
            finish.notify_one();
        });
    }
}

/// Levels that each release well inside the bound still share one bound
/// for the whole join: three levels of 1.5 s each end at that one bound,
/// the levels it did not reach cut short, not at three bounds.
#[tokio::test(start_paused = true)]
async fn slow_levels_share_the_one_shutdown_bound() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-slow-levels", directory.path(), 3).await;
    let barriers = occupy_behind_barriers(&runtime, &line).await;
    release_each_after(&barriers, Duration::from_millis(1500));
    let started = tokio::time::Instant::now();
    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();
    assert!(
        started.elapsed()
            < HOST_SHUTDOWN_RELEASE_TIMEOUT
                + HOST_SHUTDOWN_DETACH_TIMEOUT
                + Duration::from_millis(500),
        "one bound for the whole join: {:?}",
        started.elapsed()
    );
    assert_eq!(
        result.cut_short,
        [line[1].clone(), line[0].clone()],
        "the grandchild released in time; the levels above it did not: {result:?}"
    );
}

/// A child still opening in a level the spent bound never reached keeps the
/// detach allowance: its startup settling just after the bound is no fault.
#[tokio::test(start_paused = true)]
async fn an_opening_child_past_the_spent_bound_keeps_the_detach_allowance() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-late-opening", directory.path(), 3).await;
    let barriers = occupy_behind_barriers(&runtime, &line).await;
    let sibling = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                None,
            )
            .map(|child| child.agent_id)
            .map_err(|error| error.message)
        })
        .await
        .unwrap();
    let startup = runtime.reserve_startup(&sibling).await.unwrap();
    let settle = tokio::spawn({
        let (runtime, sibling) = (Arc::clone(&runtime), sibling.clone());
        async move {
            tokio::time::sleep(HOST_SHUTDOWN_RELEASE_TIMEOUT + Duration::from_millis(100)).await;
            runtime
                .finish_startup(
                    &sibling,
                    &startup,
                    LiveRelease {
                        feed: None,
                        locator: None,
                        failure: None,
                    },
                )
                .await;
        }
    });
    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();
    assert!(
        result.child_failures.iter().all(|(id, _)| *id != sibling),
        "a startup settled inside the detach allowance is no fault: {result:?}"
    );
    settle.await.unwrap();
    for [_, finish] in &barriers {
        finish.notify_one();
    }
}

/// A leaf that never releases spends the one shutdown bound: every level
/// above it then starts without a wait and is reported cut short, with no
/// fault recorded, and the whole join takes that one bound, not one per
/// level.
#[tokio::test(start_paused = true)]
async fn a_deaf_leaf_spends_the_one_shutdown_bound_and_cuts_its_ancestors_short() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("shutdown-deaf-leaf", directory.path(), 3).await;
    let barriers = occupy_behind_barriers(&runtime, &line).await;
    let started = tokio::time::Instant::now();
    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();
    assert!(
        started.elapsed()
            < HOST_SHUTDOWN_RELEASE_TIMEOUT
                + HOST_SHUTDOWN_DETACH_TIMEOUT
                + Duration::from_millis(500),
        "one bound for the whole join: {:?}",
        started.elapsed()
    );
    let deepest_first = line.iter().rev().cloned().collect::<Vec<_>>();
    assert_eq!(result.cut_short, deepest_first, "{result:?}");
    assert!(result.child_failures.is_empty(), "{result:?}");
    for [_, finish] in &barriers {
        finish.notify_one();
    }
}

/// A turn waiter joining a release that never returns stops waiting at its
/// own bound; the release keeps its owner.
#[tokio::test(start_paused = true)]
async fn a_turn_waiter_stops_joining_a_release_at_its_bound() {
    let directory = tempfile::tempdir().unwrap();
    let (runtime, line) = line_of_descent("join-release-bound", directory.path(), 2).await;
    let child = line[1].clone();
    let barriers = occupy_behind_barriers(&runtime, std::slice::from_ref(&child)).await;
    let [[entered, finish]] = &barriers[..] else {
        unreachable!("one child")
    };
    let turn: TurnId = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let retired = runtime
        .begin_cancel_live_many(std::slice::from_ref(&child))
        .await;
    entered.notified().await;
    let joined = tokio::spawn({
        let (table, agent) = (Arc::clone(&runtime.live), child.clone());
        async move { join_release_in_flight(&table, &agent, turn).await }
    });
    tokio::time::sleep(HOST_RETIRE_JOIN_TIMEOUT.saturating_sub(Duration::from_secs(1))).await;
    assert!(!joined.is_finished(), "the join gave up before its bound");
    tokio::time::sleep(Duration::from_secs(2)).await;
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
    assert!(joined.is_finished(), "the join outlived its bound");
    finish.notify_one();
    let _ = retired.await;
}

/// The last lease's shutdown closes the tree's task set, aborting and
/// joining work that owns no child (projections, join observers), but a
/// release worker stuck past the shutdown bound keeps its child's runtime
/// authority and runs until it returns.
#[tokio::test(start_paused = true)]
async fn last_lease_shutdown_joins_tree_work_but_keeps_a_stuck_release_owner() {
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("shutdown-retained", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live("root".into(), Box::new(barrier_child(&entered, &finish)))
            .await
            .is_ok()
    );
    let tree_tasks = runtime.driver().tasks();
    let tree_work =
        ["projection", "join observer"].map(|_| tree_tasks.spawn(std::future::pending::<()>()));
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test("root")
        .completion
        .clone();

    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();

    assert_eq!(result.cut_short.len(), 1);
    assert!(tree_tasks.is_closed() && tree_tasks.is_empty());
    for task in tree_work {
        assert!(task.await.unwrap_err().is_cancelled());
    }
    let release_owners = runtime.driver().release_owners();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        !release_owners.is_empty(),
        "the stuck release worker still runs"
    );
    finish.notify_one();
    completion
        .await
        .expect("the release worker returns on its own");
    cancel.await.unwrap().unwrap();
    assert!(release_owners.is_empty());
}

/// Process-exit abandonment is what aborts a stuck release worker.
#[tokio::test(start_paused = true)]
async fn process_exit_abandonment_aborts_a_stuck_release_owner() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live("root".into(), Box::new(barrier_child(&entered, &finish)))
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    let completion = runtime
        .live
        .lock()
        .await
        .releasing_for_test("root")
        .completion
        .clone();

    let _agents = abandon_live_agents(&tree_id).await;

    assert_eq!(
        completion.await,
        Err("child retirement worker was aborted".to_owned())
    );
    let _ = cancel.await;
    assert!(runtime.driver().release_owners().is_empty());
    force_release(&tree_id).await;
}

/// A shutdown whose bound cuts one child's release short and whose other
/// child's release finished with an error inside it: the finished error
/// still records its fault and reports, and the one cut short reports only,
/// with no fault that would end it as recovery-required.
#[tokio::test(start_paused = true)]
async fn a_shutdown_bound_records_a_finished_release_error_but_not_a_cut_short_release() {
    use crate::orchestration::protocol::{NodeStatus, SpawnAgentRequest};
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("mixed-shutdown", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let spawn = || async {
        runtime
            .mutate_then_emit(false, |tree| {
                tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
                    .map(|child| child.agent_id)
                    .map_err(|error| error.message)
            })
            .await
            .unwrap()
    };
    let (stuck, failed) = (spawn().await, spawn().await);
    let stuck_entered = Arc::new(tokio::sync::Notify::new());
    let stuck_finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                stuck.clone(),
                Box::new(barrier_child(&stuck_entered, &stuck_finish)),
            )
            .await
            .is_ok()
    );
    let failed_finish = Arc::new(tokio::sync::Notify::new());
    failed_finish.notify_one();
    assert!(
        runtime
            .try_occupy_live(
                failed.clone(),
                Box::new(BarrierChild {
                    failure: Some("release refused".into()),
                    ..barrier_child(&Arc::new(tokio::sync::Notify::new()), &failed_finish)
                }),
            )
            .await
            .is_ok()
    );

    let result = shutdown_runtime(runtime.clone()).await.unwrap_err();

    assert_eq!(result.cut_short, std::slice::from_ref(&stuck), "{result:?}");
    assert!(
        result
            .child_failures
            .iter()
            .any(|(id, error)| *id == failed && error.contains("release refused")),
        "the finished release reports its own error: {result:?}"
    );
    assert!(
        result.child_failures.iter().all(|(id, _)| *id != stuck),
        "{result:?}"
    );
    assert_eq!(result.only_cut_short(), None);
    let status = |agent: &str| {
        runtime
            .read(|tree| tree.node(agent).unwrap().status)
            .unwrap()
    };
    assert_eq!(status(&failed), NodeStatus::RecoveryRequired);
    assert_ne!(status(&stuck), NodeStatus::RecoveryRequired);
    stuck_finish.notify_one();
}

fn barrier_child(
    entered: &Arc<tokio::sync::Notify>,
    finish: &Arc<tokio::sync::Notify>,
) -> BarrierChild {
    BarrierChild {
        panic_on_release: false,
        failure: None,
        turn: "00000000-0000-0000-0000-000000000001".parse().unwrap(),
        entered: Arc::clone(entered),
        finish: Arc::clone(finish),
    }
}

#[tokio::test]
async fn binding_and_releasing_a_sibling_preserves_the_ready_seal() {
    use crate::orchestration::protocol::{SpawnAgentRequest, Tier, WriterMode};
    use crate::workspace::occupancy_vcs::fake::{FakeOp, FakeVcs};

    let root = tempfile::tempdir().unwrap();
    let vcs = Arc::new(FakeVcs::new());
    let mut tree = ProductAgentTree::bootstrap_root_for_test_with(
        vcs.clone(),
        "sibling-ownership-seal",
        "root",
        "owner",
        root.path().to_owned(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut binding =
        crate::orchestration::epoch::RosterBinding::leaf("test-account", "selected-tuple");
    binding.max_tier = Tier::Mutate;
    tree.pin_template("implement", binding);
    let child = tree
        .spawn_agent(
            "root",
            &SpawnAgentRequest::test_named("implement", Tier::Mutate, "impl", "edit").with_fork(),
            None,
        )
        .unwrap()
        .agent_id;
    let sibling = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap()
        .agent_id;
    let path = tree.node(&child).unwrap().path.clone();
    vcs.set_placement_ready(path.clone(), false);
    tree.record_turn_completed(&child).unwrap();
    let store = memory_store();
    let runtime = ProductTopologyRuntime::new(tree, store.clone(), vcs.clone(), None);
    runtime.mutate_and_settle(|_| ()).await.unwrap();
    vcs.set_placement_ready(path, true);

    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let turn = runtime
        .try_occupy_live(sibling.clone(), Box::new(barrier_child(&entered, &finish)))
        .await
        .ok()
        .unwrap();
    runtime
        .read(|tree| {
            assert_eq!(
                tree.owned_turn_id(&sibling),
                Some(turn.to_string().as_str())
            );
            assert!(tree.has_ready_deferred_seals());
        })
        .unwrap();
    assert!(vcs.calls_of(FakeOp::Seal).is_empty());
    finish.notify_one();
    runtime.cancel_live(&sibling).await.unwrap();
    assert!(!runtime.read(|tree| tree.has_turn_owner(&sibling)).unwrap());
    let saved = store.load("sibling-ownership-seal").unwrap().unwrap();
    assert!(saved.rows().attempt(&child).unwrap().candidate_id.is_some());
    assert_eq!(vcs.calls_of(FakeOp::Seal).len(), 1);
}

#[tokio::test]
async fn refused_retirement_publication_clears_the_slot_but_keeps_fault() {
    use std::str::FromStr;
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("retirement-publish-refused", root.path().to_path_buf()),
        Arc::new(RefusingStore),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                "root".into(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn: TurnId::from_str("00000000-0000-0000-0000-000000000001").unwrap(),
                    entered: entered.clone(),
                    finish: finish.clone(),
                })
            )
            .await
            .is_ok()
    );
    let owner = runtime.clone();
    let cancel = tokio::spawn(async move { owner.cancel_live("root").await });
    entered.notified().await;
    finish.notify_one();
    let failure = cancel.await.unwrap().unwrap_err();
    assert_eq!(
        runtime.cancel_live("root").await.unwrap(),
        LiveCancelOutcome::NotLive
    );
    assert!(!runtime.live.lock().await.contains_key("root"));
    runtime
        .read(|tree| {
            assert_eq!(
                tree.fault_reason("root"),
                Some(failure.to_string().as_str())
            );
            assert_eq!(
                tree.node("root").unwrap().status,
                crate::orchestration::protocol::NodeStatus::Running
            );
            assert_ne!(tree.revision, tree.stored_revision);
        })
        .unwrap();
}
#[tokio::test]
async fn batch_cancel_starts_all_releases_before_waiting_and_joins_overlap() {
    use std::str::FromStr;
    let root = tempfile::tempdir().unwrap();
    let runtime = Arc::new(ProductTopologyRuntime::new(
        bootstrap("batch-cancel", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ));
    let child = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let ids = vec![child, "root".to_owned()];
    let mut barriers = Vec::new();
    for id in &ids {
        let entered = Arc::new(tokio::sync::Notify::new());
        let finish = Arc::new(tokio::sync::Notify::new());
        assert!(
            runtime
                .try_occupy_live(
                    id.clone(),
                    Box::new(BarrierChild {
                        panic_on_release: false,
                        failure: None,
                        turn: TurnId::from_str("00000000-0000-0000-0000-000000000001").unwrap(),
                        entered: entered.clone(),
                        finish: finish.clone(),
                    })
                )
                .await
                .is_ok()
        );
        barriers.push((entered, finish));
    }
    let mut batch = Box::pin(runtime.cancel_live_many(&ids));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(batch.as_mut().poll(cx).is_pending()))
            .await
    );
    for (entered, _) in &barriers {
        // A liveness bound only: generous, so load never trips it.
        tokio::time::timeout(Duration::from_secs(30), entered.notified())
            .await
            .unwrap();
    }
    let mut overlap = Box::pin(runtime.cancel_live(&ids[0]));
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(overlap.as_mut().poll(cx).is_pending()))
            .await
    );
    barriers[1].1.notify_one();
    assert!(
        std::future::poll_fn(|cx| std::task::Poll::Ready(batch.as_mut().poll(cx).is_pending()))
            .await
    );
    barriers[0].1.notify_one();
    let report = batch.await;
    assert!(report.is_clean());
    assert_eq!(report.cancelled, ids);
    assert_eq!(overlap.await.unwrap(), LiveCancelOutcome::Cancelled);
    assert!(runtime.live.lock().await.is_empty());
}

fn recovery_runtime(name: &str, root: &Path) -> Arc<ProductTopologyRuntime> {
    Arc::new(ProductTopologyRuntime::new(
        bootstrap(name, root.to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    ))
}

#[tokio::test]
async fn a_recovery_tracked_after_close_is_aborted() {
    let root = tempfile::tempdir().unwrap();
    let runtime = recovery_runtime("recovery-closed", root.path());
    runtime.close_for_shutdown();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    assert!(
        !runtime.track_recovery(
            crate::orchestration::task_set::TaskSet::new().spawn(async move {
                let _dropped = dropped_tx;
                std::future::pending::<()>().await;
            })
        )
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(30), dropped_rx)
            .await
            .expect("the abort is observed")
            .is_err(),
        "a closed hub aborts the run"
    );
    assert!(!runtime.recovery_running());
}

/// A run that never finishes gets the shutdown's bounded wait, then is
/// aborted and joined briefly, so shutdown still ends.
#[tokio::test]
async fn shutdown_aborts_a_recovery_that_overruns() {
    let root = tempfile::tempdir().unwrap();
    let runtime = recovery_runtime("recovery-shutdown", root.path());
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    assert!(
        runtime.track_recovery(
            crate::orchestration::task_set::TaskSet::new().spawn(async move {
                let _dropped = dropped_tx;
                std::future::pending::<()>().await;
            })
        )
    );
    assert!(runtime.recovery_running());
    let begun = std::time::Instant::now();
    // The verdict on the tree's own teardown is not this test's subject.
    let _ = tokio::time::timeout(Duration::from_secs(4), shutdown_runtime(runtime.clone()))
        .await
        .expect("shutdown must not wait out a stuck recovery");
    assert!(begun.elapsed() < HOST_SHUTDOWN_RELEASE_TIMEOUT + Duration::from_millis(1500));
    assert!(
        tokio::time::timeout(Duration::from_secs(2), dropped_rx)
            .await
            .expect("the abort is observed")
            .is_err(),
        "the aborted run dropped its state"
    );
    assert!(runtime.is_closed());
}

/// `abandon_live_agents` aborts a `recover_node` run the same way shutdown
/// does, and the drop is observed within a bound.
#[tokio::test]
async fn abandon_live_agents_aborts_a_recovery() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let runtime = insert_root(
        tree_id.clone(),
        bootstrap(&tree_id, root.path().to_path_buf()),
        None,
    )
    .await
    .unwrap();
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
    assert!(
        runtime.track_recovery(
            crate::orchestration::task_set::TaskSet::new().spawn(async move {
                let _dropped = dropped_tx;
                std::future::pending::<()>().await;
            })
        )
    );
    let _agents = abandon_live_agents(&tree_id).await;
    // A liveness bound only: generous, so load never trips it.
    assert!(
        tokio::time::timeout(Duration::from_secs(30), dropped_rx)
            .await
            .expect("the abort is observed")
            .is_err(),
        "the abandoned run dropped its state"
    );
    force_release(&tree_id).await;
}

/// The hub defect live succession must not inherit. A successor root that
/// reaches the attached tree through `LookupOnly` (the rebind runtime build
/// of a rebind that stays on its tree) holds no root attachment, so the
/// predecessor's release gives back the last one. The tree is not dormant: a
/// child turn is live, so the hub keeps the tree in custody and the child
/// runs on (spec 03 §14).
#[tokio::test]
async fn a_lookup_only_successor_keeps_the_hub_and_children_across_the_predecessors_release() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let predecessor = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(memory_store()),
        None,
        |_| std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf()))),
    )
    .await
    .unwrap();
    let child = predecessor
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        predecessor
            .try_occupy_live(child.clone(), Box::new(barrier_child(&entered, &finish)))
            .await
            .is_ok()
    );
    let successor = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::LookupOnly,
        || unreachable!("a hub hit opens no store"),
        None,
        |_| -> std::future::Ready<TreeRuntimeResult<ProductAgentTree>> {
            unreachable!("a hub hit loads nothing")
        },
    )
    .await
    .unwrap();
    assert!(Arc::ptr_eq(&predecessor, &successor));

    let release_id = tree_id.clone();
    let mut release =
        tokio::spawn(async move { release_root_lease_for_handoff(&release_id).await });
    let (child_retired, released) = tokio::select! {
        () = entered.notified() => (true, false),
        joined = &mut release => {
            joined.unwrap().unwrap();
            (false, true)
        }
    };
    let hub_attached = lookup(&tree_id).is_some();
    let child_live = successor.live.lock().await.contains_key(&child);
    finish.notify_one();
    if !released {
        let _ = release.await;
    }
    force_release(&tree_id).await;

    assert!(
        !child_retired,
        "the predecessor's release retired the running child {child}"
    );
    assert!(hub_attached, "the predecessor's release shut the hub down");
    assert!(child_live, "child {child} is no longer live");
}

/// The hub's driver writes only under its custody claim: once another host
/// takes the tree over (its holder proven gone), the driver's next mutation
/// is refused with the typed refusal and nothing it offered is published.
#[tokio::test]
async fn a_superseded_hub_writer_publishes_nothing() {
    use crate::orchestration::tree::{CustodyClaim, CustodyHost, HostInstance};
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let runtime = TopologyHub::new()
        .insert_root(
            &tree_id,
            bootstrap(&tree_id, root.path().to_path_buf()),
            store.clone(),
            Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
            None,
        )
        .await
        .unwrap();
    let held = store.custody_port().custody(&tree_id).unwrap().unwrap();
    assert_eq!(
        &held.holding.host,
        crate::orchestration::tree::custody_host()
    );
    let claim = CustodyClaim {
        tree_id: tree_id.clone(),
        host: held.holding.host.clone(),
        fence: held.fence,
    };
    let other = CustodyHost {
        host_id: "other".to_owned(),
        instance: HostInstance::parse("7-0000000000000007").unwrap(),
        binary: Some("build-other".to_owned()),
        host_name: "elsewhere".to_owned(),
    };
    let taken = store
        .custody_port()
        .take_custody(
            &tree_id,
            &other,
            Some(&ProductAgentTree::holder_gone_for_test(claim)),
        )
        .unwrap();
    assert_eq!(taken.fence, held.fence + 1);
    let before = store.load(&tree_id).unwrap().unwrap().rows().revision;

    let refused = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                None,
            )
            .map(|spawned| spawned.agent_id)
            .map_err(|error| error.message)
        })
        .await
        .unwrap_err();
    assert!(refused.contains("tree_hosted_elsewhere"), "{refused}");
    let stored = store.load(&tree_id).unwrap().unwrap();
    assert_eq!(stored.rows().revision, before);
    assert_eq!(
        stored.rows().nodes().len(),
        1,
        "the spawn was not published"
    );
}

/// Custody follows the tree, not its root: a tree whose last root detached
/// while a child turn ran stays up until that child leaves the live table,
/// then the hub ends it on its own, and the driver's last clone releases its
/// custody record.
#[tokio::test]
async fn a_detached_tree_ends_and_releases_custody_once_it_goes_dormant() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let runtime = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(Arc::clone(&store)),
        None,
        |_| std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf()))),
    )
    .await
    .unwrap();
    let child = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(child.clone(), Box::new(barrier_child(&entered, &finish)))
            .await
            .is_ok()
    );
    release_root_lease_for_handoff(&tree_id).await.unwrap();
    assert!(
        lookup(&tree_id).is_some(),
        "a live child keeps the tree in custody"
    );
    assert!(
        !store
            .custody_port()
            .custody(&tree_id)
            .unwrap()
            .unwrap()
            .released,
        "custody is held"
    );

    // The child's turn ends: it leaves the live table and the tree is dormant.
    let canceller = Arc::clone(&runtime);
    let cancel = tokio::spawn(async move { canceller.cancel_live(&child).await });
    entered.notified().await;
    finish.notify_one();
    cancel.await.unwrap().unwrap();
    drop(runtime);
    tokio::time::timeout(Duration::from_secs(10), async {
        while lookup(&tree_id).is_some()
            || !store
                .custody_port()
                .custody(&tree_id)
                .unwrap()
                .is_some_and(|record| record.released)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the dormant tree's hub ended and its custody was released");
}

/// Only the custody holder materializes a tree: an attach in a process that
/// cannot prove the holder gone (here, one on another machine) is refused
/// with the typed refusal, brings no hub up and writes nothing.
#[tokio::test]
async fn an_attach_while_another_host_holds_the_tree_is_refused_typed() {
    use crate::orchestration::tree::{CustodyHost, HostInstance};
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let holder = CustodyHost {
        host_id: "local".to_owned(),
        instance: HostInstance::parse("9-0000000000000009").unwrap(),
        binary: Some("0123456789ab".to_owned()),
        host_name: "another-machine".to_owned(),
    };
    store
        .custody_port()
        .take_custody(&tree_id, &holder, None)
        .unwrap();
    let bootstrapped = AtomicBool::new(false);
    let error = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(Arc::clone(&store)),
        None,
        |_| {
            bootstrapped.store(true, Ordering::SeqCst);
            std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf())))
        },
    )
    .await
    .err()
    .expect("another host's custody refuses the attach");
    let refusal = error.hosted_elsewhere_refusal().expect("typed refusal");
    assert_eq!(refusal.holder, holder);
    assert_eq!(refusal.binary(), Some("0123456789ab"));
    assert!(
        error
            .message()
            .starts_with("tree_hosted_elsewhere (0123456789ab)")
    );
    assert!(!bootstrapped.load(Ordering::SeqCst));
    assert!(lookup(&tree_id).is_none());
    assert!(
        store.load(&tree_id).unwrap().is_none(),
        "nothing was written"
    );
}

/// A hub whose driver's custody take is refused does not attach it: the
/// insert fails with the typed refusal, the hub holds no entry and nothing
/// is written.
#[tokio::test]
async fn an_insert_whose_driver_take_is_refused_attaches_nothing() {
    use crate::orchestration::tree::{CustodyHost, HostInstance};
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let holder = CustodyHost {
        host_id: "local".to_owned(),
        instance: HostInstance::parse("11-000000000000000b").unwrap(),
        binary: Some("build-elsewhere".to_owned()),
        host_name: "another-machine".to_owned(),
    };
    store
        .custody_port()
        .take_custody(&tree_id, &holder, None)
        .unwrap();
    let hub = TopologyHub::new();
    let error = hub
        .insert_root(
            &tree_id,
            bootstrap(&tree_id, root.path().to_path_buf()),
            Arc::clone(&store),
            Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
            None,
        )
        .await
        .err()
        .expect("the driver's refused take refuses the insert");
    assert_eq!(
        error
            .hosted_elsewhere_refusal()
            .expect("typed refusal")
            .holder,
        holder
    );
    assert!(hub.lookup(&tree_id).is_none(), "no entry");
    assert!(
        store.load(&tree_id).unwrap().is_none(),
        "nothing was written"
    );
    let record = store.custody_port().custody(&tree_id).unwrap().unwrap();
    assert_eq!((&record.holding.host, record.released), (&holder, false));
}

/// An attach that fails after its custody take gives the record back: a
/// failed load or bootstrap leaves the tree released, not held by this live
/// process until it exits.
#[tokio::test]
async fn an_attach_that_fails_after_its_take_releases_custody() {
    let tree_id = unique_tree_id();
    let store = memory_store();
    let error = resolve_topology_runtime(
        &tree_id,
        true,
        TopologyHubAttach::AttachRoot,
        || Ok(Arc::clone(&store)),
        None,
        |_| std::future::ready(Err(TreeRuntimeError::new("the bootstrap failed"))),
    )
    .await
    .err()
    .expect("the attach fails");
    assert_eq!(error.message(), "the bootstrap failed");
    assert!(lookup(&tree_id).is_none());
    let record = store.custody_port().custody(&tree_id).unwrap().unwrap();
    assert!(record.released, "the failed attach released its custody");
    assert_eq!(
        &record.holding.host,
        crate::orchestration::tree::custody_host()
    );

    // A child bring-up of a tree that is not durable fails the same way.
    let error = resolve_topology_runtime(
        &tree_id,
        false,
        TopologyHubAttach::LookupOnly,
        || Ok(Arc::clone(&store)),
        None,
        |_| async { unreachable!("a child never bootstraps") },
    )
    .await
    .err()
    .expect("a child cannot bring up an absent tree");
    assert!(error.message().contains("not in the store"), "{error:?}");
    let record = store.custody_port().custody(&tree_id).unwrap().unwrap();
    assert_eq!((record.fence, record.released), (2, true));
}

/// A hub-local attached tree with one live child turn held at a barrier.
struct LiveChildTree {
    runtime: Arc<ProductTopologyRuntime>,
    child: String,
    entered: Arc<tokio::sync::Notify>,
    finish: Arc<tokio::sync::Notify>,
}

async fn tree_with_a_live_child(
    hub: &TopologyHub,
    tree_id: &str,
    root: &Path,
    store: &Arc<dyn TreeStore>,
) -> LiveChildTree {
    let runtime = hub
        .resolve(
            tree_id,
            true,
            TopologyHubAttach::AttachRoot,
            || Ok(Arc::clone(store)),
            None,
            |_| std::future::ready(Ok(bootstrap(tree_id, root.to_path_buf()))),
        )
        .await
        .unwrap();
    let child = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(child.clone(), Box::new(barrier_child(&entered, &finish)))
            .await
            .is_ok()
    );
    LiveChildTree {
        runtime,
        child,
        entered,
        finish,
    }
}

async fn custody_released(store: &Arc<dyn TreeStore>, tree_id: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !store
            .custody_port()
            .custody(tree_id)
            .unwrap()
            .is_some_and(|record| record.released)
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the tree's custody was released");
}

/// The host's shutdown of a session (quit, a headless exit, a failed open,
/// and every switch but a rebind's hand-off) gives back the last root
/// attachment as a shutdown: the hub entry goes at once and the joined
/// shutdown retires the live child, though the tree was not dormant.
#[tokio::test]
async fn a_shutdown_release_retires_live_children_and_ends_the_hub() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let hub = TopologyHub::new();
    let LiveChildTree {
        runtime,
        child,
        entered,
        finish,
    } = tree_with_a_live_child(&hub, &tree_id, root.path(), &store).await;

    let released = hub
        .release_root_lease(&tree_id, RootRelease::Shutdown)
        .await
        .unwrap()
        .expect("the last attachment's shutdown hands the runtime back");
    assert!(hub.lookup(&tree_id).is_none(), "the hub entry goes first");
    let (shut_down, ()) = tokio::join!(shutdown_runtime(released), async {
        entered.notified().await;
        finish.notify_one();
    });
    shut_down.unwrap();
    assert!(
        !runtime.live.lock().await.contains_key(&child),
        "the live child was retired"
    );
    drop(runtime);
    custody_released(&store, &tree_id).await;
}

/// The host's quit ends every tree a rebind's hand-off left in custody: the
/// detached tree's live child is retired and its custody released, while a
/// tree a root session still holds is left to that session's release, and a
/// tree no hand-off left is left to whoever brought it up.
#[tokio::test]
async fn the_hosts_quit_ends_the_trees_a_hand_off_left_in_custody() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let store = memory_store();
    let hub = TopologyHub::new();
    let LiveChildTree {
        runtime,
        child,
        entered,
        finish,
    } = tree_with_a_live_child(&hub, &tree_id, root.path(), &store).await;
    assert!(
        hub.release_root_lease(&tree_id, RootRelease::Detach)
            .await
            .unwrap()
            .is_none(),
        "a hand-off keeps a tree that is not dormant"
    );
    assert!(hub.lookup(&tree_id).is_some());
    let attached_id = unique_tree_id();
    let attached = hub
        .resolve(
            &attached_id,
            true,
            TopologyHubAttach::AttachRoot,
            memory_store_ok,
            None,
            |_| std::future::ready(Ok(bootstrap(&attached_id, root.path().to_path_buf()))),
        )
        .await
        .unwrap();

    let unattached_id = unique_tree_id();
    let unattached = hub
        .insert_root(
            &unattached_id,
            bootstrap(&unattached_id, root.path().to_path_buf()),
            memory_store(),
            Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
            None,
        )
        .await
        .unwrap();

    let (drained, ()) = tokio::join!(hub.shut_down_handed_off(), async {
        entered.notified().await;
        finish.notify_one();
    });
    drained.unwrap();
    assert!(hub.lookup(&tree_id).is_none(), "the detached tree ended");
    assert!(
        !runtime.live.lock().await.contains_key(&child),
        "its live child was retired"
    );
    drop(runtime);
    custody_released(&store, &tree_id).await;

    assert!(
        hub.lookup(&attached_id).is_some(),
        "an attached tree ends with its session's release"
    );
    assert!(
        hub.lookup(&unattached_id).is_some(),
        "a tree no hand-off left is not the quit's to end"
    );
    drop(unattached);
    shutdown_runtime(hub.evict(&unattached_id, true).unwrap())
        .await
        .unwrap();
    drop(attached);
    let released = hub
        .release_root_lease(&attached_id, RootRelease::Shutdown)
        .await
        .unwrap()
        .unwrap();
    shutdown_runtime(released).await.unwrap();
}

fn memory_store_ok() -> TreeRuntimeResult<Arc<dyn TreeStore>> {
    Ok(memory_store())
}

/// A starting slot whose owner never finishes it (a startup owner cancelled
/// before it cleared the slot) keeps the tree from going dormant: after a
/// hand-off no dormancy wake ends the tree, and only the host's quit does.
#[tokio::test(start_paused = true)]
async fn an_abandoned_startup_slot_keeps_a_detached_tree_until_the_hosts_quit() {
    let tree_id = unique_tree_id();
    let root = tempfile::tempdir().unwrap();
    let hub = TopologyHub::new();
    let runtime = hub
        .resolve(
            &tree_id,
            true,
            TopologyHubAttach::AttachRoot,
            memory_store_ok,
            None,
            |_| std::future::ready(Ok(bootstrap(&tree_id, root.path().to_path_buf()))),
        )
        .await
        .unwrap();
    let child = runtime
        .mutate_then_emit(false, |tree| {
            tree.spawn_agent(
                "root",
                &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                None,
            )
            .map(|spawned| spawned.agent_id)
            .map_err(|error| error.message)
        })
        .await
        .unwrap();
    drop(runtime.reserve_startup(&child).await.unwrap());
    assert!(
        hub.release_root_lease(&tree_id, RootRelease::Detach)
            .await
            .unwrap()
            .is_none()
    );
    runtime.note_quiet();
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(
        !runtime.is_dormant().await,
        "the starting slot is in flight"
    );
    assert!(hub.lookup(&tree_id).is_some(), "no dormancy wake ends it");

    let _ = hub.shut_down_handed_off().await;
    assert!(hub.lookup(&tree_id).is_none(), "the host's quit ends it");
}

/// The custody-attach scan runs once per custody take: the first root
/// attach rejoins and the first open starts the recovery pass; later
/// attaches and opens of the same custody take do neither, and a new
/// custody take owes the scan again.
#[test]
fn the_custody_attach_scan_runs_once_per_custody_take() {
    let root = tempfile::tempdir().unwrap();
    let runtime = |name: &str| {
        ProductTopologyRuntime::new(
            bootstrap(name, root.path().to_path_buf()),
            memory_store(),
            Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
            None,
        )
    };
    let first = runtime("attach-scan");
    assert!(first.begin_attach_scan(), "the first root attach rejoins");
    assert!(!first.begin_attach_scan(), "a later attach does not");
    assert!(first.finish_attach_scan(), "the first open starts the pass");
    assert!(!first.finish_attach_scan(), "a later open does not");
    assert!(!first.begin_attach_scan());
    let unattached = runtime("attach-scan-open");
    assert!(
        unattached.finish_attach_scan(),
        "an open whose attach did not begin the scan still starts its pass"
    );
    assert!(!unattached.begin_attach_scan());
    assert!(runtime("attach-scan-again").begin_attach_scan());
}

/// A turn waiter whose turn a retirement already under way ended waits for
/// that retirement to publish before it folds the turn's end, so the
/// release page is always folded first. With no retirement of that turn
/// under way it waits for nothing, and it never starts one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_turn_waiter_joins_the_release_already_under_way_and_starts_none() {
    let root = tempfile::tempdir().unwrap();
    let runtime = ProductTopologyRuntime::new(
        bootstrap("join-release", root.path().to_path_buf()),
        memory_store(),
        Arc::new(crate::workspace::occupancy_vcs::fake::FakeVcs::new()),
        None,
    );
    let id = runtime
        .mutate_then_emit(false, |tree| {
            Ok(tree
                .spawn_agent(
                    "root",
                    &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
                    None,
                )
                .unwrap()
                .agent_id)
        })
        .await
        .unwrap();
    let turn: TurnId = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let other: TurnId = "00000000-0000-0000-0000-000000000002".parse().unwrap();
    let entered = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    assert!(
        runtime
            .try_occupy_live(
                id.clone(),
                Box::new(BarrierChild {
                    panic_on_release: false,
                    failure: None,
                    turn,
                    entered: entered.clone(),
                    finish: finish.clone()
                })
            )
            .await
            .is_ok()
    );
    let bound = Duration::from_secs(5);
    tokio::time::timeout(bound, join_release_in_flight(&runtime.live, &id, turn))
        .await
        .expect("a waiter waited with no release under way");
    assert!(
        runtime.live.lock().await.get(&id).is_some(),
        "the join started a retirement"
    );
    let retired = runtime
        .begin_cancel_live_many(std::slice::from_ref(&id))
        .await;
    entered.notified().await;
    tokio::time::timeout(bound, join_release_in_flight(&runtime.live, &id, other))
        .await
        .expect("a waiter waited for another turn's release");
    let joined = tokio::spawn({
        let (live, id) = (Arc::clone(&runtime.live), id.clone());
        async move { join_release_in_flight(&live, &id, turn).await }
    });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !joined.is_finished(),
        "the waiter did not wait for the release under way"
    );
    finish.notify_one();
    tokio::time::timeout(bound, joined)
        .await
        .expect("the waiter did not resume once the release published")
        .unwrap();
    assert!(retired.await.is_clean());
}
