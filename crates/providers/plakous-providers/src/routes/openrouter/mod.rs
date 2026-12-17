//! `OpenRouter`: three registry rows (Chat Completions, Responses and
//! Messages) over one key on the exact `https://openrouter.ai` origin. The
//! rows share authenticated discovery ([`crate::registry::openrouter`]), the
//! gateway router's `provider` restrictions and the disabled
//! `context-compression` plugin as body extensions, Plak's attribution
//! headers, and hosted web search as an isolated Chat side request.

mod identity;
mod key;
mod retrieval;
mod usage;

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, CapacityRule, ConfiguredLanguageModel,
    ContextContract, ContextEvidenceClass, CredentialSelectionId, FactProvenance, FactSource,
    FeatureSupport, ModelAdapterProfileId, ModelFamilyId, ModelId, ModelImplementationIdentity,
    NamespaceId, ProtocolId, ProviderAuthorityClassId, ProviderBehaviorConfiguration,
    ProviderProfileRevisionId, ProviderRouteSelection, ResolvedModelDescriptor,
    RuntimeModelAuthority, SelectedProviderConfiguration, Support, Timestamp, ToolChoice,
};
use serde_json::{Map, Value, json};

use crate::codec::LowerError;
pub use crate::codec::side::{RetrievalRequest, Retrieved, SideError, SideErrorKind};
use crate::dispatch::Client;
use crate::registry::catalog::CatalogError;
use crate::registry::openrouter::{
    Endpoint, ModelEvidence, OPENROUTER_CATALOG_PINS, OPENROUTER_KEY_PIN, OPENROUTER_ORIGIN,
    ReasoningFacts, ToolChoiceModes,
};
use crate::registry::pins::{PinPath, PinQuery, UpstreamPin};
use crate::registry::{
    Api, AuthSpec, ChatCompat, Compat, HeaderList, MessagesCompat, RecordSpec, RequestCx,
    RouteHooks, RouteSpec,
};
use crate::seam::{ConnectError, ConnectOptions, ConnectRequest, connect_ready};
use crate::transport::RouteTransport;
pub use key::{
    ApiKey, KeyCustodian, OpenRouterApiKeySelection, OpenRouterAuthError,
    OpenRouterCredentialBinding, OpenRouterCredentialPurpose, OpenRouterCredentialRequest,
    OpenRouterKeyGeneration, OpenRouterKeySource, OpenRouterRetentionPolicy, OpenRouterRoute,
    OpenRouterRouteError, OpenRouterRouteIdentity, StaticOpenRouterKeySource,
    static_openrouter_api_key_source, static_openrouter_api_key_source_with_generation_binding,
};
pub use retrieval::OpenRouterRetrieval;
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub use usage::key_usage_probe;
pub use usage::{
    OpenRouterKeyUsage, OpenRouterKeyUsageError, decode_openrouter_key_usage, key_usage,
};

/// Persisted Chat Completions protocol id.
pub const OPENROUTER_CHAT_PROTOCOL_ID: &str = "openrouter.chat-completions.v1";
/// Persisted Responses protocol id.
pub const OPENROUTER_RESPONSES_PROTOCOL_ID: &str = "openrouter.responses.v1";
/// Persisted Messages protocol id.
pub const OPENROUTER_MESSAGES_PROTOCOL_ID: &str = "openrouter.messages.v1";
/// Chat Completions path.
pub const OPENROUTER_CHAT_COMPLETIONS_PATH: &str = "/api/v1/chat/completions";
/// Responses path.
pub const OPENROUTER_RESPONSES_PATH: &str = "/api/v1/responses";
/// Messages path.
pub const OPENROUTER_MESSAGES_PATH: &str = "/api/v1/messages";
/// The Chat Completions context family.
pub const CHAT_COMPLETIONS_FAMILY_ID: &str = "chat-completions-family";
/// The Responses context family.
pub const RESPONSES_FAMILY_ID: &str = "responses-family";
/// The Messages context family.
pub const MESSAGES_FAMILY_ID: &str = "messages-family";
const REVIEWED_AT: u64 = 1_794_700_800;
/// When the reviewed facts are due for re-review. It drives only notes and
/// the publish floor; the route never refuses on the calendar.
pub const OPENROUTER_CHAT_REVIEW_DUE_AT: u64 = REVIEWED_AT + 90 * 86_400;
/// How long one discovery admits models.
const EVIDENCE_MAX_AGE: u64 = 86_400;

/// The key's credential header.
pub const OPENROUTER_CREDENTIAL_HEADERS: &[&str] = &["authorization"];

const fn post(path: &'static str) -> UpstreamPin {
    UpstreamPin {
        origin: OPENROUTER_ORIGIN,
        method: "POST",
        path: PinPath::Exact(path),
        query: PinQuery::None,
        credential_headers: OPENROUTER_CREDENTIAL_HEADERS,
        pool_inference: false,
    }
    .pooled()
}

/// Chat, Messages, Responses, the catalog, each model's endpoint list and
/// the key read: every URL an `OpenRouter` key may reach.
pub const OPENROUTER_UPSTREAM_PINS: &[UpstreamPin] = &[
    post(OPENROUTER_CHAT_COMPLETIONS_PATH),
    post(OPENROUTER_MESSAGES_PATH),
    post(OPENROUTER_RESPONSES_PATH),
    OPENROUTER_CATALOG_PINS[0],
    OPENROUTER_CATALOG_PINS[1],
    OPENROUTER_KEY_PIN,
];

pub use super::openrouter_support::OPENROUTER_HOSTED_RETRIEVAL;

const IMAGE_MAXIMUM: Option<u64> = Some(plakous_model::CONSERVATIVE_IMAGE_MAX_TOKENS);

const fn row(
    route: &'static str,
    protocol: &'static str,
    api: Api,
    path: &'static str,
    compat: Compat,
    record: RecordSpec,
) -> RouteSpec {
    RouteSpec {
        route,
        protocol,
        account_kind: "openrouter",
        api,
        origin: OPENROUTER_ORIGIN,
        path,
        auth: AuthSpec::ApiKey {
            header: crate::auth::custody::KeyHeaderForm::Bearer,
        },
        pins: OPENROUTER_UPSTREAM_PINS,
        compat,
        hooks: RouteHooks {
            headers,
            ..RouteHooks::NONE
        },
        record,
        review_due_unix: OPENROUTER_CHAT_REVIEW_DUE_AT,
    }
}

const CHAT_RECORD: RecordSpec = RecordSpec {
    family: CHAT_COMPLETIONS_FAMILY_ID,
    lowering_revision: "openrouter-chat-lowering-v3",
    projection_revision: "openrouter-chat-canonical-v1",
    accounting_revision: "openrouter-chat-custom-accounting-v1",
    wire_domain: b"plakous-openrouter/chat-wire-v1",
    output_field: "max_tokens",
    image_maximum: IMAGE_MAXIMUM,
    missing_measurement: None,
};

/// Chat Completions.
pub static CHAT: RouteSpec = row(
    "openrouter.chat",
    OPENROUTER_CHAT_PROTOCOL_ID,
    Api::Chat,
    OPENROUTER_CHAT_COMPLETIONS_PATH,
    Compat::Chat(crate::codec::chat::compat::OPENROUTER),
    CHAT_RECORD,
);

/// Chat Completions for a model that reasons by default but may stop:
/// a request without reasoning says `reasoning: {enabled: false}`.
pub static CHAT_REASONING_OFF: RouteSpec = row(
    "openrouter.chat.reasoning-off",
    OPENROUTER_CHAT_PROTOCOL_ID,
    Api::Chat,
    OPENROUTER_CHAT_COMPLETIONS_PATH,
    Compat::Chat(ChatCompat {
        disabled_reasoning_enabled_false: true,
        ..crate::codec::chat::compat::OPENROUTER
    }),
    CHAT_RECORD,
);

/// Responses.
pub static RESPONSES: RouteSpec = row(
    "openrouter.responses",
    OPENROUTER_RESPONSES_PROTOCOL_ID,
    Api::Responses,
    OPENROUTER_RESPONSES_PATH,
    Compat::Responses(crate::codec::responses::compat::OPENROUTER),
    RecordSpec {
        family: RESPONSES_FAMILY_ID,
        lowering_revision: "plakous-openrouter-responses-adapter-v2",
        projection_revision: "responses-canonical-openrouter-v1",
        accounting_revision: "responses-wire-bytes-openrouter-v1",
        wire_domain: b"plakous-openrouter/responses-wire-v1",
        output_field: "max_output_tokens",
        image_maximum: IMAGE_MAXIMUM,
        missing_measurement: None,
    },
);

/// Messages.
pub static MESSAGES: RouteSpec = row(
    "openrouter.messages",
    OPENROUTER_MESSAGES_PROTOCOL_ID,
    Api::Messages,
    OPENROUTER_MESSAGES_PATH,
    Compat::Messages(MessagesCompat {
        prompt_cache: true,
        top_level_prompt_cache: false,
        prompt_cache_ttl: None,
        omit_disabled_thinking: false,
        strict_thinking_replay: false,
        thinking_display: None,
        system_prefixes: &[],
        metadata_user_id: false,
        context_management: false,
        diagnostics: false,
        output_cap_from_model_default: false,
    }),
    RecordSpec {
        family: MESSAGES_FAMILY_ID,
        lowering_revision: "openrouter-messages-lowering-v1",
        projection_revision: "openrouter-messages-canonical-v2",
        accounting_revision: "openrouter-messages-wire-v1",
        wire_domain: b"plakous-openrouter/messages-wire-v1",
        output_field: "max_tokens",
        image_maximum: IMAGE_MAXIMUM,
        missing_measurement: None,
    },
);

/// Inference headers: the media types, the key, then Responses metadata,
/// Plak's attribution when the route carries it, then Chat metadata.
fn headers(cx: &RequestCx<'_>, list: &mut HeaderList) -> Result<(), LowerError> {
    let spec = cx.spec;
    list.push(spec, "accept", "text/event-stream")?;
    list.push(spec, "content-type", "application/json")?;
    list.credentials_here();
    if spec.api == Api::Responses {
        list.push(spec, "x-openrouter-metadata", "enabled")?;
    }
    if cx.wire_identity.contains_key(key::ATTRIBUTION) {
        attribution(spec, list)?;
    }
    if spec.api == Api::Chat {
        list.push(spec, "x-openrouter-metadata", "enabled")?;
    }
    Ok(())
}

fn attribution(spec: &RouteSpec, list: &mut HeaderList) -> Result<(), LowerError> {
    list.push(spec, "http-referer", "https://github.com/N0xMare/plak")?;
    list.push(spec, "x-openrouter-title", "Plak")?;
    list.push(spec, "x-openrouter-categories", "cli-agent")
}

/// Provider-owned Chat reasoning-detail replay.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpenRouterChatReasoningReplay {
    /// Visible reasoning text only.
    #[default]
    VisibleOnly,
    /// Opaque reasoning details, exactly.
    ExactDetails,
}

/// Which Chat delta field carries reasoning.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OpenRouterChatReasoningAlias {
    /// `reasoning`.
    Reasoning,
    /// `reasoning_content`.
    ReasoningContent,
    /// The first spelling seen binds the stream.
    #[default]
    BindFirst,
}

/// Chat behavior choices. The registry carries the default profile only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenRouterChatProfile {
    /// Reasoning-detail replay.
    pub reasoning_replay: OpenRouterChatReasoningReplay,
    /// Reasoning field.
    pub reasoning_alias: OpenRouterChatReasoningAlias,
}

/// Discovery bounds; discovery uses the catalog's own bounded budget.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OpenRouterChatDiscoveryConfig;

/// One endpoint serving a discovered model.
pub type OpenRouterChatEndpointCandidate = Endpoint;
/// The `tool_choice` modes an endpoint honors.
pub type OpenRouterToolChoiceModes = ToolChoiceModes;
/// The model-level reasoning facts.
pub type OpenRouterReasoningFacts = ReasoningFacts;
/// Discovery failed.
pub type OpenRouterChatDiscoveryError = CatalogError;

/// What one authenticated discovery proved about one literal, bound to the
/// route that read it and fresh for [`EVIDENCE_MAX_AGE`].
#[derive(Clone, Debug)]
pub struct OpenRouterChatModelEvidence {
    evidence: ModelEvidence,
    model: ModelId,
    route: String,
    observed_at: Timestamp,
    expires_at: Timestamp,
}

impl OpenRouterChatModelEvidence {
    /// The literal model.
    #[must_use]
    pub const fn model(&self) -> &ModelId {
        &self.model
    }

    /// The catalog context window.
    #[must_use]
    pub const fn context_length(&self) -> u64 {
        self.evidence.context_length
    }

    /// The model-level reasoning facts.
    #[must_use]
    pub const fn reasoning(&self) -> Option<&ReasoningFacts> {
        self.evidence.reasoning.as_ref()
    }

    /// The unambiguous endpoints.
    #[must_use]
    pub fn endpoints(&self) -> &[Endpoint] {
        &self.evidence.endpoints
    }

    /// When the evidence stops admitting models.
    #[must_use]
    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }

    /// Whether an endpoint serves the agent's complete tool request on `protocol`.
    ///
    /// # Errors
    /// Refuses a protocol that is not an `OpenRouter` wire.
    pub fn gateway_admits(
        &self,
        protocol: &str,
        reasoning: bool,
    ) -> Result<bool, OpenRouterBuildError> {
        Ok(self.evidence.admits(api(protocol)?, reasoning))
    }

    /// The output reservation on `protocol`.
    ///
    /// # Errors
    /// Refuses an unknown protocol or an unprovable bound.
    pub fn gateway_output_bound(
        &self,
        protocol: &str,
        reasoning: bool,
    ) -> Result<NonZeroU32, OpenRouterBuildError> {
        (self.evidence.output_bound(api(protocol)?, reasoning))
            .ok_or(OpenRouterBuildError::InvalidDiscoveryEvidence)
    }

    /// The largest input every eligible endpoint on `protocol` accepts.
    ///
    /// # Errors
    /// Refuses an unknown protocol or a bound no endpoint proves.
    pub fn gateway_maximum_projected_input(
        &self,
        protocol: &str,
        reasoning: bool,
        output: NonZeroU32,
    ) -> Result<u64, OpenRouterBuildError> {
        let input = self
            .evidence
            .maximum_projected_input(api(protocol)?, reasoning, output);
        input.map_err(OpenRouterBuildError::Admission)
    }

    fn validates(&self, route: &OpenRouterRouteIdentity, now: Timestamp) -> bool {
        self.route == route.fingerprint() && self.observed_at <= now && now < self.expires_at
    }
}

fn api(protocol: &str) -> Result<Api, OpenRouterBuildError> {
    match protocol {
        OPENROUTER_CHAT_PROTOCOL_ID => Ok(Api::Chat),
        OPENROUTER_RESPONSES_PROTOCOL_ID => Ok(Api::Responses),
        OPENROUTER_MESSAGES_PROTOCOL_ID => Ok(Api::Messages),
        _ => Err(OpenRouterBuildError::UnknownProtocol),
    }
}

async fn catalog_fields(
    route: &OpenRouterRoute,
) -> Result<crate::auth::custody::CredentialFields, CatalogError> {
    let fields = route.fields(OpenRouterCredentialPurpose::Catalog).await;
    fields.map_err(|_| CatalogError::Credential)
}

/// The catalog and key-read client that sends through `transport`'s gateway.
#[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
#[must_use]
pub fn gateway_client(transport: &RouteTransport) -> Option<Client> {
    Client::relayed_route(
        transport,
        crate::transport::Limits::for_streaming_inference(),
    )
}

/// Lists the catalog's literals with one authenticated GET.
///
/// # Errors
/// The credential, lookup or parse failure.
pub async fn list_models(
    route: &OpenRouterRoute,
    client: &Client,
) -> Result<Vec<String>, CatalogError> {
    crate::registry::openrouter::list_models(client, catalog_fields(route).await?).await
}

/// Discovers one exact literal under `route`'s key.
///
/// # Errors
/// The credential, lookup, parse, absent or ambiguous failure.
pub async fn discover(
    route: &OpenRouterRoute,
    client: &Client,
    literal: &str,
) -> Result<OpenRouterChatModelEvidence, CatalogError> {
    let fields = catalog_fields(route).await?;
    let evidence = crate::registry::openrouter::discover(client, fields, literal).await?;
    let model = ModelId::new(literal).map_err(|_| CatalogError::InvalidLiteral)?;
    let observed_at = route.clock.now();
    let expires_at = observed_at
        .seconds()
        .checked_add(EVIDENCE_MAX_AGE)
        .and_then(|seconds| Timestamp::new(seconds, observed_at.nanoseconds()).ok())
        .ok_or(CatalogError::Request)?;
    Ok(OpenRouterChatModelEvidence {
        evidence,
        model,
        route: route.identity().fingerprint().to_owned(),
        observed_at,
        expires_at,
    })
}

/// One wire's persisted descriptor and selection names.
struct Names {
    spec: &'static RouteSpec,
    family: &'static str,
    profile: &'static str,
    integration: &'static str,
    implementation: &'static str,
    provenance: &'static str,
}

impl Names {
    fn of(api: Api, reasoning_off: bool) -> Self {
        match api {
            Api::Chat => Self {
                spec: if reasoning_off {
                    &CHAT_REASONING_OFF
                } else {
                    &CHAT
                },
                family: "openrouter.dynamic-chat",
                profile: "openrouter.chat.dynamic-v1",
                integration: "openrouter-chat-integration-v1",
                implementation: "plakous.openrouter.chat",
                provenance: "caller.openrouter.experimental",
            },
            Api::Responses => Self {
                spec: &RESPONSES,
                family: "openrouter.responses",
                profile: "openrouter.responses.dynamic-custom-v1",
                integration: "openrouter-responses-integration-v1",
                implementation: "openrouter.responses.custom",
                provenance: "openrouter.responses.experimental",
            },
            Api::Messages => Self {
                spec: &MESSAGES,
                family: "openrouter.messages",
                profile: "openrouter.messages.dynamic-custom-v1",
                integration: "openrouter-messages-integration-v1",
                implementation: "plakous.openrouter.messages",
                provenance: "caller.openrouter.messages.experimental",
            },
        }
    }
}

/// The native features one wire declares; Chat and Messages take images
/// when the catalog lists image input.
fn capabilities(evidence: &OpenRouterChatModelEvidence, api: Api) -> CapabilitySet {
    let (note, reviewed) = identity::capability_note(api);
    let provenance = FactProvenance::new(
        FactSource::BuiltIn,
        Timestamp::new(reviewed, 0).unwrap_or_else(|_| unreachable!("a fixed instant")),
        None,
    );
    let constraints = CapabilityConstraints::new(None, Some(note.to_owned()));
    let mut features: BTreeMap<_, _> = [
        Capability::Streaming,
        Capability::Tools,
        Capability::Reasoning,
    ]
    .into_iter()
    .map(|capability| {
        let support = FeatureSupport::new(Support::Native, constraints.clone(), provenance);
        (capability, support)
    })
    .collect();
    if evidence.evidence.image_input && api != Api::Responses {
        let constraints = CapabilityConstraints::new(
            None,
            Some("catalog architecture.input_modalities lists image".to_owned()),
        );
        let provenance = FactProvenance::new(
            FactSource::Discovery,
            evidence.observed_at,
            Some(evidence.expires_at),
        );
        let support = FeatureSupport::new(Support::Native, constraints, provenance);
        features.insert(Capability::ImageInput, support);
    }
    CapabilitySet::new(features, BTreeMap::new())
}

/// Whether a caller's context fits under what discovery reported.
fn within(contract: &ContextContract, discovered: u64) -> bool {
    match contract.capacity().rule() {
        CapacityRule::ProviderReservedInput {
            reported_context_window,
            maximum_projected_input,
            ..
        } => {
            reported_context_window.is_none_or(|reported| reported <= discovered)
                && maximum_projected_input <= discovered
        }
        CapacityRule::SharedWindow { total } => total.lower_bound() <= discovered,
        _ => false,
    }
}

/// The gateway router restrictions and the disabled plugin, as top-level
/// body members.
fn extensions(identity: &OpenRouterRouteIdentity, api: Api) -> Map<String, Value> {
    let mut provider = json!({"allow_fallbacks": false, "require_parameters": true});
    if let Some(retention) = identity.retention_policy() {
        if let Some(collection) = retention.data_collection() {
            provider["data_collection"] = json!(collection);
        }
        if let Some(zdr) = retention.zdr() {
            provider["zdr"] = json!(zdr);
        }
    }
    let mut members = Map::new();
    members.insert("provider".to_owned(), provider);
    if api != Api::Responses {
        let plugins = json!([{"id": "context-compression", "enabled": false}]);
        members.insert("plugins".to_owned(), plugins);
    }
    members
}

/// Configures `api` for the discovered model under the caller's Custom
/// context envelope and complete behavior. Every model is Custom.
///
/// # Errors
/// Refuses stale or foreign evidence, a context that is not a Custom
/// envelope of `api`'s family under discovery, a route without retention,
/// an unenforced output bound, and behavior the configuration cannot seal.
pub fn configure(
    route: &OpenRouterRoute,
    evidence: &OpenRouterChatModelEvidence,
    api: Api,
    context: ContextContract,
    behavior: &ProviderBehaviorConfiguration,
    transport: RouteTransport,
) -> Result<ConfiguredLanguageModel, OpenRouterBuildError> {
    let now = route.clock.now();
    let identity = route.identity();
    if !evidence.validates(identity, now) {
        return Err(OpenRouterBuildError::StaleEvidence);
    }
    let family = match api {
        Api::Chat => CHAT_COMPLETIONS_FAMILY_ID,
        Api::Responses => RESPONSES_FAMILY_ID,
        Api::Messages => MESSAGES_FAMILY_ID,
    };
    if !matches!(
        context.capacity().evidence_class(),
        ContextEvidenceClass::CustomEnvelope { .. }
    ) || context.protocol_family().as_str() != family
        || !within(&context, evidence.context_length())
    {
        return Err(OpenRouterBuildError::InvalidContextContract);
    }
    if identity.retention_policy().is_none() {
        return Err(OpenRouterBuildError::MissingRetentionPolicy);
    }
    let output = (behavior.output_bound.bound()).ok_or(OpenRouterBuildError::Configuration)?;
    if api == Api::Chat && !matches!(behavior.tool_choice, ToolChoice::Auto | ToolChoice::None) {
        return Err(OpenRouterBuildError::Configuration);
    }
    let reasoning_off = evidence
        .reasoning()
        .is_some_and(|facts| facts.default_enabled() && !facts.mandatory());
    let names = Names::of(api, reasoning_off);
    let spec = names.spec;
    let descriptor = ResolvedModelDescriptor::new_custom(
        ProtocolId::new(spec.protocol)?,
        identity.route_id().clone(),
        evidence.model.clone(),
        None,
        Some(ModelFamilyId::new(names.family)?),
        ModelAdapterProfileId::new(names.profile)?,
        capabilities(evidence, api),
    )
    .with_context_contract(context);
    let slot = OpenRouterRoute::slot()?;
    let custodian = route.custodian(match api {
        Api::Chat => OpenRouterCredentialPurpose::Chat,
        Api::Responses => OpenRouterCredentialPurpose::Responses,
        Api::Messages => OpenRouterCredentialPurpose::Messages,
    });
    let facts = custodian.current(&slot)?;
    let generation = facts
        .generation
        .ok_or(OpenRouterBuildError::Configuration)?;
    let runtime = RuntimeModelAuthority::new(
        &descriptor,
        identity.account_binding(),
        identity.credential_authority_binding(),
        generation.get(),
        now,
        Some(evidence.expires_at),
    )?;
    let selected = SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.profile().clone(),
            ProviderProfileRevisionId::new(names.integration)?,
            ModelAdapterProfileId::new("openrouter.platform-api-key")?,
            ProviderProfileRevisionId::new("openrouter-platform-api-key-v1")?,
            ProviderAuthorityClassId::new("platform-api-key")?,
            CredentialSelectionId::new("openrouter-product-key-generation")?,
            descriptor.requested_model().clone(),
        ),
        behavior.clone(),
    )?;
    let implementation = ModelImplementationIdentity::custom(
        NamespaceId::new(names.implementation)?,
        1,
        NamespaceId::new(names.provenance)?,
    )?;
    let binding = identity::Binding {
        identity,
        evidence,
        context: descriptor
            .context_contract()
            .ok_or(OpenRouterBuildError::InvalidContextContract)?,
        descriptor: &descriptor,
        runtime: &runtime,
        implementation,
    };
    let configuration = identity::compile(api, selected, binding)?;
    let valid_for = evidence.expires_at.seconds().saturating_sub(now.seconds());
    let request = ConnectRequest {
        route: spec.route.to_owned(),
        model: evidence.model.as_str().to_owned(),
        descriptor,
        configuration,
        custodian,
        slot,
        gate: None,
        transport,
        clock: Arc::clone(&route.clock),
        account_binding: identity.account_binding(),
        credential_authority: identity.credential_authority_binding(),
        max_output: output,
        extensions: extensions(identity, api),
    };
    let options = ConnectOptions {
        custom: true,
        authority_valid_for: Some(valid_for),
        ..ConnectOptions::default()
    };
    Ok(connect_ready(request, options, facts)?.model)
}

/// A model, retrieval or key read could not be built.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OpenRouterBuildError {
    /// Discovery evidence expired or belongs to another route.
    #[error("OpenRouter discovery evidence is stale or foreign")]
    StaleEvidence,
    /// Discovery does not prove a bound.
    #[error("OpenRouter endpoint discovery does not prove a bounded request")]
    InvalidDiscoveryEvidence,
    /// No endpoint admits the wire.
    #[error(transparent)]
    Admission(#[from] crate::registry::openrouter::AdmissionError),
    /// The protocol is not an `OpenRouter` wire.
    #[error("the protocol is not an OpenRouter wire")]
    UnknownProtocol,
    /// The context is not a Custom envelope of the wire's family under discovery.
    #[error("OpenRouter requires a Custom context contract of the wire's family within discovery")]
    InvalidContextContract,
    /// Caller context exceeds what discovery reported.
    #[error("OpenRouter Custom context exceeds authenticated discovery")]
    ContextExceedsDiscovery,
    /// The route carries no retention policy.
    #[error("OpenRouter gateway routing requires an explicit retention policy")]
    MissingRetentionPolicy,
    /// The behavior or profile cannot be carried.
    #[error("OpenRouter provider configuration is inconsistent")]
    Configuration,
    /// The key is not available.
    #[error(transparent)]
    Credential(#[from] crate::auth::custody::CustodyError),
    /// A neutral identity was invalid.
    #[error(transparent)]
    Identity(#[from] plakous_model::IdentityError),
    /// A digest failed.
    #[error(transparent)]
    Digest(#[from] plakous_model::DigestError),
    /// The configuration could not be sealed.
    #[error(transparent)]
    ProviderConfiguration(#[from] plakous_model::ProviderConfigurationError),
    /// The context contract could not be built.
    #[error(transparent)]
    ContextContract(#[from] plakous_model::ContextContractError),
    /// Runtime authority could not be formed.
    #[error(transparent)]
    RuntimeAuthority(#[from] plakous_model::RuntimeModelAuthorityError),
    /// The Responses behavior does not compile for the route.
    #[error(transparent)]
    ResponsesConfiguration(#[from] crate::codec::responses::ResponsesProviderConfigurationError),
    /// The route refused.
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

/// A Chat model could not be built.
pub type OpenRouterChatBuildError = OpenRouterBuildError;
/// A Responses model could not be built.
pub type OpenRouterResponsesBuildError = OpenRouterBuildError;
/// A Messages model could not be built.
pub type OpenRouterMessagesBuildError = OpenRouterBuildError;
