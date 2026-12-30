//! The hosted provider routes: one configured model per account vertical,
//! every exchange custodied by the credential gateway.

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use plakous::agent::ModelReresolver;
use plakous::anthropic::{ANTHROPIC_PLATFORM_ORIGIN, AnthropicApiModel, AnthropicKeySource};
use plakous::api_key::CredentialProviderTag;
use plakous::gateway::GatewayCustody;
use plakous::gateway::custody::{CustodyError, CustodyStatus};
use plakous::model::{
    CachePolicy, Clock, ConfiguredLanguageModel, ConfiguredTool, LocalDurabilityDisposition,
    ModelAdapterProfileId, OutputBoundDisposition, ParallelToolDisposition,
    ProcessingTierDisposition, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderStorageDisposition, ReasoningEffort, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningSummaryDisposition, RetentionDisposition,
    SelectedProviderConfiguration, SessionLineage, Timestamp,
};
use plakous::openai::{
    CredentialAuthorityId, CredentialReference, OPENAI_PLATFORM_ORIGIN,
    OPENAI_RESPONSES_ADAPTER_REVISION, OpenAiApiModel, OpenAiPlatformModelBuilder,
    OpenAiPlatformModelFacts, PlatformProjectPolicy, PlatformStoragePolicy,
};
use plakous::openrouter::{
    OpenRouterChatClient, OpenRouterCredentialBinding, OpenRouterRetentionPolicy,
};
use plakous::subscriptions::{
    CatalogShare, CodexCatalogSnapshot, GatewayCodexCatalog, GatewaySubscriptionError,
    GatewaySubscriptionRoute, NativeProvider, TurnScopedSubscriptionRequestGate,
    XaiCatalogSnapshot, gateway_route_selection,
};
use plakous::tools::web::{ImageGenPort, RetrievalPort};
use plakous::xai::{
    XaiApiModel, XaiApiModelStatus, XaiPlatformApiKeyAuthority, XaiPlatformKeySource,
};

use super::actor::ConfigureFailure;
use super::construct;
use super::setup::{refused, transient};
use crate::hosted::account::AccountRef;
use crate::hosted::binding::ResolvedProtocol;
use crate::hosted::line_settings::OpenAiCompatRoute;

/// The ports a configured route serves the line's optional tools with.
#[derive(Default)]
pub(super) struct RoutePorts {
    pub(super) retrieval: Option<Arc<dyn RetrievalPort>>,
    pub(super) image_gen: Option<Arc<dyn ImageGenPort>>,
    /// A Codex or Grok route's hook past its catalog window, with the
    /// window's end; routes without a window have none.
    pub(super) reresolution: Option<(Arc<dyn ModelReresolver>, Timestamp)>,
}

impl RoutePorts {
    /// An API-key route's hosted retrieval and, where it has one, its image
    /// port. Both are plain handles on the configured route; the line drops
    /// the ones its tools do not use.
    pub(super) fn hosted(
        retrieval: impl RetrievalPort + 'static,
        image_gen: Option<Arc<dyn ImageGenPort>>,
    ) -> Self {
        Self {
            retrieval: Some(Arc::new(retrieval)),
            image_gen,
            reresolution: None,
        }
    }
}

/// A configured route and its ports.
pub(super) type Configured = (ConfiguredLanguageModel, RoutePorts);

/// The exact route inputs shared by every hosted provider.
pub(super) struct Route<'a> {
    pub(super) gateway: &'a GatewayCustody,
    pub(super) utc: Arc<dyn Clock>,
    pub(super) account: &'a AccountRef,
    pub(super) model: &'a str,
    pub(super) effort: Option<ReasoningEffort>,
    /// The named Codex tier the template selected, else Standard.
    pub(super) processing_tier: ProcessingTierDisposition,
    /// The wire the template resolved; `OpenRouter` alone selects among
    /// several.
    pub(super) protocol: ResolvedProtocol,
    pub(super) tools: Vec<ConfiguredTool>,
    pub(super) subscription_gate: Arc<TurnScopedSubscriptionRequestGate>,
    /// A Codex account's catalog, where configure already read it.
    pub(super) codex_catalog: Option<GatewayCodexCatalog>,
    /// Where a Codex catalog read adopts and offers Home's shared catalog.
    pub(super) codex_share: &'a dyn CatalogShare<CodexCatalogSnapshot>,
    /// Where a `SuperGrok` catalog read adopts and offers Home's.
    pub(super) grok_share: &'a dyn CatalogShare<XaiCatalogSnapshot>,
    pub(super) lineage: SessionLineage,
    /// `[api] full_window`: a direct API route binds its model's full
    /// input window instead of its working window.
    pub(super) full_window: bool,
    /// Whether the line uses the route's hosted retrieval, which `OpenRouter`
    /// builds only on request.
    pub(super) retrieval: bool,
}

fn effort_disposition(effort: Option<ReasoningEffort>) -> ReasoningEffortDisposition {
    effort.map_or(
        ReasoningEffortDisposition::Disabled,
        ReasoningEffortDisposition::Enabled,
    )
}

/// `OpenAI` Platform Responses for a reviewed model, stateless and without
/// provider storage, bounded by the model's own output limit and its working
/// window, or its full input window under `[api] full_window`.
#[inline(never)]
pub(super) async fn openai(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let facts = OpenAiPlatformModelFacts::from_model_id(model)
        .ok_or_else(|| refused("model is not a reviewed OpenAI Platform model"))?;
    let listed = openai_model(model).ok_or_else(|| refused("model has no reviewed OpenAI row"))?;
    let window = if full_window {
        listed.max_input_tokens()
    } else {
        facts.context_window()
    };
    let reference =
        CredentialReference::application(account.credential_reference()).map_err(refused)?;
    let authority =
        CredentialAuthorityId::new(account.source_authority("plak/openai/environment-or-file"))
            .map_err(refused)?;
    let source = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::OpenAiPlatform,
                OPENAI_PLATFORM_ORIGIN,
                Some(reference.as_str().to_owned()),
                authority,
            )
            .map_err(refused)?,
    );
    let authority = OpenAiPlatformModelBuilder::new(
        reference,
        source,
        facts,
        PlatformStoragePolicy::Stateless,
        PlatformProjectPolicy::DefaultProject,
    )
    .clock(utc.clone())
    .context_envelope(NonZeroU64::new(window).ok_or_else(|| refused("zero context"))?)
    .seal()
    .map_err(refused)?;
    let output = NonZeroU32::new(facts.max_output_tokens())
        .ok_or_else(|| refused("model has no output limit"))?;
    let behavior = ProviderBehaviorConfiguration {
        reasoning_effort: effort_disposition(effort),
        reasoning_summary: if effort.is_some() {
            ReasoningSummaryDisposition::Auto
        } else {
            ReasoningSummaryDisposition::Omit
        },
        reasoning_include: ReasoningIncludeDisposition::EncryptedContent,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::Enforced(output),
            RetentionDisposition::RouteContract {
                profile: authority.descriptor().profile().clone(),
                revision: ProviderProfileRevisionId::new(OPENAI_RESPONSES_ADAPTER_REVISION)
                    .map_err(refused)?,
            },
        )
    };
    let selected = authority
        .selected_configuration(behavior)
        .map_err(refused)?;
    let retrieval_effort = plakous::openai::lowest_responses_effort(listed.efforts());
    let (model, retrieval, images) = plakous::openai::configured_with_gateway_and_ports(
        gateway,
        utc,
        authority,
        selected,
        retrieval_effort,
    )
    .await
    .map_err(|error| match error {
        plakous::openai::OpenAiPlatformBuildError::Configuration => refused(error),
        _ => transient(error),
    })?;
    Ok((model, RoutePorts::hosted(retrieval, Some(Arc::new(images)))))
}

/// The reviewed `OpenAI` row of `id`.
pub(super) fn openai_model(id: &str) -> Option<OpenAiApiModel> {
    let listed = plakous::openai::openai_api_bundled_listing().ok()?;
    plakous::openai::openai_api_models(&listed)
        .ok()?
        .into_iter()
        .find(|model| model.id() == id)
}

/// The reviewed xAI API model `id`, when it is usable.
pub(super) fn xai_model(id: &str) -> Option<XaiApiModel> {
    let listed = plakous::xai::xai_api_bundled_listing().ok()?;
    plakous::xai::xai_api_models(&listed)
        .ok()?
        .into_iter()
        .find(|model| model.id() == id && *model.status() == XaiApiModelStatus::Usable)
}

/// The admitted facts and the input window a line binds, with that window:
/// a changed review or window changes the line's configuration identity.
fn bound_window(facts: &str, window: u64) -> Result<(Vec<u8>, NonZeroU64), ConfigureFailure> {
    let evidence = format!("plak.cloud.model-binding.v1;{facts};window:{window};").into_bytes();
    let window = NonZeroU64::new(window).ok_or_else(|| refused("zero context"))?;
    Ok((evidence, window))
}

/// Behavior shared by the direct API-key routes: the template's effort,
/// local tools only, no provider storage, the model's own output bound and
/// the `kind` route's API-key retention contract.
fn api_key_behavior(
    kind: &str,
    effort: Option<ReasoningEffort>,
    output: u32,
    tools: Vec<ConfiguredTool>,
    reasoning_include: ReasoningIncludeDisposition,
    storage: ProviderStorageDisposition,
) -> Result<ProviderBehaviorConfiguration, ConfigureFailure> {
    let effort = effort.ok_or_else(|| refused("this route requires a reasoning effort"))?;
    Ok(ProviderBehaviorConfiguration {
        reasoning_effort: ReasoningEffortDisposition::Enabled(effort),
        reasoning_include,
        storage,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::Enforced(
                NonZeroU32::new(output).ok_or_else(|| refused("model has no output limit"))?,
            ),
            RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(format!("{kind}.platform.api-key"))
                    .map_err(refused)?,
                revision: ProviderProfileRevisionId::new("platform-api-key-retention-v1")
                    .map_err(refused)?,
            },
        )
    })
}

/// Anthropic Messages for a reviewed model with adaptive thinking at the
/// template's effort and required prompt caching, bounded by the model's
/// output limit and its input
/// window below the long-context price threshold, or its full input window
/// under `[api] full_window`.
#[inline(never)]
pub(super) async fn anthropic(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let model = AnthropicApiModel::bundled(model).map_err(refused)?;
    let window = if full_window {
        model.max_input_tokens()
    } else {
        model
            .price_threshold_input_tokens()
            .map_or(model.max_input_tokens(), |threshold| {
                threshold.min(model.max_input_tokens())
            })
    };
    let source: Arc<AnthropicKeySource> = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::AnthropicPlatform,
                ANTHROPIC_PLATFORM_ORIGIN,
                None,
                (),
            )
            .map_err(refused)?,
    );
    // Every bundled model caches natively: the line's stable prefix is
    // cached as a Claude subscription line's is.
    let behavior = ProviderBehaviorConfiguration {
        cache: CachePolicy::Enabled,
        ..api_key_behavior(
            "anthropic",
            effort,
            model.max_tokens(),
            tools,
            ReasoningIncludeDisposition::Omit,
            ProviderStorageDisposition::OmittedRouteContract,
        )?
    };
    let authority = account.source_authority("plak/anthropic");
    let (evidence, window) = bound_window(&model.facts_digest(), window)?;
    let (model, port) = plakous::anthropic::configured_with_gateway_and_retrieval(
        gateway, utc, source, &authority, &model, &evidence, behavior, window,
    )
    .await
    .map_err(transient)?;
    Ok((model, RoutePorts::hosted(port, None)))
}

/// xAI Platform Responses for a reviewed model, stateless with encrypted
/// reasoning replay, bounded by its reserved output and its input window
/// below the long-context price threshold, or its full input window under
/// `[api] full_window`.
#[inline(never)]
pub(super) async fn xai(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        tools,
        full_window,
        ..
    } = route;
    let model = xai_model(model).ok_or_else(|| refused("model is not a reviewed xAI model"))?;
    let window = if full_window {
        model.max_input_tokens()
    } else {
        model.working_window()
    };
    let authority = XaiPlatformApiKeyAuthority::new(
        "plak/xai-api",
        &account.source_authority("plak/xai/environment-or-file"),
        1,
    )
    .map_err(refused)?;
    let source: Arc<XaiPlatformKeySource> = Arc::new(
        gateway
            .key_source(
                account.as_str(),
                CredentialProviderTag::XaiPlatform,
                "https://api.x.ai",
                None,
                authority.clone(),
            )
            .map_err(refused)?,
    );
    // The exact route's own integration contract is its retention.
    let provisional = plakous::xai::xai_platform_selection_for(
        model.id(),
        api_key_behavior(
            "xai-api",
            effort,
            model.max_tokens(),
            tools,
            ReasoningIncludeDisposition::EncryptedContent,
            ProviderStorageDisposition::DisabledOnWire,
        )?,
    )
    .map_err(refused)?;
    let mut behavior = provisional.behavior().clone();
    behavior.retention = RetentionDisposition::RouteContract {
        profile: provisional.route().integration_profile().clone(),
        revision: provisional.route().integration_revision().clone(),
    };
    let selected =
        plakous::xai::xai_platform_selection_for(model.id(), behavior).map_err(refused)?;
    let (evidence, window) = bound_window(&model.facts_digest(), window)?;
    let retrieval_effort = plakous::xai::lowest_responses_effort(model.efforts());
    let (configured, retrieval, images) = plakous::xai::configured_with_gateway_and_ports(
        gateway,
        utc,
        authority,
        source,
        window,
        selected,
        &evidence,
        retrieval_effort,
    )
    .await
    .map_err(|error| match error {
        plakous::xai::XaiPlatformBuildError::Configuration => refused(error),
        _ => transient(error),
    })?;
    Ok((
        configured,
        RoutePorts::hosted(retrieval, Some(Arc::new(images))),
    ))
}

/// The credential header names the gateway injects for each subscription
/// account kind; API-key routes resolve no credential fields here.
pub(super) fn credential_headers(kind: &str) -> Option<&'static [&'static str]> {
    use plakous::gateway::pins::{anthropic, openai, xai};
    match kind {
        "claude" => Some(anthropic::CLAUDE_CREDENTIAL_HEADERS),
        "codex" => Some(openai::CODEX_CREDENTIAL_HEADERS),
        "grok" => Some(xai::SUPERGROK_CREDENTIAL_HEADERS),
        _ => None,
    }
}

/// The provider behavior shared by the subscription routes: the template's
/// effort, local tools only, no provider storage, the route's own
/// integration contract as retention, and the dialect choices of `shape`.
fn subscription_selection(
    provider: NativeProvider,
    model: &str,
    effort: Option<ReasoningEffort>,
    processing_tier: ProcessingTierDisposition,
    tools: Vec<ConfiguredTool>,
    SubscriptionShape {
        summary,
        include,
        cache,
        output_bound,
        storage,
        parallel,
    }: SubscriptionShape,
) -> Result<SelectedProviderConfiguration, ConfigureFailure> {
    // A request without tools has no parallel calls to allow.
    let parallel_tools = if parallel && !tools.is_empty() {
        ParallelToolDisposition::Enabled
    } else {
        ParallelToolDisposition::Disabled
    };
    let route = gateway_route_selection(provider, model).map_err(refused)?;
    let retention = RetentionDisposition::RouteContract {
        profile: route.integration_profile().clone(),
        revision: route.integration_revision().clone(),
    };
    SelectedProviderConfiguration::new(
        route,
        ProviderBehaviorConfiguration {
            processing_tier,
            reasoning_effort: effort_disposition(effort),
            reasoning_summary: summary,
            reasoning_include: include,
            cache,
            parallel_tools,
            storage,
            ..ProviderBehaviorConfiguration::stateless_local_tools(tools, output_bound, retention)
        },
    )
    .map_err(refused)
}

/// A subscription route's configure failure: a selection the resolved model
/// or this build cannot compile is refused; the gateway's custody, the
/// login, its compatibility acceptance and the live catalog may recover.
pub(super) fn subscription_failure(error: GatewaySubscriptionError) -> ConfigureFailure {
    match error {
        GatewaySubscriptionError::Account
        | GatewaySubscriptionError::Unavailable
        | GatewaySubscriptionError::ParallelTools { .. }
        | GatewaySubscriptionError::Configuration(_) => refused(error),
        GatewaySubscriptionError::Custody(CustodyError::ScopeDenied) => {
            transient("this host's gateway key does not cover the session's account")
        }
        GatewaySubscriptionError::Custody(CustodyError::Disabled) => {
            transient("the gateway's kill switch stops the session's account")
        }
        GatewaySubscriptionError::Custody(CustodyError::Unavailable) => {
            transient("the gateway does not answer")
        }
        GatewaySubscriptionError::Custody(CustodyError::NotReady { facts })
            if facts.status == CustodyStatus::WrittenByNewerBuild =>
        {
            transient("a newer version of the gateway wrote the account's login")
        }
        _ if error.needs_login() => ConfigureFailure::LoginRequired,
        _ => transient(error),
    }
}

/// A configured subscription route and the retrieval and image ports its
/// resolution built over the same login.
fn subscription_ports(route: GatewaySubscriptionRoute) -> Configured {
    (
        route.configured,
        RoutePorts {
            retrieval: Some(route.retrieval),
            image_gen: route.image_gen,
            reresolution: route.reresolution,
        },
    )
}

/// The dialect choices that differ between subscription routes.
struct SubscriptionShape {
    summary: ReasoningSummaryDisposition,
    include: ReasoningIncludeDisposition,
    cache: CachePolicy,
    output_bound: OutputBoundDisposition,
    storage: ProviderStorageDisposition,
    /// The route allows parallel tool calls: Claude always, and Codex where
    /// its catalog's standard (not Responses Lite) rows require it.
    parallel: bool,
}

/// Claude subscription Messages for an enrolled model, with required prompt
/// caching and parallel tool calls, bounded by the model's enrolled output
/// limit.
#[inline(never)]
pub(super) async fn claude(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        lineage,
        ..
    } = route;
    let output = NonZeroU32::new(plakous::anthropic::claude_max_output_tokens(model))
        .ok_or_else(|| refused("model has no output limit"))?;
    let selected = subscription_selection(
        NativeProvider::Claude,
        model,
        effort,
        processing_tier,
        tools,
        SubscriptionShape {
            summary: ReasoningSummaryDisposition::Omit,
            include: ReasoningIncludeDisposition::Omit,
            cache: CachePolicy::Enabled,
            output_bound: OutputBoundDisposition::Enforced(output),
            storage: ProviderStorageDisposition::OmittedRouteContract,
            parallel: true,
        },
    )?;
    plakous::subscriptions::claude_with_gateway(
        gateway,
        utc,
        account.as_str(),
        subscription_gate,
        &selected,
        lineage,
    )
    .await
    .map(subscription_ports)
    .map_err(subscription_failure)
}

/// Codex subscription Responses for a catalog-admitted model, stateless with
/// encrypted reasoning replay; the route carries no output bound.
#[inline(never)]
pub(super) async fn codex(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        codex_catalog,
        codex_share,
        ..
    } = route;
    let build = |parallel: bool, tools: Vec<ConfiguredTool>| {
        subscription_selection(
            NativeProvider::Codex,
            model,
            effort,
            processing_tier.clone(),
            tools,
            SubscriptionShape {
                summary: if effort.is_some() {
                    ReasoningSummaryDisposition::Auto
                } else {
                    ReasoningSummaryDisposition::Omit
                },
                include: ReasoningIncludeDisposition::EncryptedContent,
                cache: CachePolicy::Disabled,
                output_bound: OutputBoundDisposition::NoRequestBound,
                storage: ProviderStorageDisposition::DisabledOnWire,
                parallel,
            },
        )
    };
    // Query the admitted row's parallel capability from the single catalog
    // read so both Lite and full Codex models configure in one pass.
    let catalog = match codex_catalog {
        Some(catalog) => catalog,
        None => GatewayCodexCatalog::read_shared(
            gateway,
            utc,
            account.as_str(),
            subscription_gate,
            codex_share,
        )
        .await
        .map_err(subscription_failure)?,
    };
    let parallel = catalog
        .supports_parallel_tools(model)
        .map_err(subscription_failure)?;
    let selected = build(parallel, tools)?;
    catalog
        .configure(&selected)
        .await
        .map(subscription_ports)
        .map_err(subscription_failure)
}

/// `SuperGrok` subscription Responses for a catalog-admitted model, stateless
/// with encrypted reasoning replay, bounded by its enrolled output limit.
#[inline(never)]
pub(super) async fn grok(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    /// The product's Responses output ceiling for subscription routes.
    const RESPONSE_OUTPUT_CEILING: u32 = 32_768;
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        processing_tier,
        tools,
        subscription_gate,
        grok_share,
        ..
    } = route;
    let output = plakous::xai::grok_max_output_tokens(model)
        .map(|ceiling| ceiling.min(RESPONSE_OUTPUT_CEILING))
        .and_then(NonZeroU32::new)
        .ok_or_else(|| refused("model has no enrolled output limit"))?;
    let selected = subscription_selection(
        NativeProvider::Xai,
        model,
        effort,
        processing_tier,
        tools,
        SubscriptionShape {
            summary: ReasoningSummaryDisposition::Concise,
            include: ReasoningIncludeDisposition::EncryptedContent,
            cache: CachePolicy::Disabled,
            output_bound: OutputBoundDisposition::Enforced(output),
            storage: ProviderStorageDisposition::DisabledOnWire,
            parallel: false,
        },
    )?;
    plakous::subscriptions::grok_with_gateway(
        gateway,
        utc,
        account.as_str(),
        subscription_gate,
        &selected,
        grok_share,
    )
    .await
    .map(subscription_ports)
    .map_err(subscription_failure)
}

/// `OpenRouter` on the template's wire (Chat, Responses or Messages) under
/// `OpenRouter`'s gateway-default retention with Plak's attribution, as native
/// `plakd` ran it, for a discovered model one of whose endpoints admits the
/// complete request and the template's effort, bounded by the route's
/// reported output and input limits for that wire.
#[inline(never)]
pub(super) async fn openrouter(route: Route<'_>) -> Result<Configured, ConfigureFailure> {
    use plakous::openrouter::{
        OPENROUTER_CHAT_PROTOCOL_ID, OPENROUTER_MESSAGES_PROTOCOL_ID,
        OPENROUTER_RESPONSES_PROTOCOL_ID,
    };
    let Route {
        gateway,
        utc,
        account,
        model,
        effort,
        protocol,
        tools,
        retrieval,
        ..
    } = route;
    let authority = OpenRouterCredentialBinding::platform(
        "plak.openrouter",
        account.source_authority("plak.product-secrets.openrouter.v1"),
    )
    .map_err(refused)?;
    let router = OpenRouterChatClient::connect_gateway(
        gateway,
        utc,
        Arc::new(
            gateway
                .key_source(
                    account.as_str(),
                    CredentialProviderTag::OpenRouterPlatform,
                    "https://openrouter.ai",
                    None,
                    authority,
                )
                .map_err(refused)?,
        ),
        OpenRouterRetentionPolicy::gateway_default(),
    )
    .map_err(refused)?
    .with_plak_attribution()
    .map_err(refused)?;
    // Discovery reads OpenRouter through the gateway, which may recover;
    // what the discovered model admits is the settings' to change.
    let evidence = router
        .discover_exact(model)
        .await
        .map_err(|error| match error {
            plakous::openrouter::OpenRouterChatDiscoveryError::InvalidLiteral => refused(error),
            _ => transient(error),
        })?;
    let enumerated = evidence
        .reasoning()
        .and_then(|reasoning| reasoning.supported_efforts());
    let budget = evidence
        .reasoning()
        .is_some_and(plakous::openrouter::OpenRouterReasoningFacts::supports_max_tokens);
    construct::openrouter_effort(effort, enumerated, budget).map_err(refused)?;
    let context = evidence.context_length();
    // Chat sends an explicit reasoning disable to a model that reasons by
    // default, so its bounds are read with reasoning on the wire.
    let disables_reasoning = protocol == ResolvedProtocol::Chat
        && effort.is_none()
        && evidence
            .reasoning()
            .is_some_and(|reasoning| reasoning.default_enabled() && !reasoning.mandatory());
    let reasoning = effort.is_some() || disables_reasoning;
    let protocol_id = match protocol {
        ResolvedProtocol::Chat => OPENROUTER_CHAT_PROTOCOL_ID,
        ResolvedProtocol::Responses => OPENROUTER_RESPONSES_PROTOCOL_ID,
        ResolvedProtocol::Messages => OPENROUTER_MESSAGES_PROTOCOL_ID,
    };
    if !evidence
        .gateway_admits(protocol_id, reasoning)
        .map_err(refused)?
    {
        return Err(refused(format!(
            "no OpenRouter endpoint of `{model}` admits the complete {protocol_id} request \
             the Plak agent sends"
        )));
    }
    let output = evidence
        .gateway_output_bound(protocol_id, reasoning)
        .map_err(refused)?;
    let input = evidence
        .gateway_maximum_projected_input(protocol_id, reasoning, output)
        .map_err(refused)?;
    let wire = construct::openrouter_wire(protocol, effort.is_some());
    let behavior = ProviderBehaviorConfiguration {
        reasoning_effort: effort_disposition(effort),
        replay: wire.replay,
        ..ProviderBehaviorConfiguration::stateless_local_tools(
            tools,
            OutputBoundDisposition::DerivedFromRoute(output),
            RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(wire.profile).map_err(refused)?,
                revision: ProviderProfileRevisionId::new(wire.revision).map_err(refused)?,
            },
        )
    };
    let port: Option<Arc<dyn RetrievalPort>> = if retrieval {
        Some(Arc::new(plakous::openrouter::OpenRouterRetrievalPort::new(
            router.retrieval(evidence.clone()).map_err(refused)?,
        )))
    } else {
        None
    };
    let configured = match protocol {
        ResolvedProtocol::Chat => router
            .configured_gateway_managed_behavior(
                evidence,
                router
                    .custom_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
        ResolvedProtocol::Responses => router
            .configured_responses_gateway_managed_behavior(
                evidence,
                router
                    .custom_responses_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
        ResolvedProtocol::Messages => router
            .configured_messages_gateway_managed_behavior(
                evidence,
                router
                    .custom_messages_context_contract(context, input)
                    .map_err(refused)?,
                behavior,
            )
            .map_err(refused),
    }?;
    Ok((
        configured,
        RoutePorts {
            retrieval: port,
            ..RoutePorts::default()
        },
    ))
}

/// Chat Completions on the home's operator-configured compatible server
/// (`llama.cpp`, vLLM, Ollama and the like), which a Worker cannot reach
/// itself: every exchange relays through the gateway. The gateway must pin
/// this exact endpoint, and it alone holds the optional bearer. The model is
/// a literal bounded by the operator's declared window and output.
#[inline(never)]
pub(super) async fn openai_compat(
    route: Route<'_>,
    compat: Option<&OpenAiCompatRoute>,
) -> Result<ConfiguredLanguageModel, ConfigureFailure> {
    let Route {
        gateway,
        utc,
        account,
        model,
        tools,
        ..
    } = route;
    let compat = compat.ok_or_else(|| refused("the line has no openai_compat endpoint"))?;
    let client = plakous::openai_compat::connect_gateway(
        gateway,
        utc,
        compat.endpoint.clone(),
        account.as_str(),
    )
    .await
    .map_err(|_| {
        transient(
            "the gateway does not hold this home's openai_compat endpoint; set the same \
             base_url under [openai_compat] in gateway.toml and restart the gateway",
        )
    })?;
    client
        .configure(
            model,
            compat.context_window,
            compat.max_output_tokens,
            compat.profile,
            tools,
            LocalDurabilityDisposition::DurableRequired,
        )
        .map_err(refused)
}
