//! Each route's public constructor, bound to a loopback peer.
//!
//! A route is configured once per plan through the same constructor the
//! product uses, with only the dial origin and trust anchors replaced. The
//! credential values below are synthetic and are replaced by their header
//! names in every golden.

use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use plakous_model::{
    CachePolicy, CapacityCertificate, CapacityRule, Clock, ConfiguredLanguageModel,
    ContextAdmissionRequirement, ContextContract, ContextEvidenceSource, CountCertificateKind,
    CredentialSelectionId, Digest, DigestDomain, EvidenceFreshness, FixedClock,
    LocalDurabilityDisposition, MeasurementCertificate, ModelAdapterProfileId,
    OutputBoundDisposition, OutputPolicy, ParallelToolDisposition, ProtocolId,
    ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderRouteSelection, ProviderStorageDisposition, ReasoningEffort,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningSummaryDisposition,
    ReplayDisposition, ResponseStateDisposition, RetentionDisposition, RouteId,
    RuntimeModelAuthority, SelectedProviderConfiguration, SystemClock, Timestamp, ToolChoice,
    ToolPresentationMode,
};

use plakous_model::{
    CapabilityRequirement, ModelId, ProviderSemanticEvidence, ResolvedProviderAuthorityBinding,
    SessionLineage, StandardIntegrationAuthority,
};
use plakous_providers::auth::custody::CustodySlot;

use super::TestResult;
use super::oauth::{FixtureCustodian, request_gate};
use super::peer::{self, Peer, Responder};
use super::plans::Plan;

/// The wire grammar a route speaks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Api {
    Messages,
    Responses,
    Chat,
}

/// One route under parity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Route {
    AnthropicApi,
    OpenAiPlatform,
    XaiApi,
    OpenRouterChat,
    OpenRouterResponses,
    OpenRouterMessages,
    OpenAiCompat,
    ClaudeOAuth,
}

const ANTHROPIC_KEY: &str = "parity-anthropic-api-key";
const OPENAI_KEY: &str = "parity-openai-platform-key";
const XAI_KEY: &str = "parity-xai-platform-key";
const OPENROUTER_KEY: &str = "parity-openrouter-api-key";
const COMPAT_KEY: &str = "parity-compat-bearer";
const OPENROUTER_MODEL: &str = "vendor/model-v1";
const COMPAT_MODEL: &str = "parity-compat-model";
const CLAUDE_TOKEN: &str = "parity-claude-access-token";
const CLAUDE_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a0";

impl Route {
    /// The golden directory name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::AnthropicApi => "anthropic_api",
            Self::OpenAiPlatform => "openai_platform",
            Self::XaiApi => "xai_api",
            Self::OpenRouterChat => "openrouter_chat",
            Self::OpenRouterResponses => "openrouter_responses",
            Self::OpenRouterMessages => "openrouter_messages",
            Self::OpenAiCompat => "openai_compat",
            Self::ClaudeOAuth => "claude_oauth",
        }
    }

    /// The wire grammar.
    pub const fn api(self) -> Api {
        match self {
            Self::AnthropicApi | Self::ClaudeOAuth | Self::OpenRouterMessages => Api::Messages,
            Self::OpenAiPlatform | Self::XaiApi | Self::OpenRouterResponses => Api::Responses,
            Self::OpenRouterChat | Self::OpenAiCompat => Api::Chat,
        }
    }

    /// The model the route requests and the peer reports.
    pub fn model(self) -> &'static str {
        match self {
            Self::AnthropicApi | Self::ClaudeOAuth => {
                plakous_providers::anthropic::CLAUDE_SONNET_5_MODEL_ID
            }
            Self::OpenAiPlatform => {
                plakous_providers::routes::openai_api::OpenAiPlatformModelFacts::Gpt56Luna
                    .model_id()
            }
            Self::XaiApi => plakous_providers::xai::XAI_PLATFORM_GROK_46_MODEL,
            Self::OpenRouterChat | Self::OpenRouterResponses | Self::OpenRouterMessages => {
                OPENROUTER_MODEL
            }
            Self::OpenAiCompat => COMPAT_MODEL,
        }
    }

    /// Every credential value this route can send.
    pub const fn secrets(self) -> &'static [&'static str] {
        match self {
            Self::AnthropicApi => &[ANTHROPIC_KEY],
            Self::OpenAiPlatform => &[OPENAI_KEY],
            Self::XaiApi => &[XAI_KEY],
            Self::OpenRouterChat | Self::OpenRouterResponses | Self::OpenRouterMessages => {
                &[OPENROUTER_KEY]
            }
            Self::OpenAiCompat => &[COMPAT_KEY],
            Self::ClaudeOAuth => &[CLAUDE_TOKEN],
        }
    }

    /// The time preparation and revalidation read.
    pub fn now(self) -> Timestamp {
        match self {
            Self::AnthropicApi | Self::ClaudeOAuth | Self::OpenAiCompat => SystemClock.now(),
            Self::OpenAiPlatform => review(
                plakous_providers::routes::openai_api::OPENAI_PLATFORM_MODEL_MANIFEST_REVIEW_DUE_AT_UNIX_SECONDS,
            ),
            Self::XaiApi => review(plakous_providers::xai::XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS),
            Self::OpenRouterChat | Self::OpenRouterResponses | Self::OpenRouterMessages => {
                review(plakous_providers::openrouter::OPENROUTER_CHAT_REVIEW_DUE_AT)
            }
        }
    }

    /// The scripted body of one inference reply.
    pub fn body(self, reply: &super::sse::Reply) -> String {
        match self.api() {
            Api::Messages => reply.messages(self.model()),
            // OpenRouter closes a Responses stream with `[DONE]`.
            Api::Responses if self == Self::OpenRouterResponses => {
                reply.responses(self.model()) + "data: [DONE]\n\n"
            }
            Api::Responses => reply.responses(self.model()),
            Api::Chat => reply.chat(self.model()),
        }
    }

    /// A peer that answers this route's control-plane reads and serves
    /// `bodies` to its inference POSTs in order, repeating the last one for
    /// any retry.
    pub async fn peer(self, bodies: Vec<String>) -> TestResult<Peer> {
        let last = bodies.last().cloned().unwrap_or_default();
        let bodies = Arc::new(std::sync::Mutex::new(bodies.into_iter()));
        let responder: Responder = Arc::new(move |request: &[u8]| {
            let line = peer::request_line(request);
            if line.starts_with("GET ") && line.contains("/endpoints") {
                return peer::ok(
                    "application/json",
                    "",
                    serde_json::json!({"data":{"id":OPENROUTER_MODEL,"endpoints":[{
                        "tag":"provider/model-v1","provider_name":"Provider",
                        "supported_parameters":["tools","tool_choice","max_tokens","reasoning","response_format","structured_outputs"]
                    }]}})
                    .to_string()
                    .as_bytes(),
                );
            }
            if line.starts_with("GET ") {
                return peer::ok(
                    "application/json",
                    "",
                    serde_json::json!({"data":[{
                        "id":OPENROUTER_MODEL,"canonical_slug":OPENROUTER_MODEL,"context_length":65536,
                        "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
                        "supported_parameters":["tools","tool_choice","max_tokens","reasoning","response_format","structured_outputs"]
                    }],"links":{},"total_count":1})
                    .to_string()
                    .as_bytes(),
                );
            }
            let body = bodies
                .lock()
                .ok()
                .and_then(|mut bodies| bodies.next())
                .unwrap_or_else(|| last.clone());
            peer::ok(
                "text/event-stream",
                "request-id: req_parity\r\nx-request-id: req_parity\r\n",
                body.as_bytes(),
            )
        });
        if self == Self::OpenAiCompat {
            Peer::plain(responder).await
        } else {
            Peer::tls(responder).await
        }
    }

    /// Configures this route for `plan` against `peer`.
    pub async fn configure(self, plan: Plan, peer: &Peer) -> TestResult<ConfiguredLanguageModel> {
        match self {
            Self::AnthropicApi => {
                let source: Arc<plakous_providers::anthropic::AnthropicKeySource> = Arc::new(
                    plakous_providers::auth::api_key::StaticApiKeySource::for_key(
                        plakous_providers::anthropic::ApiKey::new(ANTHROPIC_KEY)?,
                        plakous_providers::auth::api_key::CredentialProviderTag::AnthropicPlatform,
                        plakous_providers::anthropic::ANTHROPIC_PLATFORM_ORIGIN,
                        None,
                        (),
                    ),
                );
                let base = base_behavior(
                    ReasoningEffortDisposition::Enabled(ReasoningEffort::Low),
                    ReasoningIncludeDisposition::Omit,
                    ReasoningSummaryDisposition::Omit,
                    ProviderStorageDisposition::OmittedRouteContract,
                    plakous_providers::anthropic::ANTHROPIC_API_ADAPTIVE_PROFILE_ID,
                    "messages-local-retention-v1",
                )?;
                Ok(
                    plakous_providers::anthropic::AnthropicLanguageModel::configured_with_local_transport(
                        source,
                        "parity-account",
                        &plakous_providers::anthropic::AnthropicApiModel::bundled(self.model())?,
                        b"parity-admitted-facts",
                        plan.behavior(&base)?,
                        NonZeroU64::new(64_000).ok_or("input bound")?,
                        peer.client.clone(),
                        peer.origin.clone(),
                    )?,
                )
            }
            Self::OpenAiPlatform => {
                use plakous_providers::routes::openai_api as openai;
                let reference = openai::CredentialReference::application("parity-platform")?;
                let source = Arc::new(openai::static_openai_api_key_source(
                    openai::ApiKey::new(OPENAI_KEY)?,
                    reference.clone(),
                    openai::CredentialAuthorityId::new("parity-platform-authority")?,
                ));
                let authority = openai::OpenAiPlatformModelBuilder::new(
                    reference,
                    source,
                    openai::OpenAiPlatformModelFacts::Gpt56Luna,
                    openai::PlatformStoragePolicy::Stateless,
                    openai::PlatformProjectPolicy::Project(openai::OpenAiProjectId::new(
                        "proj_parity",
                    )?),
                )
                .clock(Arc::new(FixedClock::new(self.now())))
                .context_envelope(NonZeroU64::new(65_536).ok_or("envelope")?)
                .seal()?;
                let descriptor = authority.descriptor();
                let revision =
                    ProviderProfileRevisionId::new(openai::OPENAI_RESPONSES_ADAPTER_REVISION)?;
                let base = ProviderBehaviorConfiguration {
                    storage: ProviderStorageDisposition::DisabledOnWire,
                    local_durability: LocalDurabilityDisposition::DurableRequired,
                    ..base_behavior_with_retention(
                        ReasoningEffortDisposition::Enabled(ReasoningEffort::Low),
                        ReasoningIncludeDisposition::EncryptedContent,
                        ReasoningSummaryDisposition::Auto,
                        RetentionDisposition::RouteContract {
                            profile: descriptor.profile().clone(),
                            revision: revision.clone(),
                        },
                    )?
                };
                let selected = SelectedProviderConfiguration::new(
                    ProviderRouteSelection::new(
                        ProtocolId::new(openai::OPENAI_RESPONSES_PROTOCOL_ID)?,
                        RouteId::new(openai::OPENAI_PLATFORM_ROUTE_ID)?,
                        descriptor.profile().clone(),
                        revision,
                        ModelAdapterProfileId::new(openai::OPENAI_PLATFORM_AUTH_PROFILE_ID)?,
                        ProviderProfileRevisionId::new(openai::OPENAI_PLATFORM_AUTH_REVISION)?,
                        ProviderAuthorityClassId::new(openai::OPENAI_PLATFORM_AUTHORITY_CLASS)?,
                        CredentialSelectionId::new(openai::OPENAI_PLATFORM_CREDENTIAL_SELECTION)?,
                        descriptor.requested_model().clone(),
                    ),
                    plan.behavior(&base)?,
                )?;
                let model = Arc::new(openai::OpenAiPlatformModel::with_local_transport(
                    authority,
                    selected,
                    peer.client.clone(),
                    peer.origin.clone(),
                )?);
                Ok(model.configured().await?)
            }
            Self::XaiApi => {
                use plakous_providers::xai;
                let authority =
                    xai::XaiPlatformApiKeyAuthority::new("parity-account", "parity-xai-key", 1)?;
                let source: Arc<xai::XaiPlatformKeySource> = Arc::new(
                    plakous_providers::auth::api_key::StaticApiKeySource::for_key(
                        xai::ApiKey::new(XAI_KEY)?,
                        plakous_providers::auth::api_key::CredentialProviderTag::XaiPlatform,
                        "https://api.x.ai",
                        None,
                        authority.clone(),
                    ),
                );
                let base = ProviderBehaviorConfiguration {
                    storage: ProviderStorageDisposition::DisabledOnWire,
                    local_durability: LocalDurabilityDisposition::DurableRequired,
                    ..base_behavior(
                        ReasoningEffortDisposition::Enabled(ReasoningEffort::Low),
                        ReasoningIncludeDisposition::EncryptedContent,
                        ReasoningSummaryDisposition::Omit,
                        ProviderStorageDisposition::DisabledOnWire,
                        xai::XAI_PLATFORM_GROK_46_PROFILE,
                        xai::XAI_PLATFORM_EXECUTION_REVISION,
                    )?
                };
                let selection =
                    xai::xai_platform_selection_for(self.model(), plan.behavior(&base)?)?;
                let model = Arc::new(xai::XaiPlatformModel::with_local_transport(
                    authority,
                    source,
                    NonZeroU64::new(65_536).ok_or("input bound")?,
                    selection,
                    Arc::new(FixedClock::new(self.now())),
                    peer.client.clone(),
                    peer.origin.clone(),
                )?);
                Ok(model.configured().await?)
            }
            Self::OpenRouterChat | Self::OpenRouterResponses | Self::OpenRouterMessages => {
                self.openrouter(plan, peer).await
            }
            Self::ClaudeOAuth => self.claude(plan, peer).await,
            Self::OpenAiCompat => {
                use plakous_providers::openai_compat::{ApiKey, ChatClient, ChatProfile, Endpoint};
                let client = ChatClient::connect(
                    Endpoint::parse(&format!("http://{}/v1", peer.authority))?,
                    Some(ApiKey::new(COMPAT_KEY)?),
                )?;
                Ok(client.configure(
                    COMPAT_MODEL,
                    65_536,
                    NonZeroU32::new(64).ok_or("output bound")?,
                    ChatProfile {
                        reasoning_field: true,
                        strict_tool_schemas: false,
                    },
                    plan.tools()?,
                    LocalDurabilityDisposition::Ephemeral,
                )?)
            }
        }
    }

    async fn claude(self, plan: Plan, peer: &Peer) -> TestResult<ConfiguredLanguageModel> {
        use plakous_providers::anthropic;
        let slot = CustodySlot::new("claude")?;
        let profile = anthropic::ClaudeSubscriptionIntegrationProfile;
        let device = "ab".repeat(32);
        let custodian = Arc::new(FixtureCustodian::ready(
            &slot,
            (profile.id(), profile.notice_revision()),
            &[
                (anthropic::CLAUDE_ACCOUNT_UUID_IDENTITY, CLAUDE_ACCOUNT),
                (anthropic::CLAUDE_DEVICE_ID_IDENTITY, &device),
            ],
            vec![("authorization", CLAUDE_TOKEN)],
        )?);
        let acceptance = anthropic::ClaudeCompatibilityAcceptance::accept_exact(
            profile.id(),
            profile.source_revision(),
            profile.notice_revision(),
            profile.kill_switch_revision(),
            self.now(),
        )?;
        let client = peer.dialing(&["https://api.anthropic.com/"])?;
        let (model, authority, descriptor) = anthropic::ClaudeNativeAuthManager::custodied(
            custodian,
            slot,
            client.clone(),
            acceptance,
        )
        .await?
        .with_subscription_request_gate(request_gate()?)
        .resolve_model(self.model(), client, SessionLineage::Root)
        .await?;
        let route = ProviderRouteSelection::new(
            ProtocolId::new(anthropic::CLAUDE_OAUTH_PROTOCOL_ID)?,
            RouteId::new(anthropic::CLAUDE_OAUTH_ROUTE_ID)?,
            ModelAdapterProfileId::new(anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID)?,
            ProviderProfileRevisionId::new(anthropic::CLAUDE_OAUTH_ADAPTER_REVISION)?,
            ModelAdapterProfileId::new(anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID)?,
            ProviderProfileRevisionId::new(anthropic::CLAUDE_OAUTH_SOURCE_REVISION)?,
            ProviderAuthorityClassId::new("oauth-subscription")?,
            CredentialSelectionId::new("primary")?,
            ModelId::new(self.model())?,
        );
        // The product's Claude selection: caching on, no reasoning, the
        // enrolled output ceiling.
        let base = ProviderBehaviorConfiguration {
            cache: CachePolicy::Enabled {
                requirement: CapabilityRequirement::Required,
            },
            output_bound: OutputBoundDisposition::Enforced(
                NonZeroU32::new(anthropic::claude_max_output_tokens(self.model()))
                    .ok_or("output ceiling")?,
            ),
            ..base_behavior(
                ReasoningEffortDisposition::Disabled,
                ReasoningIncludeDisposition::Omit,
                ReasoningSummaryDisposition::Omit,
                ProviderStorageDisposition::OmittedRouteContract,
                anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
                anthropic::CLAUDE_OAUTH_SOURCE_REVISION,
            )?
        };
        let selected = SelectedProviderConfiguration::new(route, plan.behavior(&base)?)?;
        let binding = ResolvedProviderAuthorityBinding::new(
            &descriptor,
            &authority,
            ProviderSemanticEvidence::new(
                1,
                b"plakous-anthropic/claude-oauth-semantic-evidence-v1".to_vec(),
            )?,
        )?;
        let configuration = anthropic::compile_messages_oauth_configuration(
            &selected,
            descriptor,
            binding,
            anthropic::ANTHROPIC_API_VERSION,
            anthropic::claude_oauth_beta_header(self.model()),
        )?;
        Ok(ConfiguredLanguageModel::new(
            &StandardIntegrationAuthority::release_owned(),
            model,
            configuration,
            authority,
        )?)
    }

    async fn openrouter(self, plan: Plan, peer: &Peer) -> TestResult<ConfiguredLanguageModel> {
        use plakous_providers::openrouter;
        let source = Arc::new(openrouter::static_openrouter_api_key_source(
            openrouter::ApiKey::new(OPENROUTER_KEY)?,
            "parity-account",
            "parity-authority",
        )?);
        // The production route, dialed at the peer: a fixture origin would
        // fold the loopback port into the route's account binding.
        let route = openrouter::OpenRouterChatRoute::new_with_retention(
            source,
            openrouter::OpenRouterRetentionPolicy::strict(),
        )?
        .with_clock(Arc::new(FixedClock::new(self.now())));
        let client = peer.dialing(&["https://openrouter.ai/"])?;
        let evidence = route
            .discover_chat_model(
                &client,
                OPENROUTER_MODEL,
                openrouter::OpenRouterChatDiscoveryConfig::default(),
            )
            .await?;
        let (family, accounting, projection, profile, revision) = match self {
            Self::OpenRouterChat => (
                openrouter::CHAT_COMPLETIONS_FAMILY_ID,
                "openrouter-chat-custom-accounting-v1",
                "openrouter-chat-canonical-v1",
                "openrouter.chat.dynamic-v1",
                "openrouter-chat-retention-v1",
            ),
            Self::OpenRouterResponses => (
                "responses-family",
                "responses-wire-bytes-openrouter-v1",
                "responses-canonical-openrouter-v1",
                "openrouter.responses.dynamic-custom-v1",
                "openrouter-responses-integration-v1",
            ),
            _ => (
                openrouter::MESSAGES_FAMILY_ID,
                "openrouter-messages-wire-v1",
                "openrouter-messages-canonical-v2",
                "openrouter.messages.dynamic-custom-v1",
                "openrouter-messages-integration-v1",
            ),
        };
        let contract = openrouter_context(&route, family, accounting, projection)?;
        let base = ProviderBehaviorConfiguration {
            replay: ReplayDisposition::DropUnreplayableReasoning,
            storage: ProviderStorageDisposition::DisabledOnWire,
            ..base_behavior(
                ReasoningEffortDisposition::Disabled,
                ReasoningIncludeDisposition::Omit,
                ReasoningSummaryDisposition::Omit,
                ProviderStorageDisposition::DisabledOnWire,
                profile,
                revision,
            )?
        };
        let behavior = plan.behavior(&base)?;
        Ok(match self {
            Self::OpenRouterChat => {
                openrouter::OpenRouterChatLanguageModel::configured_gateway_managed_behavior(
                    route, evidence, contract, behavior, client,
                )?
            }
            Self::OpenRouterResponses => {
                openrouter::OpenRouterResponsesLanguageModel::configured_gateway_managed_behavior(
                    route, evidence, contract, behavior, client,
                )?
            }
            _ => openrouter::OpenRouterMessagesLanguageModel::configured_gateway_managed_behavior(
                route, evidence, contract, behavior, client,
            )?,
        })
    }
}

fn review(due: u64) -> Timestamp {
    Timestamp::new(due - 90 * 86_400 + 60, 0).expect("review time")
}

fn base_behavior(
    effort: ReasoningEffortDisposition,
    include: ReasoningIncludeDisposition,
    summary: ReasoningSummaryDisposition,
    storage: ProviderStorageDisposition,
    profile: &str,
    revision: &str,
) -> TestResult<ProviderBehaviorConfiguration> {
    Ok(ProviderBehaviorConfiguration {
        storage,
        ..base_behavior_with_retention(
            effort,
            include,
            summary,
            RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(profile)?,
                revision: ProviderProfileRevisionId::new(revision)?,
            },
        )?
    })
}

fn base_behavior_with_retention(
    effort: ReasoningEffortDisposition,
    include: ReasoningIncludeDisposition,
    summary: ReasoningSummaryDisposition,
    retention: RetentionDisposition,
) -> TestResult<ProviderBehaviorConfiguration> {
    Ok(ProviderBehaviorConfiguration {
        processing_tier: plakous_model::ProcessingTierDisposition::Standard,
        tool_mode: ToolPresentationMode::Direct,
        reasoning_effort: effort,
        reasoning_summary: summary,
        reasoning_include: include,
        replay: ReplayDisposition::StrictEncrypted,
        cache: CachePolicy::Disabled,
        tools: Vec::new(),
        hosted_tools: Vec::new(),
        tool_choice: ToolChoice::None,
        parallel_tools: ParallelToolDisposition::Disabled,
        output: OutputPolicy::default(),
        output_bound: OutputBoundDisposition::Enforced(NonZeroU32::new(64).ok_or("output bound")?),
        storage: ProviderStorageDisposition::OmittedRouteContract,
        retention,
        response_state: ResponseStateDisposition::Stateless,
        context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
        local_durability: LocalDurabilityDisposition::Ephemeral,
    })
}

fn openrouter_context(
    route: &plakous_providers::openrouter::OpenRouterChatRoute,
    family: &str,
    accounting: &str,
    projection: &str,
) -> TestResult<ContextContract> {
    let authority = RuntimeModelAuthority::authority_class_for(
        route.identity().account_binding(),
        route.identity().credential_authority_binding(),
    )?;
    let declaration = Digest::sha256(
        DigestDomain::ProviderSemanticEvidence,
        1,
        &[
            b"plakous-parity/openrouter-context-v1",
            route.identity().fingerprint().as_bytes(),
            family.as_bytes(),
        ],
    )?;
    let freshness = EvidenceFreshness::new(Timestamp::new(1, 0)?, None)?;
    let capacity = CapacityCertificate::custom_envelope(
        "plakous-parity-openrouter-capacity",
        "v1",
        CapacityRule::ProviderReservedInput {
            reported_context_window: Some(65_536),
            maximum_projected_input: 32_768,
            auto_compact_input: None,
        },
        authority,
        freshness,
        declaration,
        "v1",
    )?;
    let measurement = MeasurementCertificate::new(
        "plakous-parity-openrouter-measurement",
        "v1",
        "complete-lowered-request-body-utf8-byte-upper-bound",
        "v1",
        ContextEvidenceSource::CallerDeclaration,
        CountCertificateKind::CustomEnvelopeUpperBound { declaration },
        Some(authority),
        freshness,
    )?;
    Ok(ContextContract::new(
        ProtocolId::new(family)?,
        accounting,
        projection,
        "plakous-parity-output-reservation-v1",
        capacity,
        vec![measurement],
    )?)
}
