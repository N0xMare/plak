pub use crate::responses_images::OpenAiImagePort;
#[cfg(feature = "codex")]
pub use crate::responses_retrieval::CodexRetrievalPort;
pub use crate::responses_retrieval::OpenAiRetrievalPort;
pub use plakous_providers::families::responses::{
    ResponsesProviderConfigurationError, ResponsesStreamLimitError, ResponsesStreamLimits,
};
pub use plakous_providers::routes::codex_oauth::{
    CODEX_HOSTED_RETRIEVAL, CODEX_IMAGE_EDITS_PATH, CODEX_IMAGE_GENERATIONS_PATH,
    CODEX_IMAGE_MODEL, OPENAI_CHATGPT_ORIGIN, OPENAI_CODEX_RESPONSES_PATH,
};
pub use plakous_providers::routes::openai_api::OPENAI_API_HOSTED_RETRIEVAL;
pub use plakous_providers::routes::openai_api::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS;
#[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
pub use plakous_providers::routes::openai_api::OPENAI_PLATFORM_ORIGIN;
pub use plakous_providers::routes::openai_api::OPENAI_RESPONSES_ADAPTER_REVISION;
#[cfg(not(target_arch = "wasm32"))]
pub use plakous_providers::routes::openai_api::list_openai_api_models;
pub use plakous_providers::routes::openai_api::{
    AccessMode as OpenAiAccessMode, ApiKey, AuthError as OpenAiAuthError,
    CodexSubscriptionRouteConfig, ConfigError as OpenAiConfigError, CredentialAuthorityId,
    CredentialReference, EndpointOrigin, ErrorPhase as OpenAiErrorPhase, OpenAiApiKeyRequest,
    OpenAiApiModel, OpenAiApiModelStatus, OpenAiError, OpenAiKeyGeneration, OpenAiKeySource,
    OpenAiListedModel, OpenAiPlatformBuildError, OpenAiPlatformConfigurationAuthority,
    OpenAiPlatformModel, OpenAiPlatformModelBuilder, OpenAiPlatformModelFacts,
    OpenAiPlatformRouteConfig, OpenAiProjectId, OpenAiRoute, OpenAiTarget, PlatformProjectPolicy,
    PlatformStoragePolicy, RetryClass as OpenAiRetryClass, Routability,
    StandardOpenAiHttpBuildError, StandardOpenAiHttpConfig, StaticOpenAiKeySource,
    accept_openai_listed_models, openai_api_bundled_listing, openai_api_key_fingerprint,
    openai_api_models, static_openai_api_key_source,
};
pub use plakous_providers::routes::openai_api::{OPENAI_IMAGE_MODEL, OpenAiImages};
pub use plakous_providers::routes::openai_api::{
    OpenAiPlatformResolveError, OpenAiRetrieval, lowest_responses_effort,
};

#[cfg(feature = "codex")]
pub use plakous_providers::routes::codex_oauth::OpenAiLanguageModel;
#[cfg(feature = "codex")]
pub use plakous_providers::routes::codex_oauth::{CodexImages, CodexRetrieval};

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
        OpenAiPlatformModel::with_gateway(authority, selected, &gateway.transport(), clock).await?;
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
        OpenAiPlatformModel::with_gateway(authority, selected, &gateway.transport(), clock).await?,
    );
    let retrieval = OpenAiRetrievalPort::new(model.retrieval(retrieval_effort));
    let images = OpenAiImagePort::new(model.images());
    let configured = model
        .configured()
        .await
        .map_err(|_| OpenAiPlatformBuildError::Configuration)?;
    Ok((configured, retrieval, images))
}
