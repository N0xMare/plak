//! Decoding one Messages response stream.
//!
//! Events are observations; the terminal [`ModelResponse`] is built once at
//! `message_stop` from the completed blocks. Client tool input is held
//! closed but unparsed until the stop reason says whether the response
//! completed it: an output-limit or refusal stop may have cut it anywhere.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use plakous_model::{
    Actor, BlockCompleted, BlockStart, BlockStarted, CallId, CitationAdded, CitationBlock,
    CitationSource, CitationTarget, Clock, ContentBlock, ConversationItem, EntryId, FinishDetails,
    FinishReason, IdGenerator, ModelDiagnostic, ModelError, ModelErrorKind, ModelEvent, ModelId,
    ModelProviderRequestId, ModelResponse, ModelResponseMetadata, OpaqueBlock, OpaqueFallback,
    OutputLocation, Provenance, ProviderEvent, ReasoningBlock, ReasoningDelta,
    ReasoningReplayBound, ReasoningVisibility, ReasoningVisibilityBound, RefusalBlock,
    ResponseStarted, SafeDiagnostic, TextBlock, TextDelta, ToolCallBlock, ToolCallState,
    ToolCallerLineage, ToolCorrelation, ToolExecutionOwner, ToolInputDelta, ToolName, Usage,
    UsageUpdate,
};
use serde::Deserialize;
use serde::de::{DeserializeOwned, IgnoredAny};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::compat::{self, Dialect, unsupported};
use super::{
    Binding, NATIVE_REPLAY_KIND, NativeReplay, REDACTED_REPLAY_KIND, SIGNATURE_REPLAY_KIND,
    SKIPPED_BLOCKS_REPLAY_KIND, error_kind, excluded_block, protected_tool_block,
};
use crate::codec::{DecodeError, InBand, ProviderErrorFacts, StreamDecoder};
use crate::transport::SseMessage;

const MAX_FRAMES: usize = 100_000;
const MAX_BLOCKS: usize = 4_096;
const MAX_BLOCK_BYTES: usize = 16 * 1024 * 1024;
const MAX_UNKNOWN_BYTES: usize = 256 * 1024;

fn invalid(message: &str) -> DecodeError {
    DecodeError::invalid_event(message)
}

/// Parses event JSON. Serde's message is not kept: it can quote content.
fn parse<T: DeserializeOwned>(data: &str) -> Result<T, DecodeError> {
    serde_json::from_str(data).map_err(|_| invalid("invalid Messages event payload"))
}

fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, DecodeError> {
    serde_json::from_value(value).map_err(|_| invalid("invalid Messages event payload"))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum State {
    AwaitingStart,
    Open,
    Stopped,
    Failed,
}

/// A documented stop reason; `fallback` is refused when it arrives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Stop {
    EndTurn,
    Sequence,
    ToolUse,
    MaxTokens,
    ContextWindow,
    Refusal,
}

/// Each stop reason and its wire name.
const STOPS: [(&str, Stop); 6] = [
    ("end_turn", Stop::EndTurn),
    ("stop_sequence", Stop::Sequence),
    ("tool_use", Stop::ToolUse),
    ("max_tokens", Stop::MaxTokens),
    ("model_context_window_exceeded", Stop::ContextWindow),
    ("refusal", Stop::Refusal),
];

impl Stop {
    fn parse(value: &str) -> Result<Self, DecodeError> {
        match STOPS.iter().find(|(name, _)| *name == value) {
            Some((_, stop)) => Ok(*stop),
            None if value == "fallback" => {
                Err(unsupported("Messages model fallback is not admitted"))
            }
            None => Err(unsupported("unsupported Messages stop_reason")),
        }
    }

    fn wire_name(self) -> &'static str {
        STOPS
            .iter()
            .find(|(_, stop)| *stop == self)
            .map_or("", |(name, _)| name)
    }

    /// Whether closed client tool input is revoked unparsed at this stop.
    const fn revokes_client_input(self) -> bool {
        matches!(self, Self::MaxTokens | Self::ContextWindow | Self::Refusal)
    }
}

enum Open {
    Text {
        text: String,
        citations: Vec<Box<RawValue>>,
        native: Box<RawValue>,
    },
    Skipped,
    Native(Box<RawValue>),
    Thinking {
        text: String,
        signature: Option<Box<RawValue>>,
        visible: bool,
    },
    Redacted(Box<RawValue>),
    Tool(ToolInput),
    Refusal(String),
}

struct ToolInput {
    call_id: CallId,
    name: ToolName,
    owner: ToolExecutionOwner,
    correlation: ToolCorrelation,
    json: String,
}

/// A text block with citations: its final native block and the citations,
/// projected after the message completes.
struct Cited {
    target: u32,
    native: Box<RawValue>,
    citations: Vec<Box<RawValue>>,
}

/// Cumulative provider usage before canonical normalization.
#[derive(Clone, Copy, Default)]
struct ProviderUsage {
    input: u64,
    output: u64,
    thinking: u64,
    cache_write: u64,
    cache_read: u64,
}

impl ProviderUsage {
    /// Canonical input is the sum of the provider's disjoint input counters.
    fn canonical(self) -> Result<Usage, DecodeError> {
        if self.thinking > self.output {
            return Err(invalid("Messages thinking usage exceeded output usage"));
        }
        let input = self
            .input
            .checked_add(self.cache_write)
            .and_then(|total| total.checked_add(self.cache_read))
            .ok_or_else(|| invalid("Messages input usage counters overflowed"))?;
        Ok(Usage::new(
            input,
            self.output,
            self.thinking,
            self.cache_read,
            self.cache_write,
        ))
    }

    /// Applies one cumulative update; no counter may decrease.
    fn merge(self, update: WireUsage) -> Result<Self, DecodeError> {
        let next = Self {
            input: update.input_tokens.unwrap_or(self.input),
            output: update.output_tokens,
            thinking: update
                .output_tokens_details
                .map_or(self.thinking, |details| details.thinking_tokens),
            cache_write: update
                .cache_creation_input_tokens
                .unwrap_or(self.cache_write),
            cache_read: update.cache_read_input_tokens.unwrap_or(self.cache_read),
        };
        if next.input < self.input
            || next.output < self.output
            || next.thinking < self.thinking
            || next.cache_write < self.cache_write
            || next.cache_read < self.cache_read
        {
            return Err(invalid("Messages cumulative usage decreased"));
        }
        Ok(next)
    }
}

/// One Messages response stream.
pub struct MessagesDecoder {
    binding: Binding,
    clock: Arc<dyn Clock>,
    ids: Arc<dyn IdGenerator>,
    state: State,
    done: bool,
    frames: usize,
    item: Option<EntryId>,
    message_id: Option<String>,
    model: Option<ModelId>,
    request_id: Option<ModelProviderRequestId>,
    next_wire: u32,
    next_output: u32,
    outputs: BTreeMap<u32, u32>,
    /// Open blocks and the wire bytes each has received.
    open: BTreeMap<u32, (Open, usize)>,
    blocks: BTreeMap<u32, ContentBlock>,
    closed_calls: Vec<(u32, ToolInput)>,
    cited: Vec<Cited>,
    skipped: u32,
    remote_ids: BTreeSet<String>,
    usage: Option<ProviderUsage>,
    stop: Option<Stop>,
    stop_sequence: Option<String>,
    stop_details: Option<(&'static str, Value)>,
    terminal: Option<ModelResponse>,
}

impl MessagesDecoder {
    /// A decoder for one attempt of the call `binding` describes. Item and
    /// call ids come from `clock` and `ids`; `request_id` is the HTTP
    /// request id, when the response carried a valid one.
    pub fn new(
        binding: Binding,
        clock: Arc<dyn Clock>,
        ids: Arc<dyn IdGenerator>,
        request_id: Option<ModelProviderRequestId>,
    ) -> Self {
        Self {
            binding,
            clock,
            ids,
            state: State::AwaitingStart,
            done: false,
            frames: 0,
            item: None,
            message_id: None,
            model: None,
            request_id,
            next_wire: 0,
            next_output: 0,
            outputs: BTreeMap::new(),
            open: BTreeMap::new(),
            blocks: BTreeMap::new(),
            closed_calls: Vec::new(),
            cited: Vec::new(),
            skipped: 0,
            remote_ids: BTreeSet::new(),
            usage: None,
            stop: None,
            stop_sequence: None,
            stop_details: None,
            terminal: None,
        }
    }
}

impl StreamDecoder for MessagesDecoder {
    fn push(&mut self, frame: SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let result = self.frame(&frame, out);
        if result.is_err() {
            self.state = State::Failed;
            self.terminal = None;
        }
        result
    }

    fn finish(self: Box<Self>) -> Result<ModelResponse, DecodeError> {
        match (self.state, self.terminal) {
            (State::Stopped, Some(response)) => Ok(response),
            _ => Err(DecodeError::incomplete()),
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "type")]
    kind: String,
}

impl MessagesDecoder {
    fn frame(&mut self, frame: &SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        match self.state {
            State::Failed => {
                return Err(invalid("a Messages frame arrived after the stream failed"));
            }
            State::Stopped => return self.trailer(frame),
            State::AwaitingStart | State::Open => {}
        }
        self.frames += 1;
        if self.frames > MAX_FRAMES {
            return Err(invalid("Messages stream exceeded the event limit"));
        }
        let data = frame.data();
        let Envelope { kind } = parse(data)?;
        match frame.event() {
            Some(name) if name == kind => {}
            Some(_) => return Err(invalid("SSE event name disagrees with JSON event type")),
            None => return Err(invalid("Messages SSE event name is required")),
        }
        match kind.as_str() {
            "message_start" => self.message_start(data, out),
            "content_block_start" => self.block_start(data, out),
            "content_block_delta" => self.block_delta(data, out),
            "content_block_stop" => self.block_stop(data, out),
            "message_delta" => self.message_delta(data, out),
            "message_stop" => self.message_stop(out),
            "error" => Err(in_band_error(data)),
            "citation" | "citations_delta" => Err(unsupported(
                "top-level Messages citation events are not admitted",
            )),
            _ if data.len() > MAX_UNKNOWN_BYTES => Err(invalid(
                "unknown Messages event exceeded the retained byte limit",
            )),
            // `ping` and additive events are retained, never interpreted.
            _ => {
                let payload = RawValue::from_string(data.to_owned())
                    .map_err(|_| invalid("invalid Messages event payload"))?;
                out.push(ModelEvent::ProviderEvent(ProviderEvent::new(kind, payload)));
                Ok(())
            }
        }
    }

    /// `OpenRouter` may close with one `[DONE]`; nothing else follows
    /// `message_stop`.
    fn trailer(&mut self, frame: &SseMessage) -> Result<(), DecodeError> {
        if self.binding.dialect == Dialect::OpenRouter
            && !self.done
            && frame.data() == "[DONE]"
            && matches!(frame.event(), None | Some("data"))
        {
            self.done = true;
            Ok(())
        } else {
            Err(invalid("Messages SSE event arrived after message_stop"))
        }
    }

    fn require_open(&self) -> Result<(), DecodeError> {
        if self.state == State::Open {
            Ok(())
        } else {
            Err(invalid("Messages event arrived outside an open message"))
        }
    }

    fn has_stop_facts(&self) -> bool {
        self.stop.is_some() || self.stop_sequence.is_some() || self.stop_details.is_some()
    }

    fn item(&self) -> Result<EntryId, DecodeError> {
        self.item
            .ok_or_else(|| invalid("assistant item identity was not initialized"))
    }

    fn model(&self) -> Result<ModelId, DecodeError> {
        self.model
            .clone()
            .ok_or_else(|| invalid("provider-reported model was not initialized"))
    }

    fn reserve(&mut self) -> Result<u32, DecodeError> {
        if self.next_output as usize >= MAX_BLOCKS {
            return Err(invalid(
                "Messages canonical output exceeded the block limit",
            ));
        }
        self.next_output += 1;
        Ok(self.next_output - 1)
    }
}

/// An in-band `error` event, as the model error its type names.
fn in_band_error(data: &str) -> DecodeError {
    let facts = ProviderErrorFacts::from_error_body(data.as_bytes());
    let message = facts.message.as_ref().map_or("", SafeDiagnostic::as_str);
    let kind = if crate::dispatch::errors::body_reports_usage_limit(data.as_bytes()) {
        ModelErrorKind::QuotaExceeded
    } else {
        error_kind(facts.code.as_deref(), message)
    };
    let class = match facts.code.as_deref() {
        Some("api_error") => Some(InBand::ServerError),
        _ if matches!(
            kind,
            ModelErrorKind::Unavailable | ModelErrorKind::RateLimited
        ) =>
        {
            Some(InBand::Overloaded)
        }
        _ => None,
    };
    let code = facts.code.as_deref().unwrap_or("unclassified");
    DecodeError::in_band(
        ModelError::new(
            kind,
            format!("Messages stream reported an in-band {code} error"),
        ),
        class,
    )
}

#[derive(Deserialize)]
struct MessageStart {
    id: String,
    #[serde(rename = "type")]
    kind: String,
    role: String,
    model: String,
    content: Vec<IgnoredAny>,
    container: Option<IgnoredAny>,
    stop_reason: Option<IgnoredAny>,
    stop_sequence: Option<IgnoredAny>,
    stop_details: Option<IgnoredAny>,
    usage: WireUsage,
}

/// Usage is additive metadata with no authority: unknown keys are ignored.
/// An absent counter keeps its previous value.
#[derive(Clone, Copy, Deserialize)]
struct WireUsage {
    input_tokens: Option<u64>,
    output_tokens: u64,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    output_tokens_details: Option<OutputDetails>,
}

#[derive(Clone, Copy, Deserialize)]
struct OutputDetails {
    #[serde(default)]
    thinking_tokens: u64,
}

#[derive(Deserialize)]
struct DeltaEvent {
    delta: StopDelta,
    usage: WireUsage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StopDelta {
    container: Option<IgnoredAny>,
    stop_reason: Option<String>,
    stop_sequence: Option<String>,
    stop_details: Option<Value>,
}

/// `content_block_start`, `_delta` and `_stop` share an index.
#[derive(Deserialize)]
struct BlockEvent {
    index: u32,
    content_block: Option<Box<RawValue>>,
    delta: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct TextStart {
    text: String,
    citations: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
struct ThinkingStart {
    #[serde(default)]
    thinking: String,
    signature: Option<Box<RawValue>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolUseStart {
    #[serde(rename = "type")]
    _kind: IgnoredAny,
    id: String,
    name: String,
    input: Box<RawValue>,
    caller: Option<Box<RawValue>>,
    container_id: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct RawField {
    signature: Option<Box<RawValue>>,
    data: Option<Box<RawValue>>,
    citation: Option<Box<RawValue>>,
}

fn text_delta(location: OutputLocation, text: impl Into<Vec<u8>>) -> ModelEvent {
    ModelEvent::TextDelta(TextDelta::new(location, text))
}

fn reasoning_delta(location: OutputLocation, text: impl Into<Vec<u8>>) -> ModelEvent {
    ModelEvent::ReasoningDelta(ReasoningDelta::new(location, text))
}

fn input_delta(location: OutputLocation, json: impl Into<Vec<u8>>) -> ModelEvent {
    ModelEvent::ToolInputDelta(ToolInputDelta::new(location, json))
}

fn visibility(location: OutputLocation, visibility: ReasoningVisibility) -> ModelEvent {
    ModelEvent::ReasoningVisibilityBound(ReasoningVisibilityBound::new(location, visibility))
}

fn complete(item: EntryId, location: OutputLocation, block: &ContentBlock) -> ModelEvent {
    ModelEvent::BlockStarted(BlockStarted::new(
        item,
        location,
        BlockStart::Complete(block.clone()),
    ))
}

/// A string member of a delta or block.
fn string_field(data: &str, name: &str) -> Result<String, DecodeError> {
    let mut object: Map<String, Value> = parse(data)?;
    match object.remove(name) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(invalid("a Messages block or delta omitted its text")),
    }
}

/// A signature that is a non-empty JSON string; `""` on a block start is a
/// placeholder, and replaying it is a 400.
fn signature(raw: Option<Box<RawValue>>) -> Result<Option<Box<RawValue>>, DecodeError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let text: String = serde_json::from_str(raw.get())
        .map_err(|_| invalid("a Messages thinking signature must be an exact JSON string"))?;
    Ok((!text.is_empty()).then_some(raw))
}

fn citations_of(raw: Option<&RawValue>) -> Result<Vec<Box<RawValue>>, DecodeError> {
    match raw {
        None => Ok(Vec::new()),
        Some(raw) => serde_json::from_str(raw.get())
            .map_err(|_| invalid("Messages citations must be an array")),
    }
}

/// Whether a block carries signed, encrypted or redacted material that only
/// exact replay may carry.
fn protected_material(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            matches!(
                key.as_str(),
                "signature" | "encrypted_content" | "encrypted_index" | "data"
            ) || protected_material(value)
        }),
        Value::Array(values) => values.iter().any(protected_material),
        _ => false,
    }
}

impl MessagesDecoder {
    fn message_start(&mut self, data: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        if self.state != State::AwaitingStart {
            return Err(invalid("message_start was duplicated or out of order"));
        }
        let mut event: Map<String, Value> = parse(data)?;
        let message = event
            .get_mut("message")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| invalid("message_start omitted its message"))?;
        let diagnosis = compat::message_start(self.binding.dialect, message)?;
        let message: MessageStart = from_value(Value::Object(std::mem::take(message)))?;
        if message.kind != "message" || message.role != "assistant" {
            return Err(invalid(
                "message_start did not contain an assistant message",
            ));
        }
        if !message.content.is_empty() || message.id.is_empty() || message.container.is_some() {
            return Err(invalid(
                "streaming message_start carried content, a container or no id",
            ));
        }
        if message.stop_reason.is_some()
            || message.stop_sequence.is_some()
            || message.stop_details.is_some()
        {
            return Err(invalid(
                "streaming message_start unexpectedly contained terminal state",
            ));
        }
        let model =
            ModelId::new(message.model).map_err(|_| invalid("invalid reported model ID"))?;
        if self
            .binding
            .expected_reported_model
            .as_ref()
            .is_some_and(|expected| expected != &model)
        {
            return Err(invalid(
                "provider-reported Messages model did not match the prepared descriptor",
            ));
        }
        let item = EntryId::generate(self.clock.as_ref(), self.ids.as_ref())
            .map_err(|_| invalid("failed to generate assistant item ID"))?;
        if message.usage.input_tokens.is_none() {
            return Err(invalid("message_start usage omitted input_tokens"));
        }
        let usage = ProviderUsage::default().merge(message.usage)?;
        let canonical = usage.canonical()?;
        if self.request_id.is_none() && self.binding.dialect == Dialect::OpenRouter {
            self.request_id = Some(
                ModelProviderRequestId::new(message.id.clone()).map_err(|_| {
                    invalid("OpenRouter message_start ID was unsafe for attribution")
                })?,
            );
        }
        let metadata = ModelResponseMetadata::new(Some(model.clone()), self.request_id.clone());
        self.message_id = Some(message.id);
        self.model = Some(model);
        self.item = Some(item);
        self.usage = Some(usage);
        self.state = State::Open;
        out.extend(
            self.binding
                .diagnostics
                .drain(..)
                .map(ModelEvent::Diagnostic),
        );
        out.extend(diagnosis.map(ModelEvent::PromptCacheDiagnosis));
        out.push(ModelEvent::ResponseStarted(
            ResponseStarted::new(self.message_id.clone(), self.binding.plan)
                .with_metadata(metadata),
        ));
        out.push(ModelEvent::Usage(UsageUpdate::new(canonical)));
        Ok(())
    }

    fn block_start(&mut self, data: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        self.require_open()?;
        if self.has_stop_facts() {
            return Err(invalid(
                "content block started after terminal message metadata",
            ));
        }
        // Only the OpenRouter gateway interleaves blocks.
        if self.binding.dialect != Dialect::OpenRouter && !self.open.is_empty() {
            return Err(invalid(
                "content block started before the previous block stopped",
            ));
        }
        if self.next_wire as usize >= MAX_BLOCKS {
            return Err(invalid(
                "Messages response exceeded the content-block limit",
            ));
        }
        let event: BlockEvent = parse(data)?;
        let raw = event
            .content_block
            .ok_or_else(|| invalid("content_block_start omitted its block"))?;
        if event.index != self.next_wire {
            return Err(invalid("Messages content block indices are not contiguous"));
        }
        let size = raw.get().len();
        if size > MAX_BLOCK_BYTES {
            return Err(invalid("Messages content block exceeded the byte limit"));
        }
        let Envelope { kind } = parse(raw.get())?;
        if excluded_block(&kind) {
            return Err(unsupported(
                "Messages content block is deliberately excluded",
            ));
        }
        if !matches!(
            kind.as_str(),
            "text" | "thinking" | "redacted_thinking" | "tool_use" | "refusal"
        ) {
            return self.open_unknown(event.index, raw);
        }
        let index = self.reserve()?;
        self.outputs.insert(event.index, index);
        let location = OutputLocation::new(0, index);
        let item = self.item()?;
        let started = |start| ModelEvent::BlockStarted(BlockStarted::new(item, location, start));
        let block = match kind.as_str() {
            "text" => {
                let start: TextStart = parse(raw.get())?;
                out.push(started(BlockStart::Text { phase: None }));
                if !start.text.is_empty() {
                    out.push(text_delta(location, start.text.as_bytes()));
                }
                Open::Text {
                    text: start.text,
                    citations: citations_of(start.citations.as_deref())?,
                    native: raw,
                }
            }
            "thinking" => {
                let start: ThinkingStart = parse(raw.get())?;
                out.push(started(BlockStart::ReasoningPending { replay: None }));
                let visible = !start.thinking.is_empty();
                if visible {
                    out.push(visibility(location, ReasoningVisibility::Visible));
                    out.push(reasoning_delta(location, start.thinking.as_bytes()));
                }
                let signature = signature(start.signature)?;
                if let Some(signature) = &signature {
                    let replay = self.binding.bind(
                        &self.model()?,
                        SIGNATURE_REPLAY_KIND,
                        signature.clone(),
                    )?;
                    out.push(ModelEvent::ReasoningReplayBound(ReasoningReplayBound::new(
                        location, replay,
                    )));
                }
                Open::Thinking {
                    text: start.thinking,
                    signature,
                    visible,
                }
            }
            "redacted_thinking" => {
                let data = parse::<RawField>(raw.get())?
                    .data
                    .filter(|data| serde_json::from_str::<String>(data.get()).is_ok())
                    .ok_or_else(|| {
                        invalid("Messages redacted thinking data must be a JSON string")
                    })?;
                Open::Redacted(data)
            }
            "tool_use" => Open::Tool(self.tool_start(&raw, location, out)?),
            _ => {
                let refusal = string_field(raw.get(), "refusal")?;
                out.push(started(BlockStart::Refusal));
                if !refusal.is_empty() {
                    out.push(text_delta(location, refusal.as_bytes()));
                }
                Open::Refusal(refusal)
            }
        };
        self.open.insert(event.index, (block, size));
        self.next_wire += 1;
        Ok(())
    }

    fn tool_start(
        &mut self,
        raw: &RawValue,
        location: OutputLocation,
        out: &mut Vec<ModelEvent>,
    ) -> Result<ToolInput, DecodeError> {
        let start: ToolUseStart = parse(raw.get())?;
        if !self.remote_ids.insert(start.id.clone()) {
            return Err(invalid("Messages repeated a tool_use id in one response"));
        }
        let name = ToolName::new(start.name).map_err(|_| invalid("invalid Messages tool name"))?;
        let direct = start.caller.is_none_or(|caller| {
            parse::<Map<String, Value>>(caller.get()).is_ok_and(|caller| {
                caller.len() == 1 && caller.get("type").and_then(Value::as_str) == Some("direct")
            })
        });
        if start.container_id.is_some() || !direct {
            return Err(invalid("Messages supports only direct client tool calls"));
        }
        // An unadvertised name stays Local so tool admission can refuse it
        // with the presented catalog.
        let owner = self
            .binding
            .owners
            .get(&name)
            .cloned()
            .unwrap_or(ToolExecutionOwner::Local);
        if !matches!(
            owner,
            ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. }
        ) {
            return Err(invalid("Messages requires a client tool owner"));
        }
        let call_id = CallId::generate(self.clock.as_ref(), self.ids.as_ref())
            .map_err(|_| invalid("failed to generate tool call ID"))?;
        let correlation = ToolCorrelation::new(Some(start.id), None, ToolCallerLineage::Direct)
            .map_err(|_| invalid("invalid Messages tool correlation"))?;
        out.push(ModelEvent::BlockStarted(BlockStarted::new(
            self.item()?,
            location,
            BlockStart::ToolCall {
                call_id,
                tool: name.clone(),
                owner: owner.clone(),
                state: ToolCallState::Requested,
                correlation: correlation.clone(),
            },
        )));
        let mut json = String::new();
        if start.input.get() != "{}" {
            json.push_str(start.input.get());
            out.push(input_delta(location, json.as_bytes()));
        }
        Ok(ToolInput {
            call_id,
            name,
            owner,
            correlation,
            json,
        })
    }

    /// An unfamiliar block: kept byte for byte when it carries material only
    /// exact replay may hold, otherwise skipped and counted.
    fn open_unknown(&mut self, wire: u32, raw: Box<RawValue>) -> Result<(), DecodeError> {
        let value: Value = parse(raw.get())?;
        let kind = value["type"].as_str().unwrap_or_default();
        if protected_tool_block(kind, &value) {
            return Err(invalid("unsupported Messages tool block"));
        }
        let size = raw.get().len();
        if size > MAX_UNKNOWN_BYTES {
            return Err(invalid("unknown Messages block exceeded the byte limit"));
        }
        let native = protected_material(&value)
            || ["signed", "encrypted", "redacted", "thinking"]
                .iter()
                .any(|marker| kind.contains(marker));
        let block = if native {
            let index = self.reserve()?;
            self.outputs.insert(wire, index);
            Open::Native(raw)
        } else {
            self.skipped += 1;
            Open::Skipped
        };
        self.open.insert(wire, (block, size));
        self.next_wire += 1;
        Ok(())
    }
}

impl MessagesDecoder {
    fn block_delta(&mut self, data: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        self.require_open()?;
        let event: BlockEvent = parse(data)?;
        let raw = event
            .delta
            .ok_or_else(|| invalid("content_block_delta omitted its delta"))?;
        let raw = raw.get();
        let model = self.model()?;
        let output = self.outputs.get(&event.index).copied();
        let dialect = self.binding.dialect;
        let Some((block, bytes)) = self.open.get_mut(&event.index) else {
            return Err(invalid("content delta arrived without an open block"));
        };
        *bytes += raw.len();
        if *bytes > MAX_BLOCK_BYTES {
            return Err(invalid("Messages content block exceeded the byte limit"));
        }
        let Envelope { kind } = parse(raw)?;
        if matches!(block, Open::Skipped) {
            if *bytes > MAX_UNKNOWN_BYTES {
                return Err(invalid("unknown Messages block exceeded the byte limit"));
            }
            let value: Value = parse(raw)?;
            if protected_material(&value)
                || protected_tool_block(&kind, &value)
                || matches!(
                    kind.as_str(),
                    "signature_delta" | "input_json_delta" | "citations_delta"
                )
            {
                return Err(invalid(
                    "unknown Messages block delta requires unsupported exact replay",
                ));
            }
            return Ok(());
        }
        let location = OutputLocation::new(
            0,
            output.ok_or_else(|| invalid("Messages block has no output location"))?,
        );
        match (kind.as_str(), block) {
            ("text_delta", Open::Text { text, .. }) => {
                let delta = string_field(raw, "text")?;
                if delta.is_empty() {
                    return Err(invalid("empty text delta is not canonical"));
                }
                text.push_str(&delta);
                out.push(text_delta(location, delta.into_bytes()));
            }
            (
                "thinking_delta",
                Open::Thinking {
                    text,
                    signature,
                    visible,
                },
            ) => {
                let mut delta: Map<String, Value> = parse(raw)?;
                compat::thinking_delta(dialect, &mut delta)?;
                let Some(Value::String(delta)) = delta.remove("thinking") else {
                    return Err(invalid("a Messages thinking delta omitted its text"));
                };
                // Claude Code emits empty thinking blocks; their empty
                // deltas neither fail nor make the block visible.
                if delta.is_empty() {
                    return Ok(());
                }
                if signature.is_some() {
                    return Err(invalid("thinking mutated after its signature was bound"));
                }
                if !*visible {
                    *visible = true;
                    out.push(visibility(location, ReasoningVisibility::Visible));
                }
                text.push_str(&delta);
                out.push(reasoning_delta(location, delta.into_bytes()));
            }
            (
                "signature_delta",
                Open::Thinking {
                    signature: current, ..
                },
            ) => {
                let Some(next) = signature(parse::<RawField>(raw)?.signature)? else {
                    return Ok(());
                };
                // A repeated signature may differ in encoding only.
                if let Some(current) = current {
                    let same = serde_json::from_str::<String>(current.get()).ok()
                        == serde_json::from_str::<String>(next.get()).ok();
                    return if same {
                        Ok(())
                    } else {
                        Err(invalid(
                            "conflicting thinking signatures for one content block",
                        ))
                    };
                }
                let replay = self
                    .binding
                    .bind(&model, SIGNATURE_REPLAY_KIND, next.clone())?;
                *current = Some(next);
                out.push(ModelEvent::ReasoningReplayBound(ReasoningReplayBound::new(
                    location, replay,
                )));
            }
            ("input_json_delta", Open::Tool(input)) => {
                let delta: Map<String, Value> = parse(raw)?;
                let fragment = match delta.get("partial_json") {
                    Some(Value::String(fragment)) if delta.len() == 2 => fragment,
                    _ => return Err(invalid("invalid Messages input_json_delta")),
                };
                // An empty first fragment is documented and a no-op.
                if !fragment.is_empty() {
                    input.json.push_str(fragment);
                    out.push(input_delta(location, fragment.as_bytes()));
                }
            }
            ("refusal_delta", Open::Refusal(text)) => {
                let delta = string_field(raw, "refusal")?;
                text.push_str(&delta);
                out.push(text_delta(location, delta.into_bytes()));
            }
            ("citations_delta", Open::Text { citations, .. }) => {
                let citation = parse::<RawField>(raw)?
                    .citation
                    .ok_or_else(|| invalid("invalid Messages citation delta"))?;
                if citations.len() >= MAX_BLOCKS {
                    return Err(invalid("Messages citations exceeded the block limit"));
                }
                citations.push(citation);
            }
            _ => return Err(invalid("content delta type did not match its open block")),
        }
        Ok(())
    }

    fn block_stop(&mut self, data: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        self.require_open()?;
        let event: BlockEvent = parse(data)?;
        let Some((block, _)) = self.open.remove(&event.index) else {
            return Err(invalid("content_block_stop arrived without an open block"));
        };
        if matches!(block, Open::Skipped) {
            return Ok(());
        }
        let model = self.model()?;
        let index = self
            .outputs
            .get(&event.index)
            .copied()
            .ok_or_else(|| invalid("Messages wire block has no canonical output location"))?;
        let location = OutputLocation::new(0, index);
        let item = self.item()?;
        let (block, completed) = match block {
            Open::Skipped => return Ok(()),
            Open::Text {
                text,
                citations,
                native,
            } => {
                if !citations.is_empty() {
                    let native = final_text_block(native, &text, &citations)?;
                    self.cited.push(Cited {
                        target: index,
                        native,
                        citations,
                    });
                }
                let text =
                    TextBlock::new(text, None).map_err(|_| invalid("invalid Messages text"))?;
                (ContentBlock::Text(text), true)
            }
            Open::Native(raw) => {
                let block = self.native(None, &raw)?;
                out.push(complete(item, location, &block));
                (block, false)
            }
            Open::Thinking {
                text,
                signature,
                visible,
            } => {
                // OpenRouter may relay thinking from a model that signs none.
                if signature.is_none() && self.binding.dialect != Dialect::OpenRouter {
                    return Err(invalid("thinking block ended without a signature"));
                }
                let replay = signature
                    .map(|signature| self.binding.bind(&model, SIGNATURE_REPLAY_KIND, signature))
                    .transpose()?;
                let (visibility, text) = if text.is_empty() {
                    out.push(visibility(location, ReasoningVisibility::Omitted));
                    (ReasoningVisibility::Omitted, None)
                } else if visible {
                    (ReasoningVisibility::Visible, Some(text))
                } else {
                    return Err(invalid("nonempty Messages thinking never resolved visible"));
                };
                let reasoning = ReasoningBlock::new(visibility, text, replay)
                    .map_err(|_| invalid("invalid Messages thinking"))?;
                (ContentBlock::Reasoning(reasoning), true)
            }
            Open::Redacted(data) => {
                let replay = self.binding.bind(&model, REDACTED_REPLAY_KIND, data)?;
                let reasoning =
                    ReasoningBlock::new(ReasoningVisibility::Redacted, None, Some(replay))
                        .map_err(|_| invalid("invalid Messages redacted thinking"))?;
                let block = ContentBlock::Reasoning(reasoning);
                out.push(complete(item, location, &block));
                (block, false)
            }
            Open::Tool(input) => {
                // A closed block may still hold truncated input; only the
                // terminal authorizes parsing it.
                self.closed_calls.push((index, input));
                return Ok(());
            }
            Open::Refusal(text) => {
                let refusal =
                    RefusalBlock::new(text).map_err(|_| invalid("invalid Messages refusal"))?;
                (ContentBlock::Refusal(refusal), true)
            }
        };
        if self.blocks.insert(index, block).is_some() {
            return Err(invalid(
                "Messages completed one content block more than once",
            ));
        }
        if completed {
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
        }
        Ok(())
    }

    fn message_delta(&mut self, data: &str, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        self.require_open()?;
        if !self.open.is_empty() {
            return Err(invalid("message_delta arrived before content block stop"));
        }
        if self.has_stop_facts() {
            return Err(invalid(
                "message_delta arrived after terminal message metadata",
            ));
        }
        let mut event: Map<String, Value> = parse(data)?;
        compat::message_delta(self.binding.dialect, &mut event)?;
        let DeltaEvent { delta, usage } = from_value(Value::Object(event))?;
        if delta.container.is_some() {
            return Err(invalid("unexpected Messages container at message_delta"));
        }
        self.stop = delta.stop_reason.as_deref().map(Stop::parse).transpose()?;
        self.stop_sequence = delta.stop_sequence;
        if let Some(details) = delta.stop_details {
            let kind = match details.get("type").and_then(Value::as_str) {
                Some("client_tool") => "client_tool",
                Some("refusal") => "refusal",
                Some("model_context_window_exceeded") => "model_context_window_exceeded",
                Some("fallback" | "model_fallback") => {
                    return Err(unsupported("Messages model fallback is not admitted"));
                }
                Some(_) => return Err(unsupported("unsupported Messages stop_details type")),
                None => return Err(invalid("invalid Messages stop_details")),
            };
            self.stop_details = Some((kind, details));
        }
        if let Some(stop) = self.stop.filter(|stop| !stop.revokes_client_input()) {
            for (index, input) in std::mem::take(&mut self.closed_calls) {
                let location = OutputLocation::new(0, index);
                let block = tool_call(input, stop, location, out)?;
                self.blocks.insert(index, block);
                out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
            }
        }
        let previous = self
            .usage
            .ok_or_else(|| invalid("message usage was not initialized"))?;
        let next = previous.merge(usage)?;
        let canonical = next.canonical()?;
        self.usage = Some(next);
        out.push(ModelEvent::Usage(UsageUpdate::new(canonical)));
        Ok(())
    }

    fn message_stop(&mut self, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        self.require_open()?;
        if !self.open.is_empty() {
            return Err(invalid("message_stop arrived with an open content block"));
        }
        let stop = self
            .stop
            .ok_or_else(|| invalid("message_stop arrived without a terminal stop_reason"))?;
        if stop == Stop::ContextWindow {
            return Err(DecodeError::from(ModelError::new(
                ModelErrorKind::ContextLimit,
                "Messages model_context_window_exceeded",
            )));
        }
        // A refusal revokes the whole response. An output limit revokes it
        // only when it closed client tool input, which may be cut anywhere;
        // the driver classifies the empty Length as an output-limit failure.
        let revoked =
            stop == Stop::Refusal || (stop == Stop::MaxTokens && !self.closed_calls.is_empty());
        if !revoked {
            self.complete_citations(out)?;
            self.skip_marker(out)?;
        }
        if self.skipped != 0 {
            out.push(ModelEvent::Diagnostic(ModelDiagnostic::new(format!(
                "Messages skipped {} unfamiliar informational content block(s).",
                self.skipped
            ))));
        }
        let blocks: Vec<ContentBlock> = self.blocks.values().cloned().collect();
        let calls = blocks
            .iter()
            .filter(|block| matches!(block, ContentBlock::ToolCall(_)))
            .count();
        if stop != Stop::Refusal && (stop == Stop::ToolUse) != (calls != 0) {
            return Err(invalid(&format!(
                "Messages terminal tool proposal mismatch: stop_reason={} client_proposals={calls}",
                stop.wire_name()
            )));
        }
        if stop != Stop::Refusal
            && blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::Refusal(_)))
        {
            return Err(invalid(
                "Messages refusal stop_reason did not match terminal refusal blocks",
            ));
        }
        let finish = self.finish_details(stop)?;
        let items = if revoked || blocks.is_empty() {
            Vec::new()
        } else {
            vec![
                ConversationItem::new(
                    self.item()?,
                    Actor::Assistant,
                    blocks,
                    Provenance::ModelOutput,
                )
                .map_err(|_| invalid("invalid Messages assistant item"))?,
            ]
        };
        let usage = self.usage.map(ProviderUsage::canonical).transpose()?;
        let metadata = ModelResponseMetadata::new(self.model.clone(), self.request_id.clone());
        let response = ModelResponse::new(
            items,
            finish,
            usage,
            self.message_id.clone(),
            self.binding.plan,
        )
        .with_metadata(metadata);
        // `finish` hands dispatch the one terminal `ResponseCompleted`.
        self.terminal = Some(response);
        self.state = State::Stopped;
        Ok(())
    }

    fn finish_details(&self, stop: Stop) -> Result<FinishDetails, DecodeError> {
        if (stop == Stop::Sequence) != self.stop_sequence.is_some() {
            return Err(invalid(
                "Messages stop_sequence reason and value must be supplied together",
            ));
        }
        if let Some((kind, _)) = &self.stop_details
            && !matches!(
                (stop, *kind),
                (Stop::ToolUse, "client_tool") | (Stop::Refusal, "refusal")
            )
        {
            return Err(invalid(
                "Messages stop_reason and stop_details type disagree",
            ));
        }
        let reason = match stop {
            Stop::ToolUse => FinishReason::ToolCalls,
            Stop::MaxTokens => FinishReason::Length,
            Stop::Refusal => FinishReason::Refusal,
            Stop::EndTurn | Stop::Sequence | Stop::ContextWindow => FinishReason::Stop,
        };
        let mut detail = format!("stop_reason={}", stop.wire_name());
        if let Some(sequence) = &self.stop_sequence {
            detail.push_str(";stop_sequence=");
            detail.push_str(sequence);
        }
        if let Some((kind, details)) = &self.stop_details {
            detail.push_str(";stop_details.type=");
            detail.push_str(kind);
            if reason == FinishReason::Refusal {
                for label in ["category", "explanation"] {
                    if let Some(value) = details[label]
                        .as_str()
                        .filter(|value| !value.trim().is_empty())
                    {
                        detail.push(';');
                        detail.push_str(label);
                        detail.push('=');
                        detail.extend(value.chars().map(|c| if c.is_control() { ' ' } else { c }));
                    }
                }
            }
        }
        if reason == FinishReason::Refusal {
            SafeDiagnostic::new(&detail)
                .as_str()
                .clone_into(&mut detail);
        }
        Ok(FinishDetails::new(reason, Some(detail)))
    }

    fn native(&self, target: Option<u32>, raw: &RawValue) -> Result<ContentBlock, DecodeError> {
        let payload = serde_json::value::to_raw_value(&NativeReplay {
            target,
            block: raw.get().to_owned(),
        })
        .map_err(|_| invalid("invalid Messages native replay"))?;
        let replay = self
            .binding
            .bind(&self.model()?, NATIVE_REPLAY_KIND, payload)?;
        OpaqueBlock::new(replay, OpaqueFallback::CompatibleReplay)
            .map(ContentBlock::Opaque)
            .map_err(|_| invalid("invalid Messages native replay"))
    }

    /// Each citation becomes a semantic block after the answer; the cited
    /// text's native block follows so exact replay keeps it.
    fn complete_citations(&mut self, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let item = self.item()?;
        for Cited {
            target,
            native,
            citations,
        } in std::mem::take(&mut self.cited)
        {
            for (annotation, raw) in citations.iter().enumerate() {
                let value: Value = parse(raw.get())?;
                if !value["type"].is_string() {
                    return Err(invalid("Messages citation must be a typed object"));
                }
                let uri = value["url"]
                    .as_str()
                    .filter(|url| !url.is_empty())
                    .map(str::to_owned);
                let source_id = match (&uri, value.get("document_index")) {
                    (Some(uri), _) => {
                        format!(
                            "messages:url:{}",
                            plakous_model::sha256_hex(&[uri.as_bytes()])
                        )
                    }
                    (None, Some(document)) => format!("messages:document:{document}"),
                    (None, None) => format!("messages:source:{target}:{annotation}"),
                };
                let title = value
                    .get("title")
                    .or_else(|| value.get("document_title"))
                    .and_then(Value::as_str)
                    .filter(|title| !title.is_empty())
                    .map(str::to_owned);
                let source = CitationSource::new(
                    source_id,
                    format!("{item}:{target}:{annotation}"),
                    uri,
                    title,
                )
                .map_err(|_| invalid("invalid Messages citation source"))?;
                // Native offsets locate the source, not the generated answer,
                // so no answer range is invented.
                let citation = CitationBlock::new(CitationTarget::new(item, target), source, None);
                let index = self.reserve()?;
                self.blocks
                    .insert(index, ContentBlock::Citation(citation.clone()));
                out.push(ModelEvent::CitationAdded(CitationAdded::new(
                    item,
                    OutputLocation::new(0, index),
                    citation,
                )));
            }
            let block = self.native(Some(target), &native)?;
            self.append(block, out)?;
        }
        Ok(())
    }

    /// Appends a block that arrives complete after the streamed ones.
    fn append(
        &mut self,
        block: ContentBlock,
        out: &mut Vec<ModelEvent>,
    ) -> Result<(), DecodeError> {
        let index = self.reserve()?;
        out.push(complete(
            self.item()?,
            OutputLocation::new(0, index),
            &block,
        ));
        self.blocks.insert(index, block);
        Ok(())
    }

    /// A response whose only content was skipped still needs output; the
    /// marker is never replayed as text or native input.
    fn skip_marker(&mut self, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        if !self.blocks.is_empty() || self.skipped == 0 {
            return Ok(());
        }
        let payload =
            serde_json::value::to_raw_value(&serde_json::json!({ "count": self.skipped }))
                .map_err(|_| invalid("invalid Messages skipped-block count"))?;
        let replay = self
            .binding
            .bind(&self.model()?, SKIPPED_BLOCKS_REPLAY_KIND, payload)?;
        let block = ContentBlock::Opaque(
            OpaqueBlock::new(replay, OpaqueFallback::Omit)
                .map_err(|_| invalid("invalid Messages skipped-block marker"))?,
        );
        self.append(block, out)
    }
}

/// The cited text's native block with its final text and citations; the
/// start block itself when the stream changed neither.
fn final_text_block(
    native: Box<RawValue>,
    text: &str,
    citations: &[Box<RawValue>],
) -> Result<Box<RawValue>, DecodeError> {
    let mut fields: BTreeMap<String, Box<RawValue>> = parse(native.get())?;
    let original: Option<String> = fields
        .get("text")
        .and_then(|raw| serde_json::from_str(raw.get()).ok());
    let unchanged = original.as_deref() == Some(text)
        && citations_of(fields.get("citations").map(AsRef::as_ref))?
            .iter()
            .map(|raw| raw.get())
            .eq(citations.iter().map(|raw| raw.get()));
    if unchanged {
        return Ok(native);
    }
    let bad = |_| invalid("invalid cited text block");
    fields.insert(
        "text".to_owned(),
        serde_json::value::to_raw_value(text).map_err(bad)?,
    );
    fields.insert(
        "citations".to_owned(),
        serde_json::value::to_raw_value(citations).map_err(bad)?,
    );
    serde_json::value::to_raw_value(&fields).map_err(|_| invalid("invalid cited text block"))
}

/// A client tool call the terminal completed.
fn tool_call(
    input: ToolInput,
    stop: Stop,
    location: OutputLocation,
    out: &mut Vec<ModelEvent>,
) -> Result<ContentBlock, DecodeError> {
    let ToolInput {
        call_id,
        name,
        owner,
        correlation,
        mut json,
    } = input;
    if json.is_empty() {
        json.push_str("{}");
        out.push(input_delta(location, b"{}"));
    }
    match serde_json::from_str::<Value>(&json) {
        Ok(value) if value.is_object() => {}
        Ok(_) => {
            return Err(invalid(
                "terminal Messages tool input must be a JSON object",
            ));
        }
        // A complete tool-use terminal makes malformed input an inert
        // proposal that tool validation refuses, never an execution.
        Err(error) if (error.is_syntax() || error.is_eof()) && stop == Stop::ToolUse => {}
        Err(_) => {
            return Err(invalid(
                "terminal Messages tool input was not complete valid JSON",
            ));
        }
    }
    ToolCallBlock::new(
        call_id,
        name,
        owner,
        ToolCallState::Requested,
        correlation,
        json,
    )
    .map(ContentBlock::ToolCall)
    .map_err(|_| invalid("invalid Messages tool call"))
}
