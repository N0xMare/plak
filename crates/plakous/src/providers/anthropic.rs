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
    accept_anthropic_listed_models, anthropic_api_bundled_listing, anthropic_api_key_fingerprint,
    anthropic_api_models, claude_enrollment, claude_max_output_tokens, list_anthropic_api_models,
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
