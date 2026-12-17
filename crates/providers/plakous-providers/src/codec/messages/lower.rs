//! Lowering a validated plan to Messages request bytes.
//!
//! The body is built once in field order and sealed. Replay material is
//! only sent back when its envelope binds the same protocol, model,
//! descriptor, account and provider configuration; otherwise thinking is
//! dropped (strict routes) or sent as its visible text, and is never handed
//! back as private chain of thought.

use std::collections::{BTreeMap, BTreeSet};
use std::iter::{Enumerate, Peekable};
use std::num::NonZeroU32;

use plakous_model::{
    Actor, CachePolicy, CallId, CapabilityRequirement, ContentBlock, ConversationItem,
    DataClassification, Digest, DigestDomain, ImageBlock, InstructionSource, ModelDiagnostic,
    ModelId, ModelPreparationErrorKind, OpaqueFallback, OutputFormat, PreparedCacheUse,
    ReasoningBlock, ReasoningEffort, ReasoningPolicy, ReasoningVisibility, ReplayEnvelope,
    ReplayScope, SemanticJsonV1, ToolCallBlock, ToolCallerLineage, ToolChoice, ToolCorrelation,
    ToolExecutionDisposition, ToolExecutionOwner, ToolInputContract, ToolResultBlock,
    ToolResultKind, ToolResultPart, ToolResultUpdateBlock, ValidatedRequestPlan,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use serde_json::{Map, Value, json};

use super::compat::{ACCOUNT_UUID_IDENTITY, DEVICE_ID_IDENTITY, Dialect};
use super::{
    Binding, BoundPayload, NATIVE_REPLAY_KIND, NativeReplay, REDACTED_REPLAY_KIND,
    REPLAY_SCHEMA_REVISION, SIGNATURE_REPLAY_KIND, excluded_block, protected_tool_block,
};
use crate::codec::{LowerCx, LowerError, Lowered, ReplaySafety, to_body};
use crate::registry::Compat;

/// Anthropic's smallest manual thinking budget.
const MINIMUM_THINKING_BUDGET: u32 = 1_024;

fn invalid(message: impl AsRef<str>) -> LowerError {
    LowerError::invalid(message)
}

fn unsupported(message: impl AsRef<str>) -> LowerError {
    LowerError::unsupported(message)
}

fn protected(message: &str) -> LowerError {
    LowerError::new(ModelPreparationErrorKind::ProtectedHistory, message)
}

fn configuration(message: &str) -> LowerError {
    LowerError::new(ModelPreparationErrorKind::InvalidConfiguration, message)
}

/// Lowers `plan` and returns the sealed request with the binding its
/// decoder needs.
///
/// # Errors
/// Refuses a plan outside the Messages profile, foreign or unreplayable
/// history, and a route context that lacks an identity its flags require.
pub(crate) fn prepare(
    plan: &ValidatedRequestPlan,
    cx: &LowerCx<'_>,
) -> Result<(Lowered, Binding), LowerError> {
    let Compat::Messages(compat) = cx.compat else {
        return Err(configuration(
            "the route's compat flags are not Messages flags",
        ));
    };
    let descriptor = cx.descriptor;
    descriptor.validate_plan_binding(plan).map_err(|_| {
        invalid("Messages request authority does not match the exact admitted target")
    })?;
    let request = plan.request();
    let dialect = Dialect::of(descriptor.protocol().as_str(), compat);
    let mut binding = Binding {
        dialect,
        protocol: descriptor.protocol().clone(),
        requested_model: ModelId::new(cx.model).map_err(|_| configuration("invalid wire model"))?,
        expected_reported_model: descriptor.reported_model().cloned(),
        semantic_descriptor: descriptor
            .semantic_binding_digest()
            .map_err(|_| configuration("the descriptor has no semantic binding"))?,
        account: cx.context.authority().account_binding(),
        selected: request.selected_provider_configuration_id(),
        effective: request.effective_provider_configuration_id(),
        beta_header: String::new(),
        plan: plan.digest(),
        owners: BTreeMap::new(),
        diagnostics: Vec::new(),
    };
    if !request.native().entries().is_empty() {
        return Err(unsupported(
            "native options are not enabled by this Messages profile",
        ));
    }
    if !matches!(request.output().format(), OutputFormat::Text) {
        return Err(unsupported(
            "structured output is outside the admitted Messages profile",
        ));
    }
    if cx.context.active_family_artifact().is_some()
        || !request.hosted_tools().is_empty()
        || request
            .tools()
            .iter()
            .any(|tool| tool.execution() != ToolExecutionDisposition::Local)
    {
        return Err(unsupported("Messages supports only stateless client tools"));
    }
    let prompt_cache = match request.cache() {
        CachePolicy::Disabled | CachePolicy::Enabled { .. } if compat.prompt_cache => true,
        CachePolicy::Disabled => false,
        CachePolicy::Enabled {
            requirement: CapabilityRequirement::Required,
        } => {
            return Err(unsupported(
                "Messages prompt-cache writes are not admitted by this profile",
            ));
        }
        CachePolicy::Enabled { .. } => {
            return Err(unsupported(
                "preferred Messages prompt cache cannot be silently downgraded during lowering",
            ));
        }
        _ => {
            return Err(unsupported(
                "unknown Messages cache policy cannot be translated",
            ));
        }
    };
    let cache = prompt_cache.then_some(CacheControl {
        kind: "ephemeral",
        ttl: compat.prompt_cache_ttl,
    });

    let instructions = request
        .instructions()
        .iter()
        .map(plakous_model::InstructionBlock::text);
    let mut system: Vec<Typed> = compat
        .system_prefixes
        .iter()
        .copied()
        .chain(instructions)
        .map(|text| Typed::text(text.to_owned()))
        .collect();
    // Identity prefixes alone are not a cacheable prompt.
    if system.len() > compat.system_prefixes.len()
        && let Some(slot) = system.last_mut().and_then(Typed::cache_slot)
    {
        *slot = cache;
    }

    let mut tools = tool_definitions(plan)?;
    if let Some(tool) = tools.last_mut() {
        tool.cache_control = cache;
    }
    for tool in &tools {
        let name = plakous_model::ToolName::new(tool.name.as_str())
            .map_err(|_| invalid("invalid tool name"))?;
        let owner = request.local_tool_owner(&name);
        binding.owners.insert(name, owner);
    }

    let include_thinking = !matches!(request.reasoning(), ReasoningPolicy::Disabled);
    let completed = match (
        compat.strict_thinking_replay,
        cx.context.completed_history_prefix(),
    ) {
        (true, Some(prefix)) => {
            if request
                .input()
                .semantic_prefix_identity(prefix.item_count())
                .ok()
                != Some(prefix)
            {
                return Err(invalid(
                    "completed history prefix does not match this request",
                ));
            }
            prefix.item_count()
        }
        _ => 0,
    };
    let mut history = History {
        binding: &binding,
        strict: compat.strict_thinking_replay,
        include_thinking,
        completed,
        notices: Vec::new(),
        projections: Vec::new(),
        unsigned_recorded: false,
        images: 0,
    };
    let mut messages = history.translate(request.input().items())?;
    // A sealed compaction prefix ends on an assistant group; Messages needs a
    // final user message and Plak never prefills.
    if messages
        .last()
        .is_some_and(|message| message.role == Role::Assistant)
    {
        let trailing = request
            .instructions()
            .iter()
            .rev()
            .find(|item| item.source() == InstructionSource::Harness)
            .map(plakous_model::InstructionBlock::text)
            .filter(|text| !text.is_empty())
            .unwrap_or(plakous_model::SEMANTIC_COMPACTION_INSTRUCTION);
        push_message(
            &mut messages,
            Role::User,
            vec![text_block(trailing.to_owned())],
        );
    }
    if let Some(cache) = cache {
        mark_last_breakpoint(&mut messages, cache);
    }
    let History {
        mut notices,
        projections,
        images,
        ..
    } = history;

    let requested = request
        .limits()
        .max_output_tokens()
        .map_or(cx.max_output.get(), NonZeroU32::get);
    let max_tokens = if compat.output_cap_from_model_default {
        requested.min(cx.max_output.get())
    } else if requested > cx.max_output.get() {
        return Err(invalid(
            "requested max output tokens exceed the exact model limit",
        ));
    } else {
        requested
    };
    let choice = request.tool_choice();
    let (thinking, output_config) = reasoning(
        request.reasoning(),
        dialect,
        max_tokens,
        compat.omit_disabled_thinking && !matches!(choice, ToolChoice::None),
        compat.thinking_display,
    )?;
    if matches!(thinking, Some(Thinking::Enabled { .. })) {
        if matches!(choice, ToolChoice::Required | ToolChoice::Specific(_)) {
            return Err(invalid(
                "manual Messages thinking is incompatible with forced or specific tool choice",
            ));
        }
        manual_thinking_loop(&messages)?;
    }
    let (provider, plugins) = extensions(cx.extensions)?;
    let affinity = cx.context.cache_affinity();
    let session_id = match (dialect, affinity) {
        (Dialect::OpenRouter, Some(affinity)) => Some(affinity.identity().to_string()),
        _ => None,
    };
    let cache_use = match (dialect, affinity) {
        (Dialect::OpenRouter, Some(affinity)) => PreparedCacheUse::RuntimeAffinity {
            affinity: affinity.identity(),
        },
        _ => PreparedCacheUse::None,
    };
    let has_tools = !tools.is_empty();
    let body = Body {
        model: cx.model,
        max_tokens,
        cache_control: if compat.top_level_prompt_cache {
            cache
        } else {
            None
        },
        system,
        messages,
        tools,
        tool_choice: tool_choice(choice, has_tools)?,
        thinking,
        context_management: (compat.context_management && include_thinking)
            .then(|| RawValue::from_string(KEEP_THINKING.to_owned()))
            .transpose()
            .map_err(|_| invalid("invalid context management"))?,
        output_config,
        provider,
        metadata: compat
            .metadata_user_id
            .then(|| user_id(cx))
            .transpose()?
            .map(|user_id| json!({ "user_id": user_id })),
        stop_sequences: request.limits().stop_sequences(),
        plugins,
        session_id,
        diagnostics: compat.diagnostics.then(|| {
            let previous = cx
                .context
                .previous_response_id()
                .filter(|id| native_message_id(id));
            json!({ "previous_message_id": previous })
        }),
        stream: true,
    };
    let body = to_body(&body)?;
    notices.sort_unstable();
    notices.dedup();
    binding.diagnostics = notices
        .iter()
        .map(ModelDiagnostic::new)
        .chain(projections)
        .collect();
    let lowered = Lowered {
        replay_safety: replay_safety(&body),
        body,
        output_limit: NonZeroU32::new(max_tokens),
        cache_use,
        image_count: images,
    };
    Ok((lowered, binding))
}

/// The request body, in wire field order.
#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    system: Vec<Typed>,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoiceParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    thinking: Option<Thinking>,
    #[serde(skip_serializing_if = "Option::is_none")]
    context_management: Option<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    output_config: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<Router>,
    #[serde(skip_serializing_if = "Option::is_none")]
    metadata: Option<Value>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop_sequences: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    plugins: Option<Vec<Plugin>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostics: Option<Value>,
    stream: bool,
}

/// Claude Code's request edit that keeps every thinking block; not the
/// response's `applied_edits`.
const KEEP_THINKING: &str = r#"{"edits":[{"type":"clear_thinking_20251015","keep":"all"}]}"#;

#[derive(Clone, Copy, Serialize)]
struct CacheControl {
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl: Option<&'static str>,
}

#[derive(Serialize)]
struct Tool {
    name: String,
    description: String,
    input_schema: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    cache_control: Option<CacheControl>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ToolChoiceParam {
    Auto,
    None,
    Any,
    Tool { name: String },
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Thinking {
    Disabled,
    Enabled {
        budget_tokens: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
    Adaptive {
        #[serde(skip_serializing_if = "Option::is_none")]
        display: Option<&'static str>,
    },
}

/// `OpenRouter` routing preferences, written in their wire order.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Router {
    allow_fallbacks: bool,
    require_parameters: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    data_collection: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    zdr: Option<bool>,
}

/// One `OpenRouter` plugin declaration.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Plugin {
    id: String,
    enabled: bool,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Role {
    User,
    Assistant,
}

#[derive(Serialize)]
struct Message {
    role: Role,
    content: Vec<Block>,
}

/// A content block: a native block replayed byte for byte, or a typed one.
#[derive(Serialize)]
#[serde(untagged)]
enum Block {
    Native(Box<RawValue>),
    Typed(Typed),
}

/// A typed block; system prompts and tool results carry text and images.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Typed {
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Image {
        source: ImageSource,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<CacheControl>,
    },
    Thinking {
        thinking: String,
        signature: Box<RawValue>,
    },
    RedactedThinking {
        data: Box<RawValue>,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: Vec<Typed>,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        is_error: bool,
    },
}

impl Typed {
    const fn text(text: String) -> Self {
        Self::Text {
            text,
            cache_control: None,
        }
    }

    fn image(image: &ImageBlock, images: &mut u32) -> Result<Self, LowerError> {
        *images = images.saturating_add(1);
        Ok(Self::Image {
            source: image_source(image)?,
            cache_control: None,
        })
    }

    /// The breakpoint slot of this block, or of a tool result's last part.
    fn cache_slot(&mut self) -> Option<&mut Option<CacheControl>> {
        match self {
            Self::Text { cache_control, .. } | Self::Image { cache_control, .. } => {
                Some(cache_control)
            }
            Self::ToolResult { content, .. } => content.last_mut().and_then(Self::cache_slot),
            _ => None,
        }
    }
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ImageSource {
    Base64 { media_type: String, data: String },
    Url { url: String },
}

const fn text_block(text: String) -> Block {
    Block::Typed(Typed::text(text))
}

fn image_source(image: &ImageBlock) -> Result<ImageSource, LowerError> {
    use base64::Engine as _;
    let source = image.source();
    if let Some(bytes) = source.as_bytes() {
        return Ok(ImageSource::Base64 {
            media_type: image.media_type().to_owned(),
            data: base64::engine::general_purpose::STANDARD.encode(bytes),
        });
    }
    if let Some(url) = source.as_data_url() {
        let (media_type, data) = url
            .strip_prefix("data:")
            .and_then(|rest| rest.split_once(";base64,"))
            .ok_or_else(|| unsupported("image data URL is not base64-encoded"))?;
        return Ok(ImageSource::Base64 {
            media_type: media_type.to_owned(),
            data: data.to_owned(),
        });
    }
    source
        .as_uri()
        .map(|url| ImageSource::Url {
            url: url.to_owned(),
        })
        .ok_or_else(|| unsupported("image source is outside the Messages profile"))
}

/// The advertised client tools: the compiled projection when present, else
/// the configured tools. Messages carries only JSON-schema input.
fn tool_definitions(plan: &ValidatedRequestPlan) -> Result<Vec<Tool>, LowerError> {
    let request = plan.request();
    if let Some(projection) = request.tool_projection() {
        return projection
            .definitions()
            .iter()
            .map(|entry| {
                let schema = entry.input_schema().ok_or_else(|| {
                    unsupported("Messages does not admit projected free-form local tools")
                })?;
                Ok(Tool {
                    name: entry.exposed_name().as_str().to_owned(),
                    description: entry.description().to_owned(),
                    input_schema: schema.wire_document(),
                    cache_control: None,
                })
            })
            .collect();
    }
    request
        .tools()
        .iter()
        .map(|tool| {
            let definition = tool.definition();
            let ToolInputContract::Structured(schema) = definition.input() else {
                return Err(unsupported("Messages does not admit free-form local tools"));
            };
            Ok(Tool {
                name: definition.name().as_str().to_owned(),
                description: definition.description().to_owned(),
                input_schema: schema.wire_document(),
                cache_control: None,
            })
        })
        .collect()
}

/// The route's top-level members. A JSON map loses wire order, so the two
/// members a Messages route may add are parsed and written in theirs.
fn extensions(
    extensions: &Map<String, Value>,
) -> Result<(Option<Router>, Option<Vec<Plugin>>), LowerError> {
    if extensions
        .keys()
        .any(|key| !matches!(key.as_str(), "provider" | "plugins"))
    {
        return Err(configuration(
            "a route extension is not a Messages body member",
        ));
    }
    Ok((
        member(extensions, "provider")?,
        member(extensions, "plugins")?,
    ))
}

fn member<T: serde::de::DeserializeOwned>(
    extensions: &Map<String, Value>,
    key: &str,
) -> Result<Option<T>, LowerError> {
    extensions
        .get(key)
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|_| configuration("a Messages route extension is malformed"))
}

/// Claude Code's `metadata.user_id`: the account, device and logical
/// session, as one JSON string with sorted keys.
fn user_id(cx: &LowerCx<'_>) -> Result<String, LowerError> {
    let session = cx
        .context
        .cache_affinity()
        .map(plakous_model::ModelCacheAffinity::session)
        .ok_or_else(|| configuration("Claude OAuth requires a runtime logical session identity"))?;
    let identity = |key: &str| {
        cx.wire_identity.get(key).ok_or_else(|| {
            configuration(
                "Claude OAuth lowering requires authenticated account and installation identity",
            )
        })
    };
    Ok(serde_json::json!({
        "account_uuid": identity(ACCOUNT_UUID_IDENTITY)?,
        "device_id": identity(DEVICE_ID_IDENTITY)?,
        "session_id": session.to_string(),
    })
    .to_string())
}

/// A provider message id Claude Code would name in `diagnostics`.
fn native_message_id(value: &str) -> bool {
    value.strip_prefix("msg_").is_some_and(|suffix| {
        (1..=128).contains(&suffix.len())
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    })
}

fn reasoning(
    policy: ReasoningPolicy,
    dialect: Dialect,
    max_tokens: u32,
    omit_disabled: bool,
    display: Option<&'static str>,
) -> Result<(Option<Thinking>, Option<Value>), LowerError> {
    let (effort, requirement) = match policy {
        ReasoningPolicy::Disabled if omit_disabled => return Ok((None, None)),
        ReasoningPolicy::Disabled => return Ok((Some(Thinking::Disabled), None)),
        ReasoningPolicy::Enabled {
            effort,
            requirement,
        } => (effort, requirement),
        _ => return Err(unsupported("unknown reasoning policy cannot be translated")),
    };
    let effort = match effort {
        Some(ReasoningEffort::TokenBudget(budget)) => {
            if dialect == Dialect::OpenRouter {
                return Err(match requirement {
                    CapabilityRequirement::Required => {
                        unsupported("exact model does not support manual thinking")
                    }
                    _ => unsupported("thinking cannot be silently downgraded during lowering"),
                });
            }
            let budget = budget.get();
            if budget < MINIMUM_THINKING_BUDGET || budget >= max_tokens {
                return Err(invalid(
                    "thinking budget must meet the model minimum and be below max_tokens",
                ));
            }
            let thinking = Thinking::Enabled {
                budget_tokens: budget,
                display,
            };
            return Ok((Some(thinking), None));
        }
        Some(ReasoningEffort::Low) => Some("low"),
        Some(ReasoningEffort::Medium) => Some("medium"),
        Some(ReasoningEffort::High) => Some("high"),
        Some(ReasoningEffort::XHigh) => Some("xhigh"),
        Some(ReasoningEffort::Max) => Some("max"),
        None => None,
        Some(_) => {
            return Err(unsupported(
                "Messages does not admit this output_config.effort",
            ));
        }
    };
    Ok((
        Some(Thinking::Adaptive { display }),
        effort.map(|effort| json!({ "effort": effort })),
    ))
}

fn tool_choice(
    choice: &ToolChoice,
    has_tools: bool,
) -> Result<Option<ToolChoiceParam>, LowerError> {
    Ok(match choice {
        ToolChoice::Auto if has_tools => Some(ToolChoiceParam::Auto),
        ToolChoice::None if has_tools => Some(ToolChoiceParam::None),
        ToolChoice::Auto | ToolChoice::None => None,
        ToolChoice::Required => Some(ToolChoiceParam::Any),
        ToolChoice::Specific(name) => Some(ToolChoiceParam::Tool {
            name: name.as_str().to_owned(),
        }),
        _ => {
            return Err(unsupported(
                "unknown tool-choice policy cannot be translated",
            ));
        }
    })
}

fn push_message(messages: &mut Vec<Message>, role: Role, mut content: Vec<Block>) {
    match messages.last_mut() {
        Some(last) if last.role == role => last.content.append(&mut content),
        _ => messages.push(Message { role, content }),
    }
}

/// Marks the last cacheable block of the last message that has one.
fn mark_last_breakpoint(messages: &mut [Message], cache: CacheControl) {
    let mut blocks = messages
        .iter_mut()
        .rev()
        .flat_map(|message| message.content.iter_mut().rev());
    if let Some(slot) = blocks.find_map(|block| match block {
        Block::Typed(typed) => typed.cache_slot(),
        Block::Native(_) => None,
    }) {
        *slot = Some(cache);
    }
}

/// A manual-thinking tool loop must continue from its original thinking:
/// the first assistant message since the last plain user message starts
/// with a thinking block.
fn manual_thinking_loop(messages: &[Message]) -> Result<(), LowerError> {
    let has_result = |message: &Message| {
        message.role == Role::User
            && message
                .content
                .iter()
                .any(|block| matches!(block, Block::Typed(Typed::ToolResult { .. })))
    };
    if !messages.last().is_some_and(has_result) {
        return Ok(());
    }
    let start = messages
        .iter()
        .rposition(|message| message.role == Role::User && !has_result(message))
        .map_or(0, |index| index + 1);
    let opens_with_thinking = messages[start..]
        .iter()
        .find(|message| message.role == Role::Assistant)
        .and_then(|message| message.content.first())
        .is_some_and(|block| {
            matches!(
                block,
                Block::Typed(Typed::Thinking { .. } | Typed::RedactedThinking { .. })
            )
        });
    if opens_with_thinking {
        Ok(())
    } else {
        Err(protected(
            "manual Messages tool-loop continuation requires its original thinking prefix; start a new user turn",
        ))
    }
}

/// Top-level fields whose replay can only cost duplicate inference.
const COST_ONLY_FIELDS: &[&str] = &[
    "cache_control",
    "context_management",
    "diagnostics",
    "max_tokens",
    "messages",
    "metadata",
    "model",
    "output_config",
    "plugins",
    "provider",
    "session_id",
    "stop_sequences",
    "stream",
    "system",
    "temperature",
    "thinking",
    "tool_choice",
    "tools",
    "top_k",
    "top_p",
];

/// Classifies the exact body by allowlist: client tools (no `type`, or
/// `custom`) without caller overrides, disabled plugins and the fields
/// above are cost-only. Anything else, including a field nobody classified,
/// is a server effect.
fn replay_safety(body: &[u8]) -> ReplaySafety {
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(body) else {
        return ReplaySafety::ServerEffect;
    };
    let pure = fields.iter().all(|(name, value)| match name.as_str() {
        "tools" => value.as_array().is_some_and(|tools| {
            tools.iter().all(|tool| {
                tool.as_object().is_some_and(|tool| {
                    !tool.contains_key("allowed_callers")
                        && tool
                            .get("type")
                            .is_none_or(|kind| kind.as_str() == Some("custom"))
                })
            })
        }),
        "plugins" => value.as_array().is_some_and(|plugins| {
            plugins
                .iter()
                .all(|plugin| plugin.get("enabled") == Some(&Value::Bool(false)))
        }),
        name => COST_ONLY_FIELDS.contains(&name),
    });
    if pure {
        ReplaySafety::CostOnly
    } else {
        ReplaySafety::ServerEffect
    }
}

/// A tool call whose result the next tool item must carry.
struct Pending {
    call_id: CallId,
    remote_id: String,
    owner: ToolExecutionOwner,
    correlation: ToolCorrelation,
}

/// Translates canonical history and collects what replay had to drop.
struct History<'a> {
    binding: &'a Binding,
    /// Thinking without an exact-binding signature is dropped, never sent
    /// as text.
    strict: bool,
    include_thinking: bool,
    /// Items before this index are runtime-proven completed turns.
    completed: usize,
    notices: Vec<String>,
    projections: Vec<ModelDiagnostic>,
    unsigned_recorded: bool,
    images: u32,
}

impl History<'_> {
    fn translate<'i>(
        &mut self,
        items: impl IntoIterator<Item = &'i ConversationItem>,
    ) -> Result<Vec<Message>, LowerError> {
        let mut messages = Vec::new();
        let mut pending: Vec<Pending> = Vec::new();
        let mut items = items.into_iter().enumerate().peekable();
        while let Some((index, item)) = items.next() {
            match item.actor() {
                Actor::Assistant => {
                    let (blocks, calls) = self.assistant(item.blocks(), index < self.completed)?;
                    if pending.is_empty() {
                        if !blocks.is_empty() {
                            push_message(&mut messages, Role::Assistant, blocks);
                        }
                        pending = calls;
                        continue;
                    }
                    // A cancelled batch records each call as its own
                    // assistant item, the results after all of them; only
                    // further `tool_use` blocks fold into the open message.
                    let only_calls = !calls.is_empty()
                        && blocks
                            .iter()
                            .all(|block| matches!(block, Block::Typed(Typed::ToolUse { .. })));
                    match messages.last_mut() {
                        Some(last) if only_calls && last.role == Role::Assistant => {
                            last.content.extend(blocks);
                        }
                        _ => {
                            return Err(invalid(
                                "assistant output intervened before all tool results",
                            ));
                        }
                    }
                    pending.extend(calls);
                }
                Actor::Tool => {
                    let blocks = self.tool_results(item, &mut items, &mut pending)?;
                    push_message(&mut messages, Role::User, blocks);
                }
                Actor::User => {
                    if !pending.is_empty() {
                        return Err(invalid("user content intervened before tool results"));
                    }
                    let blocks = self.user(item.blocks())?;
                    push_message(&mut messages, Role::User, blocks);
                }
                Actor::System | Actor::Developer | Actor::Harness => {
                    return Err(unsupported(
                        "historical instruction actors require an admitted native capability",
                    ));
                }
                _ => {
                    return Err(unsupported(
                        "unknown canonical actor cannot be translated safely",
                    ));
                }
            }
        }
        if pending.is_empty() {
            Ok(messages)
        } else {
            Err(invalid("history ends before required tool results"))
        }
    }

    fn user(&mut self, blocks: &[ContentBlock]) -> Result<Vec<Block>, LowerError> {
        blocks
            .iter()
            .map(|block| match block {
                ContentBlock::Text(text) => Ok(text_block(text.text().to_owned())),
                ContentBlock::Image(image) => {
                    Typed::image(image, &mut self.images).map(Block::Typed)
                }
                _ => Err(unsupported(
                    "user content block is outside the Messages profile",
                )),
            })
            .collect()
    }

    /// One user message of results for every pending call, in call order,
    /// across consecutive tool items.
    fn tool_results<'i>(
        &mut self,
        first: &'i ConversationItem,
        items: &mut Peekable<Enumerate<impl Iterator<Item = &'i ConversationItem>>>,
        pending: &mut Vec<Pending>,
    ) -> Result<Vec<Block>, LowerError> {
        if pending.is_empty() {
            return Err(invalid("tool result has no immediately preceding tool use"));
        }
        let mut results = Vec::new();
        let mut updates = BTreeMap::<CallId, Vec<&'i ToolResultUpdateBlock>>::new();
        let mut terminated = BTreeSet::new();
        let mut item = Some(first);
        while let Some(current) = item {
            for block in current.blocks() {
                match block {
                    ContentBlock::ToolResultUpdate(update) => {
                        if !pending.iter().any(|tool| tool.call_id == update.call_id()) {
                            return Err(invalid("tool-result update has no pending tool use"));
                        }
                        if terminated.contains(&update.call_id()) {
                            return Err(invalid("tool-result update followed its terminal result"));
                        }
                        updates.entry(update.call_id()).or_default().push(update);
                    }
                    ContentBlock::ToolResult(result) => {
                        let expected = pending
                            .get(results.len())
                            .ok_or_else(|| invalid("too many tool results"))?;
                        if result.call_id() != expected.call_id {
                            return Err(invalid("parallel tool results are not in source order"));
                        }
                        let prior = updates.remove(&result.call_id()).unwrap_or_default();
                        results.push(self.tool_result(result, expected, &prior)?);
                        terminated.insert(result.call_id());
                    }
                    _ => {
                        return Err(invalid(
                            "Tool actor may contain only tool results or updates",
                        ));
                    }
                }
            }
            item = items
                .next_if(|(_, next)| next.actor() == Actor::Tool)
                .map(|(_, next)| next);
        }
        if !updates.is_empty() {
            return Err(invalid("tool-result update has no terminal result"));
        }
        if results.len() != pending.len() {
            return Err(invalid(
                "all parallel tool results must be returned together",
            ));
        }
        pending.clear();
        Ok(results)
    }

    fn tool_result(
        &mut self,
        result: &ToolResultBlock,
        expected: &Pending,
        updates: &[&ToolResultUpdateBlock],
    ) -> Result<Block, LowerError> {
        if matches!(result.owner(), ToolExecutionOwner::ProviderHosted { .. }) {
            return Err(unsupported(
                "provider-hosted results cannot be sent as client tool results",
            ));
        }
        if result.owner() != &expected.owner {
            return Err(invalid(
                "tool-result execution owner does not match the assistant tool call",
            ));
        }
        if result.correlation() != &expected.correlation {
            return Err(invalid(
                "tool-result correlation does not match the assistant tool call",
            ));
        }
        let mut content = Vec::new();
        for update in updates {
            if update.owner() != result.owner() || update.correlation() != result.correlation() {
                return Err(invalid(
                    "tool-result update correlation does not match terminal result",
                ));
            }
            content.push(Typed::text(update.text().text().to_owned()));
        }
        for part in result.parts() {
            content.push(match part {
                ToolResultPart::Text(part) => Typed::text(part.text().to_owned()),
                ToolResultPart::Image(image) => Typed::image(image, &mut self.images)?,
                ToolResultPart::Audio(audio) => {
                    Typed::text(format!("[audio result: {}]", audio.media_type()))
                }
                _ => return Err(unsupported("tool result is outside the Messages profile")),
            });
        }
        Ok(Block::Typed(Typed::ToolResult {
            tool_use_id: expected.remote_id.clone(),
            content,
            is_error: matches!(result.kind(), ToolResultKind::Failure),
        }))
    }

    fn assistant(
        &mut self,
        blocks: &[ContentBlock],
        completed: bool,
    ) -> Result<(Vec<Block>, Vec<Pending>), LowerError> {
        let mut native = self.native_projections(blocks)?;
        let mut output = Vec::with_capacity(blocks.len());
        let mut pending = Vec::new();
        let mut remote_ids = BTreeSet::new();
        for (index, block) in blocks.iter().enumerate() {
            if let Some(replacement) = native.remove(&index) {
                output.extend(replacement);
                continue;
            }
            match block {
                ContentBlock::Text(text) => output.push(text_block(text.text().to_owned())),
                ContentBlock::Reasoning(reasoning) => {
                    if !self.project_completed(reasoning, completed)?
                        && self.include_thinking
                        && let Some(block) = self.reasoning(reasoning)
                    {
                        output.push(block);
                    }
                }
                ContentBlock::ToolCall(call) => {
                    let (block, tool) = tool_call(call, &mut remote_ids)?;
                    output.push(block);
                    pending.push(tool);
                }
                ContentBlock::Opaque(opaque)
                    if opaque.replay().protocol() == &self.binding.protocol
                        && opaque.replay().kind().as_str()
                            == "messages.code_execution_tool_result" =>
                {
                    return Err(unsupported("hosted result replay is not admitted"));
                }
                ContentBlock::Opaque(opaque) => match opaque.fallback() {
                    OpaqueFallback::SemanticSummary(summary) => {
                        output.push(text_block(summary.clone()));
                    }
                    OpaqueFallback::Omit | OpaqueFallback::CompatibleReplay => {}
                    _ => {
                        return Err(unsupported(
                            "assistant content block is outside the Messages profile",
                        ));
                    }
                },
                ContentBlock::Citation(_) => {}
                ContentBlock::Refusal(refusal) => {
                    output.push(text_block(refusal.text().to_owned()));
                }
                ContentBlock::Compaction(compaction) if compaction.native_item().is_some() => {
                    return Err(protected(
                        "native compaction cannot be replayed on Messages",
                    ));
                }
                ContentBlock::Compaction(compaction) => {
                    output.push(text_block(compaction.summary().to_owned()));
                }
                _ => {
                    return Err(unsupported(
                        "assistant content block is outside the Messages profile",
                    ));
                }
            }
        }
        Ok((output, pending))
    }

    /// Thinking sent back as Messages accepts it: signed thinking or
    /// redacted data, when its envelope binds this call exactly.
    fn reasoning(&mut self, reasoning: &ReasoningBlock) -> Option<Block> {
        let (kind, visible) = match reasoning.visibility() {
            ReasoningVisibility::Visible | ReasoningVisibility::Omitted => {
                (SIGNATURE_REPLAY_KIND, true)
            }
            ReasoningVisibility::Redacted => (REDACTED_REPLAY_KIND, false),
            ReasoningVisibility::OpaqueReplay => return None,
            _ => {
                return self.unreplayable(
                    reasoning,
                    "Messages has no native form for this reasoning visibility",
                    false,
                );
            }
        };
        let Some(replay) = reasoning.replay() else {
            return self.unreplayable(
                reasoning,
                "Messages thinking carried no replay signature",
                false,
            );
        };
        let Ok((payload, None)) = self.replay_value(replay, kind) else {
            return self.unreplayable(
                reasoning,
                "incompatible Messages thinking replay was stripped",
                true,
            );
        };
        if matches!(
            serde_json::from_str::<String>(payload.get()).as_deref(),
            Ok("")
        ) {
            return self.unreplayable(
                reasoning,
                "empty Messages thinking replay was stripped",
                true,
            );
        }
        Some(Block::Typed(if visible {
            Typed::Thinking {
                thinking: reasoning.text().unwrap_or_default().to_owned(),
                signature: payload,
            }
        } else {
            Typed::RedactedThinking { data: payload }
        }))
    }

    /// Reasoning with no native form. A model that reads its own chain of
    /// thought back as assistant text treats it as extraction and refuses,
    /// so strict routes drop it; lenient ones send only its visible text.
    fn unreplayable(
        &mut self,
        reasoning: &ReasoningBlock,
        reason: &str,
        notice: bool,
    ) -> Option<Block> {
        if self.strict {
            self.notices.push(format!(
                "{reason}; the block was dropped, never sent as text"
            ));
            return None;
        }
        if notice {
            self.notices.push(reason.to_owned());
        }
        reasoning
            .text()
            .filter(|text| !text.is_empty())
            .map(|text| text_block(text.to_owned()))
    }

    /// On strict routes, completed-turn thinking another binding produced,
    /// or that carries no signature, is omitted with one notice per
    /// transition; current-turn thinking must bind exactly. Returns whether
    /// the block was omitted.
    fn project_completed(
        &mut self,
        reasoning: &ReasoningBlock,
        completed: bool,
    ) -> Result<bool, LowerError> {
        if !self.strict {
            return Ok(false);
        }
        let Some(replay) = reasoning.replay() else {
            if !self.include_thinking {
                return Ok(false);
            }
            if completed && !self.unsigned_recorded {
                self.unsigned_recorded = true;
                let identity = projection_digest(
                    b"messages-historical-thinking-without-replay",
                    self.facts()?,
                )?;
                self.record(
                    identity,
                    "Completed historical thinking without replay was omitted; conversation content was retained. No private thinking or signatures were sent as text.",
                );
            }
            return Ok(completed);
        };
        let kind = if reasoning.visibility() == ReasoningVisibility::Redacted {
            REDACTED_REPLAY_KIND
        } else {
            SIGNATURE_REPLAY_KIND
        };
        if completed && matches!(self.replay_value(replay, kind), Ok((_, Some(_)))) {
            if self.include_thinking {
                let bound: BoundPayload = serde_json::from_str(replay.payload().get())
                    .map_err(|_| invalid("opaque replay binding was malformed"))?;
                let source = serde_json::to_value((
                    replay.protocol(),
                    &bound.requested_model,
                    &bound.actual_model,
                    bound.semantic_descriptor_binding,
                    bound.account_binding,
                    bound.selected_provider_configuration,
                    bound.effective_provider_configuration,
                    bound.replay_schema_revision,
                    &bound.api_version,
                    &bound.beta_header,
                ))
                .map_err(|_| invalid("failed to encode historical projection transition"))?;
                let identity = projection_digest(
                    b"messages-historical-thinking-transition",
                    Value::Array(vec![source, self.facts()?]),
                )?;
                self.record(
                    identity,
                    "Configuration transition: completed historical thinking was omitted; conversation content was retained. No private thinking or signatures were sent as text.",
                );
            }
            return Ok(true);
        }
        match self.replay_value(replay, kind)? {
            (_, Some(category)) => Err(invalid(format!(
                "opaque replay target binding mismatch: {category}"
            ))),
            (_, None) => Ok(false),
        }
    }

    fn record(&mut self, identity: Digest, message: &str) {
        if !self
            .projections
            .iter()
            .any(|diagnostic| diagnostic.history_projection_identity() == Some(identity))
        {
            self.projections
                .push(ModelDiagnostic::historical_projection(identity, message));
        }
    }

    /// The compatibility facts that identify a configuration transition;
    /// signatures, reasoning and freshness bindings are not among them.
    fn facts(&self) -> Result<Value, LowerError> {
        let binding = self.binding;
        serde_json::to_value((
            &binding.protocol,
            &binding.requested_model,
            &binding.expected_reported_model,
            binding.semantic_descriptor,
            binding.account,
            binding.selected,
            binding.effective,
            REPLAY_SCHEMA_REVISION,
            binding.dialect.api_version(),
            &binding.beta_header,
        ))
        .map_err(|_| invalid("failed to encode historical projection transition"))
    }

    /// Native blocks a response kept byte for byte: cited text replaces its
    /// target text block; any other native block stands alone. The map's
    /// `None` drops the carrying opaque block.
    fn native_projections(
        &mut self,
        blocks: &[ContentBlock],
    ) -> Result<BTreeMap<usize, Option<Block>>, LowerError> {
        let mut projections = BTreeMap::new();
        let mut targets = BTreeSet::new();
        for (index, block) in blocks.iter().enumerate() {
            let ContentBlock::Opaque(opaque) = block else {
                continue;
            };
            let replay = opaque.replay();
            if replay.protocol() != &self.binding.protocol
                || replay.kind().as_str() != NATIVE_REPLAY_KIND
            {
                continue;
            }
            let (raw, mismatch) = self.replay_value(replay, NATIVE_REPLAY_KIND)?;
            let native: NativeReplay = serde_json::from_str(raw.get())
                .map_err(|_| invalid("invalid native Messages replay"))?;
            let value: Value = serde_json::from_str(&native.block)
                .map_err(|_| invalid("invalid native Messages block"))?;
            let kind = value["type"]
                .as_str()
                .ok_or_else(|| invalid("native Messages block lacks a type"))?;
            let block = || {
                RawValue::from_string(native.block.clone())
                    .map(Block::Native)
                    .map_err(|_| invalid("invalid native Messages JSON"))
            };
            if let Some(target) = native.target {
                let target = usize::try_from(target)
                    .map_err(|_| invalid("invalid native Messages target"))?;
                let text = blocks.get(target).and_then(|block| match block {
                    ContentBlock::Text(text) => Some(text.text()),
                    _ => None,
                });
                let Some(text) = text else {
                    return Err(invalid("native Messages citation target is not text"));
                };
                if kind != "text"
                    || value["text"].as_str() != Some(text)
                    || value["citations"].as_array().is_none_or(Vec::is_empty)
                {
                    return Err(invalid(
                        "native Messages cited text does not match its target",
                    ));
                }
                if !targets.insert(target) {
                    return Err(invalid("duplicate native Messages citation target"));
                }
                if mismatch.is_some() {
                    self.notices.push(
                        "incompatible Messages citation replay was stripped; answer text was retained"
                            .to_owned(),
                    );
                } else {
                    projections.insert(target, Some(block()?));
                }
                projections.insert(index, None);
            } else {
                if matches!(kind, "text" | "thinking" | "redacted_thinking" | "refusal")
                    || excluded_block(kind)
                    || protected_tool_block(kind, &value)
                {
                    return Err(invalid(
                        "native Messages replay cannot bypass typed block validation",
                    ));
                }
                if mismatch.is_some() {
                    return Err(invalid(
                        "native Messages block has no portable projection for this binding",
                    ));
                }
                projections.insert(index, Some(block()?));
            }
        }
        Ok(projections)
    }

    /// An envelope's bound value and the first binding fact it differs from
    /// this call in. A malformed or foreign envelope is refused outright.
    fn replay_value(
        &self,
        replay: &ReplayEnvelope,
        kind: &str,
    ) -> Result<(Box<RawValue>, Option<&'static str>), LowerError> {
        let ReplayScope::ExactModel(source) = replay.scope() else {
            return Err(invalid("opaque thinking replay must use exact-model scope"));
        };
        if replay.protocol() != &self.binding.protocol {
            return Err(invalid(
                "opaque thinking replay protocol does not match Messages",
            ));
        }
        if replay.model_family().is_some()
            || replay.kind().as_str() != kind
            || replay.classification() != DataClassification::Sensitive
        {
            return Err(invalid(
                "opaque thinking replay is incompatible with the exact model",
            ));
        }
        if replay.version() != REPLAY_SCHEMA_REVISION {
            return Err(invalid(
                "opaque replay used an unsupported envelope version",
            ));
        }
        let bound: BoundPayload = serde_json::from_str(replay.payload().get())
            .map_err(|_| invalid("opaque replay binding was malformed"))?;
        if &bound.actual_model != source {
            return Err(invalid(
                "opaque replay target binding mismatch: reported model",
            ));
        }
        if bound.replay_schema_revision != REPLAY_SCHEMA_REVISION {
            return Err(invalid(
                "opaque replay target binding mismatch: replay schema",
            ));
        }
        if matches!(kind, SIGNATURE_REPLAY_KIND | REDACTED_REPLAY_KIND)
            && serde_json::from_str::<String>(bound.value.get()).is_err()
        {
            return Err(invalid(
                "opaque thinking replay payload must be an exact JSON string",
            ));
        }
        let binding = self.binding;
        // Categories only: never the rejected value. The beta set is not
        // compared; the codec does not see a route's headers.
        let mismatch = [
            (
                bound.requested_model != binding.requested_model,
                "requested model",
            ),
            (
                binding
                    .expected_reported_model
                    .as_ref()
                    .is_some_and(|expected| expected != source),
                "reported model",
            ),
            (
                bound.semantic_descriptor_binding != binding.semantic_descriptor,
                "semantic descriptor",
            ),
            (bound.account_binding != binding.account, "account"),
            (
                bound.selected_provider_configuration != binding.selected,
                "selected configuration",
            ),
            (
                bound.effective_provider_configuration != binding.effective,
                "effective configuration",
            ),
            (
                bound.api_version != binding.dialect.api_version(),
                "API version",
            ),
        ]
        .into_iter()
        .find_map(|(differs, category)| differs.then_some(category));
        Ok((bound.value, mismatch))
    }
}

fn projection_digest(domain: &[u8], facts: Value) -> Result<Digest, LowerError> {
    let canonical = SemanticJsonV1::from_value(facts)
        .map_err(|_| invalid("failed to canonicalize historical projection transition"))?;
    Digest::sha256(
        DigestDomain::HistoryProjection,
        1,
        &[domain, canonical.canonical_bytes()],
    )
    .map_err(|_| invalid("failed to digest historical projection transition"))
}

fn tool_call(
    call: &ToolCallBlock,
    remote_ids: &mut BTreeSet<String>,
) -> Result<(Block, Pending), LowerError> {
    // `tool_use.input` is an object. A UTF-8 cell (Code Mode `exec`) is a
    // JSON string literal and unparsed text has no value; both replay as
    // `{"input": <text>}` so a rebind onto Messages re-projects the prefix.
    let input = match call.arguments() {
        Some(input @ Value::Object(_)) => input.clone(),
        Some(other) => serde_json::json!({ "input": other }),
        None => serde_json::json!({ "input": call.raw_arguments() }),
    };
    let correlation = call.correlation();
    let remote_id = correlation
        .remote_call_id()
        .ok_or_else(|| invalid("tool call requires exact remote correlation"))?
        .to_owned();
    if !remote_ids.insert(remote_id.clone()) {
        return Err(invalid("duplicate provider tool-use ID"));
    }
    if matches!(call.owner(), ToolExecutionOwner::ProviderHosted { .. })
        || correlation.container_id().is_some()
    {
        return Err(invalid("incompatible provider-hosted Messages tool call"));
    }
    if !matches!(correlation.caller_lineage(), ToolCallerLineage::Direct) {
        return Err(invalid("Messages only supports direct tool callers"));
    }
    let block = Block::Typed(Typed::ToolUse {
        id: remote_id.clone(),
        name: call.exposed_name().as_str().to_owned(),
        input,
    });
    let pending = Pending {
        call_id: call.call_id(),
        remote_id,
        owner: call.owner().clone(),
        correlation: correlation.clone(),
    };
    Ok((block, pending))
}
