pub use crate::anthropic_retrieval::AnthropicRetrievalPort;
pub use plakous_providers::anthropic::{
    ANTHROPIC_API_HOSTED_RETRIEVAL, ANTHROPIC_API_VERSION, ANTHROPIC_MESSAGES_PATH,
    ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS, ANTHROPIC_PLATFORM_ORIGIN,
    AnthropicApiKeyRequest, AnthropicApiModel, AnthropicError, AnthropicKeySource,
    AnthropicLanguageModel, AnthropicRetrieval, ApiKey, CLAUDE_OAUTH_HOSTED_RETRIEVAL,
    CLAUDE_SONNET_5_MODEL_ID, claude_enrollment, claude_max_output_tokens,
};

/// The Messages route connector under its pre-registry name.
#[doc(hidden)]
pub type AnthropicMessagesDialect = AnthropicLanguageModel;
/// The reviewed API model under its pre-registry names.
#[doc(hidden)]
pub type AnthropicPlatformModelConfig = AnthropicApiModel;
#[doc(hidden)]
pub type AnthropicPlatformCapabilityProfile = AnthropicApiModel;
#[doc(hidden)]
pub type AnthropicPlatformModelResolver = AnthropicLanguageModel;

/// Configures the exact Messages route over the host's v3 credential gateway.
///
/// # Errors
/// Returns an error if the route facts, credential binding, or behavior are not admitted.
#[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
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
    configured_with_gateway_and_retrieval(
        gateway,
        clock,
        source,
        account,
        model,
        admitted_facts,
        behavior,
        maximum_projected_input,
    )
    .await
    .map(|(configured, _)| configured)
}

/// [`configured_with_gateway`] with the route's hosted web search and
/// page fetch port on the same route, key, model and gateway client.
///
/// # Errors
/// Returns an error if the route facts, credential binding, or behavior are not admitted.
#[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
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
