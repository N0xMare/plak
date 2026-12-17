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
//! relay through the gateway as the model's rounds do. A Codex or SuperGrok
//! route also returns the hook that resolves it again past its catalog
//! window.

use std::sync::Arc;

use plakous_model::subscription_limit::TurnScopedSubscriptionRequestGate;
use plakous_model::{
    Clock, CompiledProviderConfiguration, ConfiguredLanguageModel, CredentialSelectionId,
    LanguageModel, ModelAdapterProfileId, ModelId, ProtocolId, ProviderAuthorityClassId,
    ProviderProfileRevisionId, ProviderRouteSelection, RouteId, RuntimeModelAuthority,
    SelectedProviderConfiguration, Timestamp,
};
use plakous_providers::auth::custody::{
    AccountFacts, Consent, CredentialCustodian, CustodyError, CustodySlot,
};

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
    error: plakous_providers::codec::responses::ResponsesProviderConfigurationError,
) -> GatewaySubscriptionError {
    use plakous_providers::codec::responses::ResponsesProviderConfigurationError as Error;
    match error {
        Error::ParallelToolsMismatch { admitted } => {
            GatewaySubscriptionError::ParallelTools { admitted }
        }
        error => GatewaySubscriptionError::Configuration(error.to_string()),
    }
}

type Result<T> = std::result::Result<T, GatewaySubscriptionError>;

/// Why a fresh resolution of a windowed route failed, as its remedy needs.
#[cfg(any(feature = "codex", feature = "grok"))]
#[allow(
    clippy::needless_pass_by_value,
    reason = "it maps a resolution's error in `map_err`"
)]
fn route_failure(error: GatewaySubscriptionError) -> super::gateway_reresolve::RouteFailure {
    use super::gateway_reresolve::RouteFailure;
    use GatewaySubscriptionError as Error;
    let login = match &error {
        Error::Custody(CustodyError::AccountChanged) | Error::ParallelTools { .. } => {
            return RouteFailure::Changed;
        }
        Error::Custody(CustodyError::NotReady { .. } | CustodyError::UnknownAccount)
        | Error::AcceptanceRequired => true,
        #[cfg(feature = "codex")]
        Error::Codex(error) => {
            use plakous_providers::openai::NativeCodexAuthError as Codex;
            match error {
                Codex::AccountChanged | Codex::SelectionChanged => return RouteFailure::Changed,
                Codex::Unavailable
                | Codex::LoginRequired
                | Codex::ProfileChanged
                | Codex::WrittenByNewerBuild => true,
                _ => false,
            }
        }
        #[cfg(feature = "grok")]
        Error::Grok(error) => {
            use plakous_providers::xai::XaiNativeAuthError as Grok;
            match error {
                Grok::AccountChanged | Grok::SelectionChanged => return RouteFailure::Changed,
                Grok::NotLoggedIn
                | Grok::NotReady
                | Grok::RefreshQuarantined
                | Grok::InvalidStoredCredential
                | Grok::StoredCredentialFormatRetired
                | Grok::StoredCredentialWrittenByNewerBuild => true,
                _ => false,
            }
        }
        _ => false,
    };
    if login {
        RouteFailure::Login(error.to_string())
    } else {
        RouteFailure::Resolution(error.to_string())
    }
}

/// A configured gateway-custodied subscription route and the side-request
/// ports bound to its model, login and gateway client.
pub struct GatewaySubscriptionRoute {
    /// The configured route.
    pub configured: ConfiguredLanguageModel,
    /// The route's hosted web search, page fetch or X search port.
    pub retrieval: Arc<dyn plakous_tools::RetrievalPort>,
    /// The route's image generation port, when the route has one.
    pub image_gen: Option<Arc<dyn crate::packs::web::ImageGenPort>>,
    /// For a route admitted on a catalog window (Codex, SuperGrok), the hook
    /// and the window's end to install with
    /// [`AgentBuilder::model_reresolver`](crate::agent::AgentBuilder::model_reresolver):
    /// past the window it reads the catalog again through the gateway and
    /// configures the same selection on the same request gate. Once the
    /// runtime accepts the fresh model, `retrieval` and `image_gen` serve
    /// from the fresh resolution too.
    pub reresolution: Option<(Arc<dyn plakous_agent::ModelReresolver>, Timestamp)>,
}

#[cfg(any(feature = "codex", feature = "grok"))]
impl From<super::gateway_reresolve::Reresolving> for GatewaySubscriptionRoute {
    fn from(route: super::gateway_reresolve::Reresolving) -> Self {
        Self {
            configured: route.configured,
            retrieval: route.retrieval,
            image_gen: route.image_gen,
            reresolution: Some(route.hook),
        }
    }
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
/// `(profile, notice)`, with the time this line takes that acceptance and
/// the facts that showed it.
async fn accepted(
    gateway: &GatewayCustody,
    clock: &dyn Clock,
    account: &str,
    profile: &str,
    notice: &str,
) -> Result<(CustodySlot, Timestamp, AccountFacts)> {
    let slot = CustodySlot::new(account).map_err(|_| GatewaySubscriptionError::Account)?;
    let facts = gateway.custodian().facts(&slot).await?;
    match &facts.profile {
        Some(shown) if shown.id == profile && shown.contract_revision == notice => {
            match shown.consent {
                Consent::Current => Ok((slot, clock.now(), facts)),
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
    let (slot, accepted_at, _) = accepted(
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
    let (model, authority, descriptor, retrieval) = ClaudeNativeAuthManager::gateway_custodied(
        gateway.custodian().clone(),
        slot,
        acceptance,
        clock,
    )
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
        reresolution: None,
    })
}

/// The gateway-held Codex `account`'s catalog, read once: the tool mode a
/// model row names and each route configured from it come from that one
/// read, every catalog permit from the read's request gate.
#[cfg(feature = "codex")]
pub struct GatewayCodexCatalog {
    resolver: plakous_providers::openai::CodexModelResolver,
    gateway: GatewayCustody,
    account: String,
    clock: Arc<dyn Clock>,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
}

#[cfg(feature = "codex")]
impl GatewayCodexCatalog {
    /// Opens the custodied login of `account` and reads its catalog live,
    /// the permit from `request_gate`.
    ///
    /// # Errors
    /// Refuses a login whose gateway consent is not current or that the
    /// custodian does not hold Ready, and relay and catalog failures.
    pub async fn read(
        gateway: &GatewayCustody,
        clock: Arc<dyn Clock>,
        account: &str,
        request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    ) -> Result<Self> {
        let (catalog, _, _) = Self::open(gateway, clock, account, request_gate).await?;
        catalog.resolver.refresh_catalog().await?;
        Ok(catalog)
    }

    /// As [`Self::read`], except that a current document another line of
    /// the login read and `share` keeps is adopted without a catalog
    /// request, and a live read is offered back to `share` (see
    /// [`CatalogShare`](super::catalog_share::CatalogShare)).
    ///
    /// # Errors
    /// As [`Self::read`]; a refused adoption reads live instead.
    pub async fn read_shared(
        gateway: &GatewayCustody,
        clock: Arc<dyn Clock>,
        account: &str,
        request_gate: Arc<TurnScopedSubscriptionRequestGate>,
        share: &dyn super::catalog_share::CatalogShare<plakous_providers::openai::CodexCatalogSnapshot>,
    ) -> Result<Self> {
        let (catalog, slot, facts) = Self::open(gateway, clock, account, request_gate).await?;
        super::catalog_share::read_codex_catalog(
            &catalog.resolver,
            gateway.custodian().as_ref(),
            &slot,
            &facts,
            Some(share),
            catalog.clock.now(),
        )
        .await?;
        Ok(catalog)
    }

    /// The custodied login of `account` and its resolver, no catalog read
    /// yet, with the slot and the facts that showed current consent.
    async fn open(
        gateway: &GatewayCustody,
        clock: Arc<dyn Clock>,
        account: &str,
        request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    ) -> Result<(Self, CustodySlot, AccountFacts)> {
        use plakous_providers::openai::{
            CodexCompatibilityAcceptance, CodexModelResolver, CodexSubscriptionCredentialManager,
            CodexSubscriptionIntegrationProfile, StandardOpenAiHttpConfig,
        };
        let profile = CodexSubscriptionIntegrationProfile;
        let (slot, accepted_at, facts) = accepted(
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
        let manager = CodexSubscriptionCredentialManager::gateway_custodied(
            gateway.custodian().clone(),
            slot.clone(),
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
        let catalog = Self {
            resolver,
            gateway: gateway.clone(),
            account: account.to_owned(),
            clock,
            request_gate,
        };
        Ok((catalog, slot, facts))
    }

    /// The tool mode the catalog gives `model`; `None` when its row names
    /// none this build recognizes.
    ///
    /// # Errors
    /// Refuses a model the catalog does not admit, as [`Self::configure`]
    /// does.
    pub fn tool_mode(&self, model: &str) -> Result<Option<super::NativeToolMode>> {
        let (_, evidence, _, _) = self.resolver.resolve_with_retrieval(model)?;
        Ok(codex_tool_mode(&evidence))
    }

    /// Configures `selected`, the catalog-admitted Codex subscription route
    /// of [`gateway_route_selection`], from this read: Responses dispatch
    /// over the gateway, and each turn's inference permits from its own
    /// scope of the read's request gate. It reads nothing again, so a
    /// caller may configure once more with another behavior. Its
    /// re-resolution reads the catalog again and configures `selected`.
    ///
    /// # Errors
    /// Refuses a model the catalog does not admit, a behavior the route does
    /// not admit, and an authority the model does not publish.
    pub async fn configure(
        &self,
        selected: &SelectedProviderConfiguration,
    ) -> Result<GatewaySubscriptionRoute> {
        let route = self.windowed(selected).await?;
        let (gateway, clock, account, gate, selected) = (
            self.gateway.clone(),
            self.clock.clone(),
            self.account.clone(),
            self.request_gate.clone(),
            selected.clone(),
        );
        let resolve: super::gateway_reresolve::Resolve = Box::new(move || {
            let (gateway, clock, account, gate, selected) = (
                gateway.clone(),
                clock.clone(),
                account.clone(),
                gate.clone(),
                selected.clone(),
            );
            Box::pin(async move {
                // Past its window a route reads the catalog live.
                let catalog = Self::read(&gateway, clock, &account, gate)
                    .await
                    .map_err(route_failure)?;
                catalog.windowed(&selected).await.map_err(route_failure)
            })
        });
        Ok(super::gateway_reresolve::reresolution(
            NativeProvider::Codex,
            &self.account,
            route,
            resolve,
        )
        .into())
    }

    /// `selected` configured from this read, with its catalog window, the
    /// binding a fresh resolution must keep, and its side-request ports.
    async fn windowed(
        &self,
        selected: &SelectedProviderConfiguration,
    ) -> Result<super::gateway_reresolve::WindowedRoute> {
        use plakous_providers::openai::compile_codex_subscription_configuration;
        let (model, evidence, retrieval, images) = self
            .resolver
            .resolve_with_retrieval(selected.route().requested_model().as_str())?;
        // As a native Codex resolution: a content-filtered round retries
        // once with the catalog's guidance.
        let model = super::guidance::with_content_filter_guidance(
            model,
            evidence.content_filter_guidance(),
        );
        let authority = authority(&model, self.clock.as_ref()).await?;
        let configuration =
            compile_codex_subscription_configuration(selected, &authority, &evidence)
                .map_err(responses_configuration)?;
        let route = super::gateway_reresolve::WindowedRoute {
            configured: configured(model, configuration, authority, self.request_gate.clone())?,
            admitted_until: evidence.catalog_expires_at(),
            binding: super::gateway_reresolve::RouteBinding {
                selection: evidence.credential_selection_epoch().to_string(),
                route: evidence.route_fingerprint().to_string(),
                tool_mode: codex_tool_mode(&evidence),
                guidance: evidence.content_filter_guidance().map(ToOwned::to_owned),
            },
            ports: super::gateway_reresolve::RoutePorts {
                retrieval: Arc::new(crate::responses_retrieval::CodexRetrievalPort::new(
                    retrieval,
                )),
                image_gen: Some(Arc::new(crate::responses_images::CodexImagePort::new(
                    images,
                ))),
            },
        };
        Ok(route)
    }
}

/// The tool mode a Codex catalog row names; `None` when it names none this
/// build recognizes.
#[cfg(feature = "codex")]
fn codex_tool_mode(
    evidence: &plakous_providers::openai::CodexModelResolutionEvidence,
) -> Option<super::NativeToolMode> {
    use plakous_providers::openai::CodexCatalogToolMode;
    evidence.tool_mode().map(|mode| match mode {
        CodexCatalogToolMode::Direct => super::NativeToolMode::Direct,
        CodexCatalogToolMode::CodeMode => super::NativeToolMode::CodeMode,
        CodexCatalogToolMode::CodeModeOnly => super::NativeToolMode::CodeModeOnly,
    })
}

/// Configures `selected`, the catalog-admitted SuperGrok subscription route
/// of [`gateway_route_selection`], for the gateway-held `account`: Responses
/// dispatch over the gateway, every catalog permit from `request_gate` and
/// each turn's inference permits from its own scope of it. A current
/// catalog another line of the login read and `share` keeps is adopted
/// without a catalog request, and a live read is offered back to `share`
/// (see [`CatalogShare`](super::catalog_share::CatalogShare)). Its
/// re-resolution reads the catalog again live and configures `selected`.
///
/// # Errors
/// Refuses a login whose gateway consent is not current, a login the
/// custodian does not hold Ready, a catalog that does not admit the model,
/// a behavior the route does not admit, and relay failures. A refused
/// adoption reads live instead.
#[cfg(feature = "grok")]
pub async fn grok_with_gateway(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
    share: &dyn super::catalog_share::CatalogShare<plakous_providers::xai::XaiCatalogSnapshot>,
) -> Result<GatewaySubscriptionRoute> {
    let route = grok_windowed_shared(
        gateway,
        clock.clone(),
        account,
        request_gate.clone(),
        selected,
        share,
    )
    .await?;
    let (gateway, owned_account, selected) =
        (gateway.clone(), account.to_owned(), selected.clone());
    let resolve: super::gateway_reresolve::Resolve = Box::new(move || {
        let (gateway, clock, account, gate, selected) = (
            gateway.clone(),
            clock.clone(),
            owned_account.clone(),
            request_gate.clone(),
            selected.clone(),
        );
        Box::pin(async move {
            // Past its window a route reads the catalog live.
            grok_windowed(&gateway, clock, &account, gate, &selected)
                .await
                .map_err(route_failure)
        })
    });
    Ok(super::gateway_reresolve::reresolution(NativeProvider::Xai, account, route, resolve).into())
}

/// One gateway resolution of the SuperGrok route `selected` with a live
/// catalog read, with its catalog window, the binding a fresh resolution
/// must keep, and its side-request ports.
#[cfg(feature = "grok")]
async fn grok_windowed(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
) -> Result<super::gateway_reresolve::WindowedRoute> {
    let (manager, _, _) = grok_manager(gateway, clock.clone(), account, &request_gate).await?;
    let resolved = manager
        .resolve_model_with_gateway(
            selected.route().requested_model().as_str(),
            &gateway.transport(),
            plakous_providers::xai::StandardXaiHttpConfig::default(),
        )
        .await?;
    grok_route(resolved, clock, request_gate, selected).await
}

/// As [`grok_windowed`], its catalog adopted from `share` where it can be
/// and a live read offered back.
#[cfg(feature = "grok")]
async fn grok_windowed_shared(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
    share: &dyn super::catalog_share::CatalogShare<plakous_providers::xai::XaiCatalogSnapshot>,
) -> Result<super::gateway_reresolve::WindowedRoute> {
    let (manager, slot, facts) =
        grok_manager(gateway, clock.clone(), account, &request_gate).await?;
    super::catalog_share::read_grok_catalog(
        &manager,
        gateway.custodian().as_ref(),
        &slot,
        &facts,
        Some(share),
        clock.now(),
    )
    .await?;
    let resolved = manager
        .resolve_admitted_model_with_gateway(
            selected.route().requested_model().as_str(),
            &gateway.transport(),
            plakous_providers::xai::StandardXaiHttpConfig::default(),
        )
        .await?;
    grok_route(resolved, clock, request_gate, selected).await
}

/// The custodied SuperGrok login of `account` under `request_gate`, no
/// catalog read yet, with the slot and the facts that showed current
/// consent.
#[cfg(feature = "grok")]
async fn grok_manager(
    gateway: &GatewayCustody,
    clock: Arc<dyn Clock>,
    account: &str,
    request_gate: &Arc<TurnScopedSubscriptionRequestGate>,
) -> Result<(
    plakous_providers::xai::XaiNativeAuthManager,
    CustodySlot,
    AccountFacts,
)> {
    use plakous_providers::xai::{
        XaiCompatibilityAcceptance, XaiNativeAuthManager, XaiSubscriptionIntegrationProfile,
    };
    let profile = XaiSubscriptionIntegrationProfile;
    let (slot, accepted_at, facts) = accepted(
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
    let manager = XaiNativeAuthManager::gateway_custodied(
        gateway.custodian().clone(),
        slot.clone(),
        &gateway.transport(),
        acceptance,
        clock,
    )
    .await?
    .with_subscription_request_gate(request_gate.clone())?;
    Ok((manager, slot, facts))
}

/// The windowed route of one SuperGrok resolution of `selected`.
#[cfg(feature = "grok")]
async fn grok_route(
    (model, evidence, retrieval, images): (
        Arc<dyn LanguageModel>,
        plakous_providers::xai::XaiModelResolutionEvidence,
        plakous_providers::xai::XaiRetrieval,
        plakous_providers::xai::XaiImages,
    ),
    clock: Arc<dyn Clock>,
    request_gate: Arc<TurnScopedSubscriptionRequestGate>,
    selected: &SelectedProviderConfiguration,
) -> Result<super::gateway_reresolve::WindowedRoute> {
    let authority = authority(&model, clock.as_ref()).await?;
    let configuration = plakous_providers::xai::compile_supergrok_subscription_configuration(
        selected, &authority, &evidence,
    )
    .map_err(responses_configuration)?;
    let route = super::gateway_reresolve::WindowedRoute {
        configured: configured(model, configuration, authority, request_gate)?,
        admitted_until: evidence.catalog_expires_at(),
        binding: super::gateway_reresolve::RouteBinding {
            selection: evidence.credential_selection_epoch().to_owned(),
            route: evidence.route_fingerprint().to_owned(),
            tool_mode: None,
            guidance: None,
        },
        ports: super::gateway_reresolve::RoutePorts {
            retrieval: Arc::new(crate::responses_retrieval::XaiRetrievalPort::new(retrieval)),
            image_gen: Some(Arc::new(crate::responses_images::XaiImagePort::new(images))),
        },
    };
    Ok(route)
}
