pub use plakous_providers::openrouter::OPENROUTER_CHAT_REVIEW_DUE_AT;
use std::fmt;
use std::sync::Arc;

use plakous_model::{
    CapacityCertificate, CapacityRule, ConfiguredLanguageModel, ContextContract,
    ContextEvidenceSource, CountCertificateKind, Digest, DigestDomain, EvidenceFreshness,
    IntegrationClass, MeasurementCertificate, ProtocolId, ProviderBehaviorConfiguration,
    RuntimeModelAuthority, SelectedProviderConfiguration, Timestamp,
};
use plakous_providers::exchange::family::Client;
#[cfg(not(target_arch = "wasm32"))]
use plakous_providers::transport::Limits;

pub use crate::openrouter_retrieval::OpenRouterRetrievalPort;
pub use plakous_providers::openrouter::OPENROUTER_HOSTED_RETRIEVAL;
pub use plakous_providers::openrouter::OpenRouterRetrieval;
pub use plakous_providers::openrouter::{
    ApiKey, OPENROUTER_CHAT_PROTOCOL_ID, OPENROUTER_MESSAGES_PROTOCOL_ID,
    OPENROUTER_RESPONSES_PROTOCOL_ID, OpenRouterApiKeySelection, OpenRouterAuthError,
    OpenRouterChatBuildError, OpenRouterChatDiscoveryConfig, OpenRouterChatDiscoveryError,
    OpenRouterChatEndpointCandidate, OpenRouterChatModelEvidence, OpenRouterChatProfile,
    OpenRouterChatReasoningAlias, OpenRouterChatReasoningReplay, OpenRouterCredentialBinding,
    OpenRouterCredentialPurpose, OpenRouterCredentialRequest, OpenRouterKeyGeneration,
    OpenRouterKeySource, OpenRouterKeyUsage, OpenRouterKeyUsageError, OpenRouterMessagesBuildError,
    OpenRouterReasoningFacts, OpenRouterResponsesBuildError, OpenRouterRetentionPolicy,
    OpenRouterRouteError, OpenRouterToolChoiceModes, StaticOpenRouterKeySource,
    decode_openrouter_key_usage, static_openrouter_api_key_source,
    static_openrouter_api_key_source_with_generation_binding,
};

/// A bounded OpenRouter Chat connection owning one exact route and HTTP client.
///
/// `Debug` never exposes the credential source or API key.
pub struct OpenRouterChatClient {
    route: plakous_providers::openrouter::OpenRouterChatRoute,
    client: Client,
}

impl OpenRouterChatClient {
    /// Creates the exact production Chat route and a bounded WebPKI client.
    ///
    /// # Errors
    ///
    /// Returns a safe connection error when the credential binding or reviewed
    /// transport configuration is invalid.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect(
        key_source: Arc<OpenRouterKeySource>,
    ) -> Result<Self, OpenRouterChatConnectionError> {
        Self::connect_inner(&crate::custody::Custody::local(), key_source, None)
    }

    /// Creates the exact production route with explicit retention restrictions.
    ///
    /// # Errors
    ///
    /// Returns a safe connection error when the route or transport is invalid.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect_with_retention(
        key_source: Arc<OpenRouterKeySource>,
        retention: OpenRouterRetentionPolicy,
    ) -> Result<Self, OpenRouterChatConnectionError> {
        Self::connect_inner(
            &crate::custody::Custody::local(),
            key_source,
            Some(retention),
        )
    }

    /// Connects the production OpenRouter route for discovery and all three
    /// model families through the host's v3 credential gateway.
    ///
    /// # Errors
    /// Returns an error when the route or gateway transport is invalid.
    #[cfg(target_arch = "wasm32")]
    pub fn connect_gateway(
        gateway: &crate::gateway::GatewayCustody,
        clock: Arc<dyn plakous_model::Clock>,
        key_source: Arc<OpenRouterKeySource>,
        retention: OpenRouterRetentionPolicy,
    ) -> Result<Self, OpenRouterChatConnectionError> {
        let route = plakous_providers::openrouter::OpenRouterChatRoute::new_with_retention(
            key_source, retention,
        )?
        .with_clock(clock);
        let client = plakous_providers::openrouter::OpenRouterChatRoute::gateway_client(
            &gateway.transport(),
        )
        .ok_or(OpenRouterChatConnectionError::HttpClientConfiguration)?;
        Ok(Self { route, client })
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn connect_inner(
        custody: &crate::custody::Custody,
        key_source: Arc<OpenRouterKeySource>,
        retention: Option<OpenRouterRetentionPolicy>,
    ) -> Result<Self, OpenRouterChatConnectionError> {
        let route = match retention {
            Some(policy) => plakous_providers::openrouter::OpenRouterChatRoute::new_with_retention(
                key_source, policy,
            )?,
            None => plakous_providers::openrouter::OpenRouterChatRoute::new(key_source)?,
        };
        // OpenRouter's public gateway is qualified over one explicit
        // HTTP/1.1 transport profile. The request is never replayed as a
        // fallback across protocol versions after possible transmission.
        let client = custody.transport().client(
            Client::new_http1(Limits::for_streaming_inference())
                .map_err(|_| OpenRouterChatConnectionError::HttpClientConfiguration)?,
        );
        Ok(Self { route, client })
    }

    /// Attaches a passive, explicitly supplied exchange observer.
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn with_exchange_observer(
        mut self,
        observer: Option<Arc<dyn crate::exchange_observation::ExchangeObserver>>,
    ) -> Self {
        self.client = self.client.with_observer(observer);
        self
    }

    /// Enables Plak's fixed truthful attribution headers.
    ///
    /// Plak-product-only: another embedder must not attribute its traffic to Plak.
    ///
    /// # Errors
    ///
    /// Returns a route error if the rebuilt exact identity is invalid.
    pub fn with_plak_attribution(mut self) -> Result<Self, OpenRouterChatConnectionError> {
        self.route = self.route.with_plak_attribution()?;
        Ok(self)
    }

    /// Lists authenticated catalog identifiers without inferring capabilities or admission.
    ///
    /// # Errors
    ///
    /// Returns a typed error for authentication, transport, bounds, or malformed catalog data.
    pub async fn list_models(&self) -> Result<Vec<String>, OpenRouterChatDiscoveryError> {
        self.route
            .list_models(&self.client, OpenRouterChatDiscoveryConfig::default())
            .await
    }

    /// Authenticates and discovers exactly one literal model using bounded defaults.
    ///
    /// # Errors
    ///
    /// Returns a typed discovery error for invalid input, authentication,
    /// transport, resource-limit, or catalog-evidence failures.
    pub async fn discover_exact(
        &self,
        literal: &str,
    ) -> Result<OpenRouterChatModelEvidence, OpenRouterChatDiscoveryError> {
        self.discover_exact_with_config(literal, OpenRouterChatDiscoveryConfig::default())
            .await
    }

    /// Authenticates and discovers one literal model with explicit operation bounds.
    ///
    /// # Errors
    ///
    /// Returns a typed discovery error for invalid policy, input,
    /// authentication, transport, resource-limit, or evidence failures.
    pub async fn discover_exact_with_config(
        &self,
        literal: &str,
        config: OpenRouterChatDiscoveryConfig,
    ) -> Result<OpenRouterChatModelEvidence, OpenRouterChatDiscoveryError> {
        self.route
            .discover_chat_model(&self.client, literal, config)
            .await
    }

    /// Reads this inference key's own allowance with one authenticated
    /// `GET /api/v1/key`.
    ///
    /// This is an on-demand control-plane read for the Usage surface. It is
    /// never issued on the turn path, never dispatches inference, and never
    /// requests the management-key Credits endpoint.
    ///
    /// # Errors
    ///
    /// Returns a typed key-usage error for authentication, transport,
    /// status, media-type, or bounded-body failures.
    pub async fn key_usage(&self) -> Result<OpenRouterKeyUsage, OpenRouterKeyUsageError> {
        self.route.key_usage(&self.client).await
    }

    /// Binds a caller-owned conservative context envelope to this exact route.
    ///
    /// `reported_context_window` is the discovered model `context_length`:
    /// the total window the product meters against. `maximum_projected_input`
    /// is the Plak/product operating bound admitted under it, not a provider
    /// context guarantee. Authenticated discovery separately constrains both
    /// when the configured model is constructed.
    ///
    /// # Errors
    ///
    /// Returns a typed construction error when the bound or hidden route
    /// authority cannot form an exact Custom context contract.
    pub fn custom_context_contract(
        &self,
        reported_context_window: u64,
        maximum_projected_input: u64,
    ) -> Result<ContextContract, OpenRouterChatBuildError> {
        self.custom_context_contract_for(
            reported_context_window,
            maximum_projected_input,
            "chat-completions-family",
            "openrouter-chat-custom-accounting-v1",
            "openrouter-chat-canonical-v1",
            "openrouter-chat-output-reservation-v1",
            "plakous-facade-openrouter-chat-wire-bound",
            "complete-lowered-chat-body-utf8-byte-upper-bound",
        )
    }

    /// Binds a caller-owned Responses-family context envelope to this route.
    ///
    /// # Errors
    ///
    /// Returns a typed construction error when the bound or hidden route
    /// authority cannot form an exact Custom context contract.
    pub fn custom_responses_context_contract(
        &self,
        reported_context_window: u64,
        maximum_projected_input: u64,
    ) -> Result<ContextContract, OpenRouterChatBuildError> {
        self.custom_context_contract_for(
            reported_context_window,
            maximum_projected_input,
            "responses-family",
            "responses-wire-bytes-openrouter-v1",
            "responses-canonical-openrouter-v1",
            "openrouter-responses-output-reservation-v1",
            "plakous-facade-openrouter-responses-wire-bound",
            "complete-lowered-responses-body-utf8-byte-upper-bound",
        )
    }

    /// Binds a caller-owned Messages-family context envelope to this route.
    ///
    /// # Errors
    ///
    /// Returns an error when the caller's bound is zero or the exact
    /// Custom context authority cannot be constructed.
    pub fn custom_messages_context_contract(
        &self,
        reported_context_window: u64,
        maximum_projected_input: u64,
    ) -> Result<ContextContract, OpenRouterChatBuildError> {
        self.custom_context_contract_for(
            reported_context_window,
            maximum_projected_input,
            "messages-family",
            "openrouter-messages-wire-v1",
            "openrouter-messages-canonical-v2",
            "openrouter-messages-output-reservation-v1",
            "plakous-facade-openrouter-messages-wire-bound",
            "complete-lowered-messages-body-utf8-byte-upper-bound",
        )
    }

    fn custom_context_contract_for(
        &self,
        reported_context_window: u64,
        maximum_projected_input: u64,
        protocol_family: &'static str,
        accounting_revision: &'static str,
        projection_revision: &'static str,
        reservation_revision: &'static str,
        certificate_id: &'static str,
        measurement: &'static str,
    ) -> Result<ContextContract, OpenRouterChatBuildError> {
        if maximum_projected_input == 0 || maximum_projected_input > reported_context_window {
            return Err(OpenRouterChatBuildError::ContextExceedsDiscovery);
        }
        let identity = self.route.identity();
        let authority = RuntimeModelAuthority::authority_class_for(
            identity.account_binding(),
            identity.credential_authority_binding(),
        )?;
        let declaration = Digest::sha256(
            DigestDomain::ProviderSemanticEvidence,
            1,
            &[
                b"plakous-facade/openrouter-custom-context-v2",
                identity.fingerprint().as_bytes(),
                protocol_family.as_bytes(),
                &reported_context_window.to_be_bytes(),
                &maximum_projected_input.to_be_bytes(),
            ],
        )?;
        let freshness = EvidenceFreshness::new(Timestamp::new(1, 0)?, None)?;
        let revision = "plakous-facade-openrouter-custom-context-v2";
        let capacity = CapacityCertificate::custom_envelope(
            "plakous-facade-openrouter-custom-capacity",
            revision,
            CapacityRule::ProviderReservedInput {
                reported_context_window: Some(reported_context_window),
                maximum_projected_input,
                auto_compact_input: None,
            },
            authority,
            freshness,
            declaration,
            revision,
        )?;
        let measurement = MeasurementCertificate::new(
            certificate_id,
            revision,
            measurement,
            revision,
            ContextEvidenceSource::CallerDeclaration,
            CountCertificateKind::CustomEnvelopeUpperBound { declaration },
            Some(authority),
            freshness,
        )?;
        Ok(ContextContract::new(
            ProtocolId::new(protocol_family)?,
            accounting_revision,
            projection_revision,
            reservation_revision,
            capacity,
            vec![measurement],
        )?)
    }

    /// Constructs a GatewayManaged Custom model from exact authenticated evidence.
    ///
    /// # Errors
    ///
    /// Returns a build error when evidence is stale or mismatched, or when the
    /// selected configuration cannot be sealed exactly.
    pub fn configured_gateway_managed(
        &self,
        evidence: OpenRouterChatModelEvidence,
        context_contract: ContextContract,
        selected: SelectedProviderConfiguration,
    ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
        plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed(
            self.route.clone(),
            evidence,
            context_contract,
            selected,
            self.inference_client("openrouter.chat"),
        )
    }

    /// Constructs a GatewayManaged Custom model from complete behavior.
    ///
    /// The facade delegates exact route selection to the provider that owns
    /// the hidden route identity.
    ///
    /// # Errors
    ///
    /// Returns a build error when discovery evidence or the complete
    /// behavior cannot be sealed against the exact hidden route.
    pub fn configured_gateway_managed_behavior(
        &self,
        evidence: OpenRouterChatModelEvidence,
        context_contract: ContextContract,
        behavior: ProviderBehaviorConfiguration,
    ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
        plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed_behavior(
            self.route.clone(),
            evidence,
            context_contract,
            behavior,
            self.inference_client("openrouter.chat"),
        )
    }

    /// Constructs a GatewayManaged Custom Responses model from complete behavior.
    ///
    /// # Errors
    ///
    /// Returns a typed error when discovery, the Responses-family context
    /// contract, or complete provider behavior cannot be sealed exactly.
    pub fn configured_responses_gateway_managed_behavior(
        &self,
        evidence: OpenRouterChatModelEvidence,
        context_contract: ContextContract,
        behavior: ProviderBehaviorConfiguration,
    ) -> Result<ConfiguredLanguageModel, OpenRouterResponsesBuildError> {
        plakous_providers::openrouter::OpenRouterResponsesLanguageModel::configured_gateway_managed_behavior(
            self.route.clone(),
            evidence,
            context_contract,
            behavior,
            self.inference_client("openrouter.responses"),
        )
    }

    /// Constructs a GatewayManaged Custom Messages model from complete behavior.
    ///
    /// # Errors
    ///
    /// Returns an error when evidence, context, behavior, route, or
    /// credential authority cannot form one exact Messages target.
    pub fn configured_messages_gateway_managed_behavior(
        &self,
        evidence: OpenRouterChatModelEvidence,
        context_contract: ContextContract,
        behavior: ProviderBehaviorConfiguration,
    ) -> Result<ConfiguredLanguageModel, OpenRouterMessagesBuildError> {
        plakous_providers::openrouter::OpenRouterMessagesLanguageModel::configured_gateway_managed_behavior(
            self.route.clone(),
            evidence,
            context_contract,
            behavior,
            self.inference_client("openrouter.messages"),
        )
    }

    /// Constructs a GatewayManaged Custom model with explicit Chat behavior.
    ///
    /// # Errors
    ///
    /// Returns a build error when evidence, profile, or selected configuration
    /// cannot be validated and sealed exactly.
    pub fn configured_gateway_managed_with_profile(
        &self,
        evidence: OpenRouterChatModelEvidence,
        context_contract: ContextContract,
        profile: OpenRouterChatProfile,
        selected: SelectedProviderConfiguration,
    ) -> Result<ConfiguredLanguageModel, OpenRouterChatBuildError> {
        plakous_providers::openrouter::OpenRouterChatLanguageModel::configured_gateway_managed_with_profile(
            self.route.clone(),
            evidence,
            context_contract,
            profile,
            selected,
            self.inference_client("openrouter.chat"),
        )
    }

    /// Binds hosted web search side requests to this route and the
    /// session's discovered model, on the same key and client.
    ///
    /// # Errors
    ///
    /// Returns a build error when the evidence is stale or foreign to this
    /// route, or the credential has no current generation.
    pub fn retrieval(
        &self,
        evidence: OpenRouterChatModelEvidence,
    ) -> Result<OpenRouterRetrieval, OpenRouterChatBuildError> {
        OpenRouterRetrieval::new(
            self.route.clone(),
            evidence,
            self.inference_client("openrouter.chat"),
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn inference_client(&self, route: &'static str) -> Client {
        let identity = self.route.identity();
        self.client.pooled().with_credential_scope(
            route,
            identity.account_binding().bytes(),
            identity.credential_authority_binding().bytes(),
        )
    }

    #[cfg(target_arch = "wasm32")]
    fn inference_client(&self, _route: &'static str) -> Client {
        self.client.clone()
    }

    /// Returns the immutable integration class of every model built by this lane.
    #[must_use]
    pub const fn integration_class(&self) -> IntegrationClass {
        IntegrationClass::Custom
    }
}

impl fmt::Debug for OpenRouterChatClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenRouterChatClient")
            .field("route", &self.route)
            .field("client", &"<bounded client>")
            .finish()
    }
}

/// Safe construction failure for the facade-owned connection.
#[derive(Debug)]
#[non_exhaustive]
pub enum OpenRouterChatConnectionError {
    /// The exact route or credential binding was invalid.
    Route(OpenRouterRouteError),
    /// The facade's reviewed HTTP bounds could not be constructed.
    HttpClientConfiguration,
}

impl fmt::Display for OpenRouterChatConnectionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Route(error) => error.fmt(formatter),
            Self::HttpClientConfiguration => {
                formatter.write_str("OpenRouter HTTP client configuration is invalid")
            }
        }
    }
}

impl std::error::Error for OpenRouterChatConnectionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Route(error) => Some(error),
            Self::HttpClientConfiguration => None,
        }
    }
}

impl From<OpenRouterRouteError> for OpenRouterChatConnectionError {
    fn from(error: OpenRouterRouteError) -> Self {
        Self::Route(error)
    }
}
