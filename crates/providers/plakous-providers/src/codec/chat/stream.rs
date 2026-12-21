//! The one-choice Chat delta stream. Text and reasoning stream as they
//! arrive; details and tool calls are emitted whole when the choice ends.
//! Refused: an unknown finish reason, a non-function call, another model,
//! inconsistent usage, a finish that disagrees with the calls, and an
//! in-band provider error.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::Arc;

use plakous_model::{
    Actor, BlockCompleted, BlockStart, BlockStarted, CallId, Clock, ContentBlock, ConversationItem,
    DataClassification, EntryId, FinishDetails, FinishReason, IdGenerator, ModelError,
    ModelErrorContext, ModelErrorKind, ModelErrorPhase, ModelEvent, ModelHttpStatus,
    ModelProviderRequestId, ModelResponse, ModelResponseMetadata, ModelRetryRisk,
    ModelRetryability, OutputLocation, Provenance, ReasoningBlock, ReasoningDelta,
    ReasoningVisibility, ReplayEnvelope, ReplayKindId, ReplayScope, ResponseStarted,
    SafeDiagnostic, SemanticJsonError, SemanticJsonV1, ServedBy, TextBlock, TextDelta,
    ToolCallBlock, ToolCallState, ToolCallerLineage, ToolCorrelation, ToolExecutionOwner,
    ToolInputDelta, ToolName, Usage, UsageUpdate,
};
use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;

use super::ChatScope;
use super::compat::{
    Alias, DetailReplay, REASONING_DETAIL_KIND, REPLAY_SCHEMA_REVISION, ReplayTarget,
};
use crate::codec::{DecodeCx, DecodeError, InBand, StreamDecoder};
use crate::transport::SseMessage;

const MAX_CALLS: usize = 128;
const MAX_CALL_SLOT: u32 = 4096;
const MAX_ARGUMENT_BYTES: usize = 16 * 1024 * 1024;
const MAX_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_DETAILS: usize = 128;
const MAX_DETAIL_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_DETAIL_CHARS: usize = 240;

fn invalid(message: &str) -> DecodeError {
    DecodeError::invalid_event(message)
}

#[derive(Deserialize)]
struct Chunk {
    id: Option<String>,
    model: Option<String>,
    #[serde(default)]
    choices: Vec<Choice>,
    usage: Option<UsageWire>,
    error: Option<Value>,
    provider: Option<Value>,
}

#[derive(Deserialize)]
struct Choice {
    #[serde(default)]
    index: u32,
    delta: Option<Delta>,
    finish_reason: Option<String>,
    message: Option<Value>,
    text: Option<Value>,
    annotations: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Delta {
    role: Option<String>,
    #[serde(rename = "refusal")]
    _refusal: Option<()>,
    #[serde(rename = "audio")]
    _audio: Option<()>,
    content: Option<String>,
    reasoning: Option<String>,
    reasoning_content: Option<String>,
    reasoning_details: Option<Vec<Box<RawValue>>>,
    tool_calls: Option<Vec<ToolDelta>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolDelta {
    index: u32,
    id: Option<String>,
    #[serde(rename = "type")]
    kind: Option<String>,
    function: Option<FunctionDelta>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FunctionDelta {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct UsageWire {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: PromptDetails,
    #[serde(default)]
    completion_tokens_details: CompletionDetails,
    cost: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PromptDetails {
    cached_tokens: u64,
    cache_write_tokens: u64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct CompletionDetails {
    reasoning_tokens: u64,
}

/// One streamed call slot: arguments may arrive before its id and name.
#[derive(Default)]
struct Call {
    id: Option<String>,
    name: Option<String>,
    arguments: String,
}

/// The decoder of one physical attempt.
pub(super) struct ChatDecoder {
    scope: ChatScope,
    model: String,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    started: bool,
    done: bool,
    response_id: Option<String>,
    served_by: Option<ServedBy>,
    item: Option<EntryId>,
    next_block: u32,
    text: Option<(OutputLocation, String)>,
    reasoning: Option<(OutputLocation, String)>,
    bound_alias: Option<Alias>,
    details: Vec<Box<RawValue>>,
    detail_bytes: usize,
    slots: BTreeMap<u32, usize>,
    calls: Vec<Call>,
    finish: Option<FinishDetails>,
    /// A length stop cut tool arguments: the response carries no output.
    revoked: bool,
    blocks: Vec<(OutputLocation, ContentBlock)>,
    usage: Option<Usage>,
}

impl ChatDecoder {
    pub(super) fn new(cx: &DecodeCx<'_>, scope: ChatScope) -> Result<Self, DecodeError> {
        super::compat::chat_flags(cx.compat)
            .map_err(|_| invalid("the route's flags are not Chat Completions flags"))?;
        if cx.protocol != scope.target.protocol.as_str() {
            return Err(invalid("the Chat decoder scope names another protocol"));
        }
        Ok(Self {
            clock: Arc::clone(&scope.clock),
            ids: Arc::clone(&scope.ids),
            model: cx.model.to_owned(),
            scope,
            started: false,
            done: false,
            response_id: None,
            served_by: None,
            item: None,
            next_block: 0,
            text: None,
            reasoning: None,
            bound_alias: None,
            details: Vec::new(),
            detail_bytes: 0,
            slots: BTreeMap::new(),
            calls: Vec::new(),
            finish: None,
            revoked: false,
            blocks: Vec::new(),
            usage: None,
        })
    }

    fn item(&mut self) -> Result<EntryId, DecodeError> {
        if let Some(item) = self.item {
            return Ok(item);
        }
        let item = EntryId::generate(self.clock.as_ref(), self.ids.as_ref())
            .map_err(|_| invalid("item identity generation failed"))?;
        self.item = Some(item);
        Ok(item)
    }

    fn metadata(&self) -> ModelResponseMetadata {
        let metadata = ModelResponseMetadata::new(
            Some(self.scope.target.requested_model.clone()),
            self.scope.request_id.clone(),
        );
        match self.served_by {
            Some(served_by) => metadata.with_served_by(served_by),
            None => metadata,
        }
    }

    fn start(&mut self, chunk: &Chunk, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        if let Some(reported) = chunk.model.as_deref()
            && reported != self.model
        {
            return Err(invalid("the reported model differs from the requested one"));
        }
        if self.response_id.is_none()
            && let Some(id) = chunk.id.as_deref().filter(|id| !id.is_empty())
        {
            if self.scope.request_id.is_none() {
                self.scope.request_id = ModelProviderRequestId::new(id).ok();
            }
            self.response_id = Some(id.to_owned());
        }
        if self.served_by.is_none() {
            let provider = chunk.provider.as_ref().and_then(Value::as_str);
            self.served_by = provider.and_then(|provider| ServedBy::new(provider).ok());
        }
        if !self.started {
            self.started = true;
            out.push(ModelEvent::ResponseStarted(
                ResponseStarted::new(self.response_id.clone(), self.scope.plan)
                    .with_metadata(self.metadata()),
            ));
        }
        Ok(())
    }

    /// One delta's visible reasoning; the first nonempty spelling binds.
    fn pick_reasoning(
        &mut self,
        reasoning: Option<String>,
        content: Option<String>,
    ) -> Option<String> {
        if !self.scope.visible_reasoning {
            return None;
        }
        let reasoning = reasoning.filter(|text| !text.is_empty());
        let content = content.filter(|text| !text.is_empty());
        let (alias, text) = match (self.scope.alias, self.bound_alias) {
            (Alias::Reasoning, _) | (Alias::EitherBindFirst, Some(Alias::Reasoning)) => {
                (Alias::Reasoning, reasoning?)
            }
            (Alias::ReasoningContent, _)
            | (Alias::EitherBindFirst, Some(Alias::ReasoningContent)) => {
                (Alias::ReasoningContent, content?)
            }
            _ => match (reasoning, content) {
                (Some(text), _) => (Alias::Reasoning, text),
                (None, Some(text)) => (Alias::ReasoningContent, text),
                (None, None) => return None,
            },
        };
        self.bound_alias = Some(alias);
        Some(text)
    }

    /// The streaming text or reasoning block, opened on first use.
    fn open(&mut self, reasoning: bool, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let (item, next) = (self.item()?, self.next_block);
        let slot = if reasoning {
            &mut self.reasoning
        } else {
            &mut self.text
        };
        if slot.is_some() {
            return Ok(());
        }
        let location = OutputLocation::new(0, next);
        *slot = Some((location, String::new()));
        let visibility = ReasoningVisibility::Visible;
        let start = if reasoning {
            BlockStart::Reasoning {
                visibility,
                replay: None,
            }
        } else {
            BlockStart::Text { phase: None }
        };
        out.push(ModelEvent::BlockStarted(BlockStarted::new(
            item, location, start,
        )));
        self.next_block = next
            .checked_add(1)
            .ok_or_else(|| invalid("Chat block index overflow"))?;
        Ok(())
    }

    fn delta(&mut self, delta: Delta, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        if delta
            .role
            .as_deref()
            .is_some_and(|role| role != "assistant")
        {
            return Err(invalid("unexpected Chat role"));
        }
        let reasoning = self.pick_reasoning(delta.reasoning, delta.reasoning_content);
        let content = delta.content.filter(|text| !text.is_empty());
        let details = delta
            .reasoning_details
            .filter(|details| self.scope.exact_details && !details.is_empty());
        let calls = delta.tool_calls.unwrap_or_default();
        if content.is_none() && reasoning.is_none() && details.is_none() && calls.is_empty() {
            return Ok(());
        }
        if self.finish.is_some() {
            return Err(invalid("Chat output arrived after the finish reason"));
        }
        for (reasoning, text) in [(false, content), (true, reasoning)] {
            let Some(text) = text else { continue };
            self.open(reasoning, out)?;
            let slot = if reasoning {
                &mut self.reasoning
            } else {
                &mut self.text
            };
            if let Some((location, buffer)) = slot {
                buffer.push_str(&text);
                let (location, bytes) = (*location, text.into_bytes());
                out.push(if reasoning {
                    ModelEvent::ReasoningDelta(ReasoningDelta::new(location, bytes))
                } else {
                    ModelEvent::TextDelta(TextDelta::new(location, bytes))
                });
            }
        }
        let open = [&self.text, &self.reasoning].into_iter().flatten();
        if open.map(|(_, text)| text.len()).sum::<usize>() > MAX_OUTPUT_BYTES {
            return Err(resource("Chat output exceeded its byte bound"));
        }
        if let Some(details) = details {
            self.retain(details)?;
        }
        for call in calls {
            self.call(call)?;
        }
        Ok(())
    }

    fn retain(&mut self, details: Vec<Box<RawValue>>) -> Result<(), DecodeError> {
        for detail in details {
            if !serde_json::from_str::<Value>(detail.get()).is_ok_and(|value| value.is_object()) {
                return Err(invalid("a reasoning detail is not one JSON object"));
            }
            self.detail_bytes = self.detail_bytes.saturating_add(detail.get().len());
            self.details.push(detail);
            if self.details.len() > MAX_DETAILS || self.detail_bytes > MAX_DETAIL_BYTES {
                return Err(resource("reasoning details exceeded their bound"));
            }
        }
        Ok(())
    }

    /// Applies one call fragment; wire indices are opaque slot keys and
    /// arguments may precede id and name.
    fn call(&mut self, delta: ToolDelta) -> Result<(), DecodeError> {
        if delta.index >= MAX_CALL_SLOT {
            return Err(resource("a tool-call index exceeded its bound"));
        }
        if delta.kind.as_deref().is_some_and(|kind| kind != "function") {
            return Err(invalid("only function calls are admitted on Chat"));
        }
        let ordinal = if let Some(&ordinal) = self.slots.get(&delta.index) {
            ordinal
        } else {
            if self.calls.len() >= MAX_CALLS {
                return Err(resource("tool calls exceeded their bound"));
            }
            self.slots.insert(delta.index, self.calls.len());
            self.calls.push(Call::default());
            self.calls.len() - 1
        };
        let call = &mut self.calls[ordinal];
        let bind = |slot: &mut Option<String>, value: Option<String>, what: &str| {
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                return Ok(());
            };
            if slot.as_ref().is_some_and(|old| *old != value) {
                return Err(invalid(what));
            }
            *slot = Some(value);
            Ok(())
        };
        bind(&mut call.id, delta.id, "a tool-call id changed")?;
        if let Some(function) = delta.function {
            bind(&mut call.name, function.name, "a tool-call name changed")?;
            call.arguments
                .push_str(function.arguments.as_deref().unwrap_or_default());
        }
        if call.arguments.len() > MAX_ARGUMENT_BYTES {
            return Err(resource("tool arguments exceeded their bound"));
        }
        Ok(())
    }
}

fn resource(message: &str) -> DecodeError {
    DecodeError::from(ModelError::new(ModelErrorKind::ResourceLimit, message))
}

impl ChatDecoder {
    /// Closes the choice and emits details and calls whole, once.
    fn finished(&mut self, reason: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        if let Some(finish) = &self.finish {
            return if finish.detail() == Some(reason) {
                Ok(())
            } else {
                Err(invalid("the Chat finish reason changed"))
            };
        }
        let canonical = match reason {
            "stop" => FinishReason::Stop,
            "tool_calls" => FinishReason::ToolCalls,
            "length" => FinishReason::Length,
            "content_filter" => FinishReason::Policy,
            _ => return Err(invalid("the finish reason is outside Chat")),
        };
        self.finish = Some(FinishDetails::new(canonical, Some(reason.to_owned())));
        let streamed = [self.text.take(), self.reasoning.take()];
        for (location, _) in streamed.iter().flatten() {
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(*location)));
        }
        // A length stop can cut arguments anywhere: no call is parsed, and
        // the empty Length becomes the driver's output-limit failure.
        if canonical == FinishReason::Length && !self.calls.is_empty() {
            self.revoked = true;
            return Ok(());
        }
        if (canonical == FinishReason::ToolCalls) == self.calls.is_empty() {
            return Err(invalid("the finish reason disagrees with the tool calls"));
        }
        let [text, reasoning] = streamed;
        if let Some((location, text)) = text {
            let block = TextBlock::new(text, None).map_err(|_| invalid("invalid Chat text"))?;
            self.blocks.push((location, ContentBlock::Text(block)));
        }
        if let Some((location, text)) = reasoning {
            let block = ReasoningBlock::new(ReasoningVisibility::Visible, Some(text), None)
                .map_err(|_| invalid("invalid Chat reasoning"))?;
            self.blocks.push((location, ContentBlock::Reasoning(block)));
        }
        let item = self.item()?;
        for (ordinal, detail) in std::mem::take(&mut self.details).into_iter().enumerate() {
            let block = ContentBlock::Reasoning(self.detail_block(&detail, ordinal)?);
            let location = self.next_location()?;
            out.push(ModelEvent::BlockStarted(BlockStarted::new(
                item,
                location,
                BlockStart::Complete(block.clone()),
            )));
            self.blocks.push((location, block));
        }
        let mut remote_ids = std::collections::BTreeSet::new();
        for call in std::mem::take(&mut self.calls) {
            let (Some(remote), Some(name)) = (call.id, call.name) else {
                return Err(invalid("a tool call never bound its id and name"));
            };
            if !remote_ids.insert(remote.clone()) {
                return Err(invalid("a tool-call id repeated"));
            }
            let arguments = call_arguments(call.arguments)?;
            // Only the name grammar is a wire fault: an unknown tool stays a
            // call the tool runtime answers with a recoverable error.
            let tool = ToolName::new(name).map_err(|_| invalid("invalid tool name"))?;
            let call_id = CallId::generate(self.clock.as_ref(), self.ids.as_ref())
                .map_err(|_| invalid("call identity generation failed"))?;
            let correlation = ToolCorrelation::new(Some(remote), None, ToolCallerLineage::Direct)
                .map_err(|_| invalid("invalid remote call id"))?;
            let location = self.next_location()?;
            out.push(ModelEvent::BlockStarted(BlockStarted::new(
                item,
                location,
                BlockStart::ToolCall {
                    call_id,
                    tool: tool.clone(),
                    owner: ToolExecutionOwner::Local,
                    state: ToolCallState::Requested,
                    correlation: correlation.clone(),
                },
            )));
            out.push(ModelEvent::ToolInputDelta(ToolInputDelta::new(
                location,
                arguments.as_bytes(),
            )));
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
            let block = ToolCallBlock::new(
                call_id,
                tool,
                ToolExecutionOwner::Local,
                ToolCallState::Requested,
                correlation,
                arguments,
            )
            .map_err(|_| invalid("invalid canonical tool call"))?;
            self.blocks.push((location, ContentBlock::ToolCall(block)));
        }
        self.blocks.sort_by_key(|(location, _)| *location);
        Ok(())
    }

    fn next_location(&mut self) -> Result<OutputLocation, DecodeError> {
        let location = OutputLocation::new(0, self.next_block);
        self.next_block = self
            .next_block
            .checked_add(1)
            .ok_or_else(|| invalid("Chat block index overflow"))?;
        Ok(location)
    }

    /// One reasoning detail as an opaque replay block scoped to its target.
    fn detail_block(
        &self,
        detail: &RawValue,
        ordinal: usize,
    ) -> Result<ReasoningBlock, DecodeError> {
        let bound = match (self.scope.alias, self.bound_alias) {
            (Alias::EitherBindFirst, Some(bound)) => bound,
            (Alias::EitherBindFirst, None) => {
                return Err(invalid("reasoning details lack a bound response alias"));
            }
            (fixed, _) => fixed,
        };
        let payload = DetailReplay {
            target: self.scope.target.clone(),
            reasoning_policy: self.scope.reasoning,
            alias_policy: self.scope.alias,
            bound_alias: bound,
            exact_json: detail.get().to_owned(),
            source_ordinal: u32::try_from(ordinal)
                .map_err(|_| resource("reasoning detail ordinal overflow"))?,
        };
        if !payload.is_well_formed() {
            return Err(invalid("a reasoning detail is malformed or unbounded"));
        }
        let payload = serde_json::value::to_raw_value(&payload)
            .map_err(|_| invalid("a reasoning detail could not be encoded"))?;
        let target: &ReplayTarget = &self.scope.target;
        let envelope = ReplayEnvelope::new(
            target.protocol.clone(),
            None,
            ReplayScope::ExactModel(target.requested_model.clone()),
            ReplayKindId::new(REASONING_DETAIL_KIND)
                .map_err(|_| invalid("the reasoning detail kind is invalid"))?,
            REPLAY_SCHEMA_REVISION,
            DataClassification::Sensitive,
            payload,
        )
        .map_err(|_| invalid("a reasoning detail envelope failed"))?;
        ReasoningBlock::new(ReasoningVisibility::OpaqueReplay, None, Some(envelope))
            .map_err(|_| invalid("a reasoning detail block failed"))
    }
}

/// A finished call's arguments: an object, empty as `{}`, or raw text the
/// tool runtime refuses as invalid arguments.
fn call_arguments(arguments: String) -> Result<String, DecodeError> {
    if arguments.trim().is_empty() {
        return Ok("{}".to_owned());
    }
    match SemanticJsonV1::parse_document(&arguments, MAX_ARGUMENT_BYTES) {
        Ok(value) if value.is_object() => Ok(arguments),
        Err(SemanticJsonError::Invalid) if super::lower::malformed_json(&arguments) => {
            Ok(arguments)
        }
        Ok(_) => Err(invalid("tool arguments must be one JSON object")),
        Err(_) => Err(invalid("tool arguments are malformed or ambiguous")),
    }
}

impl UsageWire {
    fn canonical(self) -> Result<Usage, DecodeError> {
        if self.total_tokens.is_some_and(|total| {
            Some(total) != self.prompt_tokens.checked_add(self.completion_tokens)
        }) {
            return Err(invalid("Chat usage counters are inconsistent"));
        }
        Ok(Usage::new(
            self.prompt_tokens,
            self.completion_tokens,
            self.completion_tokens_details.reasoning_tokens,
            self.prompt_tokens_details.cached_tokens,
            self.prompt_tokens_details.cache_write_tokens,
        )
        .with_cost_micros(cost_micros(self.cost.as_ref())))
    }
}

/// Largest USD cost whose micro-dollar rounding fits in `u64`.
const MAX_USD: f64 = 18_446_744_073_709.55;

/// A finite, nonnegative reported USD cost in micro-dollars.
fn cost_micros(cost: Option<&Value>) -> Option<u64> {
    let usd = cost?.as_f64()?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "usd is finite, nonnegative and bounded so the rounded micros fit u64"
    )]
    (usd.is_finite() && (0.0..=MAX_USD).contains(&usd)).then(|| (usd * 1_000_000.0).round() as u64)
}

/// An in-band provider error as the model error its status names. The
/// request was already accepted, so an authentication or permission status
/// is not a refusal of the credential.
fn in_band_error(scope: &ChatScope, error: &Value, provider: Option<&Value>) -> DecodeError {
    let status = in_band_status(error);
    let message = match error {
        Value::String(text) => text.as_str(),
        Value::Object(object) => object.get("message").and_then(Value::as_str).unwrap_or(""),
        _ => "",
    };
    let code = error.get("code").and_then(Value::as_str);
    let labels = [error.get("code"), error.get("type")].into_iter().flatten();
    let label = |names: &[&str]| {
        labels
            .clone()
            .filter_map(Value::as_str)
            .any(|l| names.contains(&l))
    };
    // Only a typed server or internal error waits for no answer output;
    // a bare status and overload labels replay as overload.
    let server_error = label(&["server_error", "internal_error"]);
    let (kind, class) = if let Some(kind) = crate::dispatch::errors::terminal_kind(error) {
        (kind, None)
    } else if plakous_model::provider_rejection_is_context_overflow(code, message) {
        (ModelErrorKind::ContextLimit, None)
    } else {
        match status {
            Some(408 | 504) => (ModelErrorKind::Timeout, Some(InBand::Deadline)),
            Some(429) => (ModelErrorKind::RateLimited, Some(InBand::Overloaded)),
            _ if server_error => (ModelErrorKind::Unavailable, Some(InBand::ServerError)),
            Some(500..=599) => (ModelErrorKind::Unavailable, Some(InBand::Overloaded)),
            _ if label(&[
                "server_is_overloaded",
                "overloaded_error",
                "provider_overloaded",
            ]) =>
            {
                (ModelErrorKind::Unavailable, Some(InBand::Overloaded))
            }
            _ => (ModelErrorKind::Protocol, None),
        }
    };
    let mut detail =
        String::from("Chat provider returned an in-band error after accepting the request");
    if let Some(status) = status {
        let _ = write!(detail, ": HTTP {status}");
    }
    if let Some(upstream) = provider
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
    {
        let _ = write!(detail, " from {}", bounded(upstream, 64));
    }
    if !message.is_empty() {
        let _ = write!(detail, ": {}", bounded(message, MAX_ERROR_DETAIL_CHARS));
    }
    let detail = SafeDiagnostic::new(detail).as_str().to_owned();
    let mut error = ModelError::new(kind, detail);
    if let Ok(mut context) = ModelErrorContext::new(
        scope.target.protocol.clone(),
        scope.route.clone(),
        scope.target.requested_model.clone(),
        ModelErrorPhase::Terminal,
        ModelRetryability::Unsafe {
            risk: ModelRetryRisk::DuplicateInferenceOrBilling,
        },
    ) {
        if let Some(status) = status.and_then(|status| ModelHttpStatus::new(status).ok()) {
            context = context.with_http_status(status);
        }
        let _ = error.attach_context(context);
    }
    DecodeError::in_band(error, class)
}

/// The status an in-band error names in `code` or `error code: NNN`.
fn in_band_status(error: &Value) -> Option<u16> {
    let from_code = match error.get("code") {
        Some(Value::Number(number)) => number.as_u64().and_then(|value| u16::try_from(value).ok()),
        Some(Value::String(text)) => text.trim().parse().ok(),
        _ => None,
    };
    let in_range = |status: &u16| (100..=599).contains(status);
    if let Some(status) = from_code.filter(in_range) {
        return Some(status);
    }
    let message = match error {
        Value::String(text) => text.as_str(),
        _ => error.get("message")?.as_str()?,
    };
    let lowered = message.to_ascii_lowercase();
    let start = lowered.find("error code:")? + "error code:".len();
    let digits = message
        .get(start..)?
        .trim_start()
        .chars()
        .take_while(char::is_ascii_digit);
    let digits: String = digits.collect();
    digits.parse().ok().filter(in_range)
}

/// One whitespace-collapsed line of at most `max` characters.
fn bounded(text: &str, max: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut = line.chars().take(max).collect::<String>();
    cut.push_str("...");
    cut
}

impl StreamDecoder for ChatDecoder {
    fn push(&mut self, frame: SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let data = frame.data().trim();
        if data.is_empty() {
            return Ok(());
        }
        if self.done {
            return Err(invalid("a Chat chunk arrived after [DONE]"));
        }
        if data == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        let chunk: Chunk =
            serde_json::from_str(data).map_err(|_| invalid("a Chat chunk is not JSON"))?;
        if let Some(error) = &chunk.error {
            let error = in_band_error(&self.scope, error, chunk.provider.as_ref());
            if error.in_band_class() == Some(InBand::ServerError)
                && (!self.slots.is_empty()
                    || chunk
                        .choices
                        .iter()
                        .filter_map(|c| c.delta.as_ref())
                        .any(|d| d.content.is_some() || d.tool_calls.is_some()))
            {
                return Err(error.into_model_error().into());
            }
            return Err(error);
        }
        if chunk.choices.len() > 1 {
            return Err(invalid("multiple Chat choices"));
        }
        self.start(&chunk, out)?;
        for choice in chunk.choices {
            if choice.message.is_some()
                || choice.text.is_some()
                || choice.annotations.is_some()
                || (choice.delta.is_none() && choice.finish_reason.is_none())
            {
                return Err(invalid("invalid Chat choice"));
            }
            if choice.index != 0 {
                return Err(invalid("a Chat chunk names a second choice"));
            }
            self.delta(choice.delta.unwrap_or_default(), out)?;
            if let Some(reason) = choice.finish_reason.as_deref() {
                self.finished(reason, out)?;
            }
        }
        if let Some(usage) = chunk.usage {
            let usage = usage.canonical()?;
            self.usage = Some(usage);
            out.push(ModelEvent::Usage(UsageUpdate::new(usage)));
        }
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<ModelResponse, DecodeError> {
        let this = *self;
        let Some(finish) = this.finish.clone() else {
            return Err(DecodeError::incomplete());
        };
        let output = if this.revoked {
            Vec::new()
        } else if this.blocks.is_empty() {
            if !matches!(finish.reason(), FinishReason::Length | FinishReason::Policy) {
                return Err(invalid("Chat completed without output"));
            }
            Vec::new()
        } else {
            let item = this
                .item
                .ok_or_else(|| invalid("Chat output has no item"))?;
            let blocks = this.blocks.iter().map(|(_, block)| block.clone()).collect();
            vec![
                ConversationItem::new(item, Actor::Assistant, blocks, Provenance::ModelOutput)
                    .map_err(|_| invalid("invalid Chat assistant item"))?,
            ]
        };
        Ok(ModelResponse::new(
            output,
            finish,
            this.usage,
            this.response_id.clone(),
            this.scope.plan,
        )
        .with_metadata(this.metadata()))
    }
}
