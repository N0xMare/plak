//! Narrow implementation bridge for the high-level `plakous::sessions` facade.
//!
//! This module is not an embedder API. It lets the facade translate private
//! runtime authority into its smaller session workflow without adding public
//! accessors to [`crate::Agent`] or [`crate::AgentError`].

use std::sync::Arc;

/// Seeds validated session-owned named state at the new session's genesis.
#[must_use]
pub fn agent_builder_with_named_state(
    builder: AgentBuilder,
    state: crate::manifest::NamedState,
) -> AgentBuilder {
    builder.seed_named_state(state)
}

/// Records the provenance of the new line a durable genesis starts.
#[must_use]
pub fn agent_builder_with_line_origin(
    builder: AgentBuilder,
    origin: crate::session::LineOrigin,
) -> AgentBuilder {
    builder.with_line_origin(origin)
}

/// Whether the builder installs a host-owned process registry.
#[must_use]
pub fn agent_builder_has_job_host(builder: &AgentBuilder) -> bool {
    builder.has_job_host()
}

/// Data-only construction facts for host qualification; no admission authority.
///
/// # Errors
/// Returns serialization or tool-identity failures.
pub fn agent_builder_binding_facts(
    builder: &AgentBuilder,
) -> Result<serde_json::Value, AgentError> {
    builder.binding_inspection_facts()
}

use crate::internal::{Agent, AgentBuilder, AgentError, SessionStoreCapacity, SessionStoreError};
pub use crate::internal::{
    AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason,
    AgentSessionEndpoint, AgentSessionEndpointError, CompactionRung, CompactionSummary,
    DriverState, ModelRouteBinding, WeakAgentSessionEndpoint,
};
pub use crate::runtime::feed_views::{
    FeedOperationCall, checkpoint_completed_terminal_source, checkpoint_operation_call,
    checkpoint_retained_turn_terminal, checkpoint_turn_terminal, row_completed_effect,
    row_operation_call, row_turn_terminal,
};
use plakous_model::{
    Digest, EffectiveProviderConfigurationId, ModelId, ProtocolId, RouteId,
    SelectedProviderConfigurationId,
};

/// Advisory configured window and reserved input ceiling; no request admission.
#[must_use]
pub fn agent_builder_input_window(builder: &AgentBuilder) -> Option<(Option<u64>, u64)> {
    builder.session_input_window()
}

/// The adapter profile this builder's effective configuration names.
///
/// Template and authority comparison uses this fact. It is not a provider
/// configuration identity and does not change when only catalog presentation
/// is recompiled.
#[must_use]
pub fn agent_builder_adapter_profile(
    builder: &AgentBuilder,
) -> plakous_model::ModelAdapterProfileId {
    builder.adapter_profile()
}

/// Projects reconstruction-safe target identity from an exact runtime builder.
#[must_use]
pub fn agent_builder_target_authority(
    builder: &AgentBuilder,
) -> (
    ProtocolId,
    RouteId,
    ModelId,
    SelectedProviderConfigurationId,
    EffectiveProviderConfigurationId,
    Digest,
) {
    builder.session_target_authority()
}

/// Facade-relevant classification of an originating semantic-store refusal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionStoreOrigin {
    /// The selected semantic authority is absent or archived.
    NotFound,
    /// The selected checkpoint was superseded history that retention has
    /// reclaimed.
    Pruned,
    /// An idempotency identity is occupied by different semantic bytes.
    IdentityConflict,
    /// Revision or writer authority was refused.
    Ownership,
    /// The branch is not its line's head: it is read-only history.
    NotLineHead,
    /// A retention bound refused the write; deleting sessions frees it.
    Capacity(SessionStoreCapacity),
    /// Physical storage is exhausted, not a logical retention bound.
    StorageFull,
    /// Another connection held the backend, or its request queue was full.
    Busy,
    /// Backend availability or shutdown prevented the operation.
    Unavailable,
    /// The store rejected the caller's semantic input for this closed reason.
    InvalidInput(crate::session::StoreInvalidReason),
    /// Persistent data uses a schema or codec unsupported by this release.
    UnsupportedPersistence,
    /// Stored semantics failed an integrity check.
    Integrity,
    /// A head still has a job row without terminal evidence.
    RunningJobs,
}

/// Returns an agent's full checkpoint only to the facade implementation.
#[must_use]
pub fn agent_checkpoint(agent: &Agent) -> Arc<DriverState> {
    agent.checkpoint()
}

/// Reads the construction-bound process budgets from an exact checkpoint.
///
/// # Errors
/// Returns an incompatible-session error when the stored environment is invalid.
pub fn checkpoint_job_config(
    checkpoint: &DriverState,
) -> Result<plakous_tools::JobConfig, AgentError> {
    crate::runtime::stored_job_config(checkpoint.tools().environment().bytes())
}

/// Reads the instruction sources an exact checkpoint was compiled from.
///
/// # Errors
/// Returns an incompatible-session error when the stored plan is unreadable.
pub fn checkpoint_instruction_sources(
    checkpoint: &DriverState,
) -> Result<Vec<crate::ResolvedContextSourceFact>, AgentError> {
    checkpoint_harness_plan(checkpoint).map(|plan| plan.instructions().sources().to_vec())
}

/// Rehydrates construction data for host inspection, without runtime authority.
///
/// # Errors
/// Returns an incompatible-session error for unreadable or unsupported plans.
pub fn checkpoint_harness_plan(
    checkpoint: &DriverState,
) -> Result<crate::ResolvedHarnessPlan, AgentError> {
    stored_harness_plan(checkpoint.harness_plan_component())
}

/// Rehydrates the plan from the binding-only projection.
///
/// # Errors
/// Returns an incompatible-session error for unreadable or unsupported plans.
pub fn stored_harness_plan(
    component: &crate::manifest::ReconstructiveComponent,
) -> Result<crate::ResolvedHarnessPlan, AgentError> {
    crate::manifest::rehydrate_stored_plan(component).map_err(|error| {
        AgentError::new(
            crate::AgentErrorKind::IncompatibleSession,
            format!("stored harness plan is unreadable: {error}"),
        )
    })
}

/// Whether an exact checkpoint's frozen tool registry registers `name`.
///
/// # Errors
/// Returns an incompatible-session error when the stored registry is
/// unreadable or carries an unsupported descriptor revision.
pub fn checkpoint_registers_tool(
    checkpoint: &DriverState,
    name: &plakous_model::ToolName,
) -> Result<bool, AgentError> {
    let registry = checkpoint.tools().registry();
    let unreadable = |_| {
        AgentError::new(
            crate::AgentErrorKind::IncompatibleSession,
            "stored tool registry is unreadable",
        )
    };
    let descriptor = match registry.codec_revision() {
        plakous_tools::TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION => {
            plakous_tools::FrozenToolRegistryDescriptor::decode_v1(registry.bytes())
                .map_err(unreadable)?
        }
        plakous_tools::TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION => {
            plakous_tools::FrozenToolRegistryDescriptor::decode_v2(registry.bytes())
                .map_err(unreadable)?
        }
        _ => {
            return Err(AgentError::new(
                crate::AgentErrorKind::IncompatibleSession,
                "stored tool registry revision is unsupported",
            ));
        }
    };
    Ok(descriptor.executor_id_for_name(name).is_some())
}

/// Returns the private-driver inspection endpoint only to facade composition.
#[must_use]
pub fn agent_session_endpoint(agent: &Agent) -> AgentSessionEndpoint {
    agent.session_endpoint()
}

/// Classifies an agent failure's semantic-store origin, when present.
#[must_use]
pub fn agent_store_origin(error: &AgentError) -> Option<SessionStoreOrigin> {
    error.store_error().map(session_store_origin)
}

/// Classifies a direct semantic-store refusal for facade-safe translation.
#[must_use]
pub const fn session_store_origin(error: SessionStoreError) -> SessionStoreOrigin {
    match error {
        SessionStoreError::NotFound | SessionStoreError::Archived => SessionStoreOrigin::NotFound,
        SessionStoreError::Pruned => SessionStoreOrigin::Pruned,
        SessionStoreError::IdentityConflict => SessionStoreOrigin::IdentityConflict,
        SessionStoreError::Conflict
        | SessionStoreError::FenceSuperseded
        | SessionStoreError::StoreOwned => SessionStoreOrigin::Ownership,
        SessionStoreError::NotLineHead => SessionStoreOrigin::NotLineHead,
        SessionStoreError::Capacity(capacity) => SessionStoreOrigin::Capacity(capacity),
        SessionStoreError::StorageFull => SessionStoreOrigin::StorageFull,
        SessionStoreError::BackendBusy => SessionStoreOrigin::Busy,
        SessionStoreError::BackendUnavailable | SessionStoreError::Shutdown => {
            SessionStoreOrigin::Unavailable
        }
        SessionStoreError::Invalid(reason) => SessionStoreOrigin::InvalidInput(reason),
        SessionStoreError::UnsupportedSchema
        | SessionStoreError::UnsupportedCodec
        | SessionStoreError::UnsupportedRuntimeEpoch(_)
        | SessionStoreError::UnsupportedFeedVersion(_) => {
            SessionStoreOrigin::UnsupportedPersistence
        }
        SessionStoreError::Corrupt(_) => SessionStoreOrigin::Integrity,
        SessionStoreError::RunningJobs => SessionStoreOrigin::RunningJobs,
    }
}

/// The observation a live `ToolStarted` event carries for `call`, read from
/// committed history: identical to the live one whenever the arguments fit
/// the history redaction window, and never redacting more than that window
/// of any one string.
#[must_use]
pub fn history_tool_call_observation(
    call: &plakous_model::ToolCallBlock,
) -> crate::ToolCallObservation {
    crate::runtime::history_tool_call_observation(call)
}

/// The observation a live `ToolCompleted` event carries for `result`, read
/// from committed history under the same window as
/// [`history_tool_call_observation`].
#[must_use]
pub fn history_tool_result_observation(
    result: &plakous_model::ToolResultBlock,
    subject: Option<&str>,
) -> crate::ToolResultObservation {
    crate::runtime::history_tool_result_observation_with_subject(result, subject)
}

/// Unix milliseconds of the newest operator prompt or steer in `agent`'s
/// committed canonical history, from its `UUIDv7` entry identity; `None` when
/// no such entry carries a time.
#[must_use]
pub fn last_operator_input_unix_ms(agent: &Agent) -> Option<u64> {
    crate::runtime::last_operator_input_unix_ms(agent.checkpoint().canonical().history())
}

/// Whether `agent`'s newest finalized provider call is a fold that failed after
/// dispatch: no further paid fold is due on that source before a model round
/// runs or a compaction commits.
#[must_use]
pub fn paid_fold_failed_since_last_round(agent: &Agent) -> bool {
    crate::runtime::paid_fold_failed_since_last_round(&agent.checkpoint())
}

/// Whether `agent`'s committed history holds at least the segment count at
/// which the next round is refused (spec 01 §10.3), read from its current
/// checkpoint.
#[must_use]
pub fn segment_limit_reached(agent: &Agent) -> bool {
    agent.checkpoint().canonical().history().segments().len() >= crate::SEGMENT_REFUSAL_SEGMENTS
}

/// Attaches to `agent`'s live view and returns the committed history at the
/// attachment's cursor with its checkpoint's topology, atomically.
///
/// # Errors
///
/// Returns the attachment's subscriber-admission or view-scope error.
pub fn attach_with_committed_history(
    agent: &Agent,
    request: crate::ViewRequest,
) -> Result<
    (
        crate::ViewAttachment,
        plakous_model::CanonicalHistory,
        crate::manifest::RuntimeTopology,
    ),
    crate::ViewError,
> {
    agent.attach_with_committed_history(request)
}

/// Offline destination-dialect validation before a trusted seed is persisted.
///
/// # Errors
/// Returns a typed construction or replay-decoding refusal; never dispatches.
pub async fn validate_seed_replay(
    builder: &AgentBuilder,
    segments: &[plakous_model::HistorySegment],
) -> Result<(), AgentError> {
    crate::runtime::validate_seed_replay(builder, segments).await
}
