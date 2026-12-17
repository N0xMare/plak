pub use crate::responses_images::XaiImagePort;
pub use crate::responses_retrieval::XaiRetrievalPort;
pub use plakous_providers::routes::supergrok_oauth::{
    SUPERGROK_ALLOW_TOOL_RESULT_IMAGES, SUPERGROK_HOSTED_RETRIEVAL,
    SUPERGROK_REFERENCE_CLIENT_VERSION, SUPERGROK_RESPONSES_ORIGIN, SUPERGROK_RESPONSES_PATH,
    SuperGrokResponsesDialect, XaiGrokSubscriptionRoute, grok_max_output_tokens,
    supergrok_tool_image_adapter_revision,
};
pub use plakous_providers::routes::xai_api::{
    ApiKey, XAI_API_HOSTED_RETRIEVAL, XAI_IMAGE_MODEL, XAI_PLATFORM_GROK_46_CONTEXT_TOKENS,
    XAI_PLATFORM_GROK_46_MODEL, XAI_PLATFORM_MAX_OUTPUT_TOKENS,
    XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS, XaiApiModel, XaiApiModelError, XaiApiModelStatus,
    XaiImages, XaiListedModel, XaiPlatformApiKeyAuthority, XaiPlatformApiKeyRequest,
    XaiPlatformBuildError, XaiPlatformKeyGeneration, XaiPlatformKeySource, XaiPlatformModel,
    XaiRetrieval, accept_xai_listed_models, list_xai_api_models, lowest_responses_effort,
    xai_api_bundled_listing, xai_api_key_fingerprint, xai_api_key_generation, xai_api_models,
    xai_platform_selection, xai_platform_selection_for,
};
/// A configured xAI route model.
pub type XaiLanguageModel = plakous_providers::seam::RouteModel;
/// An exact xAI model id.
pub type XaiModel = plakous_model::ModelId;
/// A resolved xAI model's descriptor.
pub type XaiResolvedModel = plakous_model::ResolvedModelDescriptor;
/// The `SuperGrok` compatibility profile.
#[cfg(feature = "grok")]
pub type GrokCodingProfile =
    plakous_providers::routes::supergrok_oauth::XaiSubscriptionIntegrationProfile;

#[cfg(feature = "grok")]
pub use plakous_providers::routes::supergrok_oauth::{
    StandardXaiHttpConfig, compile_supergrok_subscription_configuration,
};

/// Configures the exact xAI Platform route over the host's v3 credential gateway.
///
/// # Errors
/// Returns an error if the route authority, credential binding, or behavior are not admitted.
#[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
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
#[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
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
