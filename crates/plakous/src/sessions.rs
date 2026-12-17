//! High-level durable agent-session workflows.
//!
//! Consumers operate on exact [`SessionLocator`](crate::sessions::SessionLocator) values and typed reports. The
//! row store, writer generation, and backend representation
//! remain private to this service.
//!
//! Low-level persistence and the private driver locator are deliberately
//! absent. Fork and rebind publication is read from the change feed, not a
//! separate cross-store receipt reconciliation API.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

#[cfg(test)]
use plakous_agent::CommandId;
use plakous_agent::internal::facade_support::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason,
    AgentSessionEndpointError, CompactionSummary, DriverState, SessionStoreOrigin,
    agent_builder_adapter_profile, agent_builder_target_authority, agent_checkpoint,
    agent_store_origin, checkpoint_instruction_sources, checkpoint_job_config,
    checkpoint_registers_tool,
};
use plakous_agent::internal::rows::{OpenedRows, RowStore, SessionState};
use plakous_agent::internal::{
    ArchiveSession, DeleteSession, DurableEffectEvidenceRecoveryOutcome,
    DurableEffectEvidenceRecoveryRequest, DurableRuntimeBranchOutcome, DurableRuntimeOpen,
    DurableSessionAddress, DurableSessionRuntime, RecoveryAction, RecoveryObligation,
    RuntimeLifecycle, RuntimeWorkingRoot, WorkingRecoveryPhase,
};
use plakous_agent::{
    Agent, AgentBuilder, AgentError, AgentErrorKind, RecoveredTurnHandle, UserInput,
};
use plakous_model::{
    Actor, BranchId, CallId, CheckpointId, ContextStatus, Digest, EffectiveProviderConfigurationId,
    EntryId, ModelAdapterProfileId, ModelFamilyId, ModelId, OutputBoundDisposition, ProtocolId,
    Provenance, RouteId, SelectedProviderConfigurationId, SessionId, Timestamp, ToolName, TurnId,
};
use plakous_tools::{ToolExecutorId, ToolOutcome};

/// Schema version of the SQLite runtime store this build reads and writes.
/// A product keys its state directory by it and by [`RUNTIME_FORMAT_CUT`].
#[cfg(not(target_arch = "wasm32"))]
pub const RUNTIME_STORE_SCHEMA_VERSION: i64 =
    plakous_agent::internal::rows::ROW_SCHEMA_REVISION as i64;
/// Last declared runtime format cut; encoding-epoch bumps do not move it.
pub const RUNTIME_FORMAT_CUT: u32 = 42;
/// Encoding epoch of newly published runtime rows.
pub const RUNTIME_FORMAT_EPOCH: u32 = plakous_agent::internal::rows::ROW_FORMAT_EPOCH;

mod attached;

/// Repository-only read-only reload diagnostics; not supported public API.
#[cfg(not(target_arch = "wasm32"))]
#[doc(hidden)]
pub mod rehearsal;

fn require_export_job_terminals(may_be_running: bool) -> Result<(), AgentSessionsError> {
    if may_be_running {
        return Err(AgentSessionsError::new(
            AgentSessionsErrorKind::UnsettledProcesses,
            "background process outcomes are not settled; resume the session and send a prompt to deliver their notices before exporting",
        ));
    }
    Ok(())
}
mod backend;
mod store;

/// Repository-only access to the store for conformance and crash tests.
#[cfg(feature = "test-support")]
#[doc(hidden)]
pub mod test_support {
    #[cfg(not(target_arch = "wasm32"))]
    pub use super::store::{MemoryFeedLimits, MemoryStoreLimits, SqliteRowStore, commit_trace};
}
pub mod feed;
pub use backend::{SessionBackend, SessionStoreBound, SessionStoreBoundUsage};
mod call_detail;
pub use call_detail::{
    MAX_CALL_DETAIL_SIDE_BYTES, SessionCallDetail, SessionCallDetailOutcome, SessionCallDetailText,
};
mod error;
mod portable;
pub use portable::PortableSessionHistory;
mod read;
mod transcript;
pub use transcript::{
    SessionTranscriptItem, SessionTranscriptPart, SessionTranscriptSource, SessionTranscriptTail,
};
mod presentation;
mod registry;
#[doc(hidden)]
pub use presentation::FrozenSessionPresentation;
mod types;
pub use attached::OpenedSession;
pub use error::{AgentSessionsError, SessionStoreAdmission, SessionStorePressure};
use error::{runtime_error, store_error};
use read::{committed_compaction_facts, history_page_preflight, project_history_page};
use registry::{DriverRegistry, SessionBranchKey};
pub use types::{
    AgentSessionsErrorKind, ArchiveSessionReport, ArchivedSessionReport, ArtifactPortability,
    CompactReason, CompactSessionOutcome, CompactSessionRequest, ContextQuery,
    ContextStatusRequest, CreateSessionOutcome, CreateSessionRequest, DeleteSessionReport,
    ForkSessionOutcome, ForkSessionRequest, OpenSessionOutcome, OpenSessionRequest,
    PruneHistoryOutcome, PruneHistoryReport, RebindRefused, RebindSessionOutcome,
    RebindSessionRequest, RebindToolTransition, ReclaimReport, RecoverEffectEvidenceOutcome,
    RecoverEffectEvidenceRequest, RecoveryObligationReport, RecoveryRequiredReport,
    SESSION_HISTORY_VISIBILITY_REVISION, SessionBindingReport, SessionContextStatus,
    SessionContextStatusKind, SessionEffectEvidence, SessionHistoryCompaction,
    SessionHistoryCompactionPass, SessionHistoryCursor, SessionHistoryDirection,
    SessionHistoryItem, SessionHistoryPageOutcome, SessionHistoryPageRequest,
    SessionHistoryResnapshot, SessionHistoryToolBlock, SessionHistoryVisibility, SessionLocator,
    SessionOperationId, SessionRecoveryAction, SessionRecoveryPhase, SessionTargetBinding,
    SessionWorkflowUnavailable,
};

const fn runtime_can_restore_phase(phase: SessionRecoveryPhase) -> bool {
    matches!(
        phase,
        SessionRecoveryPhase::EffectDecision | SessionRecoveryPhase::HostedContinuation
    )
}

const MAX_OPERATION_ID_BYTES: usize = 128;

/// Exact current runtime construction request.
///
/// The builder is never allowed to replace persisted history, plan, model, or
/// tool defaults. It is not external-authority evidence; the private runtime
/// must compare it with the historical manifest and a separate Plakous-owned
/// fresh admission before ordinary execution can start.
pub struct SessionRuntimeBinding {
    builder: AgentBuilder,
}

/// Advisory destination capacity, never request admission.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionInputWindow {
    /// Exact destination route.
    pub route: String,
    /// Reported total window, if known.
    pub total_window: Option<u64>,
    /// Input ceiling after the configured output reservation, if known.
    pub admitted_input: Option<u64>,
}

impl SessionRuntimeBinding {
    /// Carries the host's open-time interruption into the runtime builder.
    #[doc(hidden)]
    #[must_use]
    pub fn with_recovery_interrupt(mut self, interrupt: plakous_model::CancellationToken) -> Self {
        self.builder = self.builder.with_recovery_interrupt(interrupt);
        self
    }

    /// Non-secret data-only construction facts for host qualification.
    /// This hidden host-layer seam carries no embedder stability claim.
    ///
    /// # Errors
    /// Returns tool identity or compiler inspection failures.
    #[doc(hidden)]
    pub fn inspection_facts(&self) -> Result<serde_json::Value, AgentSessionsError> {
        plakous_agent::internal::facade_support::agent_builder_binding_facts(&self.builder)
            .map_err(|error| runtime_error(&error))
    }
    /// Shares the host's request slots across opens and runtime refreshes.
    #[doc(hidden)]
    #[must_use]
    pub fn with_request_slots(mut self, slots: crate::agent::RequestSlots) -> Self {
        self.builder = self.builder.request_slots(slots);
        self
    }

    /// Installs this node's explicit runner backend and executor. No other
    /// session's execution authority changes.
    #[doc(hidden)]
    #[must_use]
    pub fn with_runner_services(
        mut self,
        services: plakous_tools::internal::runner::RunnerServices,
    ) -> Self {
        self.builder = plakous_agent::internal::select_runner_services(self.builder, services);
        self
    }
    /// Installs a wasm32 host's runner backend: this node's tools run on
    /// that runner over the builder's workspace, whose root and cwd the
    /// runner already validated as canonical. Each effect is awaited on the
    /// agent's scoped runtime; no job events are followed off-turn.
    #[cfg(target_arch = "wasm32")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_runner_backend(
        mut self,
        backend: Arc<plakous_tools::internal::runner::RunnerBackend>,
    ) -> Self {
        self.builder = plakous_agent::internal::select_runner_backend(self.builder, backend);
        self
    }
    /// The configured route's total window (when reported) and input ceiling,
    /// after this builder's shared-window output reservation. This advisory
    /// snapshot is not request admission or a token measurement.
    #[must_use]
    pub fn input_window(&self) -> SessionInputWindow {
        let capacity =
            plakous_agent::internal::facade_support::agent_builder_input_window(&self.builder);
        SessionInputWindow {
            route: self.target_binding().route().as_str().to_owned(),
            total_window: capacity.and_then(|c| c.0),
            admitted_input: capacity.map(|c| c.1),
        }
    }

    /// Shares a host process registry across runtime opens and same-branch refreshes.
    #[must_use]
    pub fn with_job_host(mut self, host: Arc<dyn plakous_tools::JobHost>) -> Self {
        self.builder = self.builder.job_host(host);
        self
    }

    /// Sets the live compaction scheduling override for this exact binding.
    #[must_use]
    pub fn with_compaction_trigger_percent(
        mut self,
        policy: crate::agent::CompactionTriggerPolicy,
    ) -> Self {
        self.builder = self.builder.compaction_trigger_percent(Some(policy));
        self
    }

    /// Test stand-in for a local daemon or paired runner. Transfer still
    /// requires the job host `with_job_host` installs. Production hosts do
    /// not call this.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_retained_jobs_for_test(mut self) -> Self {
        self.builder = plakous_agent::internal::retain_jobs_for_test(self.builder);
        self
    }

    /// Binds an exact builder for sealed Plakous-owned revalidation.
    ///
    /// A caller-supplied revalidation witness is intentionally not accepted:
    /// copying facts from a manifest cannot prove fresh auth, workspace, tool,
    /// environment, or policy authority.
    ///
    /// Runner authority is supplied explicitly through node services; this
    /// constructor never consults a process-global selector.
    #[must_use]
    pub fn new(builder: AgentBuilder) -> Self {
        Self { builder }
    }

    /// Copies the source counter into a cleared session without pending notices.
    ///
    /// # Errors
    /// Reports invalid runtime construction inputs.
    pub fn with_job_counter(self, source: &Agent) -> Result<Self, AgentError> {
        let next_id = agent_checkpoint(source).jobs().next_id();
        Ok(Self::new(self.builder.job_counter_seed(next_id)?))
    }

    /// Derives the complete explicit rebind target represented by this runtime.
    #[must_use]
    pub fn target_binding(&self) -> SessionTargetBinding {
        let (protocol, route, model, selected, effective, account) =
            agent_builder_target_authority(&self.builder);
        SessionTargetBinding::new(protocol, route, model, selected, effective, account)
    }

    /// The adapter profile of this runtime's effective configuration.
    ///
    /// This is the template and authority fact. A recompiling configuration
    /// transition may change provider configuration identities and compiled
    /// presentation, and it may not change this profile.
    #[must_use]
    pub fn adapter_profile(&self) -> ModelAdapterProfileId {
        agent_builder_adapter_profile(&self.builder)
    }

    /// Narrows generation limits to the harness compaction bound derived from
    /// this runtime's own output bound and reasoning, which stay unchanged.
    ///
    /// # Errors
    ///
    /// Returns invalid input when the compact output bound is invalid.
    pub fn with_compaction_output_limit(self) -> Result<Self, plakous_model::RequestError> {
        Ok(Self::new(self.builder.with_compaction_generation_limits()?))
    }
}

/// Gives this agent its own tool scheduler instead of the process-wide one.
/// Use when one process runs several concurrent sessions.
///
/// # Errors
///
/// Returns invalid input when the scheduler or runtime budget is invalid.
pub fn isolated_tool_scheduler(builder: AgentBuilder) -> Result<AgentBuilder, AgentSessionsError> {
    use plakous_agent::internal::{ToolRuntimeConfig, ToolScheduler};
    let scheduler = ToolScheduler::new(64).map_err(|error| {
        AgentSessionsError::new(
            AgentSessionsErrorKind::InvalidInput,
            error.message().as_str(),
        )
    })?;
    Ok(builder.tool_scheduler(scheduler, ToolRuntimeConfig::default()))
}

impl fmt::Debug for SessionRuntimeBinding {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionRuntimeBinding")
            .field("builder", &self.builder)
            .finish()
    }
}

/// One high-level application service for durable agent sessions.
///
/// The backend is intentionally erased and private. Consumers never
/// issue a compare-and-swap commit, inspect rows, or manage SQL.
/// [`SessionBackend`] is the only construction seam and keeps those mechanisms
/// crate-owned.
pub struct AgentSessions {
    store: Arc<dyn RowStore>,
    /// The backend's store before this handle's feed wrapper.
    backend: Arc<dyn RowStore>,
    runtime: DurableSessionRuntime,
    drivers: Arc<DriverRegistry>,
    feed: Arc<feed::FeedNotifier>,
    #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
    wasm_line_seed: Option<String>,
}

mod branch;
mod compaction;
mod maintenance;
mod open;
pub use open::OpenVerification;
mod reads;
mod recovery;
#[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
mod wasm_line;

impl AgentSessions {
    /// Composes the high-level workflows over one opaque semantic backend.
    ///
    /// # Errors
    ///
    /// Returns a typed failure if the private runtime cannot be composed.
    pub fn new(backend: SessionBackend) -> Result<Self, AgentSessionsError> {
        let SessionBackend {
            store: backend,
            durability,
            drivers,
            feed,
            #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
            wasm_line_seed,
        } = backend;
        let store = feed::NotifyingStore::wrap(Arc::clone(&backend), Arc::clone(&feed), None);
        let runtime = DurableSessionRuntime::current(Arc::clone(&store), durability)
            .map_err(|error| runtime_error(&error))?;
        Ok(Self {
            store,
            backend,
            runtime,
            drivers,
            feed,
            #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
            wasm_line_seed,
        })
    }

    /// This service as one host handle uses it: a store wait for capacity
    /// that a workflow or agent started through the returned handle stops
    /// once `interrupt` reports true. The probe is read-only and never
    /// authorizes a write. Every handle shares the backend, its drivers and
    /// its change feed; each keeps its own interrupt. An agent's own
    /// interrupt is bound on the agent.
    #[must_use]
    pub fn with_storage_interrupt(&self, interrupt: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        let store = feed::NotifyingStore::wrap(
            Arc::clone(&self.backend),
            Arc::clone(&self.feed),
            Some(interrupt),
        );
        Self {
            runtime: self.runtime.with_store(Arc::clone(&store)),
            store,
            backend: Arc::clone(&self.backend),
            drivers: Arc::clone(&self.drivers),
            feed: Arc::clone(&self.feed),
            #[cfg(all(target_arch = "wasm32", feature = "sessions-wasm-sql"))]
            wasm_line_seed: self.wasm_line_seed.clone(),
        }
    }

    /// Reads the backend's aggregate retention usage, one reading per bound
    /// (checkpoints, item parts, item bytes), against the limits it was opened with.
    ///
    /// # Errors
    /// Returns a typed backend failure.
    pub async fn store_usage(&self) -> Result<[SessionStoreBoundUsage; 3], AgentSessionsError> {
        self.backend
            .usage()
            .await
            .map(SessionStoreBoundUsage::readings)
            .map_err(store_error)
    }

    async fn attach(
        &self,
        operation_id: SessionOperationId,
        agent: Agent,
    ) -> Result<OpenedSession, AgentSessionsError> {
        let binding = SessionBindingReport::from_checkpoint(&agent_checkpoint(&agent));
        let registration = match self.drivers.register(operation_id, &agent) {
            Ok(registration) => registration,
            Err(error) => {
                agent
                    .shutdown()
                    .await
                    .map_err(|shutdown| runtime_error(&shutdown))?;
                return Err(error);
            }
        };
        Ok(OpenedSession::new(agent, binding, registration))
    }

    async fn load_exact(
        &self,
        requested: SessionLocator,
        _operation: &'static str,
    ) -> Result<ExactSource, AgentSessionsError> {
        let loaded = self
            .store
            .open(requested.session_id)
            .await
            .map_err(|error| store_error(error).for_session(requested.session_id))?;
        ExactSource::validate(requested, &loaded)
    }

    async fn load_recovery_required(
        &self,
        locator: SessionLocator,
    ) -> Result<RecoveryRequiredReport, AgentSessionsError> {
        self.load_exact(locator, "recovery")
            .await?
            .recovery_report()
            .ok_or_else(|| {
                AgentSessionsError::new(
                    AgentSessionsErrorKind::Integrity,
                    "runtime recovery receipt did not name a working checkpoint",
                )
            })
    }

    async fn map_branch_runtime_error(
        &self,
        source: SessionLocator,
        error: &AgentError,
    ) -> AgentSessionsError {
        if ((error.kind() == AgentErrorKind::Session && agent_store_origin(error).is_none())
            || matches!(
                agent_store_origin(error),
                Some(SessionStoreOrigin::NotFound | SessionStoreOrigin::Pruned)
            ))
            && let Err(stale) = self.load_exact(source, "branch_error_check").await
        {
            return stale;
        }
        runtime_error(error).for_session(source.session_id)
    }
}

fn compaction_pending_user_input(
    reason: CompactReason,
    qualification: ContextQuery,
) -> Result<Option<UserInput>, AgentSessionsError> {
    match qualification {
        ContextQuery::Current => Ok(None),
        ContextQuery::WithPendingUserInput(input) if reason == CompactReason::Scheduled => {
            Ok(Some(input))
        }
        ContextQuery::WithPendingUserInput(_) => Err(AgentSessionsError::new(
            AgentSessionsErrorKind::InvalidInput,
            "pending-input compaction qualification requires the scheduled reason",
        )),
    }
}

fn validate_compaction_operation_id(
    operation_id: &SessionOperationId,
) -> Result<(), AgentSessionsError> {
    if operation_id.as_str().ends_with(":placeholders") {
        return Err(AgentSessionsError::new(
            AgentSessionsErrorKind::InvalidInput,
            "compaction operation ID suffix :placeholders is reserved",
        ));
    }
    Ok(())
}

fn validate_compaction_source(
    expected: SessionLocator,
    source: DurableSessionAddress,
) -> Result<SessionLocator, AgentSessionsError> {
    let source = SessionLocator::from_durable(source);
    if source != expected {
        return Err(AgentSessionsError::new(
            AgentSessionsErrorKind::Integrity,
            "runtime compaction receipt disagrees with its exact source",
        ));
    }
    Ok(source)
}

fn validate_compaction_publication(
    expected: SessionLocator,
    source: DurableSessionAddress,
    target: DurableSessionAddress,
) -> Result<(SessionLocator, SessionLocator), AgentSessionsError> {
    let source = validate_compaction_source(expected, source)?;
    let target = SessionLocator::from_durable(target);
    if (target.session_id, target.branch_id) != (expected.session_id, expected.branch_id) {
        return Err(AgentSessionsError::new(
            AgentSessionsErrorKind::Integrity,
            "runtime compaction receipt crossed its bound session branch",
        ));
    }
    Ok((source, target))
}

impl fmt::Debug for AgentSessions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AgentSessions")
            .field("store", &"<semantic session store>")
            .finish_non_exhaustive()
    }
}

struct ExactSource {
    locator: SessionLocator,
    session_revision: plakous_agent::internal::SessionRevision,
    checkpoint: Box<DriverState>,
}

impl ExactSource {
    fn validate(
        requested: SessionLocator,
        loaded: &OpenedRows,
    ) -> Result<Self, AgentSessionsError> {
        let session = &loaded.session;
        if session.session != requested.session_id || session.state != SessionState::Live {
            return Err(AgentSessionsError::new(
                AgentSessionsErrorKind::Integrity,
                "store returned an unrelated or inactive session",
            ));
        }
        let current = SessionLocator::new(session.session, session.branch, session.head.checkpoint);
        if current != requested {
            return Err(AgentSessionsError::stale(current));
        }
        Ok(Self {
            locator: requested,
            session_revision: session.topology,
            checkpoint: DriverState::from_rows(loaded)
                .map(Box::new)
                .map_err(|error| runtime_error(&error).for_session(session.session))?,
        })
    }

    fn recovery_report(&self) -> Option<RecoveryRequiredReport> {
        RecoveryRequiredReport::from_checkpoint(self.locator, &self.checkpoint)
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "session workflow integration tests keep each complete fault/publication scenario together"
)]
mod tests;

/// Unsupported implementation bridge for process-local hosting capabilities.
#[doc(hidden)]
pub mod internal {
    /// Captures only the selected model's content-free, exact-route probe.
    #[must_use]
    pub fn reachability_probe(
        runtime: &super::SessionRuntimeBinding,
    ) -> Option<plakous_model::ReachabilityProbe> {
        plakous_agent::internal::facade_support::agent_builder_reachability_probe(&runtime.builder)
    }
}
