//! The two Anthropic routes opened through their public constructors
//! against a scripted loopback peer, and one turn run to its terminal.

use std::collections::BTreeMap;
use std::num::{NonZeroU32, NonZeroU64};
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::StreamExt as _;
use plakous_model::subscription_limit::{
    InMemorySubscriptionRequestGate, SubscriptionGateClock, SubscriptionRequestLimits,
};
use plakous_model::{
    AttemptId, BranchId, CachePolicy, CancellationToken, CapabilityRequirement, Clock,
    ConfiguredLanguageModel, ConfiguredTool, ContentBlock, ContextAdmissionRequirement,
    ConversationItem, ConversationView, CredentialSelectionId, Digest, DigestDomain, EntryId,
    GenerationLimits, LocalDurabilityDisposition, ModelAdapterProfileId, ModelCacheAffinity,
    ModelCallContext, ModelError, ModelEvent, ModelId, ModelPreparationContext, ModelRequest,
    ModelResponse, OutputBoundDisposition, OutputPolicy, ParallelToolDisposition, ProtocolId,
    Provenance, ProviderAuthorityClassId, ProviderBehaviorConfiguration, ProviderProfileRevisionId,
    ProviderRouteSelection, ProviderSemanticEvidence, ProviderStorageDisposition, ReasoningEffort,
    ReasoningEffortDisposition, ReasoningIncludeDisposition, ReasoningPolicy,
    ReasoningSummaryDisposition, ReplayDisposition, RequestMetadata,
    ResolvedProviderAuthorityBinding, ResponseStateDisposition, RetentionDisposition, RouteId,
    RunId, SelectedProviderConfiguration, SessionId, SessionLineage, StandardIntegrationAuthority,
    SystemClock, TextBlock, ToolCallerDisposition, ToolChoice, ToolConcurrency, ToolDefinition,
    ToolEffect, ToolExecutionDisposition, ToolInputContract, ToolName, ToolOutputContract,
    ToolPresentationMode, TurnId, ValidationMode,
};
use plakous_providers::anthropic;
use plakous_providers::auth::CredentialGeneration;
use plakous_providers::auth::custody::{
    AccountFacts, Consent, CredentialCustodian, CredentialField, CredentialFields, CustodyError,
    CustodyFuture, CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest, ProfileFacts,
    RefreshRequest,
};

#[allow(dead_code, reason = "each binary uses part of the shared peer")]
#[path = "../parity/peer.rs"]
pub mod peer;

pub use peer::Peer;

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub const API_KEY: &str = "sk-ant-local-fixture-never-production";
pub const CLAUDE_TOKEN: &str = "fixture-claude-access-token";
pub const CLAUDE_ACCOUNT: &str = "00000000-0000-4000-8000-00000000c1a0";

/// A peer answering each request with the next scripted reply, repeating
/// the last one.
pub async fn peer(replies: Vec<Vec<u8>>) -> TestResult<Peer> {
    let last = replies.last().cloned().unwrap_or_default();
    let replies = Arc::new(Mutex::new(replies.into_iter()));
    Peer::tls(Arc::new(move |_: &[u8]| {
        replies
            .lock()
            .ok()
            .and_then(|mut replies| replies.next())
            .unwrap_or_else(|| last.clone())
    }))
    .await
}

/// A complete reply with `status`, extra header lines and `body`.
pub fn response(status: &str, content_type: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    peer::reply(status, content_type, headers, body)
}

/// One text reply from `model`.
pub fn success(model: &str) -> String {
    SUCCESS_SSE.replace("claude-fixture", model)
}

/// A `200` event stream carrying `request-id: req`.
pub fn sse(request_id: &str, body: &str) -> Vec<u8> {
    peer::ok(
        "text/event-stream",
        &format!("request-id: {request_id}\r\n"),
        body.as_bytes(),
    )
}

/// One text reply.
pub const SUCCESS_SSE: &str = concat!(
    "event: message_start\n",
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_local_01\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"claude-fixture\",\"content\":[],\"stop_reason\":null,\"usage\":{\"input_tokens\":3,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\n",
    "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    "event: content_block_delta\n",
    "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"local\"}}\n\n",
    "event: content_block_stop\n",
    "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
    "event: message_delta\n",
    "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":1}}\n\n",
    "event: message_stop\n",
    "data: {\"type\":\"message_stop\"}\n\n",
);

/// A Ready login whose refresh, when `renews`, moves to the next generation.
pub struct Custodian {
    facts: Mutex<AccountFacts>,
    renews: bool,
    pub refreshes: AtomicUsize,
    generation: AtomicU64,
}

impl Custodian {
    pub fn ready(renews: bool) -> TestResult<Arc<Self>> {
        let profile = anthropic::ClaudeSubscriptionIntegrationProfile;
        let digest =
            |label: &str| IdentityDigest::derive(b"plakous-anthropic", &[label.as_bytes()]);
        let wire_identity = [
            (
                anthropic::CLAUDE_ACCOUNT_UUID_IDENTITY,
                CLAUDE_ACCOUNT.to_owned(),
            ),
            (anthropic::CLAUDE_DEVICE_ID_IDENTITY, "ab".repeat(32)),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect::<BTreeMap<_, _>>();
        Ok(Arc::new(Self {
            facts: Mutex::new(AccountFacts {
                slot: CustodySlot::new("claude")?,
                status: CustodyStatus::Ready,
                generation: Some(CredentialGeneration::new(1)?),
                access_expires_at_unix_ms: Some(4_102_444_800_000),
                selection_epoch_digest: Some(digest("selection")),
                account_binding: Some(digest("account")),
                credential_authority: Some(digest("authority")),
                profile: Some(ProfileFacts {
                    id: profile.id().to_owned(),
                    contract_revision: profile.notice_revision().to_owned(),
                    consent: Consent::Current,
                    review_expires_at_unix_ms: None,
                }),
                key: None,
                wire_identity,
            }),
            renews,
            refreshes: AtomicUsize::new(0),
            generation: AtomicU64::new(1),
        }))
    }

    fn current(&self) -> AccountFacts {
        self.facts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl CredentialCustodian for Custodian {
    fn facts<'a>(&'a self, _: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { Ok(self.current()) })
    }

    fn refresh<'a>(
        &'a self,
        _: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            if self.renews && matches!(request, RefreshRequest::AfterRejection { .. }) {
                self.refreshes.fetch_add(1, Ordering::SeqCst);
                let next = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                let mut facts = self
                    .facts
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                facts.generation =
                    Some(CredentialGeneration::new(next).map_err(|_| CustodyError::Internal)?);
            }
            Ok(self.current())
        })
    }

    fn fields<'a>(
        &'a self,
        _: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            if Some(*expected) != self.current().expected_fence() {
                return Err(CustodyError::AccountChanged);
            }
            let mut fields = CredentialFields::new();
            fields.push(
                "authorization",
                CredentialField::bearer(CLAUDE_TOKEN.as_bytes()),
            );
            Ok(fields)
        })
    }
}

struct ZeroClock;

impl SubscriptionGateClock for ZeroClock {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

/// What a test varies on a route: its model, effort and tools.
#[derive(Clone)]
pub struct Shape {
    pub model: &'static str,
    pub effort: Option<ReasoningEffort>,
    pub tools: Vec<ConfiguredTool>,
    pub choice: ToolChoice,
}

impl Shape {
    pub fn new(model: &'static str, effort: Option<ReasoningEffort>) -> Self {
        Self {
            model,
            effort,
            tools: Vec::new(),
            choice: ToolChoice::None,
        }
    }

    pub fn with_tools(mut self, choice: ToolChoice) -> TestResult<Self> {
        self.tools = vec![lookup()?];
        self.choice = choice;
        Ok(self)
    }

    fn behavior(
        &self,
        profile: &str,
        revision: &str,
        output: u32,
        cache: bool,
    ) -> TestResult<ProviderBehaviorConfiguration> {
        Ok(ProviderBehaviorConfiguration {
            processing_tier: plakous_model::ProcessingTierDisposition::Standard,
            tool_mode: ToolPresentationMode::Direct,
            reasoning_effort: self.effort.map_or(
                ReasoningEffortDisposition::Disabled,
                ReasoningEffortDisposition::Enabled,
            ),
            reasoning_summary: ReasoningSummaryDisposition::Omit,
            reasoning_include: ReasoningIncludeDisposition::Omit,
            replay: ReplayDisposition::StrictEncrypted,
            cache: if cache {
                CachePolicy::Enabled {
                    requirement: CapabilityRequirement::Required,
                }
            } else {
                CachePolicy::Disabled
            },
            tools: self.tools.clone(),
            hosted_tools: Vec::new(),
            // A forced choice is per request; the configuration admits tools.
            tool_choice: if self.tools.is_empty() {
                ToolChoice::None
            } else {
                ToolChoice::Auto
            },
            parallel_tools: ParallelToolDisposition::Disabled,
            output: OutputPolicy::default(),
            output_bound: OutputBoundDisposition::Enforced(
                NonZeroU32::new(output).ok_or("output bound")?,
            ),
            storage: ProviderStorageDisposition::OmittedRouteContract,
            retention: RetentionDisposition::RouteContract {
                profile: ModelAdapterProfileId::new(profile)?,
                revision: ProviderProfileRevisionId::new(revision)?,
            },
            response_state: ResponseStateDisposition::Stateless,
            context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
            local_durability: LocalDurabilityDisposition::Ephemeral,
        })
    }
}

/// The API route over `peer`, dialed at its production origin.
pub async fn api(shape: &Shape, peer: &Peer) -> TestResult<ConfiguredLanguageModel> {
    let source: Arc<anthropic::AnthropicKeySource> = Arc::new(
        plakous_providers::auth::api_key::StaticApiKeySource::for_key(
            anthropic::ApiKey::new(API_KEY)?,
            plakous_providers::auth::api_key::CredentialProviderTag::AnthropicPlatform,
            anthropic::ANTHROPIC_PLATFORM_ORIGIN,
            None,
            (),
        ),
    );
    Ok(anthropic::AnthropicLanguageModel::configured_with_client(
        source,
        "fixture-account",
        &anthropic::AnthropicApiModel::bundled(shape.model)?,
        b"fixture-admitted-facts",
        shape.behavior(
            anthropic::ANTHROPIC_API_ADAPTIVE_PROFILE_ID,
            "messages-local-retention-v1",
            64,
            false,
        )?,
        NonZeroU64::new(64_000).ok_or("input bound")?,
        peer.dialing(&["https://api.anthropic.com/"])?,
    )
    .await?)
}

/// The Claude subscription route over `custodian` and `peer`, configured
/// as the product selects it.
pub async fn claude(
    shape: &Shape,
    custodian: Arc<Custodian>,
    peer: &Peer,
) -> TestResult<ConfiguredLanguageModel> {
    let profile = anthropic::ClaudeSubscriptionIntegrationProfile;
    let acceptance = anthropic::ClaudeCompatibilityAcceptance::accept_exact(
        profile.id(),
        profile.source_revision(),
        profile.notice_revision(),
        profile.kill_switch_revision(),
        SystemClock.now(),
    )?;
    let client = peer.dialing(&["https://api.anthropic.com/"])?;
    let gate = Arc::new(InMemorySubscriptionRequestGate::new(
        SubscriptionRequestLimits::new(4, 8, 16, 1_000_000, None, 0)?,
        Arc::new(ZeroClock),
    ));
    let (model, authority, descriptor) = anthropic::ClaudeNativeAuthManager::custodied(
        custodian,
        CustodySlot::new("claude")?,
        client.clone(),
        acceptance,
    )
    .await?
    .with_subscription_request_gate(gate)
    .resolve_model(shape.model, client, SessionLineage::Root)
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
        ModelId::new(shape.model)?,
    );
    let behavior = shape.behavior(
        anthropic::CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
        anthropic::CLAUDE_OAUTH_SOURCE_REVISION,
        anthropic::claude_max_output_tokens(shape.model),
        true,
    )?;
    let selected = SelectedProviderConfiguration::new(route, behavior)?;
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
        anthropic::claude_oauth_beta_header(shape.model),
    )?;
    Ok(ConfiguredLanguageModel::new(
        &StandardIntegrationAuthority::release_owned(),
        model,
        configuration,
        authority,
    )?)
}

/// The structured `lookup` function tool.
pub fn lookup() -> TestResult<ConfiguredTool> {
    Ok(ConfiguredTool::new(
        ToolDefinition::new(
            ToolName::new("lookup")?,
            "1.0.0",
            "Look up a value",
            ToolInputContract::structured(serde_json::json!({
                "$schema": "https://json-schema.org/draft/2020-12/schema",
                "type": "object",
                "properties": {"q": {"type": "string"}},
                "required": ["q"],
                "additionalProperties": false
            }))?,
            ToolOutputContract::portable_model_content(),
            ToolConcurrency::Serial,
            ToolEffect::ReadOnly,
        )?,
        ToolExecutionDisposition::Local,
        ToolCallerDisposition::DirectOnly,
    ))
}

/// One user turn against `configured`, carrying its configured behavior.
fn request(
    configured: &ConfiguredLanguageModel,
    text: &str,
    choice: ToolChoice,
) -> TestResult<ModelRequest> {
    let behavior = configured.configuration().selected().behavior();
    let reasoning = match behavior.reasoning_effort {
        ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
            requirement: CapabilityRequirement::Required,
        },
        ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
    };
    let history = vec![ConversationItem::new(
        EntryId::from_str("00000000-0000-4000-8000-000000000101")?,
        plakous_model::Actor::User,
        vec![ContentBlock::Text(TextBlock::new(text, None)?)],
        Provenance::UserInput,
    )?];
    Ok(ModelRequest::builder(
        configured.configuration().selected_identity(),
        configured.configuration().effective_identity(),
        ConversationView::from_items(history)?,
        RequestMetadata::for_turn(
            RunId::from_str("00000000-0000-4000-8000-000000000020")?,
            TurnId::from_str("00000000-0000-4000-8000-000000000030")?,
            AttemptId::from_str("00000000-0000-4000-8000-000000000040")?,
            SystemClock.now(),
        ),
    )
    .tools(behavior.tools.clone())
    .tool_choice(choice)
    .reasoning(reasoning)
    .limits(GenerationLimits::new(NonZeroU32::new(64), Vec::new())?)
    .context_admission_requirement(behavior.context_evidence_requirement)
    .cache(behavior.cache)
    .resolved_harness_plan_identity(Digest::sha256(
        DigestDomain::ResolvedHarnessPlan,
        1,
        &[b"plakous-anthropic-fixture-v1"],
    )?)
    .build()?)
}

/// How one turn ended.
pub enum Outcome {
    /// Refused before anything was sent.
    Refused(String),
    /// Ran to a terminal or an error; every event it streamed.
    Ran(Vec<Result<ModelEvent, ModelError>>),
}

impl Outcome {
    /// The terminal response, when the turn completed.
    pub fn response(&self) -> Option<&ModelResponse> {
        let Self::Ran(events) = self else {
            return None;
        };
        events.iter().find_map(|event| match event {
            Ok(ModelEvent::ResponseCompleted(response)) => Some(response),
            _ => None,
        })
    }

    /// The error the turn ended with.
    pub fn error(&self) -> Option<&ModelError> {
        let Self::Ran(events) = self else {
            return None;
        };
        events.iter().find_map(|event| event.as_ref().err())
    }

    /// Retries the turn actually waited out, not declined ones.
    pub fn retries(&self) -> Vec<plakous_model::ModelRetry> {
        let Self::Ran(events) = self else {
            return Vec::new();
        };
        events
            .iter()
            .filter_map(|event| match event {
                Ok(ModelEvent::Retry(retry)) if retry.loss().declined_reason.is_none() => {
                    Some(retry.clone())
                }
                _ => None,
            })
            .collect()
    }

    /// The reasons retries were declined.
    pub fn declined(&self) -> Vec<plakous_model::ModelRetryDeclineReason> {
        let Self::Ran(events) = self else {
            return Vec::new();
        };
        events
            .iter()
            .filter_map(|event| match event {
                Ok(ModelEvent::Retry(retry)) => retry.loss().declined_reason,
                _ => None,
            })
            .collect()
    }
}

/// Runs one turn to its terminal under a liveness bound.
pub async fn turn(
    configured: &ConfiguredLanguageModel,
    text: &str,
    cancellation: CancellationToken,
) -> TestResult<Outcome> {
    let choice = configured
        .configuration()
        .selected()
        .behavior()
        .tool_choice
        .clone();
    turn_with(configured, text, choice, cancellation).await
}

/// [`turn`] with the request's own tool choice.
pub async fn turn_with(
    configured: &ConfiguredLanguageModel,
    text: &str,
    choice: ToolChoice,
    cancellation: CancellationToken,
) -> TestResult<Outcome> {
    let run = async {
        let now = SystemClock.now();
        let request = request(configured, text, choice)?;
        let plan = match configured
            .registered()
            .descriptor()
            .validate_request(request, ValidationMode::Strict)
        {
            Ok(plan) => plan,
            Err(error) => return Ok(Outcome::Refused(error.to_string())),
        };
        let model = configured.model();
        let authority = model.clone().revalidate_runtime_authority(now).await?;
        let affinity = ModelCacheAffinity::from_runtime_entropy(
            SessionId::try_from(uuid::Uuid::from_u128(0x5e5))?,
            BranchId::try_from(uuid::Uuid::from_u128(0xb1))?,
            0,
            [7; 32],
        )?;
        let context = ModelPreparationContext::new(authority, now).with_cache_affinity(affinity);
        let prepared = match model.prepare_call(plan, context) {
            Ok(prepared) => prepared,
            Err(error) => return Ok(Outcome::Refused(error.to_string())),
        };
        let attempt = AttemptId::from_str("00000000-0000-4000-8000-000000000040")?;
        let mut events = Vec::new();
        match prepared
            .start(ModelCallContext::new(attempt, cancellation, None).with_ordinary_round())
            .await
        {
            Err(error) => events.push(Err(error)),
            Ok(mut stream) => {
                while let Some(event) = stream.next().await {
                    // The agent refuses any event after the terminal response.
                    let ended = events
                        .iter()
                        .any(|event| matches!(event, Ok(ModelEvent::ResponseCompleted(_))));
                    assert!(!ended, "an event after the terminal response: {event:?}");
                    events.push(event);
                }
            }
        }
        Ok(Outcome::Ran(events))
    };
    tokio::time::timeout(std::time::Duration::from_secs(30), run).await?
}

/// Splits one captured request into its lowercased head and body.
pub fn split(request: &[u8]) -> TestResult<(String, serde_json::Value)> {
    let end = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("request head")?
        + 4;
    Ok((
        String::from_utf8_lossy(&request[..end]).to_ascii_lowercase(),
        serde_json::from_slice(&request[end..])?,
    ))
}

/// The value of header `name` in a lowercased head.
pub fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines()
        .find_map(|line| line.strip_prefix(&format!("{name}: ")))
}
