//! Deterministic lowering from a validated plan to one Chat request body.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use plakous_model::{
    Actor, CachePolicy, CallId, ContentBlock, DataClassification, ImageBlock, InstructionSource,
    ModelPreparationErrorKind, OpaqueFallback, OutputFormat, PortableToolSchemaV2,
    PreparedCacheUse, ReasoningEffort, ReasoningPolicy, ReasoningVisibility, ReplayEnvelope,
    ReplayScope, SemanticJsonError, SemanticJsonV1, ToolCallState, ToolCallerLineage, ToolChoice,
    ToolCorrelation, ToolExecutionOwner, ToolInputContract, ToolName, ToolResultKind,
    ToolResultPart, ValidatedRequestPlan,
};
use serde::Serialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::compat::{
    Alias, DetailReplay, MAX_DETAILS, REASONING_DETAIL_KIND, REPLAY_SCHEMA_REVISION, ReplayTarget,
    chat_flags,
};
use crate::codec::{LowerCx, LowerError, Lowered, ProviderErrorFacts, ReplaySafety, to_body};
use crate::registry::{CacheKey, ChatCompat};

/// Recorded call arguments use the canonical call bound, not schema limits.
const MAX_TOOL_ARGUMENT_BYTES: usize = 16 * 1024 * 1024;
/// Largest inert record of a call whose tool this request no longer offers.
const MAX_INERT_RECORD_BYTES: usize = 1024 * 1024;

/// Members the codec writes itself; a route extension may not name them.
const CODEC_MEMBERS: &str = "max_completion_tokens max_tokens messages model reasoning \
    session_id stop stream stream_options tool_choice tools";
/// Top-level members whose replay can only cost duplicate inference.
const COST_ONLY_MEMBERS: &str = "max_completion_tokens max_tokens messages model plugins \
    provider reasoning session_id stop stream stream_options temperature tool_choice tools top_p";

/// Whether `name` is one of the space-separated `list`.
fn listed(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|known| known == name)
}

fn unsupported(message: &str) -> LowerError {
    LowerError::unsupported(message)
}

fn invalid(message: &str) -> LowerError {
    LowerError::invalid(message)
}

/// Lowers `plan` to its exact body under the route's Chat flags.
pub(super) fn lower(plan: &ValidatedRequestPlan, cx: &LowerCx<'_>) -> Result<Lowered, LowerError> {
    let flags = chat_flags(cx.compat)?;
    let request = plan.request();
    if !request.native().entries().is_empty() {
        return Err(unsupported("native options are outside Chat V1"));
    }
    if !request.hosted_tools().is_empty() {
        return Err(unsupported("hosted tools are outside Chat V1"));
    }
    if !matches!(request.output().format(), OutputFormat::Text) {
        return Err(unsupported("structured output is outside Chat V1"));
    }
    if !matches!(request.cache(), CachePolicy::Disabled) {
        return Err(unsupported("managed cache is outside stateless Chat V1"));
    }
    let reasoning = lower_reasoning(request.reasoning(), flags)?;
    let mut tools = lower_tools(plan, flags.tool_strict)?;
    let tool_choice = tool_choice(request.tool_choice(), flags, &mut tools)?;

    let mut messages = Vec::new();
    for instruction in request.instructions() {
        let role = match instruction.source() {
            InstructionSource::System | InstructionSource::Profile | InstructionSource::Harness => {
                "system"
            }
            InstructionSource::Developer => "developer",
            _ => return Err(unsupported("unknown instruction source is outside Chat V1")),
        };
        messages.push(Message::text(role, instruction.text().to_owned()));
    }
    let target = ReplayTarget::of(request, cx);
    let replay = ReplayCheck {
        flags,
        target: &target,
        reasoning: request.reasoning(),
    };
    let mut images = 0_u32;
    messages.extend(History::new(&tools, &replay, &mut images).lower(plan)?);
    if messages.is_empty() {
        return Err(invalid("Chat request must contain at least one message"));
    }

    let maximum = request
        .limits()
        .max_output_tokens()
        .unwrap_or(cx.max_output);
    if maximum > cx.max_output {
        return Err(invalid(
            "requested output bound exceeds the admitted maximum",
        ));
    }
    let completion = flags.output_limit_field == "max_completion_tokens";
    let max_tokens = (!completion).then_some(maximum.get());
    let max_completion_tokens = completion.then_some(maximum.get());
    let affinity = match flags.prompt_cache {
        CacheKey::None => None,
        CacheKey::Affinity | CacheKey::GatewaySession => cx
            .context
            .cache_affinity()
            .map(plakous_model::ModelCacheAffinity::identity),
    };
    let mut rest = BTreeMap::new();
    for (name, value) in cx.extensions {
        if listed(CODEC_MEMBERS, name) {
            return Err(invalid("a route extension names a member the codec writes"));
        }
        if !matches!(name.as_str(), "provider" | "plugins") {
            rest.insert(name.as_str(), value);
        }
    }
    let body = to_body(&Body {
        model: cx.model,
        messages,
        tools: tools.wire,
        tool_choice,
        max_tokens,
        max_completion_tokens,
        stop: request.limits().stop_sequences(),
        provider: cx
            .extensions
            .get("provider")
            .map(|v| Ordered(v, PROVIDER_ORDER)),
        reasoning,
        plugins: cx
            .extensions
            .get("plugins")
            .map(|v| Ordered(v, PLUGIN_ORDER)),
        rest,
        session_id: affinity.map(|affinity| affinity.to_string()),
        stream: true,
        stream_options: StreamOptions {
            include_usage: true,
        },
    })?;
    Ok(Lowered {
        replay_safety: classify(&body),
        output_limit: Some(maximum),
        cache_use: affinity.map_or(PreparedCacheUse::None, |affinity| {
            PreparedCacheUse::RuntimeAffinity { affinity }
        }),
        image_count: images,
        body,
    })
}

/// Classifies the exact body by allowlist: anything but the members above,
/// `function` and `custom` tools and disabled plugins is a server effect.
pub(super) fn classify(body: &[u8]) -> ReplaySafety {
    let Ok(Value::Object(members)) = serde_json::from_slice::<Value>(body) else {
        return ReplaySafety::ServerEffect;
    };
    let pure = members.iter().all(|(name, value)| match name.as_str() {
        "tools" => value.as_array().is_some_and(|tools| {
            let client =
                |tool: &Value| matches!(tool["type"].as_str(), Some("function" | "custom"));
            tools.iter().all(client)
        }),
        "plugins" => value.as_array().is_some_and(|plugins| {
            let disabled = |plugin: &Value| plugin.get("enabled") == Some(&Value::Bool(false));
            plugins.iter().all(disabled)
        }),
        name => listed(COST_ONLY_MEMBERS, name),
    });
    if pure {
        ReplaySafety::CostOnly
    } else {
        ReplaySafety::ServerEffect
    }
}

/// Reads a non-success body, including context overflow in relayed text.
pub(super) fn provider_error(_status: u16, body: &[u8]) -> ProviderErrorFacts {
    let mut facts = ProviderErrorFacts::from_error_body(body);
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return facts;
    };
    let code = value.pointer("/error/code").and_then(Value::as_str);
    facts.context_overflow = ["/error/message", "/error/metadata/raw", "/message"]
        .into_iter()
        .filter_map(|pointer| value.pointer(pointer).and_then(Value::as_str))
        .chain(std::iter::once(""))
        .any(|message| plakous_model::provider_rejection_is_context_overflow(code, message));
    facts
}

#[derive(Serialize)]
struct Body<'a> {
    model: &'a str,
    messages: Vec<Message>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<Tool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<ToolChoiceWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_completion_tokens: Option<u32>,
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    stop: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<Ordered<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugins: Option<Ordered<'a>>,
    #[serde(flatten)]
    rest: BTreeMap<&'a str, &'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    stream: bool,
    stream_options: StreamOptions,
}

/// The wire order of router preference and plugin members (maps sort keys).
const PROVIDER_ORDER: &str = "only order allow_fallbacks require_parameters data_collection zdr";
const PLUGIN_ORDER: &str = "id enabled";

/// A route extension with `order`'s keys first, then the rest sorted.
struct Ordered<'a>(&'a Value, &'static str);

impl Serialize for Ordered<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        match self.0 {
            Value::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for key in self.1.split_whitespace() {
                    if let Some(value) = members.get(key) {
                        map.serialize_entry(key, value)?;
                    }
                }
                for (key, value) in members {
                    if !listed(self.1, key) {
                        map.serialize_entry(key, value)?;
                    }
                }
                map.end()
            }
            Value::Array(items) => {
                serializer.collect_seq(items.iter().map(|item| Ordered(item, self.1)))
            }
            other => other.serialize(serializer),
        }
    }
}

#[derive(Serialize)]
struct StreamOptions {
    include_usage: bool,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ReasoningWire {
    Effort { effort: &'static str, exclude: bool },
    Disabled { enabled: bool },
}

#[derive(Serialize)]
struct Tool {
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionDefinition,
}

#[derive(Serialize)]
struct FunctionDefinition {
    name: String,
    description: String,
    parameters: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    strict: Option<bool>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum ToolChoiceWire {
    Mode(&'static str),
    Function {
        #[serde(rename = "type")]
        kind: &'static str,
        function: FunctionName,
    },
}

#[derive(Serialize)]
struct FunctionName {
    name: String,
}

#[derive(Serialize)]
struct Message {
    role: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    content: Option<Content>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    reasoning_details: Vec<Box<RawValue>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tool_calls: Vec<ToolCallWire>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_call_id: Option<String>,
}

impl Message {
    fn content(role: &'static str, content: Content) -> Self {
        Self {
            role,
            content: Some(content),
            reasoning: None,
            reasoning_details: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
        }
    }

    fn text(role: &'static str, text: String) -> Self {
        Self::content(role, Content::Text(text))
    }
}

/// A plain string for text-only messages; ordered parts with an image.
#[derive(Serialize)]
#[serde(untagged)]
enum Content {
    Text(String),
    Parts(Vec<Part>),
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Part {
    Text { text: String },
    ImageUrl { image_url: ImageUrl },
}

#[derive(Serialize)]
struct ImageUrl {
    url: String,
}

#[derive(Serialize)]
struct ToolCallWire {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    function: FunctionCall,
}

#[derive(Serialize)]
struct FunctionCall {
    name: String,
    arguments: String,
}

fn lower_reasoning(
    policy: ReasoningPolicy,
    flags: &ChatCompat,
) -> Result<Option<ReasoningWire>, LowerError> {
    match policy {
        ReasoningPolicy::Enabled { effort, .. } => {
            let effort = match effort {
                Some(ReasoningEffort::None) => "none",
                Some(ReasoningEffort::Low) => "low",
                Some(ReasoningEffort::Medium) => "medium",
                Some(ReasoningEffort::High) => "high",
                Some(ReasoningEffort::XHigh) => "xhigh",
                Some(ReasoningEffort::Max) => "max",
                Some(ReasoningEffort::Ultra) => "ultra",
                Some(ReasoningEffort::TokenBudget(_)) => {
                    return Err(unsupported(
                        "token-budget reasoning has no admitted Chat wire representation",
                    ));
                }
                None => {
                    return Err(invalid(
                        "enabled Chat reasoning requires one exact admitted effort",
                    ));
                }
                _ => return Err(unsupported("unknown reasoning effort is outside Chat V1")),
            };
            Ok(Some(ReasoningWire::Effort {
                effort,
                exclude: false,
            }))
        }
        ReasoningPolicy::Disabled => Ok(flags
            .disabled_reasoning_enabled_false
            .then_some(ReasoningWire::Disabled { enabled: false })),
        _ => Err(unsupported("unknown reasoning policy is outside Chat V1")),
    }
}

struct Tools {
    wire: Vec<Tool>,
    /// Canonical name to its one exposure; a multiply exposed tool is absent.
    exposed_names: BTreeMap<ToolName, String>,
    /// Every exposed name; history replays a call by its recorded name.
    exposures: BTreeSet<String>,
}

fn lower_tools(plan: &ValidatedRequestPlan, strict: bool) -> Result<Tools, LowerError> {
    let request = plan.request();
    let function = |name: &str, description: &str, schema: &PortableToolSchemaV2| Tool {
        kind: "function",
        function: FunctionDefinition {
            name: name.to_owned(),
            description: description.to_owned(),
            parameters: schema.wire_document(),
            strict: strict.then(|| strict_compatible(schema.document().value().as_ref())),
        },
    };
    let mut tools = Tools {
        wire: Vec::new(),
        exposed_names: BTreeMap::new(),
        exposures: BTreeSet::new(),
    };
    if let Some(projection) = request.tool_projection() {
        let mut ambiguous = BTreeSet::new();
        for entry in projection.definitions() {
            let name = entry.exposed_name().as_str();
            if !is_function_name(name) {
                return Err(invalid(
                    "projected tool name is outside Chat function-name grammar",
                ));
            }
            let schema = entry
                .input_schema()
                .ok_or_else(|| unsupported("free-form tools are outside Chat V1"))?;
            if !tools.exposures.insert(name.to_owned()) {
                return Err(invalid("one Chat function name is exposed twice"));
            }
            for canonical in entry.covered_canonical_names() {
                if tools
                    .exposed_names
                    .insert(canonical.clone(), name.to_owned())
                    .is_some()
                {
                    ambiguous.insert(canonical.clone());
                }
            }
            tools.wire.push(function(name, entry.description(), schema));
        }
        tools
            .exposed_names
            .retain(|canonical, _| !ambiguous.contains(canonical));
        return Ok(tools);
    }
    for configured in request.tools() {
        let definition = configured.definition();
        let name = definition.name().as_str();
        if !is_function_name(name) {
            return Err(invalid(
                "configured tool name is outside Chat function-name grammar",
            ));
        }
        let ToolInputContract::Structured(schema) = definition.input() else {
            return Err(unsupported("free-form tools are outside Chat V1"));
        };
        tools
            .exposed_names
            .insert(definition.name().clone(), name.to_owned());
        tools.exposures.insert(name.to_owned());
        tools
            .wire
            .push(function(name, definition.description(), schema));
    }
    Ok(tools)
}

fn tool_choice(
    choice: &ToolChoice,
    flags: &ChatCompat,
    tools: &mut Tools,
) -> Result<Option<ToolChoiceWire>, LowerError> {
    let offered = !tools.wire.is_empty();
    Ok(match choice {
        ToolChoice::Auto if flags.tool_choice_auto_uses_default => None,
        ToolChoice::Auto => offered.then_some(ToolChoiceWire::Mode("auto")),
        ToolChoice::None if flags.tool_choice_none_omits_tools => {
            // History still replays calls by their exposures.
            tools.wire.clear();
            None
        }
        ToolChoice::None => offered.then_some(ToolChoiceWire::Mode("none")),
        ToolChoice::Required if offered => Some(ToolChoiceWire::Mode("required")),
        ToolChoice::Specific(name) if tools.exposed_names.contains_key(name) => {
            Some(ToolChoiceWire::Function {
                kind: "function",
                function: FunctionName {
                    name: tools.exposed_names[name].clone(),
                },
            })
        }
        ToolChoice::Required | ToolChoice::Specific(_) => {
            return Err(invalid(
                "Chat tool choice does not name an exposed function",
            ));
        }
        _ => return Err(unsupported("unknown tool choice is outside Chat V1")),
    })
}

/// `strict` functions require `required` to list every `properties` key.
fn strict_compatible(parameters: &Value) -> bool {
    let Some(properties) = parameters.get("properties").and_then(Value::as_object) else {
        return false;
    };
    let Some(required) = parameters.get("required").and_then(Value::as_array) else {
        return properties.is_empty();
    };
    properties
        .keys()
        .all(|key| required.iter().any(|entry| entry.as_str() == Some(key)))
}

fn is_function_name(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn image_part(image: &ImageBlock) -> Result<Part, LowerError> {
    use base64::Engine as _;
    let source = image.source();
    let url = if let Some(bytes) = source.as_bytes() {
        format!(
            "data:{};base64,{}",
            image.media_type(),
            base64::engine::general_purpose::STANDARD.encode(bytes)
        )
    } else {
        source
            .as_data_url()
            .or_else(|| source.as_uri())
            .ok_or_else(|| unsupported("image source is outside Chat V1"))?
            .to_owned()
    };
    Ok(Part::ImageUrl {
        image_url: ImageUrl { url },
    })
}

fn only_text(blocks: &[ContentBlock]) -> Result<String, LowerError> {
    let mut text = String::new();
    for block in blocks {
        let ContentBlock::Text(block) = block else {
            return Err(unsupported(
                "Chat user and instruction messages are text-only",
            ));
        };
        text.push_str(block.text());
    }
    if text.is_empty() {
        Err(invalid("Chat text message is empty"))
    } else {
        Ok(text)
    }
}

/// What a reasoning detail must match to replay.
struct ReplayCheck<'a> {
    flags: &'a ChatCompat,
    target: &'a ReplayTarget,
    reasoning: ReasoningPolicy,
}

impl ReplayCheck<'_> {
    /// The detail `envelope` carries, when its scope, target, alias policy
    /// and next ordinal replay exactly here.
    fn detail(
        &self,
        envelope: &ReplayEnvelope,
        bound: &mut Option<Alias>,
        ordinal: u32,
    ) -> Result<Box<RawValue>, LowerError> {
        if !self.flags.exact_reasoning_replay
            || envelope.protocol() != &self.target.protocol
            || envelope.model_family().is_some()
            || envelope.scope() != &ReplayScope::ExactModel(self.target.requested_model.clone())
            || envelope.kind().as_str() != REASONING_DETAIL_KIND
            || envelope.version() != REPLAY_SCHEMA_REVISION
            || envelope.classification() != DataClassification::Sensitive
        {
            return Err(invalid(
                "reasoning replay is incompatible with the admitted Chat configuration",
            ));
        }
        let detail: DetailReplay = serde_json::from_str(envelope.payload().get())
            .map_err(|_| invalid("reasoning replay binding is malformed"))?;
        let policy = Alias::of(self.flags.reasoning_field);
        if &detail.target != self.target
            || detail.reasoning_policy != self.reasoning
            || detail.alias_policy != policy
            || !policy.admits(detail.bound_alias)
            || bound.is_some_and(|alias| alias != detail.bound_alias)
            || detail.source_ordinal != ordinal
            || !detail.is_well_formed()
        {
            return Err(invalid(
                "reasoning replay does not match the exact Chat target",
            ));
        }
        *bound = Some(detail.bound_alias);
        RawValue::from_string(detail.exact_json)
            .map_err(|_| invalid("reasoning replay exact JSON is malformed"))
    }
}

/// One assistant call still waiting for its result.
struct Pending {
    call_id: CallId,
    correlation: ToolCorrelation,
    /// The remote id, when the call replays as a function call.
    remote: Option<String>,
    /// The exposed name, when the call replays as an inert record.
    inert: Option<String>,
    invalid_arguments: bool,
}

/// Lowers canonical history to messages, one tool round at a time.
struct History<'a> {
    tools: &'a Tools,
    replay: &'a ReplayCheck<'a>,
    images: &'a mut u32,
    messages: Vec<Message>,
    pending: VecDeque<Pending>,
    updates: BTreeMap<CallId, String>,
    /// A round's result images follow its tool messages as one user message.
    round_images: Vec<Part>,
    call_ids: BTreeSet<CallId>,
    remote_ids: BTreeSet<String>,
}

/// Local and MCP tools are both client functions on the Chat wire.
const fn runtime_owned(owner: &ToolExecutionOwner) -> bool {
    matches!(
        owner,
        ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. }
    )
}

impl<'a> History<'a> {
    fn new(tools: &'a Tools, replay: &'a ReplayCheck<'a>, images: &'a mut u32) -> Self {
        Self {
            tools,
            replay,
            images,
            messages: Vec::new(),
            pending: VecDeque::new(),
            updates: BTreeMap::new(),
            round_images: Vec::new(),
            call_ids: BTreeSet::new(),
            remote_ids: BTreeSet::new(),
        }
    }

    fn lower(mut self, plan: &ValidatedRequestPlan) -> Result<Vec<Message>, LowerError> {
        for item in plan.request().input().items() {
            match item.actor() {
                Actor::User => {
                    self.settled("user input intervened before all tool results")?;
                    let content = self.user_content(item.blocks())?;
                    self.messages.push(Message::content("user", content));
                }
                Actor::System | Actor::Developer | Actor::Harness => {
                    self.settled("instruction intervened before all tool results")?;
                    let role = if item.actor() == Actor::System {
                        "system"
                    } else {
                        "developer"
                    };
                    self.messages
                        .push(Message::text(role, only_text(item.blocks())?));
                }
                Actor::Assistant => self.assistant(item.blocks())?,
                Actor::Tool => self.tool(item.blocks())?,
                _ => return Err(unsupported("unknown canonical actor is outside Chat V1")),
            }
        }
        self.settled("history ends before all Chat tool results")?;
        if !self.updates.is_empty() {
            return Err(invalid("tool-result update lacks a terminal result"));
        }
        Ok(self.messages)
    }

    fn settled(&self, message: &str) -> Result<(), LowerError> {
        if self.pending.is_empty() {
            Ok(())
        } else {
            Err(invalid(message))
        }
    }

    fn image(&mut self, image: &ImageBlock) -> Result<Part, LowerError> {
        *self.images = self.images.saturating_add(1);
        image_part(image)
    }

    /// The text-only string form, or ordered parts when an image is present.
    fn user_content(&mut self, blocks: &[ContentBlock]) -> Result<Content, LowerError> {
        if !blocks
            .iter()
            .any(|block| matches!(block, ContentBlock::Image(_)))
        {
            return only_text(blocks).map(Content::Text);
        }
        let mut parts = Vec::with_capacity(blocks.len());
        for block in blocks {
            parts.push(match block {
                ContentBlock::Text(text) => Part::Text {
                    text: text.text().to_owned(),
                },
                ContentBlock::Image(image) => self.image(image)?,
                _ => return Err(unsupported("Chat user messages carry only text and images")),
            });
        }
        Ok(Content::Parts(parts))
    }

    fn assistant(&mut self, blocks: &[ContentBlock]) -> Result<(), LowerError> {
        let extending = !self.pending.is_empty();
        let mut content = String::new();
        let mut reasoning = String::new();
        let mut details = Vec::new();
        let mut bound = None;
        let mut calls = Vec::new();
        let mut omitted_opaque = false;
        for block in blocks {
            match block {
                ContentBlock::Text(text) => content.push_str(text.text()),
                ContentBlock::Reasoning(value) => {
                    if matches!(
                        value.visibility(),
                        ReasoningVisibility::Visible | ReasoningVisibility::Summary
                    ) {
                        reasoning.push_str(
                            value
                                .text()
                                .ok_or_else(|| invalid("visible reasoning lacks text"))?,
                        );
                    }
                    if let Some(envelope) = value.replay() {
                        let ordinal = u32::try_from(details.len())
                            .ok()
                            .filter(|ordinal| *ordinal < MAX_DETAILS)
                            .ok_or_else(|| invalid("too many Chat reasoning details"))?;
                        details.push(self.replay.detail(envelope, &mut bound, ordinal)?);
                    }
                }
                ContentBlock::ToolCall(call) => {
                    if !runtime_owned(call.owner())
                        || call.state() == ToolCallState::Pending
                        || call.correlation().container_id().is_some()
                        || call.correlation().caller_lineage() != &ToolCallerLineage::Direct
                    {
                        return Err(unsupported(
                            "only direct runtime-owned tools are inside Chat V1",
                        ));
                    }
                    if !self.call_ids.insert(call.call_id()) {
                        return Err(invalid("Chat tool call IDs must be unique"));
                    }
                    let mut pending = Pending {
                        call_id: call.call_id(),
                        correlation: call.correlation().clone(),
                        remote: None,
                        inert: None,
                        invalid_arguments: false,
                    };
                    if let Some(exposed) = self.tools.exposures.get(call.exposed_name().as_str()) {
                        let (arguments, invalid_arguments) = tool_arguments(
                            call.raw_arguments(),
                            call.state() == ToolCallState::Requested,
                        )?;
                        let remote = call
                            .correlation()
                            .remote_call_id()
                            .ok_or_else(|| {
                                invalid("Chat tool replay requires the exact remote call ID")
                            })?
                            .to_owned();
                        if !self.remote_ids.insert(remote.clone()) {
                            return Err(invalid("Chat tool call IDs must be unique"));
                        }
                        calls.push(ToolCallWire {
                            id: remote.clone(),
                            kind: "function",
                            function: FunctionCall {
                                name: exposed.clone(),
                                arguments,
                            },
                        });
                        pending.remote = Some(remote);
                        pending.invalid_arguments = invalid_arguments;
                    } else {
                        let name = call.exposed_name().as_str();
                        inert_record(&mut content, "call", name, call.raw_arguments())?;
                        pending.inert = Some(name.to_owned());
                    }
                    self.pending.push_back(pending);
                }
                ContentBlock::Opaque(opaque) => match opaque.fallback() {
                    OpaqueFallback::SemanticSummary(summary) => content.push_str(summary),
                    OpaqueFallback::Omit | OpaqueFallback::CompatibleReplay => {
                        omitted_opaque = true;
                    }
                    _ => return Err(unsupported("assistant opaque fallback is outside Chat V1")),
                },
                ContentBlock::Citation(_) => {}
                ContentBlock::Compaction(compaction) => {
                    if compaction.native_item().is_some() {
                        return Err(LowerError::new(
                            ModelPreparationErrorKind::ProtectedHistory,
                            "native compaction cannot be replayed on Chat",
                        ));
                    }
                    content.push_str(compaction.summary());
                }
                ContentBlock::Refusal(refusal) => content.push_str(refusal.text()),
                _ => {
                    return Err(unsupported(
                        "multimodal and result blocks are outside assistant Chat V1",
                    ));
                }
            }
        }
        let said = !content.is_empty() || !reasoning.is_empty() || !details.is_empty();
        if !said && calls.is_empty() {
            return if omitted_opaque {
                Ok(())
            } else {
                Err(invalid("assistant Chat message is empty"))
            };
        }
        if extending {
            match self.messages.last_mut() {
                Some(message) if !said && message.role == "assistant" => {
                    message.tool_calls.extend(calls);
                    return Ok(());
                }
                _ => {
                    return Err(invalid(
                        "assistant output intervened before all tool results",
                    ));
                }
            }
        }
        self.messages.push(Message {
            role: "assistant",
            content: (!content.is_empty()).then_some(Content::Text(content)),
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            reasoning_details: details,
            tool_calls: calls,
            tool_call_id: None,
        });
        Ok(())
    }

    fn tool(&mut self, blocks: &[ContentBlock]) -> Result<(), LowerError> {
        for block in blocks {
            if let ContentBlock::ToolResultUpdate(update) = block {
                let expected = self
                    .pending
                    .iter()
                    .find(|expected| expected.call_id == update.call_id())
                    .ok_or_else(|| invalid("tool-result update has no preceding assistant call"))?;
                if !runtime_owned(update.owner())
                    || update.correlation() != &expected.correlation
                    || expected.invalid_arguments
                {
                    return Err(invalid(
                        "tool-result update correlation differs from the exact assistant call",
                    ));
                }
                self.updates
                    .entry(update.call_id())
                    .or_default()
                    .push_str(update.text().text());
                continue;
            }
            let ContentBlock::ToolResult(result) = block else {
                return Err(unsupported(
                    "Chat tool messages admit only text result updates and terminal text results",
                ));
            };
            let expected = self
                .pending
                .pop_front()
                .ok_or_else(|| invalid("tool result has no preceding assistant call"))?;
            if result.call_id() != expected.call_id
                || !runtime_owned(result.owner())
                || result.correlation() != &expected.correlation
                || (expected.invalid_arguments && result.kind() != ToolResultKind::Failure)
            {
                return Err(invalid(
                    "tool result order or correlation differs from the exact assistant call",
                ));
            }
            let mut text = self.updates.remove(&result.call_id()).unwrap_or_default();
            for part in result.parts() {
                match part {
                    ToolResultPart::Text(value) => text.push_str(value.text()),
                    ToolResultPart::Image(image) => {
                        let from = expected
                            .remote
                            .clone()
                            .unwrap_or_else(|| expected.call_id.to_string());
                        self.round_images.push(Part::Text {
                            text: format!("image from tool call {from}:"),
                        });
                        let part = self.image(image)?;
                        self.round_images.push(part);
                    }
                    _ => {
                        return Err(unsupported(
                            "tool results other than text and images are outside Chat V1",
                        ));
                    }
                }
            }
            if result.kind() == ToolResultKind::Failure {
                text = format!("error: {text}");
            }
            if let Some(name) = expected.inert {
                let mut record = String::new();
                inert_record(&mut record, "result", &name, &text)?;
                self.messages.push(Message::text("assistant", record));
            } else {
                let mut message = Message::text("tool", text);
                message.tool_call_id = expected.remote;
                self.messages.push(message);
            }
            if self.pending.is_empty() && !self.round_images.is_empty() {
                let parts = std::mem::take(&mut self.round_images);
                self.messages
                    .push(Message::content("user", Content::Parts(parts)));
            }
        }
        Ok(())
    }
}

/// A recorded call's arguments; unparsed text replays as `{"input": text}`.
fn tool_arguments(raw: &str, requested: bool) -> Result<(String, bool), LowerError> {
    match SemanticJsonV1::parse_document(raw, MAX_TOOL_ARGUMENT_BYTES) {
        Ok(value) if value.is_object() => Ok((raw.to_owned(), false)),
        Err(SemanticJsonError::Invalid) if requested && malformed_json(raw) => {
            serde_json::to_string(&serde_json::json!({ "input": raw }))
                .map(|arguments| (arguments, true))
                .map_err(|_| invalid("invalid Chat tool arguments could not be represented"))
        }
        _ => Err(invalid(
            "Chat structured tool arguments must be duplicate-free JSON objects",
        )),
    }
}

/// Whether `raw` is nonempty text that is not JSON at all.
pub(super) fn malformed_json(raw: &str) -> bool {
    !raw.is_empty()
        && serde_json::from_str::<Value>(raw)
            .is_err_and(|error| error.is_syntax() || error.is_eof())
}

/// Appends a call or result of a tool not offered here, as inert text.
fn inert_record(
    output: &mut String,
    kind: &'static str,
    name: &str,
    value: &str,
) -> Result<(), LowerError> {
    if value.len() > MAX_INERT_RECORD_BYTES {
        return Err(invalid(
            "inert historical tool record exceeds the Chat projection bound",
        ));
    }
    let record = serde_json::to_string(&BTreeMap::from([
        ("kind", kind),
        ("name", name),
        ("value", value),
    ]))
    .map_err(|_| invalid("inert historical tool record could not be encoded"))?;
    if !output.is_empty() {
        output.push('\n');
    }
    output.push_str("[Historical tool record; unavailable in the current target] ");
    output.push_str(&record);
    Ok(())
}
