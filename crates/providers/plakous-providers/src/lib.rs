//! Provider adapters, protocol families, shared transport and authentication.

#![forbid(unsafe_code)]

/// The Anthropic routes' names at their old path, for the callers Wave 4
/// moves onto [`routes`]. Bridges only; the routes own the code.
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "anthropic"
))]
pub mod anthropic {
    pub use crate::auth::api_key::ApiKey;
    pub use crate::codec::side::{Query as RetrievalQuery, Retrieved, SideError, SideErrorKind};
    pub use crate::families::messages::{
        MessagesProviderConfigurationError, compile_messages_oauth_configuration,
    };
    #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
    pub use crate::routes::anthropic_api::models_probe;
    pub use crate::routes::anthropic_api::{
        ANTHROPIC_API_ADAPTIVE_PROFILE_ID, ANTHROPIC_API_CREDENTIAL_HEADERS,
        ANTHROPIC_API_UPSTREAM_PINS, ANTHROPIC_API_VERSION, ANTHROPIC_MESSAGES_PATH,
        ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS, ANTHROPIC_PLATFORM_ORIGIN,
        AnthropicApiKeyRequest, AnthropicApiModel, AnthropicError, AnthropicKeySource,
        AnthropicLanguageModel, AnthropicRetrieval, CLAUDE_SONNET_5_MODEL_ID,
        list_models as list_anthropic_api_models_over,
    };
    pub use crate::routes::anthropic_hosted::{
        ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL,
    };
    #[cfg(all(feature = "anthropic-native-auth", not(target_arch = "wasm32")))]
    pub use crate::routes::claude_oauth::ClaudeOAuthLogin;
    #[cfg(not(target_arch = "wasm32"))]
    pub use crate::routes::claude_oauth::ClaudeOfflineSelectedSlot;
    #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
    pub use crate::routes::claude_oauth::usage_probe;
    pub use crate::routes::claude_oauth::{
        CLAUDE_ACCOUNT_UUID_IDENTITY, CLAUDE_CREDENTIAL_HEADERS, CLAUDE_DEVICE_ID_IDENTITY,
        CLAUDE_OAUTH_ADAPTER_REVISION, CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
        CLAUDE_OAUTH_IDENTITY, CLAUDE_OAUTH_KILL_SWITCH_REVISION, CLAUDE_OAUTH_PROTOCOL_ID,
        CLAUDE_OAUTH_ROUTE_ID, CLAUDE_OAUTH_SOURCE_REVISION, CLAUDE_UPSTREAM_PINS,
        ClaudeClientDeviceId, ClaudeCompatibilityAcceptance, ClaudeNativeAuthError,
        ClaudeNativeAuthManager, ClaudeSubscriptionIntegrationProfile, claude_enrollment,
        claude_max_output_tokens, claude_oauth_beta_header, claude_oauth_enrolled_models,
        claude_oauth_reasoning_effort_options,
    };
    pub use crate::routes::claude_usage::{
        decode_claude_oauth_profile, decode_claude_subscription_usage,
    };
}
#[cfg(feature = "auth")]
pub mod auth;
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod codec;
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod dispatch;
#[cfg(feature = "exchange")]
pub mod exchange;
pub mod families;
#[cfg(feature = "gateway-protocol")]
pub mod gateway;
/// Release-qualified retrieval tables without provider transports.
#[cfg(feature = "hosted-retrieval")]
pub mod hosted_retrieval;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(
        feature = "anthropic-native-auth",
        feature = "openai-native-auth",
        feature = "xai-native-auth",
    ),
))]
mod native_auth_fixture;
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod oauth;
#[cfg(all(
    feature = "openai",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod openai {
    //! Temporary facade imports until the subscription and gateway cutovers.
    pub use crate::routes::{codex_oauth::*, openai_api::*};
}
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "openai-compat"
))]
pub mod openai_compat {
    //! Temporary facade imports until the gateway cutover.
    pub use crate::routes::openai_compat::*;
}
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "openrouter"
))]
pub mod openrouter {
    //! Temporary facade imports until the gateway cutover.
    pub use crate::routes::openrouter::*;
}
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod registry;
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod routes;
#[cfg(all(
    feature = "auth",
    feature = "exchange",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod seam;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(feature = "responses", feature = "anthropic", feature = "auth-refresh")
))]
mod test_http;
#[cfg(feature = "transport")]
pub mod transport;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "xai"
))]
pub mod xai {
    //! Temporary facade imports until the subscription and gateway cutovers.
    #[cfg(all(
        feature = "xai-native-auth",
        feature = "gateway-client",
        not(target_arch = "wasm32")
    ))]
    pub use crate::routes::supergrok_oauth::usage_probe;
    pub use crate::routes::supergrok_oauth::{
        CREDENTIAL_HEADERS as SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_HOSTED_RETRIEVAL,
        SUPERGROK_REFERENCE_CLIENT_VERSION, SUPERGROK_RESPONSES_DIALECT,
        UPSTREAM_PINS as SUPERGROK_UPSTREAM_PINS, XAI_GROK_BUILD_SOURCE_REVISION,
        XAI_GROK_COMPATIBILITY_PROFILE, XAI_RESPONSES_ADAPTER_REVISION, grok_max_output_tokens,
    };
    #[cfg(feature = "xai-native-auth")]
    pub use crate::routes::supergrok_oauth::{
        StandardXaiHttpConfig, XaiCatalogSnapshot, XaiCompatibilityAcceptance,
        XaiModelResolutionEvidence, XaiNativeAuthError, XaiNativeAuthManager,
        XaiNativeCatalogReceipt, XaiSubscriptionIntegrationProfile,
        compile_supergrok_subscription_configuration,
    };
    pub use crate::routes::xai_api::*;
    pub use crate::routes::xai_api::{
        CREDENTIAL_HEADERS as XAI_API_CREDENTIAL_HEADERS, UPSTREAM_PINS as XAI_API_UPSTREAM_PINS,
    };
}
