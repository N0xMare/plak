//! Thin OpenAI route, catalog, and authorization dialect for the shared Responses host.
//!
//! Codex subscription execution uses the shared Responses request, attempt,
//! stream, and projection path. OpenAI Platform uses the same shared host with
//! exact API-key authority and explicit caller context envelopes.

// Protocol docs name OpenAI/Codex; attempt/stream skeletons exceed 100 lines;
// match arms intentionally share retry-never bodies; Result helpers are pure wire.
#![allow(
    clippy::doc_markdown,
    clippy::needless_pass_by_value,
    clippy::match_same_arms,
    clippy::if_not_else,
    clippy::redundant_closure_for_method_calls,
    clippy::collapsible_match,
    clippy::collapsible_if,
    clippy::empty_line_after_outer_attr,
    clippy::empty_line_after_doc_comments,
    clippy::double_must_use,
    clippy::ignored_unit_patterns,
    clippy::unnested_or_patterns,
    clippy::unnecessary_wraps,
    clippy::unnecessary_lazy_evaluations,
    clippy::manual_let_else,
    clippy::items_after_statements,
    reason = "OpenAI product names; dialect stream/attempt shape; shared retry-never arms"
)]

mod api_models;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub use api_models::models_probe;
#[cfg(all(
    feature = "gateway-client",
    feature = "openai-native-auth",
    not(target_arch = "wasm32")
))]
pub use native_auth::catalog_probe;
#[cfg(not(target_arch = "wasm32"))]
mod codex_search;
mod config;
mod error;
#[cfg(not(target_arch = "wasm32"))]
mod images;
mod manifest;
mod model;
#[cfg(feature = "openai-native-auth")]
mod native_auth;
#[cfg(feature = "openai-native-auth")]
mod oauth_pins;
mod platform_local;
#[cfg(not(target_arch = "wasm32"))]
mod retrieval;
mod subscription_usage;
#[cfg(not(target_arch = "wasm32"))]
mod upstream_pins;

pub use crate::families::responses::ResponsesProviderConfigurationError;
#[cfg(not(target_arch = "wasm32"))]
pub use crate::families::responses::{
    ResponsesImageFlavor, ResponsesImageRequest, ResponsesImageSource,
};
#[cfg(not(target_arch = "wasm32"))]
pub use crate::families::responses::{
    ResponsesRetrievalError, ResponsesRetrievalErrorKind, ResponsesRetrievalLimits,
    ResponsesRetrievalOutcome, ResponsesRetrievalQuery, ResponsesRetrievalSource,
    ResponsesRetrievalUsage, lowest_responses_effort,
};
mod hosted_support;
#[cfg(not(target_arch = "wasm32"))]
pub use api_models::list_openai_api_models;
pub use api_models::{
    OpenAiApiModel, OpenAiApiModelStatus, OpenAiListedModel, accept_openai_listed_models,
    openai_api_bundled_listing, openai_api_key_fingerprint, openai_api_models,
};
#[cfg(all(feature = "openai-native-auth", not(target_arch = "wasm32")))]
pub use codex_search::CodexRetrieval;
#[cfg(not(target_arch = "wasm32"))]
pub use codex_search::{
    CODEX_SEARCH_PATH, CodexSearchRequest, classify_codex_search_body, decode_codex_search_response,
};
pub use config::{
    AccessMode, ApiKey, AuthError, CodexSubscriptionRouteConfig, ConfigError, ConformanceStatus,
    CredentialAuthorityId, CredentialReference, EndpointOrigin, OPENAI_CHATGPT_ORIGIN,
    OPENAI_CODEX_COMPATIBILITY_PROFILE_ID, OPENAI_CODEX_ENCRYPTED_REASONING_INCLUDE,
    OPENAI_CODEX_REFERENCE_CLIENT_VERSION, OPENAI_CODEX_RESPONSES_PATH,
    OPENAI_CODEX_RESPONSES_PROTOCOL_ID, OPENAI_CODEX_SOURCE_REVISION,
    OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID, OPENAI_PLATFORM_AUTH_PROFILE_ID,
    OPENAI_PLATFORM_AUTH_REVISION, OPENAI_PLATFORM_AUTHORITY_CLASS,
    OPENAI_PLATFORM_CREDENTIAL_SELECTION, OPENAI_PLATFORM_ORIGIN, OPENAI_PLATFORM_ROUTE_ID,
    OPENAI_RESPONSES_ADAPTER_REVISION, OPENAI_RESPONSES_PROTOCOL_ID, OpenAiApiKeyRequest,
    OpenAiKeyGeneration, OpenAiKeySource, OpenAiPlatformRouteConfig, OpenAiProjectId, OpenAiRoute,
    OpenAiRouteConformance, OpenAiTarget, PlatformProjectPolicy, PlatformStoragePolicy,
    ResponsesDialect, ResponsesFeature, Routability, StaticOpenAiKeySource, StorageMode,
    static_openai_api_key_source,
};
pub use error::{ErrorPhase, MAX_PROVIDER_REQUEST_ID_BYTES, OpenAiError, RetryClass};
pub use hosted_support::{CODEX_HOSTED_RETRIEVAL, OPENAI_API_HOSTED_RETRIEVAL};
#[cfg(all(feature = "openai-native-auth", not(target_arch = "wasm32")))]
pub use images::CodexImages;
#[cfg(not(target_arch = "wasm32"))]
pub use images::{
    CODEX_IMAGE_EDITS_PATH, CODEX_IMAGE_GENERATIONS_PATH, CODEX_IMAGE_MODEL,
    OPENAI_IMAGE_EDITS_PATH, OPENAI_IMAGE_GENERATIONS_PATH, OPENAI_IMAGE_MODEL, OpenAiImages,
};
pub use manifest::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS;
#[cfg(feature = "openai-native-auth")]
pub use model::{OpenAiLanguageModel, compile_codex_subscription_configuration};
pub use model::{
    OpenAiPlatformConfigurationAuthority, OpenAiPlatformModelBuilder, OpenAiPlatformModelFacts,
    OpenAiPlatformResolveError, StandardOpenAiHttpBuildError, StandardOpenAiHttpConfig,
    compile_openai_platform_configuration, openai_platform_request_policy,
};
#[cfg(all(feature = "openai-native-auth", not(target_arch = "wasm32")))]
pub use native_auth::{
    CodexBrowserLogin, CodexDeviceAuthorization, CodexDeviceLogin, CodexSubscriptionLocalAdmin,
};
#[cfg(feature = "openai-native-auth")]
pub use native_auth::{
    CodexCatalogApiSupport, CodexCatalogCapacityFacts, CodexCatalogEntry, CodexCatalogServiceTier,
    CodexCatalogToolMode, CodexCatalogVisibility, CodexCompatibilityAcceptance,
    CodexCredentialStatus, CodexModelCatalog, CodexModelResolutionEvidence, CodexModelResolver,
    CodexSubscriptionCredentialManager, CodexSubscriptionIntegrationProfile, NativeCodexAuthError,
    RELEASE_ENROLLED_CODEX_MODELS, SubscriptionIntegrationProvenance, release_enrolled_codex_model,
    release_enrolled_codex_tool_mode,
};
#[cfg(not(target_arch = "wasm32"))]
pub use platform_local::OpenAiPlatformLocalModel;
pub use platform_local::{OpenAiPlatformBuildError, OpenAiPlatformModel};
#[cfg(not(target_arch = "wasm32"))]
pub use retrieval::OpenAiRetrieval;
pub use subscription_usage::decode_codex_subscription_usage;
#[cfg(not(target_arch = "wasm32"))]
pub use upstream_pins::{
    CODEX_CREDENTIAL_HEADERS, CODEX_UPSTREAM_PINS, OPENAI_API_CREDENTIAL_HEADERS,
    OPENAI_API_UPSTREAM_PINS,
};

// Crate-internal paths resolve through the crate root; the public surface is
// the explicit lists above.
#[cfg(feature = "openai-native-auth")]
pub(in crate::openai) use config::{
    NativeCodexCatalogWitness, NativeCodexCredentialAuthority, NativeCodexForcedRefresh,
    NativeCodexPreflight, NativeCodexPreflightRequest, NativeCodexRuntimeAuthority,
};

#[cfg(feature = "openai-native-auth")]
pub(in crate::openai) use native_auth::NativeCodexAuthorization;
