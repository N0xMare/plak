//! The Anthropic API route: API-key Messages at `https://api.anthropic.com`.
//!
//! The row and its header hook, the reviewed model facts a session binds,
//! and the connectors the facade calls. Inference runs through
//! [`RouteModel`](crate::seam::RouteModel); hosted retrieval through
//! [`SideRoute`].

use std::num::NonZeroU64;
use std::sync::Arc;

use plakous_model::{
    CancellationToken, Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate,
    CapacityRule, Clock, ConfiguredLanguageModel, ContextContract, ContextEvidenceSource,
    CountCertificateKind, CredentialSelectionId, Digest, DigestDomain, EvidenceFreshness,
    FactProvenance, FactSource, FeatureSupport, MeasurementCertificate, ModelAdapterProfileId,
    ModelFamilyId, ModelId, OutputBoundDisposition, ProtocolId, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderProfileRevisionId, ProviderRouteSelection,
    ProviderSemanticEvidence, ReasoningEffort, ReasoningEffortDisposition, ResolvedModelDescriptor,
    ResolvedProviderAuthorityBinding, RouteId, RuntimeModelAuthority,
    SelectedProviderConfiguration, StandardIntegrationAuthority, Support, Timestamp,
};

use crate::auth::CredentialGeneration;
use crate::auth::api_key::{ApiKeyError, ApiKeyRequest, ApiKeySource, CredentialProviderTag};
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, PinPath, PinQuery, RefreshRequest,
    UpstreamPin,
};
use crate::codec::LowerError;
use crate::codec::side::{Hosted, Query, RetrievalRequest, Retrieved, SideError, SideRoute};
use crate::dispatch::Client;
use crate::dispatch::DispatchGuard;
use crate::registry::models::{self, AnthropicApiRow, Lifecycle, ModelRow, ModelTable};
use crate::registry::{AuthSpec, Compat, HeaderList, RecordSpec, RequestCx, RouteHooks, RouteSpec};
use crate::seam::{self, ConnectOptions, ConnectRequest};
use crate::transport::{Origin, RouteTransport};

/// The exact Messages origin of both Anthropic routes.
pub const ANTHROPIC_PLATFORM_ORIGIN: &str = "https://api.anthropic.com";
/// The Messages path.
pub const ANTHROPIC_MESSAGES_PATH: &str = "/v1/messages";
/// The stable `anthropic-version`.
pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";
/// The model list path.
pub(crate) const ANTHROPIC_MODELS_PATH: &str = "/v1/models";
/// Stable API-key adaptive-thinking/local-tools integration profile.
pub const ANTHROPIC_API_ADAPTIVE_PROFILE_ID: &str = "anthropic.platform.adaptive-client-tools.v1";
/// Exact pinned Claude Sonnet 5 API model id.
pub const CLAUDE_SONNET_5_MODEL_ID: &str = "claude-sonnet-5";
const ADMISSION_REVISION: &str = "anthropic.platform.admission.2026-09-22.v3";
const ADMISSION_REVIEWED_AT: u64 = 1_794_700_800;
/// When the reviewed admission facts are due for re-review; warnings only.
pub const ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS: u64 =
    ADMISSION_REVIEWED_AT + 90 * 86_400;
/// Claude bills an image at most 4784 visual tokens at high resolution;
/// no enrolled fact records a model's tier, so both routes meter the maximum.
pub(crate) const CLAUDE_IMAGE_MAX_TOKENS: u64 = 4784;

/// The API route's credential header.
pub const ANTHROPIC_API_CREDENTIAL_HEADERS: &[&str] = &["x-api-key"];
/// Every URL an Anthropic API key may reach.
pub const ANTHROPIC_API_UPSTREAM_PINS: &[UpstreamPin] = &[
    UpstreamPin {
        origin: ANTHROPIC_PLATFORM_ORIGIN,
        method: "POST",
        path: PinPath::Exact(ANTHROPIC_MESSAGES_PATH),
        query: PinQuery::None,
        credential_headers: ANTHROPIC_API_CREDENTIAL_HEADERS,
        pool_inference: true,
    },
    UpstreamPin {
        origin: ANTHROPIC_PLATFORM_ORIGIN,
        method: "GET",
        path: PinPath::Exact(ANTHROPIC_MODELS_PATH),
        query: PinQuery::Keys(&["limit", "after_id"]),
        credential_headers: ANTHROPIC_API_CREDENTIAL_HEADERS,
        pool_inference: false,
    },
];

/// The record identity both Anthropic rows share, before the route's own.
pub(crate) const BASE_RECORD: RecordSpec = RecordSpec {
    family: "messages",
    lowering_revision: "anthropic.platform.lowering.v2",
    projection_revision: "messages.projection.v3",
    accounting_revision: "messages.accounting.v1",
    wire_domain: b"plakous-anthropic/platform-messages-wire-v1",
    output_field: "max_tokens",
    image_maximum: Some(CLAUDE_IMAGE_MAX_TOKENS),
    missing_measurement: Some("Anthropic context measurement unavailable"),
};

/// The Anthropic API row.
pub static SPEC: RouteSpec = RouteSpec {
    route: "anthropic.platform",
    protocol: "anthropic.messages",
    account_kind: "anthropic",
    origin: ANTHROPIC_PLATFORM_ORIGIN,
    path: ANTHROPIC_MESSAGES_PATH,
    auth: AuthSpec::ApiKey {
        header: KeyHeaderForm::Raw,
    },
    pins: ANTHROPIC_API_UPSTREAM_PINS,
    compat: Compat::Messages(crate::codec::messages::ANTHROPIC),
    hooks: RouteHooks {
        headers,
        classify_error: Some(credit_error),
        ..RouteHooks::NONE
    },
    record: BASE_RECORD,
    review_due_unix: ANTHROPIC_PLATFORM_ADMISSION_REVIEW_DUE_AT_UNIX_SECONDS,
};

pub(crate) fn credit_error(
    _: &str,
    status: u16,
    _: &crate::transport::Headers,
    body: &[u8],
) -> Option<plakous_model::ModelError> {
    if status != 400 {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let error = &value["error"];
    if error["type"] != "invalid_request_error"
        || !error["message"]
            .as_str()?
            .starts_with("Your credit balance is too low to access the Anthropic API")
    {
        return None;
    }
    Some(plakous_model::ModelError::new(
        plakous_model::ModelErrorKind::QuotaExceeded,
        "Anthropic credit balance is too low. Check the selected account and add credits before retrying.",
    ))
}

fn headers(cx: &RequestCx<'_>, headers: &mut HeaderList) -> Result<(), LowerError> {
    headers.credentials_here();
    headers.push(cx.spec, "anthropic-version", ANTHROPIC_API_VERSION)?;
    headers.push(cx.spec, "content-type", "application/json")?;
    headers.push(cx.spec, "accept", "text/event-stream")
}

/// The reviewed model-list probe the gateway runs for an operator.
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
#[must_use]
pub fn models_probe() -> crate::auth::custody::ProbeRead {
    let mut headers = crate::registry::catalog::json_headers();
    headers.insert(
        "anthropic-version",
        crate::transport::HeaderValue::from_static(ANTHROPIC_API_VERSION),
    );
    crate::auth::custody::ProbeRead::new(
        ANTHROPIC_PLATFORM_ORIGIN,
        format!("{ANTHROPIC_MODELS_PATH}?limit=1"),
        headers,
    )
}

/// A refused Anthropic configuration or credential read. Nothing was sent.
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0}")]
pub struct AnthropicError(String);

impl AnthropicError {
    pub(crate) fn new(message: impl std::fmt::Display) -> Self {
        Self(message.to_string())
    }
}

impl From<seam::ConnectError> for AnthropicError {
    fn from(error: seam::ConnectError) -> Self {
        Self::new(error)
    }
}

/// The credential request of the API route.
pub struct AnthropicApiKeyRequest(());

const REQUEST: AnthropicApiKeyRequest = AnthropicApiKeyRequest(());

impl ApiKeyRequest for AnthropicApiKeyRequest {
    fn provider(&self) -> CredentialProviderTag {
        CredentialProviderTag::AnthropicPlatform
    }

    fn origin(&self) -> &str {
        ANTHROPIC_PLATFORM_ORIGIN
    }
}

/// Where the API route reads its key: local or a credential gateway's.
pub type AnthropicKeySource = dyn ApiKeySource<AnthropicApiKeyRequest>;

const LINES: [(&str, &str, &str); 4] = [
    ("opus", "claude-5-opus", "claude-4-opus"),
    ("sonnet", "claude-5-sonnet", "claude-4-sonnet"),
    ("haiku", "claude-5-haiku", "claude-4-haiku"),
    ("fable", "claude-5-fable", "claude-4-fable"),
];

/// The reviewed family rule: Claude 5.x, and Opus and Sonnet 4.6 and later,
/// think adaptively; anything else is not reviewed for this route.
fn family(id: &str) -> Option<&'static str> {
    let mut parts = id.strip_prefix("claude-")?.split('-');
    let line = parts.next()?;
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = match parts.next() {
        Some(part) if part.len() <= 2 => part.parse::<u32>().ok()?,
        _ => 0,
    };
    let (_, five, four) = LINES.iter().find(|(name, ..)| *name == line)?;
    match (major, minor) {
        (5.., _) => Some(five),
        (4, 6..) if matches!(line, "opus" | "sonnet") => Some(four),
        _ => None,
    }
}

/// A usable reviewed Anthropic API model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AnthropicApiModel {
    row: &'static AnthropicApiRow,
    family: &'static str,
}

impl AnthropicApiModel {
    /// The reviewed bundled row for `id`, when a reviewed family admits it.
    ///
    /// # Errors
    /// Refuses an id that is not a usable bundled row.
    pub fn bundled(id: &str) -> Result<Self, AnthropicError> {
        let unusable =
            || AnthropicError::new(format!("Anthropic API model `{id}` is not admitted"));
        let tables = models::bundled().map_err(AnthropicError::new)?;
        let Some(ModelRow::AnthropicApi(row)) = tables.row(ModelTable::AnthropicApi, id) else {
            return Err(unusable());
        };
        let family = family(id)
            .filter(|_| row.adaptive_thinking && row.lifecycle != Lifecycle::Retired)
            .ok_or_else(unusable)?;
        Ok(Self { row, family })
    }

    /// The exact model id.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.row.id
    }

    /// The reviewed family.
    #[must_use]
    pub const fn family(&self) -> &'static str {
        self.family
    }

    /// The published effort ladder.
    #[must_use]
    pub fn efforts(&self) -> &[ReasoningEffort] {
        &self.row.efforts
    }

    /// The model's own output limit.
    #[must_use]
    pub const fn max_tokens(&self) -> u32 {
        self.row.max_tokens
    }

    /// The full input window.
    #[must_use]
    pub const fn max_input_tokens(&self) -> u64 {
        self.row.max_input_tokens
    }

    /// The long-context price threshold, when the model has one.
    #[must_use]
    pub const fn price_threshold_input_tokens(&self) -> Option<u64> {
        self.row.price_threshold_input_tokens
    }

    /// Canonical facts that bind a session: model, family, effort ladder and
    /// output limit.
    #[must_use]
    pub fn facts_digest(&self) -> String {
        crate::registry::catalog::facts_digest(
            b"anthropic.api-model-facts.v2",
            self.id(),
            Some(self.family),
            self.efforts(),
            self.max_tokens(),
        )
    }

    fn descriptor(
        &self,
        maximum_output: u32,
        context: ContextContract,
    ) -> Result<ResolvedModelDescriptor, AnthropicError> {
        let observed = Timestamp::new(ADMISSION_REVIEWED_AT, 0).map_err(AnthropicError::new)?;
        let provenance = FactProvenance::new(FactSource::BuiltIn, observed, None);
        let native = |maximum: Option<u64>, feature: &str| {
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(
                    maximum,
                    Some(format!("{ADMISSION_REVISION}:{feature}")),
                ),
                provenance,
            )
        };
        let features = [
            (Capability::Streaming, native(None, "streaming")),
            (Capability::Tools, native(None, "client-tools")),
            (Capability::Caching, native(None, "prompt-caching-1h")),
            (Capability::ImageInput, native(None, "image-input")),
            (
                Capability::Reasoning,
                native(
                    Some(u64::from(maximum_output)),
                    "adaptive-thinking;signed-replay",
                ),
            ),
        ];
        let id = ModelId::new(self.id()).map_err(AnthropicError::new)?;
        Ok(ResolvedModelDescriptor::new(
            &StandardIntegrationAuthority::release_owned(),
            ProtocolId::new(SPEC.protocol).map_err(AnthropicError::new)?,
            RouteId::new(SPEC.route).map_err(AnthropicError::new)?,
            id.clone(),
            Some(id),
            Some(ModelFamilyId::new(self.family).map_err(AnthropicError::new)?),
            ModelAdapterProfileId::new(ANTHROPIC_API_ADAPTIVE_PROFILE_ID)
                .map_err(AnthropicError::new)?,
            CapabilitySet::new(
                features.into_iter().collect(),
                std::collections::BTreeMap::default(),
            ),
        )
        .with_context_contract(context))
    }
}

/// The caller-declared input envelope an API session is bound to.
fn caller_context(
    account: Digest,
    credential: Digest,
    maximum: NonZeroU64,
    now: Timestamp,
) -> Result<ContextContract, AnthropicError> {
    let authority = RuntimeModelAuthority::authority_class_for(account, credential)
        .map_err(AnthropicError::new)?;
    let declaration = Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[
            b"anthropic.platform.caller-input-envelope.v1",
            &maximum.get().to_be_bytes(),
        ],
    )
    .map_err(AnthropicError::new)?;
    let freshness = EvidenceFreshness::new(now, None).map_err(AnthropicError::new)?;
    let capacity = CapacityCertificate::custom_envelope(
        "anthropic.platform.caller-capacity",
        "v1",
        CapacityRule::ProviderReservedInput {
            reported_context_window: None,
            maximum_projected_input: maximum.get(),
            auto_compact_input: None,
        },
        authority,
        freshness,
        declaration,
        "v1",
    )
    .map_err(AnthropicError::new)?;
    let measurement = MeasurementCertificate::new(
        "anthropic.platform.wire-bytes",
        "v1",
        "complete-messages-body-byte-upper-bound",
        "v1",
        ContextEvidenceSource::CallerDeclaration,
        CountCertificateKind::CustomEnvelopeUpperBound { declaration },
        Some(authority),
        freshness,
    )
    .map_err(AnthropicError::new)?;
    ContextContract::new(
        ProtocolId::new("messages").map_err(AnthropicError::new)?,
        BASE_RECORD.accounting_revision,
        BASE_RECORD.projection_revision,
        "anthropic.platform.output-reservation.v1",
        capacity,
        vec![measurement],
    )
    .map_err(AnthropicError::new)
}

/// An [`AnthropicKeySource`] as a custodian. The account is the key's own
/// binding, so a rotated key is another account and never reuses a session
/// prepared under the old one.
struct KeyCustodian(Arc<AnthropicKeySource>);

/// The key's current binding and generation grant.
async fn current(
    source: &AnthropicKeySource,
) -> Result<(Digest, crate::auth::api_key::ApiKeyGenerationGrant), CustodyError> {
    let unavailable = |_: ApiKeyError| CustodyError::Unavailable;
    source.prepare().await.map_err(unavailable)?;
    let grant = source.generation_grant(&REQUEST).map_err(unavailable)?;
    if grant.provider() != CredentialProviderTag::AnthropicPlatform {
        return Err(CustodyError::AccountChanged);
    }
    let binding = source.key_binding(&REQUEST, &grant).map_err(unavailable)?;
    Ok((binding, grant))
}

/// The `x-api-key` field for the current key.
async fn key_fields(source: &AnthropicKeySource) -> Result<CredentialFields, CustodyError> {
    let (_, grant) = current(source).await?;
    let field = source
        .credential_field(&REQUEST, &grant, KeyHeaderForm::Raw)
        .map_err(|_| CustodyError::Unavailable)?;
    let mut fields = CredentialFields::new();
    fields.push("x-api-key", field);
    Ok(fields)
}

/// Every model id `source`'s key can see at `GET /v1/models`, in provider
/// order, through `client`. Ids only; the reviewed rows stay the facts.
///
/// # Errors
/// Refuses an unavailable key, and the listing's own failure.
pub async fn list_models(
    source: &AnthropicKeySource,
    client: &Client,
) -> Result<Vec<String>, AnthropicError> {
    let fields = key_fields(source).await.map_err(AnthropicError::new)?;
    crate::registry::catalog::list_models(
        &crate::registry::catalog::ANTHROPIC_MODELS,
        client,
        fields,
    )
    .await
    .map_err(AnthropicError::new)
}

impl KeyCustodian {
    async fn current(
        &self,
    ) -> Result<(Digest, crate::auth::api_key::ApiKeyGenerationGrant), CustodyError> {
        current(self.0.as_ref()).await
    }

    async fn facts(&self, slot: &CustodySlot) -> Result<AccountFacts, CustodyError> {
        let (binding, _) = self.current().await?;
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(CredentialGeneration::new(1).map_err(|_| CustodyError::Internal)?);
        facts.account_binding = Some(IdentityDigest::from_bytes(*binding.bytes()));
        facts.credential_authority = facts.account_binding;
        Ok(facts)
    }
}

impl CredentialCustodian for KeyCustodian {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(self.facts(slot))
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        _: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(self.facts(slot))
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            key_fields(self.0.as_ref()).await
        })
    }
}

/// Connectors for the Anthropic API route. Every model runs on
/// [`RouteModel`](crate::seam::RouteModel).
pub struct AnthropicLanguageModel;

impl AnthropicLanguageModel {
    /// Configures the exact API route with an explicit transport client.
    ///
    /// # Errors
    /// Refuses facts, a credential or a behavior the route does not admit.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn configured_with_client(
        source: Arc<AnthropicKeySource>,
        account: &str,
        model: &AnthropicApiModel,
        admitted_facts: &[u8],
        behavior: ProviderBehaviorConfiguration,
        maximum_projected_input: NonZeroU64,
        client: Client,
    ) -> Result<ConfiguredLanguageModel, AnthropicError> {
        let transport = RouteTransport::with_client(client.clone());
        let clock: Arc<dyn Clock> = Arc::new(plakous_model::SystemClock);
        let (model, _) = connect(
            Binding {
                source,
                account,
                model,
                admitted_facts,
                behavior,
                maximum_projected_input,
            },
            transport,
            client,
            clock,
        )
        .await?;
        Ok(model)
    }

    /// Configures the exact API route through the host's credential
    /// gateway, with its hosted-retrieval port on the same route and key.
    ///
    /// # Errors
    /// Refuses facts, a credential or a behavior the route does not admit.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    #[doc(hidden)]
    pub async fn configured_with_gateway_retrieval(
        source: Arc<AnthropicKeySource>,
        account: &str,
        model: &AnthropicApiModel,
        admitted_facts: &[u8],
        behavior: ProviderBehaviorConfiguration,
        maximum_projected_input: NonZeroU64,
        transport: &RouteTransport,
        clock: Arc<dyn Clock>,
    ) -> Result<(ConfiguredLanguageModel, AnthropicRetrieval), AnthropicError> {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or_else(|| AnthropicError::new("Anthropic Platform requires gateway custody"))?;
        connect(
            Binding {
                source,
                account,
                model,
                admitted_facts,
                behavior,
                maximum_projected_input,
            },
            transport.clone(),
            client,
            clock,
        )
        .await
    }
}

/// What a session binds on the API route.
struct Binding<'a> {
    source: Arc<AnthropicKeySource>,
    account: &'a str,
    model: &'a AnthropicApiModel,
    admitted_facts: &'a [u8],
    behavior: ProviderBehaviorConfiguration,
    maximum_projected_input: NonZeroU64,
}

async fn connect(
    binding: Binding<'_>,
    transport: RouteTransport,
    client: Client,
    clock: Arc<dyn Clock>,
) -> Result<(ConfiguredLanguageModel, AnthropicRetrieval), AnthropicError> {
    let Binding {
        source,
        account,
        model,
        admitted_facts,
        behavior,
        maximum_projected_input,
    } = binding;
    let admitted_effort = match behavior.reasoning_effort {
        ReasoningEffortDisposition::Enabled(effort) => model.efforts().contains(&effort),
        ReasoningEffortDisposition::Disabled => false,
    };
    if !admitted_effort {
        return Err(AnthropicError::new(
            "Anthropic API requires adaptive thinking at one of the model's published efforts",
        ));
    }
    let OutputBoundDisposition::Enforced(maximum_output) = behavior.output_bound else {
        return Err(AnthropicError::new(
            "Anthropic API requires a finite output bound",
        ));
    };
    if maximum_output.get() > model.max_tokens() {
        return Err(AnthropicError::new(
            "Anthropic API output bound exceeds the admitted model's own output limit",
        ));
    }
    crate::codec::messages::configuration::validate_messages_api_behavior(&behavior)
        .map_err(AnthropicError::new)?;
    let account_binding = Digest::sha256(
        DigestDomain::ModelBinding,
        2,
        &[b"anthropic.platform.account.v1", account.as_bytes()],
    )
    .map_err(AnthropicError::new)?;
    let custodian = Arc::new(KeyCustodian(source));
    let (credential_binding, _) = custodian
        .current()
        .await
        .map_err(|_| AnthropicError::new("Anthropic API credential unavailable"))?;
    let now = clock.now();
    let context = caller_context(
        account_binding,
        credential_binding,
        maximum_projected_input,
        now,
    )?;
    let descriptor = model.descriptor(maximum_output.get(), context)?;
    let slot = CustodySlot::new("anthropic").map_err(AnthropicError::new)?;
    let (route_model, authority) = seam::open(
        ConnectRequest {
            spec: &SPEC,
            model: model.id().to_owned(),
            descriptor: descriptor.clone(),
            custodian: custodian.clone(),
            slot: slot.clone(),
            gate: None,
            transport: transport.clone(),
            clock,
            account_binding,
            credential_authority: credential_binding,
            max_output: maximum_output,
            routing: None,
        },
        &ConnectOptions::default(),
    )
    .await?;
    let configuration = configuration(
        &descriptor,
        &authority,
        behavior,
        admitted_facts,
        credential_binding,
    )?;
    let configured = ConfiguredLanguageModel::new(
        &StandardIntegrationAuthority::release_owned(),
        route_model,
        configuration,
        authority,
    )
    .map_err(AnthropicError::new)?;
    let guard = DispatchGuard::new(custodian, slot, None);
    let retrieval = AnthropicRetrieval::new(
        &SPEC,
        client,
        &transport,
        guard,
        model.id(),
        crate::codec::side::lowest_effort(model.efforts()),
    )?;
    Ok((configured, retrieval))
}

fn configuration(
    descriptor: &ResolvedModelDescriptor,
    authority: &RuntimeModelAuthority,
    behavior: ProviderBehaviorConfiguration,
    admitted_facts: &[u8],
    credential_binding: Digest,
) -> Result<plakous_model::CompiledProviderConfiguration, AnthropicError> {
    let id = |value: &str| ProviderProfileRevisionId::new(value).map_err(AnthropicError::new);
    let selected = SelectedProviderConfiguration::new(
        ProviderRouteSelection::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.profile().clone(),
            id("anthropic.platform.messages.v1")?,
            ModelAdapterProfileId::new("anthropic.platform.api-key")
                .map_err(AnthropicError::new)?,
            id("anthropic.platform.api-key.v1")?,
            ProviderAuthorityClassId::new("anthropic.platform.api-key")
                .map_err(AnthropicError::new)?,
            CredentialSelectionId::new("anthropic.platform.explicit-api-key")
                .map_err(AnthropicError::new)?,
            descriptor.requested_model().clone(),
        ),
        behavior,
    )
    .map_err(AnthropicError::new)?;
    // Durable replay authority follows the key generation; the caller's
    // admitted-facts binding only makes those facts identity-bearing.
    let mut evidence = b"anthropic.platform.messages.v4;api-version=2023-06-01;stable;no-oauth;turn-preaccept-retry-once;local-tools;adaptive".to_vec();
    evidence.extend_from_slice(admitted_facts);
    evidence.extend_from_slice(&credential_binding.identity_bytes());
    let semantic = ProviderSemanticEvidence::new(4, evidence).map_err(AnthropicError::new)?;
    let binding = ResolvedProviderAuthorityBinding::new(descriptor, authority, semantic)
        .map_err(AnthropicError::new)?;
    crate::codec::messages::configuration::compile_messages_api_configuration(
        &selected,
        descriptor.clone(),
        binding,
    )
    .map_err(AnthropicError::new)
}

/// Hosted web search and page fetch on one session's Anthropic route: one
/// isolated side request per call on the same route, account and model.
pub struct AnthropicRetrieval {
    side: SideRoute,
    model: String,
    effort: Option<&'static str>,
    /// The Claude route's system costume and metadata.
    claude: Option<ClaudeCostume>,
}

/// What a Claude side request carries besides the API route's request.
pub(crate) struct ClaudeCostume {
    pub(crate) lineage: plakous_model::SessionLineage,
    pub(crate) user_id: String,
}

impl AnthropicRetrieval {
    pub(crate) fn new(
        spec: &'static RouteSpec,
        client: Client,
        transport: &RouteTransport,
        guard: DispatchGuard,
        model: &str,
        effort: Option<&'static str>,
    ) -> Result<Self, AnthropicError> {
        let origin = Origin::parse(spec.origin).map_err(AnthropicError::new)?;
        let mut headers = HeaderList::new();
        headers
            .push(spec, "anthropic-version", ANTHROPIC_API_VERSION)
            .map_err(AnthropicError::new)?;
        Ok(Self {
            side: SideRoute::new(spec, origin, client, transport, guard).with_headers(headers),
            model: model.to_owned(),
            effort,
            claude: None,
        })
    }

    pub(crate) fn claude(mut self, costume: ClaudeCostume, headers: HeaderList) -> Self {
        self.side = self
            .side
            .with_headers(headers)
            .with_body_hook(super::claude_cch::attest_claude_oauth_cch);
        self.claude = Some(costume);
        self
    }

    /// Runs one retrieval to its answer.
    ///
    /// # Errors
    /// Refuses a query outside the allowlist, and the side request's failure.
    pub async fn retrieve(
        &self,
        query: Query,
        cancellation: &CancellationToken,
    ) -> Result<Retrieved, SideError> {
        let hosted = match &self.claude {
            None => Hosted::Messages {
                system: Vec::new(),
                metadata: None,
                effort: self.effort,
            },
            Some(costume) => Hosted::Messages {
                system: vec![
                    super::claude_cch::billing_header_prefix(costume.lineage, &query.prompt()),
                    super::claude_oauth::CLAUDE_OAUTH_IDENTITY.to_owned(),
                ],
                metadata: Some(serde_json::json!({ "user_id": costume.user_id })),
                effort: self.effort,
            },
        };
        let request = RetrievalRequest {
            model: self.model.clone(),
            hosted,
            query,
        };
        self.side.retrieve(&request, cancellation).await
    }
}
