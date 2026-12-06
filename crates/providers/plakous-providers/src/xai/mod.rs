//! xAI Responses provider facts and SuperGrok subscription authentication.
//!
//! Inference uses the shared Responses-family host. This crate intentionally
//! keeps Platform API-key and subscription authority separate. Platform execution
//! requires explicit caller-declared context bounds.

#![allow(
    clippy::doc_markdown,
    clippy::ignored_unit_patterns,
    clippy::match_same_arms,
    clippy::needless_pass_by_value,
    clippy::unnecessary_wraps,
    reason = "provider product names, closed error mappings, and bounded auth/test flows"
)]

mod api_models;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub use api_models::models_probe;
#[cfg(all(
    feature = "gateway-client",
    feature = "xai-native-auth",
    not(target_arch = "wasm32")
))]
pub use native_auth::usage_probe;
#[cfg(feature = "xai-native-auth")]
mod context;
mod dialect;
#[cfg(not(target_arch = "wasm32"))]
mod images;
mod model;
#[cfg(feature = "xai-native-auth")]
mod native_auth;
#[cfg(feature = "xai-native-auth")]
mod oauth_pins;
mod platform;
mod platform_binding;
mod platform_model;
mod responses_dialect;
#[cfg(not(target_arch = "wasm32"))]
mod retrieval;
mod route;
mod subscription_usage;
mod upstream_pins;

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
pub use api_models::{
    XaiApiModel, XaiApiModelError, XaiApiModelStatus, XaiListedModel, accept_xai_listed_models,
    list_xai_api_models, list_xai_api_models_over, xai_api_bundled_listing,
    xai_api_key_fingerprint, xai_api_models,
};
pub(in crate::xai) use api_models::{xai_platform_capacity_admitted, xai_platform_effort_admitted};
pub use dialect::{XaiAccessMode, XaiDialect, XaiRouteKind};
pub use hosted_support::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL};
#[cfg(not(target_arch = "wasm32"))]
pub use images::{XAI_IMAGE_EDITS_PATH, XAI_IMAGE_GENERATIONS_PATH, XAI_IMAGE_MODEL, XaiImages};
pub use model::{
    GrokCodingProfile, XaiModel, XaiModelError, XaiResolvedModel, dialect_matches_route,
};
#[cfg(feature = "xai-native-auth")]
pub use model::{StandardXaiHttpConfig, XaiLanguageModel, XaiLanguageModelConfigError};
#[cfg(feature = "xai-native-auth")]
pub use native_auth::{
    SUPERGROK_AUTHORITY_ID_IDENTITY, SUPERGROK_SELECTION_EPOCH_IDENTITY,
    SUPERGROK_SUBJECT_IDENTITY, XAI_GROK_46_CODING_MODEL, XAI_GROK_BUILD_MODEL,
    XAI_GROK_BUILD_SOURCE_REVISION, XAI_GROK_COMPATIBILITY_PROFILE, XAI_GROK_PRIMARY_CODING_MODEL,
    XaiCatalogDiagnosticFacts, XaiCompatibilityAcceptance, XaiCompatibilityProvenance,
    XaiModelResolutionEvidence, XaiNativeAuthError, XaiNativeAuthManager, XaiNativeCatalogEntry,
    XaiNativeCatalogReceipt, XaiOfflineCredentialStatus, XaiSubscriptionIntegrationProfile,
    XaiSubscriptionStatus, grok_max_output_tokens, is_subscription_coding_model_id,
    subscription_coding_model_ids, subscription_model_reasoning_effort_options,
    subscription_model_supports_reasoning,
};
#[cfg(all(feature = "xai-native-auth", not(target_arch = "wasm32")))]
pub use native_auth::{
    XaiBrowserLogin, XaiDeviceLogin, XaiOfflineSelectedSlot, XaiRemoteBrowserLogin,
};
pub use platform::{
    XAI_PLATFORM_API_KEY_AUTH_PROFILE, XAI_PLATFORM_API_KEY_AUTH_REVISION,
    XAI_PLATFORM_API_KEY_AUTHORITY_CLASS, XAI_PLATFORM_API_KEY_CREDENTIAL_SELECTION,
    XAI_PLATFORM_GROK_46_CONTEXT_TOKENS, XAI_PLATFORM_GROK_46_HOSTED_CODE_PROFILE,
    XAI_PLATFORM_GROK_46_HOSTED_CODE_REVISION, XAI_PLATFORM_GROK_46_MODEL,
    XAI_PLATFORM_MAX_OUTPUT_TOKENS, XaiPlatformApiKeyAuthority, XaiPlatformConfigurationError,
    XaiPlatformHostedCodeWitness, XaiPlatformHttpErrorClass, XaiPlatformRequestLoweringFacts,
    XaiPlatformStreamEventPolicy, compile_xai_platform_grok_46_hosted_code_configuration,
    xai_platform_http_error_policy, xai_platform_request_lowering_facts,
    xai_platform_stream_event_policy,
};
pub use platform_binding::{
    ApiKey, XAI_PLATFORM_EXECUTION_REVISION, XAI_PLATFORM_GROK_46_PROFILE,
    XaiPlatformApiKeyRequest, XaiPlatformBuildError, XaiPlatformKeyGeneration,
    XaiPlatformKeySource, xai_api_key_generation, xai_platform_selection,
    xai_platform_selection_for,
};
pub use platform_model::XaiPlatformModel;
pub use upstream_pins::{
    SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_UPSTREAM_PINS, XAI_API_CREDENTIAL_HEADERS,
    XAI_API_UPSTREAM_PINS,
};

/// UTC date the compiled Platform API facts are due for re-review; it drives
/// warnings only and never refuses the route.
pub const XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS: u64 = platform_binding::REVIEW_DUE;
#[cfg(feature = "xai-native-auth")]
pub use responses_dialect::compile_supergrok_subscription_configuration;
pub use responses_dialect::{
    SUPERGROK_ALLOW_TOOL_RESULT_IMAGES, SUPERGROK_REFERENCE_CLIENT_VERSION,
    SUPERGROK_RESPONSES_DIALECT, SUPERGROK_RESPONSES_ORIGIN, SUPERGROK_RESPONSES_PATH,
    SuperGrokEventDelta, SuperGrokResponsesDialect, XAI_RESPONSES_ADAPTER_REVISION,
    supergrok_tool_image_adapter_revision,
};
#[cfg(not(target_arch = "wasm32"))]
pub use retrieval::XaiRetrieval;
pub use route::{
    XaiAuthError, XaiCredentialBinding, XaiGrokSubscriptionRoute, XaiOrigin, XaiRouteError,
    XaiRouteIdentity, XaiSubscriptionBlockReason,
};
pub use subscription_usage::decode_grok_subscription_usage;

// Crate-internal paths resolve through the crate root; the public surface is
// the explicit lists above.
pub(in crate::xai) use platform::{
    XAI_PLATFORM_API_KEY_ORIGIN, XAI_PLATFORM_ENCRYPTED_REASONING_INCLUDE,
    XAI_PLATFORM_RESPONSES_PATH,
};

#[cfg(feature = "xai-native-auth")]
pub(in crate::xai) use route::{
    NativeXaiCatalogAdmission, XaiRenewalFloor, XaiRenewedAuthority,
    XaiRevalidatedSubscriptionAuthority, XaiSubscriptionCredentialAuthority,
    XaiSubscriptionCredentialGrant,
};
