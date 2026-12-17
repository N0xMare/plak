//! The account's authenticated catalog admits a model; one resolution builds
//! its descriptor, evidence and [`RouteModel`] from the admitted row.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate, CapacityRule,
    CompiledProviderConfiguration, ContextContract, ContextEvidenceSource, CountCertificateKind,
    Digest, DigestDomain, EvidenceFreshness, FactProvenance, FactSource, FeatureSupport,
    LanguageModel, MeasurementCertificate, ModelAdapterProfileId, ModelFamilyId, ModelId,
    ProtocolId, ProviderConfigurationError, ReasoningEffortDisposition, ResolvedModelDescriptor,
    ResolvedProviderAuthorityBinding, RouteId, RuntimeAdmissionWitness, RuntimeModelAuthority,
    SelectedProviderConfiguration, StandardIntegrationAuthority, Support, Timestamp,
    ToolPresentationMode,
};
use serde::{Deserialize, Serialize};

use super::login::{AUTHORITY, SELECTION, SUBJECT};
use super::{
    ADAPTER_REVISION as ADAPTER, CREDENTIAL_HEADERS, MODELS_PATH, ORIGIN, PROTOCOL,
    REFERENCE_CLIENT_VERSION, ROUTE, SPEC, XAI_GROK_BUILD_SOURCE_REVISION,
    XAI_GROK_COMPATIBILITY_PROFILE as PROFILE, XAI_GROK_OPENCODE_SOURCE_REVISION, XaiImages,
    XaiNativeAuthError as Error, XaiNativeAuthManager, XaiRetrieval, enrollment,
};
use crate::auth::custody::{AccountFacts, RefreshRequest};
use crate::auth::subscription_limit::CatalogRequestDispatch;
use crate::codec::responses::{
    ResponsesProviderConfigurationError as ConfigError, ResponsesStreamLimits,
    configuration::compile_provider_configuration,
};
use crate::codec::side::{SideRoute, lowest_effort};
use crate::dispatch::Client;
use crate::dispatch::DispatchGuard;
use crate::dispatch::lookup::Instant;
use crate::dispatch::lookup::{self, LookupBudget};
use crate::oauth::catalog::{self, Catalog, Receipt};
use crate::registry::HeaderList;
use crate::registry::models::SuperGrokRow;
use crate::routes::custodied;
use crate::routes::custodied::AdmittedLogin;
use crate::seam::RouteModel;
use crate::transport::{
    Failure, HeaderMap, HeaderName, HeaderValue, Method, Origin, Request, RouteTransport,
    StatusCode, sensitive_header_value,
};

const FAMILY: &str = "responses-family";
const FEATURE_REVISION: &str = "plak-xai-subscription-feature-matrix-v8";
const MEASUREMENT_ID: &str = "xai-grok-responses-upper-bound";
const MEASUREMENT_REVISION: &str = "release-2026-08-10-r3";

/// Dispatch bounds of a `SuperGrok` route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StandardXaiHttpConfig {
    operation_timeout: Duration,
    event_channel_capacity: usize,
    responses_limits: ResponsesStreamLimits,
}

impl Default for StandardXaiHttpConfig {
    fn default() -> Self {
        Self {
            operation_timeout: Duration::from_secs(120),
            event_channel_capacity: 64,
            responses_limits: ResponsesStreamLimits::default(),
        }
    }
}

impl StandardXaiHttpConfig {
    /// Explicit nonzero bounds.
    ///
    /// # Errors
    /// Refuses a zero timeout or capacity.
    pub fn new(
        operation_timeout: Duration,
        event_channel_capacity: usize,
        responses_limits: ResponsesStreamLimits,
    ) -> Result<Self, Error> {
        if operation_timeout.is_zero() || event_channel_capacity == 0 {
            return Err(Error::Request);
        }
        Ok(Self {
            operation_timeout,
            event_channel_capacity,
            responses_limits,
        })
    }
    /// The bound up to each response head.
    #[must_use]
    pub const fn operation_timeout(self) -> Duration {
        self.operation_timeout
    }
    /// The live event channel capacity.
    #[must_use]
    pub const fn event_channel_capacity(self) -> usize {
        self.event_channel_capacity
    }
    /// The stream bounds.
    #[must_use]
    pub const fn responses_limits(self) -> ResponsesStreamLimits {
        self.responses_limits
    }
}

impl From<StandardXaiHttpConfig> for crate::dispatch::DispatchLimits {
    fn from(config: StandardXaiHttpConfig) -> Self {
        Self {
            head_timeout: config.operation_timeout,
            channel_capacity: config.event_channel_capacity,
            sse: config.responses_limits.sse_limits(),
            max_bytes: config.responses_limits.max_total_bytes(),
            max_events: config.responses_limits.max_events(),
            ..Self::default()
        }
    }
}

/// A catalog document one login read, which a host may share with its other
/// lines of the same login. Adopted again only under the same subject,
/// selection and authority, inside its window.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct XaiCatalogSnapshot {
    /// The account subject it was read for.
    pub account_binding: String,
    /// The login selection epoch it was read under.
    pub selection_epoch: String,
    /// The credential-authority id it was read under.
    pub authority_id: String,
    /// [`Self::revision`] of the build that read it.
    pub source_revision: String,
    /// Its observation, in Unix seconds.
    pub observed_at: u64,
    /// The end of its window, in Unix seconds.
    pub expires_at: u64,
    /// The catalog document.
    pub document: String,
}

impl XaiCatalogSnapshot {
    /// The grammar, model evidence, headers and client version a document
    /// is read under.
    #[must_use]
    pub fn revision() -> String {
        format!(
            "grok-build-afbc0fb-proxy-catalog-v1/5163763e703c319e4554c2f455535c5adb6e51e8/grok-build-2765805-catalog-headers-v4/{REFERENCE_CLIENT_VERSION}"
        )
    }
}

/// The catalog's own facts about one row; never capacity authority alone.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XaiCatalogDiagnosticFacts(NonZeroU32);

impl XaiCatalogDiagnosticFacts {
    /// The context window the catalog reports.
    #[must_use]
    pub const fn reported_context_length(self) -> NonZeroU32 {
        self.0
    }
}

/// One enrolled model the catalog admits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XaiNativeCatalogEntry {
    model: ModelId,
    context: XaiCatalogDiagnosticFacts,
}

impl XaiNativeCatalogEntry {
    #[must_use]
    pub const fn model(&self) -> &ModelId {
        &self.model
    }
    #[must_use]
    pub const fn diagnostics(&self) -> XaiCatalogDiagnosticFacts {
        self.context
    }
}

/// The enrolled models one catalog read admits, and its window.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XaiNativeCatalogReceipt {
    entries: Vec<XaiNativeCatalogEntry>,
    observed_at: Timestamp,
    expires_at: Timestamp,
}

impl XaiNativeCatalogReceipt {
    #[must_use]
    pub fn entries(&self) -> &[XaiNativeCatalogEntry] {
        &self.entries
    }
    #[must_use]
    pub const fn observed_at(&self) -> Timestamp {
        self.observed_at
    }
    #[must_use]
    pub const fn expires_at(&self) -> Timestamp {
        self.expires_at
    }
}

pub(super) struct Read {
    catalog: Catalog,
    snapshot: XaiCatalogSnapshot,
    facts: AccountFacts,
}

/// Credential-free evidence of one resolution, from the same catalog
/// receipt, credential fence and descriptor as its model.
#[derive(Clone, Debug)]
pub struct XaiModelResolutionEvidence {
    descriptor: ResolvedModelDescriptor,
    account: Digest,
    authority: Digest,
    generation: u64,
    selection: String,
    route: String,
    observed: Timestamp,
    expires: Timestamp,
    witness: RuntimeAdmissionWitness,
    context: u32,
    source_revision: &'static str,
}

impl XaiModelResolutionEvidence {
    #[must_use]
    pub const fn account_fingerprint(&self) -> Digest {
        self.account
    }
    #[must_use]
    pub const fn credential_authority_binding(&self) -> Digest {
        self.authority
    }
    #[must_use]
    pub const fn selected_credential_generation(&self) -> u64 {
        self.generation
    }
    #[must_use]
    pub fn credential_selection_epoch(&self) -> &str {
        &self.selection
    }
    #[must_use]
    pub fn route_fingerprint(&self) -> &str {
        &self.route
    }
    #[must_use]
    pub const fn adapter_revision(&self) -> &'static str {
        ADAPTER
    }
    #[must_use]
    pub const fn catalog_observed_at(&self) -> Timestamp {
        self.observed
    }
    #[must_use]
    pub const fn catalog_expires_at(&self) -> Timestamp {
        self.expires
    }
    /// The selected catalog row as runtime admission evidence.
    #[must_use]
    pub const fn runtime_admission_witness(&self) -> &RuntimeAdmissionWitness {
        &self.witness
    }

    /// The descriptor, after checking its binding still digests.
    ///
    /// # Errors
    /// When the descriptor cannot be digested.
    pub fn validated_descriptor(
        &self,
    ) -> Result<&ResolvedModelDescriptor, ProviderConfigurationError> {
        self.descriptor
            .binding_digest()
            .map_err(|_| ProviderConfigurationError::Identity)?;
        Ok(&self.descriptor)
    }

    fn new(
        read: &Read,
        receipt: &Receipt,
        enrolled: &'static SuperGrokRow,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let facts = &read.facts;
        let wire = |key| facts.wire_identity.get(key).ok_or(Error::NotReady);
        let digest = |id: Option<crate::auth::custody::IdentityDigest>| {
            custodied::binding_digest(id.ok_or(Error::NotReady)?, 1).ok_or(Error::NotReady)
        };
        let account = digest(facts.account_binding)?;
        let authority = digest(facts.credential_authority)?;
        let authority_id = wire(AUTHORITY)?;
        let selection = wire(SELECTION)?.clone();
        let generation = facts.generation.ok_or(Error::NotReady)?.get();
        let observed = Timestamp::new(read.snapshot.observed_at, 0)?;
        let expires = Timestamp::new(receipt.expires_at(), 0)?;
        let row = receipt.row();
        let model = ModelId::new(&row.model)?;
        let fingerprint = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                ROUTE.as_bytes(),
                ORIGIN.as_bytes(),
                account.bytes(),
                b"grok-subscription-oauth",
                authority_id.as_bytes(),
            ],
        )?
        .to_string();
        let catalog_receipt = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"plakous-xai/native-catalog-receipt-v1",
                read.snapshot.document.as_bytes(),
                &read.snapshot.observed_at.to_be_bytes(),
                selection.as_bytes(),
                account.bytes(),
                authority.bytes(),
            ],
        )?;
        let release = StandardIntegrationAuthority::release_owned();
        let binding = RuntimeModelAuthority::authority_class_for(account, authority)?;
        let freshness = EvidenceFreshness::new(observed, Some(expires))?;
        let window = u64::from(row.window.context);
        let capacity = CapacityCertificate::reference_client_envelope(
            &release,
            &enrolled.capacity_evidence_id,
            MEASUREMENT_REVISION,
            CapacityRule::ProviderReservedInput {
                reported_context_window: Some(window),
                maximum_projected_input: window,
                auto_compact_input: row.window.auto_compact,
            },
            binding,
            freshness,
            catalog_receipt,
            &enrolled.reference_revision,
        )?;
        let measurement = MeasurementCertificate::standard(
            &release,
            MEASUREMENT_ID,
            MEASUREMENT_REVISION,
            "complete-wire-byte-occurrence-upper-bound",
            "grok-responses-v3",
            ContextEvidenceSource::AuthenticatedDiscovery,
            CountCertificateKind::ReferenceClientEnvelopeUpperBound { catalog_receipt },
            Some(binding),
            freshness,
        )?;
        let record = SPEC.record;
        let context = ContextContract::new(
            ProtocolId::new(FAMILY)?,
            record.accounting_revision,
            record.projection_revision,
            "xai-grok-wire-max-output-v1",
            capacity,
            vec![measurement],
        )?;
        let enrollment_source = if row.model.starts_with("grok-4.7") {
            "reviewed model enrollment source"
        } else {
            "pinned Grok Build source"
        };
        let note = format!(
            "{FEATURE_REVISION}; exact reviewed model {}; application-local function tools only; fixed profile {PROFILE}; pinned OpenCode source {XAI_GROK_OPENCODE_SOURCE_REVISION}; {enrollment_source} {}; non-normative mutable documentation locators: function calling https://docs.x.ai/docs/guides/function-calling, model page https://docs.x.ai/docs/models/grok-build; adapter {ADAPTER}; authenticated exact-ID catalog receipt; user image input; no aliases, hosted tools, other media, structured output, continuation, or catalog-derived context authority; reasoning=route-evidenced model-specific effort table",
            row.model, enrolled.catalog_source_revision,
        );
        let provenance = FactProvenance::new(FactSource::RouteEvidence, observed, Some(expires));
        let features = [
            Capability::Streaming,
            Capability::Tools,
            Capability::ImageInput,
            Capability::Reasoning,
        ]
        .into_iter()
        .map(|capability| {
            let constraints = CapabilityConstraints::new(None, Some(note.clone()));
            let support = FeatureSupport::new(Support::Native, constraints, provenance);
            (capability, support)
        })
        .collect();
        let descriptor = ResolvedModelDescriptor::new(
            &release,
            ProtocolId::new(PROTOCOL)?,
            RouteId::new(ROUTE)?,
            model.clone(),
            Some(model.clone()),
            Some(ModelFamilyId::new(FAMILY)?),
            ModelAdapterProfileId::new(PROFILE)?,
            CapabilitySet::new(features, BTreeMap::new()),
        )
        .with_context_contract(context)
        .with_same_served_models(
            enrolled
                .same_served_models
                .iter()
                .map(ModelId::new)
                .collect::<Result<Vec<_>, _>>()?,
        );
        let witness = RuntimeAdmissionWitness::new(
            "xai.native-selected-catalog-row",
            1,
            serde_json::to_vec(&(
                model.as_str(),
                row.window.context,
                catalog_receipt,
                observed,
                expires,
                generation,
                &selection,
                account,
                authority,
                ROUTE,
                PROTOCOL,
                ADAPTER,
                descriptor.binding_digest()?,
                PROFILE,
            ))?,
        )?;
        Ok(Self {
            descriptor,
            account,
            authority,
            generation,
            selection,
            route: fingerprint,
            observed,
            expires,
            witness,
            context: row.window.context,
            source_revision: &enrolled.catalog_source_revision,
        })
    }
}

/// Compiles a `SuperGrok` selection with the route's request policy.
///
/// # Errors
/// Refuses another route tuple, an effort the model does not offer, and a
/// tool presentation other than direct.
pub fn compile_supergrok_subscription_configuration(
    selected: &SelectedProviderConfiguration,
    authority: &RuntimeModelAuthority,
    evidence: &XaiModelResolutionEvidence,
) -> Result<CompiledProviderConfiguration, ConfigError> {
    #[derive(Serialize)]
    struct Semantic<'a> {
        schema: &'a str,
        evidence_revision: u32,
        adapter_revision: &'a str,
        profile_revision: &'a str,
        feature_revision: &'a str,
        dialect_revision: u32,
        source_revision: &'a str,
        reported_context_length: u32,
    }
    let descriptor = evidence
        .validated_descriptor()
        .map_err(ConfigError::ProviderConfiguration)?
        .clone();
    let route = selected.route();
    let model = route.requested_model().as_str();
    if route.protocol().as_str() != PROTOCOL
        || route.route().as_str() != ROUTE
        || route.integration_profile().as_str() != PROFILE
        || route.integration_revision().as_str() != ADAPTER
        || route.auth_profile().as_str() != PROFILE
        || route.auth_revision().as_str() != XAI_GROK_BUILD_SOURCE_REVISION
        || route.authority_class().as_str() != "oauth-subscription"
        || route.credential_selection().as_str() != "primary"
        || enrollment(model).is_none()
        || descriptor.requested_model() != route.requested_model()
    {
        return Err(ConfigError::PolicyMismatch("provider_route"));
    }
    let behavior = selected.behavior();
    if !super::subscription_model_reasoning_effort_options(model)
        .iter()
        .any(|effort| behavior.reasoning_effort == ReasoningEffortDisposition::Enabled(*effort))
    {
        return Err(ConfigError::PolicyMismatch("reasoning_effort"));
    }
    if behavior.tool_mode != ToolPresentationMode::Direct {
        return Err(ConfigError::PolicyMismatch("tool_mode"));
    }
    let semantic = custodied::semantic_provider_evidence(
        2,
        &Semantic {
            schema: "plakous-xai/supergrok-semantic-evidence-v2",
            evidence_revision: 2,
            adapter_revision: ADAPTER,
            profile_revision: PROFILE,
            feature_revision: FEATURE_REVISION,
            dialect_revision: 5,
            source_revision: evidence.source_revision,
            reported_context_length: evidence.context,
        },
    )?;
    let stable = ResolvedProviderAuthorityBinding::new(&descriptor, authority, semantic)?;
    compile_provider_configuration(selected, descriptor, stable, SPEC.compat)
}

type Resolved = (
    Arc<dyn LanguageModel>,
    XaiModelResolutionEvidence,
    XaiRetrieval,
    XaiImages,
);

fn catalog_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        ("accept", "application/json"),
        (
            "user-agent",
            crate::transport::identity::client_identity().user_agent(),
        ),
        ("content-type", "application/json"),
        ("x-xai-token-auth", "xai-grok-cli"),
        ("x-grok-client-version", REFERENCE_CLIENT_VERSION),
        ("x-grok-client-mode", "interactive"),
        ("x-grok-client-identifier", "plakous"),
    ] {
        headers.insert(name, HeaderValue::from_static(value));
    }
    headers
}

/// The Grok Build headers of a side request, after `accept` and
/// `content-type` and before the bearer.
fn side_headers() -> Result<HeaderList, Error> {
    let mut list = HeaderList::new();
    for (name, value) in [
        (
            "user-agent",
            crate::transport::identity::client_identity().user_agent(),
        ),
        ("x-xai-token-auth", "xai-grok-cli"),
        ("x-authenticateresponse", "authenticate-response"),
        ("x-grok-client-version", REFERENCE_CLIENT_VERSION),
        ("x-grok-client-identifier", "plakous"),
        ("x-grok-client-mode", "interactive"),
    ] {
        list.push(&SPEC, name, value).map_err(|_| Error::Request)?;
    }
    Ok(list)
}

impl XaiNativeAuthManager {
    /// The document the last catalog read admitted, for a host's share.
    #[must_use]
    pub fn catalog_snapshot(&self) -> Option<XaiCatalogSnapshot> {
        Some(self.read.lock().ok()?.as_ref()?.snapshot.clone())
    }

    /// Admits a shared document under the login's current facts.
    ///
    /// # Errors
    /// Refuses a document of another login, revision or window.
    pub async fn adopt_catalog(
        &self,
        snapshot: &XaiCatalogSnapshot,
    ) -> Result<XaiNativeCatalogReceipt, Error> {
        let facts = self.observe().await?;
        self.install(snapshot.clone(), facts)
    }

    fn install(
        &self,
        snapshot: XaiCatalogSnapshot,
        facts: AccountFacts,
    ) -> Result<XaiNativeCatalogReceipt, Error> {
        let now = self.clock.now().seconds();
        let wire = |key| facts.wire_identity.get(key).map(String::as_str);
        if snapshot.source_revision != XaiCatalogSnapshot::revision()
            || snapshot.observed_at.checked_add(catalog::TTL) != Some(snapshot.expires_at)
            || !(snapshot.observed_at..snapshot.expires_at).contains(&now)
            || facts.slot != self.slot
            || wire(SUBJECT) != Some(&snapshot.account_binding)
            || wire(SELECTION) != Some(&snapshot.selection_epoch)
            || wire(AUTHORITY) != Some(&snapshot.authority_id)
        {
            return Err(Error::CatalogUnavailable);
        }
        let catalog = Catalog::decode(snapshot.document.as_bytes(), &facts, snapshot.observed_at)?;
        let entries = catalog
            .listed()
            .into_iter()
            .filter(|row| enrollment(&row.model).is_some())
            .map(|row| {
                Ok(XaiNativeCatalogEntry {
                    model: ModelId::new(&row.model)?,
                    context: XaiCatalogDiagnosticFacts(
                        NonZeroU32::new(row.window.context).ok_or(Error::CatalogUnavailable)?,
                    ),
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let receipt = XaiNativeCatalogReceipt {
            entries,
            observed_at: Timestamp::new(snapshot.observed_at, 0)
                .map_err(|_| Error::CatalogUnavailable)?,
            expires_at: Timestamp::new(snapshot.expires_at, 0)
                .map_err(|_| Error::CatalogUnavailable)?,
        };
        *self.read.lock().map_err(|_| Error::CatalogUnavailable)? = Some(Read {
            catalog,
            snapshot,
            facts,
        });
        Ok(receipt)
    }

    /// Reads the account's catalog live, refreshing a due login first.
    ///
    /// # Errors
    /// Refuses a login that changed during the read, and a catalog
    /// exchange or document that fails.
    pub async fn refresh_catalog(&self) -> Result<XaiNativeCatalogReceipt, Error> {
        let slot = &self.slot;
        let custodian = self.custodian()?;
        let before = custodian.facts(slot).await?;
        let expected = before
            .expected_fence()
            .ok_or(Error::of_status(before.status))?;
        let facts = custodian
            .refresh(slot, RefreshRequest::IfDue { expected })
            .await?;
        if before.account_binding != facts.account_binding
            || before.selection_epoch_digest != facts.selection_epoch_digest
            || before.credential_authority != facts.credential_authority
        {
            return Err(Error::SelectionChanged);
        }
        let fence = facts
            .expected_fence()
            .ok_or(Error::of_status(facts.status))?;
        let mut fields = custodian.fields(slot, &fence).await?;
        let _hold = fields.take_hold();
        if !fields.names().eq(CREDENTIAL_HEADERS.iter().copied()) {
            return Err(Error::InvalidStoredCredential);
        }
        let mut headers = catalog_headers();
        for (name, field) in fields {
            headers.insert(
                HeaderName::from_static(name),
                sensitive_header_value(field.into_header_bytes()).map_err(|_| Error::Request)?,
            );
        }
        #[cfg(not(target_arch = "wasm32"))]
        let client = self.client.clone().with_observer(self.observer.clone());
        #[cfg(target_arch = "wasm32")]
        let client = self.client.clone();
        let request = Request::new(
            Origin::parse(ORIGIN).map_err(|_| Error::Request)?,
            Method::GET,
            MODELS_PATH,
            headers,
            crate::transport::Bytes::new(),
            client.limits(),
        )?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let budget = if self.retries {
            LookupBudget::from_deadline(deadline)
        } else {
            LookupBudget::single_attempt(deadline)
        };
        let mut dispatch = CatalogRequestDispatch::new(self.gate.clone());
        let reply =
            lookup::get_with_dispatch(&client, request, budget, catalog::LIMIT, &mut |failure| {
                dispatch
                    .observe(failure.map(Failure::transmission))
                    .map_err(|_| lookup::LookupError::DispatchDenied)
            })
            .await
            .map_err(Error::Lookup)?;
        if reply.status != StatusCode::OK {
            return Err(Error::HttpStatus(reply.status.as_u16()));
        }
        if !reply
            .headers
            .get(&HeaderName::from_static("content-type"))
            .and_then(|v| v.to_str().ok())
            .is_some_and(crate::auth::oauth_orchestrator::is_json_media_type)
        {
            return Err(Error::CatalogUnavailable);
        }
        let observed_at = self.clock.now().seconds();
        let wire = |key| facts.wire_identity.get(key).cloned().ok_or(Error::NotReady);
        let snapshot = XaiCatalogSnapshot {
            account_binding: wire(SUBJECT)?,
            selection_epoch: wire(SELECTION)?,
            authority_id: wire(AUTHORITY)?,
            source_revision: XaiCatalogSnapshot::revision(),
            observed_at,
            expires_at: observed_at.saturating_add(catalog::TTL),
            document: String::from_utf8(reply.body.to_vec())
                .map_err(|_| Error::CatalogUnavailable)?,
        };
        self.install(snapshot, facts)
    }

    /// Resolves `model` against the admitted catalog.
    fn resolve(
        &self,
        model: &str,
        client: Client,
        transport: RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        let enrolled = enrollment(model).ok_or(Error::RequestedModelNotAdmitted)?;
        let read = self.read.lock().map_err(|_| Error::CatalogUnavailable)?;
        let read = read.as_ref().ok_or(Error::CatalogUnavailable)?;
        let receipt = read.catalog.admit(model, self.clock.now().seconds())?;
        let evidence = XaiModelResolutionEvidence::new(read, &receipt, enrolled)
            .map_err(|_| Error::CatalogUnavailable)?;
        let window = u64::from(receipt.row().window.context);
        let account = read.facts.account_binding.ok_or(Error::NotReady)?;
        let login = AdmittedLogin {
            custodian: self.custodian()?,
            clock: self.clock.clone(),
            receipt,
            bearer_only: true,
        };
        let guard = DispatchGuard::new(Arc::new(login), self.slot.clone(), self.gate.clone());
        let origin = Origin::parse(ORIGIN).map_err(|_| Error::Request)?;
        let side = Arc::new(
            SideRoute::new(&SPEC, origin, client, &transport, guard.for_call())
                .with_headers(side_headers()?),
        );
        let route = RouteModel {
            spec: &SPEC,
            limits: config.into(),
            codec: crate::codec::for_api(SPEC.api).ok_or(Error::Request)?,
            guard,
            transport,
            endpoint: None,
            descriptor: evidence.descriptor.clone(),
            model: model.into(),
            max_output: NonZeroU32::new(enrolled.max_tokens).ok_or(Error::Model)?,
            auto_compact: enrolled
                .auto_compact_percent
                .map(|percent| window * percent / 100),
            account,
            account_binding: evidence.account,
            credential_authority: evidence.authority,
            wire_identity: BTreeMap::new(),
            extensions: serde_json::Map::new(),
            lineage: plakous_model::SessionLineage::Root,
            authority_valid_for: None,
            configuration: None,
        };
        let retrieval = XaiRetrieval {
            route: side.clone(),
            model: model.into(),
            effort: lowest_effort(&enrolled.efforts),
        };
        Ok((Arc::new(route), evidence, retrieval, XaiImages(side)))
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn resolve_native(
        &self,
        model: &str,
        client: &Client,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        let (account, authority) = {
            let read = self.read.lock().map_err(|_| Error::CatalogUnavailable)?;
            let facts = &read.as_ref().ok_or(Error::CatalogUnavailable)?.facts;
            (facts.account_binding, facts.credential_authority)
        };
        let (Some(account), Some(authority)) = (account, authority) else {
            return Err(Error::NotReady);
        };
        let client = client.with_credential_scope(ROUTE, account.as_bytes(), authority.as_bytes());
        let transport = RouteTransport::with_client(client.clone());
        self.resolve(model, client, transport, config)
    }

    /// Reads the catalog live and resolves `model` on `client`.
    ///
    /// # Errors
    /// Refuses a model the catalog or the enrollment does not admit.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn resolve_model_with_retrieval(
        &self,
        model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        enrollment(model).ok_or(Error::RequestedModelNotAdmitted)?;
        self.refresh_catalog().await?;
        self.resolve_native(model, &client, config)
    }

    /// Resolves `model` against the catalog already read or adopted.
    ///
    /// # Errors
    /// Refuses a model the catalog or the enrollment does not admit.
    #[cfg(not(target_arch = "wasm32"))]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the facade awaits every resolution"
    )]
    pub async fn resolve_admitted_model_with_retrieval(
        &self,
        model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        self.resolve_native(model, &client, config)
    }

    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    fn resolve_relayed(
        &self,
        model: &str,
        transport: &RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or(Error::Custodied)?;
        self.resolve(model, client, transport.clone(), config)
    }

    /// Reads the catalog live through the gateway and resolves `model`.
    ///
    /// # Errors
    /// Refuses a model the catalog or the enrollment does not admit.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn resolve_model_with_gateway(
        &self,
        model: &str,
        transport: &RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        enrollment(model).ok_or(Error::RequestedModelNotAdmitted)?;
        self.refresh_catalog().await?;
        self.resolve_relayed(model, transport, config)
    }

    /// Resolves `model` through the gateway against the admitted catalog.
    ///
    /// # Errors
    /// Refuses a model the catalog or the enrollment does not admit.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "the facade awaits every resolution"
    )]
    pub async fn resolve_admitted_model_with_gateway(
        &self,
        model: &str,
        transport: &RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<Resolved, Error> {
        self.resolve_relayed(model, transport, config)
    }
}
