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
//! Maintainer spending policy is intentionally absent from this facade:
//!
//! ```compile_fail
//! use plakous::platforms::PaidPlatformAuthorityPaths;
//! ```

//!
//! ```compile_fail
//! use plakous::live_platform::PaidAuthorityStore;
//! ```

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
/// Full durable bootstrapping is sealed behind the high-level session workflow:
///
/// ```compile_fail
/// use plakous::agent::AgentBuilder;
///
/// async fn cannot_bootstrap(builder: AgentBuilder) {
///     let _ = builder.build_durable(todo!()).await;
/// }
/// ```
///
/// The private-driver session endpoint is not an agent capability:
///
/// ```compile_fail
/// use plakous::agent::Agent;
///
/// fn cannot_get_endpoint(agent: &Agent) {
///     let _ = agent.session_endpoint();
/// }
/// ```
///
/// Full checkpoint manifests are not available from an agent:
///
/// ```compile_fail
/// use plakous::agent::Agent;
///
/// fn cannot_get_checkpoint(agent: &Agent) {
///     let _ = agent.checkpoint();
/// }
/// ```
///
/// Store-origin internals are not available from facade errors:
///
/// ```compile_fail
/// use plakous::agent::AgentError;
///
/// fn cannot_get_store_error(error: &AgentError) {
///     let _ = error.store_error();
/// }
/// ```
///
/// Terminal results expose the authoritative ID, not the full checkpoint:
///
/// ```compile_fail
/// use plakous::agent::TurnResult;
///
/// fn cannot_get_checkpoint(result: &TurnResult) {
///     let _ = result.checkpoint();
/// }
/// ```
///
/// Full checkpoint aggregates are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::RuntimeCheckpoint;
/// ```
///
/// Store implementation failures are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::SessionStoreError;
/// ```
///
/// Private-driver endpoints are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::AgentSessionEndpoint;
/// ```
///
/// Reconstruction-complete route bindings are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::ModelRouteBinding;
/// ```
///
/// Runtime manifests are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::RuntimeManifest;
/// ```
///
/// Store authority is not a curated facade type:
///
/// ```compile_fail
/// use plakous::agent::SessionStore;
/// ```
///
/// The durable runtime is not a curated facade type:
///
/// ```compile_fail
/// use plakous::agent::DurableSessionRuntime;
/// ```
///
/// Object codecs and object graphs are not curated facade types:
///
/// ```compile_fail
/// use plakous::agent::RuntimeCheckpointCodec;
/// ```
///
/// ```compile_fail
/// use plakous::agent::RuntimeObject;
/// ```
///
/// Implementation bridge modules are not exposed through the facade:
///
/// ```compile_fail
/// use plakous::agent::facade_support;
/// ```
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

/// Curated Anthropic integration configuration.
///
/// Includes the API-key `AnthropicLanguageModel` and its explicit credential
/// inputs. Route qualification and admission remain separate from nameability.
#[cfg(feature = "anthropic")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod anthropic {
    pub use crate::anthropic_retrieval::AnthropicRetrievalPort;
    pub use plakous_providers::anthropic::ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS;
    pub use plakous_providers::anthropic::AnthropicRetrieval;
    pub use plakous_providers::anthropic::{
        ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL,
    };
    pub use plakous_providers::anthropic::{
        ANTHROPIC_API_VERSION, ANTHROPIC_MESSAGES_PATH, ANTHROPIC_PLATFORM_ORIGIN,
        AnthropicApiKeyRequest, AnthropicApiModel, AnthropicApiModelStatus, AnthropicBetaFeature,
        AnthropicError, AnthropicErrorKind, AnthropicErrorPhase, AnthropicKeySource,
        AnthropicLanguageModel, AnthropicListedModel, AnthropicMessagesDialect,
        AnthropicPlatformCapabilityProfile, AnthropicPlatformModelConfig,
        AnthropicPlatformModelResolver, ApiKey, CLAUDE_ENROLLMENTS, CLAUDE_SONNET_4_6_MODEL_ID,
        CLAUDE_SONNET_5_MODEL_ID, ClaudeEnrollment, RetryAdvice, RetrySafety,
        accept_anthropic_listed_models, anthropic_api_bundled_listing,
        anthropic_api_key_fingerprint, anthropic_api_models, claude_enrollment,
        claude_max_output_tokens, list_anthropic_api_models,
    };

    /// Configures the exact Messages route over the host's v3 credential gateway.
    ///
    /// # Errors
    /// Returns an error if the route facts, credential binding, or behavior are not admitted.
    #[cfg(target_arch = "wasm32")]
    pub async fn configured_with_gateway(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        source: std::sync::Arc<AnthropicKeySource>,
        account: &str,
        model: &AnthropicApiModel,
        admitted_facts: &[u8],
        behavior: plakous_model::ProviderBehaviorConfiguration,
        maximum_projected_input: std::num::NonZeroU64,
    ) -> Result<plakous_model::ConfiguredLanguageModel, AnthropicError> {
        AnthropicLanguageModel::configured_with_gateway(
            source,
            account,
            model,
            admitted_facts,
            behavior,
            maximum_projected_input,
            &gateway.transport(),
            clock,
        )
        .await
    }

    /// [`configured_with_gateway`] with the route's hosted web search and
    /// page fetch port on the same route, key, model and gateway client.
    ///
    /// # Errors
    /// Returns an error if the route facts, credential binding, or behavior are not admitted.
    #[cfg(target_arch = "wasm32")]
    pub async fn configured_with_gateway_and_retrieval(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        source: std::sync::Arc<AnthropicKeySource>,
        account: &str,
        model: &AnthropicApiModel,
        admitted_facts: &[u8],
        behavior: plakous_model::ProviderBehaviorConfiguration,
        maximum_projected_input: std::num::NonZeroU64,
    ) -> Result<
        (
            plakous_model::ConfiguredLanguageModel,
            AnthropicRetrievalPort,
        ),
        AnthropicError,
    > {
        AnthropicLanguageModel::configured_with_gateway_retrieval(
            source,
            account,
            model,
            admitted_facts,
            behavior,
            maximum_projected_input,
            &gateway.transport(),
            clock,
        )
        .await
        .map(|(configured, retrieval)| (configured, AnthropicRetrievalPort::new(retrieval)))
    }
}
/// Provider-neutral auth foundations (secrets, private store, OAuth helpers).
///
/// Externally owned login-store readers and brokers were removed from the
/// product path. Plak-owned OAuth (`codex` / `grok` / `claude` / provider
/// `native-auth`) is the only supported login surface. This module re-exports
/// neutral credential, OAuth and account-binding foundations for embedders.
///
/// ```compile_fail
/// use plakous::auth::ExistingLoginAccess;
/// ```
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
/// facade operation:
///
/// ```compile_fail
/// use plakous::api_key::ApiKey;
/// let key = ApiKey::new("synthetic-key").unwrap();
/// let _ = key.clone();
/// ```
///
/// ```compile_fail
/// use plakous::api_key::ApiKey;
/// let key = ApiKey::new("synthetic-key").unwrap();
/// let _ = serde_json::to_string(&key);
/// ```
///
/// ```compile_fail
/// use plakous::api_key::ApiKey;
/// let key = ApiKey::new("synthetic-key").unwrap();
/// let _ = key.expose_secret();
/// ```
///
/// No provider alias adds a bearer reader:
///
/// ```compile_fail
/// use plakous::auth::ExposeSecret;
/// fn cannot_read(key: &plakous::anthropic::ApiKey) {
///     let _ = key.expose_secret();
/// }
/// ```
///
/// ```compile_fail
/// use plakous::auth::ExposeSecret;
/// fn cannot_read(key: &plakous::openai::ApiKey) {
///     let _ = key.expose_secret();
/// }
/// ```
///
/// ```compile_fail
/// use plakous::auth::ExposeSecret;
/// fn cannot_read(key: &plakous::openrouter::ApiKey) {
///     let _ = key.expose_secret();
/// }
/// ```
///
/// ```compile_fail
/// use plakous::auth::ExposeSecret;
/// fn cannot_read(key: &plakous::xai::ApiKey) {
///     let _ = key.expose_secret();
/// }
/// ```
///
/// Built-in bearer requests cannot be constructed by a facade consumer:
///
/// ```compile_fail
/// let _ = plakous::anthropic::AnthropicApiKeyRequest::platform();
/// ```
///
/// ```compile_fail
/// let _ = plakous::xai::XaiPlatformApiKeyRequest::platform();
/// ```
///
/// ```compile_fail
/// fn cannot_request(reference: &plakous::openai::CredentialReference,
///                   origin: &plakous::openai::EndpointOrigin) {
///     let _ = plakous::openai::OpenAiApiKeyRequest::new(reference, origin);
/// }
/// ```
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
/// Deterministic repository fixtures are absent as well:
///
/// ```compile_fail
/// use plakous::model::ScriptedModel;
/// ```
///
/// Release-owned Standard integration authority is not a facade capability, so
/// descriptor, evidence, identity, registration, and configured-model minting
/// cannot be invoked by facade-only consumers:
///
/// ```compile_fail
/// use plakous::model::StandardIntegrationAuthority;
/// ```
///
/// Protocol-family artifact production and sealing likewise stay private to
/// their owning kernels:
///
/// ```compile_fail
/// use plakous::model::{FamilyArtifactProducerFacts, SealedFamilyArtifactCandidate};
/// ```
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
/// Exact-origin OpenAI API-key execution and the separate Codex subscription integration.
///
/// The colliding upstream names are re-exported only under `OpenAi*` names:
///
/// ```compile_fail
/// use plakous::openai::SecretString;
/// ```
///
/// ```compile_fail
/// use plakous::openai::ConfigError;
/// ```
///
/// ```compile_fail
/// use plakous::openai::AuthError;
/// ```
#[cfg(feature = "openai")]
pub mod openai {
    pub use crate::responses_images::OpenAiImagePort;
    #[cfg(feature = "codex")]
    pub use crate::responses_retrieval::CodexRetrievalPort;
    pub use crate::responses_retrieval::OpenAiRetrievalPort;
    pub use plakous_providers::families::responses::{
        ResponsesProviderConfigurationError, ResponsesStreamLimitError, ResponsesStreamLimits,
    };
    pub use plakous_providers::openai::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS;
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub use plakous_providers::openai::OPENAI_PLATFORM_ORIGIN;
    pub use plakous_providers::openai::OPENAI_RESPONSES_ADAPTER_REVISION;
    #[cfg(not(target_arch = "wasm32"))]
    pub use plakous_providers::openai::list_openai_api_models;
    pub use plakous_providers::openai::{
        AccessMode as OpenAiAccessMode, ApiKey, AuthError as OpenAiAuthError,
        CodexSubscriptionRouteConfig, ConfigError as OpenAiConfigError, CredentialAuthorityId,
        CredentialReference, EndpointOrigin, ErrorPhase as OpenAiErrorPhase, OPENAI_CHATGPT_ORIGIN,
        OPENAI_CODEX_RESPONSES_PATH, OpenAiApiKeyRequest, OpenAiApiModel, OpenAiApiModelStatus,
        OpenAiError, OpenAiKeyGeneration, OpenAiKeySource, OpenAiListedModel,
        OpenAiPlatformBuildError, OpenAiPlatformConfigurationAuthority, OpenAiPlatformModel,
        OpenAiPlatformModelBuilder, OpenAiPlatformModelFacts, OpenAiPlatformRouteConfig,
        OpenAiProjectId, OpenAiRoute, OpenAiTarget, PlatformProjectPolicy, PlatformStoragePolicy,
        RetryClass as OpenAiRetryClass, Routability, StandardOpenAiHttpBuildError,
        StandardOpenAiHttpConfig, StaticOpenAiKeySource, accept_openai_listed_models,
        openai_api_bundled_listing, openai_api_key_fingerprint, openai_api_models,
        static_openai_api_key_source,
    };
    pub use plakous_providers::openai::{CODEX_HOSTED_RETRIEVAL, OPENAI_API_HOSTED_RETRIEVAL};
    pub use plakous_providers::openai::{
        CODEX_IMAGE_EDITS_PATH, CODEX_IMAGE_GENERATIONS_PATH, CODEX_IMAGE_MODEL,
        OPENAI_IMAGE_MODEL, OpenAiImages,
    };
    pub use plakous_providers::openai::{
        OpenAiPlatformResolveError, OpenAiRetrieval, lowest_responses_effort,
    };

    #[cfg(feature = "codex")]
    pub use plakous_providers::openai::OpenAiLanguageModel;
    #[cfg(feature = "codex")]
    pub use plakous_providers::openai::{CodexImages, CodexRetrieval};

    /// Configures the exact Platform Responses route over the host's v3 credential gateway.
    ///
    /// # Errors
    /// Returns an error if the route authority, credential binding, or behavior are not admitted.
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn configured_with_gateway(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        authority: OpenAiPlatformConfigurationAuthority,
        selected: plakous_model::SelectedProviderConfiguration,
    ) -> Result<plakous_model::ConfiguredLanguageModel, OpenAiPlatformBuildError> {
        let model =
            OpenAiPlatformModel::with_gateway(authority, selected, &gateway.transport(), clock)
                .await?;
        std::sync::Arc::new(model)
            .configured()
            .await
            .map_err(|_| OpenAiPlatformBuildError::Configuration)
    }

    /// [`configured_with_gateway`] with the route's hosted web search port,
    /// at `retrieval_effort` (pass [`lowest_responses_effort`] of the
    /// model's ladder), and its image generation port, both on the same
    /// route, key generation, model and gateway client.
    ///
    /// # Errors
    /// Returns an error if the route authority, credential binding, or behavior are not admitted.
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn configured_with_gateway_and_ports(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        authority: OpenAiPlatformConfigurationAuthority,
        selected: plakous_model::SelectedProviderConfiguration,
        retrieval_effort: Option<&'static str>,
    ) -> Result<
        (
            plakous_model::ConfiguredLanguageModel,
            OpenAiRetrievalPort,
            OpenAiImagePort,
        ),
        OpenAiPlatformBuildError,
    > {
        let model = std::sync::Arc::new(
            OpenAiPlatformModel::with_gateway(authority, selected, &gateway.transport(), clock)
                .await?,
        );
        let retrieval = OpenAiRetrievalPort::new(model.retrieval(retrieval_effort));
        let images = OpenAiImagePort::new(model.images());
        let configured = model
            .configured()
            .await
            .map_err(|_| OpenAiPlatformBuildError::Configuration)?;
        Ok((configured, retrieval, images))
    }
}
/// Direct Chat Completions for an operator-configured endpoint.
#[cfg(feature = "openai-compat")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod openai_compat {
    pub use plakous_providers::openai_compat::{
        ApiKey, BuildError, ChatClient, ChatProfile, Endpoint,
    };

    /// Connects to the endpoint a credential gateway pins for `account`.
    ///
    /// The gateway must report this endpoint's own [`Endpoint::pin_binding`]
    /// for the account, so both sides hold one exact POST URL; the relay
    /// independently checks each request's URL against that pin. The bearer,
    /// when the gateway holds one, stays there: the route carries a custodied
    /// placeholder the gateway fills, or drops when the endpoint takes none.
    ///
    /// # Errors
    /// Returns a credential error if the account is unavailable or pins
    /// another endpoint.
    #[cfg(feature = "gateway-client")]
    pub async fn connect_gateway(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        endpoint: Endpoint,
        account: &str,
    ) -> Result<ChatClient, BuildError> {
        use crate::gateway::custody::{
            CredentialCustodian, CredentialField, CustodySlot, CustodyStatus,
        };

        let slot = CustodySlot::new(account).map_err(|_| BuildError::Credential)?;
        let facts = gateway
            .custodian()
            .facts(&slot)
            .await
            .map_err(|_| BuildError::Credential)?;
        if facts.status != CustodyStatus::Ready
            || facts
                .wire_identity
                .get(crate::gateway::CONFIGURED_POST_BINDING)
                .map(String::as_str)
                != Some(endpoint.pin_binding().as_str())
        {
            return Err(BuildError::Credential);
        }
        let fence = facts.expected_fence().ok_or(BuildError::Credential)?;
        ChatClient::connect_custodied(
            endpoint,
            &gateway.transport(),
            CredentialField::custodied(&slot, &fence),
            fence.generation.get(),
            fence.account_binding.to_hex(),
            clock,
        )
    }

    #[cfg(test)]
    mod tests;
}

/// Curated OpenRouter Chat connection and Custom model construction.
///
/// The facade deliberately has no wire-family `auto`, static model catalog, or
/// endpoint-pinned constructor. Discovery authenticates one exact literal and
/// every configured model remains [`crate::model::IntegrationClass::Custom`].
///
/// Raw Chat-kernel and HTTP transport types are not part of this surface:
///
/// ```compile_fail
/// use plakous::openrouter::ChatRouterPolicy;
/// ```
///
/// ```compile_fail
/// use plakous::openrouter::Client;
/// ```
///
/// Strict endpoint pinning remains unavailable until it can be enforced and
/// terminally proved:
///
/// ```compile_fail
/// use plakous::openrouter::StrictPinned;
/// ```
///
/// OpenRouter has no release-owned static model catalog:
///
/// ```compile_fail
/// use plakous::openrouter::OPENROUTER_MODELS;
/// ```
#[cfg(feature = "openrouter")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod openrouter {
    pub use plakous_providers::openrouter::OPENROUTER_CHAT_REVIEW_DUE_AT;
    use std::fmt;
    use std::sync::Arc;

    use plakous_model::{
        CapacityCertificate, CapacityRule, ConfiguredLanguageModel, ContextContract,
        ContextEvidenceSource, CountCertificateKind, Digest, DigestDomain, EvidenceFreshness,
        IntegrationClass, MeasurementCertificate, ProtocolId, ProviderBehaviorConfiguration,
        RuntimeModelAuthority, SelectedProviderConfiguration, Timestamp,
    };
    use plakous_providers::exchange::family::Client;
    #[cfg(not(target_arch = "wasm32"))]
    use plakous_providers::transport::Limits;

    pub use crate::openrouter_retrieval::OpenRouterRetrievalPort;
    pub use plakous_providers::openrouter::OPENROUTER_HOSTED_RETRIEVAL;
    pub use plakous_providers::openrouter::OpenRouterRetrieval;
    pub use plakous_providers::openrouter::{
        ApiKey, OPENROUTER_CHAT_PROTOCOL_ID, OPENROUTER_MESSAGES_PROTOCOL_ID,
        OPENROUTER_RESPONSES_PROTOCOL_ID, OpenRouterApiKeySelection, OpenRouterAuthError,
        OpenRouterChatBuildError, OpenRouterChatDiscoveryConfig, OpenRouterChatDiscoveryError,
        OpenRouterChatEndpointCandidate, OpenRouterChatModelEvidence, OpenRouterChatProfile,
        OpenRouterChatReasoningAlias, OpenRouterChatReasoningReplay, OpenRouterCredentialBinding,
        OpenRouterCredentialPurpose, OpenRouterCredentialRequest, OpenRouterKeyGeneration,
        OpenRouterKeySource, OpenRouterKeyUsage, OpenRouterKeyUsageError,
        OpenRouterMessagesBuildError, OpenRouterReasoningFacts, OpenRouterResponsesBuildError,
        OpenRouterRetentionPolicy, OpenRouterRouteError, OpenRouterToolChoiceModes,
        StaticOpenRouterKeySource, decode_openrouter_key_usage, static_openrouter_api_key_source,
        static_openrouter_api_key_source_with_generation_binding,
    };

    /// A bounded OpenRouter Chat connection owning one exact route and HTTP client.
    ///
    /// `Debug` never exposes the credential source or API key.
    pub struct OpenRouterChatClient {
        route: plakous_providers::openrouter::OpenRouterChatRoute,
        client: Client,
    }

    impl OpenRouterChatClient {
        /// Creates the exact production Chat route and a bounded WebPKI client.
        ///
        /// # Errors
        ///
        /// Returns a safe connection error when the credential binding or reviewed
        /// transport configuration is invalid.
        #[cfg(not(target_arch = "wasm32"))]
        pub fn connect(
            key_source: Arc<OpenRouterKeySource>,
        ) -> Result<Self, OpenRouterChatConnectionError> {
            Self::connect_inner(&crate::custody::Custody::local(), key_source, None)
        }

        /// Creates the exact production route with explicit retention restrictions.
        ///
        /// # Errors
        ///
        /// Returns a safe connection error when the route or transport is invalid.
        #[cfg(not(target_arch = "wasm32"))]
        pub fn connect_with_retention(
            key_source: Arc<OpenRouterKeySource>,
            retention: OpenRouterRetentionPolicy,
        ) -> Result<Self, OpenRouterChatConnectionError> {
            Self::connect_inner(
                &crate::custody::Custody::local(),
                key_source,
                Some(retention),
            )
        }

        /// Connects the production OpenRouter route for discovery and all three
        /// model families through the host's v3 credential gateway.
        ///
        /// # Errors
        /// Returns an error when the route or gateway transport is invalid.
        #[cfg(target_arch = "wasm32")]
        pub fn connect_gateway(
            gateway: &crate::gateway::GatewayCustody,
            clock: Arc<dyn plakous_model::Clock>,
            key_source: Arc<OpenRouterKeySource>,
            retention: OpenRouterRetentionPolicy,
        ) -> Result<Self, OpenRouterChatConnectionError> {
            let route = plakous_providers::openrouter::OpenRouterChatRoute::new_with_retention(
                key_source, retention,
            )?
            .with_clock(clock);
            let client = plakous_providers::openrouter::OpenRouterChatRoute::gateway_client(
                &gateway.transport(),
            )
            .ok_or(OpenRouterChatConnectionError::HttpClientConfiguration)?;
            Ok(Self { route, client })
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn connect_inner(
            custody: &crate::custody::Custody,
            key_source: Arc<OpenRouterKeySource>,
            retention: Option<OpenRouterRetentionPolicy>,
        ) -> Result<Self, OpenRouterChatConnectionError> {
            let route = match retention {
                Some(policy) => {
                    plakous_providers::openrouter::OpenRouterChatRoute::new_with_retention(
                        key_source, policy,
                    )?
                }
                None => plakous_providers::openrouter::OpenRouterChatRoute::new(key_source)?,
            };
            // OpenRouter's public gateway is qualified over one explicit
            // HTTP/1.1 transport profile. The request is never replayed as a
            // fallback across protocol versions after possible transmission.
            let client = custody.transport().client(
                Client::new_http1(Limits::for_streaming_inference())
                    .map_err(|_| OpenRouterChatConnectionError::HttpClientConfiguration)?,
            );
            Ok(Self { route, client })
        }

        /// Attaches a passive, explicitly supplied exchange observer.
        #[cfg(not(target_arch = "wasm32"))]
        #[must_use]
        pub fn with_exchange_observer(
            mut self,
            observer: Option<Arc<dyn crate::exchange_observation::ExchangeObserver>>,
        ) -> Self {
            self.client = self.client.with_observer(observer);
            self
        }

        /// Enables Plak's fixed truthful attribution headers.
        ///
        /// Plak-product-only: another embedder must not attribute its traffic to Plak.
        ///
        /// # Errors
        ///
        /// Returns a route error if the rebuilt exact identity is invalid.
        pub fn with_plak_attribution(mut self) -> Result<Self, OpenRouterChatConnectionError> {
            self.route = self.route.with_plak_attribution()?;
            Ok(self)
        }

        /// Lists authenticated catalog identifiers without inferring capabilities or admission.
        ///
        /// # Errors
        ///
        /// Returns a typed error for authentication, transport, bounds, or malformed catalog data.
        pub async fn list_models(&self) -> Result<Vec<String>, OpenRouterChatDiscoveryError> {
            self.route
                .list_models(&self.client, OpenRouterChatDiscoveryConfig::default())
                .await
        }

        /// Authenticates and discovers exactly one literal model using bounded defaults.
        ///
        /// # Errors
        ///
        /// Returns a typed discovery error for invalid input, authentication,
        /// transport, resource-limit, or catalog-evidence failures.
        pub async fn discover_exact(
            &self,
            literal: &str,
        ) -> Result<OpenRouterChatModelEvidence, OpenRouterChatDiscoveryError> {
            self.discover_exact_with_config(literal, OpenRouterChatDiscoveryConfig::default())
                .await
        }

        /// Authenticates and discovers one literal model with explicit operation bounds.
        ///
        /// # Errors
        ///
        /// Returns a typed discovery error for invalid policy, input,
        /// authentication, transport, resource-limit, or evidence failures.
        pub async fn discover_exact_with_config(
            &self,
            literal: &str,
            config: OpenRouterChatDiscoveryConfig,
        ) -> Result<OpenRouterChatModelEvidence, OpenRouterChatDiscoveryError> {
            self.route
                .discover_chat_model(&self.client, literal, config)
                .await
        }

        /// Reads this inference key's own allowance with one authenticated
        /// `GET /api/v1/key`.
        ///
        /// This is an on-demand control-plane read for the Usage surface. It is
        /// never issued on the turn path, never dispatches inference, and never
        /// requests the management-key Credits endpoint.
        ///
        /// # Errors
        ///
        /// Returns a typed key-usage error for authentication, transport,
        /// status, media-type, or bounded-body failures.
        pub async fn key_usage(&self) -> Result<OpenRouterKeyUsage, OpenRouterKeyUsageError> {
            self.route.key_usage(&self.client).await
        }

        /// Binds a caller-owned conservative context envelope to this exact route.
        ///
        /// `reported_context_window` is the discovered model `context_length`:
        /// the total window the product meters against. `maximum_projected_input`
        /// is the Plak/product operating bound admitted under it, not a provider
        /// context guarantee. Authenticated discovery separately constrains both
        /// when the configured model is constructed.
        ///
        /// # Errors
        ///
        /// Returns a typed construction error when the bound or hidden route
        /// authority cannot form an exact Custom context contract.
        pub fn custom_context_contract(
            &self,
            reported_context_window: u64,
            maximum_projected_input: u64,
        ) -> Result<ContextContract, OpenRouterChatBuildError> {
            self.custom_context_contract_for(
                reported_context_window,
                maximum_projected_input,
                "chat-completions-family",
                "openrouter-chat-custom-accounting-v1",
                "openrouter-chat-canonical-v1",
                "openrouter-chat-output-reservation-v1",
                "plakous-facade-openrouter-chat-wire-bound",
                "complete-lowered-chat-body-utf8-byte-upper-bound",
            )
        }

        /// Binds a caller-owned Responses-family context envelope to this route.
        ///
        /// # Errors
        ///
        /// Returns a typed construction error when the bound or hidden route
        /// authority cannot form an exact Custom context contract.
        pub fn custom_responses_context_contract(
            &self,
            reported_context_window: u64,
            maximum_projected_input: u64,
        ) -> Result<ContextContract, OpenRouterChatBuildError> {
            self.custom_context_contract_for(
                reported_context_window,
                maximum_projected_input,
                "responses-family",
                "responses-wire-bytes-openrouter-v1",
                "responses-canonical-openrouter-v1",
                "openrouter-responses-output-reservation-v1",
                "plakous-facade-openrouter-responses-wire-bound",
                "complete-lowered-responses-body-utf8-byte-upper-bound",
            )
        }

        /// Binds a caller-owned Messages-family context envelope to this route.
        ///
        /// # Errors
        ///
        /// Returns an error when the caller's bound is zero or the exact
        /// Custom context authority cannot be constructed.
        pub fn custom_messages_context_contract(
            &self,
            reported_context_window: u64,
            maximum_projected_input: u64,
        ) -> Result<ContextContract, OpenRouterChatBuildError> {
            self.custom_context_contract_for(
                reported_context_window,
                maximum_projected_input,
                "messages-family",
                "openrouter-messages-wire-v1",
                "openrouter-messages-canonical-v2",
                "openrouter-messages-output-reservation-v1",
                "plakous-facade-openrouter-messages-wire-bound",
                "complete-lowered-messages-body-utf8-byte-upper-bound",
            )
        }

        fn custom_context_contract_for(
            &self,
            reported_context_window: u64,
            maximum_projected_input: u64,
            protocol_family: &'static str,
            accounting_revision: &'static str,
            projection_revision: &'static str,
            reservation_revision: &'static str,
            certificate_id: &'static str,
            measurement: &'static str,
        ) -> Result<ContextContract, OpenRouterChatBuildError> {
            if maximum_projected_input == 0 || maximum_projected_input > reported_context_window {
                return Err(OpenRouterChatBuildError::ContextExceedsDiscovery);
            }
            let identity = self.route.identity();
            let authority = RuntimeModelAuthority::authority_class_for(
                identity.account_binding(),
                identity.credential_authority_binding(),
            )?;
            let declaration = Digest::sha256(
                DigestDomain::ProviderSemanticEvidence,
                1,
                &[
                    b"plakous-facade/openrouter-custom-context-v2",
                    identity.fingerprint().as_bytes(),
                    protocol_family.as_bytes(),
                    &reported_context_window.to_be_bytes(),
                    &maximum_projected_input.to_be_bytes(),
                ],
            )?;
            let freshness = EvidenceFreshness::new(Timestamp::new(1, 0)?, None)?;
            let revision = "plakous-facade-openrouter-custom-context-v2";
            let capacity = CapacityCertificate::custom_envelope(
                "plakous-facade-openrouter-custom-capacity",
                revision,
                CapacityRule::ProviderReservedInput {
                    reported_context_window: Some(reported_context_window),
                    maximum_projected_input,
                    auto_compact_input: None,
                },
                authority,
                freshness,
                declaration,
                revision,
            )?;
            let measurement = MeasurementCertificate::new(
                certificate_id,
                revision,
                measurement,
                revision,
                ContextEvidenceSource::CallerDeclaration,
                CountCertificateKind::CustomEnvelopeUpperBound { declaration },
                Some(authority),
                freshness,
            )?;
            Ok(ContextContract::new(
                ProtocolId::new(protocol_family)?,
                accounting_revision,
                projection_revision,
                reservation_revision,
                capacity,
                vec![measurement],
            )?)
        }

        /// Constructs a GatewayManaged Custom model from exact authenticated evidence.
        ///
        /// # Errors
        ///
        /// Returns a build error when evidence is stale or mismatched, or when the
        /// selected configuration cannot be sealed exactly.
        pub fn configured_gateway_managed(
            &self,
            evidence: OpenRouterChatModelEvidence,
            context_contract: ContextContract,
            selected: SelectedProviderConfiguration,
        ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
            plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed(
                self.route.clone(),
                evidence,
                context_contract,
                selected,
                self.inference_client("openrouter.chat"),
            )
        }

        /// Constructs a GatewayManaged Custom model from complete behavior.
        ///
        /// The facade delegates exact route selection to the provider that owns
        /// the hidden route identity.
        ///
        /// # Errors
        ///
        /// Returns a build error when discovery evidence or the complete
        /// behavior cannot be sealed against the exact hidden route.
        pub fn configured_gateway_managed_behavior(
            &self,
            evidence: OpenRouterChatModelEvidence,
            context_contract: ContextContract,
            behavior: ProviderBehaviorConfiguration,
        ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
            plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed_behavior(
                self.route.clone(),
                evidence,
                context_contract,
                behavior,
                self.inference_client("openrouter.chat"),
            )
        }

        /// Constructs a GatewayManaged Custom Responses model from complete behavior.
        ///
        /// # Errors
        ///
        /// Returns a typed error when discovery, the Responses-family context
        /// contract, or complete provider behavior cannot be sealed exactly.
        pub fn configured_responses_gateway_managed_behavior(
            &self,
            evidence: OpenRouterChatModelEvidence,
            context_contract: ContextContract,
            behavior: ProviderBehaviorConfiguration,
        ) -> Result<ConfiguredLanguageModel, OpenRouterResponsesBuildError> {
            plakous_providers::openrouter::OpenRouterResponsesLanguageModel::configured_gateway_managed_behavior(
                self.route.clone(),
                evidence,
                context_contract,
                behavior,
                self.inference_client("openrouter.responses"),
            )
        }

        /// Constructs a GatewayManaged Custom Messages model from complete behavior.
        ///
        /// # Errors
        ///
        /// Returns an error when evidence, context, behavior, route, or
        /// credential authority cannot form one exact Messages target.
        pub fn configured_messages_gateway_managed_behavior(
            &self,
            evidence: OpenRouterChatModelEvidence,
            context_contract: ContextContract,
            behavior: ProviderBehaviorConfiguration,
        ) -> Result<ConfiguredLanguageModel, OpenRouterMessagesBuildError> {
            plakous_providers::openrouter::OpenRouterMessagesLanguageModel::configured_gateway_managed_behavior(
                self.route.clone(),
                evidence,
                context_contract,
                behavior,
                self.inference_client("openrouter.messages"),
            )
        }

        /// Constructs a GatewayManaged Custom model with explicit Chat behavior.
        ///
        /// # Errors
        ///
        /// Returns a build error when evidence, profile, or selected configuration
        /// cannot be validated and sealed exactly.
        pub fn configured_gateway_managed_with_profile(
            &self,
            evidence: OpenRouterChatModelEvidence,
            context_contract: ContextContract,
            profile: OpenRouterChatProfile,
            selected: SelectedProviderConfiguration,
        ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
            plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed_with_profile(
                self.route.clone(),
                evidence,
                context_contract,
                profile,
                selected,
                self.inference_client("openrouter.chat"),
            )
        }

        /// Binds hosted web search side requests to this route and the
        /// session's discovered model, on the same key and client.
        ///
        /// # Errors
        ///
        /// Returns a build error when the evidence is stale or foreign to this
        /// route, or the credential has no current generation.
        pub fn retrieval(
            &self,
            evidence: OpenRouterChatModelEvidence,
        ) -> Result<OpenRouterRetrieval, OpenRouterChatBuildError> {
            OpenRouterRetrieval::new(
                self.route.clone(),
                evidence,
                self.inference_client("openrouter.chat"),
            )
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn inference_client(&self, route: &'static str) -> Client {
            let identity = self.route.identity();
            self.client.pooled().with_credential_scope(
                route,
                identity.account_binding().bytes(),
                identity.credential_authority_binding().bytes(),
            )
        }

        #[cfg(target_arch = "wasm32")]
        fn inference_client(&self, _route: &'static str) -> Client {
            self.client.clone()
        }

        /// Returns the immutable integration class of every model built by this lane.
        #[must_use]
        pub const fn integration_class(&self) -> IntegrationClass {
            IntegrationClass::Custom
        }
    }

    impl fmt::Debug for OpenRouterChatClient {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("OpenRouterChatClient")
                .field("route", &self.route)
                .field("client", &"<bounded client>")
                .finish()
        }
    }

    /// Safe construction failure for the facade-owned connection.
    #[derive(Debug)]
    #[non_exhaustive]
    pub enum OpenRouterChatConnectionError {
        /// The exact route or credential binding was invalid.
        Route(OpenRouterRouteError),
        /// The facade's reviewed HTTP bounds could not be constructed.
        HttpClientConfiguration,
    }

    impl fmt::Display for OpenRouterChatConnectionError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Route(error) => error.fmt(formatter),
                Self::HttpClientConfiguration => {
                    formatter.write_str("OpenRouter HTTP client configuration is invalid")
                }
            }
        }
    }

    impl std::error::Error for OpenRouterChatConnectionError {
        fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
            match self {
                Self::Route(error) => Some(error),
                Self::HttpClientConfiguration => None,
            }
        }
    }

    impl From<OpenRouterRouteError> for OpenRouterChatConnectionError {
        fn from(error: OpenRouterRouteError) -> Self {
            Self::Route(error)
        }
    }
}
/// Curated tool extension and configuration surface.
///
/// Dispatch capabilities and runtime authority stay private to the agent
/// driver. Consumers may describe, register, and implement tools, but cannot
/// mint an admitted invocation or participate in durable effect arbitration.
///
/// The process tools' dispatch is private: a consumer cannot start a
/// process as `bash` does, nor poll or stop one as `process_wait` and
/// `process_stop` do.
///
/// ```compile_fail,E0624
/// # use plakous::tools::{ExecutionEnvironment, OperationContext, ProcessSessionTools};
/// # let environment: &ExecutionEnvironment = todo!();
/// # let control: OperationContext = todo!();
/// let _ = ProcessSessionTools::posix_sh().unwrap().start_canonical(environment, todo!(), control);
/// ```
///
/// ```compile_fail,E0624
/// # use plakous::tools::{ExecutionEnvironment, OperationContext, ProcessSessionTools};
/// # let environment: &ExecutionEnvironment = todo!();
/// # let control: &OperationContext = todo!();
/// let _ = ProcessSessionTools::poll_canonical(environment, todo!(), control);
/// ```
///
/// ```compile_fail,E0624
/// # use plakous::tools::{ExecutionEnvironment, ProcessSessionTools};
/// # let environment: &ExecutionEnvironment = todo!();
/// let _ = ProcessSessionTools::terminate_canonical(environment, todo!());
/// ```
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
/// Exact-origin xAI API-key execution and the separate SuperGrok subscription integration.
#[cfg(feature = "xai")]
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod xai {
    pub use crate::responses_images::XaiImagePort;
    pub use crate::responses_retrieval::XaiRetrievalPort;
    pub use plakous_providers::xai::XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS;
    pub use plakous_providers::xai::{
        ApiKey, GrokCodingProfile, SUPERGROK_ALLOW_TOOL_RESULT_IMAGES,
        SUPERGROK_REFERENCE_CLIENT_VERSION, SUPERGROK_RESPONSES_ORIGIN, SUPERGROK_RESPONSES_PATH,
        SuperGrokResponsesDialect, XAI_PLATFORM_GROK_46_CONTEXT_TOKENS, XAI_PLATFORM_GROK_46_MODEL,
        XAI_PLATFORM_MAX_OUTPUT_TOKENS, XaiApiModel, XaiApiModelError, XaiApiModelStatus,
        XaiAuthError, XaiGrokSubscriptionRoute, XaiListedModel, XaiModel, XaiModelError,
        XaiPlatformApiKeyAuthority, XaiPlatformApiKeyRequest, XaiPlatformBuildError,
        XaiPlatformKeyGeneration, XaiPlatformKeySource, XaiPlatformModel, XaiResolvedModel,
        XaiRouteError, accept_xai_listed_models, list_xai_api_models,
        supergrok_tool_image_adapter_revision, xai_api_bundled_listing, xai_api_key_fingerprint,
        xai_api_key_generation, xai_api_models, xai_platform_selection, xai_platform_selection_for,
    };
    pub use plakous_providers::xai::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL};
    pub use plakous_providers::xai::{XAI_IMAGE_MODEL, XaiImages};
    pub use plakous_providers::xai::{XaiRetrieval, lowest_responses_effort};

    #[cfg(feature = "grok")]
    pub use plakous_providers::xai::{
        StandardXaiHttpConfig, XaiLanguageModel, XaiLanguageModelConfigError,
        compile_supergrok_subscription_configuration, grok_max_output_tokens,
    };

    /// Configures the exact xAI Platform route over the host's v3 credential gateway.
    ///
    /// # Errors
    /// Returns an error if the route authority, credential binding, or behavior are not admitted.
    #[cfg(target_arch = "wasm32")]
    pub async fn configured_with_gateway(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        authority: XaiPlatformApiKeyAuthority,
        source: std::sync::Arc<XaiPlatformKeySource>,
        maximum_input: std::num::NonZeroU64,
        selected: plakous_model::SelectedProviderConfiguration,
        admitted_facts: &[u8],
    ) -> Result<plakous_model::ConfiguredLanguageModel, XaiPlatformBuildError> {
        let model = XaiPlatformModel::with_gateway(
            authority,
            source,
            maximum_input,
            selected,
            clock,
            &gateway.transport(),
            admitted_facts,
        )
        .await?;
        std::sync::Arc::new(model).configured().await
    }

    /// [`configured_with_gateway`] with the route's hosted web and X search
    /// port, at `retrieval_effort` (pass [`lowest_responses_effort`] of the
    /// model's ladder), and its image generation port, both on the same
    /// route, key grant, model and gateway client.
    ///
    /// # Errors
    /// Returns an error if the route authority, credential binding, or behavior are not admitted.
    #[cfg(target_arch = "wasm32")]
    pub async fn configured_with_gateway_and_ports(
        gateway: &crate::gateway::GatewayCustody,
        clock: std::sync::Arc<dyn plakous_model::Clock>,
        authority: XaiPlatformApiKeyAuthority,
        source: std::sync::Arc<XaiPlatformKeySource>,
        maximum_input: std::num::NonZeroU64,
        selected: plakous_model::SelectedProviderConfiguration,
        admitted_facts: &[u8],
        retrieval_effort: Option<&'static str>,
    ) -> Result<
        (
            plakous_model::ConfiguredLanguageModel,
            XaiRetrievalPort,
            XaiImagePort,
        ),
        XaiPlatformBuildError,
    > {
        let model = std::sync::Arc::new(
            XaiPlatformModel::with_gateway(
                authority,
                source,
                maximum_input,
                selected,
                clock,
                &gateway.transport(),
                admitted_facts,
            )
            .await?,
        );
        let retrieval = XaiRetrievalPort::new(model.retrieval(retrieval_effort));
        let images = XaiImagePort::new(model.images());
        Ok((model.configured().await?, retrieval, images))
    }
}
