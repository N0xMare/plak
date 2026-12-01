//! Shared fixtures for the `runtime` unit tests.
use crate::hosted::runtime::test_kit::BlockOn as _;

use crate::hosted::runtime::test_kit::TestExtension;
type HostConfig = crate::hosted::runtime::HostConfig<TestExtension>;
type HostEvent = crate::hosted::surface_protocol::HostEvent<TestExtension>;
type Sender = crate::hosted::runtime::Sender<TestExtension>;
type UserAction = crate::hosted::surface_protocol::UserAction<TestExtension>;

use plakous::agent::ReasoningEffort;
use plakous::sessions::AgentSessions;
use plakous::subscriptions::NativeProvider;
use plakous_offline_crash_harness::protocol::CrashBoundary;
use plakous_offline_crash_harness::{
    BoundaryController, overflow_runtime_binding, runtime_binding,
};

use crate::hosted::CliFailure;
use crate::hosted::agent::{AttachedCodingSession, ProductStateRoots};
use crate::hosted::binding::CompositionSelection as ProductComposition;
use crate::hosted::binding::{
    OpenRouterRoutingSelection, ProtocolSelection, TargetSelection, WireBinding,
};
use crate::hosted::sessions::{self, SessionRecord};

use super::*;
use crate::hosted::runtime::rebind::*;
use crate::hosted::runtime::startup::*;

pub(super) struct TopologyApiCredentials;
struct NoInferenceSource(plakous::openai::StaticOpenAiKeySource);
impl
    plakous::api_key::ApiKeySource<
        plakous::openai::OpenAiApiKeyRequest<'_>,
        plakous::openai::CredentialAuthorityId,
    > for NoInferenceSource
{
    fn authority(&self) -> &plakous::openai::CredentialAuthorityId {
        self.0.authority()
    }
    fn api_key(
        &self,
        _: &plakous::openai::OpenAiApiKeyRequest<'_>,
        _: &plakous::openai::OpenAiKeyGeneration,
    ) -> Result<plakous::openai::ApiKey, plakous::api_key::ApiKeyError> {
        panic!("topology lifecycle must not request inference credentials")
    }
    fn generation_grant(
        &self,
        request: &dyn plakous::api_key::ApiKeyRequest,
    ) -> Result<plakous::openai::OpenAiKeyGeneration, plakous::api_key::ApiKeyError> {
        self.0.generation_grant(request)
    }
}
impl crate::hosted::platform::PlatformCredentials for TopologyApiCredentials {}

impl crate::hosted::platform::OpenAiCredentials for TopologyApiCredentials {
    fn openai(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::openai::OpenAiKeySource>> {
        use plakous::openai::*;
        Ok(Arc::new(NoInferenceSource(static_openai_api_key_source(
            ApiKey::new("synthetic-topology-lifecycle-key").unwrap(),
            CredentialReference::application("plak/openai").unwrap(),
            CredentialAuthorityId::new("offline/topology-lifecycle").unwrap(),
        ))))
    }
}
impl crate::hosted::platform::AnthropicCredentials for TopologyApiCredentials {
    fn anthropic(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::anthropic::AnthropicKeySource>> {
        Ok(Arc::new(plakous::api_key::StaticApiKeySource::for_key(
            plakous::api_key::ApiKey::new("synthetic-topology-lifecycle-key").unwrap(),
            plakous::api_key::CredentialProviderTag::AnthropicPlatform,
            plakous::anthropic::ANTHROPIC_PLATFORM_ORIGIN,
            None,
            (),
        )))
    }
}
impl crate::hosted::platform::XaiCredentials for TopologyApiCredentials {
    fn xai(
        &self,
        _account: &crate::hosted::account::AccountRef,
    ) -> CliResult<Arc<plakous::xai::XaiPlatformKeySource>> {
        Err(CliFailure::new("unselected provider"))
    }
}

pub(super) fn direct_transcript_lineage() -> &'static plakous::agent::ToolCallerLineageView {
    static DIRECT: std::sync::OnceLock<plakous::agent::ToolCallerLineageView> =
        std::sync::OnceLock::new();
    DIRECT.get_or_init(plakous::agent::ToolCallerLineageView::direct)
}

pub(super) fn empty_transcript_call() -> &'static plakous::agent::ToolCallObservation {
    static EMPTY: std::sync::OnceLock<plakous::agent::ToolCallObservation> =
        std::sync::OnceLock::new();
    EMPTY.get_or_init(|| {
        serde_json::from_value(serde_json::json!({
            "subject": null, "arguments_preview": "",
        }))
        .unwrap()
    })
}

pub(super) fn started_observation(
    arguments: &serde_json::Value,
) -> plakous::agent::ToolCallObservation {
    serde_json::from_value(serde_json::json!({
        "subject": null,
        "arguments_preview": serde_json::to_string_pretty(arguments).unwrap(),
    }))
    .expect("observation wire shape")
}

pub(super) fn nested_lineage(
    cell: &str,
    ordinal: u32,
    parent: plakous::model::CallId,
    child: plakous::model::CallId,
) -> plakous::agent::ToolCallerLineageView {
    let canonical =
        plakous::model::ToolCallerLineage::local_programmatic(7, 1, cell, ordinal, child, 1)
            .unwrap();
    plakous::agent::ToolCallerLineageView::from_lineage(&canonical, Some(parent))
}

pub(super) fn reasoning_block(
    location: plakous::model::OutputLocation,
    visibility: plakous::model::ReasoningVisibility,
) -> plakous::model::BlockStarted {
    plakous::model::BlockStarted::new(
        plakous::model::EntryId::try_from(uuid::Uuid::from_u128(0x0e01)).unwrap(),
        location,
        plakous::model::BlockStart::Reasoning {
            visibility,
            replay: None,
        },
    )
}

pub(super) fn pending_reasoning_block(
    location: plakous::model::OutputLocation,
) -> plakous::model::BlockStarted {
    plakous::model::BlockStarted::new(
        plakous::model::EntryId::try_from(uuid::Uuid::from_u128(0x0e02)).unwrap(),
        location,
        plakous::model::BlockStart::ReasoningPending { replay: None },
    )
}

pub(super) fn durable_authority_count(database: &std::path::Path, table: &str) -> i64 {
    if !database.exists() {
        return 0;
    }
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// Opens the fixture's shared runtime before its host worker takes ownership.
pub(super) fn use_short_crash_lease(roots: &ProductStateRoots) {
    let sessions = plakous::test_session_lease::with_test_session_lease_seconds(2, || {
        roots.runtime_sessions()
    })
    .unwrap();
    assert_eq!(sessions.lease_period_seconds(), 2);
}

/// Waits for a crashed actor's branch release or its existing lease to expire.
///
/// Even idle actor drop only requests the separate driver's shutdown. Panic
/// unwinding can end its executor before graceful lease release finishes. The
/// process is still alive, so an unreleased claim must expire normally.
pub(super) fn wait_out_crashed_lease(
    roots: &ProductStateRoots,
    locator: plakous::sessions::SessionLocator,
) {
    let connection = rusqlite::Connection::open_with_flags(
        roots.runtime_database(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let deadline = Instant::now()
        + Duration::from_secs(roots.runtime_sessions().unwrap().lease_period_seconds() + 2);
    while Instant::now() < deadline {
        let held: bool = connection
            .query_row(
                "SELECT active_owner IS NOT NULL FROM branches WHERE session_id=?1 AND branch_id=?2",
                rusqlite::params![locator.session_id().to_string(), locator.branch_id().to_string()],
                |row| row.get(0),
            )
            .unwrap();
        if !held {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn fresh_injected_attached_host(
    root: &std::path::Path,
) -> (HostConfig, Arc<ScriptedRuntimeFactory>) {
    fresh_injected_attached_host_for::<TestExtension>(root)
}

pub(super) fn fresh_injected_attached_host_for<P: plakous_host_protocol::ProtocolExtension>(
    root: &std::path::Path,
) -> (super::HostConfig<P>, Arc<ScriptedRuntimeFactory>) {
    let home = root.join("home");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        root.join("immediate-quit-evidence.jsonl"),
    )
    .unwrap();
    let target = runtime_binding(&workspace, controller.clone())
        .unwrap()
        .target_binding();
    let runtime_workspace = workspace.clone();
    let injection = Arc::new(ScriptedRuntimeFactory {
        runtime: Arc::new(move |_| {
            runtime_binding(&runtime_workspace, controller.clone())
                .map_err(|error| error.to_string())
        }),
        rebind_target: target,
        observe: Arc::new(|_, _| {}),
        child_runtime: None,
        profile_route: None,
        rebind_builds: std::sync::Mutex::new(Vec::new()),
    });
    let mut session = SessionRecord::new(workspace.clone());
    session.account = Some("codex".into());
    session.model = Some("offline-loopback-v1".into());
    session.effort = Some("medium".into());
    session.composition = crate::hosted::binding::CompositionSelection::JsPtc;
    (
        super::HostConfig {
            surface: test_kit::recording_surface(),
            auto_continue: true,
            resume_after_loss: ResumeAfterLoss::Hold,
            topology_admission: Some(Arc::new(|| Ok(true))),
            state_roots: ProductStateRoots::with_doubles(home.clone(), home.join("state")),
            home: SessionHome::new(home.join("sessions")),
            store: Arc::new(crate::hosted::session_store::MemoryStore::new()),
            topology_enabled: true,
            product_home: home.clone(),
            session,
            target: test_kit::registered_authority(NativeProvider::Codex),
            model_id: "offline-loopback-v1".into(),
            effort: Some(ReasoningEffort::Medium),
            effort_explicit: true,
            compaction_enabled: false,
            max_model_rounds: crate::hosted::agent::NATIVE_RUN_MAX_MODEL_ROUNDS,
            root_template: None,
            attached_one_shot: false,
            interactive: true,
            cwd: workspace,
            ready_catalog: plakous_host_protocol::views::ReadyCatalog::default(),
            resume_publication: None,
            runtime_factory: injection.clone(),
            ready_path: ReadyPathTiming::default(),
            seed_history: None,
            seed_line: None,
            source_releases: SourceReleases::default(),
            idle_release: None,
            lease_holder: None,
            continuation: None,
            event_renderer: None,
        },
        injection,
    )
}

pub(super) fn no_effort_openrouter_injected_host(root: &std::path::Path) -> HostConfig {
    let (mut config, _) = fresh_injected_attached_host(root);
    config.session.account = Some("openrouter".into());
    config.session.model = Some("vendor/model-v1".into());
    config.session.effort = None;
    config.session.composition = ProductComposition::Direct;
    config.session.target_selection = TargetSelection::OpenRouter {
        wire: WireBinding::resolve(ProtocolSelection::Messages),
        routing: OpenRouterRoutingSelection::GatewayManaged,
    };
    config.model_id = "vendor/model-v1".into();
    config.effort_explicit = false;
    config.ready_catalog = plakous_host_protocol::views::ReadyCatalog::new(vec![
        plakous_host_protocol::views::ProviderSection {
            account: "openrouter".into(),
            label: "OpenRouter".into(),
            ready: true,
            entries: vec![plakous_host_protocol::views::ModelEntry {
                id: "vendor/model-v1".into(),
                tag: "direct".into(),
                reasoning: false,
                effort_options: Vec::new(),
                extras: Vec::new(),
                unavailable_reason: None,
            }],
        },
    ]);
    config
}

pub(super) fn overflow_injected_attached_host(
    root: &std::path::Path,
    provider: NativeProvider,
) -> (HostConfig, Arc<ScriptedRuntimeFactory>) {
    let home = root.join("home");
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(home.join("sessions")).unwrap();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        root.join("overflow-inspect-evidence.jsonl"),
    )
    .unwrap();
    let target = overflow_runtime_binding(&workspace, controller.clone())
        .unwrap()
        .target_binding();
    let runtime_workspace = workspace.clone();
    let injection = Arc::new(ScriptedRuntimeFactory {
        // Every role gets the ordinary overflow binding. The harness has no
        // compaction binding that is exact for a tools-carrying source at
        // this ceiling, so a `/compact` driven through this fixture is
        // refused at runtime admission rather than reaching the ladder. Tests
        // here assert that the compact is attempted; the exhausted-ladder
        // wording is pinned by the presentation unit assertions and by the
        // agent-level refusal test.
        runtime: Arc::new(move |_| {
            overflow_runtime_binding(&runtime_workspace, controller.clone())
                .map_err(|error| error.to_string())
        }),
        rebind_target: target,
        observe: Arc::new(|_, _| {}),
        child_runtime: None,
        profile_route: None,
        rebind_builds: std::sync::Mutex::new(Vec::new()),
    });
    let mut session = SessionRecord::new(workspace.clone());
    session.account = Some(
        match provider {
            NativeProvider::Xai => "grok",
            NativeProvider::Claude => "claude",
            _ => "codex",
        }
        .into(),
    );
    session.model = Some("offline-loopback-v1".into());
    session.effort = Some("medium".into());
    (
        HostConfig {
            surface: test_kit::recording_surface(),
            auto_continue: true,
            resume_after_loss: ResumeAfterLoss::Hold,
            topology_admission: Some(Arc::new(|| Ok(true))),
            state_roots: ProductStateRoots::with_doubles(home.clone(), home.join("state")),
            home: SessionHome::new(home.join("sessions")),
            store: Arc::new(crate::hosted::session_store::MemoryStore::new()),
            topology_enabled: true,
            product_home: home.clone(),
            session,
            target: test_kit::registered_authority(provider),
            model_id: "offline-loopback-v1".into(),
            effort: Some(ReasoningEffort::Medium),
            effort_explicit: true,
            compaction_enabled: true,
            max_model_rounds: crate::hosted::agent::NATIVE_RUN_MAX_MODEL_ROUNDS,
            root_template: None,
            attached_one_shot: false,
            interactive: true,
            cwd: workspace,
            ready_catalog: plakous_host_protocol::views::ReadyCatalog::default(),
            resume_publication: None,
            runtime_factory: injection.clone(),
            ready_path: ReadyPathTiming::default(),
            seed_history: None,
            seed_line: None,
            source_releases: SourceReleases::default(),
            idle_release: None,
            lease_holder: None,
            continuation: None,
            event_renderer: None,
        },
        injection,
    )
}

pub(super) fn send_attached_action(
    actions: &crate::hosted::surface_protocol::UserActionSender<TestExtension>,
    action: UserAction,
) {
    actions
        .send(action)
        .unwrap_or_else(|error| panic!("injected host action refused: {error:?}"));
}

pub(super) fn run_attached_actions(config: HostConfig, extra: Vec<UserAction>) -> Vec<HostEvent> {
    let (actions, events, worker) = spawn_host_worker(config).unwrap();
    for action in extra {
        send_attached_action(&actions, action);
    }
    send_attached_action(&actions, UserAction::Quit);
    worker.join().unwrap().unwrap();
    events.try_iter().collect()
}

pub(super) fn usage_statuses(events: &[HostEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            HostEvent::Usage(usage) => Some(usage.status.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn pending_tool(subject: &str, detail: &str) -> PendingToolInfo {
    PendingToolInfo {
        subject: subject.to_owned(),
        detail: detail.to_owned(),
    }
}

pub(super) fn host_config_with_tree_epoch_rebind_block(
    root: &std::path::Path,
) -> (HostConfig, String) {
    let (config, _) = fresh_injected_attached_host(root);
    let session_id = config.session.id.clone();
    test_kit::seed_reopened_tree_with_live_descendant(
        &config.topology_rows(),
        &session_id,
        &config.cwd,
    )
    .unwrap();
    assert!(tree_epoch_blocks_rebind(
        &config.topology_rows(),
        &config.session
    ));
    (config, session_id)
}

pub(super) fn memory_attached_stub() -> AttachedCodingSession {
    use plakous::sessions::SessionBackend;

    let sessions = Arc::new(
        AgentSessions::new(SessionBackend::memory().expect("memory backend lease clock"))
            .expect("in-memory runtime sessions should initialize"),
    );
    AttachedCodingSession::stub_for_host_tests(
        sessions,
        "00000000-0000-4000-8000-000000000101/00000000-0000-4000-8000-000000000102/00000000-0000-4000-8000-000000000103"
            .parse()
            .expect("stub locator"),
    )
}

pub(super) fn no_unsettled_rebind_requests(config: &HostConfig) -> bool {
    let intents = config.store.load_intents(&config.session.id).unwrap();
    let views = config
        .store
        .load_views(&config.session.id)
        .unwrap()
        .unwrap_or_else(sessions::projector::SessionViews::empty);
    !intents.workflow_requests.iter().any(|request| {
        matches!(request.kind, sessions::SessionWorkflowKind::Rebind(_))
            && views
                .state
                .workflows
                .get(&request.operation_id)
                .is_none_or(|workflow| workflow.settled.is_none())
    })
}

pub(super) fn finished_fork_tree(
    workspace: &std::path::Path,
    tree_id: &str,
) -> (
    crate::hosted::agent_tree::ProductAgentTree,
    Arc<crate::hosted::agent_tree::FakeVcs>,
    crate::hosted::agent_tree_protocol::CandidateId,
) {
    use crate::hosted::agent_tree_protocol::{
        SpawnAgentRequest, SpawnWorkspace, SubmitResultRequest, Tier, WriterMode,
    };
    let vcs = Arc::new(crate::hosted::agent_tree::FakeVcs::new());
    let mut tree = crate::hosted::agent_tree::ProductAgentTree::bootstrap_root_for_test_with(
        vcs.clone(),
        tree_id,
        "root",
        "owner",
        workspace.to_owned(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    let mut request =
        SpawnAgentRequest::test_named("implement", Tier::Mutate, "worker", "finish now");
    request.workspace = SpawnWorkspace::Fork;
    let child = tree.spawn_agent("root", &request, None).unwrap();
    tree.submit_result(
        &child.agent_id,
        &SubmitResultRequest {
            turn_token: tree.attempt(&child.agent_id).unwrap().turn_token,
            output_json: "{\"ok\":true}".into(),
        },
        None,
    )
    .unwrap();
    tree.record_turn_completed(&child.agent_id).unwrap();
    tree.settle_for_test();
    let candidate = tree
        .attempt(&child.agent_id)
        .unwrap()
        .candidate_id
        .clone()
        .unwrap();
    (tree, vcs, candidate)
}

pub(super) fn install_live_descendant_on_hub(tree_id: &str, workspace: &std::path::Path) {
    use crate::hosted::agent_tree::ProductAgentTree;
    use crate::hosted::agent_tree_protocol::{SpawnAgentRequest, WriterMode};

    if let Some(runtime) = crate::hosted::topology_runtime::lookup(tree_id) {
        let mut tree = runtime
            .tree_handle_for_test()
            .lock()
            .expect("hub tree lock");
        let root_id = tree.root_agent_id.clone();
        tree.spawn_agent(&root_id, &SpawnAgentRequest::test_review(), None)
            .expect("hub spawn for live-descendant rebind test");
        return;
    }
    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        tree_id,
        "root",
        "owner",
        workspace.to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .unwrap();
    tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .unwrap();
    crate::hosted::topology_runtime::insert_root(tree_id, tree, None)
        .block()
        .unwrap();
}

pub(super) fn code_mode_source_with_a_prefix(root: &std::path::Path) -> HostConfig {
    let (mut config, _) = fresh_injected_attached_host(root);
    config.session.composition = crate::hosted::binding::CompositionSelection::NativePtc;
    config.ready_catalog = plakous_host_protocol::views::ReadyCatalog::new(vec![
        plakous_host_protocol::views::ProviderSection {
            account: "codex".into(),
            label: "Codex".into(),
            ready: true,
            entries: vec![plakous_host_protocol::views::ModelEntry {
                id: "offline-loopback-v2".into(),
                tag: "offline".into(),
                reasoning: true,
                effort_options: vec!["medium".into()],
                extras: Vec::new(),
                unavailable_reason: None,
            }],
        },
    ]);
    config.session.record_admitted_root_turn();
    config
}

pub(super) fn host_event_sink() -> (
    Sender,
    crate::hosted::surface_protocol::HostEventReceiver<TestExtension>,
) {
    let (tx, rx) = crate::hosted::surface_protocol::host_event_channel::<TestExtension>();
    (Sender::over(tx), rx)
}

pub(super) fn status_phases(events: &[HostEvent]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            HostEvent::Status { phase, .. } => Some(phase.as_str()),
            _ => None,
        })
        .collect()
}

/// Toggleable publication refusal; every other operation delegates.
pub(super) struct SaveFailure {
    pub fail: AtomicBool,
}
impl fault_store::StoreFaults for SaveFailure {
    fn before(
        &self,
        call: fault_store::StoreCall,
        _session: Option<&SessionRecord>,
    ) -> Result<(), String> {
        use fault_store::StoreCall;
        if matches!(
            call,
            StoreCall::Save | StoreCall::SaveSubmission | StoreCall::DiscardSubmission
        ) && self.fail.load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err("injected publication failure".into());
        }
        Ok(())
    }
}

/// Only projector commits pay the delay or refusal.
pub(super) struct SlowProjection {
    pub delay: Duration,
    pub refuse: bool,
}
impl fault_store::StoreFaults for SlowProjection {
    fn before(
        &self,
        call: fault_store::StoreCall,
        _session: Option<&SessionRecord>,
    ) -> Result<(), String> {
        if call == fault_store::StoreCall::CommitProjectionViews {
            thread::sleep(self.delay);
            if self.refuse {
                return Err("injected projector commit refusal".into());
            }
        }
        Ok(())
    }
}

/// A real ingress backpressure refusal from a filled actor mailbox.
pub(super) fn actual_ingress_backpressure() -> plakous::agent::ControlError {
    use plakous::sessions::{
        AgentSessions, CreateSessionOutcome, CreateSessionRequest, SessionBackend,
        SessionOperationId,
    };
    use std::future::Future;
    let root = tempfile::tempdir().unwrap();
    let controller = BoundaryController::quiet_from_evidence_path(
        CrashBoundary::None,
        root.path().join("ingress.jsonl"),
    )
    .unwrap();
    let binding = runtime_binding(root.path(), controller).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let sessions = AgentSessions::new(
            SessionBackend::sqlite(root.path().join("ingress.sqlite3")).unwrap(),
        )
        .unwrap();
        let CreateSessionOutcome::Created { session, .. } = sessions
            .create(CreateSessionRequest::new(
                SessionOperationId::new("create:ingress-probe").unwrap(),
                binding,
            ))
            .await
            .unwrap()
        else {
            panic!("ingress probe session")
        };
        // Synchronous polls prevent the actor from consuming ingress between them.
        std::future::poll_fn(|cx| {
            for index in 0..=8_192 {
                let mut dispatch =
                    Box::pin(session.agent().command(plakous::agent::TurnCommand::Start {
                        command_id: CommandId::new(format!("ingress:{index}")).unwrap(),
                        input: String::new().into(),
                    }));
                if let std::task::Poll::Ready(result) = dispatch.as_mut().poll(cx) {
                    let Err(error) = result else {
                        panic!("actor cannot classify without a yield")
                    };
                    assert_eq!(error.kind(), plakous::agent::ControlErrorKind::Backpressure);
                    return std::task::Poll::Ready(error);
                }
            }
            panic!("bounded ingress did not fill")
        })
        .await
    })
}
