//! Operator-configured, stateless Chat Completions.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::sync::Arc;

pub use crate::auth::api_key::ApiKey;
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::api_key::{CredentialProviderTag, ExposeApiKey};
use crate::auth::custody::CredentialField;
use crate::exchange::family::Client;
use crate::transport::{HeaderValue, Limits, Origin, sensitive_header_value};
#[cfg(not(target_arch = "wasm32"))]
use plakous_model::SystemClock;
use plakous_model::{
    CachePolicy, Capability, CapabilityConstraints, CapabilitySet, CapacityCertificate,
    CapacityRule, Clock, ConfiguredLanguageModel, ConfiguredTool, ContextAdmissionRequirement,
    ContextContract, ContextEvidenceSource, CountCertificateKind, CredentialSelectionId, Digest,
    DigestDomain, EvidenceFreshness, FactProvenance, FactSource, FeatureSupport,
    LocalDurabilityDisposition, MeasurementCertificate, ModelAdapterProfileId, ModelFamilyId,
    ModelId, ModelImplementationIdentity, NamespaceId, OutputBoundDisposition, OutputPolicy,
    ParallelToolDisposition, ProcessingTierDisposition, ProtocolId, ProviderAuthorityClassId,
    ProviderBehaviorConfiguration, ProviderProfileRevisionId, ProviderSemanticEvidence,
    ProviderStorageDisposition, ReasoningEffortDisposition, ReasoningIncludeDisposition,
    ReasoningSummaryDisposition, ReplayDisposition, ResolvedModelDescriptor,
    ResponseStateDisposition, RetentionDisposition, RouteId, Support, Timestamp, ToolChoice,
    ToolPresentationMode,
};
use thiserror::Error;

use plakous_model::{
    CompiledProviderConfiguration, EffectiveProviderConfiguration, FamilyPolicyEnvelope,
    ProviderRouteSelection, ResolvedProviderAuthorityBinding, RuntimeModelAuthority,
    SelectedProviderConfiguration,
};

mod wire;

const PROFILE: &str = "openai-compat.chat.v1";
const FAMILY: &str = "chat-completions-family";
const ACCOUNTING: &str = "openai-compat-wire-bytes-v1";
const LOWERING: &str = "openai-compat-chat-lowering-v1";
const PROJECTION: &str = "openai-compat-chat-canonical-v1";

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
        let scheme = if self.origin.is_plain_http() {
            "http"
        } else {
            "https"
        };
        format!(
            "{scheme}://{}{}",
            self.origin.binding_authority(),
            self.path
        )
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
    client: Client,
    authorization: Option<HeaderValue>,
    generation: u64,
    credential_binding: Option<CredentialBinding>,
    clock: Arc<dyn Clock>,
}

enum CredentialBinding {
    #[cfg(not(target_arch = "wasm32"))]
    Local(String),
    Gateway(String),
}

impl ChatClient {
    /// Binds an optional caller-owned API key to a validated endpoint.
    ///
    /// # Errors
    /// Returns an error for an invalid bearer header or HTTP client configuration.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn connect(endpoint: Endpoint, key: Option<ApiKey>) -> Result<Self, BuildError> {
        let (authorization, generation, credential_binding) = key
            .map(|key| {
                let exact = key.generation_grant(CredentialProviderTag::OpenAiCompat, ());
                let bytes = exact.fingerprint();
                let generation =
                    u64::from_be_bytes(bytes.as_bytes().first_chunk().copied().unwrap_or_default())
                        .max(1);
                let field = CredentialField::bearer(key.expose_secret().as_bytes());
                sensitive_header_value(field.into_header_bytes())
                    .map(|header| {
                        (
                            Some(header),
                            generation,
                            Some(CredentialBinding::Local(bytes.to_hex())),
                        )
                    })
                    .map_err(|_| BuildError::Credential)
            })
            .transpose()?
            .unwrap_or((None, 1, None));
        Self::connect_with(
            endpoint,
            &crate::transport::RouteTransport::direct(),
            authorization,
            generation,
            credential_binding,
            Arc::new(SystemClock),
        )
    }

    /// Binds a gateway's custodied authorization field without receiving the bearer value.
    ///
    /// # Errors
    /// Rejects a direct transport, invalid header, or invalid client configuration.
    pub fn connect_custodied(
        endpoint: Endpoint,
        transport: &crate::transport::RouteTransport,
        field: CredentialField,
        generation: u64,
        custody_binding: String,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BuildError> {
        if transport.is_direct() || generation == 0 {
            return Err(BuildError::Credential);
        }
        let authorization = sensitive_header_value(field.into_header_bytes())
            .map_err(|_| BuildError::Credential)?;
        Self::connect_with(
            endpoint,
            transport,
            Some(authorization),
            generation,
            Some(CredentialBinding::Gateway(custody_binding)),
            clock,
        )
    }

    fn connect_with(
        endpoint: Endpoint,
        transport: &crate::transport::RouteTransport,
        authorization: Option<HeaderValue>,
        generation: u64,
        credential_binding: Option<CredentialBinding>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, BuildError> {
        #[cfg(target_arch = "wasm32")]
        let client = Client::relayed_route(transport, Limits::for_streaming_inference())
            .ok_or(BuildError::Transport)?;
        #[cfg(not(target_arch = "wasm32"))]
        let client = Client::new_http1(Limits::for_streaming_inference())
            .map_err(|_| BuildError::Transport)?;
        Ok(Self {
            endpoint,
            #[cfg(not(target_arch = "wasm32"))]
            client: transport.client(client),
            #[cfg(target_arch = "wasm32")]
            client,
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
            Some(CredentialBinding::Gateway(binding)) => ("gateway-bearer", Some(binding)),
            #[cfg(not(target_arch = "wasm32"))]
            Some(CredentialBinding::Local(binding)) => ("local-bearer", Some(binding)),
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
        let mut capabilities = [Capability::Streaming, Capability::Tools]
            .into_iter()
            .map(|capability| {
                (
                    capability,
                    FeatureSupport::new(
                        Support::Native,
                        CapabilityConstraints::new(None, None),
                        provenance,
                    ),
                )
            })
            .collect::<BTreeMap<_, _>>();
        if profile.reasoning_field {
            capabilities.insert(
                Capability::Reasoning,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::new(None, None),
                    provenance,
                ),
            );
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
        let model = Arc::new(wire::ChatModel {
            route: wire::Compat {
                endpoint: self.endpoint.clone(),
                authorization: self.authorization.clone(),
                profile,
            },
            client: self.client.clone(),
            authority: authority.clone(),
            configuration: configuration.clone(),
            clock: Arc::clone(&self.clock),
        });
        Ok(ConfiguredLanguageModel::custom(
            model,
            configuration,
            authority,
        )?)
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
