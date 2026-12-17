//! Platform Responses. Only the key source and project vary by session.

mod config_error;
mod credentials;
mod error;
mod listing;
mod ports;
mod types;

pub use super::openai_support::OPENAI_API_HOSTED_RETRIEVAL;
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, PinQuery, RefreshRequest,
    UpstreamPin,
};
use crate::codec::{self, responses::compat, side::SideRoute};
use crate::dispatch::DispatchGuard;
use crate::exchange::family::Client;
pub use crate::families::responses::ResponsesProviderConfigurationError;
use crate::families::responses::{
    ResponsesRequestPolicy, ResponsesStoragePolicy, compile_provider_configuration,
};
use crate::registry::{
    Api, AuthSpec, Compat, HeaderList, RecordSpec, RouteHooks, RouteSpec, pins::pin,
};
use crate::seam::RouteModel;
use crate::transport::{Limits, Origin, RouteTransport};
pub use config_error::*;
pub use credentials::*;
pub use error::*;
pub use listing::*;
use plakous_model::{
    CONSERVATIVE_IMAGE_MAX_TOKENS, Capability, CapabilityConstraints, CapabilitySet,
    CapacityCertificate, CapacityRule, Clock, CompiledProviderConfiguration,
    ConfiguredLanguageModel, ContextContract, ContextEvidenceSource, CountCertificateKind,
    CredentialSelectionId, Digest, DigestDomain, EvidenceFreshness, FactProvenance, FactSource,
    FeatureSupport, LanguageModel, MeasurementCertificate, ModelAdapterProfileId, ModelError,
    ModelErrorKind, ModelFamilyId, ModelId, ProtocolId, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderConfigurationError, ProviderProfileRevisionId,
    ProviderRouteSelection, ProviderSemanticEvidence, ReasoningEffort, ReasoningEffortDisposition,
    ResolvedModelDescriptor, ResolvedProviderAuthorityBinding, RouteId, RuntimeModelAuthority,
    RuntimeModelAuthorityError, SelectedProviderConfiguration, StandardIntegrationAuthority,
    Support, SystemClock, Timestamp,
};
pub use ports::*;
use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;
use thiserror::Error;
pub use types::*;

pub const OPENAI_RESPONSES_ADAPTER_REVISION: &str = "plak-openai-responses-v6";
pub const OPENAI_PLATFORM_ROUTE_ID: &str = "openai.platform";
pub const OPENAI_RESPONSES_PROTOCOL_ID: &str = "openai.responses";
pub const OPENAI_PLATFORM_ORIGIN: &str = "https://api.openai.com/";
pub const OPENAI_PLATFORM_AUTH_PROFILE_ID: &str = "openai.platform.api_key";
pub const OPENAI_PLATFORM_AUTH_REVISION: &str = "openai-platform-api-key-headers-v1";
pub const OPENAI_PLATFORM_AUTHORITY_CLASS: &str = "paid-api-key";
pub const OPENAI_PLATFORM_CREDENTIAL_SELECTION: &str = "primary";
pub const OPENAI_API_CREDENTIAL_HEADERS: &[&str] = &["authorization"];
pub const OPENAI_IMAGE_MODEL: &str = "gpt-image-2";
const fn api(method: &'static str, path: &'static str) -> UpstreamPin {
    pin(
        OPENAI_PLATFORM_ORIGIN,
        method,
        path,
        PinQuery::None,
        OPENAI_API_CREDENTIAL_HEADERS,
    )
}
pub const OPENAI_API_UPSTREAM_PINS: &[UpstreamPin] = &[
    api("POST", "/v1/responses").pooled(),
    api("GET", "/v1/models"),
    api("POST", "/v1/images/generations"),
    api("POST", "/v1/images/edits"),
];
pub const OPENAI_API: RouteSpec = RouteSpec {
    route: OPENAI_PLATFORM_ROUTE_ID,
    protocol: OPENAI_RESPONSES_PROTOCOL_ID,
    account_kind: "openai",
    api: Api::Responses,
    origin: OPENAI_PLATFORM_ORIGIN,
    path: "/v1/responses",
    auth: AuthSpec::ApiKey {
        header: KeyHeaderForm::Bearer,
    },
    pins: OPENAI_API_UPSTREAM_PINS,
    compat: Compat::Responses(compat::OPENAI),
    hooks: RouteHooks {
        headers: |cx, headers| {
            stream_headers(cx.spec, headers)?;
            project_header(headers, cx.wire_identity)
        },
        classify_error: Some(|status, _, body| usage_error(status, body, false)),
        finalize_body: None,
    },
    record: RecordSpec {
        family: "responses-family",
        lowering_revision: OPENAI_RESPONSES_ADAPTER_REVISION,
        projection_revision: "responses-canonical-openai-platform-v1",
        accounting_revision: "responses-wire-bytes-openai-platform-v1",
        wire_domain: b"responses-wire",
        output_field: "max_output_tokens",
        image_maximum: Some(CONSERVATIVE_IMAGE_MAX_TOKENS),
        missing_measurement: None,
    },
    review_due_unix: OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS,
};
static STORED: RouteSpec = RouteSpec {
    compat: Compat::Responses(compat::STORE_RESPONSES),
    ..OPENAI_API
};

pub(super) fn stream_headers(
    spec: &RouteSpec,
    headers: &mut HeaderList,
) -> Result<(), codec::LowerError> {
    headers.push(spec, "accept", "text/event-stream")?;
    headers.push(spec, "content-type", "application/json")?;
    headers.credentials_here();
    Ok(())
}

fn project_header(
    headers: &mut HeaderList,
    identity: &BTreeMap<String, String>,
) -> Result<(), codec::LowerError> {
    if let Some(project) = identity.get("openai-project") {
        headers.push(&OPENAI_API, "openai-project", project)?;
    }
    Ok(())
}

pub(super) fn usage_error(status: u16, body: &[u8], codex: bool) -> Option<ModelError> {
    if status != 429 || !crate::dispatch::errors::body_reports_usage_limit(body) {
        return None;
    }
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let reset = value["error"]["resets_at"]
        .as_u64()
        .filter(|t| *t < 253_402_300_800)
        .map(|t| {
            httpdate::fmt_http_date(std::time::UNIX_EPOCH + std::time::Duration::from_secs(t))
        });
    let mut message = "usage limit reached".to_owned();
    if let Some(at) = reset {
        message.push_str("; resets at ");
        message.push_str(&at);
    }
    if codex {
        message.push_str("; check your plan and credits at https://chatgpt.com/settings/usage.");
    }
    Some(ModelError::new(ModelErrorKind::QuotaExceeded, message))
}

fn descriptor(
    model: ModelId,
    family: ModelFamilyId,
    profile: ModelAdapterProfileId,
    storage: PlatformStoragePolicy,
    envelope: Option<NonZeroU64>,
    account: Digest,
    authority: Digest,
) -> Result<ResolvedModelDescriptor, Box<dyn std::error::Error>> {
    let at = Timestamp::new(
        match family.as_str() {
            "gpt-6.3" => 1_796_947_200,
            "gpt-6.2" => 1_794_873_600,
            _ => 1_794_700_800,
        },
        0,
    )?;
    let mut features = BTreeMap::new();
    for (cap, detail) in [
        (
            Capability::Streaming,
            "Responses API streaming; exact manifest row",
        ),
        (
            Capability::Tools,
            "client function tools; non-parallel adapter subset",
        ),
        (
            Capability::ImageInput,
            "input_image data URLs; GPT-5 and later accept text and image input",
        ),
        (
            Capability::Reasoning,
            "documented efforts low, medium, high, xhigh, max",
        ),
        (
            Capability::Continuation,
            "official Platform /v1/responses route with store=true; exact response-ID prefix reuse",
        ),
    ] {
        let source = if cap == Capability::Continuation {
            if storage == PlatformStoragePolicy::Stateless {
                continue;
            }
            FactSource::RouteEvidence
        } else {
            FactSource::BuiltIn
        };
        features.insert(
            cap,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(None, Some(detail.into())),
                FactProvenance::new(source, at, None),
            ),
        );
    }
    let descriptor = ResolvedModelDescriptor::new(
        &StandardIntegrationAuthority::release_owned(),
        ProtocolId::new(OPENAI_API.protocol)?,
        RouteId::new(OPENAI_API.route)?,
        model.clone(),
        Some(model),
        Some(family),
        profile,
        CapabilitySet::new(features, BTreeMap::new()),
    );
    let Some(maximum) = envelope else {
        return Ok(descriptor);
    };
    let binding = RuntimeModelAuthority::authority_class_for(account, authority)?;
    let declaration = Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[
            b"openai-platform-caller-wire-envelope-v1",
            &maximum.get().to_be_bytes(),
        ],
    )?;
    let freshness = EvidenceFreshness::new(at, None)?;
    let capacity = CapacityCertificate::custom_envelope(
        "openai-platform-caller-input-envelope",
        "v1",
        CapacityRule::ProviderReservedInput {
            reported_context_window: None,
            maximum_projected_input: maximum.get(),
            auto_compact_input: None,
        },
        binding,
        freshness,
        declaration,
        "v1",
    )?;
    let measurement = MeasurementCertificate::new(
        "openai-platform-complete-wire-bytes",
        "v1",
        "complete-lowered-wire-byte-upper-bound",
        "v1",
        ContextEvidenceSource::CallerDeclaration,
        CountCertificateKind::CustomEnvelopeUpperBound { declaration },
        Some(binding),
        freshness,
    )?;
    let record = OPENAI_API.record;
    Ok(descriptor.with_context_contract(ContextContract::new(
        ProtocolId::new(record.family)?,
        record.accounting_revision,
        record.projection_revision,
        "openai-platform-output-reservation-v1",
        capacity,
        vec![measurement],
    )?))
}

#[derive(Clone)]
pub struct OpenAiPlatformConfigurationAuthority {
    config: OpenAiPlatformRouteConfig,
    source: Arc<OpenAiKeySource>,
    clock: Arc<dyn Clock>,
    account: Digest,
    authority: Digest,
    descriptor: ResolvedModelDescriptor,
    http: StandardOpenAiHttpConfig,
    admitted_facts: Vec<u8>,
}
pub type OpenAiTarget = ResolvedModelDescriptor;
pub type OpenAiRoute = RouteSpec;
impl OpenAiPlatformConfigurationAuthority {
    pub const fn descriptor(&self) -> &ResolvedModelDescriptor {
        &self.descriptor
    }
    pub const fn project(&self) -> &PlatformProjectPolicy {
        &self.config.project
    }
    pub const fn http_config(&self) -> StandardOpenAiHttpConfig {
        self.http
    }
    pub fn selected_configuration(
        &self,
        behavior: ProviderBehaviorConfiguration,
    ) -> Result<SelectedProviderConfiguration, ProviderConfigurationError> {
        let d = &self.descriptor;
        let id =
            |s| ProviderProfileRevisionId::new(s).map_err(|_| ProviderConfigurationError::Identity);
        SelectedProviderConfiguration::new(
            ProviderRouteSelection::new(
                d.protocol().clone(),
                d.route().clone(),
                d.profile().clone(),
                id(OPENAI_RESPONSES_ADAPTER_REVISION)?,
                ModelAdapterProfileId::new(OPENAI_PLATFORM_AUTH_PROFILE_ID)
                    .map_err(|_| ProviderConfigurationError::Identity)?,
                id(OPENAI_PLATFORM_AUTH_REVISION)?,
                ProviderAuthorityClassId::new(OPENAI_PLATFORM_AUTHORITY_CLASS)
                    .map_err(|_| ProviderConfigurationError::Identity)?,
                CredentialSelectionId::new(OPENAI_PLATFORM_CREDENTIAL_SELECTION)
                    .map_err(|_| ProviderConfigurationError::Identity)?,
                d.requested_model().clone(),
            ),
            behavior,
        )
    }
}

struct PlatformKey {
    source: Arc<OpenAiKeySource>,
    reference: CredentialReference,
    origin: EndpointOrigin,
    grant: OpenAiKeyGeneration,
    facts: AccountFacts,
}
impl CredentialCustodian for PlatformKey {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            if slot != &self.facts.slot {
                return Err(CustodyError::UnknownAccount);
            }
            self.source
                .prepare()
                .await
                .map_err(|_| CustodyError::Unavailable)?;
            if platform_generation_grant(self.source.as_ref(), &self.reference, &self.origin)
                .as_ref()
                != Ok(&self.grant)
            {
                return Err(CustodyError::AccountChanged);
            }
            Ok(self.facts.clone())
        })
    }
    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let RefreshRequest::IfDue { expected } = request else {
                return Err(CustodyError::Disabled);
            };
            self.facts.check_fence(&expected)?;
            self.facts(slot).await
        })
    }
    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            let field = platform_credential_for_generation(
                self.source.as_ref(),
                &self.reference,
                &self.origin,
                &self.grant,
            )
            .map_err(|_| CustodyError::AccountChanged)?;
            let mut fields = CredentialFields::new();
            fields.push("authorization", field);
            Ok(fields)
        })
    }
}

pub struct OpenAiPlatformModel {
    model: Arc<RouteModel>,
    configuration: CompiledProviderConfiguration,
    clock: Arc<dyn Clock>,
    side: Arc<SideRoute>,
}
use OpenAiPlatformBuildError as Build;
impl OpenAiPlatformModel {
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        authority: OpenAiPlatformConfigurationAuthority,
        selected: SelectedProviderConfiguration,
    ) -> Result<Self, Build> {
        Self::with_exchange_observer(authority, selected, None, &RouteTransport::direct())
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_exchange_observer(
        authority: OpenAiPlatformConfigurationAuthority,
        selected: SelectedProviderConfiguration,
        observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
        transport: &RouteTransport,
    ) -> Result<Self, Build> {
        let client = Client::new(Limits::for_streaming_inference())
            .map_err(|_| Build::SharedBinding)?
            .pooled()
            .with_observer(observer);
        Self::assemble(authority, selected, client, transport)
    }
    #[cfg(all(not(target_arch = "wasm32"), feature = "fault-injection"))]
    #[doc(hidden)]
    pub fn with_local_transport(
        authority: OpenAiPlatformConfigurationAuthority,
        selected: SelectedProviderConfiguration,
        client: Client,
        origin: Origin,
    ) -> Result<Self, Build> {
        let url = url::Url::parse(&format!("https://{}", origin.binding_authority()))
            .map_err(|_| Build::NonLocalAuthority)?;
        if url.port().is_none()
            || !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        {
            return Err(Build::NonLocalAuthority);
        }
        let logical = Origin::parse(OPENAI_API.origin).map_err(|_| Build::Configuration)?;
        let client = client
            .clone()
            .with_test_dial_override(logical, origin, client);
        Self::assemble(authority, selected, client, &RouteTransport::direct())
    }
    #[cfg(target_arch = "wasm32")]
    pub async fn with_gateway(
        mut authority: OpenAiPlatformConfigurationAuthority,
        selected: SelectedProviderConfiguration,
        transport: &RouteTransport,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Build> {
        let client = Client::relayed_route(transport, Limits::for_streaming_inference())
            .ok_or(Build::SharedBinding)?;
        authority.clock = clock;
        authority
            .source
            .prepare()
            .await
            .map_err(|_| Build::Unreachable)?;
        Self::assemble(authority, selected, client, transport)
    }

    #[expect(
        clippy::needless_pass_by_value,
        reason = "The public constructors transfer ownership of the selected configuration and client together."
    )]
    fn assemble(
        local: OpenAiPlatformConfigurationAuthority,
        selected: SelectedProviderConfiguration,
        client: Client,
        transport: &RouteTransport,
    ) -> Result<Self, Build> {
        let config = &local.config;
        if config.local_fixture || config.origin.as_str() != OPENAI_PLATFORM_ORIGIN {
            return Err(Build::NonProductionAuthority);
        }
        let d = local.descriptor();
        let invalid = |_| Build::Configuration;
        let behavior = selected.behavior();
        let context = d.context_contract().ok_or(Build::Configuration)?;
        d.preflight_context_admission_requirement(behavior.context_evidence_requirement)
            .map_err(invalid)?;
        if local
            .selected_configuration(behavior.clone())
            .map_err(|_| Build::Configuration)?
            != selected
            || !behavior.hosted_tools.is_empty()
        {
            return Err(Build::Configuration);
        }
        let ReasoningEffortDisposition::Enabled(effort) = behavior.reasoning_effort else {
            return Err(Build::Configuration);
        };
        let row = crate::registry::models::bundled()
            .map_err(|_| Build::Configuration)?
            .row(
                crate::registry::models::ModelTable::OpenAiApi,
                d.requested_model().as_str(),
            )
            .ok_or(Build::Configuration)?;
        if !row.efforts().contains(&effort) {
            return Err(Build::Configuration);
        }
        let grant =
            platform_generation_grant(local.source.as_ref(), &config.credential, &config.origin)
                .map_err(|_| Build::Configuration)?;
        let bind = |source: Digest| {
            Digest::sha256(
                DigestDomain::ModelBinding,
                2,
                &[
                    b"openai-platform-key-owned-binding",
                    source.bytes(),
                    grant.fingerprint().as_bytes(),
                ],
            )
            .map_err(|_| Build::Configuration)
        };
        let account_binding = bind(local.account)?;
        let credential_authority = bind(local.authority)?;
        let CapacityRule::ProviderReservedInput {
            maximum_projected_input,
            ..
        } = context.capacity().rule()
        else {
            return Err(Build::Configuration);
        };
        let descriptor = descriptor(
            d.requested_model().clone(),
            d.model_family().ok_or(Build::Configuration)?.clone(),
            d.profile().clone(),
            config.storage,
            NonZeroU64::new(maximum_projected_input),
            account_binding,
            credential_authority,
        )
        .map_err(|_| Build::Configuration)?;
        let runtime = RuntimeModelAuthority::new(
            &descriptor,
            account_binding,
            credential_authority,
            grant.generation_number(),
            local.clock.now(),
            None,
        )
        .map_err(|_| Build::Configuration)?;
        let mut bytes = serde_json::to_vec(&(
            "openai-platform-semantic-evidence-v2",
            grant.fingerprint().as_bytes(),
            descriptor.route(),
            &config.origin,
            descriptor.requested_model(),
            descriptor.reported_model(),
            descriptor.model_family(),
            descriptor.profile(),
            descriptor
                .context_contract()
                .map(ContextContract::semantic_identity),
            OPENAI_RESPONSES_ADAPTER_REVISION,
            6,
        ))
        .map_err(|_| Build::Configuration)?;
        bytes.extend_from_slice(&local.admitted_facts);
        let evidence = ProviderSemanticEvidence::new(1, bytes).map_err(|_| Build::Configuration)?;
        let stable = ResolvedProviderAuthorityBinding::new(&descriptor, &runtime, evidence)
            .map_err(|_| Build::Configuration)?;
        let (spec, policy) = match config.storage {
            PlatformStoragePolicy::Stateless => (
                &OPENAI_API,
                ResponsesRequestPolicy::openai_platform_stateless(),
            ),
            PlatformStoragePolicy::StoreResponses => (
                &STORED,
                ResponsesRequestPolicy::openai_platform(
                    ResponsesStoragePolicy::ProviderStored,
                    true,
                    false,
                ),
            ),
        };
        let configuration =
            compile_provider_configuration(&selected, descriptor.clone(), stable, policy)?;
        let slot = CustodySlot::new(spec.account_kind).map_err(|_| Build::Configuration)?;
        let account = IdentityDigest::from_bytes(*account_binding.bytes());
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.account_binding = Some(account);
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(
            crate::auth::CredentialGeneration::new(grant.generation_number())
                .map_err(|_| Build::Configuration)?,
        );
        let key = PlatformKey {
            source: local.source,
            reference: config.credential.clone(),
            origin: config.origin.clone(),
            grant,
            facts,
        };
        let guard = DispatchGuard::new(Arc::new(key), slot, None);
        let mut wire_identity = BTreeMap::new();
        if let PlatformProjectPolicy::Project(id) = &config.project {
            wire_identity.insert("openai-project".into(), id.as_str().to_owned());
        }
        let mut headers = HeaderList::new();
        project_header(&mut headers, &wire_identity).map_err(|_| Build::Configuration)?;
        let origin = Origin::parse(spec.origin).map_err(|_| Build::Configuration)?;
        #[cfg(not(target_arch = "wasm32"))]
        let client = client.with_credential_scope(
            "openai.platform.responses",
            account_binding.bytes(),
            credential_authority.bytes(),
        );
        #[cfg(not(target_arch = "wasm32"))]
        let transport = &RouteTransport::with_client(transport.client(client.clone()));
        let side =
            SideRoute::new(spec, origin, client, transport, guard.for_call()).with_headers(headers);
        let model = RouteModel {
            spec,
            limits: local.http.into(),
            codec: codec::for_api(spec.api).ok_or(Build::SharedBinding)?,
            guard,
            transport: transport.clone(),
            endpoint: None,
            model: descriptor.requested_model().as_str().into(),
            descriptor,
            max_output: NonZeroU32::new(row.max_tokens()).ok_or(Build::Configuration)?,
            auto_compact: None,
            account,
            account_binding,
            credential_authority,
            wire_identity,
            extensions: serde_json::Map::new(),
            lineage: plakous_model::SessionLineage::Root,
            authority_valid_for: None,
            configuration: None,
        };
        Ok(Self {
            model: Arc::new(model),
            configuration,
            clock: local.clock,
            side: Arc::new(side),
        })
    }
    pub async fn configured(
        self: Arc<Self>,
    ) -> Result<ConfiguredLanguageModel, OpenAiPlatformResolveError> {
        let runtime = self
            .model
            .clone()
            .revalidate_runtime_authority(self.clock.now())
            .await?;
        Ok(ConfiguredLanguageModel::new(
            &StandardIntegrationAuthority::release_owned(),
            self.model.clone(),
            self.configuration.clone(),
            runtime,
        )?)
    }
    pub fn retrieval(&self, effort: Option<&'static str>) -> OpenAiRetrieval {
        OpenAiRetrieval {
            route: self.side.clone(),
            model: self.model.model.clone(),
            effort,
            codex: false,
        }
    }
    pub fn images(&self) -> OpenAiImages {
        OpenAiImages(self.side.clone())
    }
}
