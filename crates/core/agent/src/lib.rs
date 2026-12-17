//! Curated, consumer-safe single-agent component for Plakous.
//!
//! The supported root exposes construction, turn, control, observation,
//! presentation, context-source, profile, policy, usage, and telemetry values.
//! A single private task owns mutable conversation state and drives any
//! [`plakous_model::LanguageModel`] through the same canonical contracts.
//!
//! Raw runtime and persistence authority is available only through the clearly
//! unsupported [`internal`] namespace for official sibling composition. Direct
//! use of that namespace carries no compatibility or support promise.

#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
#![forbid(unsafe_code)]

mod binding_change;
mod compaction_verdict;
mod context_source;
mod control;
mod derived_id;
mod error;
mod event;
mod executor;
mod facade_support;
mod feed;
mod input;
mod manifest;
mod profile;
mod rehydration;
mod runtime;
mod session;
mod state;
#[cfg(test)]
#[path = "tests/state_fixture.rs"]
mod state_fixture;
mod telemetry;
#[cfg(feature = "test-hooks")]
mod test_hooks;
/// Without the gate's build, nothing is reported.
#[cfg(not(feature = "test-hooks"))]
mod test_hooks {
    pub(crate) fn credential_wait_clear_refused(_: &dyn std::fmt::Debug) {}
    pub(crate) const fn final_runner_probe() {}

    pub(crate) fn take_process_cleanup_cut(_: impl FnOnce() -> plakous_model::SessionId) -> bool {
        false
    }

    pub(crate) const fn working_prune_minimum(production: u64) -> u64 {
        production
    }

    pub(crate) const fn working_prune_margin(production: u64) -> u64 {
        production
    }

    pub(crate) const fn ledger_retirement_high_water(production: usize) -> usize {
        production
    }

    pub(crate) const fn ledger_headroom_limit(production: usize) -> usize {
        production
    }

    #[cfg(test)]
    pub(crate) fn note_working_prune_before_provider() {}

    #[cfg(test)]
    pub(crate) const fn working_prune_before_provider() -> usize {
        0
    }
}
#[cfg(not(target_arch = "wasm32"))]
mod tokio_runtime;
mod tool_runtime;
mod usage;

/// Unsupported implementation tier for official sibling composition.
///
/// Items in this namespace are deliberately nameable but are not part of the
/// supported `plakous-agent` compatibility inventory.
pub mod internal {
    /// Test stand-in for a keeper. Production hosts do not call this.
    #[doc(hidden)]
    #[must_use]
    #[cfg(feature = "test-hooks")]
    pub fn retain_jobs_for_test(builder: AgentBuilder) -> AgentBuilder {
        builder.retain_jobs_for_test()
    }
    /// A wasm32 host's runner backend, whose effects the agent awaits on
    /// its scoped runtime, over the workspace the runner already validated.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn select_runner_backend(
        builder: AgentBuilder,
        backend: std::sync::Arc<plakous_tools::internal::runner::RunnerBackend>,
    ) -> AgentBuilder {
        builder.with_runner_backend(backend)
    }
    /// Explicit per-node runner backend and link executor.
    #[must_use]
    pub fn select_runner_services(
        builder: AgentBuilder,
        services: plakous_tools::internal::runner::RunnerServices,
    ) -> AgentBuilder {
        builder.with_runner_services(services)
    }
    pub use crate::binding_change::BindingChange;
    pub use crate::compaction_verdict::{CompactionMeasure, CompactionVerdict, MeasuredFit};
    pub use crate::context_source::{
        ContextSourceCatalog, ContextSourceResolver, RegisteredContextSource,
    };
    pub(crate) use crate::control::{
        ActorCommandEffect, ActorCommandReply, ActorControl, AgentContextStatusRequest,
        submit_actor_command,
    };
    pub use crate::control::{
        AgentCompactSessionOutcome, AgentCompactSessionRequest, AgentCompactionReason,
        AgentSessionEndpoint, AgentSessionEndpointError, CancellationStatus, CommandAck,
        CommandAckDisposition, CommandId, CompactionRung, CompactionSummary, ControlError,
        ControlErrorKind, EffectDecisionChoice, EffectDecisionRef, EffectDecisionStatus,
        SteeringStatus, TurnCommand, TurnControl, WeakAgentSessionEndpoint,
    };
    pub use crate::error::{AgentError, AgentErrorKind};
    pub use crate::event::{
        AgentEvent, AgentEventKind, AgentViewReducer, AgentViewSnapshot, AgentViewState,
        CompactionEventOutcome, CompactionEventReason, ConversationItemView,
        EffectDecisionResolution, EventCursor, EventDelivery, EventDeliveryClass, EventLossKind,
        EventLostRange, EventOrigin, EventScope, EventSequence, EventSubscription,
        EventToolProgress, EventVisibility, MIN_EVENT_DEBT_BYTES, NormalizedModelEventKind,
        PendingEffectDecisionView, ReducerError, ResumeOutcome, SubscriptionEnd,
        SubscriptionLimitError, SubscriptionLimits, ToolAuditIdentity, ToolCallAttemptIdentity,
        ToolCallObservation, ToolCallerClass, ToolCallerLineageView, ToolProgressSummary,
        ToolResultObservation, TurnEventError, TurnEvents, TurnView, TurnViewState, ViewAttachment,
        ViewError, ViewRequest,
    };
    pub(crate) use crate::event::{EventContext, EventHub, EventHubLimits, EventPipeline};
    pub use crate::feed::{
        FeedBranchTransition, FeedCallerLineage, FeedCancelCause, FeedChange, FeedCodecError,
        FeedCommandKind, FeedCompactPass, FeedCompactReason, FeedContextLimit, FeedFact,
        FeedHeadKind, FeedHeader, FeedLocator, FeedOperationKind, FeedOperationState, FeedRecord,
        FeedSeq, FeedTail, FeedTurnOutcome, FeedWorkflowKind, FeedWorkflowOutcome,
        MAX_FEED_BYTES_PER_SESSION, MAX_FEED_PAGE_BYTES, MAX_FEED_RECORD_BYTES,
        MAX_FEED_RECORDS_PER_SESSION, MAX_FEED_TRIM_BATCH,
    };
    pub use crate::input::{
        MAX_USER_IMAGE_BYTES, MAX_USER_IMAGES, MAX_USER_MESSAGE_BYTES, UserInput, UserPart,
    };
    pub use crate::manifest::{
        BindingReference, CompactionInvalidation, CompactionProvenance, ContextEvaluationAudit,
        DriverState, DurableCommandDisposition, DurableCommandRecord, DurableOperationKind,
        DurableOperationRecord, DurableOperationState, DurableOperationTransition, ForkLineage,
        HeadKind, InterpreterAvailability, InterpreterObservation, InterpreterResetReason,
        JobLedger, JobRow, JobTerminal, JobTerminalStatus, LineJobTerminal, ModelRouteBinding,
        NamedState, PendingEffectDecisionState, ProducerProvenance, ReconstructiveComponent,
        RecoveryAction, RecoveryHandlerSignature, RecoveryObligation, RecoveryObligationKind,
        RevalidationFact, RuntimeCanonicalState, RuntimeCompactionStrategy, RuntimeComponentKind,
        RuntimeContextState, RuntimeContextTransition, RuntimeContextTransitionKind,
        RuntimeDurability, RuntimeLifecycle, RuntimeOperationLedger, RuntimeOperationRoot,
        RuntimeTopology, RuntimeWorkingRoot, SemanticCompactionPublication, StateError,
        ToolBindings, WorkingRecoveryPhase,
    };
    pub use crate::manifest::{
        RevalidationError, RuntimeRehydration, RuntimeRehydrationError, RuntimeRevalidationWitness,
    };
    pub use crate::profile::{
        CachePreferenceStrategy, CompilerModelFacts, CompilerRuntimeFacts, CompilerToolFacts,
        ContextSourceSelector, ContinuationPreferenceStrategy, FeatureSupportFact,
        HarnessCompilerInputs, HarnessProfileCompiler, HarnessProfileId, HarnessProfileProvenance,
        HarnessProfileSpec, HarnessProfileSpecBuilder, InstructionCompositionStrategy,
        MAX_INSTRUCTION_BYTES, ProfileError, ProfileSemanticVersion, ReasoningPreferenceStrategy,
        ResolvedCachePlan, ResolvedContextSourceFact, ResolvedContinuationPlan,
        ResolvedHarnessPlan, ResolvedInstructionPlan, ResolvedReasoningPlan,
        ResolvedToolExposurePlan, ToolExposureOverride, ToolExposureStrategy,
        VerifiedContextSourceRef, compile_explicit_profile, compiler_model_facts_from_model,
        recommended_neutral_coding_profile,
    };
    pub use crate::rehydration::{
        HARNESS_PLAN_COMPONENT_FORMAT_VERSION, HarnessManifestCodecError,
        HarnessPlanComponentEnvelope, HarnessPlanComponentManifest, RUNTIME_POLICY_REVISION,
    };
    pub use crate::runtime::{
        AbandonedTurnClaim, AbandonedTurnReport, AbandonmentCause, Agent, AgentBuilder,
        AgentConfig, AgentRequestPolicy, CheckpointRecoveryVerdict, ContextOverflowRemedy,
        CredentialWait, DEFAULT_STORE_OPERATION_TIMEOUT, DurableEffectEvidenceRecoveryOutcome,
        DurableEffectEvidenceRecoveryRequest, DurableOpenVerification, DurableRuntimeBranchOutcome,
        DurableRuntimeOpen, DurableSessionAddress, DurableSessionRuntime, ModelReresolutionError,
        ModelReresolutionOperation, ModelReresolutionRefusal, ModelReresolver,
        OPERATION_BUDGET_WRAP_UP_NOTE, RUNTIME_EXECUTOR_STACK_BYTES, RecoveredTurnHandle,
        RequestSlots, ReresolvedModel, Turn, TurnContextCapacity, TurnRecoveryOperationId,
        TurnResult, TurnResultHandle, TurnResultOutcome, TurnSubmission, WeakAgent,
        abandon_and_release_many, checkpoint_closes_on_reopen, checkpoint_recovery_verdict,
        close_admission, compile_explicit_runtime_profile, line_owner, shutdown_for_transfer,
    };
    pub use crate::session::row_store::RowStore;
    pub use crate::session::rows::ROW_FORMAT_EPOCH as RUNTIME_FORMAT_EPOCH;
    pub use crate::session::{
        ArchiveReceipt, ArchiveSession, BranchRevision, BranchTransitionMode, DeleteReceipt,
        DeleteSession, DurabilityReport, LineOrigin, MAX_LINE_PROVENANCE_BYTES, Page, SessionHead,
        SessionQuery, SessionRef, SessionRevision, SessionStoreCapacity, SessionStoreError,
        SessionSummary, SessionWorkflowId, StoreAdmission, StoreBoundUsage, StoreCapacityBound,
        StoreFuture, StoreIntegrityReason, StoreInvalidReason, StoreReclaimMode,
        StoreReclaimReport, StoreUsage,
    };
    /// The epoch-42 row store port and its rows.
    pub mod rows {
        pub use crate::session::row_store::*;
        pub use crate::session::rows::*;
    }
    pub use crate::telemetry::{
        CompactionMeasurement, CompactionRefusalReason, CredentialAccountLabel,
        CredentialProviderLabel, CredentialRefreshDetail, CredentialRefreshDiagnostic,
        CredentialRefreshFailureClass, CredentialRefreshFailureReason, CredentialRefreshPhase,
        DurabilityAttemptKind, DurabilityAttemptOutcome, HttpStatusClass, JobHintSource,
        JobNoticeDelivery, JobPreemption, JobTool, ModelMeasurement, ProgramBasename,
        TelemetryContext, TelemetryEmitter, TelemetryObservation, TelemetryObservationKind,
        TelemetrySink, TelemetrySinkError, TelemetryStatus, TelemetryTerminalStatus,
        TelemetryToolName, ToolMeasurement, WaitOutcome, WaitTargetKind,
    };
    pub use crate::tool_runtime::{
        AuthorizedToolInvocation, ClaimedToolInvocation, EffectAuthorization, EffectDispatchIntent,
        PendingEffectDecision, ToolDispatchObserver, ToolDispatchObserverFuture,
        ToolDispatchPermit, ToolDispatchReport, ToolDispatchState, ToolExecutionControl,
        ToolRuntime, ToolRuntimeConfig, ToolScheduler, ToolSchedulerStatus, ToolTask,
        ToolTaskDrain, ToolTaskFuture, ToolTaskHandle, ToolTaskJoin, ToolTaskOwner,
        ToolTaskOwnerStatus, ToolTaskStatus, ToolTimer, ToolTimerFuture,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::tool_runtime::{TokioToolTaskOwner, TokioToolTimer};
    pub use crate::usage::{TurnUsage, UsageAggregationError, UsageTotals};
    pub use plakous_model::{
        Actor, AttemptId, BranchId, CallId, CapabilityRequirement, CheckpointId, Clock,
        ContentBlock, ContextCapacityFailure, ConversationItem, DataClassification, Digest,
        DigestDomain, DriverInstanceId, EventId, GenerationLimits, IdGenerator, LineId,
        ModelAdapterProfileId, ModelFamilyId, ModelId, NamespaceId, ProtocolId, Provenance,
        ReasoningEffort, ReasoningPolicy, ReplayEnvelope, ReplayKindId, ReplayScope, RunId,
        SessionId, SystemClock, TextBlock, Timestamp, ToolCallBlock, ToolCallState,
        ToolCorrelation, ToolEffect, ToolExecutionOwner, ToolName, ToolResultBlock, ToolResultKind,
        ToolResultPart, Usage,
    };

    /// Unsupported facade composition bridge.
    pub mod facade_support {
        pub use crate::facade_support::*;
    }
}

pub(crate) use crate::compaction_verdict::{
    CompactionMeasure, CompactionVerdict, MeasuredFit, OBSERVATION_HEADROOM_RESERVE_TOKENS,
};
pub(crate) use crate::manifest::{
    MAX_RUNTIME_CHECKPOINT_BYTES, MAX_RUNTIME_RECORDS, SEGMENT_PRESSURE_SEGMENTS,
    SEGMENT_REFUSAL_SEGMENTS,
};

pub(crate) use crate::rehydration::{HarnessPlanReadiness, rehydrate_harness_plan};
#[cfg_attr(
    not(test),
    allow(
        unused_imports,
        reason = "crate-root implementation paths are also exercised by in-crate tests"
    )
)]
pub(crate) use internal::{
    ActorCommandEffect, ActorCommandReply, ActorControl, AgentCompactSessionOutcome,
    AgentCompactSessionRequest, AgentCompactionReason, AgentContextStatusRequest,
    AgentSessionEndpoint, AgentSessionEndpointError, ArchiveReceipt, ArchiveSession,
    BindingReference, BranchRevision, BranchTransitionMode, ContextEvaluationAudit, DeleteReceipt,
    DeleteSession, DriverState, DurabilityReport, DurableCommandDisposition, DurableCommandRecord,
    DurableOperationKind, DurableOperationRecord, DurableOperationState,
    DurableOperationTransition, EventContext, EventHub, EventHubLimits, EventPipeline, ForkLineage,
    HARNESS_PLAN_COMPONENT_FORMAT_VERSION, HarnessManifestCodecError, HarnessPlanComponentEnvelope,
    HeadKind, ModelRouteBinding, Page, PendingEffectDecisionState, ProducerProvenance,
    RUNTIME_POLICY_REVISION, ReconstructiveComponent, RecoveryAction, RecoveryHandlerSignature,
    RecoveryObligation, RecoveryObligationKind, RevalidationFact, RowStore, RuntimeCanonicalState,
    RuntimeComponentKind, RuntimeDurability, RuntimeLifecycle, RuntimeOperationLedger,
    RuntimeRehydration, RuntimeRehydrationError, RuntimeRevalidationWitness, RuntimeTopology,
    RuntimeWorkingRoot, SemanticCompactionPublication, SessionQuery, SessionStoreCapacity,
    SessionStoreError, SessionSummary, SessionWorkflowId, StateError, StoreAdmission,
    StoreBoundUsage, StoreUsage, ToolBindings, WorkingRecoveryPhase, submit_actor_command,
};

pub use runtime::CompactionTriggerPolicy;

pub use internal::{
    AbandonedTurnClaim, AbandonedTurnReport, AbandonmentCause, Actor, Agent, AgentBuilder,
    AgentConfig, AgentError, AgentErrorKind, AgentEvent, AgentEventKind, AgentRequestPolicy,
    AgentViewReducer, AgentViewSnapshot, AgentViewState, AttemptId, BindingChange, BranchId,
    CachePreferenceStrategy, CallId, CancellationStatus, CapabilityRequirement, CheckpointId,
    Clock, CommandAck, CommandAckDisposition, CommandId, CompactionEventOutcome,
    CompactionEventReason, CompactionMeasurement, CompactionRefusalReason, CompactionRung,
    CompactionSummary, CompilerModelFacts, CompilerRuntimeFacts, CompilerToolFacts, ContentBlock,
    ContextCapacityFailure, ContextOverflowRemedy, ContextSourceCatalog, ContextSourceResolver,
    ContextSourceSelector, ContinuationPreferenceStrategy, ControlError, ControlErrorKind,
    ConversationItem, ConversationItemView, CredentialAccountLabel, CredentialProviderLabel,
    CredentialRefreshDetail, CredentialRefreshDiagnostic, CredentialRefreshFailureClass,
    CredentialRefreshFailureReason, CredentialRefreshPhase, CredentialWait,
    DEFAULT_STORE_OPERATION_TIMEOUT, DataClassification, Digest, DigestDomain, DriverInstanceId,
    DurabilityAttemptKind, DurabilityAttemptOutcome, EffectDecisionChoice, EffectDecisionRef,
    EffectDecisionResolution, EffectDecisionStatus, EventCursor, EventDelivery, EventDeliveryClass,
    EventId, EventLossKind, EventLostRange, EventOrigin, EventScope, EventSequence,
    EventSubscription, EventToolProgress, EventVisibility, FeatureSupportFact, GenerationLimits,
    HarnessCompilerInputs, HarnessProfileCompiler, HarnessProfileId, HarnessProfileProvenance,
    HarnessProfileSpec, HarnessProfileSpecBuilder, HttpStatusClass, IdGenerator,
    InstructionCompositionStrategy, JobHintSource, JobNoticeDelivery, JobPreemption, JobTool,
    LineId, MAX_INSTRUCTION_BYTES, MAX_USER_IMAGE_BYTES, MAX_USER_IMAGES, MAX_USER_MESSAGE_BYTES,
    MIN_EVENT_DEBT_BYTES, ModelAdapterProfileId, ModelFamilyId, ModelId, ModelMeasurement,
    ModelReresolutionError, ModelReresolutionOperation, ModelReresolutionRefusal, ModelReresolver,
    NamespaceId, NormalizedModelEventKind, PendingEffectDecisionView, ProfileError,
    ProfileSemanticVersion, ProgramBasename, ProtocolId, Provenance, RUNTIME_EXECUTOR_STACK_BYTES,
    ReasoningEffort, ReasoningPolicy, ReasoningPreferenceStrategy, RecoveredTurnHandle,
    ReducerError, RegisteredContextSource, ReplayEnvelope, ReplayKindId, ReplayScope, RequestSlots,
    ReresolvedModel, ResolvedCachePlan, ResolvedContextSourceFact, ResolvedContinuationPlan,
    ResolvedHarnessPlan, ResolvedInstructionPlan, ResolvedReasoningPlan, ResolvedToolExposurePlan,
    ResumeOutcome, RunId, SessionId, SteeringStatus, SubscriptionEnd, SubscriptionLimitError,
    SubscriptionLimits, SystemClock, TelemetryContext, TelemetryEmitter, TelemetryObservation,
    TelemetryObservationKind, TelemetrySink, TelemetrySinkError, TelemetryStatus,
    TelemetryTerminalStatus, TextBlock, Timestamp, ToolAuditIdentity, ToolCallAttemptIdentity,
    ToolCallBlock, ToolCallObservation, ToolCallState, ToolCallerClass, ToolCallerLineageView,
    ToolCorrelation, ToolEffect, ToolExecutionOwner, ToolExposureOverride, ToolExposureStrategy,
    ToolMeasurement, ToolName, ToolProgressSummary, ToolResultBlock, ToolResultKind,
    ToolResultObservation, ToolResultPart, Turn, TurnCommand, TurnContextCapacity, TurnControl,
    TurnEventError, TurnEvents, TurnRecoveryOperationId, TurnResult, TurnResultHandle,
    TurnResultOutcome, TurnSubmission, TurnUsage, TurnView, TurnViewState, Usage,
    UsageAggregationError, UsageTotals, UserInput, UserPart, VerifiedContextSourceRef,
    ViewAttachment, ViewError, ViewRequest, WaitOutcome, WaitTargetKind, WeakAgent,
    compile_explicit_profile, compile_explicit_runtime_profile, compiler_model_facts_from_model,
    recommended_neutral_coding_profile,
};

/// The native [`plakous_model::Runtime`] on Tokio.
#[cfg(not(target_arch = "wasm32"))]
pub use tokio_runtime::TokioRuntime;

/// Session-owned process observations and optional host registry.
pub use plakous_tools::{
    JobConfig, JobHost, JobOwner, JobStatus, JobStopReason, JobView, JoinedSessionsPort,
    LocalJobHost,
};
