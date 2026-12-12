//! The gateway-custodied subscription routes of a hosted line.
//!
//! The line holds no subscription secret, consent or refresh loop: the
//! credential gateway's custodian holds each login and its consent, answers
//! its account facts, refreshes it, and injects its credential into each
//! relayed exchange. Each constructor checks that the gateway login accepted
//! the pinned compatibility notice, opens the custodied login, resolves the
//! selected model over the gateway, and compiles the selected configuration
//! against the resolved model's live authority. Each also returns the route's
//! hosted-retrieval port and, where the route has one, its image generation
//! port, on the same model, login and gateway client: their side requests
//! relay through the gateway as the model's rounds do.

use std::sync::Arc;

use plakous_model::subscription_limit::TurnScopedSubscriptionRequestGate;
use plakous_model::{
    Clock, CompiledProviderConfiguration, ConfiguredLanguageModel, CredentialSelectionId,
    LanguageModel, ModelAdapterProfileId, ModelId, ProtocolId, ProviderAuthorityClassId,
    ProviderProfileRevisionId, ProviderRouteSelection, RouteId, RuntimeModelAuthority,
    SelectedProviderConfiguration, Timestamp,
};
use plakous_providers::auth::custody::{Consent, CredentialCustodian, CustodyError, CustodySlot};

use super::NativeProvider;
use crate::gateway::GatewayCustody;

/// Why a gateway-custodied subscription route was not configured.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GatewaySubscriptionError {
    /// The account name is not a gateway account.
    #[error("invalid gateway account")]
    Account,
    /// The route is not compiled into this build.
    #[error("subscription route is not compiled into this build")]
    Unavailable,
    /// The gateway refused the account facts read.
    #[error("gateway custody refused: {0}")]
    Custody(#[from] CustodyError),
    /// The gateway login has not accepted the pinned compatibility notice.
    #[error("the gateway login has not accepted the current compatibility notice")]
    AcceptanceRequired,
    /// The pinned compatibility profile is no longer active.
    #[error("the subscription compatibility profile is inactive")]
    ProfileInactive,
    /// The Claude login, catalog or dispatch refused.
    #[cfg(feature = "claude")]
    #[error(transparent)]
    Claude(#[from] plakous_providers::anthropic::ClaudeNativeAuthError),
    /// The Codex login, catalog or dispatch refused.
    #[cfg(feature = "codex")]
    #[error(transparent)]
    Codex(#[from] plakous_providers::openai::NativeCodexAuthError),
    /// The SuperGrok login, catalog or dispatch refused.
    #[cfg(feature = "grok")]
    #[error(transparent)]
    Grok(#[from] plakous_providers::xai::XaiNativeAuthError),
    /// The resolved model's live authority was not revalidated.
    #[error("subscription model authority was not revalidated")]
    Authority,
    /// The selected parallel-tool behavior is not the one the resolved model
    /// admits; select `admitted` and configure again.
    #[error(
        "subscription route configuration rejected: parallel tool calls must be {}",
        if *admitted { "enabled" } else { "disabled" }
    )]
    ParallelTools {
        /// Whether the resolved model admits parallel tool calls.
        admitted: bool,
    },
    /// The selected configuration does not compile for the resolved model.
    #[error("subscription route configuration rejected: {0}")]
    Configuration(String),
}

/// A Responses compile failure, typed where the caller can correct it.
#[cfg(any(feature = "codex", feature = "grok"))]
fn responses_configuration(
    error: plakous_providers::families::responses::ResponsesProviderConfigurationError,
) -> GatewaySubscriptionError {
    use plakous_providers::families::responses::ResponsesProviderConfigurationError as Error;
    match error {
        Error::ParallelToolsMismatch { admitted } => {
            GatewaySubscriptionError::ParallelTools { admitted }
        }
        error => GatewaySubscriptionError::Configuration(error.to_string()),
    }
}

type Result<T> = std::result::Result<T, GatewaySubscriptionError>;

/// A configured gateway-custodied subscription route and the side-request
/// ports bound to its model, login and gateway client.
pub struct GatewaySubscriptionRoute {
    /// The configured route.
    pub configured: ConfiguredLanguageModel,
    /// The route's hosted web search, page fetch or X search port.
    pub retrieval: Arc<dyn plakous_tools::RetrievalPort>,
    /// The route's image generation port, when the route has one.
    pub image_gen: Option<Arc<dyn crate::packs::web::ImageGenPort>>,
}

/// The pinned route of `provider` with `model` requested: the route, its
/// compatibility profile and its integration revision. The caller completes
/// a [`SelectedProviderConfiguration`] from it, naming the route's
/// integration profile and revision as its retention contract.
///
/// # Errors
/// Returns [`GatewaySubscriptionError::Unavailable`] for a provider this
/// build does not compile, and [`GatewaySubscriptionError::Configuration`]
/// for an invalid model id.
pub fn gateway_route_selection(
    provider: NativeProvider,
    model: &str,
) -> Result<ProviderRouteSelection> {
    let ids: [&str; 6] = match provider {
        #[cfg(feature = "claude")]
        NativeProvider::Claude => {
            use plakous_providers::anthropic as pins;
            [
                pins::CLAUDE_OAUTH_PROTOCOL_ID,
                pins::CLAUDE_OAUTH_ROUTE_ID,
                pins::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
                pins::CLAUDE_OAUTH_ADAPTER_REVISION,
                pins::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
                pins::CLAUDE_OAUTH_SOURCE_REVISION,
            ]
        }
        #[cfg(feature = "codex")]
        NativeProvider::Codex => {
            use plakous_providers::openai as pins;
            [
                pins::OPENAI_CODEX_RESPONSES_PROTOCOL_ID,
                pins::OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
                pins::OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
                pins::OPENAI_RESPONSES_ADAPTER_REVISION,
                pins::OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
                pins::OPENAI_CODEX_SOURCE_REVISION,
            ]
        }
        #[cfg(feature = "grok")]
        NativeProvider::Xai => {
            use plakous_providers::xai as pins;
            [
                pins::SUPERGROK_RESPONSES_DIALECT.protocol_id(),
                pins::SUPERGROK_RESPONSES_DIALECT.route().route_id(),
                pins::XAI_GROK_COMPATIBILITY_PROFILE,
                pins::XAI_RESPONSES_ADAPTER_REVISION,
                pins::XAI_GROK_COMPATIBILITY_PROFILE,
                pins::XAI_GROK_BUILD_SOURCE_REVISION,
            ]
        }
        #[allow(unreachable_patterns, reason = "every compiled route is matched above")]
        _ => return Err(GatewaySubscriptionError::Unavailable),
    };
    let invalid = |_| GatewaySubscriptionError::Configuration("invalid route pin".to_owned());
    Ok(ProviderRouteSelection::new(
        ProtocolId::new(ids[0]).map_err(invalid)?,
        RouteId::new(ids[1]).map_err(invalid)?,
        ModelAdapterProfileId::new(ids[2]).map_err(invalid)?,
        ProviderProfileRevisionId::new(ids[3]).map_err(invalid)?,
        ModelAdapterProfileId::new(ids[4]).map_err(invalid)?,
        ProviderProfileRevisionId::new(ids[5]).map_err(invalid)?,
        ProviderAuthorityClassId::new("oauth-subscription").map_err(invalid)?,
        CredentialSelectionId::new("primary").map_err(invalid)?,
        ModelId::new(model)
            .map_err(|_| GatewaySubscriptionError::Configuration("invalid model id".to_owned()))?,
    ))
}

/// The gateway account `account`, once its login accepted the pinned notice
/// `(profile, notice)`, with the time this line takes that acceptance.
async fn accepted(
    gateway: &GatewayCustody,
    clock: &dyn Clock,
    account: &str,
    profile: &str,
    notice: &str,
) -> Result<(CustodySlot, Timestamp)> {
    let slot = CustodySlot::new(account).map_err(|_| GatewaySubscriptionError::Account)?;
    let facts = gateway.custodian().facts(&slot).await?;
    match facts.profile {
        Some(facts) if facts.id == profile && facts.contract_revision == notice => {
            match facts.consent {
                Consent::Current => Ok((slot, clock.now())),
                Consent::Required => Err(GatewaySubscriptionError::AcceptanceRequired),
                Consent::Inactive => Err(GatewaySubscriptionError::ProfileInactive),
            }
        }
        _ => Err(GatewaySubscriptionError::AcceptanceRequired),
    }
}

/// The resolved model's live authority.
#[cfg(any(feature = "codex", feature = "grok"))]
async fn authority(
    model: &Arc<dyn LanguageModel>,
    clock: &dyn Clock,
) -> Result<RuntimeModelAuthority> {
    Arc::clone(model)
        .revalidate_runtime_authority(clock.now())
        .await
        .map_err(|_| GatewaySubscriptionError::Authority)
}

/// The configured route, every operation root charging its inference to
/// its own scope of `request_gate`.
fn configured(
    model: Arc<dyn LanguageModel>,
    configuration: CompiledProviderConfiguration,
    authority: RuntimeModelAuthority,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
) -> Result<ConfiguredLanguageModel> {
    ConfiguredLanguageModel::new(
        &plakous_model::StandardIntegrationAuthority::release_owned(),
        super::scope::turn_scoped(model, request_gate),
        configuration,
        authority,
    )
    .map_err(|error| GatewaySubscriptionError::Configuration(error.to_string()))
}

/// Configures `selected`, the enrolled Claude subscription route of
/// [`gateway_route_selection`], for the gateway-held `account`: Messages
/// dispatch over the gateway, each turn's inference permits from its own
/// scope of `request_gate`.
///
/// # Errors
/// Refuses a login whose gateway consent is not current, a login the
/// custodian does not hold Ready with its account identity, a model that is
/// not enrolled, and a behavior the route does not admit.
#[cfg(feature = "claude")]
pub async fn claude_with_gateway(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
    lineage: plakous_model::SessionLineage,
) -> Result<GatewaySubscriptionRoute> {
    use plakous_providers::anthropic::{
        ANTHROPIC_API_VERSION, ClaudeCompatibilityAcceptance, ClaudeNativeAuthManager,
        ClaudeSubscriptionIntegrationProfile, claude_oauth_beta_header,
        compile_messages_oauth_configuration,
    };
    let profile = ClaudeSubscriptionIntegrationProfile;
    let (slot, accepted_at) = accepted(
        gateway,
        clock.as_ref(),
        account,
        profile.id(),
        profile.notice_revision(),
    )
    .await?;
    let acceptance = ClaudeCompatibilityAcceptance::accept_exact(
        profile.id(),
        profile.source_revision(),
        profile.notice_revision(),
        profile.kill_switch_revision(),
        accepted_at,
    )?;
    let model = selected.route().requested_model().as_str();
    // Native resolution names each resolution's side requests by a fresh
    // logical session.
    let session_id =
        plakous_model::SessionId::generate(clock.as_ref(), &plakous_model::SystemIdGenerator)
            .map_err(|error| GatewaySubscriptionError::Configuration(error.to_string()))?;
    let (model, authority, descriptor, retrieval) =
        ClaudeNativeAuthManager::custodied(gateway.custodian().clone(), slot, acceptance, clock)
            .await?
            .with_subscription_request_gate(request_gate.clone())
            .resolve_model_with_gateway(model, &gateway.transport(), lineage, session_id)
            .await?;
    let evidence = plakous_model::ProviderSemanticEvidence::new(
        1,
        b"plakous-anthropic/claude-oauth-semantic-evidence-v1".to_vec(),
    )
    .map_err(|error| GatewaySubscriptionError::Configuration(error.to_string()))?;
    let binding =
        plakous_model::ResolvedProviderAuthorityBinding::new(&descriptor, &authority, evidence)
            .map_err(|error| GatewaySubscriptionError::Configuration(error.to_string()))?;
    let configuration = compile_messages_oauth_configuration(
        selected,
        descriptor,
        binding,
        ANTHROPIC_API_VERSION,
        claude_oauth_beta_header(selected.route().requested_model().as_str()),
    )
    .map_err(|error| GatewaySubscriptionError::Configuration(error.to_string()))?;
    Ok(GatewaySubscriptionRoute {
        configured: configured(model, configuration, authority, request_gate)?,
        retrieval: Arc::new(crate::anthropic_retrieval::AnthropicRetrievalPort::new(
            retrieval,
        )),
        image_gen: None,
    })
}

/// The Codex model resolver for the gateway-held `account`, its catalog
/// read once, every catalog permit from `request_gate`.
#[cfg(feature = "codex")]
async fn codex_resolver(
    gateway: &GatewayCustody,
    clock: &Arc<dyn Clock>,
    account: &str,
    request_gate: &Arc<TurnScopedSubscriptionRequestGate>,
) -> Result<plakous_providers::openai::CodexModelResolver> {
    use plakous_providers::openai::{
        CodexCompatibilityAcceptance, CodexModelResolver, CodexSubscriptionCredentialManager,
        CodexSubscriptionIntegrationProfile, StandardOpenAiHttpConfig,
    };
    let profile = CodexSubscriptionIntegrationProfile;
    let (slot, accepted_at) = accepted(
        gateway,
        clock.as_ref(),
        account,
        profile.id(),
        profile.notice_revision(),
    )
    .await?;
    let acceptance = CodexCompatibilityAcceptance::accept_exact(
        profile.id(),
        profile.source_revision(),
        profile.notice_revision(),
        accepted_at,
    )?;
    let transport = gateway.transport();
    let manager = CodexSubscriptionCredentialManager::custodied(
        gateway.custodian().clone(),
        slot,
        &transport,
        acceptance,
        clock.clone(),
    )
    .await?
    .with_subscription_request_gate(request_gate.clone());
    let resolver = CodexModelResolver::with_gateway(
        Arc::new(manager),
        &transport,
        StandardOpenAiHttpConfig::default(),
    )?;
    resolver.refresh_catalog().await?;
    Ok(resolver)
}

/// The tool mode the gateway-held `account`'s Codex catalog gives `model`,
/// read as [`codex_with_gateway`] reads it; `None` when the row names none
/// this build recognizes.
///
/// # Errors
/// Refuses as [`codex_with_gateway`] does before it configures.
#[cfg(feature = "codex")]
pub async fn codex_tool_mode_with_gateway(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    model: &str,
) -> Result<Option<super::NativeToolMode>> {
    use plakous_providers::openai::CodexCatalogToolMode;
    let resolver = codex_resolver(gateway, &clock, account, &request_gate).await?;
    let (_, evidence, _, _) = resolver.resolve_with_retrieval(model)?;
    Ok(evidence.tool_mode().map(|mode| match mode {
        CodexCatalogToolMode::Direct => super::NativeToolMode::Direct,
        CodexCatalogToolMode::CodeMode => super::NativeToolMode::CodeMode,
        CodexCatalogToolMode::CodeModeOnly => super::NativeToolMode::CodeModeOnly,
    }))
}

/// Configures `selected`, the catalog-admitted Codex subscription route of
/// [`gateway_route_selection`], for the gateway-held `account`: Responses
/// dispatch over the gateway, every catalog permit from `request_gate` and
/// each turn's inference permits from its own scope of it.
///
/// # Errors
/// Refuses a login whose gateway consent is not current, a login the
/// custodian does not hold Ready, a catalog that does not admit the model,
/// a behavior the route does not admit, and relay failures.
#[cfg(feature = "codex")]
pub async fn codex_with_gateway(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
) -> Result<GatewaySubscriptionRoute> {
    use plakous_providers::openai::compile_codex_subscription_configuration;
    let resolver = codex_resolver(gateway, &clock, account, &request_gate).await?;
    let (model, evidence, retrieval, images) =
        resolver.resolve_with_retrieval(selected.route().requested_model().as_str())?;
    // As a native Codex resolution: a content-filtered round retries once
    // with the catalog's guidance.
    let model =
        super::guidance::with_content_filter_guidance(model, evidence.content_filter_guidance());
    let authority = authority(&model, clock.as_ref()).await?;
    let configuration = compile_codex_subscription_configuration(selected, &authority, &evidence)
        .map_err(responses_configuration)?;
    Ok(GatewaySubscriptionRoute {
        configured: configured(model, configuration, authority, request_gate)?,
        retrieval: Arc::new(crate::responses_retrieval::CodexRetrievalPort::new(
            retrieval,
        )),
        image_gen: Some(Arc::new(crate::responses_images::CodexImagePort::new(
            images,
        ))),
    })
}

/// Configures `selected`, the catalog-admitted SuperGrok subscription route
/// of [`gateway_route_selection`], for the gateway-held `account`: Responses
/// dispatch over the gateway, every catalog permit from `request_gate` and
/// each turn's inference permits from its own scope of it.
///
/// # Errors
/// Refuses a login whose gateway consent is not current, a login the
/// custodian does not hold Ready, a catalog that does not admit the model,
/// a behavior the route does not admit, and relay failures.
#[cfg(feature = "grok")]
pub async fn grok_with_gateway(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
) -> Result<GatewaySubscriptionRoute> {
    use plakous_providers::xai::{
        StandardXaiHttpConfig, XaiCompatibilityAcceptance, XaiNativeAuthManager,
        XaiSubscriptionIntegrationProfile, compile_supergrok_subscription_configuration,
    };
    let profile = XaiSubscriptionIntegrationProfile;
    let (slot, accepted_at) = accepted(
        gateway,
        clock.as_ref(),
        account,
        profile.id(),
        profile.notice_revision(),
    )
    .await?;
    let acceptance = XaiCompatibilityAcceptance::accept_exact(
        profile.id(),
        profile.source_revision(),
        profile.official_model_source_revision(),
        profile.notice_revision(),
        profile.kill_switch_revision(),
        accepted_at,
    )?;
    let transport = gateway.transport();
    let (model, evidence, retrieval, images) = XaiNativeAuthManager::custodied(
        gateway.custodian().clone(),
        slot,
        &transport,
        acceptance,
        clock.clone(),
    )
    .await?
    .with_subscription_request_gate(request_gate.clone())?
    .resolve_model_with_gateway(
        selected.route().requested_model().as_str(),
        &transport,
        StandardXaiHttpConfig::default(),
    )
    .await?;
    let authority = authority(&model, clock.as_ref()).await?;
    let configuration =
        compile_supergrok_subscription_configuration(selected, &authority, &evidence)
            .map_err(responses_configuration)?;
    Ok(GatewaySubscriptionRoute {
        configured: configured(model, configuration, authority, request_gate)?,
        retrieval: Arc::new(crate::responses_retrieval::XaiRetrievalPort::new(retrieval)),
        image_gen: Some(Arc::new(crate::responses_images::XaiImagePort::new(images))),
    })
}
