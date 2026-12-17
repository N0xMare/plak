//! Validated, in-memory driver state. The store persists individual rows, not
//! this aggregate. Reopening reconstructs it without executing any operation.

// The persisted fields are the constructor arguments. Only the constructor
// can admit the decoded values, including when nested in another record.
macro_rules! checked_record {
    (
        $(#[doc = $doc:expr])*
        #[derive($($derive:path),*)]
        pub struct $name:ident { $($(#[$attr:meta])* $vis:vis $field:ident: $ty:ty,)* }
        => $constructor:ident
    ) => {
        $(#[doc = $doc])*
        #[derive($($derive),*, serde::Serialize)]
        pub struct $name { $($(#[$attr])* $vis $field: $ty,)* }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Fields { $($(#[$attr])* $field: $ty,)* }
                let Fields { $($field,)* } = Fields::deserialize(deserializer)?;
                checked_record!(@admit $constructor, $($field),*).map_err(serde::de::Error::custom)
            }
        }
    };
    (@admit sealed, $($field:ident),*) => { Self { $($field),* }.check_identity() };
    (@admit $constructor:ident, $($field:ident),*) => { Self::$constructor($($field),*) };
}

mod canonical;
mod components;
mod context_state;
mod hydration;
mod jobs;
mod lifecycle;
pub(crate) mod named_state;
pub use named_state::NamedState;
mod operations;
mod records;
mod revalidation;
pub(crate) use context_state::ResidencySelectionAudit;
pub use context_state::{
    CompactionInvalidation, CompactionProvenance, ContextEvaluationAudit,
    RuntimeCompactionStrategy, RuntimeContextState, RuntimeContextTransition,
    RuntimeContextTransitionKind, SemanticCompactionPublication,
};
#[cfg(test)]
pub(crate) use jobs::fixture_job_owner;
pub use jobs::{JobLedger, JobRow, JobTerminal, JobTerminalStatus, LineJobTerminal};
use operations::validate_composition_graph;

pub use lifecycle::{
    RecoveryAction, RecoveryHandlerSignature, RecoveryObligation, RecoveryObligationKind,
    RuntimeLifecycle, WorkingRecoveryPhase,
};
use lifecycle::{validate_lifecycle, validate_operation_transitions};
pub(crate) use records::RetentionAnchor;
pub use records::RuntimeOperationLedger;
pub use revalidation::{
    RevalidationError, RuntimeRehydration, RuntimeRehydrationError, RuntimeRevalidationWitness,
};
pub(crate) use revalidation::{holds_retired_composition, require_recoverable};

use crate::session::rows::OpenRoot;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::num::NonZeroU64;
use std::sync::Arc;

#[cfg(test)]
use plakous_model::ContextHistoryPlan;
use plakous_model::{
    AttemptId, BranchId, CallId, CanonicalHistory, CheckpointId, CompiledProviderConfiguration,
    ContextAnchor, ConversationView, Digest, DigestAlgorithm, DigestDomain, EntryId,
    HistorySegment, HistorySegmentKind, LineId, LocalDurabilityDisposition, ModelAdapterProfileId,
    ModelCacheAffinity, ModelFamilyId, ModelId, ModelOperationRoot, ProtocolId, ProviderState,
    ReasoningEffortDisposition, ReasoningPolicy, RouteId, SemanticCompactionCut, SessionId,
    SessionWorkflowRootId, StableRequestPrefix, Timestamp, ToolCallBlock, TurnId, Usage,
    WorkingProjection,
};
use plakous_tools::{
    TOOL_EXPOSURE_DESCRIPTOR_CODEC_REVISION, TOOL_EXPOSURE_DESCRIPTOR_V2_CODEC_REVISION,
    TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION, TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION,
};
use thiserror::Error;

use crate::{HARNESS_PLAN_COMPONENT_FORMAT_VERSION, RUNTIME_POLICY_REVISION};
use crate::{HarnessPlanReadiness, ResolvedHarnessPlan, rehydrate_harness_plan};

/// Canonical JSON revision for [`RuntimeContextState`].
pub(crate) const RUNTIME_CONTEXT_STATE_CODEC_REVISION: u32 = 5;
/// Upper bound for admitting one message into history.
pub(crate) const MAX_RUNTIME_CHECKPOINT_BYTES: usize = 16 * 1024 * 1024 + 1024;
/// Maximum encoded bytes for one complete typed context state.
pub(crate) const MAX_RUNTIME_CONTEXT_STATE_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes in a non-operation reconstruction component.
pub(crate) const MAX_RUNTIME_COMPONENT_BYTES: usize = 4 * 1024 * 1024;
// Operation payloads retain complete requests and outcomes, not just metadata.
// This resource budget does not change their encoding or integrity identity.
pub(crate) const MAX_RUNTIME_OPERATION_COMPONENT_BYTES: usize = 64 * 1024 * 1024;
/// History-segment object payload. Messages thinking+signature replay is stored
/// in the segment body and can exceed a reconstructive-component bound.
pub(crate) const MAX_CHECKPOINT_HISTORY_SEGMENT_BYTES: usize = MAX_RUNTIME_CHECKPOINT_BYTES;
/// Maximum retained commands, operations, history segments, or obligations.
pub(crate) const MAX_RUNTIME_RECORDS: usize = 4_096;
/// Committed history segments at which a turn fence schedules a paid fold even
/// below the token trigger (spec 01 §10.3).
pub(crate) const SEGMENT_PRESSURE_SEGMENTS: usize = MAX_RUNTIME_RECORDS / 4 * 3;
/// Committed history segments at which the next round is refused. The margin
/// holds what one round and its terminal append, so the checkpoint that ends a
/// refused turn still encodes under [`MAX_RUNTIME_RECORDS`].
pub(crate) const SEGMENT_REFUSAL_SEGMENTS: usize = MAX_RUNTIME_RECORDS - 64;
/// Exact byte width of one runtime-minted durable process-session identity.
pub const PROCESS_SESSION_ID_BYTES: usize = 16;

// Prepared/post-dispatch locators may each be checkpointed before terminal
// evidence and finalization. The exact closed path remains statically bounded.
// A relay may reprepare within each physical retry; all those transmissions
// share the round's operation record, not the ordinary transition allowance.
const MAX_DURABLE_OPERATION_TRANSITIONS: usize = 192;
const MAX_ORDINARY_OPERATION_TRANSITIONS: usize = 8;

const CONTEXT_STATE_MAGIC: [u8; 8] = *b"PLAKRCS\0";
const MAX_ID_BYTES: usize = 128;
const MAX_PROVENANCE_BYTES: usize = 256;
const INTEGRITY_REVISION: u32 = 1;

pub(crate) fn json(value: &impl serde::Serialize) -> Result<Vec<u8>, StateError> {
    serde_json::to_vec(value).map_err(|_| StateError::Malformed)
}

pub(crate) fn parse<T: serde::de::DeserializeOwned>(bytes: &[u8]) -> Result<T, StateError> {
    serde_json::from_slice(bytes).map_err(|_| StateError::Malformed)
}

checked_record! {
    /// Non-authoritative producing-build provenance.
    #[derive(Clone, Eq, PartialEq)]
    pub struct ProducerProvenance {
        producer: String,
        build: String,
        features: String,
    } => new
}

/// Closed meaning of an embedded canonical component.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[repr(u8)]
pub enum RuntimeComponentKind {
    /// Exact harness profile/compiler inputs and resolved plan.
    HarnessPlan = 1,
    /// Exact context measurement, accounting, and compaction state.
    ContextState = 2,
    /// Exact model descriptor and effective capability facts.
    ModelDescriptor = 3,
    /// Exact non-secret admission/revalidation evidence.
    AdmissionEvidence = 4,
    /// Exact profile-binding facts.
    ProfileBinding = 5,
    /// Frozen canonical tool registry, schemas, and executor references.
    ToolRegistry = 6,
    /// Frozen canonical-to-provider tool exposure.
    ToolExposure = 7,
    /// Bound execution-environment facts and revalidation reference.
    ExecutionEnvironment = 8,
    /// Tool policy/effect protocol facts.
    EffectPolicy = 9,
    /// Exact canonical command input.
    Command = 10,
    /// Exact operation request, outcome, or reconciliation evidence.
    Operation = 11,
}

checked_record! {
    /// Exact bounded bytes from one named, revisioned canonical sub-codec.
    #[derive(Clone, Eq, PartialEq)]
    pub struct ReconstructiveComponent {
        kind: RuntimeComponentKind,
        codec_revision: u32,
        #[serde(with = "components")]
        bytes: Arc<[u8]>,
        integrity: Digest,
    } => from_recorded
}

checked_record! {
    /// Stable non-secret reference whose authority owner must revalidate it.
    #[derive(Clone, Eq, Hash, Ord, PartialEq, PartialOrd)]
    pub struct BindingReference {
        authority: String,
        subject: String,
        revision: u64,
    } => new
}

checked_record! {
    /// Historical admission/revalidation fact retained without credential material.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct RevalidationFact {
        reference: BindingReference,
        observed_at: Timestamp,
        valid_until: Option<Timestamp>,
        evidence: ReconstructiveComponent,
    } => new
}

checked_record! {
    /// Complete non-secret model, route, account, and profile binding.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct ModelRouteBinding {
        protocol: ProtocolId,
        route: RouteId,
        requested_model: ModelId,
        reported_model: Option<ModelId>,
        model_family: Option<ModelFamilyId>,
        adapter: ModelAdapterProfileId,
        account: BindingReference,
        profile: BindingReference,
        model_binding: Digest,
        descriptor: ReconstructiveComponent,
        admission: RevalidationFact,
    } => new
}

checked_record! {
    /// Exact tool registry/exposure/environment/effect-policy reconstruction data.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct ToolBindings {
        registry: ReconstructiveComponent,
        exposure: ReconstructiveComponent,
        environment: ReconstructiveComponent,
        effect_policy: ReconstructiveComponent,
        policy: BindingReference,
    } => new
}

/// Exact root-command acknowledgement retained for idempotent retry.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum DurableCommandDisposition {
    /// The command entered the state machine.
    Accepted,
    /// The command was classified without semantic mutation.
    Rejected,
}

checked_record! {
    /// Reconstruction-complete command ledger record.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DurableCommandRecord {
        command_id: String,
        sequence: u64,
        turn_id: Option<TurnId>,
        binding: Digest,
        command: ReconstructiveComponent,
        disposition: DurableCommandDisposition,
        rejection_code: Option<String>,
    } => new
}

/// Exact stable root shared by model requests and durable runtime operations.
pub type RuntimeOperationRoot = ModelOperationRoot;

/// Runtime-minted semantic identity of one joined process session.
///
/// This is never an operating-system PID or a reconnect capability. The
/// allocation-local backend identity remains outside the durable manifest.
#[derive(
    Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
#[serde(try_from = "[u8; PROCESS_SESSION_ID_BYTES]")]
pub struct ProcessSessionId([u8; PROCESS_SESSION_ID_BYTES]);

/// Nonzero generation of the process-local owner that minted a session.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct ProcessSessionOwnerGeneration(NonZeroU64);

/// Root-owned progress retained only by a recovery-only Working lifecycle.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum RuntimeWorkingRoot {
    /// One ordinary turn and its next model-round counter.
    Turn {
        /// Exact admitted root turn.
        turn_id: TurnId,
        /// Next round under the recorded runtime semantics.
        next_round: u32,
    },
    /// One high-level session workflow with no fabricated turn or round.
    SessionWorkflow(SessionWorkflowRootId),
}

/// Closed durable operation kind.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum DurableOperationKind {
    /// Caller command classification or safe-point handoff.
    Command {
        /// Bound root turn, if any.
        turn_id: Option<TurnId>,
    },
    /// One admitted physical provider attempt.
    Provider {
        /// Bound logical operation root.
        root: RuntimeOperationRoot,
        /// Bound attempt identity.
        attempt_id: AttemptId,
    },
    /// One exact pending effect decision.
    EffectDecision {
        /// Bound root turn.
        turn_id: TurnId,
        /// Bound attempt identity.
        attempt_id: AttemptId,
        /// Bound tool-call identity.
        call_id: CallId,
    },
    /// One admitted tool effect.
    Effect {
        /// Bound root turn.
        turn_id: TurnId,
        /// Bound attempt identity.
        attempt_id: AttemptId,
        /// Bound tool-call identity.
        call_id: CallId,
        /// Assistant source order.
        source_index: u32,
    },
    /// One reconstruction-complete customer-tool batch continuation barrier.
    ToolBatchContinuation {
        /// Bound root turn.
        turn_id: TurnId,
        /// Provider attempt whose response requested the batch.
        attempt_id: AttemptId,
    },
    /// One reconstruction-complete provider server-pause continuation barrier.
    ServerPauseContinuation {
        /// Bound root turn.
        turn_id: TurnId,
        /// Provider attempt whose response paused server execution.
        attempt_id: AttemptId,
    },
    /// One driver-mediated local composition evaluation.
    CompositionEvaluation {
        /// Exact admitted root turn.
        turn_id: TurnId,
        /// Provider attempt that proposed the outer marker call.
        attempt_id: AttemptId,
        /// Exact outer exec/wait call identity.
        call_id: CallId,
        /// Assistant source order.
        source_index: u32,
    },
    /// One control/observation continuation bound to an existing evaluation.
    CompositionContinuation {
        /// Exact admitted root turn.
        turn_id: TurnId,
        /// Provider attempt that proposed the control call.
        attempt_id: AttemptId,
        /// Exact outer wait/control call identity.
        call_id: CallId,
        /// Assistant source order.
        source_index: u32,
        /// The one owning composition evaluation operation.
        evaluation_operation_id: u64,
    },
    /// One nested bridge request durably bound to its owning composition.
    CompositionChild {
        /// Exact admitted root turn.
        turn_id: TurnId,
        /// Provider attempt that proposed the outer composition call.
        attempt_id: AttemptId,
        /// Driver-derived canonical nested tool-call identity.
        call_id: CallId,
        /// Owning composition evaluation operation.
        evaluation_operation_id: u64,
        /// Exact interpreter generation that emitted the nested request.
        interpreter_generation: u64,
        /// Exact evaluator cell identity that emitted the nested request.
        cell_id: String,
        /// Driver acceptance sequence within the evaluation.
        request_sequence: u32,
    },
    /// One direct-host process lifetime that must remain Working until joined.
    ProcessSession {
        /// Exact admitted root turn.
        turn_id: TurnId,
        /// Runtime-minted semantic session identity; never a PID.
        session_id: ProcessSessionId,
        /// Exact process-local owner generation.
        owner_generation: ProcessSessionOwnerGeneration,
    },
    /// One exact checkpoint commit.
    Commit {
        /// Bound logical operation root.
        root: RuntimeOperationRoot,
    },
    /// One exact high-level compaction workflow.
    Compaction {
        /// Bound session workflow; compaction cannot fabricate a turn.
        workflow_id: SessionWorkflowRootId,
    },
}

/// One exact operation transition, including all terminal evidence bytes.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum DurableOperationState {
    /// Identity and intent are recorded; absence of later state proves nothing.
    Prepared,
    /// One exact authorization request is durably paused before dispatch.
    ///
    /// The enclosed reconstruction state carries the complete bounded request
    /// and an explicit false dispatch-capability fence. It is legal only for
    /// the effect-decision operation kind.
    DecisionRequired(PendingEffectDecisionState),
    /// One exact provider-hosted continuation frame is durably paused.
    ///
    /// This is a provider-round program counter, not effect authorization and
    /// carries no local dispatch capability.
    ContinuationRequired(ReconstructiveComponent),
    /// The exact mutating-effect dispatch claim and fence are durable.
    Claimed(ReconstructiveComponent),
    /// The durable dispatch fence was crossed and physical start was authorized.
    ///
    /// This state deliberately does not assert that the provider observed the
    /// call. A crash between this checkpoint and the first paid poll is
    /// reconciled only through exact provider recovery evidence.
    Dispatched,
    /// The latest exact provider recovery locator was durably bound.
    ///
    /// A later locator transition supersedes an optional prepared locator but
    /// never implies dispatch or terminal outcome by itself.
    LocatorBound(ReconstructiveComponent),
    /// A typed outcome is proven but not necessarily folded/finalized.
    Completed(ReconstructiveComponent),
    /// Exact evidence proves physical dispatch did not occur.
    ProvenNotDispatched(ReconstructiveComponent),
    /// Physical outcome is ambiguous and requires reconciliation.
    OutcomeUnknown(ReconstructiveComponent),
    /// Proven terminal evidence was folded into checkpoint authority.
    ///
    /// Retaining the exact evidence is required for authoritative duplicate
    /// result retrieval after the operation has left the working set.
    Finalized(ReconstructiveComponent),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OperationStateClass {
    Prepared,
    DecisionRequired,
    ContinuationRequired,
    Claimed,
    Dispatched,
    LocatorBound,
    Completed,
    ProvenNotDispatched,
    OutcomeUnknown,
    Finalized,
}

/// Reconstruction-complete pre-dispatch effect-decision pause.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingEffectDecisionState {
    request: ReconstructiveComponent,
    dispatch_capability_minted: bool,
}

/// State transition committed at one immutable checkpoint boundary.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DurableOperationTransition {
    checkpoint_id: CheckpointId,
    state: DurableOperationState,
    relay_transmission: Option<ReconstructiveComponent>,
    relay_retry: Option<plakous_model::ModelDispatchRetry>,
}

checked_record! {
    /// Validated operation history, including its exact intent and evidence.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct DurableOperationRecord {
        operation_id: u64,
        kind: DurableOperationKind,
        request: ReconstructiveComponent,
        transitions: Vec<DurableOperationTransition>,
    } => new
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct CompositionEvaluationRequest {
    version: u32,
    descriptor_identity: Digest,
    host_identity: Vec<u8>,
    call: ToolCallBlock,
    arguments_digest: Digest,
    source_digest: Option<Digest>,
    result_entry_id: EntryId,
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct CompositionContinuationRequest {
    version: u32,
    descriptor_identity: Digest,
    host_identity: Vec<u8>,
    evaluation_operation_id: u64,
    call: ToolCallBlock,
    arguments_digest: Digest,
    result_entry_id: EntryId,
}

fn composition_child_call_id(binding: Digest) -> Result<CallId, StateError> {
    let bytes = crate::derived_id::bytes(binding);
    CallId::try_from(uuid::Uuid::from_bytes(bytes)).map_err(|_| StateError::InvalidLedger)
}

fn decode_exact_composition_request<T>(bytes: &[u8], expected_tag: &str) -> Result<T, StateError>
where
    T: serde::de::DeserializeOwned + serde::Serialize,
{
    let (tag, request): (String, T) =
        serde_json::from_slice(bytes).map_err(|_| StateError::InvalidLedger)?;
    if tag != expected_tag
        || serde_json::to_vec(&(tag.as_str(), &request)).map_err(|_| StateError::InvalidLedger)?
            != bytes
    {
        return Err(StateError::InvalidLedger);
    }
    Ok(request)
}

/// Exact branch source recorded for a forked checkpoint lineage.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ForkLineage {
    /// Source session.
    pub session_id: SessionId,
    /// Source branch.
    pub branch_id: BranchId,
    /// Exact source checkpoint.
    pub checkpoint_id: CheckpointId,
    /// Exact source branch revision.
    pub branch_revision: u64,
}

/// Session, branch and line identities of the current driver head.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RuntimeTopology {
    /// Session identity.
    pub session_id: SessionId,
    /// Branch identity.
    pub branch_id: BranchId,
    /// Checkpoint identity.
    pub checkpoint_id: CheckpointId,
    /// Immediate parent checkpoint, absent only for an initial root.
    pub parent_checkpoint_id: Option<CheckpointId>,
    /// Independent branch revision.
    pub branch_revision: u64,
    /// Exact fork lineage, if this branch was forked.
    pub fork: Option<ForkLineage>,
    /// The agent line this branch belongs to, fixed for the branch's life.
    pub line: LineId,
    /// The line generation at which this branch became its line's head.
    /// It is 1 for a branch that started its line and increases by one with
    /// every head advance; fixed for the branch's life.
    pub line_generation: u64,
}

/// Stable prefix, canonical history, bounded working projection, and context state.
#[derive(Clone, Debug, PartialEq)]
pub struct RuntimeCanonicalState {
    stable_prefix: StableRequestPrefix,
    history: CanonicalHistory,
    working: WorkingProjection,
    context: RuntimeContextState,
}

/// Durability contract selected for the checkpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum RuntimeDurability {
    /// Required durable commit acknowledgement.
    Required,
    /// Truthful best-effort contract (initial `SQLite` may upgrade it).
    BestEffort,
    /// Process-memory only; never restart durable.
    Disabled,
}

/// Closed availability of one external stateful interpreter generation.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum InterpreterAvailability {
    /// The named generation is live and may accept a cell.
    Available,
    /// The previous process state is unavailable; source is never reconstructed or replayed.
    Reset,
}

/// Closed reason an interpreter generation was reset.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum InterpreterResetReason {
    /// A new agent/process incarnation opened durable state.
    ProcessReopen,
    /// The host process or its owner was lost.
    HostLost,
    /// Exact host/client protocol validation failed.
    ProtocolViolation,
    /// Cancellation destroyed the generation.
    Cancellation,
    /// A bound attachment, catalog, or environment drifted.
    Drift,
    /// Agent shutdown joined the generation.
    AgentShutdown,
}

/// Last exact acknowledgement observed from the interpreter boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum InterpreterAcknowledgedBoundary {
    /// The exact generation launched and passed its handshake.
    Launch,
    /// The host acknowledged the named source immediately before evaluator entry.
    SourceAccepted,
    /// The host acknowledged one correlated child result.
    ChildResultAccepted,
    /// The host emitted the cell's sole terminal outcome.
    Terminal,
    /// Destruction completed with a joined process tree.
    Join,
}

checked_record! {
    /// Reconstruction-complete semantic observation of external interpreter state.
    ///
    /// Evaluator memory, source, frames, and VM bytes are intentionally absent.
    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct InterpreterObservation {
        generation: u64,
        availability: InterpreterAvailability,
        reset_reason: Option<InterpreterResetReason>,
        affected_cell: Option<String>,
        last_acknowledged: Option<InterpreterAcknowledgedBoundary>,
    } => new
}

/// One reopen that applied a freshly derived output bound in place of the one
/// the session was created under.
///
/// A bound the product derives from a route's attestation moves when the
/// provider's catalog moves. Reopen re-derives it rather than refusing the
/// session, and records the change here so it reaches the transcript instead of
/// being applied silently: the output contract of the session did change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OutputBoundRederived {
    previous: Option<std::num::NonZeroU32>,
    current: Option<std::num::NonZeroU32>,
}

/// The driver's validated live values at one head.
#[derive(Clone, PartialEq)]
pub struct DriverState {
    history_epoch: u64,
    open_root: Option<Arc<OpenRoot>>,
    expired_commands: Vec<crate::CommandId>,
    named_state: NamedState,
    output_bound_rederived: Option<OutputBoundRederived>,
    provenance: ProducerProvenance,
    topology: RuntimeTopology,
    lifecycle: RuntimeLifecycle,
    harness_plan: ReconstructiveComponent,
    provider_configuration: CompiledProviderConfiguration,
    canonical: RuntimeCanonicalState,
    binding: ModelRouteBinding,
    tools: ToolBindings,
    ledger: RuntimeOperationLedger,
    provider_state: Option<ProviderState>,
    interpreter_observation: Option<InterpreterObservation>,
    jobs: JobLedger,
    durability: RuntimeDurability,
}

impl fmt::Debug for DriverState {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DriverState")
            .field("topology", &self.topology)
            .field("kind", &self.kind())
            .field("history_epoch", &self.history_epoch)
            .field("durability", &self.durability)
            .finish_non_exhaustive()
    }
}

impl DriverState {
    /// Validates the driver values before attaching the store's history epoch and open root.
    pub fn new(
        provenance: ProducerProvenance,
        topology: RuntimeTopology,
        lifecycle: RuntimeLifecycle,
        harness_plan: ReconstructiveComponent,
        provider_configuration: CompiledProviderConfiguration,
        canonical: RuntimeCanonicalState,
        binding: ModelRouteBinding,
        tools: ToolBindings,
        ledger: RuntimeOperationLedger,
        provider_state: Option<ProviderState>,
        interpreter_observation: Option<InterpreterObservation>,
        jobs: JobLedger,
        named_state: NamedState,
        durability: RuntimeDurability,
    ) -> Result<Self, StateError> {
        topology.validate()?;
        expect_component(&harness_plan, RuntimeComponentKind::HarnessPlan)?;
        if harness_plan.codec_revision() != HARNESS_PLAN_COMPONENT_FORMAT_VERSION {
            return Err(StateError::RevisionDisagreement);
        }
        if !matches!(
            (
                tools.registry().codec_revision(),
                tools.exposure().codec_revision()
            ),
            (
                TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION,
                TOOL_EXPOSURE_DESCRIPTOR_CODEC_REVISION
            ) | (
                TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION,
                TOOL_EXPOSURE_DESCRIPTOR_V2_CODEC_REVISION
            )
        ) {
            return Err(StateError::RevisionDisagreement);
        }
        let plan = rehydrate_stored_plan(&harness_plan)?;
        let output_bound_rederived = validate_provider_configuration(
            &provider_configuration,
            &canonical,
            &binding,
            &plan,
            durability,
        )?;
        canonical
            .context
            .validate_binding(topology.session_id, topology.branch_id)?;
        validate_composition_graph(&ledger)?;
        validate_lifecycle(&lifecycle, &canonical, &ledger)?;
        Ok(Self {
            history_epoch: 0,
            open_root: None,
            expired_commands: Vec::new(),
            named_state,
            output_bound_rederived,
            provenance,
            topology,
            lifecycle,
            harness_plan,
            provider_configuration,
            canonical,
            binding,
            tools,
            ledger,
            provider_state,
            interpreter_observation,
            jobs,
            durability,
        })
    }

    /// Returns the current checkpoint identity.
    #[must_use]
    pub const fn id(&self) -> CheckpointId {
        self.topology.checkpoint_id
    }

    /// Projects a read-only view for exact feed and duplicate reads. Only the
    /// checkpoint identity and history are historical; never resume this view.
    #[must_use]
    pub fn at_history(&self, id: CheckpointId, history: CanonicalHistory) -> Self {
        let mut view = self.clone();
        view.topology.checkpoint_id = id;
        view.canonical.history = history;
        view.provider_state = None;
        view.open_root = None;
        view
    }

    /// Returns whether this head is quiescent or recovery-only.
    #[must_use]
    pub const fn kind(&self) -> HeadKind {
        self.lifecycle.checkpoint_kind()
    }

    /// The live epoch of the canonical history rows.
    #[must_use]
    pub const fn history_epoch(&self) -> u64 {
        self.history_epoch
    }

    #[must_use]
    pub(crate) const fn with_history_epoch(mut self, epoch: u64) -> Self {
        self.history_epoch = epoch;
        self
    }

    /// The active root's persisted rows, if a turn or workflow is open.
    #[must_use]
    pub fn open_root(&self) -> Option<&OpenRoot> {
        self.open_root.as_deref()
    }

    #[must_use]
    pub(crate) fn with_open_root(mut self, root: Option<OpenRoot>) -> Self {
        self.open_root = root.map(Arc::new);
        self
    }

    /// Returns the output-bound re-derivation this reopen applied, if any.
    ///
    /// `None` on a fresh session and on a reopen whose derived bound is the one
    /// the session already had.
    #[must_use]
    pub const fn output_bound_rederived(&self) -> Option<OutputBoundRederived> {
        self.output_bound_rederived
    }

    /// Returns session-owned jobs, which are not recovery obligations.
    #[must_use]
    pub const fn jobs(&self) -> &JobLedger {
        &self.jobs
    }

    /// Returns session-owned named state, independent of interpreter lifetime.
    #[must_use]
    pub const fn named_state(&self) -> &NamedState {
        &self.named_state
    }

    /// Returns producing provenance (never a compatibility gate).
    #[must_use]
    pub const fn provenance(&self) -> &ProducerProvenance {
        &self.provenance
    }

    /// Returns immutable checkpoint topology.
    #[must_use]
    pub const fn topology(&self) -> RuntimeTopology {
        self.topology
    }

    /// Returns quiescent or recovery-only working state.
    #[must_use]
    pub const fn lifecycle(&self) -> &RuntimeLifecycle {
        &self.lifecycle
    }

    /// Returns exact canonical/model-visible state.
    #[must_use]
    pub const fn canonical(&self) -> &RuntimeCanonicalState {
        &self.canonical
    }

    /// Returns the complete selected and effective provider configuration.
    #[must_use]
    pub const fn provider_configuration(&self) -> &CompiledProviderConfiguration {
        &self.provider_configuration
    }

    /// Returns the exact provider binding.
    #[must_use]
    pub const fn binding(&self) -> &ModelRouteBinding {
        &self.binding
    }

    /// Returns exact tool/environment facts.
    #[must_use]
    pub const fn tools(&self) -> &ToolBindings {
        &self.tools
    }

    /// Returns the exact operation ledger.
    #[must_use]
    pub const fn ledger(&self) -> &RuntimeOperationLedger {
        &self.ledger
    }

    /// Returns the opaque provider-owned continuation, when present.
    #[must_use]
    pub const fn provider_state(&self) -> Option<&ProviderState> {
        self.provider_state.as_ref()
    }

    /// Returns the optional stateful-interpreter semantic observation.
    #[must_use]
    pub const fn interpreter_observation(&self) -> Option<&InterpreterObservation> {
        self.interpreter_observation.as_ref()
    }

    /// Returns the declared persistence guarantee.
    #[must_use]
    pub const fn durability(&self) -> RuntimeDurability {
        self.durability
    }

    /// Returns the exact reconstruction-complete harness-plan component.
    #[must_use]
    pub const fn harness_plan_component(&self) -> &ReconstructiveComponent {
        &self.harness_plan
    }

    /// Reconstructs the exact currently implemented harness plan.
    pub(crate) fn rehydrate_harness_plan(&self) -> Result<ResolvedHarnessPlan, StateError> {
        rehydrate_stored_plan(&self.harness_plan)
    }
}

pub(crate) fn rehydrate_stored_plan(
    component: &ReconstructiveComponent,
) -> Result<ResolvedHarnessPlan, StateError> {
    match rehydrate_harness_plan(component.bytes(), RUNTIME_POLICY_REVISION)? {
        HarnessPlanReadiness::Exact(plan) => Ok(plan),
        HarnessPlanReadiness::Mismatch(_) => Err(StateError::UnsupportedComponent),
    }
}

/// Compatibility class of one immutable checkpoint.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum HeadKind {
    /// Safe ordinary resume/fork/rebind boundary.
    Quiescent,
    /// Recovery-only boundary with unresolved obligations.
    Working,
}

/// Typed fail-closed manifest/checkpoint error.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum StateError {
    /// A named key or canonical JSON value exceeds its closed contract.
    #[error("invalid or oversized named state")]
    InvalidNamedState(#[source] Box<named_state::StateError>),
    /// A behavior-bearing revision used reserved zero.
    #[error("runtime semantic revision must be nonzero")]
    ZeroRevision,
    /// Related exact revisions disagree.
    #[error("runtime semantic revisions disagree")]
    RevisionDisagreement,
    /// An externally owned component has no bytes or exceeds its hard bound.
    #[error("runtime reconstruction component violates its byte bound")]
    ComponentSize,
    /// An embedded component occupied the wrong closed field.
    #[error("runtime reconstruction component has the wrong kind")]
    ComponentKind,
    /// A complete root envelope exceeds its hard bound.
    #[error("runtime canonical envelope exceeds its byte bound")]
    EnvelopeSize,
    /// A vector exceeds the fixed semantic record bound.
    #[error("runtime canonical record bound was exceeded")]
    RecordLimit,
    /// A bounded identity or provenance value is invalid.
    #[error("runtime canonical text is invalid: {field}")]
    InvalidText {
        /// Stable field name.
        field: &'static str,
    },
    /// Interpreter availability, generation, or reset facts contradict one another.
    #[error("runtime interpreter observation is invalid")]
    InvalidInterpreterObservation,
    /// Topology or lineage is impossible.
    #[error("runtime checkpoint topology is invalid")]
    InvalidTopology,
    /// Historical revalidation facts contradict their timestamps or kinds.
    #[error("runtime revalidation fact is invalid")]
    InvalidRevalidation,
    /// Ledger records or transitions are contradictory/unreachable.
    #[error("runtime operation ledger is invalid")]
    InvalidLedger,
    /// Lifecycle and recovery obligations are partial or contradictory.
    #[error("runtime checkpoint lifecycle is invalid")]
    InvalidLifecycle,
    /// Typed context state is malformed or bound to another branch.
    #[error("runtime context state is invalid")]
    InvalidContextState,
    /// A cache/context rotation is stale, incomplete, or unauthorized.
    #[error("runtime context transition is invalid")]
    InvalidContextTransition,
    /// Compaction provenance is partial or contradicts canonical history.
    #[error("runtime compaction provenance is invalid")]
    InvalidCompactionProvenance,
    /// A digest has the wrong domain, algorithm, version, or bytes.
    #[error("runtime canonical digest is invalid")]
    InvalidDigest,
    /// Envelope or component integrity disagrees with exact bytes.
    #[error("runtime canonical integrity mismatch")]
    IntegrityMismatch,
    /// Envelope magic is not the requested canonical type.
    #[error("runtime canonical envelope magic is invalid")]
    InvalidMagic,
    /// A fixed root version is unavailable.
    #[error("runtime canonical envelope version {found} is unsupported")]
    UnsupportedVersion {
        /// Encoded root version.
        found: u32,
    },
    /// Bytes are truncated or carry an impossible length/value.
    #[error("runtime canonical encoding is malformed")]
    Malformed,
    /// Bytes remain after the sole canonical value.
    #[error("runtime canonical encoding has trailing bytes")]
    TrailingBytes,
    /// Persisted provider configuration is malformed or disagrees with bound authority.
    #[error("runtime provider configuration is invalid or disagrees with its bindings")]
    InvalidProviderConfiguration,
    /// Stored bytes require a semantic component not compiled into this build.
    #[error("runtime semantic component is unavailable")]
    UnsupportedComponent,
    /// Harness-plan component framing or validation failed.
    #[error("runtime harness-plan component is invalid")]
    HarnessPlan,
}

impl From<crate::HarnessManifestCodecError> for StateError {
    fn from(_: crate::HarnessManifestCodecError) -> Self {
        Self::HarnessPlan
    }
}

fn expect_component(
    component: &ReconstructiveComponent,
    expected: RuntimeComponentKind,
) -> Result<(), StateError> {
    if component.kind == expected {
        Ok(())
    } else {
        Err(StateError::ComponentKind)
    }
}

fn component_integrity(
    kind: RuntimeComponentKind,
    revision: u32,
    bytes: &[u8],
) -> Result<Digest, StateError> {
    Digest::sha256(
        DigestDomain::Blob,
        INTEGRITY_REVISION,
        &[
            b"plakous-agent/runtime-component-v1",
            &[kind as u8],
            &revision.to_be_bytes(),
            bytes,
        ],
    )
    .map_err(|_| StateError::InvalidDigest)
}

fn root_integrity(tag: &[u8], bytes: &[u8]) -> Result<Digest, StateError> {
    Digest::sha256(
        DigestDomain::Blob,
        INTEGRITY_REVISION,
        &[b"plakous-agent/runtime-root-v1", tag, bytes],
    )
    .map_err(|_| StateError::InvalidDigest)
}

fn validate_provider_configuration(
    configuration: &CompiledProviderConfiguration,
    canonical: &RuntimeCanonicalState,
    binding: &ModelRouteBinding,
    plan: &ResolvedHarnessPlan,
    durability: RuntimeDurability,
) -> Result<Option<OutputBoundRederived>, StateError> {
    let prefix = canonical.stable_prefix();
    let descriptor = configuration.effective().descriptor();
    let descriptor_binding = descriptor
        .semantic_binding_digest()
        .map_err(|_| StateError::InvalidProviderConfiguration)?;
    let behavior = configuration.effective().behavior();
    let reasoning = match behavior.reasoning_effort {
        ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
        ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
            requirement: plakous_model::CapabilityRequirement::Required,
        },
    };
    let output_bound = behavior.output_bound.bound();
    let configured_tools = behavior.tools.iter();
    // A bound the product derives from the route's attestation is digested like
    // every other field, so a route that moved its figure digests to a
    // different identity. A reopen is therefore compiled with the figure the
    // session was created under, which makes the comparison below exact for
    // every session that reaches here. What this substitution still covers is a
    // session created under a product-chosen figure on a route that has since
    // started deriving: its persisted identity carries that figure, so it is
    // admitted when it is the identity this very configuration would carry
    // under it, and everything else still has to match exactly.
    let derived_bound = behavior.output_bound.is_derived_from_route();
    let (selected, effective) = configuration
        .reopen_identities(
            prefix.limits().max_output_tokens(),
            (
                prefix.selected_provider_configuration_id(),
                prefix.effective_provider_configuration_id(),
            ),
        )
        .map_err(|_| StateError::InvalidProviderConfiguration)?;
    if prefix.selected_provider_configuration_id() != selected
        || prefix.effective_provider_configuration_id() != effective
        || plan.selected_provider_configuration_id() != selected
        || plan.effective_provider_configuration_id() != effective
        || descriptor_binding != binding.model_binding
        || descriptor.protocol() != &binding.protocol
        || descriptor.route() != &binding.route
        || descriptor.requested_model() != &binding.requested_model
        || descriptor.reported_model() != binding.reported_model.as_ref()
        || descriptor.model_family() != binding.model_family.as_ref()
        || descriptor.profile() != &binding.adapter
        || prefix.reasoning() != reasoning
        || prefix.output() != &behavior.output
        || prefix.tool_choice() != &behavior.tool_choice
        || prefix.cache() != behavior.cache
        || (!derived_bound && prefix.limits().max_output_tokens() != output_bound)
        || !prefix.limits().stop_sequences().is_empty()
        || prefix.context_admission_requirement() != behavior.context_evidence_requirement
        || !prefix.tools().iter().eq(configured_tools)
        || prefix.hosted_tools() != behavior.hosted_tools
        || !matches!(
            (behavior.local_durability, durability),
            (
                LocalDurabilityDisposition::Ephemeral,
                RuntimeDurability::Disabled
            ) | (
                LocalDurabilityDisposition::BestEffort,
                RuntimeDurability::BestEffort
            ) | (
                LocalDurabilityDisposition::DurableRequired,
                RuntimeDurability::Required
            )
        )
    {
        return Err(StateError::InvalidProviderConfiguration);
    }
    let persisted_bound = prefix.limits().max_output_tokens();
    Ok(
        (derived_bound && persisted_bound != output_bound).then_some(OutputBoundRederived {
            previous: persisted_bound,
            current: output_bound,
        }),
    )
}

fn binding_group_integrity(binding: &ModelRouteBinding) -> Result<Digest, StateError> {
    root_integrity(
        b"runtime-binding-composition",
        &json(&(
            &binding.protocol,
            &binding.route,
            &binding.requested_model,
            &binding.reported_model,
            &binding.model_family,
            &binding.adapter,
            &binding.account,
            &binding.profile,
            binding.model_binding,
            binding.descriptor.integrity,
            &binding.admission.reference,
            binding.admission.observed_at,
            binding.admission.valid_until,
            binding.admission.evidence.integrity,
        ))?,
    )
}

fn validate_digest(digest: Digest, domain: DigestDomain) -> Result<(), StateError> {
    if digest.algorithm() == DigestAlgorithm::Sha256
        && digest.domain() == domain
        && digest.version() != 0
    {
        Ok(())
    } else {
        Err(StateError::InvalidDigest)
    }
}

fn portable_id(value: String, field: &'static str) -> Result<String, StateError> {
    if value.is_empty()
        || value.len() > MAX_ID_BYTES
        || !value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':' | b'/')
        })
    {
        Err(StateError::InvalidText { field })
    } else {
        Ok(value)
    }
}

fn bounded_text(value: String, maximum: usize, field: &'static str) -> Result<String, StateError> {
    if value.is_empty() || value.len() > maximum || value.chars().any(char::is_control) {
        Err(StateError::InvalidText { field })
    } else {
        Ok(value)
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "negative assertions use expect/expect_err to preserve precise typed failure diagnostics"
)]
mod tests;
#[cfg(test)]
pub(crate) use tests::composition_graph_records;
