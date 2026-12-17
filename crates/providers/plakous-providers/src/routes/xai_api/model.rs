//! The xAI API key, its route selection and the configured Platform model.
//!
//! The model is a [`RouteModel`] on [`SPEC`] whose custodian is the key
//! source; context is the caller's declared input envelope.

use std::collections::BTreeMap;
use std::fmt;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

pub use crate::auth::api_key::ApiKey;
use crate::auth::api_key::CredentialProviderTag;
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, KeyHeaderForm, RefreshRequest,
};
use crate::codec::{self, side::SideRoute};
use crate::dispatch::DispatchGuard;
use crate::exchange::family::Client;
use crate::families::responses::{ResponsesRequestPolicy, compile_provider_configuration};
use crate::seam::RouteModel;
use crate::transport::{Limits, Origin, RouteTransport};
use plakous_model::{
    Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate, CapacityRule, Clock,
    CompiledProviderConfiguration, ConfiguredLanguageModel, ContextAdmissionRequirement,
    ContextContract, ContextEvidenceSource, CountCertificateKind, CredentialSelectionId, Digest,
    DigestDomain, EvidenceFreshness, FactProvenance, FactSource, FeatureSupport, LanguageModel,
    LocalDurabilityDisposition, MeasurementCertificate, ModelAdapterProfileId, ModelFamilyId,
    ModelId, OutputBoundDisposition, ProtocolId, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderProfileRevisionId, ProviderRouteSelection,
    ProviderSemanticEvidence, ReasoningEffort, ReasoningEffortDisposition, ResolvedModelDescriptor,
    ResolvedProviderAuthorityBinding, RouteId, RuntimeModelAuthority,
    SelectedProviderConfiguration, StandardIntegrationAuthority, Support, Timestamp,
    ToolPresentationMode,
};

use super::{
    ACCOUNTING_REVISION, EXECUTION_REVISION, ORIGIN, PROFILE, PROJECTION_REVISION, PROTOCOL,
    RESPONSES_PATH, REVIEWED_UNIX, ROUTE, SPEC, XaiImages, XaiRetrieval, listing,
};

/// The reviewed Grok 4.6 model id, the default selection.
pub const XAI_PLATFORM_GROK_46_MODEL: &str = "grok-4.6";
/// Grok 4.6's reviewed context window.
pub const XAI_PLATFORM_GROK_46_CONTEXT_TOKENS: u64 = 500_000;
/// The create-response output ceiling the route reserves out of the context.
pub const XAI_PLATFORM_MAX_OUTPUT_TOKENS: u32 = 128_000;
/// The key's auth profile.
pub const XAI_PLATFORM_API_KEY_AUTH_PROFILE: &str = "xai.platform.api-key";
/// The key's auth revision.
pub const XAI_PLATFORM_API_KEY_AUTH_REVISION: &str = "xai.platform.api-key.2026-08-12-r1";
/// The key's authority class.
pub const XAI_PLATFORM_API_KEY_AUTHORITY_CLASS: &str = "api-key-platform";
/// The key's credential selection.
pub const XAI_PLATFORM_API_KEY_CREDENTIAL_SELECTION: &str = "primary";
/// The executable local-tool profile.
pub const XAI_PLATFORM_GROK_46_PROFILE: &str = PROFILE;
/// The reviewed lowering revision.
pub const XAI_PLATFORM_EXECUTION_REVISION: &str = EXECUTION_REVISION;
const ENCRYPTED_REASONING: &str = "reasoning.encrypted_content";

/// Caller-owned account and key-source authority, digested and never shown.
#[derive(Clone, Eq, PartialEq)]
pub struct XaiPlatformApiKeyAuthority {
    account_binding: Digest,
    credential_authority_binding: Digest,
    generation: u64,
}

impl XaiPlatformApiKeyAuthority {
    /// Digests the caller's account and key-source labels.
    ///
    /// # Errors
    /// Refuses an empty, oversized or non-token label and generation zero.
    pub fn new(
        account: &str,
        credential_authority: &str,
        generation: u64,
    ) -> Result<Self, XaiPlatformConfigurationError> {
        let label = |value: &str| {
            !value.is_empty()
                && value.len() <= 256
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"-_.:/".contains(&byte))
        };
        if !label(account) || !label(credential_authority) || generation == 0 {
            return Err(XaiPlatformConfigurationError::InvalidApiKeyAuthority);
        }
        Ok(Self {
            account_binding: bind(&[b"plakous-xai-platform-account-v1", account.as_bytes()])?,
            credential_authority_binding: bind(&[
                b"plakous-xai-platform-api-key-authority-v1",
                credential_authority.as_bytes(),
            ])?,
            generation,
        })
    }

    /// The authority of one key generation.
    fn for_key(&self, fingerprint: &[u8]) -> Result<Self, plakous_model::DigestError> {
        Ok(Self {
            account_binding: bind(&[
                b"xai-platform-key-account-v1",
                self.account_binding.bytes(),
                fingerprint,
            ])?,
            credential_authority_binding: bind(&[
                b"xai-platform-key-authority-v1",
                self.credential_authority_binding.bytes(),
                fingerprint,
            ])?,
            generation: self.generation,
        })
    }

    /// The account binding.
    #[must_use]
    pub const fn account_binding(&self) -> Digest {
        self.account_binding
    }

    /// The key-source binding.
    #[must_use]
    pub const fn credential_authority_binding(&self) -> Digest {
        self.credential_authority_binding
    }

    /// The caller's generation.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }
}

fn bind(parts: &[&[u8]]) -> Result<Digest, plakous_model::DigestError> {
    Digest::sha256(DigestDomain::ModelBinding, 1, parts)
}

impl fmt::Debug for XaiPlatformApiKeyAuthority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("XaiPlatformApiKeyAuthority")
            .field("account_binding", &"<redacted digest>")
            .field("credential_authority_binding", &"<redacted digest>")
            .field("generation", &self.generation)
            .finish()
    }
}

/// An invalid caller authority.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum XaiPlatformConfigurationError {
    /// A label or the generation is not admitted.
    #[error("invalid xAI Platform API-key authority identity")]
    InvalidApiKeyAuthority,
    /// A digest could not be built.
    #[error(transparent)]
    Digest(#[from] plakous_model::DigestError),
}

/// Why the Platform route could not be configured. Names no credential.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[non_exhaustive]
pub enum XaiPlatformBuildError {
    /// The selection or declared context is not the reviewed profile.
    #[error("xAI Platform configuration is invalid")]
    Configuration,
    /// The key is unavailable or changed.
    #[error("xAI Platform credential authority is unavailable or changed")]
    Authentication,
    /// The client could not be bound.
    #[error("xAI Platform Responses transport binding is invalid")]
    Transport,
}

impl From<crate::auth::api_key::ApiKeyError> for XaiPlatformBuildError {
    fn from(_: crate::auth::api_key::ApiKeyError) -> Self {
        Self::Authentication
    }
}

/// One key generation under its caller authority.
pub type XaiPlatformKeyGeneration =
    crate::auth::api_key::ApiKeyGenerationGrant<XaiPlatformApiKeyAuthority>;

/// The route's key request; only this module constructs it.
pub struct XaiPlatformApiKeyRequest(());

impl crate::auth::api_key::ApiKeyRequest for XaiPlatformApiKeyRequest {
    fn provider(&self) -> CredentialProviderTag {
        CredentialProviderTag::XaiPlatform
    }
    fn origin(&self) -> &str {
        ORIGIN
    }
}

pub(super) const REQUEST: XaiPlatformApiKeyRequest = XaiPlatformApiKeyRequest(());

/// The caller's xAI API key source.
pub type XaiPlatformKeySource =
    dyn crate::auth::api_key::ApiKeySource<XaiPlatformApiKeyRequest, XaiPlatformApiKeyAuthority>;

/// The source's current key generation, refused when it is another provider's
/// or another authority's.
///
/// # Errors
/// Returns [`XaiPlatformBuildError::Authentication`].
pub fn xai_api_key_generation(
    source: &XaiPlatformKeySource,
) -> Result<XaiPlatformKeyGeneration, XaiPlatformBuildError> {
    let grant = source
        .generation_grant(&REQUEST)
        .map_err(|_| XaiPlatformBuildError::Authentication)?;
    if grant.provider() != CredentialProviderTag::XaiPlatform
        || grant.authority() != source.authority()
    {
        return Err(XaiPlatformBuildError::Authentication);
    }
    Ok(grant)
}

/// The bearer field of `grant`, refused once the source moved on.
pub(super) fn bearer(
    source: &XaiPlatformKeySource,
    grant: &XaiPlatformKeyGeneration,
) -> Result<crate::auth::custody::CredentialField, XaiPlatformBuildError> {
    if &xai_api_key_generation(source)? != grant {
        return Err(XaiPlatformBuildError::Authentication);
    }
    let field = source.credential_field(&REQUEST, grant, KeyHeaderForm::Bearer)?;
    let bytes = field.into_header_bytes();
    if let Some(key) = bytes.strip_prefix(b"Bearer ")
        && (key.len() > 16_384 || !key.iter().all(u8::is_ascii_graphic))
    {
        return Err(XaiPlatformBuildError::Authentication);
    }
    Ok(crate::auth::custody::CredentialField::exact(bytes))
}

/// The Grok 4.6 selection of `behavior`.
///
/// # Errors
/// As [`xai_platform_selection_for`].
pub fn xai_platform_selection(
    behavior: ProviderBehaviorConfiguration,
) -> Result<SelectedProviderConfiguration, XaiPlatformBuildError> {
    xai_platform_selection_for(XAI_PLATFORM_GROK_46_MODEL, behavior)
}

/// The exact Platform selection of `model` with `behavior`.
///
/// # Errors
/// Refuses a model the reviewed table does not drive.
pub fn xai_platform_selection_for(
    model: &str,
    behavior: ProviderBehaviorConfiguration,
) -> Result<SelectedProviderConfiguration, XaiPlatformBuildError> {
    // Every usable reviewed row publishes `low`.
    if !listing::effort_admitted(model, ReasoningEffort::Low) {
        return Err(XaiPlatformBuildError::Configuration);
    }
    let build = || -> Result<_, Box<dyn std::error::Error>> {
        Ok(SelectedProviderConfiguration::new(
            ProviderRouteSelection::new(
                ProtocolId::new(PROTOCOL)?,
                RouteId::new(ROUTE)?,
                ModelAdapterProfileId::new(PROFILE)?,
                ProviderProfileRevisionId::new(EXECUTION_REVISION)?,
                ModelAdapterProfileId::new(XAI_PLATFORM_API_KEY_AUTH_PROFILE)?,
                ProviderProfileRevisionId::new(XAI_PLATFORM_API_KEY_AUTH_REVISION)?,
                ProviderAuthorityClassId::new(XAI_PLATFORM_API_KEY_AUTHORITY_CLASS)?,
                CredentialSelectionId::new(XAI_PLATFORM_API_KEY_CREDENTIAL_SELECTION)?,
                ModelId::new(model)?,
            ),
            behavior,
        )?)
    };
    build().map_err(|_| XaiPlatformBuildError::Configuration)
}

/// The model under the caller's declared input envelope.
fn descriptor(
    authority: &XaiPlatformApiKeyAuthority,
    model: &str,
    maximum: NonZeroU64,
) -> Result<ResolvedModelDescriptor, Box<dyn std::error::Error>> {
    let observed = Timestamp::new(REVIEWED_UNIX, 0)?;
    let provenance = FactProvenance::new(FactSource::BuiltIn, observed, None);
    let features = [
        Capability::Streaming,
        Capability::Tools,
        Capability::Reasoning,
        Capability::ImageInput,
    ]
    .into_iter()
    .map(|capability| {
        let support = FeatureSupport::new(
            Support::Native,
            CapabilityConstraints::default(),
            provenance,
        );
        (capability, support)
    })
    .collect();
    let model = ModelId::new(model)?;
    let descriptor = ResolvedModelDescriptor::new(
        &StandardIntegrationAuthority::release_owned(),
        ProtocolId::new(PROTOCOL)?,
        RouteId::new(ROUTE)?,
        model.clone(),
        Some(model),
        Some(ModelFamilyId::new("grok")?),
        ModelAdapterProfileId::new(PROFILE)?,
        CapabilitySet::new(features, BTreeMap::new()),
    );
    let binding = RuntimeModelAuthority::authority_class_for(
        authority.account_binding(),
        authority.credential_authority_binding(),
    )?;
    let declaration = Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[
            b"xai-platform-caller-wire-envelope-v1",
            &maximum.get().to_be_bytes(),
        ],
    )?;
    let freshness = EvidenceFreshness::new(observed, None)?;
    let capacity = CapacityCertificate::custom_envelope(
        "xai-platform-caller-input-envelope",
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
        "xai-platform-complete-wire-bytes",
        "v1",
        "complete-lowered-wire-byte-upper-bound",
        "v1",
        ContextEvidenceSource::CallerDeclaration,
        CountCertificateKind::CustomEnvelopeUpperBound { declaration },
        Some(binding),
        freshness,
    )?;
    Ok(descriptor.with_context_contract(ContextContract::new(
        ProtocolId::new(SPEC.record.family)?,
        ACCOUNTING_REVISION,
        PROJECTION_REVISION,
        "xai-platform-output-reservation-v1",
        capacity,
        vec![measurement],
    )?))
}

/// The key source as the route's custodian: one generation, Ready while the
/// source still grants it.
struct PlatformKey {
    source: Arc<XaiPlatformKeySource>,
    grant: XaiPlatformKeyGeneration,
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
            if xai_api_key_generation(self.source.as_ref()).as_ref() != Ok(&self.grant) {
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
            let field = bearer(self.source.as_ref(), &self.grant)
                .map_err(|_| CustodyError::AccountChanged)?;
            let mut fields = CredentialFields::new();
            fields.push("authorization", field);
            Ok(fields)
        })
    }
}

/// The configured Platform model on one key generation, with its side
/// requests on the same route, key and client.
pub struct XaiPlatformModel {
    model: Arc<RouteModel>,
    configuration: CompiledProviderConfiguration,
    clock: Arc<dyn Clock>,
    side: Arc<SideRoute>,
}

use XaiPlatformBuildError as Build;

impl XaiPlatformModel {
    /// The route over the direct pooled streaming client.
    ///
    /// # Errors
    /// Refuses a selection or envelope outside the reviewed profile and a key
    /// the source does not grant.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn new(
        authority: XaiPlatformApiKeyAuthority,
        source: Arc<XaiPlatformKeySource>,
        maximum_input: NonZeroU64,
        selected: SelectedProviderConfiguration,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Build> {
        let client = Client::new(Limits::for_streaming_inference())
            .map_err(|_| Build::Transport)?
            .pooled();
        Self::with_admitted_facts(
            authority,
            source,
            maximum_input,
            selected,
            clock,
            client,
            &[],
        )
    }

    /// [`Self::new`] over `client`, appending `admitted_facts` to the
    /// provider semantic evidence; empty bytes leave it unchanged.
    ///
    /// # Errors
    /// As [`Self::new`].
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_admitted_facts(
        authority: XaiPlatformApiKeyAuthority,
        source: Arc<XaiPlatformKeySource>,
        maximum_input: NonZeroU64,
        selected: SelectedProviderConfiguration,
        clock: Arc<dyn Clock>,
        client: Client,
        admitted_facts: &[u8],
    ) -> Result<Self, Build> {
        let transport = RouteTransport::with_client(client.clone());
        Self::assemble(
            Inputs {
                authority,
                source,
                maximum_input,
                selected,
                clock,
                admitted_facts,
            },
            client,
            &transport,
        )
    }

    /// [`Self::new`] dialing the loopback `origin` in the Platform origin's
    /// place, for repository tests.
    ///
    /// # Errors
    /// As [`Self::new`], and for an origin that is not a loopback port.
    #[doc(hidden)]
    #[cfg(all(not(target_arch = "wasm32"), feature = "fault-injection"))]
    pub fn with_local_transport(
        authority: XaiPlatformApiKeyAuthority,
        source: Arc<XaiPlatformKeySource>,
        maximum_input: NonZeroU64,
        selected: SelectedProviderConfiguration,
        clock: Arc<dyn Clock>,
        client: Client,
        origin: Origin,
    ) -> Result<Self, Build> {
        let bound = origin.binding_authority();
        let Some((host, port)) = bound.rsplit_once(':') else {
            return Err(Build::Transport);
        };
        if !matches!(host, "127.0.0.1" | "localhost" | "[::1]")
            || port.parse::<u16>().ok().is_none_or(|port| port == 0)
        {
            return Err(Build::Transport);
        }
        let logical = Origin::parse(ORIGIN).map_err(|_| Build::Transport)?;
        let client = client
            .clone()
            .with_test_dial_override(logical, origin, client);
        Self::with_admitted_facts(
            authority,
            source,
            maximum_input,
            selected,
            clock,
            client,
            &[],
        )
    }

    /// The route over the host's credential gateway.
    ///
    /// # Errors
    /// As [`Self::new`], and for a transport that is not a gateway's.
    #[cfg(target_arch = "wasm32")]
    pub async fn with_gateway(
        authority: XaiPlatformApiKeyAuthority,
        source: Arc<XaiPlatformKeySource>,
        maximum_input: NonZeroU64,
        selected: SelectedProviderConfiguration,
        clock: Arc<dyn Clock>,
        transport: &RouteTransport,
        admitted_facts: &[u8],
    ) -> Result<Self, Build> {
        let client = Client::relayed_route(transport, Limits::for_streaming_inference())
            .ok_or(Build::Transport)?;
        source.prepare().await.map_err(|_| Build::Authentication)?;
        Self::assemble(
            Inputs {
                authority,
                source,
                maximum_input,
                selected,
                clock,
                admitted_facts,
            },
            client,
            transport,
        )
    }

    #[cfg_attr(
        not(target_arch = "wasm32"),
        expect(
            clippy::needless_pass_by_value,
            reason = "The constructors transfer ownership of the client; wasm sends it unscoped."
        )
    )]
    fn assemble(
        inputs: Inputs<'_>,
        client: Client,
        transport: &RouteTransport,
    ) -> Result<Self, Build> {
        let Inputs {
            authority,
            source,
            maximum_input,
            selected,
            clock,
            admitted_facts,
        } = inputs;
        let model = selected.route().requested_model().as_str();
        let behavior = selected.behavior();
        let OutputBoundDisposition::Enforced(output) = behavior.output_bound else {
            return Err(Build::Configuration);
        };
        let effort = match behavior.reasoning_effort {
            ReasoningEffortDisposition::Enabled(effort) => effort,
            ReasoningEffortDisposition::Disabled => return Err(Build::Configuration),
        };
        // xAI publishes no output limit: the bound is reserved out of the
        // shared context.
        if xai_platform_selection_for(model, behavior.clone())? != selected
            || !listing::effort_admitted(model, effort)
            || behavior.tool_mode != ToolPresentationMode::Direct
            || behavior.context_evidence_requirement != ContextAdmissionRequirement::AnyBounded
            || behavior.local_durability != LocalDurabilityDisposition::DurableRequired
            || !behavior.hosted_tools.is_empty()
            || !listing::capacity_admitted(model, maximum_input.get(), output.get())
        {
            return Err(Build::Configuration);
        }
        let grant = xai_api_key_generation(source.as_ref())?;
        if grant.authority() != &authority {
            return Err(Build::Authentication);
        }
        let execution = authority
            .for_key(grant.fingerprint().as_bytes())
            .map_err(|_| Build::Authentication)?;
        let invalid = |_| Build::Configuration;
        let descriptor = descriptor(&execution, model, maximum_input).map_err(invalid)?;
        let (account_binding, credential_authority) = (
            execution.account_binding(),
            execution.credential_authority_binding(),
        );
        let runtime = RuntimeModelAuthority::new(
            &descriptor,
            account_binding,
            credential_authority,
            authority.generation(),
            clock.now(),
            None,
        )
        .map_err(|_| Build::Configuration)?;
        let mut semantic = serde_json::to_vec(&(
            EXECUTION_REVISION,
            ORIGIN,
            RESPONSES_PATH,
            descriptor
                .semantic_binding_digest()
                .map_err(|_| Build::Configuration)?,
            grant.fingerprint(),
        ))
        .map_err(|_| Build::Configuration)?;
        semantic.extend_from_slice(admitted_facts);
        let configuration = (|| -> Result<_, Box<dyn std::error::Error>> {
            let semantic = ProviderSemanticEvidence::new(1, semantic)?;
            let stable = ResolvedProviderAuthorityBinding::new(&descriptor, &runtime, semantic)?;
            Ok(compile_provider_configuration(
                &selected,
                descriptor.clone(),
                stable,
                ResponsesRequestPolicy::xai_platform_stateless(ENCRYPTED_REASONING),
            )?)
        })()
        .map_err(|_| Build::Configuration)?;
        let slot = CustodySlot::new(SPEC.account_kind).map_err(|_| Build::Configuration)?;
        let account = IdentityDigest::from_bytes(*account_binding.bytes());
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.account_binding = Some(account);
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(
            crate::auth::CredentialGeneration::new(authority.generation())
                .map_err(|_| Build::Configuration)?,
        );
        let key = PlatformKey {
            source,
            grant,
            facts,
        };
        let guard = DispatchGuard::new(Arc::new(key), slot, None);
        let origin = Origin::parse(ORIGIN).map_err(|_| Build::Transport)?;
        #[cfg(not(target_arch = "wasm32"))]
        let client = client.with_credential_scope(
            "xai.platform.responses",
            account_binding.bytes(),
            credential_authority.bytes(),
        );
        #[cfg(not(target_arch = "wasm32"))]
        let transport = &RouteTransport::with_client(transport.client(client.clone()));
        let side = SideRoute::new(&SPEC, origin, client, transport, guard.for_call());
        let row = crate::registry::models::bundled()
            .map_err(|_| Build::Configuration)?
            .row(crate::registry::models::ModelTable::XaiApi, model)
            .ok_or(Build::Configuration)?;
        let model = RouteModel {
            spec: &SPEC,
            limits: crate::dispatch::DispatchLimits::default(),
            codec: codec::for_api(SPEC.api).ok_or(Build::Transport)?,
            guard,
            transport: transport.clone(),
            endpoint: None,
            model: model.into(),
            descriptor,
            max_output: NonZeroU32::new(row.max_tokens()).ok_or(Build::Configuration)?,
            auto_compact: None,
            account,
            account_binding,
            credential_authority,
            wire_identity: BTreeMap::new(),
            extensions: serde_json::Map::new(),
            lineage: plakous_model::SessionLineage::Root,
            authority_valid_for: None,
            configuration: None,
        };
        Ok(Self {
            model: Arc::new(model),
            configuration,
            clock,
            side: Arc::new(side),
        })
    }

    /// The descriptor with the caller-declared context contract.
    #[must_use]
    pub fn descriptor(&self) -> &ResolvedModelDescriptor {
        &self.model.descriptor
    }

    /// Joins the model, its compiled configuration and current authority.
    ///
    /// # Errors
    /// Refuses a key the source no longer grants.
    pub async fn configured(self: Arc<Self>) -> Result<ConfiguredLanguageModel, Build> {
        let authority = self
            .model
            .clone()
            .revalidate_runtime_authority(self.clock.now())
            .await
            .map_err(|_| Build::Authentication)?;
        ConfiguredLanguageModel::new(
            &StandardIntegrationAuthority::release_owned(),
            self.model.clone(),
            self.configuration.clone(),
            authority,
        )
        .map_err(|_| Build::Configuration)
    }

    /// Hosted web and X search on this route, key and model at `effort`
    /// (pass the lowest effort the model's ladder admits).
    #[must_use]
    pub fn retrieval(&self, effort: Option<&'static str>) -> XaiRetrieval {
        XaiRetrieval {
            route: self.side.clone(),
            model: self.model.model.clone(),
            effort,
        }
    }

    /// Image generation on this route and key.
    #[must_use]
    pub fn images(&self) -> XaiImages {
        XaiImages(self.side.clone())
    }
}

struct Inputs<'a> {
    authority: XaiPlatformApiKeyAuthority,
    source: Arc<XaiPlatformKeySource>,
    maximum_input: NonZeroU64,
    selected: SelectedProviderConfiguration,
    clock: Arc<dyn Clock>,
    admitted_facts: &'a [u8],
}
