use std::future::poll_fn;
use std::num::{NonZeroU32, NonZeroU64};
use std::sync::Arc;

use plakous::anthropic::{self, *};
use plakous::api_key::{CredentialProviderTag, StaticApiKeySource};
use plakous::model::*;
use plakous::openai_compat::{self, ChatProfile, Endpoint};
use plakous::openrouter::*;
use plakous::xai::{self, *};
use wasm_bindgen::prelude::*;

use crate::gateway_proof::custody;
use crate::runtime::{UtcClock, WorkerRuntime};
use crate::{Result, require};

const ROUTER_MODEL: &str = "vendor/model-v1:free";
const CHAT_URL: &str = "https://compat.invalid/configured/v1";

#[wasm_bindgen]
pub async fn run_provider_proof(
    caller_key: String,
    raw_key: bool,
) -> std::result::Result<(), JsValue> {
    plakous::runtime::scope(
        Arc::new(WorkerRuntime::new()),
        Arc::new(UtcClock),
        proof(caller_key, raw_key),
    )
    .await
    .map_err(|err| JsValue::from_str(&err.to_string()))
}

async fn proof(caller_key: String, raw_key: bool) -> Result<()> {
    let gateway = custody(caller_key)?;
    let transport = gateway.transport();
    let anthropic: Arc<AnthropicKeySource> = if raw_key {
        Arc::new(StaticApiKeySource::for_key(
            plakous::api_key::ApiKey::new("offline-raw-key")?,
            CredentialProviderTag::AnthropicPlatform,
            ANTHROPIC_PLATFORM_ORIGIN,
            None,
            (),
        ))
    } else {
        Arc::new(gateway.key_source(
            "anthropic-api",
            CredentialProviderTag::AnthropicPlatform,
            ANTHROPIC_PLATFORM_ORIGIN,
            None,
            (),
        )?)
    };
    let listed = if raw_key {
        anthropic_api_bundled_listing()?
    } else {
        let listed = list_anthropic_api_models(anthropic.as_ref(), &transport).await?;
        require(
            listed.len() == 2 && listed[0].id == CLAUDE_SONNET_5_MODEL_ID,
            "Messages pagination changed",
        )?;
        listed
    };
    let admitted = anthropic_api_models(&listed, UtcClock.now().seconds())?;
    let sonnet = admitted
        .iter()
        .find(|model| model.id() == CLAUDE_SONNET_5_MODEL_ID)
        .ok_or("missing reviewed Messages model")?;
    let mut settings = behavior(
        "anthropic.platform.adaptive-client-tools.v1",
        "messages-local-retention-v1",
    )?;
    settings.reasoning_effort = ReasoningEffortDisposition::Enabled(ReasoningEffort::Low);
    settings.replay = ReplayDisposition::StrictEncrypted;
    settings.storage = ProviderStorageDisposition::OmittedRouteContract;
    settings.tool_choice = ToolChoice::Auto;
    let model = anthropic::configured_with_gateway(
        &gateway,
        Arc::new(UtcClock),
        anthropic,
        "anthropic-api",
        sonnet,
        sonnet.facts_digest().as_bytes(),
        settings,
        input_bound()?,
    )
    .await?;
    if raw_key {
        return match call(&model, "reject raw credential").await {
            Err(error) if error.downcast_ref::<ModelError>().is_some() => Ok(()),
            actual => Err(format!("raw credential was not refused: {actual:?}").into()),
        };
    }
    exercise("Anthropic", &model).await?;
    exercise_deadline("Anthropic", &model).await?;

    let endpoint = Endpoint::parse(CHAT_URL)?;
    require(
        openai_compat::connect_gateway(
            &gateway,
            Arc::new(UtcClock),
            endpoint.clone(),
            "openai-compat",
            "foreign",
        )
        .await
        .is_err(),
        "Chat accepted foreign credential binding",
    )?;
    let chat = openai_compat::connect_gateway(
        &gateway,
        Arc::new(UtcClock),
        endpoint,
        "openai-compat",
        "fixture-chat-pin",
    )
    .await?;
    let model = chat.configure(
        "fixture-chat",
        4096,
        output_bound()?,
        ChatProfile::default(),
        Vec::new(),
        LocalDurabilityDisposition::Ephemeral,
    )?;
    exercise("Chat Completions", &model).await?;
    let foreign = openai_compat::connect_gateway(
        &gateway,
        Arc::new(UtcClock),
        Endpoint::parse("https://compat.invalid/foreign/v1")?,
        "openai-compat",
        "fixture-chat-pin",
    )
    .await?
    .configure(
        "fixture-chat",
        4096,
        output_bound()?,
        ChatProfile::default(),
        Vec::new(),
        LocalDurabilityDisposition::Ephemeral,
    )?;
    require(
        call(&foreign, "wrong URL").await.is_err(),
        "Chat dispatched outside the exact configured URL",
    )?;

    let router = OpenRouterChatClient::connect_gateway(
        &gateway,
        Arc::new(UtcClock),
        Arc::new(gateway.key_source(
            "openrouter",
            CredentialProviderTag::OpenRouterPlatform,
            "https://openrouter.ai",
            None,
            OpenRouterCredentialBinding::platform("fixture-account", "fixture-authority")?,
        )?),
        OpenRouterRetentionPolicy::strict(),
    )?;
    require(
        router.list_models().await? == [ROUTER_MODEL],
        "OpenRouter listing changed",
    )?;
    require(
        router.discover_exact("vendor/not-listed").await.is_err(),
        "unknown OpenRouter literal was admitted",
    )?;
    require(
        router
            .discover_exact_with_config(
                ROUTER_MODEL,
                OpenRouterChatDiscoveryConfig {
                    maximum_body_bytes: 8,
                    ..OpenRouterChatDiscoveryConfig::default()
                },
            )
            .await
            .is_err(),
        "oversize OpenRouter listing was admitted",
    )?;
    let evidence = router.discover_exact(ROUTER_MODEL).await?;
    let chat = router.configured_gateway_managed_behavior(
        evidence.clone(),
        router.custom_context_contract(4096, 2048)?,
        behavior("openrouter.chat.dynamic-v1", "openrouter-chat-retention-v1")?,
    )?;
    let messages = router.configured_messages_gateway_managed_behavior(
        evidence.clone(),
        router.custom_messages_context_contract(4096, 2048)?,
        behavior(
            "openrouter.messages.dynamic-custom-v1",
            "openrouter-messages-integration-v1",
        )?,
    )?;
    let responses = router.configured_responses_gateway_managed_behavior(
        evidence,
        router.custom_responses_context_contract(4096, 2048)?,
        behavior(
            "openrouter.responses.dynamic-custom-v1",
            "openrouter-responses-integration-v1",
        )?,
    )?;
    exercise("OpenRouter Chat", &chat).await?;
    exercise("OpenRouter Messages", &messages).await?;
    exercise("OpenRouter Responses", &responses).await?;

    let authority = XaiPlatformApiKeyAuthority::new("fixture-account", "fixture-authority", 1)?;
    let xai = Arc::new(gateway.key_source(
        "xai-api",
        CredentialProviderTag::XaiPlatform,
        "https://api.x.ai",
        None,
        authority.clone(),
    )?);
    let listed = list_xai_api_models(xai.as_ref(), &transport).await?;
    require(
        listed.len() == 1 && listed[0].id == XAI_PLATFORM_GROK_46_MODEL,
        "xAI listing changed",
    )?;
    let admitted = xai_api_models(&listed)?;
    let grok = admitted
        .iter()
        .find(|model| {
            model.id() == XAI_PLATFORM_GROK_46_MODEL && *model.status() == XaiApiModelStatus::Usable
        })
        .ok_or("missing reviewed xAI model")?;
    let mut settings = behavior(
        "xai.platform.grok-4.6.custom-envelope.v1",
        "xai-platform-responses-2026-09-14-v1",
    )?;
    settings.reasoning_effort = ReasoningEffortDisposition::Enabled(ReasoningEffort::Low);
    settings.reasoning_include = ReasoningIncludeDisposition::EncryptedContent;
    settings.replay = ReplayDisposition::StrictEncrypted;
    settings.tool_choice = ToolChoice::Auto;
    settings.local_durability = LocalDurabilityDisposition::DurableRequired;
    let model = xai::configured_with_gateway(
        &gateway,
        Arc::new(UtcClock),
        authority,
        xai,
        input_bound()?,
        xai_platform_selection(settings)?,
        grok.facts_digest().as_bytes(),
    )
    .await?;
    exercise("xAI", &model).await?;
    exercise_deadline("xAI", &model).await
}

fn output_bound() -> Result<NonZeroU32> {
    NonZeroU32::new(64).ok_or_else(|| "invalid output bound".into())
}

fn input_bound() -> Result<NonZeroU64> {
    NonZeroU64::new(65536).ok_or_else(|| "invalid input bound".into())
}

fn behavior(profile: &str, revision: &str) -> Result<ProviderBehaviorConfiguration> {
    Ok(ProviderBehaviorConfiguration {
        processing_tier: ProcessingTierDisposition::Standard,
        tool_mode: ToolPresentationMode::Direct,
        reasoning_effort: ReasoningEffortDisposition::Disabled,
        reasoning_summary: ReasoningSummaryDisposition::Omit,
        reasoning_include: ReasoningIncludeDisposition::Omit,
        replay: ReplayDisposition::DropUnreplayableReasoning,
        cache: CachePolicy::Disabled,
        tools: Vec::new(),
        hosted_tools: Vec::new(),
        tool_choice: ToolChoice::None,
        parallel_tools: ParallelToolDisposition::Disabled,
        output: OutputPolicy::default(),
        output_bound: OutputBoundDisposition::Enforced(output_bound()?),
        storage: ProviderStorageDisposition::DisabledOnWire,
        retention: RetentionDisposition::RouteContract {
            profile: ModelAdapterProfileId::new(profile)?,
            revision: ProviderProfileRevisionId::new(revision)?,
        },
        response_state: ResponseStateDisposition::Stateless,
        context_evidence_requirement: ContextAdmissionRequirement::AnyBounded,
        local_durability: LocalDurabilityDisposition::Ephemeral,
    })
}

async fn exercise(label: &str, model: &ConfiguredLanguageModel) -> Result<()> {
    // OpenRouter Messages reports a denied credential as a protocol failure
    // with HTTP 401, rather than as an Authentication kind.
    let refusal = if label == "OpenRouter Messages" {
        ModelErrorKind::Protocol
    } else {
        ModelErrorKind::Authentication
    };
    for (prompt, expected) in [
        ("complete normally", None),
        ("refuse credential", Some(refusal)),
        ("cancel this stream", Some(ModelErrorKind::Cancelled)),
    ] {
        match (call(model, prompt).await, expected) {
            (Ok(Some(response)), None) => {
                let usage = response.usage().ok_or("missing usage")?;
                require(
                    usage.input_tokens() == 8 && usage.output_tokens() == 4,
                    "usage changed",
                )?;
            }
            (Err(err), Some(kind))
                if err
                    .downcast_ref::<ModelError>()
                    .is_some_and(|e| e.kind() == kind) =>
            {
                require(
                    !format!("{err:?}").contains("fixture refusal"),
                    "provider error prose leaked into Debug",
                )?;
                if prompt == "refuse credential" {
                    require(
                        err.downcast_ref::<ModelError>()
                            .and_then(ModelError::context)
                            .and_then(ModelErrorContext::http_status)
                            .is_some_and(|status| status.get() == 401),
                        "provider refusal lost its HTTP status",
                    )?;
                }
            }
            (actual, _) => {
                return Err(format!("{label}, {prompt}: unexpected result {actual:?}").into());
            }
        }
    }
    Ok(())
}

async fn exercise_deadline(label: &str, model: &ConfiguredLanguageModel) -> Result<()> {
    match call(model, "time out this stream").await {
        Err(error)
            if error
                .downcast_ref::<ModelError>()
                .is_some_and(|e| e.kind() == ModelErrorKind::Timeout) =>
        {
            Ok(())
        }
        actual => Err(format!("{label} deadline: unexpected result {actual:?}").into()),
    }
}

async fn call(configured: &ConfiguredLanguageModel, prompt: &str) -> Result<Option<ModelResponse>> {
    let now = UtcClock.now();
    let ids = SystemIdGenerator;
    let attempt = AttemptId::generate(&UtcClock, &ids)?;
    let item = ConversationItem::new(
        EntryId::generate(&UtcClock, &ids)?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new(prompt, None)?)],
        Provenance::UserInput,
    )?;
    let configuration = configured.configuration();
    let behavior = configuration.effective().behavior();
    let reasoning = match behavior.reasoning_effort {
        ReasoningEffortDisposition::Disabled => ReasoningPolicy::Disabled,
        ReasoningEffortDisposition::Enabled(effort) => ReasoningPolicy::Enabled {
            effort: Some(effort),
            requirement: CapabilityRequirement::Required,
        },
    };
    let request = ModelRequest::builder(
        configuration.selected_identity(),
        configuration.effective_identity(),
        ConversationView::from_items(vec![item])?,
        RequestMetadata::for_turn(
            RunId::generate(&UtcClock, &ids)?,
            TurnId::generate(&UtcClock, &ids)?,
            attempt,
            now,
        ),
    )
    .tool_choice(behavior.tool_choice.clone())
    .reasoning(reasoning)
    .limits(GenerationLimits::new(
        behavior.output_bound.bound(),
        Vec::new(),
    )?)
    .context_admission_requirement(behavior.context_evidence_requirement)
    .resolved_harness_plan_identity(Digest::sha256(
        DigestDomain::ResolvedHarnessPlan,
        1,
        &[b"worker-provider-fixture"],
    )?)
    .build()?;
    let model = configured.model();
    let authority = model.clone().revalidate_runtime_authority(now).await?;
    let plan = configured
        .registered()
        .descriptor()
        .validate_request(request, ValidationMode::Strict)?;
    let prepared = model.prepare_call(plan, ModelPreparationContext::new(authority, now))?;
    let cancellation = CancellationToken::new();
    let deadline = (prompt == "time out this stream")
        .then(|| Timestamp::new(now.seconds() + 2, now.nanoseconds()))
        .transpose()?;
    let mut stream = prepared
        .start(ModelCallContext::new(attempt, cancellation.clone(), deadline).with_ordinary_round())
        .await?;
    let mut text = Vec::new();
    let mut completed = None;
    while let Some(event) = poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
        match event? {
            ModelEvent::TextDelta(delta) => {
                text.extend_from_slice(delta.bytes());
                if prompt == "cancel this stream" {
                    cancellation.cancel();
                }
            }
            ModelEvent::ResponseCompleted(response) => {
                require(completed.replace(response).is_none(), "duplicate terminal")?;
            }
            _ => {}
        }
    }
    require(text == "café".as_bytes(), "split UTF-8 output changed")?;
    Ok(completed)
}
