//! Plakous's dependency-thin public facade.
//!
//! The facade re-exports selected components while preserving their independent
//! usability. Optional services compose the same public model, agent, tool, and
//! provider contracts; the facade does not define competing canonical types or
//! own a second agent runtime.
//!
//! ## Public surface tiers
//!
//! | Tier | Modules | Stability |
//! | --- | --- | --- |
//! | **Embedder workflow** | [`agent`], `application`, [`construction`], `sessions` (including `feed`; feature `store`), [`model`], [`tools`], `profiles`, `prompts`, [`VERSION`] | Exact-set supported inventory in the `tests/fixtures/facade-consumer` fixture |
//! | **Credentials/subscriptions** | `auth`, `subscriptions` | Feature-gated library workflows; supported inventory imports, not product UX |
//! | **Observations** | `exchange_observation` | Passive feature-gated hooks; no dispatch authority |
//! | **Provider integrations** | `openai`, `xai`, `openrouter`, `anthropic`, `openai-compat` | Feature-gated; only inventory-named facade workflows are supported; remaining exports are nameable internals |
//!
//! Maintainer spending policy is intentionally absent from this facade.

#![deny(
    missing_docs,
    rustdoc::broken_intra_doc_links,
    rustdoc::private_intra_doc_links
)]
#![allow(
    clippy::doc_markdown,
    reason = "facade docs name provider brands and exact feature identifiers"
)]

/// The embedding product's client identity on subscription provider
/// requests. An embedder that installs none speaks as `plakous/<version>`.
#[cfg(any(feature = "codex", feature = "grok", feature = "claude"))]
pub mod identity {
    pub use plakous_providers::transport::identity::{
        ClientIdentity, ClientIdentityError, client_identity, install_client_identity,
    };
}

/// Optional observational exchange hooks. These carry no dispatch authority.
#[cfg(any(
    feature = "codex",
    feature = "grok",
    feature = "claude",
    feature = "web-fetch",
    feature = "openrouter",
    feature = "openai",
    feature = "anthropic",
    feature = "xai"
))]
pub mod exchange_observation {
    pub use plakous_providers::transport::{
        ConnectionUse, ExchangeObservation, ExchangeObserver, ExchangeTerminal,
    };
}

#[cfg(feature = "codemode")]
pub mod codemode;
#[cfg(feature = "coding-tools")]
mod coding;
#[cfg(feature = "image-decode")]
mod image_decode;
mod prompt_impl;

/// The Plakous library version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Curated agent facade.
///
/// Prefer this module over depending on `plakous-agent` directly from application
/// code. Use `sessions` (feature `store`) for durable creation, exact opening
/// and recovery; low-level store construction remains component-internal.
///
/// Includes content-free [`TelemetryEmitter`](crate::agent::TelemetryEmitter) / [`TelemetrySink`](crate::agent::TelemetrySink) types for TUI
/// status strips. Telemetry is off unless `AgentBuilder::telemetry` is set.
/// Exact-set inventory: the `tests/fixtures/facade-consumer` fixture.
/// Start with `cancellation_shutdown` or `durable_session` in the examples directory.
///
/// Durable bootstrapping goes through the high-level session workflow. Store,
/// checkpoint, manifest, codec, driver-endpoint and bridge internals are not
/// curated facade types; terminal results expose the authoritative ID, not the
/// full checkpoint.
pub mod agent {
    /// Unsupported runner selection for a wasm32 host (spec 01 §8.5).
    #[cfg(target_arch = "wasm32")]
    #[doc(hidden)]
    pub use plakous_agent::internal::select_runner_backend;
    /// Unsupported runner selection for official hosting (spec 01 §8.5).
    #[doc(hidden)]
    pub use plakous_agent::internal::select_runner_services;
    // The one compaction-scheduling rule (spec 01 §10.3), from the
    // unsupported internal tier: a host's idle fence reads it.
    pub use plakous_agent::internal::{CompactionMeasure, CompactionVerdict, MeasuredFit};
    pub use plakous_agent::{
        AbandonedTurnClaim,
        AbandonedTurnReport,
        AbandonmentCause,
        // Actor lifecycle
        Agent,
        AgentBuilder,
        AgentConfig,
        AgentError,
        AgentErrorKind,
        // Events / presentation (serde on AgentEvent + EventCursor for transcripts)
        AgentEvent,
        AgentEventKind,
        AgentRequestPolicy,
        AgentViewReducer,
        AgentViewSnapshot,
        AgentViewState,
        BindingChange,
        // Profiles / harness
        CachePreferenceStrategy,
        CancellationStatus,
        // Model policy types re-exported for harness construction
        CapabilityRequirement,
        CheckpointId,
        CommandAck,
        CommandAckDisposition,
        CommandId,
        CompactionEventOutcome,
        CompactionEventReason,
        CompactionMeasurement,
        CompactionRefusalReason,
        CompactionRung,
        CompactionSummary,
        CompactionTriggerPolicy,
        ContextOverflowRemedy,
        ContextSourceCatalog,
        ContextSourceResolver,
        ContextSourceSelector,
        ContinuationPreferenceStrategy,
        ControlError,
        ControlErrorKind,
        CredentialAccountLabel,
        CredentialProviderLabel,
        CredentialRefreshDetail,
        CredentialRefreshDiagnostic,
        CredentialRefreshFailureClass,
        CredentialRefreshFailureReason,
        CredentialRefreshPhase,
        CredentialWait,
        DEFAULT_STORE_OPERATION_TIMEOUT,
        Digest,
        DigestDomain,
        DurabilityAttemptKind,
        DurabilityAttemptOutcome,
        // Turn control / nameable return types (facade consumers must name these)
        EffectDecisionChoice,
        // Turns
        EffectDecisionRef,
        EffectDecisionResolution,
        EffectDecisionStatus,
        EventCursor,
        EventDelivery,
        EventLostRange,
        EventScope,
        EventSequence,
        EventSubscription,
        EventVisibility,
        GenerationLimits,
        HarnessProfileId,
        HarnessProfileProvenance,
        HarnessProfileSpec,
        HarnessProfileSpecBuilder,
        HttpStatusClass,
        InstructionCompositionStrategy,
        JobHintSource,
        JobNoticeDelivery,
        JobPreemption,
        JobTool,
        MAX_USER_IMAGE_BYTES,
        MAX_USER_IMAGES,
        MAX_USER_MESSAGE_BYTES,
        ModelMeasurement,
        ModelReresolutionError,
        ModelReresolutionOperation,
        ModelReresolutionRefusal,
        ModelReresolver,
        NormalizedModelEventKind,
        PendingEffectDecisionView,
        ProfileError,
        ProfileSemanticVersion,
        ProgramBasename,
        RUNTIME_EXECUTOR_STACK_BYTES,
        ReasoningEffort,
        ReasoningPolicy,
        ReasoningPreferenceStrategy,
        RecoveredTurnHandle,
        ReducerError,
        RegisteredContextSource,
        RequestSlots,
        ReresolvedModel,
        ResolvedContextSourceFact,
        ResolvedHarnessPlan,
        ResolvedInstructionPlan,
        ResumeOutcome,
        SteeringStatus,
        SubscriptionEnd,
        SubscriptionLimits,
        TelemetryContext,
        TelemetryEmitter,
        TelemetryObservation,
        TelemetryObservationKind,
        TelemetrySink,
        TelemetrySinkError,
        TelemetryStatus,
        TelemetryTerminalStatus,
        // Tool lifecycle observation lineage
        ToolCallObservation,
        ToolCallerClass,
        ToolCallerLineageView,
        ToolExposureStrategy,
        ToolMeasurement,
        Turn,
        TurnCommand,
        TurnControl,
        TurnEventError,
        TurnEvents,
        TurnRecoveryOperationId,
        TurnResult,
        TurnResultHandle,
        TurnResultOutcome,
        TurnSubmission,
        TurnUsage,
        TurnView,
        TurnViewState,
        UserInput,
        UserPart,
        VerifiedContextSourceRef,
        ViewAttachment,
        ViewError,
        ViewRequest,
        WaitOutcome,
        WaitTargetKind,
        WeakAgent,
        compile_explicit_profile,
        compile_explicit_runtime_profile,
    };
    pub use plakous_model::ConversationView;
}
/// Recommended data-only harness profiles shipped with the public facade.
///
/// Provider protocol crates do not own model-facing harness policy. Consumers
/// select these specifications and compile them through
/// [`agent::compile_explicit_profile`].
///
/// The profiles carry the base instructions they name.
pub mod profiles {
    pub use crate::prompt_impl::profiles::{neutral_coding, plak};
}

/// Model-visible instruction text and the first-turn assembler.
///
/// Tool descriptions are not here: a tool's text travels with its pack
/// in the harness layer. This module owns single-agent instruction assembly
/// and bounded `AGENTS.md` and Agent Skills discovery (spec 01 §12).
pub mod prompts {
    pub use crate::prompt_impl::{
        bases, content_filter, identity, instructions, plan, skills, vocabulary,
    };
}

mod native_provider;

/// Release-qualified retrieval facts for portable hosted line construction.
#[cfg(target_arch = "wasm32")]
#[doc(hidden)]
pub mod hosted_retrieval {
    pub use plakous_providers::hosted_retrieval::*;
    pub use plakous_tools::{DEFAULT_WEB_SEARCH_MAX_USES, RetrievalKind};
}

/// Construction helpers that compute library-owned configuration facts.
///
/// These reduce ordinary Custom-model construction to the facts a caller
/// actually owns. They materialize complete configuration and never discover a
/// credential, select a provider default, or fall back across routes.
pub mod construction;

/// A scriptable offline model for tests, examples and embedder demos: text,
/// reasoning and tool-call replies, chunked streaming, usage, deterministic
/// errors and captured requests, with no provider feature or credential.
pub mod faux;

/// Unsupported runner ends for official hosting (spec 01 §8.4): the runner
/// service and its daemon, the host's link, and the wire protocol.
#[doc(hidden)]
#[cfg(all(not(target_arch = "wasm32"), feature = "runner"))]
pub mod runner {
    pub use plakous_runner::*;
}

#[cfg(all(target_arch = "wasm32", feature = "runner"))]
compile_error!("the native runner integration does not build for wasm32; select `runner-protocol`");

/// Unsupported portable runner wire protocol (spec 01 §8.4) for hosts
/// without the native link.
#[doc(hidden)]
#[cfg(all(
    feature = "runner-protocol",
    any(target_arch = "wasm32", not(feature = "runner"))
))]
pub mod runner {
    pub use plakous_runner::protocol;
}

/// Who holds route credentials: local custody or a credential gateway
/// (unsupported for embedders; official hosting threads it to every route).
#[cfg(any(
    feature = "anthropic",
    feature = "openai",
    feature = "xai",
    feature = "openrouter",
    feature = "codex",
    feature = "grok",
    feature = "claude",
    feature = "gateway-client"
))]
#[doc(hidden)]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod custody;

/// Unsupported credential gateway seam for official hosting (spec 01 §7.1,
/// §7.5, §13.1): the custody seam, the wire protocol, the relay client and
/// remote custodian, and the relay server core over local custody.
#[cfg(feature = "gateway-client")]
#[doc(hidden)]
pub mod gateway;

/// High-level exact session workflows and opaque backend composition.
///
/// This surface exposes semantic locators and reports only. Store traits,
/// leases, compare-and-swap operations, object graphs, and SQL remain private.
#[cfg(feature = "store")]
pub mod sessions;

#[cfg(all(feature = "store", feature = "test-support"))]
mod test_session_lease;
#[cfg(all(feature = "store", not(feature = "test-support")))]
mod test_session_lease {
    pub(crate) fn session_lease_seconds_override() -> Option<String> {
        None
    }
}

#[cfg(any(feature = "anthropic", feature = "claude"))]
mod anthropic_retrieval;
#[cfg(feature = "openrouter")]
mod openrouter_retrieval;
#[cfg(any(
    feature = "openai",
    feature = "xai",
    feature = "codex",
    feature = "grok"
))]
mod responses_images;
#[cfg(any(
    feature = "openai",
    feature = "xai",
    feature = "codex",
    feature = "grok"
))]
mod responses_retrieval;
#[cfg(any(
    feature = "anthropic",
    feature = "openai",
    feature = "openrouter",
    feature = "xai",
    feature = "claude",
    feature = "codex",
    feature = "grok"
))]
mod retrieval_outcome;
#[cfg(test)]
mod test_model;

#[cfg(not(target_arch = "wasm32"))]
pub mod application;
pub mod runtime;
#[cfg(not(target_arch = "wasm32"))]
pub mod subscriptions;
/// Subscription route identity and the gateway-custodied subscription routes.
///
/// A hosted line holds no subscription secret, consent or refresh loop: the
/// credential gateway's custodian holds each login. The route constructors
/// configure one exact selected model whose catalog reads and inference relay
/// through the gateway, each physical dispatch under the caller's
/// subscription request gate.
#[cfg(target_arch = "wasm32")]
pub mod subscriptions {
    pub use crate::native_provider::{NativeProvider, NativeToolMode};
    pub use plakous_model::subscription_limit::{
        InMemorySubscriptionRequestGate, SubscriptionGateClock, SubscriptionRequestGate,
        SubscriptionRequestLimits, TurnScopedSubscriptionRequestGate,
    };

    #[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
    mod catalog_share;
    #[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
    mod gateway_reresolve;
    #[cfg(all(
        feature = "gateway-client",
        any(feature = "claude", feature = "codex", feature = "grok")
    ))]
    mod gateway_routes;
    #[cfg(all(feature = "gateway-client", feature = "codex"))]
    mod guidance;
    #[cfg(all(
        feature = "gateway-client",
        any(feature = "claude", feature = "codex", feature = "grok")
    ))]
    mod scope;
    #[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
    pub use catalog_share::{CatalogKey, CatalogShare, ShareFuture};
    #[cfg(all(feature = "gateway-client", feature = "codex"))]
    pub use gateway_routes::GatewayCodexCatalog;
    #[cfg(all(feature = "gateway-client", feature = "claude"))]
    pub use gateway_routes::claude_with_gateway;
    #[cfg(all(feature = "gateway-client", feature = "grok"))]
    pub use gateway_routes::grok_with_gateway;
    #[cfg(all(
        feature = "gateway-client",
        any(feature = "claude", feature = "codex", feature = "grok")
    ))]
    pub use gateway_routes::{
        GatewaySubscriptionError, GatewaySubscriptionRoute, gateway_route_selection,
    };
    #[cfg(all(feature = "gateway-client", feature = "codex"))]
    pub use plakous_providers::openai::CodexCatalogSnapshot;
    #[cfg(all(feature = "gateway-client", feature = "grok"))]
    pub use plakous_providers::xai::XaiCatalogSnapshot;
}

mod providers;
#[allow(
    unused_imports,
    reason = "the glob is empty when no provider feature is selected"
)]
pub use providers::*;

/// Provider-neutral auth foundations (secrets, private store, OAuth helpers).
///
/// Externally owned login-store readers and brokers were removed from the
/// product path. Plak-owned OAuth (`codex` / `grok` / `claude` / provider
/// `native-auth`) is the only supported login surface. This module re-exports
/// neutral credential, OAuth and account-binding foundations for embedders.
#[cfg(feature = "auth")]
pub mod auth {
    #[cfg(unix)]
    #[doc(hidden)]
    pub use plakous_providers::auth::private_temps;
    pub use plakous_providers::auth::{
        AccountBinding, AuthSingleFlight, CallbackBinding, CredentialFence, CredentialGeneration,
        CredentialSlotId, CredentialStatus, ExposeSecret, OfflineCredentialLifecycle, PkceS256,
        SecretBytes, SecretString, SecretStringExt, SubscriptionIntegrationProfileId,
        generate_oauth_correlation_token, oauth_pins, oauth_workflow,
    };
    #[cfg(not(target_arch = "wasm32"))]
    pub use plakous_providers::auth::{CredentialRecord, PrivateCredentialStore};
}

/// Shared injected API-key secrets and exact-route generation sources.
///
/// Keys cannot be cloned or serialized. Raw bearer text is not a supported
/// facade operation, no provider alias adds a bearer reader, and facade
/// consumers cannot construct built-in bearer requests.
#[cfg(any(
    feature = "auth",
    feature = "anthropic",
    feature = "claude",
    feature = "codex",
    feature = "grok",
    feature = "openai",
    feature = "openrouter",
    feature = "xai"
))]
pub mod api_key {
    pub use plakous_providers::auth::api_key::{
        ApiKey, ApiKeyAuthorityToken, ApiKeyError, ApiKeyGenerationGrant, ApiKeyRequest,
        ApiKeySource, CredentialGenerationFingerprint, CredentialGenerationFingerprintError,
        CredentialProviderTag, StaticApiKeySource,
    };
}
/// Curated provider-neutral model contracts for facade consumers.
///
/// The implementation crate is intentionally not aliased wholesale. In
/// particular, release-owned Standard-integration authority and protocol-family
/// artifact sealing stay behind their owning provider/family boundaries.
/// Deterministic repository fixtures are absent as well.
pub mod model {
    pub use plakous_model::{
        Actor, AssemblerLimits, AttemptId, AudioBlock, BlockCompleted, BlockStart, BlockStarted,
        BranchId, CANONICAL_ITEM_PREFIX_DIGEST_REVISION, CONTEXT_PLANNER_POLICY_REVISION,
        CONTEXT_PLANNER_STRATEGY_REVISION, CachePolicy, CallId, CancellationFuture,
        CancellationToken, CanonicalHistory, CanonicalItemPrefixIdentity, CanonicalSegmentIter,
        CanonicalSegments, Capability, CapabilityConstraints, CapabilityDecision,
        CapabilityOutcome, CapabilityRequirement, CapabilitySet, CapacityCertificate, CapacityRule,
        CheckpointId, CitationAdded, CitationBlock, CitationRange, CitationSource, CitationTarget,
        CitationUnit, Clock, CompactionBlock, CompactionReplayBinding,
        CompiledProviderConfiguration, CompiledToolProjectionV2, ConfiguredLanguageModel,
        ConfiguredTool, ContentBlock, ContentError, ContextAdmission, ContextAdmissionError,
        ContextAdmissionRequirement, ContextAnchor, ContextCapacity, ContextCapacityFailure,
        ContextContract, ContextContractError, ContextEvidenceClass, ContextEvidenceSource,
        ContextHeadroom, ContextHistoryPlan, ContextHistoryStrategy, ContextInputParts,
        ContextMeasurement, ContextNonGuaranteeDisposition, ContextOverflow,
        ContextPlannerDisposition, ContextPlannerDispositionKind, ContextRequestAnchor,
        ContextRetainedTail, ContextScope, ContextSelectedIntentGroup, ContextSelectedSegment,
        ContextStatus, ContextStatusKind, ContextSummaryRetainedTail, ContextUnavailable,
        ContextWireInput, ConversationItem, ConversationItemIter, ConversationItems,
        ConversationPrefixIdentity, ConversationView, CountBound, CountCertificateKind,
        CountObservation, CredentialSelectionId, DataClassification, Digest, DigestAlgorithm,
        DigestDomain, DigestError, DocumentBlock, DriverInstanceId,
        EFFECTIVE_PROVIDER_CONFIGURATION_COMPILER_REVISION, EffectiveProviderConfiguration,
        EffectiveProviderConfigurationId, EntryId, EventId, EvidenceFreshness, FactProvenance,
        FactSource, FamilyArtifactError, FamilyPolicyEnvelope, FeatureSupport, FinishDetails,
        FinishReason, FixedClock, GenerationLimits, HistoryError, HistoryPlanningError,
        HistorySegment, HistorySegmentKind, HostedRetrievalSupport, HostedRetrievalTable,
        HostedRetrievalTool, HostedRetrievalUnsupported, HostedTool, IdGenerator, IdentityError,
        ImageBlock, ImageDetailHint, InstructionBlock, InstructionSource, IntegrationClass,
        LanguageModel, LimitOverflow, LineId, LocalDurabilityDisposition,
        MAX_CONTEXT_PLANNER_SEGMENTS, MAX_FAMILY_ARTIFACT_BYTES, MAX_FAMILY_POLICY_BYTES,
        MAX_MODEL_PAID_RECOVERY_BYTES, MAX_MODEL_PROVIDER_CODE_BYTES,
        MAX_MODEL_PROVIDER_REQUEST_ID_BYTES, MAX_PREPARED_CALL_RECORD_BYTES,
        MAX_PREPARED_WIRE_BYTES, MAX_PROVIDER_CALL_RECOVERY_LOCATOR_BYTES,
        MAX_PROVIDER_SEMANTIC_EVIDENCE_BYTES, MAX_RUNTIME_ADMISSION_WITNESS_BYTES,
        MAX_SAFE_DIAGNOSTIC_BYTES, MODEL_CALL_RECOVERY_EVIDENCE_SEMANTIC_REVISION,
        MODEL_CALL_RECOVERY_REQUEST_SEMANTIC_REVISION,
        MODEL_CALL_RECOVERY_RESULT_SEMANTIC_REVISION, McpServerId, MeasurementCertificate,
        MediaSource, ModelAdapterProfileId, ModelCacheAffinity, ModelCacheAffinityError,
        ModelCallContext, ModelCallRecoveryError, ModelCallRecoveryEvidence,
        ModelCallRecoveryOperation, ModelCallRecoveryOutcome, ModelCallRecoveryRequest,
        ModelCallRecoveryResult, ModelContentContractV1, ModelControlStream, ModelDiagnostic,
        ModelDispatchRejection, ModelDispatchRejectionClass, ModelDispatchRejectionPhase,
        ModelError, ModelErrorContext, ModelErrorContextError, ModelErrorKind, ModelErrorPhase,
        ModelErrorTarget, ModelEvent, ModelFamilyId, ModelHttpStatus, ModelId,
        ModelImplementationIdentity, ModelNetworkFailure, ModelNetworkTransmission, ModelOperation,
        ModelOperationRoot, ModelPaidProviderAcceptance, ModelPaidRecovery, ModelPaidRecoveryBytes,
        ModelPaidRecoveryRequirement, ModelPaidTerminalFacts, ModelPreparationContext,
        ModelPreparationError, ModelPreparationErrorKind, ModelProviderCode,
        ModelProviderRequestId, ModelRequest, ModelRequestBuilder, ModelResponse,
        ModelResponseAssembler, ModelResponseMetadata, ModelRetry, ModelRetryCause,
        ModelRetryDeclineReason, ModelRetryDelay, ModelRetryLoss, ModelRetryPhase, ModelRetryRisk,
        ModelRetryability, ModelStream, ModelStreamActivity, ModelStreamItem, ModelTransportFault,
        NamespaceId, NativeOptions, OpaqueBlock, OpaqueFallback, OutputBoundDisposition,
        OutputFormat, OutputLocation, OutputPolicy, OutputReservation,
        PORTABLE_TOOL_SCHEMA_REVISION, PORTABLE_TOOL_SCHEMA_V2_REVISION,
        PREPARED_CALL_RECORD_SEMANTIC_REVISION, PROVIDER_OPERATION_SEMANTIC_REVISION,
        PROVIDER_RECOVERY_LOCATOR_SEMANTIC_REVISION, ParallelToolDisposition, PlanDiagnostic,
        PortableToolSchemaV1, PortableToolSchemaV2, PreparedCacheUse, PreparedCallError,
        PreparedCallRecord, PreparedModelCall, PreparedModelProjection, PreparedOutputLimit,
        PreparedOutputLimitSource, PreparedTokenProjection, ProcessingTierDisposition,
        PromptCacheDiagnosis, PromptCacheMissReason, ProtocolId, Provenance,
        ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderCallRecoveryLocator,
        ProviderCallRecoveryLocatorStage, ProviderConfigurationError, ProviderEvent,
        ProviderProfileRevisionId, ProviderRouteSelection, ProviderSemanticEvidence,
        ProviderServiceTierId, ProviderStorageDisposition, QualifiedTokens,
        REPLACED_TOOL_RESULT_MARKER, ReachabilityProbe, ReachabilityProbeOperation, ReasoningBlock,
        ReasoningDelta, ReasoningEffort, ReasoningEffortDisposition, ReasoningIncludeDisposition,
        ReasoningPolicy, ReasoningReplayBound, ReasoningSummaryDisposition, ReasoningVisibility,
        ReasoningVisibilityBound, RedactedModelErrorSource, RefusalBlock, RegisteredLanguageModel,
        ReplayDisposition, ReplayEnvelope, ReplayKindId, ReplayScope, RequestError,
        RequestMetadata, ResolvedModelDescriptor, ResolvedProviderAuthorityBinding,
        ResponseStarted, ResponseStateDisposition, RetainedHistorySegmentIter,
        RetentionDisposition, RouteId, RunId, RuntimeAdmissionWitness, RuntimeModelAuthority,
        RuntimeModelAuthorityError, RuntimeModelAuthorityOperation,
        RuntimeModelAuthorityWaitOperation, SELECTED_PROVIDER_CONFIGURATION_REVISION,
        SEMANTIC_COMPACTION_CUT_REVISION, SEMANTIC_COMPACTION_INSTRUCTION,
        SEMANTIC_COMPACTION_MAX_OUTPUT_TOKENS, SEMANTIC_COMPACTION_SUMMARY_TOKENS,
        SEMANTIC_JSON_REVISION, SESSION_WORKFLOW_ROOT_ID_BYTES, SUBSCRIPTION_BALANCE_PAY_AS_YOU_GO,
        SUBSCRIPTION_BALANCE_PREPAID_CREDITS, SafeDiagnostic, SafeLimit,
        SelectedProviderConfiguration, SelectedProviderConfigurationId, SemanticCompactionCut,
        SemanticCompactionCutError, SemanticJsonError, SemanticJsonV1, SequenceIdGenerator,
        ServedBy, SessionId, SessionLineage, SessionWorkflowRootId, StableRequestPrefix,
        StableRequestPrefixDrift, StableRequestPrefixField, StartModelCall,
        StartModelCallWithControl, SubscriptionUsageBalance, SubscriptionUsageCredentialState,
        SubscriptionUsageMeter, SubscriptionUsagePercent, SubscriptionUsagePeriod,
        SubscriptionUsageRead, SubscriptionUsageSnapshot, SubscriptionUsageUnavailable,
        SubscriptionUsageValueError, SubscriptionUsageWindow, SummarizedTurns, Support,
        SystemClock, SystemIdGenerator, TextBlock, TextDelta, TextPhase, Timestamp, ToolCallBlock,
        ToolCallState, ToolCallerDisposition, ToolCallerLineage, ToolChoice, ToolConcurrency,
        ToolCorrelation, ToolDefinition, ToolEffect, ToolExecutionDisposition, ToolExecutionOwner,
        ToolInputContract, ToolInputDelta, ToolName, ToolOutputContract, ToolPresentationMode,
        ToolResourceKey, ToolResultBlock, ToolResultKind, ToolResultPart, ToolResultUpdateBlock,
        TurnId, TurnOrigin, Usage, UsageUpdate, Utf8TextContractV1, ValidatedRequestPlan,
        ValidationError, ValidationMode, WorkingProjection, WorkingProjectionLimits,
        context_occupancy_tokens, hex_lower, now_unix_millis, now_unix_secs, sha256_bytes,
        sha256_hex,
    };
}
/// External cloud agents: the provider seam, the Amp Threads API v2 client
/// and the `external_agent_*` tool pack.
#[cfg(feature = "external-agents")]
pub mod external_agents;
/// Model Context Protocol client: a process-wide server pool, frozen tool
/// listings and the MCP tool pack.
pub mod mcp;
mod packs;

/// Curated tool extension and configuration surface.
///
/// Dispatch capabilities and runtime authority stay private to the agent
/// driver. Consumers may describe, register, and implement tools, but cannot
/// mint an admitted invocation or participate in durable effect arbitration.
///
/// The process tools' dispatch is private: a consumer cannot start a
/// process as `bash` does, nor poll or stop one as `process_wait` and
/// `process_stop` do.
pub mod tools {
    #[cfg(feature = "coding-tools")]
    pub use crate::coding::{
        CodingRole, compile_surface, compile_surface_with_deferred, deferred_for_role,
        standard_coding_menus, standard_coding_packs, standard_coding_packs_in_memory,
        standard_coding_packs_with_files, surface_packs,
    };
    #[cfg(feature = "image-decode")]
    pub use crate::image_decode::ToolImageDecoder;
    #[cfg(feature = "coding-tools")]
    pub use crate::packs::files::FilesToolPack;
    #[cfg(feature = "coding-tools")]
    pub use crate::packs::process::{ProcessPackConfig, ProcessSessionTools, ProcessToolPack};
    /// What decoding one tool-result image may cost (`image-decode`).
    #[cfg(feature = "image-decode")]
    pub use plakous_image::{DecodeLimits, MAX_TOOL_IMAGE_BYTES, MAX_TOOL_IMAGE_EDGE};
    #[cfg(unix)]
    pub use plakous_tools::HostExecutionBackend;

    /// Hosted retrieval: the neutral port a route implements and the local
    /// wrapper tools that call it, one isolated side request per call.
    pub mod web {
        /// The Plak-run `fetch_url` tool, selected independently of providers:
        /// Plak itself fetches the page, natively over its public-only client
        /// and on wasm32 over the host's Fetch port.
        #[cfg(feature = "web-fetch")]
        pub use crate::packs::web::FetchUrlPack;
        /// The `image_gen` execution pack, selected by provider routes, not MCP
        /// or the independent local page fetcher.
        #[cfg(any(
            feature = "anthropic",
            feature = "codex",
            feature = "grok",
            feature = "claude",
            feature = "openai",
            feature = "openrouter",
            feature = "xai"
        ))]
        pub use crate::packs::web::ImageGenPack;
        pub use crate::packs::web::{
            DEFAULT_FETCH_MAX_BYTES, DEFAULT_FETCH_TIMEOUT_SECONDS, FetchUrlLimits,
            MAX_FETCH_MAX_BYTES, MAX_FETCH_REDIRECTS, MAX_FETCH_TIMEOUT_SECONDS,
            MAX_INLINE_FETCH_TEXT_BYTES,
        };
        /// Transport-free image generation vocabulary remains available without
        /// an execution pack or a compiled provider.
        pub use crate::packs::web::{
            ImageGenFuture, ImageGenPort, ImageGenRequest, ImageGenSource,
            MAX_IMAGE_EDIT_INPUT_BYTES, MAX_IMAGE_EDIT_INPUTS, MAX_IMAGE_PROMPT_BYTES,
        };
        pub use crate::packs::web::{
            MAX_DOMAINS, MAX_PROMPT_BYTES, MAX_QUERY_BYTES, MAX_URL_BYTES, RetrievalOptions,
            WebTool, WebToolPack, render_outcome,
        };
        pub use plakous_tools::{
            DEFAULT_WEB_SEARCH_MAX_USES, RetrievalError, RetrievalErrorKind, RetrievalFuture,
            RetrievalKind, RetrievalOutcome, RetrievalPort, RetrievalRequest, RetrievalSource,
            RetrievalUsage,
        };
    }
    /// Deferred capabilities: the catalog behind `tool_search` and
    /// `tool_call`, and each optional pack's or MCP server's exposure.
    pub use plakous_tools::deferred;
    /// Unsupported hosting seam: what a job's output tail cut inside its
    /// only line starts with.
    #[doc(hidden)]
    pub use plakous_tools::internal::JOB_TAIL_FRAGMENT;
    /// Unsupported fixed Changes execution seam for official hosting.
    #[doc(hidden)]
    pub use plakous_tools::internal::changes;
    /// Unsupported host-owned service and Changes child shutdown seam.
    #[cfg(unix)]
    #[doc(hidden)]
    pub use plakous_tools::internal::host_child_shutdown;
    /// Unsupported preview-minimization seam for official observation and hosting.
    #[doc(hidden)]
    pub use plakous_tools::internal::preview as preview_redaction;
    /// Unsupported runner seam for official hosting (spec 01 §8.5): each
    /// node receives explicit services; no process-wide runner is selected.
    #[doc(hidden)]
    pub use plakous_tools::internal::runner;
    pub use plakous_tools::{
        AlwaysAllowPolicy, ArgumentLimits, CompiledSurface, DelegationSourceRevision, Earned,
        EffectAuthorizationBinding, EffectDecision, EffectDecisionAuditId,
        EffectDecisionDisposition, EffectDecisionPrompt, EnvironmentDelegation,
        EnvironmentVariableName, EnvironmentVariableValue, ExecutionBackend,
        ExecutionBackendAuthorityId, ExecutionBackendAuthorityRevision, ExecutionBackendDescriptor,
        ExecutionBackendError, ExecutionBackendErrorKind, ExecutionBackendFuture,
        ExecutionBackendIdentity, ExecutionBackendKind, ExecutionBackendSemanticRevision,
        ExecutionContainmentDescriptor, ExecutionEnvironment, ExecutionEnvironmentConfig,
        ExecutionEnvironmentDescriptor, ExecutionEnvironmentError, ExecutionEnvironmentErrorKind,
        ExecutionEnvironmentLimits, ExecutionEnvironmentScope, ExecutionWorkspace,
        FilesystemContainment, FrozenToolExposureDescriptor, FrozenToolRegistry,
        FrozenToolRegistryDescriptor, HostPathFormat, HostProcessOptions, IsolationLevel,
        JobConfig, JobHost, JobHostCapacity, JobOutputRoot, JobOwner, JobStatus, JobStopReason,
        JobView, JoinedProcessCommand, JoinedProcessInputDisposition, JoinedProcessSessionId,
        JoinedProcessSessions, JoinedProcessShellProfile, JoinedProcessStartRequest,
        JoinedProcessStatus, JoinedProcessTerminalMode, JoinedSessionsPort, LineOwner,
        LiteralProcessIntent, LiteralProcessRequest, LiteralProcessResult, LocalJobHost,
        LocalWorkspaceProbe, MAX_MCP_SERVER_NAME_BYTES, McpServerName, MenuBinding, MenuEntry,
        MenuOperation, MenuOrdinal, MenuOutput, MenuShape, NamespaceClash, NamespaceClashReason,
        NamespacePresentation, NetworkContainment, OperationClass, OperationContext,
        PROCESS_OBSERVATION_BYTES, PROCESS_SESSION_CAPABILITY_NAME,
        PROCESS_TOOL_PROJECTION_REVISION, PassthroughPack, PreparedLiteralProcess,
        PresentationProvider, ProbeError, ProcessContainment, ProductPaths,
        ProjectionCandidateAdmission, PromptContribution, ProviderModelProjectionIdentityV2,
        ReadOnlyToolPolicy, RegisteredToolId, RegisteredToolIdentity, RepositoryMatchCase,
        RepositoryQuery, RepositoryQueryLimits, RepositoryQueryMatch, RepositoryQueryResult,
        RepositoryQueryStopReason, RunnerId, SafeErrorMessage, SchemaLimits,
        SemanticToolRegistration, ToolBindingError, ToolContext, ToolDescriptorError, ToolExecutor,
        ToolExecutorBindingIdentity, ToolExecutorBindings, ToolExecutorBindingsBuilder,
        ToolExecutorId, ToolExposure, ToolExposureBinding, ToolExposureMap, ToolFuture,
        ToolInvocation, ToolInvocationRequest, ToolOutcome, ToolOutcomeKind, ToolOutcomeLimits,
        ToolOwnerClass, ToolPack, ToolPolicy, ToolPolicyDecision, ToolPolicyDenial,
        ToolPolicyFuture, ToolPolicyRequest, ToolPolicyRevision, ToolPreempt, ToolProgress,
        ToolProjectionLoweringV2, ToolProjectionMap, ToolRegistration, ToolRegistryBuilder,
        ToolRegistryLimits, ToolRuntimeError, ToolRuntimeErrorKind, ValidatedArguments,
        ValidatedToolSchema, WaitFact, WaitWake, WorkspaceContentIdentity,
        WorkspaceExpectedFileState, WorkspaceMutation, WorkspaceMutationDisposition,
        WorkspaceMutationResultItem, WorkspaceMutationTransaction,
        WorkspaceMutationTransactionResult, WorkspacePolicy, WorkspaceProbe, WorkspaceReadCursor,
        WorkspaceReadSlice, WorkspaceReadSliceRequest, WorkspaceReplacement, compile, compile_over,
        drifted_pins, menu_names, operation_context, register_packs,
    };
    pub use plakous_tools::{
        DeferredCatalog, DeferredReturns, DeferredTool, TOOL_CALL_NAME, TOOL_SEARCH_NAME,
        mcp_namespace, partition_by_exposure,
    };
    pub use plakous_tools::{
        ImageHeader, ImageNormalizationError, ImageNormalizer, ImageSniffError, PreparedImage,
        sniff_image,
    };
}
