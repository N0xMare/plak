//! Doubles of the product ports, for hosted tests.
//!
//! A hosted test should need a product home only when what it is testing *is*
//! the composition -- the loop over Plak's real files. Everything else runs on
//! these: a surface that records what it was asked for, a root binding held in
//! memory, and the session record store the contract suite already runs over.
//!
//! What is deliberately absent is as important: no `PlakPaths`, no
//! `ProductConfig`, no SQLite. A test that cannot be written against this kit
//! is a composition test and belongs to the binary.

#[cfg(any(test, feature = "test-support"))]
use std::future::Future;
use std::sync::{Arc, Mutex};

use plakous_host_protocol::views::ProviderSection;

#[cfg(test)]
use crate::hosted::agent_tree::TreeStore as _;
use crate::hosted::binding::CompositionSelection;
#[cfg(test)]
use crate::hosted::session_store::SessionRecordStore as _;
mod tree_runner;
#[cfg(feature = "test-support")]
pub use tree_runner::scripted_tree_runner_port;

/// Compare the predecessor's canonical child text with the common projector
/// at an exact retained locator, without taking a runtime or tree lease.
pub async fn cut_child_text(
    sessions: &plakous::sessions::AgentSessions,
    locator: SessionLocator,
) -> Result<(Vec<String>, Vec<String>), String> {
    use plakous_host_protocol::views::transcript::{TranscriptItem, TranscriptRow};

    let source = sessions
        .transcript_source(locator)
        .await
        .map_err(|error| format!("retained child transcript refused ({:?})", error.kind()))?;
    if source.locator() != locator {
        return Err("retained child transcript head moved".to_owned());
    }
    let text = |items: Vec<TranscriptItem>| {
        items
            .into_iter()
            .filter_map(|item| match item.row {
                TranscriptRow::User { text, .. }
                | TranscriptRow::Steer { text, .. }
                | TranscriptRow::Assistant { text } => Some(text),
                _ => None,
            })
            .collect()
    };
    let prior = super::agent_transcript::items_from_source(&source, &[], false);
    let projected = super::projection::child::project(sessions, &source, None, &[], false).await?;
    Ok((text(prior), text(projected)))
}

use super::surface::{ReadinessRead, SurfaceEffect, SurfaceFacts};
use super::{
    RootBindingDocument, RootBindingDraft, RootBindingEdit, RootBindingSaveError, Sender,
    SurfaceHandler,
};

/// Seed the real presentation reducer without constructing a runtime.
#[must_use]
#[cfg(any(test, feature = "test-support"))]
pub fn replace_transcript<P: plakous_host_protocol::ProtocolExtension>(
    sender: &Sender<P>,
    snapshot: plakous_host_protocol::views::PresentationSnapshot,
) -> bool {
    sender.replace_transcript(snapshot)
}

/// Publish a fixture's projected prefix through the resident root fence.
#[must_use]
#[cfg(any(test, feature = "test-support"))]
pub fn publish_root_projection<P: plakous_host_protocol::ProtocolExtension>(
    sender: &Sender<P>,
    session: &str,
    applied: plakous::sessions::feed::FeedSeq,
    snapshot: plakous_host_protocol::views::PresentationSnapshot,
) -> bool {
    sender.publish_root_projection(session, applied, snapshot, None)
}

/// Run a root attachment repair intent through the real publisher.
#[must_use]
#[cfg(any(test, feature = "test-support"))]
pub fn repair_root_attachment<P: plakous_host_protocol::ProtocolExtension>(
    sender: &Sender<P>,
    delivery: &plakous_host_protocol::IntentDelivery<P>,
) -> bool {
    sender.repair_attachment(delivery)
}

/// A surface that answers every product intent by recording it.
#[derive(Debug, Default)]
pub struct RecordingSurface {
    calls: Mutex<Vec<&'static str>>,
}

impl RecordingSurface {
    /// An empty recorder.
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// The port methods reached, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<&'static str> {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record(&self, call: &'static str) {
        self.calls
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(call);
    }
}

impl<P: plakous_host_protocol::ProtocolExtension> SurfaceHandler<P> for Arc<RecordingSurface> {
    fn needs_usage(&self, _intent: &P::Intent) -> bool {
        true
    }
    fn dispatch(
        &self,
        _intent: P::Intent,
        _facts: SurfaceFacts<'_>,
        _events: &Sender<P>,
    ) -> SurfaceEffect {
        self.record("extension");
        SurfaceEffect::default()
    }
    fn publish_template_readiness(&self, _catalog: &[ProviderSection], _events: &Sender<P>) {
        self.record("publish_template_readiness");
    }
    fn readiness_read(&self) -> ReadinessRead {
        self.record("readiness_read");
        Box::new(|| Ok((Vec::new(), Vec::new())))
    }
}

/// A surface for a test that does not inspect the driver's extension payload.
#[must_use]
#[allow(
    clippy::unnecessary_wraps,
    reason = "return the same optional surface type as caller configuration"
)]
#[cfg(test)]
pub fn recording_surface<P: plakous_host_protocol::ProtocolExtension>() -> Surface<P> {
    Some(Box::new(RecordingSurface::new()))
}

/// Independent extension used by hosted fixtures; deliberately neither Copy nor Default.
#[derive(Clone, Debug, Eq, PartialEq)]
#[cfg(test)]
pub struct TestExtension(pub String);
/// Read-only request from the independent test driver; it crosses the wire
/// for the tests that drive a host's sessions over wire v2.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg(test)]
pub enum ProbeIntent {
    /// Request a usage projection from the independent product surface handler.
    InspectUsage,
}
/// Observation owned by the independent test driver.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[cfg(test)]
pub enum ProbeObservation {
    /// Confirms that the test driver's surface observed the correlated usage intent.
    UsageObserved,
}
#[cfg(test)]
impl plakous_host_protocol::ProtocolExtension for TestExtension {
    type Intent = ProbeIntent;
    type Observation = ProbeObservation;
    type HostRequest = plakous_host_protocol::Never;
    type HostResponse = plakous_host_protocol::Never;
    type HostStreamEvent = plakous_host_protocol::Never;
    type HostLifecyclePhase = plakous_host_protocol::Never;
    type HostLifecycleReason = plakous_host_protocol::Never;
    type HostLifecycleTarget = plakous_host_protocol::Never;
    type WelcomeExtension = Option<plakous_host_protocol::Never>;

    fn reads_usage(intent: &ProbeIntent) -> bool {
        matches!(intent, ProbeIntent::InspectUsage)
    }
}
#[cfg(test)]
impl plakous_host_protocol::ObservationExtension for ProbeObservation {
    fn latest_state(&self) -> bool {
        true
    }
    fn same_kind(&self, _other: &Self) -> bool {
        true
    }
    fn kind_label(&self) -> &'static str {
        "probe_usage"
    }
}

/// A root binding held in memory, with the file's publication semantics.
#[derive(Debug, Default)]
pub struct MemoryBindingDocument {
    current: Mutex<Option<RootBindingDraft>>,
}

impl MemoryBindingDocument {
    /// A document with no root binding configured.
    #[must_use]
    pub fn empty() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// A document that already carries `draft`.
    #[must_use]
    pub fn holding(draft: RootBindingDraft) -> Arc<Self> {
        Arc::new(Self {
            current: Mutex::new(Some(draft)),
        })
    }

    /// The binding as it stands now.
    #[must_use]
    pub fn read(&self) -> Option<RootBindingDraft> {
        self.current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl RootBindingDocument for Arc<MemoryBindingDocument> {
    fn open(&self) -> Result<Box<dyn RootBindingEdit>, String> {
        Ok(Box::new(MemoryBindingEdit {
            document: Arc::clone(self),
            current: self.read(),
        }))
    }
}

struct MemoryBindingEdit {
    document: Arc<MemoryBindingDocument>,
    current: Option<RootBindingDraft>,
}

impl RootBindingEdit for MemoryBindingEdit {
    fn current(&self) -> Option<RootBindingDraft> {
        self.current.clone()
    }

    /// The same shape as the product's `[composition]` lookup: the root
    /// binding's composition applies to the tuple it names, and every other
    /// tuple follows the catalog.
    fn composition_for(&self, account: Option<&str>, model: Option<&str>) -> CompositionSelection {
        self.current
            .as_ref()
            .filter(|draft| {
                account == Some(draft.account.as_str()) && model == Some(draft.model.as_str())
            })
            .and_then(|draft| draft.composition)
            .unwrap_or_default()
    }

    fn commit(self: Box<Self>, draft: RootBindingDraft) -> Result<(), RootBindingSaveError> {
        let cleared = draft.account.is_empty() || draft.model.is_empty();
        *self
            .document
            .current
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = (!cleared).then_some(draft);
        Ok(())
    }
}

/// A binding document that refuses every save before publication.
#[derive(Debug)]
pub struct RefusingBindingDocument {
    reason: String,
}

impl RefusingBindingDocument {
    /// A document whose commits fail with `reason`, before publication.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            reason: reason.into(),
        })
    }
}

impl RootBindingDocument for Arc<RefusingBindingDocument> {
    fn open(&self) -> Result<Box<dyn RootBindingEdit>, String> {
        Ok(Box::new(RefusingBindingEdit {
            reason: self.reason.clone(),
        }))
    }
}

struct RefusingBindingEdit {
    reason: String,
}

impl RootBindingEdit for RefusingBindingEdit {
    fn current(&self) -> Option<RootBindingDraft> {
        None
    }

    fn composition_for(
        &self,
        _account: Option<&str>,
        _model: Option<&str>,
    ) -> CompositionSelection {
        CompositionSelection::default()
    }

    fn commit(self: Box<Self>, _draft: RootBindingDraft) -> Result<(), RootBindingSaveError> {
        Err(RootBindingSaveError::BeforePublication(self.reason))
    }
}

/// A document that cannot be opened at all.
#[derive(Debug)]
pub struct UnreadableBindingDocument {
    reason: String,
}

impl UnreadableBindingDocument {
    /// A document whose `open` fails with `reason`.
    #[must_use]
    pub fn new(reason: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            reason: reason.into(),
        })
    }
}

impl RootBindingDocument for Arc<UnreadableBindingDocument> {
    fn open(&self) -> Result<Box<dyn RootBindingEdit>, String> {
        Err(self.reason.clone())
    }
}

/// Durable topology rows held in memory: the tree store and the session
/// records a topology question reads, with no product home behind them.
#[derive(Default)]
#[cfg(test)]
pub struct MemoryRows {
    trees: crate::hosted::agent_tree::MemoryTreeStore,
    records: crate::hosted::session_store::MemoryStore,
}

#[cfg(test)]
impl MemoryRows {
    /// Empty rows.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The session records behind these rows, for a test that seeds one.
    #[must_use]
    pub const fn records(&self) -> &crate::hosted::session_store::MemoryStore {
        &self.records
    }

    /// The trees behind these rows, for a test that seeds one.
    #[must_use]
    pub const fn trees(&self) -> &crate::hosted::agent_tree::MemoryTreeStore {
        &self.trees
    }
}

#[cfg(test)]
impl super::TreeRows for MemoryRows {
    fn tree(
        &self,
        tree_id: &str,
    ) -> Result<Option<crate::hosted::agent_tree::ProductAgentTree>, String> {
        Ok(self
            .trees
            .load(tree_id)
            .map_err(|error| error.detail.clone())?
            .map(crate::hosted::agent_tree::ProductAgentTree::reopen))
    }

    fn tree_exists(&self, tree_id: &str) -> Result<bool, String> {
        self.trees
            .exists(tree_id)
            .map_err(|error| error.detail.clone())
    }

    fn save_tree(
        &self,
        tree: &mut crate::hosted::agent_tree::ProductAgentTree,
    ) -> Result<(), super::TreeWriteError> {
        let acknowledged = self.trees.save_in_custody(tree)?;
        tree.acknowledge_revision(acknowledged);
        Ok(())
    }

    fn delete_tree(&self, tree_id: &str, expected_revision: u64) -> Result<(), String> {
        self.trees
            .delete_in_custody(tree_id, expected_revision)
            .map_err(|error| error.detail.clone())
    }
}

#[cfg(test)]
impl super::TopologyRows for MemoryRows {
    fn session(&self, session_id: &str) -> Result<SessionRecord, String> {
        self.records.load(session_id)
    }

    fn tree_source(&self, session_id: &str) -> Result<Option<String>, String> {
        self.records.load_tree_source(session_id)
    }
}

/// Seed a reopened tree with a descendant in flight, saved through whichever
/// rows the caller is testing over.
///
/// # Errors
///
/// Returns the tree's own error message when the tree cannot be built or
/// saved.
#[cfg(test)]
pub fn seed_reopened_tree_with_live_descendant(
    rows: &dyn super::TopologyRows,
    tree_id: &str,
    workspace: &std::path::Path,
) -> Result<(), String> {
    use crate::hosted::agent_tree::ProductAgentTree;
    use crate::orchestration::protocol::{SpawnAgentRequest, WriterMode};

    let mut tree = ProductAgentTree::bootstrap_root_for_test(
        tree_id,
        "root",
        "owner",
        workspace.to_path_buf(),
        "selected-tuple",
        WriterMode::SingleLease,
    )
    .map_err(|error| error.message)?;
    tree.spawn_agent("root", &SpawnAgentRequest::test_review(), None)
        .map_err(|error| error.message)?;
    tree.apply_reopen_law();
    rows.save_tree(&mut tree).map_err(|error| error.message())
}

/// A detached shell host over doubles.
#[cfg(test)]
pub struct ShellHostFixture<
    P: plakous_host_protocol::ProtocolExtension = plakous_host_protocol::Core,
> {
    /// The configuration to drive.
    pub config: ShellHostConfig<P>,
}

/// Build a detached shell host on doubles: a recording surface, a memory
/// binding document seeded with `binding`, and a memory record store holding
/// `session`.
#[must_use]
#[cfg(test)]
pub fn shell_host_on_doubles<P: plakous_host_protocol::ProtocolExtension>(
    root: &std::path::Path,
    session: SessionRecord,
    binding: Option<RootBindingDraft>,
) -> ShellHostFixture<P> {
    let document =
        binding.map_or_else(MemoryBindingDocument::empty, MemoryBindingDocument::holding);
    let store = Arc::new(crate::hosted::session_store::MemoryStore::new());
    let mut session = session;
    let _ = store.save(&mut session);
    let config = ShellHostConfig {
        surface: recording_surface(),
        binding: Arc::new(Arc::clone(&document)) as Arc<dyn RootBindingDocument>,
        subscriptions: None,
        openrouter_credentials: Arc::new(
            crate::hosted::agent::roots::doubles::NoOpenRouterCredential,
        ),
        product_home: root.join("home"),
        home: SessionHome::new(root.join("home/sessions")),
        store: Arc::clone(&store) as Arc<dyn crate::hosted::session_store::SessionRecordStore>,
        session,
        cwd: root.join("workspace"),
        reason: "test".into(),
        ready_catalog: plakous_host_protocol::views::ReadyCatalog::default(),
    };
    ShellHostFixture { config }
}

/// Spawn the detached shell loop on its own thread, the way the product's
/// entry point does, and hand back the two channel ends and the join handle.
///
/// The plumbing is the host's: a `UserAction` channel in, a `HostEvent`
/// channel out, one thread running `run_shell_host_loop`. Only the
/// configuration behind it is the product's, and on this path it is doubles.
#[must_use]
#[cfg(test)]
pub fn spawn_shell_host_on_doubles<P: plakous_host_protocol::ProtocolExtension>(
    config: ShellHostConfig<P>,
) -> (
    crate::hosted::surface_protocol::UserActionSender<P>,
    crate::hosted::surface_protocol::HostEventReceiver<P>,
    thread::JoinHandle<()>,
) {
    let (action_tx, action_rx) = crate::hosted::surface_protocol::user_action_channel();
    let (event_tx, event_rx) = crate::hosted::surface_protocol::host_event_channel();
    let events = Sender::over(event_tx);
    let handle = thread::spawn(move || {
        super::shell::run_shell_host_loop(config, action_rx, events, None);
    });
    (action_tx, event_rx, handle)
}

/// The product's half of a shell host, on doubles.
#[cfg(test)]
pub struct DoublesShellHost;

#[cfg(test)]
impl<P: plakous_host_protocol::ProtocolExtension> ShellHostRunner<P> for DoublesShellHost {
    fn fallback_facts(&self) -> ShellFallbackFacts<P> {
        ShellFallbackFacts {
            surface: recording_surface(),
            binding: Arc::new(MemoryBindingDocument::empty()),
            subscriptions: None,
            openrouter_credentials: Arc::new(
                crate::hosted::agent::roots::doubles::NoOpenRouterCredential,
            ),
        }
    }

    fn run(
        self: Box<Self>,
        config: ShellHostConfig<P>,
        actions: crate::hosted::surface_protocol::UserActionReceiver<P>,
        events: Sender<P>,
        clear_publication: Option<Arc<Mutex<Option<String>>>>,
    ) -> CliResult<()> {
        crate::hosted::runtime::shell::run_shell_host_loop(
            config,
            actions,
            events,
            clear_publication,
        );
        Ok(())
    }
}

/// A boxed shell host over doubles, for the deferred-startup tests.
#[must_use]
#[cfg(test)]
pub fn doubles_shell_host<P: plakous_host_protocol::ProtocolExtension>()
-> Box<dyn ShellHostRunner<P>> {
    Box::new(DoublesShellHost)
}

/// Installs an idle owned topology hub without dispatching any provider.
#[allow(clippy::unwrap_used, reason = "deterministic topology fixture")]
#[must_use]
///
/// # Panics
/// Panics if the deterministic fixture cannot create its tree, freeze its roster or
/// acquire its test-owned topology hub.
#[cfg(any(test, feature = "test-support"))]
pub fn install_idle_topology_hub(
    tree_id: &str,
    workspace: &std::path::Path,
) -> Arc<crate::hosted::topology_runtime::ProductTopologyRuntime> {
    crate::hosted::topology_runtime::resolve_topology_runtime(
        tree_id,
        true,
        crate::hosted::topology_runtime::TopologyHubAttach::AttachRoot,
        || Ok(crate::hosted::topology_runtime::test_support::memory_store()),
        None,
        |_| {
            std::future::ready(Ok(
                crate::hosted::topology_runtime::test_support::bootstrap(
                    tree_id,
                    workspace.to_path_buf(),
                ),
            ))
        },
    )
    .block()
    .unwrap()
}

/// Installs one owned hub whose child refuses release. Injected root hosts claim
/// this lease just as the production attach does; no provider is dispatched.
#[allow(
    clippy::unwrap_used,
    reason = "deterministic test fixture construction"
)]
///
/// # Panics
/// Panics if fixture tree creation, child spawn or attachment fails; these are test setup
/// failures, never provider refusals.
#[cfg(any(test, feature = "test-support"))]
pub async fn install_failing_child_shutdown(
    tree_id: &str,
    workspace: &std::path::Path,
) -> Arc<crate::hosted::topology_runtime::ProductTopologyRuntime> {
    let runtime = install_idle_topology_hub(tree_id, workspace);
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
    assert!(
        runtime
            .try_occupy_live(child, Box::new(FailedShutdownChild))
            .await
            .is_ok()
    );
    runtime
}

#[cfg(any(test, feature = "test-support"))]
struct FailedShutdownChild;
#[allow(clippy::unwrap_used, reason = "literal fixture turn identity")]
#[cfg(any(test, feature = "test-support"))]
impl crate::hosted::topology_runtime::LiveChildHandle for FailedShutdownChild {
    fn agent(&self) -> Option<plakous::agent::Agent> {
        None
    }
    fn turn_id(&self) -> plakous::model::TurnId {
        "00000000-0000-0000-0000-000000000001".parse().unwrap()
    }
    fn turn_control(&self) -> plakous::agent::TurnControl {
        panic!("fixture")
    }
    fn follow_up(
        &self,
        _: plakous::agent::CommandId,
        _: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Err("fixture".into()) })
    }

    fn follow_up_barrier(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        None
    }
    fn restart(
        &mut self,
        _: crate::hosted::agent_tree_tools::TreeDriver,
        _: plakous::agent::CommandId,
        _: String,
        _delivery: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<plakous::agent::TurnResultHandle, String>> + Send + '_>,
    > {
        Box::pin(async { Err("fixture".into()) })
    }
    fn release(
        self: Box<Self>,
        _driver: crate::hosted::agent_tree_tools::TreeDriver,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>>
    {
        Box::pin(async {
            crate::hosted::topology_runtime::LiveRelease {
                feed: None,
                locator: None,
                failure: Some("injected child release refusal".into()),
            }
        })
    }
    fn cancel_and_release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        dispatched: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>>
    {
        if let Some(dispatched) = dispatched {
            let _ = dispatched.send(());
        }
        self.release(driver)
    }
}

/// Installs one owned hub whose child never completes release. Quit must
/// detach rather than wait out HTTP or model cleanup.
#[allow(
    clippy::unwrap_used,
    reason = "deterministic test fixture construction"
)]
///
/// # Panics
/// Panics if fixture tree creation, child spawn or attachment fails before the
/// deliberately hanging shutdown is installed.
#[cfg(any(test, feature = "test-support"))]
pub async fn install_hanging_child_shutdown(
    tree_id: &str,
    workspace: &std::path::Path,
) -> Arc<crate::hosted::topology_runtime::ProductTopologyRuntime> {
    let runtime = install_idle_topology_hub(tree_id, workspace);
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
    assert!(
        runtime
            .try_occupy_live(child, Box::new(HangingShutdownChild))
            .await
            .is_ok()
    );
    runtime
}

#[cfg(any(test, feature = "test-support"))]
struct HangingShutdownChild;
#[allow(clippy::unwrap_used, reason = "literal fixture turn identity")]
#[cfg(any(test, feature = "test-support"))]
impl crate::hosted::topology_runtime::LiveChildHandle for HangingShutdownChild {
    fn agent(&self) -> Option<plakous::agent::Agent> {
        None
    }
    fn turn_id(&self) -> plakous::model::TurnId {
        "00000000-0000-0000-0000-000000000001".parse().unwrap()
    }
    fn turn_control(&self) -> plakous::agent::TurnControl {
        panic!("fixture")
    }
    fn follow_up(
        &self,
        _: plakous::agent::CommandId,
        _: String,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<(), String>> + Send>> {
        Box::pin(async { Err("fixture".into()) })
    }

    fn follow_up_barrier(&self) -> Option<Arc<tokio::sync::RwLock<()>>> {
        None
    }
    fn restart(
        &mut self,
        _: crate::hosted::agent_tree_tools::TreeDriver,
        _: plakous::agent::CommandId,
        _: String,
        _delivery: Option<tokio::sync::OwnedRwLockWriteGuard<()>>,
    ) -> std::pin::Pin<
        Box<dyn Future<Output = Result<plakous::agent::TurnResultHandle, String>> + Send + '_>,
    > {
        Box::pin(async { Err("fixture".into()) })
    }
    fn release(
        self: Box<Self>,
        _driver: crate::hosted::agent_tree_tools::TreeDriver,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>>
    {
        Box::pin(async {
            std::future::pending::<()>().await;
            unreachable!()
        })
    }
    fn cancel_and_release(
        self: Box<Self>,
        driver: crate::hosted::agent_tree_tools::TreeDriver,
        dispatched: Option<tokio::sync::oneshot::Sender<()>>,
    ) -> std::pin::Pin<Box<dyn Future<Output = crate::hosted::topology_runtime::LiveRelease> + Send>>
    {
        if let Some(dispatched) = dispatched {
            let _ = dispatched.send(());
        }
        self.release(driver)
    }
}

/// Returns a fixture child's released construction locator with its real feed.
#[cfg(feature = "test-support")]
pub async fn child_release_with_feed(
    sessions: &plakous::sessions::AgentSessions,
    locator: SessionLocator,
    failure: Option<String>,
) -> crate::hosted::topology_runtime::LiveRelease {
    crate::hosted::agent::live::released_with_feed(sessions, locator, failure, 0, false).await
}

/// Loads a fixture child's live feed through the production tree reader.
///
/// # Errors
/// Returns the scripted child runtime or session-store read failure; no live provider is
/// contacted.
#[cfg(feature = "test-support")]
pub async fn child_feed(
    sessions: &plakous::sessions::AgentSessions,
    session_id: plakous::model::SessionId,
) -> Result<crate::hosted::agent_tree::TreeFeed, String> {
    crate::hosted::agent::read_tree_feed(sessions, session_id, 0)
        .await
        .map_err(String::from)
}

/// An offline route registered through the production host's construction port.
pub struct ScriptedRuntimeFactory {
    /// Credential-free transport builder selected by construction role.
    pub runtime: Arc<dyn Fn(RuntimeRole) -> Result<SessionRuntimeBinding, String> + Send + Sync>,
    /// Exact target identity this fixture attests for explicit successor bindings.
    pub rebind_target: SessionTargetBinding,
    /// An exact account/model whose profile transitions use this transport.
    /// `None` retains the unrestricted in-process fixture registration.
    pub profile_route: Option<Arc<ScriptedProfileRoute>>,
    /// Workflow-cut observer used to coordinate deterministic fixture failures.
    pub observe: Arc<dyn Fn(HostWorkflow, HostBoundary) + Send + Sync>,
    /// A child's binding, given the real binder's scoped construction roots.
    /// `None` retains the real child route rather than borrowing another host's
    /// scripted registration.
    pub child_runtime: Option<Arc<ScriptedChildBinding>>,
    /// Topology attachment choices observed by scripted rebind builds.
    pub rebind_builds: Mutex<Vec<crate::hosted::topology_runtime::TopologyHubAttach>>,
}

/// One exact scripted profile route and its effort-aware transport builder.
pub struct ScriptedProfileRoute {
    account: String,
    model: String,
    runtime: Arc<ScriptedProfileRuntime>,
    target_effort: Mutex<Option<plakous::agent::ReasoningEffort>>,
}

/// The runtime compiled for one profile's admitted effort.
pub type ScriptedProfileRuntime = dyn Fn(
        RuntimeRole,
        Option<plakous::agent::ReasoningEffort>,
    ) -> Result<SessionRuntimeBinding, String>
    + Send
    + Sync;

impl ScriptedProfileRoute {
    /// Register a credential-free route without changing other registrations.
    #[must_use]
    pub fn new(account: String, model: String, runtime: Arc<ScriptedProfileRuntime>) -> Arc<Self> {
        Arc::new(Self {
            account,
            model,
            runtime,
            target_effort: Mutex::new(None),
        })
    }
}

impl ScriptedRuntimeFactory {
    /// Holds attachment release completion for `delay` after runtime release,
    /// so switch-back deterministically exercises the tracked join.
    #[must_use]
    #[cfg(any(test, feature = "test-support"))]
    pub fn with_source_release_delay(&self, delay: Duration) -> Arc<Self> {
        let observe = Arc::clone(&self.observe);
        Arc::new(Self {
            runtime: Arc::clone(&self.runtime),
            rebind_target: self.rebind_target.clone(),
            profile_route: self.profile_route.clone(),
            observe: Arc::new(move |workflow, boundary| {
                if workflow == HostWorkflow::SourceRelease {
                    thread::sleep(delay);
                }
                observe(workflow, boundary);
            }),
            child_runtime: self.child_runtime.clone(),
            rebind_builds: Mutex::new(Vec::new()),
        })
    }
}

/// Drive the host over a scripted factory and return its ordered observations.
///
/// # Errors
/// Returns the same host admission, publication and release failures as the production
/// loop, using only the installed scripted route.
#[cfg(any(test, feature = "test-support"))]
pub fn run_scripted_host<P: plakous_host_protocol::ProtocolExtension>(
    mut config: HostConfig<P>,
    injection: Arc<ScriptedRuntimeFactory>,
    actions: Vec<UserAction<P>>,
) -> CliResult<Vec<HostEvent<P>>> {
    config.runtime_factory = injection;
    let (action_tx, action_rx) = crate::hosted::surface_protocol::user_action_channel();
    let (event_tx, event_rx) = crate::hosted::surface_protocol::host_event_channel();
    for action in actions {
        action_tx
            .send(action)
            .map_err(|_| CliFailure::new("injected host action channel closed"))?;
    }
    let mut one_shot = config
        .attached_one_shot
        .then_some(super::oneshot::OneShotState {
            attempted: false,
            result: None,
            run: None,
        });
    let result = super::host_loop::run(
        config,
        &action_rx,
        Sender::over(event_tx),
        None,
        one_shot.as_mut(),
    );
    drop(action_tx);
    result?;
    if let Some(state) = one_shot {
        state
            .result
            .ok_or_else(|| CliFailure::new("injected one-shot had no terminal"))??;
    }
    let mut observations = Vec::new();
    while let Ok(event) = event_rx.try_recv() {
        observations.push(event);
    }
    Ok(observations)
}

use super::{
    HostBoundary, HostConfig, HostWorkflow, RuntimeFactory, RuntimeFuture, RuntimeRole,
    ScriptedChildBinding,
};
use super::{HostEvent, UserAction};
#[cfg(test)]
use super::{SessionHome, ShellFallbackFacts, ShellHostConfig, ShellHostRunner, Surface};
use crate::hosted::{
    CliFailure, CliResult,
    agent::{AttachedCodingSession, CodingSessionOpenFailure, ProductAgentSpec, SeededHistory},
    sessions::SessionRecord,
};
use plakous::sessions::{
    SessionLocator, SessionOperationId, SessionRuntimeBinding, SessionTargetBinding,
};
#[cfg(any(test, feature = "test-support"))]
use std::{any::Any, thread, time::Duration};

#[must_use]
#[allow(
    clippy::expect_used,
    reason = "fixture access requires a registered scripted route"
)]
/// Borrow the scripted factory currently installed in this fixture's configuration.
///
/// # Panics
/// Panics unless this configuration holds a scripted runtime factory.
#[cfg(test)]
pub fn scripted<P: plakous_host_protocol::ProtocolExtension>(
    config: &HostConfig<P>,
) -> &ScriptedRuntimeFactory {
    (&*config.runtime_factory as &dyn Any)
        .downcast_ref()
        .expect("scripted route")
}
#[allow(
    clippy::expect_used,
    reason = "fixture mutation requires an exclusive scripted route"
)]
/// Exclusively borrow the installed scripted factory for fixture mutation.
///
/// # Panics
/// Panics unless the factory is scripted and its Arc has no other owners.
#[cfg(any(test, feature = "test-support"))]
pub fn scripted_mut<P: plakous_host_protocol::ProtocolExtension>(
    config: &mut HostConfig<P>,
) -> &mut ScriptedRuntimeFactory {
    (Arc::get_mut(&mut config.runtime_factory).expect("exclusive route") as &mut dyn Any)
        .downcast_mut()
        .expect("scripted route")
}
/// Take the scripted factory, replacing it with the production construction port.
///
/// # Panics
/// Panics unless the removed factory is scripted. The configuration already contains the
/// production factory when the downcast is checked.
#[cfg(any(test, feature = "test-support"))]
pub fn take_scripted<P: plakous_host_protocol::ProtocolExtension>(
    config: &mut HostConfig<P>,
) -> Arc<ScriptedRuntimeFactory> {
    let factory = std::mem::replace(
        &mut config.runtime_factory,
        Arc::new(super::ProductionRuntimeFactory),
    );
    let factory: Arc<dyn Any + Send + Sync> = factory;
    factory
        .downcast()
        .unwrap_or_else(|_| panic!("scripted route"))
}
impl ScriptedRuntimeFactory {
    pub(super) fn target_binding_for(
        &self,
        account: &str,
        model: &str,
        selection: &crate::hosted::binding::TargetSelection,
        effort: Option<plakous::agent::ReasoningEffort>,
    ) -> CliResult<Option<(plakous::subscriptions::NativeProvider, SessionTargetBinding)>> {
        if !self.accepts_profile_route(account, model) {
            return Ok(None);
        }
        if let Some(route) = &self.profile_route {
            selection.admit_native_service_tier(account, model, [])?;
            *route
                .target_effort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = effort;
            let runtime = (route.runtime)(RuntimeRole::Rebind, effort).map_err(CliFailure::new)?;
            return Ok(Some((
                plakous::subscriptions::NativeProvider::Codex,
                runtime.target_binding(),
            )));
        }
        Ok(Some((
            plakous::subscriptions::NativeProvider::Codex,
            self.rebind_target.clone(),
        )))
    }
    /// The credential-free route serves its account and every named account
    /// of that account's kind.
    fn accepts_profile_route(&self, account: &str, model: &str) -> bool {
        self.profile_route.as_ref().is_none_or(|route| {
            let of_kind = account
                .parse::<crate::hosted::account::AccountRef>()
                .is_ok_and(|parsed| parsed.vertical().as_str() == route.account);
            (account == route.account || of_kind) && model == route.model
        })
    }

    fn serves_profile_spec(&self, spec: &ProductAgentSpec) -> bool {
        self.profile_route.is_some()
            && self.accepts_profile_route(
                spec.account.as_str(),
                spec.resolved.selected_model().as_str(),
            )
    }

    fn remember_profile_effort(&self, effort: Option<plakous::agent::ReasoningEffort>) {
        if let Some(route) = &self.profile_route {
            *route
                .target_effort
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = effort;
        }
    }

    fn role<P: plakous_host_protocol::ProtocolExtension>(config: &HostConfig<P>) -> RuntimeRole {
        if config.session.account.as_deref() == Some("offline-rebind") {
            RuntimeRole::Rebind
        } else {
            RuntimeRole::Primary
        }
    }
    fn binding<P: plakous_host_protocol::ProtocolExtension>(
        &self,
        config: &HostConfig<P>,
        role: RuntimeRole,
    ) -> CliResult<SessionRuntimeBinding> {
        let runtime = match &self.profile_route {
            Some(route) => {
                let effort = if role == RuntimeRole::Rebind {
                    *route
                        .target_effort
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                } else {
                    config.effort
                };
                (route.runtime)(role, effort)
            }
            None => (self.runtime)(role),
        };
        runtime
            .map(|runtime| {
                runtime.with_job_host(config.state_roots.job_registry().for_agent("root", "root"))
            })
            .map_err(CliFailure::new)
    }
    async fn open_binding<P: plakous_host_protocol::ProtocolExtension>(
        &self,
        config: &HostConfig<P>,
        head: SessionLocator,
        role: RuntimeRole,
    ) -> Result<AttachedCodingSession, CodingSessionOpenFailure> {
        let operation = SessionOperationId::new(format!("plak:test-open:{}", uuid::Uuid::new_v4()))
            .map_err(|_| CliFailure::new("injected open operation identity is invalid"))?;
        crate::hosted::agent::build_or_open_bound_session(
            config.state_roots.runtime_sessions()?,
            Some(head),
            None,
            operation,
            self.binding(config, role)?,
        )
        .await
    }
}
impl super::factory::sealed::Sealed for ScriptedRuntimeFactory {}

impl<P: plakous_host_protocol::ProtocolExtension> RuntimeFactory<P> for ScriptedRuntimeFactory {
    fn clear<'a>(
        &'a self,
        config: &'a mut HostConfig<P>,
        opened: &'a AttachedCodingSession,
        _target_product_session_id: &'a str,
        create_operation_id: &'a str,
        _stderr_buf: &'a mut Vec<u8>,
        events: &'a Sender<P>,
        started: std::time::Instant,
    ) -> RuntimeFuture<
        'a,
        CliResult<(
            AttachedCodingSession,
            Option<Arc<plakous::subscriptions::ResolvedProvider>>,
        )>,
    > {
        Box::pin(async move {
            config.live_topology_enabled()?;
            let operation = SessionOperationId::new(create_operation_id)
                .map_err(|_| CliFailure::new("injected clear operation identity is invalid"))?;
            let session = opened
                .create_with_runtime(
                    operation,
                    opened.clear_job_counter(self.binding(config, RuntimeRole::Primary)?)?,
                )
                .await
                .map_err(|error| *error.failure)?;
            super::startup::observe_phase(
                events,
                super::HostLifecyclePhase::ClearResolveAuthority,
                started,
                config.session.pending_queue.len(),
            );
            Ok((session, None))
        })
    }
    fn api_runtime<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        record: &'a SessionRecord,
        opening_durable_session: bool,
        topology_attach: crate::hosted::topology_runtime::TopologyHubAttach,
        tree_id: Option<&'a str>,
        attached_tree: &'a mut Option<String>,
    ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> {
        super::ProductionRuntimeFactory.api_runtime(
            config,
            record,
            opening_durable_session,
            topology_attach,
            tree_id,
            attached_tree,
        )
    }
    fn runtime<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        role: RuntimeRole,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> {
        Box::pin(std::future::ready(self.binding(config, role)))
    }
    fn open_head<'a>(
        &'a self,
        config: &'a mut HostConfig<P>,
        head: SessionLocator,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> {
        Box::pin(self.open_binding(config, head, Self::role(config)))
    }
    fn verify_head<'a>(
        &'a self,
        config: &'a mut HostConfig<P>,
        head: SessionLocator,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, Result<(), CodingSessionOpenFailure>> {
        Box::pin(async move {
            crate::hosted::agent::verify_bound_session(
                config.state_roots.verification_sessions()?,
                head,
                self.binding(config, Self::role(config))?,
            )
            .await
        })
    }
    fn create<'a>(
        &'a self,
        config: &'a mut HostConfig<P>,
        mut seed: Option<SeededHistory>,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, CliResult<AttachedCodingSession>> {
        Box::pin(async move {
            let operation = SessionOperationId::new(config.session.create_operation_id.clone())
                .map_err(|_| CliFailure::new("injected host operation identity is invalid"))?;
            let runtime = self.binding(config, Self::role(config))?;
            if let Some(seed) = seed.as_mut() {
                seed.inspect(&runtime)?;
            }
            crate::hosted::agent::build::create_seeded_bound_session(
                config.state_roots.runtime_sessions()?,
                seed,
                operation,
                runtime,
            )
            .await
            .map_err(|error| *error.failure)
        })
    }
    fn open<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        _: &'a SessionRecord,
        head: SessionLocator,
        role: RuntimeRole,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> {
        Box::pin(self.open_binding(config, head, role))
    }
    fn open_rebind_target<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        record: &'a SessionRecord,
        spec: Option<&'a ProductAgentSpec>,
        locator: SessionLocator,
        stderr: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, Result<AttachedCodingSession, CodingSessionOpenFailure>> {
        if spec.is_some_and(|spec| !self.serves_profile_spec(spec)) {
            return super::ProductionRuntimeFactory
                .open_rebind_target(config, record, spec, locator, stderr);
        }
        Box::pin(async move {
            if self.profile_route.is_some() {
                let effort = if let Some(spec) = spec {
                    spec.effort
                } else {
                    super::models::effort_from_record(record.effort.as_deref())?.or(config.effort)
                };
                self.remember_profile_effort(effort);
            }
            self.open_binding(config, locator, RuntimeRole::Rebind)
                .await
        })
    }
    fn fork_runtime<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        _: &'a str,
        _: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, CliResult<SessionRuntimeBinding>> {
        Box::pin(std::future::ready(
            self.binding(config, RuntimeRole::Primary),
        ))
    }
    fn rebind_runtime<'a>(
        &'a self,
        config: &'a HostConfig<P>,
        spec: Option<&'a ProductAgentSpec>,
        attach: crate::hosted::topology_runtime::TopologyHubAttach,
        native_target: bool,
        stderr: &'a mut Vec<u8>,
    ) -> RuntimeFuture<'a, (CliResult<SessionRuntimeBinding>, Option<String>)> {
        if spec.is_some_and(|spec| !self.serves_profile_spec(spec)) {
            return super::ProductionRuntimeFactory.rebind_runtime(
                config,
                spec,
                attach,
                native_target,
                stderr,
            );
        }
        if let Some(spec) = spec {
            self.remember_profile_effort(spec.effort);
        }
        if native_target {
            self.rebind_builds
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(attach);
        }
        Box::pin(std::future::ready((
            self.binding(config, RuntimeRole::Rebind),
            None,
        )))
    }
    fn input_window(
        &self,
        config: &HostConfig<P>,
    ) -> CliResult<plakous::sessions::SessionInputWindow> {
        Ok(self.binding(config, RuntimeRole::Primary)?.input_window())
    }
    fn target_binding(
        &self,
    ) -> Option<(plakous::subscriptions::NativeProvider, SessionTargetBinding)> {
        Some((
            plakous::subscriptions::NativeProvider::Codex,
            self.rebind_target.clone(),
        ))
    }
    fn observe(&self, workflow: HostWorkflow, boundary: HostBoundary) {
        (self.observe)(workflow, boundary);
    }
    fn turn_observer(&self, prompt: &str) -> Option<Box<dyn super::TurnObserver>> {
        (prompt == super::COMPLETION_WINS_QUIT_PROMPT).then(|| {
            Box::new(ScriptedTurnObserver(Arc::clone(&self.observe)))
                as Box<dyn super::TurnObserver>
        })
    }
    fn configure(&self, config: &mut HostConfig<P>) {
        let factory: Arc<dyn crate::hosted::agent::children::runtime_factory::ChildRuntimeFactory> =
            match &self.child_runtime {
                Some(binding) => Arc::new(ScriptedChildRuntimeFactory(binding.clone())),
                None => Arc::new(
                    crate::hosted::agent::children::runtime_factory::ProductionChildRuntimeFactory,
                ),
            };
        config.state_roots = config
            .state_roots
            .clone()
            .with_child_runtime_factory(factory);
    }
    fn attached(&self, config: &HostConfig<P>, opened: &mut AttachedCodingSession) {
        tree_runner::attached(config, opened, self.child_runtime.is_some());
    }
}

/// The tools of an offline scripted root whose children are real product
/// child sessions, each bound by `child`: the root's parent is parked on its
/// attached hub as a root attach parks it, so a spawn, a release, a reopen
/// and a continuation all take the product's own child route.
///
/// # Errors
/// The hub's tree is unreadable or the topology tools do not compile.
pub async fn scripted_root_topology(
    runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    tree_id: &str,
    workspace: &std::path::Path,
    state_roots: crate::hosted::agent::ProductStateRoots,
    child: Arc<ScriptedChildBinding>,
    continue_after_loss: bool,
) -> CliResult<Vec<plakous::tools::ToolRegistration>> {
    // An `OpenRouter` hub root: its tools use that pack's spelling, and a
    // child bound to `openrouter` reads no native login.
    let parent = crate::hosted::agent::SpawnParent::Api(crate::hosted::agent::ApiTopologyParent {
        root_profile: None,
        prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
        created_output_bound: None,
        product_home: None,
        tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
        workspace_root: workspace.to_path_buf(),
        cwd: workspace.to_path_buf(),
        plan_state_authority: tree_id.to_owned(),
        composition: CompositionSelection::Direct,
        topology_tree_id: Some(tree_id.to_owned()),
        topology_caller_id: None,
        state_roots: state_roots
            .with_child_runtime_factory(Arc::new(ScriptedChildRuntimeFactory(child))),
        model: "offline/parent".to_owned(),
        effort: None,
        target: crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::ResolvedProtocol::Chat,
            account: crate::hosted::account::AccountRef::default_for(
                crate::hosted::account::Vertical::OpenRouter,
            ),
        },
        scheduled_compaction: false,
        max_model_rounds: crate::hosted::agent::NATIVE_RUN_MAX_MODEL_ROUNDS,
        topology_enabled: true,
        continue_after_loss,
    });
    crate::hosted::agent::build::topology::park_rejoin_parent(&runtime, tree_id, &parent).await;
    let caller = runtime
        .read(|tree| tree.root_agent_id.clone())
        .map_err(|error| CliFailure::new(error.message))?;
    Ok(
        crate::hosted::agent::build::topology::topology_extensions_from_runtime(
            runtime, &parent, &caller, None,
        )?
        .registrations()
        .to_vec(),
    )
}

/// Topology tools for a non-root caller, in that caller's pack spelling.
///
/// The root helper parks the parent and rewrites a missing caller to the
/// root. A child that can spawn must be the caller, or `spawn_agent` binds
/// as the root.
///
/// # Errors
/// The hub's tree is unreadable or the topology tools do not compile.
pub fn scripted_caller_topology_tools(
    runtime: Arc<crate::hosted::topology_runtime::ProductTopologyRuntime>,
    caller_id: &str,
    workspace: &std::path::Path,
    state_roots: crate::hosted::agent::ProductStateRoots,
) -> CliResult<Vec<plakous::tools::ToolRegistration>> {
    let tree_id = runtime
        .read(|tree| tree.tree_id.clone())
        .map_err(|error| CliFailure::new(error.message))?;
    let parent = crate::hosted::agent::SpawnParent::Api(crate::hosted::agent::ApiTopologyParent {
        root_profile: None,
        prompt_host_facts: plakous_host_protocol::PromptHostFacts::default(),
        created_output_bound: None,
        product_home: None,
        tool_selection: crate::hosted::tool_plan::NodeToolSelection::default(),
        workspace_root: workspace.to_path_buf(),
        cwd: workspace.to_path_buf(),
        plan_state_authority: tree_id.clone(),
        composition: CompositionSelection::Direct,
        topology_tree_id: Some(tree_id),
        topology_caller_id: Some(caller_id.to_owned()),
        state_roots,
        model: "offline/parent".to_owned(),
        effort: None,
        target: crate::hosted::binding::ApiTarget::OpenRouter {
            wire: crate::hosted::binding::ResolvedProtocol::Chat,
            account: crate::hosted::account::AccountRef::default_for(
                crate::hosted::account::Vertical::OpenRouter,
            ),
        },
        scheduled_compaction: false,
        max_model_rounds: crate::hosted::agent::NATIVE_RUN_MAX_MODEL_ROUNDS,
        topology_enabled: true,
        continue_after_loss: false,
    });
    Ok(
        crate::hosted::agent::build::topology::topology_extensions_from_runtime(
            runtime, &parent, caller_id, None,
        )?
        .registrations()
        .to_vec(),
    )
}

struct ScriptedChildRuntimeFactory(Arc<ScriptedChildBinding>);
impl crate::hosted::agent::children::runtime_factory::ChildRuntimeFactory
    for ScriptedChildRuntimeFactory
{
    fn bind<'a>(
        &'a self,
        request: crate::hosted::agent::children::runtime_factory::ChildRuntimeRequest<'a>,
    ) -> crate::hosted::agent::children::runtime_factory::ChildRuntimeFuture<'a> {
        Box::pin(async move {
            (self.0)(request.agent_id, request.path, request.parent.state_roots())
                .map_err(CliFailure::from)
        })
    }
}

struct ScriptedTurnObserver(Arc<dyn Fn(HostWorkflow, HostBoundary) + Send + Sync>);
impl super::TurnObserver for ScriptedTurnObserver {
    fn observe(&self, boundary: HostBoundary) {
        (self.0)(HostWorkflow::SendNow, boundary);
    }
}

/// Constructs repository-only authority; no constructor exists in production builds.
#[must_use]
pub fn registered_authority(
    provider: plakous::subscriptions::NativeProvider,
) -> super::HostTargetAuthority {
    super::HostTargetAuthority::Registered {
        provider,
        token: super::RegisteredRuntimeAuthority(()),
    }
}

/// A fixture-owned switchable route. Roots hold only an immutable factory Arc.
#[derive(Clone)]
#[cfg(test)]
pub struct SwitchableChildRuntime {
    state: Arc<Mutex<ChildBindings>>,
}
#[cfg(test)]
struct ChildBindings {
    base: Arc<ScriptedChildBinding>,
    next_id: u64,
    overrides: Vec<(u64, Arc<ScriptedChildBinding>)>,
}
#[cfg(test)]
impl SwitchableChildRuntime {
    /// Create a fixture-owned base registration without changing any product roots.
    #[must_use]
    pub fn new(binding: Arc<ScriptedChildBinding>) -> Self {
        Self {
            state: Arc::new(Mutex::new(ChildBindings {
                base: binding,
                next_id: 0,
                overrides: Vec::new(),
            })),
        }
    }
    /// Install this factory into owned roots; other roots and registrations remain
    /// untouched. The returned roots retain an immutable factory handle.
    #[must_use]
    pub fn with_roots(
        &self,
        roots: crate::hosted::agent::ProductStateRoots,
    ) -> crate::hosted::agent::ProductStateRoots {
        roots.with_child_runtime_factory(Arc::new(self.clone()))
    }
    /// Override the base until the guard drops. Nested guards remove only their
    /// own registration, never restore a stale snapshot of another override.
    #[must_use]
    pub fn install(&self, binding: Arc<ScriptedChildBinding>) -> ChildRuntimeGuard {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id = state.next_id;
        state.next_id += 1;
        state.overrides.push((id, binding));
        ChildRuntimeGuard {
            state: self.state.clone(),
            id,
        }
    }
}
#[cfg(test)]
impl crate::hosted::agent::children::runtime_factory::ChildRuntimeFactory
    for SwitchableChildRuntime
{
    fn bind<'a>(
        &'a self,
        request: crate::hosted::agent::children::runtime_factory::ChildRuntimeRequest<'a>,
    ) -> crate::hosted::agent::children::runtime_factory::ChildRuntimeFuture<'a> {
        let binding = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state
                .overrides
                .last()
                .map_or_else(|| state.base.clone(), |(_, binding)| binding.clone())
        };
        Box::pin(async move {
            binding(request.agent_id, request.path, request.parent.state_roots())
                .map_err(CliFailure::from)
        })
    }
}
/// Removes its own override, not a stale snapshot of another registration.
#[cfg(test)]
pub struct ChildRuntimeGuard {
    state: Arc<Mutex<ChildBindings>>,
    id: u64,
}
#[cfg(test)]
impl Drop for ChildRuntimeGuard {
    fn drop(&mut self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .overrides
            .retain(|(id, _)| *id != self.id);
    }
}

/// Runs a future to its end from synchronous test code, which the host loop
/// and its fixtures are: on a shared test runtime, from a separate thread when
/// the caller is itself on a runtime.
#[cfg(any(test, feature = "test-support"))]
pub trait BlockOn: Future + Send + Sized
where
    Self::Output: Send,
{
    /// Blocks the calling thread until the future completes.
    #[allow(
        clippy::expect_used,
        reason = "a test runtime that cannot start, or a blocked future that panicked, fails its test"
    )]
    fn block(self) -> Self::Output {
        static RUNTIME: std::sync::OnceLock<tokio::runtime::Runtime> = std::sync::OnceLock::new();
        let runtime = RUNTIME.get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("test runtime")
        });
        if tokio::runtime::Handle::try_current().is_err() {
            return runtime.block_on(self);
        }
        thread::scope(|scope| {
            scope
                .spawn(|| runtime.block_on(self))
                .join()
                .expect("blocked test future panicked")
        })
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<F> BlockOn for F
where
    F: Future + Send,
    F::Output: Send,
{
}

/// [`BlockOn`] for a future that is not `Send`, from a thread outside any
/// runtime.
#[cfg(any(test, feature = "test-support"))]
pub trait BlockHere: Future + Sized {
    /// Blocks the calling thread, which must not be on a runtime.
    #[allow(
        clippy::expect_used,
        reason = "a test runtime that cannot start fails its test"
    )]
    fn block_here(self) -> Self::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(self)
    }
}

#[cfg(any(test, feature = "test-support"))]
impl<F: Future> BlockHere for F {}

/// A stop ticket, for a test that builds a [`StopSession`] intent itself.
///
/// [`StopSession`]: plakous_host_protocol::SessionIntent::StopSession
#[must_use]
#[cfg(test)]
pub fn stop_ticket() -> plakous_host_protocol::StopTicket {
    let (sender, _receiver) =
        plakous_host_protocol::intent_channel::<plakous_host_protocol::Core>();
    sender
        .request_stop()
        .unwrap_or_else(|_| unreachable!("the receiver is alive"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "deterministic factory-boundary fixture")]
mod factory_boundary_tests {
    use super::*;
    #[test]
    fn a_profile_registration_only_substitutes_its_exact_route() {
        let home = tempfile::tempdir().unwrap();
        let (_, scripted) = super::super::test_support::fresh_injected_attached_host(home.path());
        let mut scoped = scripted.with_source_release_delay(Duration::ZERO);
        let runtime = Arc::clone(&scripted.runtime);
        Arc::get_mut(&mut scoped).unwrap().profile_route = Some(ScriptedProfileRoute::new(
            "codex".to_owned(),
            "offline-loopback-v1".to_owned(),
            Arc::new(move |role, _| runtime(role)),
        ));
        let factory = &*scoped;
        let standard = crate::hosted::binding::TargetSelection::Native;
        assert!(
            factory
                .target_binding_for("codex", "offline-loopback-v1", &standard, None)
                .unwrap()
                .is_some()
        );
        assert!(
            factory
                .target_binding_for("codex", "real-model", &standard, None)
                .unwrap()
                .is_none()
        );
        assert!(
            factory
                .target_binding_for("claude", "offline-loopback-v1", &standard, None)
                .unwrap()
                .is_none()
        );
        assert!(
            factory
                .target_binding_for(
                    "codex",
                    "offline-loopback-v1",
                    &crate::hosted::binding::TargetSelection::NativePriority,
                    None,
                )
                .is_err()
        );
        let cloned = scoped.with_source_release_delay(Duration::ZERO);
        assert!(Arc::ptr_eq(
            cloned.profile_route.as_ref().unwrap(),
            scoped.profile_route.as_ref().unwrap()
        ));
    }

    #[test]
    fn absent_child_and_turn_observers_do_not_inherit_another_registration() {
        let home = tempfile::tempdir().unwrap();
        let (mut config, scripted) =
            super::super::test_support::fresh_injected_attached_host(home.path());
        let inherited = SwitchableChildRuntime::new(Arc::new(|_, _, _| Err("inherited".into())));
        let roots = inherited.with_roots(config.state_roots.clone());
        config.state_roots = roots.clone();
        let factory: &dyn RuntimeFactory<TestExtension> = &*scripted;
        factory.configure(&mut config);
        assert!(!Arc::ptr_eq(
            &roots.child_runtime_factory(),
            &config.state_roots.child_runtime_factory()
        ));
        assert!(Arc::ptr_eq(
            &roots.child_runtime_factory(),
            &roots.clone().child_runtime_factory()
        ));
        assert!(factory.turn_observer("ordinary prompt").is_none());
        assert!(
            factory
                .turn_observer(super::super::COMPLETION_WINS_QUIT_PROMPT)
                .is_some()
        );
        let production: &dyn RuntimeFactory<TestExtension> =
            &super::super::ProductionRuntimeFactory;
        assert!(
            production
                .turn_observer(super::super::COMPLETION_WINS_QUIT_PROMPT)
                .is_none()
        );
    }
    #[test]
    fn scripted_profile_api_builds_do_not_replace_the_real_binder_or_record_native_builds() {
        use crate::hosted::binding::{
            OpenRouterRoutingSelection, ProtocolSelection, TargetSelection, WireBinding,
        };
        use crate::hosted::topology_runtime::TopologyHubAttach;
        let home = tempfile::tempdir().unwrap();
        let (config, scripted) =
            super::super::test_support::fresh_injected_attached_host(home.path());
        let factory: &dyn RuntimeFactory<TestExtension> = &*scripted;
        let mut record = config.session.clone();
        record.target_selection = TargetSelection::OpenRouter {
            wire: WireBinding::resolve(ProtocolSelection::Auto),
            routing: OpenRouterRoutingSelection::GatewayManaged,
        };
        record.model = Some("offline/no-credential".into());
        let executor = plakous::application::ApplicationExecutor::new().unwrap();
        let result = executor
            .block_on(factory.api_runtime(
                &config,
                &record,
                false,
                TopologyHubAttach::LookupOnly,
                None,
                &mut None,
            ))
            .unwrap();
        assert!(
            result.is_err(),
            "the real binder must refuse absent credentials"
        );
        assert!(scripted.rebind_builds.lock().unwrap().is_empty());
        assert!(
            factory
                .rebind_runtime(
                    &config,
                    None,
                    TopologyHubAttach::LookupOnly,
                    false,
                    &mut Vec::new()
                )
                .block_here()
                .0
                .is_ok()
        );
        assert!(scripted.rebind_builds.lock().unwrap().is_empty());
        assert!(
            factory
                .rebind_runtime(
                    &config,
                    None,
                    TopologyHubAttach::LookupOnly,
                    true,
                    &mut Vec::new()
                )
                .block_here()
                .0
                .is_ok()
        );
        assert_eq!(scripted.rebind_builds.lock().unwrap().len(), 1);
    }
}
