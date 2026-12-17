//! The shared catalog admits rows. Keep the document only for sharing and display metadata.
use super::{
    CODEX_CREDENTIAL_HEADERS, CODEX_OAUTH, CodexSubscriptionCredentialManager as Manager,
    NativeCodexAuthError as Error, OPENAI_CODEX_REFERENCE_CLIENT_VERSION as VERSION,
};
use super::{
    CodexImages, CodexRetrieval, OPENAI_CODEX_COMPATIBILITY_PROFILE_ID as PROFILE,
    OPENAI_CODEX_SOURCE_REVISION as SOURCE,
};
use crate::auth::{
    CompatibilityDrift,
    custody::{
        AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture,
        CustodySlot, ExpectedFence, IdentityDigest, RefreshRequest, login,
    },
    subscription_limit::CatalogRequestDispatch,
};
use crate::exchange::time::Instant;
use crate::exchange::{
    family::Client,
    lookup::{self, LookupBudget},
};
pub use crate::oauth::catalog::ToolMode as CodexCatalogToolMode;
use crate::oauth::catalog::{self, Catalog, CatalogError, Receipt, Row};
use crate::routes::openai_api::StandardOpenAiHttpConfig;
use crate::routes::openai_api::{
    OPENAI_RESPONSES_ADAPTER_REVISION as ADAPTER,
    ResponsesProviderConfigurationError as ConfigError,
};
use crate::transport::{
    Failure, HeaderMap, HeaderName, HeaderValue, Method, Request, RouteTransport, StatusCode,
    sensitive_header_value,
};
use crate::{
    codec::{self, side::SideRoute},
    dispatch::DispatchGuard,
    registry::HeaderList,
    seam::RouteModel,
};
use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate, CapacityRule,
    CompiledProviderConfiguration, ContextContract, ContextEvidenceSource, CountCertificateKind,
    Digest, DigestDomain, EvidenceFreshness, FactProvenance, FactSource, FeatureSupport,
    LanguageModel, MeasurementCertificate, ModelAdapterProfileId, ModelFamilyId, ModelId,
    NamespaceId, ProtocolId, ProviderConfigurationError, ReasoningEffortDisposition,
    ResolvedModelDescriptor, ResolvedProviderAuthorityBinding, RouteId, RuntimeModelAuthority,
    SelectedProviderConfiguration, StandardIntegrationAuthority, Support, Timestamp,
    ToolPresentationMode,
};
use plakous_model::{Clock, ReasoningEffort};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    num::{NonZeroU8, NonZeroU32},
    sync::{Arc, Mutex},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CodexCatalogVisibility {
    List,
    Hide,
    None,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CodexCatalogSnapshot {
    pub account_binding: String,
    pub selection_epoch: String,
    pub source_revision: String,
    pub observed_at: u64,
    pub expires_at: u64,
    pub document: String,
}
impl CodexCatalogSnapshot {
    pub fn revision() -> String {
        format!("58a34cdec07973026e933ce8ee6d436df11d22b9/{VERSION}")
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodexCatalogCapacityFacts {
    context: Option<NonZeroU32>,
    max: Option<NonZeroU32>,
    percent: NonZeroU8,
    compact: Option<NonZeroU32>,
}
impl CodexCatalogCapacityFacts {
    pub const fn context_window(self) -> Option<NonZeroU32> {
        self.context
    }
    pub const fn max_context_window(self) -> Option<NonZeroU32> {
        self.max
    }
    pub const fn effective_context_window_percent(self) -> NonZeroU8 {
        self.percent
    }
    pub const fn auto_compact_token_limit(self) -> Option<NonZeroU32> {
        self.compact
    }
}
#[derive(Debug, Eq, PartialEq)]
pub struct CodexCatalogServiceTier {
    id: String,
    name: String,
    description: String,
}
impl CodexCatalogServiceTier {
    pub fn id(&self) -> &str {
        &self.id
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn description(&self) -> &str {
        &self.description
    }
}
#[derive(Debug, Eq, PartialEq)]
pub struct CodexCatalogEntry {
    row: Row,
    capacity: CodexCatalogCapacityFacts,
    tiers: Vec<CodexCatalogServiceTier>,
    efforts: Vec<ReasoningEffort>,
}
fn effort(name: &str) -> Option<ReasoningEffort> {
    Some(match name {
        "low" => ReasoningEffort::Low,
        "medium" => ReasoningEffort::Medium,
        "high" => ReasoningEffort::High,
        "xhigh" => ReasoningEffort::XHigh,
        "max" => ReasoningEffort::Max,
        "ultra" => ReasoningEffort::Ultra,
        _ => return None,
    })
}
impl CodexCatalogEntry {
    fn new(row: Row, raw: &Value) -> Result<Self, Error> {
        let number = |key: &str| {
            u32::try_from(raw[key].as_u64()?)
                .ok()
                .and_then(NonZeroU32::new)
        };
        let capacity = CodexCatalogCapacityFacts {
            context: number("context_window"),
            max: number("max_context_window"),
            percent: u8::try_from(
                raw["effective_context_window_percent"]
                    .as_u64()
                    .unwrap_or(95),
            )
            .ok()
            .and_then(NonZeroU8::new)
            .ok_or(Error::Catalog)?,
            compact: number("auto_compact_token_limit"),
        };
        let tiers = raw["service_tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| {
                let id = t["id"].as_str()?.to_owned();
                if !row.service_tiers.contains(&id) {
                    return None;
                }
                Some(CodexCatalogServiceTier {
                    name: t["name"].as_str().unwrap_or(&id).into(),
                    description: t["description"].as_str().unwrap_or_default().into(),
                    id,
                })
            })
            .collect();
        let efforts = row.reasoning.iter().filter_map(|s| effort(s)).collect();
        Ok(Self {
            row,
            capacity,
            tiers,
            efforts,
        })
    }
    pub fn model_id(&self) -> &str {
        &self.row.model
    }
    pub const fn visibility(&self) -> Option<CodexCatalogVisibility> {
        Some(if self.row.listed {
            CodexCatalogVisibility::List
        } else {
            CodexCatalogVisibility::Hide
        })
    }
    pub const fn tool_mode(&self) -> Option<CodexCatalogToolMode> {
        Some(self.row.tool_mode)
    }
    pub const fn uses_responses_lite(&self) -> bool {
        self.row.lite
    }
    pub const fn capacity_facts(&self) -> CodexCatalogCapacityFacts {
        self.capacity
    }
    pub fn reasoning_effort_options(&self) -> &[ReasoningEffort] {
        &self.efforts
    }
    pub fn default_reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.row.default_reasoning.as_deref().and_then(effort)
    }
    pub fn service_tiers(&self) -> &[CodexCatalogServiceTier] {
        &self.tiers
    }
    pub fn default_service_tier(&self) -> Option<&str> {
        self.row.default_service_tier.as_deref()
    }
}
pub struct CodexModelCatalog {
    entries: Vec<CodexCatalogEntry>,
    drift: BTreeMap<String, CompatibilityDrift>,
    visibility: BTreeMap<String, CodexCatalogVisibility>,
}
impl CodexModelCatalog {
    pub fn entries(&self) -> &[CodexCatalogEntry] {
        &self.entries
    }
    pub const fn drifted_models(&self) -> &BTreeMap<String, CompatibilityDrift> {
        &self.drift
    }
    pub fn drifted_visibility(&self, model: &str) -> Option<CodexCatalogVisibility> {
        self.visibility.get(model).copied()
    }
}
impl From<CatalogError> for Error {
    fn from(error: CatalogError) -> Self {
        match error {
            CatalogError::Drift(reason) => Self::CompatibilityDrift(reason),
            CatalogError::Invalid => Self::CatalogDocument,
            CatalogError::Changed => Self::SelectionChanged,
            _ => Self::Catalog,
        }
    }
}
struct Read {
    catalog: Catalog,
    snapshot: CodexCatalogSnapshot,
    facts: AccountFacts,
}
pub struct CodexModelResolutionEvidence {
    descriptor: ResolvedModelDescriptor,
    account: Digest,
    authority: Digest,
    generation: u64,
    selection: Digest,
    route: Digest,
    observed: Timestamp,
    expires: Timestamp,
    row: Row,
}
impl CodexModelResolutionEvidence {
    pub const fn account_fingerprint(&self) -> Digest {
        self.account
    }
    pub const fn credential_authority_binding(&self) -> Digest {
        self.authority
    }
    pub const fn selected_credential_generation(&self) -> u64 {
        self.generation
    }
    pub const fn credential_selection_epoch(&self) -> Digest {
        self.selection
    }
    pub const fn route_fingerprint(&self) -> Digest {
        self.route
    }
    pub const fn adapter_revision(&self) -> &'static str {
        ADAPTER
    }
    pub const fn catalog_observed_at(&self) -> Timestamp {
        self.observed
    }
    pub const fn catalog_expires_at(&self) -> Timestamp {
        self.expires
    }
    pub fn content_filter_guidance(&self) -> Option<&str> {
        self.row.guidance.as_deref()
    }
    pub const fn tool_mode(&self) -> Option<CodexCatalogToolMode> {
        Some(self.row.tool_mode)
    }
    pub fn validated_descriptor(
        &self,
    ) -> Result<&ResolvedModelDescriptor, ProviderConfigurationError> {
        self.descriptor
            .binding_digest()
            .map_err(|_| ProviderConfigurationError::Identity)?;
        Ok(&self.descriptor)
    }
    fn new(read: &Read, receipt: &Receipt) -> Result<Self, Box<dyn std::error::Error>> {
        let facts = &read.facts;
        let digest = |id: Option<IdentityDigest>, version| {
            login::binding_digest(id.ok_or(Error::Binding)?, version).ok_or(Error::Binding)
        };
        let account = digest(facts.account_binding, 1)?;
        let authority = digest(facts.credential_authority, 1)?;
        let selection = digest(facts.selection_epoch_digest, 2)?;
        let generation = facts.generation.ok_or(Error::Binding)?.get();
        let observed = Timestamp::new(read.snapshot.observed_at, 0)?;
        let expires = Timestamp::new(receipt.expires_at(), 0)?;
        let row = receipt.row();
        let window = row.window;
        let route = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                CODEX_OAUTH.route.as_bytes(),
                PROFILE.as_bytes(),
                SOURCE.as_bytes(),
                ADAPTER.as_bytes(),
                account.bytes(),
                authority.bytes(),
                row.model.as_bytes(),
                &window.context.to_be_bytes(),
                &window.projected.to_be_bytes(),
                &window.auto_compact.unwrap_or_default().to_be_bytes(),
            ],
        )?;
        let binding = RuntimeModelAuthority::authority_class_for(account, authority)?;
        let freshness = EvidenceFreshness::new(observed, Some(expires))?;
        let release = StandardIntegrationAuthority::release_owned();
        let capacity = CapacityCertificate::reference_client_envelope(
            &release,
            "codex-authenticated-catalog-input-envelope",
            "codex-reference-input-envelope-v2",
            CapacityRule::ProviderReservedInput {
                reported_context_window: Some(u64::from(window.context)),
                maximum_projected_input: window.projected,
                auto_compact_input: window.auto_compact,
            },
            binding,
            freshness,
            route,
            SOURCE,
        )?;
        let revision = "codex-complete-input-utf8-bytes-div4-encrypted-v6";
        let measurement = MeasurementCertificate::standard(
            &release,
            "codex-complete-input-token-upper-bound",
            revision,
            "ceil-utf8-wire-bytes-div-4-compaction-reasoning-length",
            revision,
            ContextEvidenceSource::AuthenticatedDiscovery,
            CountCertificateKind::ReferenceClientEnvelopeUpperBound {
                catalog_receipt: route,
            },
            Some(binding),
            freshness,
        )?;
        let record = CODEX_OAUTH.record;
        let context = ContextContract::new(
            ProtocolId::new(record.family)?,
            record.accounting_revision,
            record.projection_revision,
            "reference-client-envelope-no-output-authority-v1",
            capacity,
            vec![measurement],
        )?;
        let support = FeatureSupport::new(
            Support::Native,
            CapabilityConstraints::default(),
            FactProvenance::new(FactSource::RouteEvidence, observed, Some(expires)),
        );
        let mut features = BTreeMap::new();
        for (cap, enabled) in [
            (Capability::Streaming, true),
            (Capability::Tools, true),
            (Capability::ParallelTools, !row.lite),
            (Capability::ImageInput, row.image),
            (Capability::Reasoning, true),
        ] {
            if enabled {
                features.insert(cap, support.clone());
            }
        }
        let namespaces = BTreeMap::from([(NamespaceId::new("plakous.compaction")?, support)]);
        let model = ModelId::new(&row.model)?;
        let descriptor = ResolvedModelDescriptor::new(
            &release,
            ProtocolId::new(CODEX_OAUTH.protocol)?,
            RouteId::new(CODEX_OAUTH.route)?,
            model.clone(),
            Some(model),
            Some(ModelFamilyId::new(record.family)?),
            ModelAdapterProfileId::new(PROFILE)?,
            CapabilitySet::new(features, namespaces),
        )
        .with_context_contract(context);
        Ok(Self {
            descriptor,
            account,
            authority,
            generation,
            selection,
            route,
            observed,
            expires,
            row: row.clone(),
        })
    }
}
pub fn compile_codex_subscription_configuration(
    selected: &SelectedProviderConfiguration,
    authority: &RuntimeModelAuthority,
    evidence: &CodexModelResolutionEvidence,
) -> Result<CompiledProviderConfiguration, ConfigError> {
    use crate::families::responses::{ResponsesRequestPolicy, compile_provider_configuration};
    let route = selected.route();
    let row = &evidence.row;
    if route.protocol().as_str() != CODEX_OAUTH.protocol
        || route.route().as_str() != CODEX_OAUTH.route
        || route.integration_profile().as_str() != PROFILE
        || route.integration_revision().as_str() != ADAPTER
        || route.auth_profile().as_str() != PROFILE
        || route.auth_revision().as_str() != SOURCE
        || route.authority_class().as_str() != "oauth-subscription"
        || route.credential_selection().as_str() != "primary"
    {
        return Err(ConfigError::PolicyMismatch("provider_route"));
    }
    let behavior = selected.behavior();
    if !row
        .reasoning
        .iter()
        .filter_map(|s| effort(s))
        .any(|e| behavior.reasoning_effort == ReasoningEffortDisposition::Enabled(e))
    {
        return Err(ConfigError::PolicyMismatch("reasoning_effort"));
    }
    let has = |name: &str| {
        behavior
            .tools
            .iter()
            .any(|tool| tool.definition().name().as_str() == name)
    };
    let controls = has("exec") && has("wait");
    let exact = controls && behavior.tools.len() == 2;
    let direct = behavior.tool_mode == ToolPresentationMode::Direct
        && (exact || (!has("exec") && !has("wait")));
    let admitted = match row.tool_mode {
        CodexCatalogToolMode::Direct => direct,
        CodexCatalogToolMode::CodeModeOnly => {
            direct || (exact && behavior.tool_mode == ToolPresentationMode::LocalCompositionOnly)
        }
        CodexCatalogToolMode::CodeMode => {
            controls && !exact && behavior.tool_mode == ToolPresentationMode::LocalComposition
        }
    };
    if !admitted {
        return Err(ConfigError::PolicyMismatch("tools"));
    }
    let semantic = crate::auth::native_auth::semantic_provider_evidence(
        7,
        &(
            ADAPTER,
            SOURCE,
            evidence.route,
            row.tool_mode,
            row.lite,
            &row.guidance,
        ),
    )?;
    let stable = ResolvedProviderAuthorityBinding::new(&evidence.descriptor, authority, semantic)?;
    let include = "reasoning.encrypted_content";
    let policy = if row.lite {
        ResponsesRequestPolicy::openai_codex_lite(include)
    } else {
        ResponsesRequestPolicy::openai_codex(true, true, include)
    };
    compile_provider_configuration(selected, evidence.descriptor.clone(), stable, policy)
}
type Resolved = (
    Arc<dyn LanguageModel>,
    CodexModelResolutionEvidence,
    CodexRetrieval,
    CodexImages,
);
pub struct CodexModelResolver {
    manager: Arc<Manager>,
    client: Client,
    config: StandardOpenAiHttpConfig,
    transport: RouteTransport,
    retries: bool,
    read: Mutex<Option<Read>>,
    #[cfg(not(target_arch = "wasm32"))]
    observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
}
fn catalog_path() -> String {
    format!("/backend-api/codex/models?client_version={VERSION}")
}

fn catalog_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("accept", HeaderValue::from_static("application/json"));
    headers.insert("originator", HeaderValue::from_static("plak"));
    headers.insert(
        "user-agent",
        HeaderValue::from_static(crate::transport::identity::client_identity().user_agent()),
    );
    headers
}

#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub fn catalog_probe() -> crate::auth::custody::ProbeRead {
    crate::auth::custody::ProbeRead::new(CODEX_OAUTH.origin, catalog_path(), catalog_headers())
}

impl CodexModelResolver {
    pub fn resolve_with_evidence(
        &self,
        model: &str,
    ) -> Result<(Arc<dyn LanguageModel>, CodexModelResolutionEvidence), Error> {
        let (model, evidence, _, _) = self.resolve_with_retrieval(model)?;
        Ok((model, evidence))
    }

    pub fn resolve_with_retrieval(&self, model: &str) -> Result<Resolved, Error> {
        let read = self.read.lock().map_err(|_| Error::Coordination)?;
        let read = read.as_ref().ok_or(Error::Catalog)?;
        let manager = &self.manager;
        let receipt = read.catalog.admit(model, manager.clock.now().seconds())?;
        let evidence =
            CodexModelResolutionEvidence::new(read, &receipt).map_err(|_| Error::Catalog)?;
        let spec = if receipt.row().lite {
            &super::LITE
        } else {
            &CODEX_OAUTH
        };
        let auto_compact = receipt.row().window.auto_compact;
        let login = AdmittedLogin {
            custodian: manager.custodian()?,
            clock: manager.clock.clone(),
            receipt,
        };
        let guard = DispatchGuard::new(Arc::new(login), manager.slot.clone(), manager.gate.clone());
        let origin = crate::transport::Origin::parse(spec.origin).map_err(|_| Error::Validation)?;
        #[cfg(not(target_arch = "wasm32"))]
        let client = self
            .client
            .clone()
            .with_observer(self.observer.clone())
            .with_credential_scope(
                spec.route,
                evidence.account.bytes(),
                evidence.authority.bytes(),
            );
        #[cfg(all(not(target_arch = "wasm32"), feature = "fault-injection"))]
        let client = if manager.origin == origin {
            client
        } else {
            client
                .clone()
                .with_test_dial_override(origin.clone(), manager.origin.clone(), client)
        };
        #[cfg(target_arch = "wasm32")]
        let client = self.client.clone();
        let mut headers = HeaderList::new();
        super::base_headers(&mut headers).map_err(|_| Error::Validation)?;
        let side = Arc::new(
            SideRoute::new(
                spec,
                origin,
                client.clone(),
                &self.transport,
                guard.for_call(),
            )
            .with_headers(headers),
        );
        let route = RouteModel {
            spec,
            limits: self.config.into(),
            codec: codec::for_api(spec.api).ok_or(Error::Validation)?,
            guard,
            #[cfg(target_arch = "wasm32")]
            transport: self.transport.clone(),
            #[cfg(not(target_arch = "wasm32"))]
            transport: RouteTransport::with_client(client),
            endpoint: None,
            descriptor: evidence.descriptor.clone(),
            model: model.into(),
            max_output: NonZeroU32::MAX,
            auto_compact,
            account: read.facts.account_binding.ok_or(Error::Unavailable)?,
            account_binding: evidence.account,
            credential_authority: evidence.authority,
            wire_identity: BTreeMap::new(),
            extensions: serde_json::Map::new(),
            lineage: plakous_model::SessionLineage::Root,
            authority_valid_for: None,
            configuration: None,
        };
        Ok((
            Arc::new(route),
            evidence,
            CodexRetrieval {
                route: side.clone(),
                model: model.into(),
                codex: true,
                effort: None,
            },
            CodexImages(side),
        ))
    }
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        manager: Arc<Manager>,
        client: Client,
        config: StandardOpenAiHttpConfig,
    ) -> Result<Self, Error> {
        Ok(Self {
            manager,
            client,
            config,
            transport: RouteTransport::direct(),
            retries: true,
            read: Mutex::new(None),
            observer: None,
        })
    }
    #[cfg(target_arch = "wasm32")]
    pub fn with_gateway(
        manager: Arc<Manager>,
        transport: &RouteTransport,
        config: StandardOpenAiHttpConfig,
    ) -> Result<Self, Error> {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or(Error::Unavailable)?;
        Ok(Self {
            manager,
            client,
            config,
            transport: transport.clone(),
            retries: true,
            read: Mutex::new(None),
        })
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[must_use]
    pub fn with_inference_observer(
        mut self,
        observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
    ) -> Self {
        self.observer = observer;
        self
    }
    #[must_use]
    pub const fn without_catalog_retries(mut self) -> Self {
        self.retries = false;
        self
    }
    pub fn catalog_snapshot(&self) -> Option<CodexCatalogSnapshot> {
        Some(self.read.lock().ok()?.as_ref()?.snapshot.clone())
    }
    pub async fn adopt_catalog(
        &self,
        snapshot: &CodexCatalogSnapshot,
    ) -> Result<CodexModelCatalog, Error> {
        let facts = self.manager.observe().await?;
        self.install(snapshot.clone(), facts)
    }
    fn install(
        &self,
        snapshot: CodexCatalogSnapshot,
        facts: AccountFacts,
    ) -> Result<CodexModelCatalog, Error> {
        let now = self.manager.clock.now().seconds();
        if snapshot.source_revision != CodexCatalogSnapshot::revision()
            || snapshot.observed_at.checked_add(catalog::TTL) != Some(snapshot.expires_at)
            || !(snapshot.observed_at..snapshot.expires_at).contains(&now)
            || facts.slot != self.manager.slot
            || snapshot.account_binding != facts.account_binding.ok_or(Error::Unavailable)?.to_hex()
            || snapshot.selection_epoch
                != facts
                    .selection_epoch_digest
                    .ok_or(Error::Unavailable)?
                    .to_hex()
        {
            return Err(Error::Catalog);
        }
        let catalog = Catalog::decode(snapshot.document.as_bytes(), &facts, snapshot.observed_at)?;
        let raw: Value =
            serde_json::from_str(&snapshot.document).map_err(|_| Error::CatalogDocument)?;
        let mut entries = Vec::new();
        let mut drift = BTreeMap::new();
        let mut visibility = BTreeMap::new();
        for item in raw["models"].as_array().into_iter().flatten() {
            let Some(id) = item["slug"].as_str() else {
                continue;
            };
            match catalog.admit(id, now) {
                Ok(receipt) => entries.push(CodexCatalogEntry::new(receipt.row().clone(), item)?),
                Err(CatalogError::Drift(reason)) => {
                    drift.insert(id.into(), reason);
                    visibility.insert(
                        id.into(),
                        match item["visibility"].as_str() {
                            Some("list") => CodexCatalogVisibility::List,
                            Some("hide") => CodexCatalogVisibility::Hide,
                            _ => CodexCatalogVisibility::None,
                        },
                    );
                }
                _ => (),
            }
        }
        entries.sort_by_key(|e| e.row.priority);
        *self.read.lock().map_err(|_| Error::Coordination)? = Some(Read {
            catalog,
            snapshot,
            facts,
        });
        Ok(CodexModelCatalog {
            entries,
            drift,
            visibility,
        })
    }
    pub async fn refresh_catalog(&self) -> Result<CodexModelCatalog, Error> {
        let manager = &self.manager;
        let slot = &manager.slot;
        let custodian = manager.custodian()?;
        let before = custodian.facts(slot).await?;
        let expected = before.expected_fence().ok_or(Error::Unavailable)?;
        let facts = custodian
            .refresh(slot, RefreshRequest::IfDue { expected })
            .await?;
        if before.account_binding != facts.account_binding
            || before.selection_epoch_digest != facts.selection_epoch_digest
            || before.credential_authority != facts.credential_authority
        {
            return Err(Error::SelectionChanged);
        }
        let fence = facts.expected_fence().ok_or(Error::Unavailable)?;
        let mut fields = custodian.fields(slot, &fence).await?;
        let _hold = fields.take_hold();
        if !fields.names().eq(CODEX_CREDENTIAL_HEADERS.iter().copied()) {
            return Err(Error::CatalogCredential);
        }
        let mut headers = catalog_headers();
        for (name, field) in fields {
            headers.insert(
                HeaderName::from_static(name),
                sensitive_header_value(field.into_header_bytes())
                    .map_err(|_| Error::CatalogCredential)?,
            );
        }
        let request = Request::new(
            manager.origin.clone(),
            Method::GET,
            &catalog_path(),
            headers,
            crate::transport::Bytes::new(),
            self.client.limits(),
        )
        .map_err(|_| Error::Validation)?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let budget = if self.retries {
            LookupBudget::from_deadline(deadline)
        } else {
            LookupBudget::single_attempt(deadline)
        };
        let mut dispatch = CatalogRequestDispatch::new(manager.gate.clone());
        let reply = lookup::get_with_dispatch(
            &self.client,
            request,
            budget,
            catalog::LIMIT,
            &mut |failure| {
                dispatch
                    .observe(failure.map(Failure::transmission))
                    .map_err(|_| lookup::LookupError::DispatchDenied)
            },
        )
        .await
        .map_err(Error::Lookup)?;
        if reply.status != StatusCode::OK {
            return Err(Error::Provider);
        }
        if !reply
            .headers
            .get(&HeaderName::from_static("content-type"))
            .and_then(|v| v.to_str().ok())
            .is_some_and(crate::auth::oauth_orchestrator::is_json_media_type)
        {
            return Err(Error::CatalogMediaType);
        }
        let observed_at = manager.clock.now().seconds();
        self.install(
            CodexCatalogSnapshot {
                account_binding: fence.account_binding.to_hex(),
                selection_epoch: facts
                    .selection_epoch_digest
                    .ok_or(Error::Unavailable)?
                    .to_hex(),
                source_revision: CodexCatalogSnapshot::revision(),
                observed_at,
                expires_at: observed_at.saturating_add(catalog::TTL),
                document: std::str::from_utf8(&reply.body)
                    .map_err(|_| Error::CatalogDocument)?
                    .into(),
            },
            facts,
        )
    }
}

struct AdmittedLogin {
    custodian: Arc<dyn CredentialCustodian>,
    clock: Arc<dyn Clock>,
    receipt: Receipt,
}
impl AdmittedLogin {
    fn check(&self, facts: AccountFacts) -> Result<AccountFacts, CustodyError> {
        if self.receipt.continues(&facts, self.clock.now().seconds()) {
            Ok(facts)
        } else {
            Err(CustodyError::AccountChanged)
        }
    }
}
impl CredentialCustodian for AdmittedLogin {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.facts(slot).await?) })
    }
    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.refresh(slot, request).await?) })
    }
    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            self.custodian.fields(slot, expected).await
        })
    }
}
