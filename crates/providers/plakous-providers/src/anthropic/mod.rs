//! Anthropic Platform Messages integration.
//!
//! This crate supplies exact Anthropic route, API-key authorization, catalog,
//! and error hooks to the provider-neutral Messages kernel. The API-key
//! model executes stable Messages with adaptive thinking for every model the
//! reviewed family rules admit (`api_models`), at the model's published effort
//! levels, with an explicit caller-owned context envelope. Controlled TLS tests exercise
//! the production executor; they do not establish live provider acceptance.

// Messages dialect docs; attempt/stream shape; shared retry-never match arms.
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
    reason = "Anthropic product names; Messages attempt/stream shape; shared retry-never arms"
)]

mod api_models;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub use api_models::models_probe;
#[cfg(all(
    feature = "gateway-client",
    feature = "anthropic-native-auth",
    not(target_arch = "wasm32")
))]
pub use native_auth::usage_probe;
mod cch;
mod config;

/// UTC date the compiled Platform API admission facts are due for re-review;
/// it drives warnings only and never refuses the route.
pub const ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS: u64 =
    config::ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_SECONDS;
mod dialect;
mod error;
mod http;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
mod journal;
mod model;
#[cfg(feature = "anthropic-native-auth")]
#[cfg(not(target_arch = "wasm32"))]
mod native_auth;
mod oauth;
mod oauth_identity;
#[cfg(feature = "anthropic-native-auth")]
#[cfg(not(target_arch = "wasm32"))]
mod oauth_model;
mod request;
#[cfg(not(target_arch = "wasm32"))]
mod retrieval;
mod route;
mod stream;
mod subscription_usage;
mod upstream_pins;

mod hosted_support;
pub use hosted_support::{ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL};
pub use oauth_identity::{ClaudeAccountUuid, ClaudeClientDeviceId, ClaudeOAuthRequestIdentity};
#[cfg(not(target_arch = "wasm32"))]
pub use retrieval::AnthropicRetrieval;
pub use upstream_pins::{
    ANTHROPIC_API_CREDENTIAL_HEADERS, ANTHROPIC_API_UPSTREAM_PINS, CLAUDE_CREDENTIAL_HEADERS,
    CLAUDE_UPSTREAM_PINS,
};

pub use crate::families::messages::{
    MessagesProviderConfigurationError, compile_messages_oauth_configuration,
};
#[cfg(not(target_arch = "wasm32"))]
pub use crate::families::messages::{
    MessagesRetrievalError, MessagesRetrievalErrorKind, MessagesRetrievalLimits,
    MessagesRetrievalOutcome, MessagesRetrievalQuery, MessagesRetrievalSource,
    MessagesRetrievalUsage,
};
pub use api_models::{
    AnthropicApiModel, AnthropicApiModelStatus, AnthropicListedModel,
    accept_anthropic_listed_models, anthropic_api_bundled_listing, anthropic_api_key_fingerprint,
    anthropic_api_models, list_anthropic_api_models, list_anthropic_api_models_over,
};
pub use cch::{
    attest_claude_oauth_cch, claude_oauth_billing_header, claude_oauth_cch_matches_body,
    first_user_text,
};
pub use config::{
    ANTHROPIC_API_ADAPTIVE_PROFILE_ID, AnthropicPlatformCapabilityProfile,
    AnthropicPlatformModelConfig, AnthropicPlatformModelResolver, CLAUDE_SONNET_4_6_MODEL_ID,
    CLAUDE_SONNET_5_HOSTED_PTC_PROFILE_ID, CLAUDE_SONNET_5_MODEL_ID,
    compile_anthropic_sonnet_5_configuration,
};
pub use dialect::{ANTHROPIC_API_VERSION, AnthropicBetaFeature, AnthropicMessagesDialect};
pub use error::{
    AnthropicError, AnthropicErrorKind, AnthropicErrorPhase, MAX_PROVIDER_REQUEST_ID_BYTES,
    RetryAdvice, RetrySafety, classify_provider_error_with_safety,
};
pub use http::{
    AnthropicHttpDeadline, AnthropicLocalHttpService, AnthropicLocalHttpServiceFactory,
    AnthropicRetryGrant, AnthropicRetryRevalidation, ClaudeCredentialRenewal,
    call_local_anthropic_operation, start_anthropic_messages_model_call,
};
pub use model::AnthropicLanguageModel;
#[cfg(feature = "anthropic-native-auth")]
#[cfg(not(target_arch = "wasm32"))]
pub use native_auth::{
    CLAUDE_ACCOUNT_UUID_IDENTITY, CLAUDE_DEVICE_ID_IDENTITY, ClaudeCompatibilityAcceptance,
    ClaudeEnrolledModel, ClaudeNativeAuthError, ClaudeNativeAuthManager, ClaudeOAuthLogin,
    ClaudeOfflineSelectedSlot, ClaudeSubscriptionIntegrationProfile, ClaudeSubscriptionStatus,
};
pub use oauth::{
    CLAUDE_ENROLLMENTS, CLAUDE_OAUTH_ADAPTER_REVISION, CLAUDE_OAUTH_BASELINE_BETAS,
    CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID, CLAUDE_OAUTH_IDENTITY,
    CLAUDE_OAUTH_KILL_SWITCH_REVISION, CLAUDE_OAUTH_MESSAGES_USER_AGENT, CLAUDE_OAUTH_PROTOCOL_ID,
    CLAUDE_OAUTH_ROUTE_ID, CLAUDE_OAUTH_SOURCE_REVISION, CLAUDE_OAUTH_STAINLESS_LANG,
    CLAUDE_OAUTH_STAINLESS_PACKAGE_VERSION, CLAUDE_OAUTH_STAINLESS_RETRY_COUNT,
    CLAUDE_OAUTH_STAINLESS_RUNTIME, CLAUDE_OAUTH_STAINLESS_RUNTIME_VERSION,
    CLAUDE_OAUTH_STAINLESS_TIMEOUT, ClaudeEnrollment, ClaudeOAuthTokenGrant, claude_authorize_url,
    claude_enrollment, claude_max_output_tokens, claude_oauth_beta_header,
    claude_oauth_enrolled_model, claude_oauth_enrolled_models,
    claude_oauth_reasoning_effort_options, claude_oauth_request_max_tokens,
    claude_oauth_scope_admits_inference, claude_oauth_stainless_arch, claude_oauth_stainless_os,
    claude_token_code_body, claude_token_refresh_body, parse_claude_oauth_authorization_input,
    parse_claude_oauth_token_grant,
};
pub use request::{
    AnthropicMessagesOperationBinding, MessagesRequestTranslator, PreparedMessagesRequest,
    REDACTED_REPLAY_KIND, SIGNATURE_REPLAY_KIND, ToolOwnership,
};
pub(in crate::anthropic) use route::AnthropicResolutionTrust;
pub use route::{
    ANTHROPIC_MESSAGES_PATH, ANTHROPIC_PLATFORM_ORIGIN, AnthropicAccountIdentity,
    AnthropicApiKeyAuth, AnthropicApiKeyRequest, AnthropicAttemptAuthorization,
    AnthropicCredentialAuthority, AnthropicKeySource, AnthropicMessagesTargetBinding,
    AnthropicMessagesTransport, AnthropicModel, AnthropicPlatformRoute, ApiKey, ClaudeProfile,
    ResolvedAnthropicMessages, ThinkingSupport,
};
pub use stream::{
    AnthropicMessagesStreamDecoder, MessagesStopDetails, MessagesStopDetailsKind,
    MessagesStopOutcome, MessagesStopReason, MessagesStreamLimits, SseDecoder, SseLimits,
    SseMessage,
};
pub use subscription_usage::{
    ClaudeOauthProfile, decode_claude_oauth_profile, decode_claude_subscription_usage,
};
