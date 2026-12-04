use crate::hosted::runtime::test_kit::BlockOn as _;
use std::sync::Arc;

use super::ProductStateRoots;

#[test]
fn local_stop_stays_pending_behind_the_live_reconciliation_barrier() {
    use plakous::runner::{ConfiguredRunner, RunnerRegistry, WorkspaceCatalog};
    let home = tempfile::tempdir().unwrap();
    let product = home.path().join("product");
    let workspace = home.path().join("workspace");
    std::fs::create_dir(&product).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    let registry = RunnerRegistry::default();
    registry.configure(ConfiguredRunner {
        runner_id: "local".into(),
        names: vec!["local".into()],
    });
    let roots = ProductStateRoots::with_doubles(product.clone(), home.path().join("state"))
        .with_runner_readiness(registry.clone(), "local");
    assert!(roots.runner_pending());
    let catalog = Arc::new(WorkspaceCatalog::local(Some(&workspace), &[], &product).unwrap());
    registry.ready_local(catalog, 0).unwrap();
    assert!(!roots.runner_pending());
    registry.begin_reconcile("local", 1);
    assert_eq!(
        registry.rows()[0].checked_at,
        Some(0),
        "an in-progress barrier is not a completed probe"
    );
    assert!(
        roots.runner_pending(),
        "transport availability cannot imply recorded-stop completion"
    );
}

#[tokio::test]
async fn unavailable_child_placement_keeps_stop_pending_without_falling_back() {
    use crate::hosted::agent_tree::{InterruptCause, NodePlacement, ProductAgentTree};
    use crate::orchestration::protocol::{SpawnAgentRequest, WriterMode};
    use plakous::runner::{ConfiguredRunner, RunnerRegistry, WorkspaceCatalog};

    let home = tempfile::tempdir().unwrap();
    let workspace = home.path().join("workspace");
    let product = home.path().join("product");
    std::fs::create_dir(&workspace).unwrap();
    std::fs::create_dir(&product).unwrap();
    let registry = RunnerRegistry::default();
    for id in ["local", "peer"] {
        registry.configure(ConfiguredRunner {
            runner_id: id.into(),
            names: vec![id.into()],
        });
    }
    registry
        .ready_local(
            Arc::new(WorkspaceCatalog::local(Some(&workspace), &[], &product).unwrap()),
            0,
        )
        .unwrap();
    let mut roots = ProductStateRoots::with_doubles(product, home.path().join("state"))
        .with_runner_readiness(registry.clone(), "local");
    roots.daemon_client = Some(bound_daemon(&workspace).await);
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        "cross-stop",
        "root",
        "owner",
        workspace,
        "tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    tree.place_genesis_root(NodePlacement {
        runner_id: Some("peer".into()),
        ..NodePlacement::default()
    })
    .unwrap();
    let child = tree
        .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap();
    tree.place_genesis_root(NodePlacement::default()).unwrap();
    tree.bind_session_locator(&child.agent_id, "must-not-use-the-root-client")
        .unwrap();
    tree.set_active_turn(&child.agent_id, true).unwrap();
    tree.interrupt_running_descendants_for(InterruptCause::Stopped)
        .unwrap();
    let store = roots.tree_store().unwrap();
    tree.acknowledge_revision(store.save_in_custody(&tree).unwrap());
    assert!(!roots.runner_pending());
    assert!(roots.tree_runner_stop_pending("cross-stop"));
    assert!(!registry.needs_connection("peer"));
    roots
        .finish_child_process_stops("cross-stop")
        .await
        .unwrap();
    assert!(roots.tree_runner_stop_pending("cross-stop"));
    assert!(registry.needs_connection("peer"));
    assert_eq!(
        store
            .load("cross-stop")
            .unwrap()
            .unwrap()
            .rows()
            .recorded_process_stops()
            .len(),
        1
    );
    roots.daemon_client.as_ref().unwrap().disconnect();
}

#[tokio::test]
async fn child_process_stop_collects_every_failure_instead_of_stopping_at_the_first() {
    use crate::hosted::agent_tree::{InterruptCause, ProductAgentTree};
    use crate::orchestration::protocol::{SpawnAgentRequest, WriterMode};
    let home = tempfile::tempdir().unwrap();
    let mut roots = ProductStateRoots::with_doubles(home.path().into(), home.path().join("state"));
    roots.daemon_client = Some(bound_daemon(home.path()).await);
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        "stop-failures",
        "root",
        "owner",
        home.path().into(),
        "tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    for locator in ["invalid-one", "invalid-two"] {
        let child = tree
            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
            .unwrap();
        tree.bind_session_locator(&child.agent_id, locator).unwrap();
        tree.set_active_turn(&child.agent_id, true).unwrap();
    }
    tree.interrupt_running_descendants_for(InterruptCause::Stopped)
        .unwrap();
    assert_eq!(tree.recorded_process_stops().len(), 2);
    let published = roots.tree_store().unwrap().save_in_custody(&tree).unwrap();
    tree.acknowledge_revision(published);
    let failure = roots
        .finish_child_process_stops("stop-failures")
        .await
        .unwrap_err();
    assert_eq!(failure.message().split("; ").count(), 2, "{failure}");
    roots.daemon_client.as_ref().unwrap().disconnect();
}

async fn bound_daemon(workspace: &std::path::Path) -> plakous::runner::RunnerClient {
    use plakous::runner::protocol::{Bind, VersionTriple};
    use plakous::runner::{ClientWindows, RunnerClient, RunnerIdentity, RunnerService};
    use plakous::tools::{
        ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
    };
    let version = VersionTriple::current("stop-failures", "debug");
    let environment = ExecutionEnvironment::host(
        ExecutionEnvironmentScope::Run(uuid::Uuid::new_v4().try_into().unwrap()),
        workspace,
        ".",
        ExecutionEnvironmentConfig::default(),
    )
    .unwrap();
    let service = RunnerService::new(
        environment,
        RunnerIdentity {
            runner_id: RunnerId::new("stop-failures").unwrap(),
            version: version.clone(),
            boot_id: "boot".into(),
            binary_id: None,
        },
    )
    .unwrap();
    let (host, runner) = tokio::io::duplex(65536);
    tokio::spawn(async move { service.serve_connection(runner).await });
    RunnerClient::connect(
        host,
        Bind {
            host_id: "home".into(),
            host_instance: "instance".into(),
            version,
            inspect: false,
        },
        ClientWindows::default(),
    )
    .await
    .unwrap()
    .0
}

#[tokio::test]
async fn a_process_stop_skips_only_the_child_line_owned_by_recovery() {
    use crate::hosted::agent_tree::{InterruptCause, ProductAgentTree};
    use crate::orchestration::protocol::{SpawnAgentRequest, WriterMode};
    let home = tempfile::tempdir().unwrap();
    let mut roots = ProductStateRoots::with_doubles(home.path().into(), home.path().join("state"));
    roots.daemon_client = Some(bound_daemon(home.path()).await);
    let tree_id = uuid::Uuid::new_v4().to_string();
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        &tree_id,
        "root",
        "owner",
        home.path().into(),
        "tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut ids = Vec::new();
    for locator in ["invalid-one", "invalid-two"] {
        let child = tree
            .spawn_agent("root", &SpawnAgentRequest::test_review(), None)
            .unwrap();
        tree.bind_session_locator(&child.agent_id, locator).unwrap();
        tree.set_active_turn(&child.agent_id, true).unwrap();
        ids.push(child.agent_id);
    }
    tree.interrupt_running_descendants_for(InterruptCause::Stopped)
        .unwrap();
    let published = roots.tree_store().unwrap().save_in_custody(&tree).unwrap();
    tree.acknowledge_revision(published);
    let runtime = crate::hosted::topology_runtime::insert_root_with(
        tree_id.clone(),
        tree,
        roots.tree_store().unwrap(),
        None,
    )
    .await
    .unwrap();
    let (advanced, _) = runtime
        .driver()
        .mutate_borrowed_for_test(|tree| {
            tree.advance_session_locator(&ids[0], "recovery-advanced-locator")
        })
        .await
        .unwrap();
    advanced.unwrap();
    let claim = runtime.claim_recovery(&ids[0]).unwrap();
    let (release, waiting) = tokio::sync::oneshot::channel();
    assert!(
        runtime.track_recovery(runtime.driver().tasks().spawn(async move {
            let _claim = claim;
            let _ = waiting.await;
        }))
    );
    let failure = roots
        .finish_child_process_stops(&tree_id)
        .await
        .unwrap_err();
    assert_eq!(failure.message().split("; ").count(), 2, "{failure}");
    assert_eq!(
        failure
            .message()
            .matches("child recovery still owns")
            .count(),
        1,
        "{failure}"
    );
    release.send(()).unwrap();
    crate::hosted::topology_runtime::force_release(&tree_id).await;
    roots.daemon_client.as_ref().unwrap().disconnect();
}

/// Makes `sessions` the process's shared runtime service of `roots`, so a
/// test controls its retention bounds.
pub(crate) fn seed_runtime_sessions(
    roots: &ProductStateRoots,
    sessions: Arc<plakous::sessions::AgentSessions>,
) {
    *roots.runtime_sessions.lock().unwrap() = Some(sessions);
}

#[derive(Default)]
struct PausedTreeStore {
    inner: crate::hosted::agent_tree::MemoryTreeStore,
    full: std::sync::atomic::AtomicBool,
    waiting: std::sync::atomic::AtomicBool,
    recovered: std::sync::atomic::AtomicUsize,
}

impl crate::hosted::agent_tree::TreeStore for PausedTreeStore {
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
        tree: &crate::hosted::agent_tree::ProductAgentTree,
        claim: &crate::hosted::agent_tree::CustodyClaim,
    ) -> Result<crate::hosted::agent_tree::Revision, crate::hosted::agent_tree::TreeStoreError>
    {
        if self.full.load(std::sync::atomic::Ordering::Acquire) {
            self.waiting
                .store(true, std::sync::atomic::Ordering::Release);
            return Err(crate::hosted::agent_tree::TreeStoreError::storage_full());
        }
        self.inner.save(tree, claim)
    }
    fn storage_unavailable(&self) -> bool {
        self.waiting.load(std::sync::atomic::Ordering::Acquire)
    }
    fn recover_storage(&self) -> Result<(), crate::hosted::agent_tree::TreeStoreError> {
        if self.full.load(std::sync::atomic::Ordering::Acquire) {
            return Err(crate::hosted::agent_tree::TreeStoreError::storage_full());
        }
        self.recovered
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        self.waiting
            .store(false, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn custody_port(&self) -> &dyn crate::hosted::agent_tree::TreeCustody {
        self.inner.custody_port()
    }
}

#[tokio::test]
async fn next_root_prompt_retries_the_paused_tree_store_without_an_incidental_tree_mutation() {
    use crate::hosted::agent_tree::TreeStore as _;
    use std::sync::atomic::Ordering;
    let home = tempfile::tempdir().unwrap();
    let roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"));
    let store = Arc::new(PausedTreeStore::default());
    *roots.tree_store.lock().unwrap() = Some(store.clone());
    let sessions = roots.runtime_sessions().unwrap();
    let controller = plakous_offline_crash_harness::BoundaryController::quiet_from_evidence_path(
        plakous_offline_crash_harness::protocol::CrashBoundary::None,
        home.path().join("evidence.jsonl"),
    )
    .unwrap();
    let binding = plakous_offline_crash_harness::runtime_binding(home.path(), controller).unwrap();
    let plakous::sessions::CreateSessionOutcome::Created { session, .. } = sessions
        .create(plakous::sessions::CreateSessionRequest::new(
            plakous::sessions::SessionOperationId::new("create:paused-tree-admission").unwrap(),
            binding,
        ))
        .await
        .unwrap()
    else {
        panic!("created root")
    };
    let tree = crate::hosted::agent_tree::ProductAgentTree::bootstrap_root_for_test_with(
        Arc::new(crate::hosted::occupancy_vcs::fake::FakeVcs::new()),
        "paused-tree",
        "root",
        "owner",
        home.path().to_path_buf(),
        "tuple",
        crate::orchestration::protocol::WriterMode::SingleLease,
    )
    .unwrap();
    store.full.store(true, Ordering::Release);
    assert!(store.save_in_custody(&tree).is_err());
    store.full.store(false, Ordering::Release);
    assert!(session.agent().storage_unavailable());
    let submission = session
        .agent()
        .start(
            plakous::agent::CommandId::new("root:after-space-freed").unwrap(),
            "complete after space is freed",
        )
        .await
        .unwrap();
    let result = submission.result().unwrap().clone().result().await.unwrap();
    assert!(matches!(
        result.outcome(),
        plakous::agent::TurnResultOutcome::Completed(_)
    ));
    assert_eq!(store.recovered.load(Ordering::Acquire), 1);
    assert!(
        store.ids().unwrap().is_empty(),
        "no incidental tree save cleared the debt"
    );
    session.agent().shutdown().await.unwrap();
}

struct LowStorage;

impl crate::hosted::runtime::fault_store::StoreFaults for LowStorage {
    fn storage_admission(&self) -> Option<crate::hosted::session_store::StorageAdmission> {
        Some(crate::hosted::session_store::StorageAdmission::Refused(
            "product volume: 0 MiB free".into(),
        ))
    }

    fn before(
        &self,
        _: crate::hosted::runtime::fault_store::StoreCall,
        _: Option<&crate::hosted::sessions::SessionRecord>,
    ) -> Result<(), String> {
        Err("capacity refusal must precede store access".into())
    }
}

#[test]
fn low_storage_refuses_spawn_before_template_or_store_access() {
    let mut parent = crate::hosted::agent::tests::openrouter_test_parent();
    parent.state_roots.session_records =
        Arc::new(crate::hosted::runtime::fault_store::FaultStore::new(
            parent.state_roots.session_records(),
            LowStorage,
        ));
    let binder = crate::hosted::agent::children::ProductChildSessionBinder {
        parent: crate::hosted::agent::SpawnParent::Api(parent),
    };
    let refusal = binder
        .admit_spawn(
            "root",
            &crate::orchestration::protocol::SpawnAgentRequest::test_review(),
        )
        .unwrap_err();
    assert_eq!(
        refusal.code,
        crate::orchestration::protocol::TopologyErrorCode::StorageLow
    );
    assert!(refusal.message.contains("do not delete files or retry"));
    assert!(!refusal.message.contains("0 MiB"));
}

#[test]
fn an_upgrade_hold_refuses_spawn_before_anything_is_minted() {
    let hold = crate::hosted::runtime::AdmissionHold::default();
    let mut parent = crate::hosted::agent::tests::openrouter_test_parent();
    parent.state_roots = parent.state_roots.clone().with_admission_hold(hold.clone());
    let binder = crate::hosted::agent::children::ProductChildSessionBinder {
        parent: crate::hosted::agent::SpawnParent::Api(parent),
    };
    let request = crate::orchestration::protocol::SpawnAgentRequest::test_review();
    hold.hold();
    let refusal = binder.admit_spawn("root", &request).unwrap_err();
    assert_eq!(
        refusal.code,
        crate::orchestration::protocol::TopologyErrorCode::Capacity
    );
    assert!(refusal.message.contains("planned upgrade"));
    hold.release();
    if let Err(refusal) = binder.admit_spawn("root", &request) {
        assert!(!refusal.message.contains("planned upgrade"), "{refusal:?}");
    }
}

struct UnreadableRoster;

impl super::RosterSource for UnreadableRoster {
    fn roster(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: Option<&crate::hosted::sessions::RootProfile>,
    ) -> crate::hosted::CliResult<crate::hosted::orchestration::RosterInput> {
        Err(crate::hosted::CliFailure::new("named config error"))
    }

    fn account_name(&self, _: plakous::subscriptions::NativeProvider) -> &'static str {
        "codex"
    }

    fn topology_admitted(&self) -> crate::hosted::CliResult<bool> {
        Err(crate::hosted::CliFailure::new("named config error"))
    }
}

#[test]
fn unreadable_roster_refuses_fresh_genesis_without_publishing_a_tree() {
    let home = tempfile::tempdir().unwrap();
    let mut roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"));
    roots.roster_source = Arc::new(UnreadableRoster);
    let tree_id = uuid::Uuid::new_v4().to_string();
    let parent = crate::hosted::agent::SpawnParent::Api(crate::hosted::agent::ApiTopologyParent {
        root_profile: None,
        prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
        created_output_bound: None,
        workspace_root: home.path().to_path_buf(),
        cwd: home.path().to_path_buf(),
        plan_state_authority: tree_id.clone(),
        composition: crate::hosted::binding::CompositionSelection::Direct,
        topology_tree_id: None,
        topology_caller_id: None,
        state_roots: roots.clone(),
        model: "offline-model".into(),
        effort: None,
        target: crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::ResolvedProtocol::Chat,
            account: "openrouter".parse().unwrap(),
        },
        scheduled_compaction: true,
        max_model_rounds: 8,
        topology_enabled: true,
        continue_after_loss: false,
        product_home: Some(home.path().to_path_buf()),
        tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
    });
    let mut attached = None;
    let result = crate::hosted::agent::build::topology_extensions_if_enabled(
        &parent,
        "offline-model",
        crate::hosted::topology_runtime::TopologyHubAttach::AttachRoot,
        false,
        &mut attached,
    );
    assert!(
        result
            .block()
            .err()
            .is_some_and(|error| error.message() == "named config error")
    );
    assert!(!roots.tree_store().unwrap().exists(&tree_id).unwrap());
}

fn stored_tree_facts(
    store: &dyn crate::hosted::agent_tree::TreeStore,
    tree_id: &str,
) -> (u64, u64, crate::hosted::agent_tree::TreeAdmissionState) {
    // The reopen law is deterministic, so equal facts mean equal stored rows.
    let tree =
        crate::hosted::agent_tree::ProductAgentTree::reopen(store.load(tree_id).unwrap().unwrap());
    (tree.revision, tree.host_generation, tree.state)
}

/// An exact-reopen verification compiles a persisted tree's tools over a
/// detached copy: the stored rows are untouched, no hub is attached and no
/// root lease is claimed.
#[test]
fn inspecting_a_persisted_tree_compiles_its_tools_without_attaching_or_saving() {
    let home = tempfile::tempdir().unwrap();
    let roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"));
    let tree_id = uuid::Uuid::new_v4().to_string();
    let store = roots.tree_store().unwrap();
    let _published = store
        .save_in_custody(&crate::hosted::topology_runtime::test_support::bootstrap(
            &tree_id,
            home.path().to_path_buf(),
        ))
        .unwrap();
    let before = stored_tree_facts(store.as_ref(), &tree_id);
    let parent = crate::hosted::agent::SpawnParent::Api(crate::hosted::agent::ApiTopologyParent {
        root_profile: None,
        prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
        created_output_bound: None,
        workspace_root: home.path().to_path_buf(),
        cwd: home.path().to_path_buf(),
        plan_state_authority: tree_id.clone(),
        composition: crate::hosted::binding::CompositionSelection::Direct,
        topology_tree_id: None,
        topology_caller_id: None,
        state_roots: roots.clone(),
        model: "offline-model".into(),
        effort: None,
        target: crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::ResolvedProtocol::Chat,
            account: "openrouter".parse().unwrap(),
        },
        scheduled_compaction: true,
        max_model_rounds: 8,
        topology_enabled: true,
        continue_after_loss: false,
        product_home: Some(home.path().to_path_buf()),
        tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
    });
    for _ in 0..2 {
        let mut owner = None;
        let extensions = crate::hosted::agent::build::topology_extensions_if_enabled(
            &parent,
            "offline-model",
            crate::hosted::topology_runtime::TopologyHubAttach::Inspect,
            true,
            &mut owner,
        )
        .block()
        .unwrap();
        assert!(!extensions.is_empty(), "the tree's tools compile");
        assert_eq!(owner, None, "no root lease is claimed");
        assert!(crate::hosted::topology_runtime::lookup(&tree_id).is_none());
        assert_eq!(stored_tree_facts(store.as_ref(), &tree_id), before);
    }
    // A tree this process holds is copied too: the live runtime is neither
    // replaced nor moved.
    let live = crate::hosted::runtime::test_kit::install_idle_topology_hub(&tree_id, home.path());
    let live_facts = || {
        live.read(|tree| (tree.revision, tree.host_generation, tree.state))
            .unwrap()
    };
    let before = live_facts();
    let extensions = crate::hosted::agent::build::topology_extensions_if_enabled(
        &parent,
        "offline-model",
        crate::hosted::topology_runtime::TopologyHubAttach::Inspect,
        true,
        &mut None,
    )
    .block()
    .unwrap();
    assert!(!extensions.is_empty());
    assert_eq!(live_facts(), before);
    assert!(Arc::ptr_eq(
        &crate::hosted::topology_runtime::lookup(&tree_id).unwrap(),
        &live
    ));
}

#[test]
fn reopen_pin_is_exact_engine_scoped_and_cleared_for_new_children() {
    use plakous::tools::SidecarLocator;
    struct Current(std::path::PathBuf);
    impl SidecarLocator for Current {
        fn javascript_host(&self) -> Result<std::path::PathBuf, String> {
            Ok(self.0.clone())
        }
        fn python_host(&self) -> Result<std::path::PathBuf, String> {
            Ok(self.0.clone())
        }
    }
    let home = tempfile::tempdir().unwrap();
    let historical = home.path().join("historical");
    let current = home.path().join("current");
    std::fs::write(&historical, b"identical bytes").unwrap();
    std::fs::copy(&historical, &current).unwrap();
    let historical = historical.canonicalize().unwrap();
    let current = current.canonicalize().unwrap();
    let mut roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"));
    roots.sidecars = Arc::new(Current(current.clone()));
    roots.reopen_sidecars = Some(Arc::new(super::RecordedSidecar {
        artifact: Some(
            plakous::agent::LocalCompositionEngineArtifact::quickjs_worker_v1(&historical).unwrap(),
        ),
    }));
    assert_eq!(roots.sidecars().javascript_host().unwrap(), historical);
    assert!(roots.sidecars().python_host().is_err());
    assert_eq!(
        roots
            .clone()
            .without_reopen_artifact()
            .sidecars()
            .javascript_host()
            .unwrap(),
        current
    );
    std::fs::write(&historical, b"changed").unwrap();
    assert!(roots.sidecars().javascript_host().is_err());
    std::fs::remove_file(&historical).unwrap();
    assert!(roots.sidecars().javascript_host().is_err());
}

/// The roots open the topology store on the
/// first ask and hand that same handle to every attach after it — on
/// every clone of the roots, since the cache is shared.
#[test]
fn the_tree_store_is_opened_once_and_shared() {
    let home = tempfile::tempdir().unwrap();
    let roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"));
    let first = roots.tree_store().unwrap();
    let second = roots.tree_store().unwrap();
    let third = roots.clone().tree_store().unwrap();
    assert!(Arc::ptr_eq(&first, &second));
    assert!(Arc::ptr_eq(&first, &third));
}

/// The other half of fix 6, and the tree crate's own contract rather than
/// a test name cited from here: an attach the hub can already answer asks
/// the roots for no store at all.
#[tokio::test]
async fn a_hub_hit_asks_the_roots_for_no_store() {
    let home = tempfile::tempdir().unwrap();
    crate::hosted::topology_runtime::test_support::hub_hit_opens_no_store(
        home.path().to_path_buf(),
    )
    .await;
}

/// The tree a root attaches runs its children's work in its own task set,
/// not the root session's: the session's close leaves it, and the tree's
/// last root lease joins it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_root_attach_keeps_the_trees_tasks_apart_from_the_session() {
    let home = tempfile::tempdir().unwrap();
    let session = crate::hosted::TaskSet::new();
    let roots =
        ProductStateRoots::with_doubles(home.path().to_path_buf(), home.path().join("state"))
            .with_session_tasks(session.clone());
    let tree_id = uuid::Uuid::new_v4().to_string();
    let _published = roots
        .tree_store()
        .unwrap()
        .save_in_custody(&crate::hosted::topology_runtime::test_support::bootstrap(
            &tree_id,
            home.path().to_path_buf(),
        ))
        .unwrap();
    let parent = crate::hosted::agent::SpawnParent::Api(crate::hosted::agent::ApiTopologyParent {
        root_profile: None,
        prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
        created_output_bound: None,
        workspace_root: home.path().to_path_buf(),
        cwd: home.path().to_path_buf(),
        plan_state_authority: tree_id.clone(),
        composition: crate::hosted::binding::CompositionSelection::Direct,
        topology_tree_id: None,
        topology_caller_id: None,
        state_roots: roots,
        model: "offline-model".into(),
        effort: None,
        target: crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::ResolvedProtocol::Chat,
            account: "openrouter".parse().unwrap(),
        },
        scheduled_compaction: true,
        max_model_rounds: 8,
        topology_enabled: true,
        continue_after_loss: false,
        product_home: Some(home.path().to_path_buf()),
        tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
    });
    let mut owner = None;
    crate::hosted::agent::build::topology_extensions_if_enabled(
        &parent,
        "offline-model",
        crate::hosted::topology_runtime::TopologyHubAttach::AttachRoot,
        true,
        &mut owner,
    )
    .await
    .unwrap();
    assert_eq!(owner.as_deref(), Some(tree_id.as_str()));
    let tree = crate::hosted::topology_runtime::lookup(&tree_id).unwrap();
    let child = tree.driver().tasks().spawn(std::future::pending::<()>());
    assert_eq!(session.len(), 0, "the tree's work is not the session's");

    assert!(session.close(std::time::Duration::from_secs(5)).await);
    tokio::task::yield_now().await;
    assert!(
        !child.is_finished(),
        "the session's close leaves the tree's work"
    );

    crate::hosted::topology_runtime::release_root_lease(&tree_id)
        .await
        .unwrap();
    let tree_tasks = tree.driver().tasks();
    assert!(tree_tasks.is_closed() && tree_tasks.is_empty());
    assert!(child.await.unwrap_err().is_cancelled());
}
