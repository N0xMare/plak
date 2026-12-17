//! An operator-configured, stateless Chat Completions endpoint: four rows,
//! one per [`ChatProfile`], whose origin and path come from the validated
//! [`Endpoint`] at connect. The bearer is optional and travels only as
//! `authorization`.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use plakous_model::SystemClock;
use plakous_model::{
    CachePolicy, Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate,
    CapacityRule, Clock, CompiledProviderConfiguration, ConfiguredLanguageModel, ConfiguredTool,
    ContextAdmissionRequirement, ContextContract, ContextEvidenceSource, CountCertificateKind,
    CredentialSelectionId, Digest, DigestDomain, EffectiveProviderConfiguration, EvidenceFreshness,
    FactProvenance, FactSource, FamilyPolicyEnvelope, FeatureSupport, LocalDurabilityDisposition,
    MeasurementCertificate, ModelAdapterProfileId, ModelFamilyId, ModelId,
    ModelImplementationIdentity, NamespaceId, OutputBoundDisposition, OutputPolicy,
    ParallelToolDisposition, ProcessingTierDisposition, ProtocolId, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderProfileRevisionId, ProviderRouteSelection,
    ProviderSemanticEvidence, ProviderStorageDisposition, ReasoningEffortDisposition,
    ReasoningIncludeDisposition, ReasoningSummaryDisposition, ReplayDisposition,
    ResolvedModelDescriptor, ResolvedProviderAuthorityBinding, ResponseStateDisposition,
    RetentionDisposition, RouteId, RuntimeModelAuthority, SelectedProviderConfiguration, Support,
    Timestamp, ToolChoice, ToolPresentationMode,
};
use thiserror::Error;
use zeroize::Zeroizing;

use crate::auth::CredentialGeneration;
pub use crate::auth::api_key::ApiKey;
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::api_key::{CredentialProviderTag, ExposeApiKey};
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialField, CredentialFields, CustodyFuture,
    CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::codec::LowerError;
use crate::codec::chat::compat::compatible;
use crate::registry::{
    Api, AuthSpec, Compat, HeaderList, RecordSpec, RequestCx, RouteHooks, RouteSpec,
};
use crate::seam::{ConnectOptions, ConnectRequest, connect_ready};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::{Client, Limits};
use crate::transport::{Origin, RouteTransport};

const PROFILE: &str = "openai-compat.chat.v1";
const FAMILY: &str = "chat-completions-family";
const ACCOUNTING: &str = "openai-compat-wire-bytes-v1";
const LOWERING: &str = "openai-compat-chat-lowering-v1";
const PROJECTION: &str = "openai-compat-chat-canonical-v1";

const fn row(route: &'static str, strict: bool, reasoning: bool) -> RouteSpec {
    RouteSpec {
        route,
        protocol: PROFILE,
        account_kind: "openai-compat",
        api: Api::Chat,
        origin: "",
        path: "",
        auth: AuthSpec::OptionalBearer,
        pins: &[],
        compat: Compat::Chat(compatible(strict, reasoning)),
        hooks: RouteHooks {
            headers,
            ..RouteHooks::NONE
        },
        record: RecordSpec {
            family: FAMILY,
            lowering_revision: LOWERING,
            projection_revision: PROJECTION,
            accounting_revision: ACCOUNTING,
            wire_domain: LOWERING.as_bytes(),
            output_field: "max_tokens",
            image_maximum: None,
            missing_measurement: Some("foreign compatible Chat request"),
        },
        review_due_unix: 0,
    }
}

/// The rows, by `(strict_tool_schemas, reasoning_field)`.
pub static OPENAI_COMPAT: [RouteSpec; 4] = [
    row("openai-compat.chat", false, false),
    row("openai-compat.chat.reasoning", false, true),
    row("openai-compat.chat.strict", true, false),
    row("openai-compat.chat.strict.reasoning", true, true),
];

fn headers(cx: &RequestCx<'_>, list: &mut HeaderList) -> Result<(), LowerError> {
    list.push(cx.spec, "accept", "text/event-stream")?;
    list.push(cx.spec, "content-type", "application/json")?;
    list.credentials_here();
    Ok(())
}

/// A validated base URL, sealed to its one Chat Completions resource.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Endpoint {
    origin: Origin,
    path: String,
}

impl Endpoint {
    /// Canonical full URL, for an exact gateway pin.
    #[must_use]
    pub fn request_url(&self) -> String {
        format!("{}{}", self.origin_url(), self.path)
    }

    fn origin_url(&self) -> String {
        let scheme = if self.origin.is_plain_http() {
            "http"
        } else {
            "https"
        };
        format!("{scheme}://{}", self.origin.binding_authority())
    }

    /// Accepts HTTPS, or plain HTTP to a canonically spelled numeric address
    /// literal that is loopback (`127.0.0.1`, `[::1]`) or private: RFC 1918,
    /// the `100.64.0.0/10` shared (tailnet) range, or an IPv6 unique local
    /// address ([`Origin::private_http`]). Plain HTTP to a host name or a
    /// public address is refused. A simple path prefix is optional (for
    /// example, `/v1`). No URL credentials, query, fragment, or path
    /// traversal are allowed.
    ///
    /// # Errors
    /// Returns [`BuildError::Endpoint`] for an invalid base URL.
    pub fn parse(base_url: &str) -> Result<Self, BuildError> {
        let (scheme, tail) = base_url.split_once("://").ok_or(BuildError::Endpoint)?;
        let (authority, prefix) = tail.split_once('/').unwrap_or((tail, ""));
        if base_url.len() > 2048
            || authority.is_empty()
            || authority.ends_with(':')
            || !authority
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-:[]".contains(&b))
        {
            return Err(BuildError::Endpoint);
        }
        let prefix = prefix.strip_suffix('/').unwrap_or(prefix);
        if !prefix.is_empty()
            && prefix.split('/').any(|part| {
                part.is_empty()
                    || matches!(part, "." | "..")
                    || !part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
            })
            || tail.contains("//")
        {
            return Err(BuildError::Endpoint);
        }
        let port = if let Some((_, suffix)) = authority.rsplit_once(']') {
            suffix
        } else {
            authority.find(':').map_or("", |index| &authority[index..])
        };
        if !port.is_empty()
            && !port
                .strip_prefix(':')
                .is_some_and(|value| value.parse::<u16>().is_ok_and(|port| port != 0))
        {
            return Err(BuildError::Endpoint);
        }
        let origin = match scheme {
            "https" => Origin::parse(&format!("https://{}", authority.to_ascii_lowercase())),
            // A literal without a port means port 80, as in a URL.
            "http" if port.is_empty() => Origin::private_http_authority(&format!("{authority}:80")),
            "http" => Origin::private_http_authority(authority),
            _ => return Err(BuildError::Endpoint),
        }
        .map_err(|_| BuildError::Endpoint)?;
        let path = if prefix.is_empty() {
            "/chat/completions".to_owned()
        } else {
            format!("/{prefix}/chat/completions")
        };
        Ok(Self { origin, path })
    }

    /// The non-secret digest naming this endpoint's exact POST URL. A
    /// credential gateway reports it for its configured pin, and a route
    /// requires the same value, so both hold one exact URL.
    #[must_use]
    pub fn pin_binding(&self) -> String {
        plakous_model::sha256_hex(&[
            b"plakous.openai-compat.exact-post.v1\0",
            self.request_url().as_bytes(),
        ])
    }

    fn identity(&self) -> Result<Digest, plakous_model::DigestError> {
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                PROFILE.as_bytes(),
                if self.origin.is_plain_http() {
                    b"http"
                } else {
                    b"https"
                },
                self.origin.binding_authority().as_bytes(),
                self.path.as_bytes(),
            ],
        )
    }
}

/// Optional wire features of the selected server.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ChatProfile {
    /// Read visible reasoning from `reasoning_content` or `reasoning`.
    pub reasoning_field: bool,
    /// Emit the optional function-level `strict` field.
    pub strict_tool_schemas: bool,
}

/// One exact connection; it cannot change endpoints or credentials.
pub struct ChatClient {
    endpoint: Endpoint,
    transport: RouteTransport,
    authorization: Option<Zeroizing<Vec<u8>>>,
    generation: u64,
    credential_binding: Option<(&'static str, String)>,
    clock: Arc<dyn Clock>,
}

impl ChatClient {
    /// Binds an optional caller-owned API key to a validated endpoint.
    ///
    /// # Errors
    /// Returns an error for an invalid HTTP client configuration.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect(endpoint: Endpoint, key: Option<ApiKey>) -> Result<Self, BuildError> {
        let (authorization, generation, binding) = key.map_or((None, 1, None), |key| {
            let exact = key.generation_grant(CredentialProviderTag::OpenAiCompat, ());
            let bytes = exact.fingerprint();
            let first = bytes.as_bytes().first_chunk().copied().unwrap_or_default();
            let field = CredentialField::bearer(key.expose_secret().as_bytes());
            let binding = ("local-bearer", bytes.to_hex());
            (
                Some(Zeroizing::new(field.into_header_bytes())),
                u64::from_be_bytes(first).max(1),
                Some(binding),
            )
        });
        Self::bind(
            endpoint,
            &RouteTransport::direct(),
            authorization,
            generation,
            binding,
            Arc::new(SystemClock),
        )
    }

    /// Binds a gateway's custodied authorization field without receiving the bearer value.
    ///
    /// # Errors
    /// Rejects a direct transport or invalid client configuration.
    pub fn connect_custodied(
        endpoint: Endpoint,
        transport: &RouteTransport,
        field: CredentialField,
        generation: u64,
        custody_binding: String,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BuildError> {
        if transport.is_direct() || generation == 0 {
            return Err(BuildError::Credential);
        }
        let authorization = Some(Zeroizing::new(field.into_header_bytes()));
        let binding = Some(("gateway-bearer", custody_binding));
        Self::bind(
            endpoint,
            transport,
            authorization,
            generation,
            binding,
            clock,
        )
    }

    fn bind(
        endpoint: Endpoint,
        transport: &RouteTransport,
        authorization: Option<Zeroizing<Vec<u8>>>,
        generation: u64,
        credential_binding: Option<(&'static str, String)>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BuildError> {
        #[cfg(not(target_arch = "wasm32"))]
        let transport = RouteTransport::with_client(
            transport.client(
                Client::new_http1(Limits::for_streaming_inference())
                    .map_err(|_| BuildError::Transport)?,
            ),
        );
        #[cfg(target_arch = "wasm32")]
        let transport = transport.clone();
        Ok(Self {
            endpoint,
            transport,
            authorization,
            generation,
            credential_binding,
            clock,
        })
    }

    /// Binds an exact literal model and caller-declared context window in tokens.
    /// The completion reservation is subtracted before admitting input.
    ///
    /// # Errors
    /// Rejects an invalid literal, empty input budget, or invalid configuration.
    pub fn configure(
        &self,
        model: &str,
        context_window: u64,
        max_output_tokens: NonZeroU32,
        profile: ChatProfile,
        tools: Vec<ConfiguredTool>,
        durability: LocalDurabilityDisposition,
    ) -> Result<ConfiguredLanguageModel, BuildError> {
        let maximum_input = context_window
            .checked_sub(u64::from(max_output_tokens.get()))
            .filter(|value| *value > 0)
            .ok_or(BuildError::ContextWindow)?;
        let route_identity = self.endpoint.identity()?;
        let (auth, credential_binding) = match &self.credential_binding {
            Some((auth, binding)) => (*auth, Some(binding)),
            None => ("unauthenticated", None),
        };
        let route_bytes = route_identity.identity_bytes();
        let mut parts: Vec<&[u8]> = vec![&route_bytes, auth.as_bytes()];
        if let Some(binding) = credential_binding {
            parts.push(binding.as_bytes());
        }
        let credential_authority = Digest::sha256(DigestDomain::ModelBinding, 1, &parts)?;
        let now = self.clock.now();
        let provenance = FactProvenance::new(FactSource::UserOverride, Timestamp::new(1, 0)?, None);
        let native = || {
            let constraints = CapabilityConstraints::new(None, None);
            FeatureSupport::new(Support::Native, constraints, provenance)
        };
        let mut capabilities = [Capability::Streaming, Capability::Tools]
            .into_iter()
            .map(|capability| (capability, native()))
            .collect::<BTreeMap<_, _>>();
        if profile.reasoning_field {
            capabilities.insert(Capability::Reasoning, native());
        }
        let descriptor = ResolvedModelDescriptor::new_custom(
            ProtocolId::new(PROFILE)?,
            RouteId::new("openai-compat.chat")?,
            ModelId::new(model)?,
            None,
            Some(ModelFamilyId::new("openai-compat.chat")?),
            ModelAdapterProfileId::new(PROFILE)?,
            CapabilitySet::new(capabilities, BTreeMap::new()),
        );
        let class =
            RuntimeModelAuthority::authority_class_for(route_identity, credential_authority)?;
        let descriptor = descriptor.with_context_contract(context_contract(
            route_identity,
            class,
            context_window,
            maximum_input,
        )?);
        let authority = RuntimeModelAuthority::new(
            &descriptor,
            route_identity,
            credential_authority,
            self.generation,
            now,
            None,
        )?;
        let behavior = ProviderBehaviorConfiguration {
            processing_tier: ProcessingTierDisposition::Standard,
            tool_mode: ToolPresentationMode::Direct,
            reasoning_effort: ReasoningEffortDisposition::Disabled,
            reasoning_summary: ReasoningSummaryDisposition::Omit,
            reasoning_include: ReasoningIncludeDisposition::Omit,
            replay: ReplayDisposition::Disabled,
            cache: CachePolicy::Disabled,
            tool_choice: if tools.is_empty() {
                ToolChoice::None
            } else {
                ToolChoice::Auto
            },
            tools,
            hosted_tools: Vec::new(),
            parallel_tools: ParallelToolDisposition::Disabled,
            output: OutputPolicy::default(),
            output_bound: OutputBoundDisposition::Enforced(max_output_tokens),
            storage: ProviderStorageDisposition::OmittedRouteContract,
            retention: RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(PROFILE)?,
                revision: ProviderProfileRevisionId::new("operator-managed-v1")?,
            },
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: durability,
        };
        let dialect = vec![
            u8::from(profile.reasoning_field),
            u8::from(profile.strict_tool_schemas),
        ];
        let route = ProviderRouteSelection::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.profile().clone(),
            ProviderProfileRevisionId::new(PROFILE)?,
            ModelAdapterProfileId::new(auth)?,
            ProviderProfileRevisionId::new("exact-local-route-v1")?,
            ProviderAuthorityClassId::new("operator-configured-endpoint")?,
            CredentialSelectionId::new(auth)?,
            descriptor.requested_model().clone(),
        );
        let selected = SelectedProviderConfiguration::new(route, behavior.clone())?;
        let effective = EffectiveProviderConfiguration::compile(
            &selected,
            descriptor.clone(),
            ModelImplementationIdentity::custom(
                NamespaceId::new("plakous.openai-compat.chat")?,
                1,
                NamespaceId::new("operator.openai-compat.experimental")?,
            )?,
            ResolvedProviderAuthorityBinding::new(
                &descriptor,
                &authority,
                ProviderSemanticEvidence::new(1, dialect.clone())?,
            )?,
            behavior,
            FamilyPolicyEnvelope::new(ModelFamilyId::new("openai-compat.chat")?, 1, 1, 1, dialect)?,
        )?;
        let configuration = CompiledProviderConfiguration::new(selected, effective)?;
        let index =
            usize::from(profile.strict_tool_schemas) * 2 + usize::from(profile.reasoning_field);
        let slot = CustodySlot::new("openai-compat").map_err(|_| BuildError::Credential)?;
        let key = CompatKey {
            authorization: self.authorization.clone(),
            generation: CredentialGeneration::new(self.generation)
                .map_err(|_| BuildError::Credential)?,
            account: IdentityDigest::from_bytes(*route_identity.bytes()),
            authority: IdentityDigest::from_bytes(*credential_authority.bytes()),
        };
        let facts = key.facts_now(&slot);
        let request = ConnectRequest {
            route: OPENAI_COMPAT[index].route.to_owned(),
            model: model.to_owned(),
            descriptor,
            configuration,
            custodian: Arc::new(key),
            slot,
            gate: None,
            transport: self.transport.clone(),
            clock: Arc::clone(&self.clock),
            account_binding: route_identity,
            credential_authority,
            max_output: max_output_tokens,
            extensions: serde_json::Map::new(),
        };
        let options = ConnectOptions {
            endpoint: Some((self.endpoint.origin_url(), self.endpoint.path.clone())),
            custom: true,
            ..ConnectOptions::default()
        };
        Ok(connect_ready(request, options, facts)?.model)
    }
}

/// The optional bearer as a custodian: the endpoint is the account, the key
/// the fixed generation, and no key means no credential field.
struct CompatKey {
    authorization: Option<Zeroizing<Vec<u8>>>,
    generation: CredentialGeneration,
    account: IdentityDigest,
    authority: IdentityDigest,
}

impl CompatKey {
    fn facts_now(&self, slot: &CustodySlot) -> AccountFacts {
        let mut facts = AccountFacts::signed_out(slot.clone());
        facts.status = CustodyStatus::Ready;
        facts.generation = Some(self.generation);
        facts.account_binding = Some(self.account);
        facts.credential_authority = Some(self.authority);
        facts
    }
}

impl CredentialCustodian for CompatKey {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { Ok(self.facts_now(slot)) })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        _request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        self.facts(slot)
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts_now(slot).check_fence(expected)?;
            let mut fields = CredentialFields::new();
            if let Some(bytes) = &self.authorization {
                fields.push("authorization", CredentialField::exact(bytes.to_vec()));
            }
            Ok(fields)
        })
    }
}

fn context_contract(
    route: Digest,
    class: Digest,
    window: u64,
    input: u64,
) -> Result<ContextContract, BuildError> {
    let declaration = Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[
            &route.identity_bytes(),
            &window.to_be_bytes(),
            &input.to_be_bytes(),
        ],
    )?;
    let freshness = EvidenceFreshness::new(Timestamp::new(1, 0)?, None)?;
    let capacity = CapacityCertificate::custom_envelope(
        "openai-compat-capacity",
        ACCOUNTING,
        CapacityRule::ProviderReservedInput {
            reported_context_window: Some(window),
            maximum_projected_input: input,
            auto_compact_input: None,
        },
        class,
        freshness,
        declaration,
        ACCOUNTING,
    )?;
    let measurement = MeasurementCertificate::new(
        "openai-compat-wire-bytes",
        ACCOUNTING,
        "wire-body-bytes",
        ACCOUNTING,
        ContextEvidenceSource::CallerDeclaration,
        CountCertificateKind::CustomEnvelopeUpperBound { declaration },
        Some(class),
        freshness,
    )?;
    Ok(ContextContract::new(
        ProtocolId::new(FAMILY)?,
        ACCOUNTING,
        PROJECTION,
        "openai-compat-output-reservation-v1",
        capacity,
        vec![measurement],
    )?)
}

/// Redaction-safe configuration and binding failures.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum BuildError {
    /// Invalid base URL or unsupported transport.
    #[error(
        "base_url must be HTTPS, or HTTP to a loopback or private address literal, with no credentials, query, or fragment"
    )]
    Endpoint,
    /// The completion reservation leaves no input window.
    #[error("context_window must exceed max_output_tokens")]
    ContextWindow,
    /// Credential was unsuitable for a bearer header.
    #[error("invalid API key for the configured Chat endpoint")]
    Credential,
    /// HTTP client construction failed.
    #[error("could not configure the Chat HTTP client")]
    Transport,
    /// The route refused the configured model.
    #[error(transparent)]
    Connect(#[from] crate::seam::ConnectError),
    /// Neutral descriptor identity validation failed.
    #[error(transparent)]
    Identity(#[from] plakous_model::IdentityError),
    /// Context declaration or certification failed.
    #[error(transparent)]
    Context(#[from] plakous_model::ContextContractError),
    /// The selected provider configuration was inconsistent.
    #[error(transparent)]
    Configuration(#[from] plakous_model::ProviderConfigurationError),
    /// Model authority construction failed.
    #[error(transparent)]
    Authority(#[from] plakous_model::RuntimeModelAuthorityError),
    /// Binding digest construction failed.
    #[error(transparent)]
    Digest(#[from] plakous_model::DigestError),
}
