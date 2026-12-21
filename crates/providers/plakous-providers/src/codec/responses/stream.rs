//! Observations are provisional. Only completed items, ordered by output
//! index, become canonical blocks at EOF. A sparse terminal may omit output.

use std::collections::{BTreeMap, BTreeSet};

use plakous_model::{
    Actor, BlockCompleted, BlockStart, BlockStarted, CallId, CitationAdded, CitationBlock,
    CitationRange, CitationSource, CitationTarget, CitationUnit, CompactionBlock,
    CompactionReplayBinding, ContentBlock, ConversationItem, Digest, EntryId, FinishDetails,
    FinishReason, ModelError, ModelErrorContext, ModelErrorKind, ModelErrorPhase, ModelEvent,
    ModelHttpStatus, ModelId, ModelProviderCode, ModelResponse, ModelResponseMetadata,
    ModelRetryRisk, ModelRetryability, OutputLocation, Provenance, ProviderEvent, ReasoningBlock,
    ReasoningDelta, ReasoningVisibility, RefusalBlock, ResponseStarted, SemanticJsonV1,
    SystemClock, SystemIdGenerator, TextBlock, TextDelta, TextPhase, ToolCallBlock, ToolCallState,
    ToolCallerLineage, ToolCorrelation, ToolInputDelta, ToolName, Usage,
};
use serde_json::{Value, json, value::to_raw_value};

use super::{Responses, compat, replay};
use crate::codec::{DecodeCx, DecodeError, Progress, StreamDecoder};
use crate::registry::{Compat, Instructions, ResponsesCompat};
use crate::transport::SseMessage;

const MAX_ITEMS: u32 = 1024;
const MAX_BLOCKS: usize = 4096;
const MAX_BYTES: usize = 64 * 1024 * 1024;

fn invalid() -> DecodeError {
    DecodeError::invalid_event("invalid Responses stream item")
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, DecodeError> {
    value[key].as_str().ok_or_else(invalid)
}

fn index(value: &Value, key: &str) -> Result<u32, DecodeError> {
    value[key]
        .as_u64()
        .and_then(|v| u32::try_from(v).ok())
        .ok_or_else(invalid)
}

fn entry() -> Result<EntryId, DecodeError> {
    EntryId::generate(&SystemClock, &SystemIdGenerator).map_err(|_| invalid())
}

fn call_id() -> Result<CallId, DecodeError> {
    CallId::generate(&SystemClock, &SystemIdGenerator).map_err(|_| invalid())
}

fn phase(item: &Value) -> Result<TextPhase, DecodeError> {
    match item["phase"].as_str() {
        None | Some("final" | "final_answer") => Ok(TextPhase::Final),
        Some("commentary") => Ok(TextPhase::Commentary),
        _ => Err(invalid()),
    }
}

struct Observation {
    entry: EntryId,
    seed: Value,
    next: u32,
    parts: BTreeMap<(bool, u32), OutputLocation>,
    // Only Grok can close unfinished text with a length-limited snapshot.
    unfinished_text: String,
}

pub(super) struct Decoder {
    codec: Responses,
    flags: Option<ResponsesCompat>,
    account: Option<Digest>,
    response_id: Option<String>,
    reported: Option<ModelId>,
    observed: BTreeMap<u32, Observation>,
    tools: ToolCallAssembler,
    completed: BTreeMap<u32, Value>,
    terminal: Option<Value>,
    frames: usize,
    bytes: usize,
    done: bool,
    progress: Progress,
    answered: bool,
}

impl Decoder {
    pub(super) fn new(codec: Responses, cx: &DecodeCx<'_>) -> Self {
        let flags = match cx.compat {
            Compat::Responses(flags)
                if cx.protocol == codec.descriptor.protocol().as_str()
                    && cx.model == codec.descriptor.requested_model().as_str() =>
            {
                Some(*flags)
            }
            _ => None,
        };
        Self {
            codec,
            flags,
            account: cx.account,
            response_id: None,
            reported: None,
            observed: BTreeMap::new(),
            tools: ToolCallAssembler::default(),
            completed: BTreeMap::new(),
            terminal: None,
            frames: 0,
            bytes: 0,
            done: false,
            progress: Progress::Event,
            answered: false,
        }
    }

    fn error(&self, kind: ModelErrorKind, message: &str, code: Option<&str>) -> DecodeError {
        let descriptor = &self.codec.descriptor;
        let mut error = ModelError::new(kind, message);
        if let Ok(mut context) = ModelErrorContext::new(
            descriptor.protocol().clone(),
            descriptor.route().clone(),
            descriptor.requested_model().clone(),
            ModelErrorPhase::Terminal,
            ModelRetryability::Unsafe {
                risk: ModelRetryRisk::DuplicateInferenceOrBilling,
            },
        ) {
            if let Some(code) = code
                && let Ok(label) = ModelProviderCode::new(code)
                && let Ok(status) = ModelHttpStatus::new(200)
            {
                context = context.with_provider_code(label).with_http_status(status);
            }
            let _ = error.attach_context(context);
        }
        error.into()
    }

    fn failed(&self, value: &Value) -> DecodeError {
        let facts = compat::facts(200, value);
        let mut message = String::from("Responses provider returned a typed terminal error");
        if let Some(detail) = &facts.message {
            message.push_str(": ");
            message.push_str(detail.as_str());
        }
        let error = self
            .error(compat::error_kind(&facts), &message, facts.code.as_deref())
            .into_model_error();
        let class = compat::in_band_class(&facts)
            .filter(|class| !self.answered || *class != crate::codec::InBand::ServerError);
        DecodeError::in_band(error, class)
    }

    fn terminal_identity(
        &mut self,
        response: &Value,
        flags: ResponsesCompat,
    ) -> Result<(), DecodeError> {
        self.identity(response, flags)?;
        let protocol = self.codec.descriptor.protocol().as_str();
        let output = response["output"].as_array();
        if protocol == "openai.responses" {
            let items = output.ok_or_else(invalid)?;
            if items.len() != self.completed.len()
                || self
                    .observed
                    .keys()
                    .any(|pos| !self.completed.contains_key(pos))
                || self
                    .completed
                    .iter()
                    .enumerate()
                    .any(|(pos, (&index, item))| {
                        index as usize != pos || !correlates(protocol, item, &items[pos])
                    })
            {
                return Err(invalid());
            }
        }
        self.answered |= output.is_some_and(|items| {
            items.iter().any(|item| {
                matches!(
                    item["type"].as_str(),
                    Some("message" | "function_call" | "custom_tool_call")
                )
            })
        });
        Ok(())
    }

    fn identity(&mut self, response: &Value, flags: ResponsesCompat) -> Result<(), DecodeError> {
        if let Some(id) = response.get("id") {
            let id = id.as_str().ok_or_else(invalid)?;
            if id.is_empty()
                || id.len() > 1024
                || id.chars().any(char::is_control)
                || self.response_id.as_deref().is_some_and(|prev| prev != id)
            {
                return Err(invalid());
            }
            self.response_id = Some(id.to_owned());
        }
        if let Some(model) = response.get("model").filter(|m| !m.is_null()) {
            let model = ModelId::new(model.as_str().ok_or_else(invalid)?).map_err(|_| invalid())?;
            if (!matches!(
                flags.instructions,
                Instructions::CodexDeveloper | Instructions::CodexLite
            ) && !self.codec.descriptor.serves_same_model(&model))
                || self.reported.as_ref().is_some_and(|m| *m != model)
            {
                return Err(DecodeError::invalid_event(
                    "Responses returned a different model",
                ));
            }
            self.reported = Some(model);
        }
        Ok(())
    }

    fn output_limit(&self) -> DecodeError {
        self.error(
            ModelErrorKind::OutputLimit,
            "Responses provider stopped at the output bound before the response was complete",
            None,
        )
    }

    fn grok_length(
        &mut self,
        response: &Value,
        out: &mut Vec<ModelEvent>,
    ) -> Result<(), DecodeError> {
        let items = response["output"].as_array().ok_or_else(invalid)?;
        let Some((last, prefix)) = items.split_last() else {
            return Err(self.output_limit());
        };
        if last["type"] != "message"
            || last["status"] != "incomplete"
            || last["role"] != "assistant"
            || phase(last)? != TextPhase::Final
            || prefix.iter().any(|item| {
                item["status"] == "incomplete"
                    || matches!(
                        item["type"].as_str(),
                        Some("function_call" | "custom_tool_call")
                    )
            })
        {
            return Err(self.output_limit());
        }
        let index = u32::try_from(prefix.len()).map_err(|_| invalid())?;
        let obs = self.observed.get(&index).ok_or_else(invalid)?;
        let [part] = last["content"].as_array().ok_or_else(invalid)?.as_slice() else {
            return Err(invalid());
        };
        if obs.seed["id"] != last["id"]
            || obs.seed["role"] != "assistant"
            || part["type"] != "output_text"
            || obs.unfinished_text.is_empty()
            || part["text"] != obs.unfinished_text
        {
            return Err(invalid());
        }
        if let Some(&location) = obs.parts.get(&(false, 0)) {
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
        }
        self.completed.entry(index).or_insert_with(|| last.clone());
        Ok(())
    }
}

impl StreamDecoder for Decoder {
    fn push(&mut self, frame: SseMessage, out: &mut Vec<ModelEvent>) -> Result<(), DecodeError> {
        let flags = self.flags.ok_or_else(invalid)?;
        self.progress = Progress::Event;
        let data = if self.frames == 0 {
            frame
                .data()
                .strip_prefix('\u{feff}')
                .unwrap_or(frame.data())
        } else {
            frame.data()
        };
        self.frames += 1;
        self.bytes = self.bytes.saturating_add(data.len());
        if self.frames > 100_000 || self.bytes > MAX_BYTES {
            return Err(ModelError::new(
                ModelErrorKind::ResourceLimit,
                "Responses stream exceeded its limit",
            )
            .into());
        }
        if self.done {
            return Err(invalid());
        }
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(());
        }
        if self.terminal.is_some() {
            return Err(DecodeError::invalid_event("event after Responses terminal"));
        }
        let mut event = SemanticJsonV1::parse_document(data, MAX_BYTES).map_err(|_| invalid())?;
        let kind = field(&event, "type")?;
        if frame
            .event()
            .is_some_and(|name| name != "message" && name != kind)
            || event
                .get("response_id")
                .is_some_and(|id| self.response_id.as_deref() != id.as_str())
        {
            return Err(invalid());
        }
        self.progress = progress(kind, &event);
        self.answered |= matches!(self.progress, Progress::Answer | Progress::ToolInput);
        match kind {
            "error" | "response.error" => return Err(self.failed(&event)),
            "response.failed" => {
                self.terminal_identity(&event["response"], flags)?;
                return Err(self.failed(&event["response"]));
            }
            "response.created" => {
                if self.response_id.is_some() {
                    return Err(invalid());
                }
                self.identity(&event["response"], flags)?;
                if self.reported.is_some() {
                    out.push(ModelEvent::ResponseStarted(
                        ResponseStarted::new(self.response_id.clone(), self.codec.binding.plan)
                            .with_metadata(ModelResponseMetadata::new(self.reported.clone(), None)),
                    ));
                }
            }
            "response.in_progress" | "response.queued" => {
                self.identity(&event["response"], flags)?;
            }
            "response.completed" | "response.done" | "response.incomplete" => {
                let response = &event["response"];
                self.terminal_identity(response, flags)?;
                if !response["error"].is_null() || response["status"] == "failed" {
                    return Err(self.failed(response));
                }
                if kind == "response.incomplete" || response["status"] == "incomplete" {
                    match response["incomplete_details"]["reason"].as_str() {
                        Some("max_output_tokens")
                            if flags.instructions == Instructions::InputSystemFirst
                                && response["status"] == "incomplete" =>
                        {
                            self.grok_length(response, out)?;
                        }
                        Some("max_output_tokens") => return Err(self.output_limit()),
                        Some("content_filter" | "policy") => {
                            return Err(self.error(
                                ModelErrorKind::ContentFilteredIncomplete,
                                "Responses stopped at a content filter",
                                None,
                            ));
                        }
                        _ => return Err(DecodeError::incomplete()),
                    }
                } else if response["status"] != "completed" {
                    return Err(invalid());
                }
                self.terminal = Some(event["response"].take());
            }
            "response.output_item.done" => {
                let position = output_index(&event)?;
                let item = event["item"].take();
                if let Some(obs) = self.observed.get(&position) {
                    if ["type", "id", "name", "call_id"]
                        .iter()
                        .any(|&key| obs.seed[key] != item[key])
                    {
                        return Err(invalid());
                    }
                    if self.tools.is_open(u64::from(position)) {
                        self.end_tool(position, &item, out)?;
                    }
                }
                if self.completed.insert(position, item).is_some() {
                    return Err(invalid());
                }
            }
            // A model-less start (notably OpenRouter) yields a terminal only.
            _ if self.reported.is_none() => (),
            "response.output_item.added" => {
                self.start_item(output_index(&event)?, event["item"].take(), out)?;
            }
            "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
                let pos = output_index(&event)?;
                let delta = field(&event, "delta")?;
                self.tools.append(u64::from(pos), delta)?;
                if kind == "response.function_call_arguments.delta" {
                    out.push(ModelEvent::ToolInputDelta(ToolInputDelta::new(
                        OutputLocation::new(pos, 0),
                        delta.as_bytes(),
                    )));
                }
            }
            "response.function_call_arguments.done" | "response.custom_tool_call_input.done" => {
                self.end_tool(output_index(&event)?, &event, out)?;
            }
            "response.content_part.added"
            | "response.reasoning_summary_part.added"
            | "response.output_text.delta"
            | "response.content_part.delta"
            | "response.refusal.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.output_text.annotation.added"
            | "response.content_part.done"
            | "response.reasoning_summary_part.done"
            | "response.reasoning_text.done" => self.part(kind, &event, out)?,
            "response.output_text.done"
            | "response.reasoning_summary_text.done"
            | "response.refusal.done" => (),
            _ => {
                self.progress = Progress::Keepalive;
                out.push(ModelEvent::ProviderEvent(ProviderEvent::new(
                    kind,
                    to_raw_value(&event).map_err(|_| invalid())?,
                )));
            }
        }
        Ok(())
    }

    fn finish(mut self: Box<Self>) -> Result<ModelResponse, DecodeError> {
        let terminal = self.terminal.take().ok_or_else(DecodeError::incomplete)?;
        self.aggregate(&terminal)
    }

    fn progress(&self) -> Option<Progress> {
        Some(self.progress)
    }
}

/// Answer output starts the stall bound: text, a refusal, tool input, or an
/// item or part that holds them. Any other item pauses it.
fn progress(kind: &str, event: &Value) -> Progress {
    let answer_part =
        |part: &Value| matches!(part["type"].as_str(), Some("output_text" | "refusal"));
    match kind {
        "response.output_text.delta" | "response.refusal.delta" => Progress::Answer,
        "response.output_text.done"
            if event["text"].as_str().is_some_and(|text| !text.is_empty()) =>
        {
            Progress::Answer
        }
        "response.refusal.done"
            if event["refusal"]
                .as_str()
                .is_some_and(|text| !text.is_empty()) =>
        {
            Progress::Answer
        }
        "response.function_call_arguments.delta" | "response.custom_tool_call_input.delta" => {
            Progress::ToolInput
        }
        "response.content_part.added" | "response.content_part.done"
            if answer_part(&event["part"]) =>
        {
            Progress::Answer
        }
        "response.output_item.added" | "response.output_item.done" => {
            let item = &event["item"];
            match item["type"].as_str() {
                Some("function_call" | "custom_tool_call") => Progress::ToolInput,
                Some("message")
                    if item["content"]
                        .as_array()
                        .is_some_and(|parts| parts.iter().any(answer_part)) =>
                {
                    Progress::Answer
                }
                _ if kind == "response.output_item.added" => Progress::OtherItem,
                _ => Progress::Event,
            }
        }
        _ => Progress::Event,
    }
}

fn output_index(event: &Value) -> Result<u32, DecodeError> {
    let position = index(event, "output_index")?;
    if position >= MAX_ITEMS {
        return Err(invalid());
    }
    Ok(position)
}

impl Decoder {
    fn start_item(
        &mut self,
        position: u32,
        item: Value,
        out: &mut Vec<ModelEvent>,
    ) -> Result<(), DecodeError> {
        if self.observed.contains_key(&position) || self.completed.contains_key(&position) {
            return Err(invalid());
        }
        let flags = self.flags.ok_or_else(invalid)?;
        let codex = matches!(
            flags.instructions,
            Instructions::CodexDeveloper | Instructions::CodexLite
        );
        if item
            .get("status")
            .is_some_and(|s| s != "in_progress" && !(codex && s == "completed"))
            || ["arguments", "input"]
                .iter()
                .any(|&key| item[key].as_str().is_some_and(|s| !s.is_empty()))
            || ["summary", "content"]
                .iter()
                .any(|&key| item[key].as_array().is_some_and(|v| !v.is_empty()))
        {
            return Err(invalid());
        }
        let entry = entry()?;
        if matches!(field(&item, "type")?, "function_call" | "custom_tool_call") {
            let (tool, correlation) = call_fields(&item, flags)?;
            self.tools.start(
                u64::from(position),
                field(&item, "call_id")?.to_owned(),
                tool.as_str().to_owned(),
            )?;
            if item["type"] == "function_call" {
                let block = BlockStart::ToolCall {
                    call_id: call_id()?,
                    owner: self.codec.binding.tool_owner(&tool),
                    tool,
                    state: ToolCallState::Requested,
                    correlation,
                };
                out.push(ModelEvent::BlockStarted(BlockStarted::new(
                    entry,
                    OutputLocation::new(position, 0),
                    block,
                )));
            }
        }
        self.observed.insert(
            position,
            Observation {
                entry,
                seed: item,
                next: 0,
                parts: BTreeMap::new(),
                unfinished_text: String::new(),
            },
        );
        Ok(())
    }

    fn end_tool(
        &mut self,
        pos: u32,
        event: &Value,
        out: &mut Vec<ModelEvent>,
    ) -> Result<(), DecodeError> {
        let call = self.tools.finish(u64::from(pos))?;
        let obs = self.observed.get(&pos).ok_or_else(invalid)?;
        let location = OutputLocation::new(pos, 0);
        if obs.seed["type"] == "custom_tool_call" {
            let (name, correlation) = call_fields(&obs.seed, self.flags.ok_or_else(invalid)?)?;
            let raw = event["input"].as_str().unwrap_or(&call.input);
            let owner = self.codec.binding.tool_owner(&name);
            let block = ToolCallBlock::new(
                call_id()?,
                name,
                owner,
                ToolCallState::Requested,
                correlation,
                raw,
            )
            .map_err(|_| invalid())?;
            out.push(ModelEvent::BlockStarted(BlockStarted::new(
                obs.entry,
                location,
                BlockStart::Complete(ContentBlock::ToolCall(block)),
            )));
        } else {
            if call.input.is_empty()
                && let Some(args) = event["arguments"].as_str()
            {
                out.push(ModelEvent::ToolInputDelta(ToolInputDelta::new(
                    location,
                    args.as_bytes(),
                )));
            }
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
        }
        Ok(())
    }

    fn part(
        &mut self,
        kind: &str,
        event: &Value,
        out: &mut Vec<ModelEvent>,
    ) -> Result<(), DecodeError> {
        let position = output_index(event)?;
        let Some(obs) = self.observed.get_mut(&position) else {
            return Ok(());
        };
        let summary = event.get("summary_index").is_some();
        let part = index(
            event,
            if summary {
                "summary_index"
            } else {
                "content_index"
            },
        )?;
        let key = (summary, part);
        if matches!(
            kind,
            "response.content_part.added" | "response.reasoning_summary_part.added"
        ) || (kind == "response.reasoning_text.delta" && !obs.parts.contains_key(&key))
        {
            let block = match event["part"]["type"].as_str() {
                Some("output_text") => BlockStart::Text {
                    phase: Some(phase(&obs.seed)?),
                },
                Some("refusal") => BlockStart::Refusal,
                _ if summary => BlockStart::Reasoning {
                    visibility: ReasoningVisibility::Summary,
                    replay: None,
                },
                _ if obs.seed["type"] == "reasoning" => BlockStart::Reasoning {
                    visibility: ReasoningVisibility::Visible,
                    replay: None,
                },
                _ => return Ok(()),
            };
            let location = OutputLocation::new(position, obs.next);
            obs.next += 1;
            obs.parts.insert(key, location);
            out.push(ModelEvent::BlockStarted(BlockStarted::new(
                obs.entry, location, block,
            )));
        }
        let Some(&location) = obs.parts.get(&key) else {
            return Ok(());
        };
        let action = kind.rsplit('.').next();
        if action == Some("delta") {
            let text = field(event, "delta")?;
            if kind == "response.output_text.delta"
                && self
                    .flags
                    .is_some_and(|f| f.instructions == Instructions::InputSystemFirst)
            {
                obs.unfinished_text.push_str(text);
            }
            let bytes = text.as_bytes();
            out.push(if summary || obs.seed["type"] == "reasoning" {
                ModelEvent::ReasoningDelta(ReasoningDelta::new(location, bytes))
            } else {
                ModelEvent::TextDelta(TextDelta::new(location, bytes))
            });
        } else if action == Some("done") {
            obs.parts.remove(&key);
            out.push(ModelEvent::BlockCompleted(BlockCompleted::new(location)));
        } else if kind == "response.output_text.annotation.added"
            && event["annotation"]["type"] == "url_citation"
        {
            let id = obs.seed["id"].as_str().unwrap_or("output");
            let number = index(event, "annotation_index")?;
            let citation = citation(
                &event["annotation"],
                obs.entry,
                location.block_index(),
                format!("{id}:{part}:{number}"),
            )?;
            out.push(ModelEvent::CitationAdded(CitationAdded::new(
                obs.entry,
                OutputLocation::new(position, obs.next),
                citation,
            )));
            obs.next += 1;
        }
        Ok(())
    }

    fn aggregate(&self, terminal: &Value) -> Result<ModelResponse, DecodeError> {
        let flags = self.flags.ok_or_else(invalid)?;
        let id = self.response_id.clone().ok_or_else(invalid)?;
        let descriptor = &self.codec.descriptor;
        let model = self
            .reported
            .as_ref()
            .unwrap_or_else(|| descriptor.requested_model());
        let protocol = descriptor.protocol().as_str();
        let require_total = protocol.starts_with("xai.") || protocol == "openrouter.responses.v1";
        let usage = usage(&terminal["usage"], require_total)?;
        let wire = terminal
            .get("output")
            .filter(|_| {
                !matches!(
                    flags.instructions,
                    Instructions::CodexDeveloper | Instructions::CodexLite
                )
            })
            .map(|v| v.as_array().ok_or_else(invalid))
            .transpose()?;
        let count = self.completed.len();
        if count == 0
            || wire.is_some_and(|items| items.len() != count)
            || self
                .observed
                .keys()
                .any(|pos| !self.completed.contains_key(pos))
        {
            return Err(invalid());
        }
        let mut ids = BTreeSet::new();
        let mut calls = BTreeSet::new();
        let mut output = Vec::with_capacity(count);
        let mut total = 0;
        let mut refusal = false;
        let incomplete = terminal["status"] == "incomplete";
        for (pos, (&index, completed)) in self.completed.iter().enumerate() {
            if index as usize != pos {
                return Err(invalid());
            }
            let item = wire.map_or(completed, |items| &items[pos]);
            if protocol != "openai.responses" && wire.is_some() && completed != item {
                return Err(DecodeError::invalid_event(
                    "Responses terminal changed a completed item",
                ));
            }
            if let Some(id) = item.get("id").filter(|v| !v.is_null())
                && !ids.insert(id.as_str().ok_or_else(invalid)?)
            {
                return Err(invalid());
            }
            let kind = field(item, "type")?;
            if item
                .get("status")
                .is_some_and(|s| s != "completed" && !(incomplete && s == "incomplete"))
            {
                return Err(invalid());
            }
            let entry = entry()?;
            let mut blocks = Vec::new();
            match kind {
                "message" => {
                    message(item, pos, entry, &mut blocks)?;
                    refusal |= blocks.iter().any(|b| matches!(b, ContentBlock::Refusal(_)));
                }
                "reasoning" => reasoning(item, flags, &mut blocks)?,
                "function_call" | "custom_tool_call" => {
                    if incomplete || !calls.insert(field(item, "call_id")?) {
                        return Err(invalid());
                    }
                    blocks.push(ContentBlock::ToolCall(self.tool(item, flags)?));
                }
                "compaction"
                    if matches!(
                        flags.instructions,
                        Instructions::CodexDeveloper | Instructions::CodexLite
                    ) =>
                {
                    let binding = CompactionReplayBinding::new(
                        descriptor.protocol().clone(),
                        descriptor.model_family().cloned(),
                        descriptor.requested_model().clone(),
                        self.account.ok_or_else(invalid)?,
                    );
                    let block = CompactionBlock::new(field(item, "encrypted_content")?)
                        .map_err(|_| invalid())?
                        .with_native_item(item.to_string())
                        .with_native_binding(binding);
                    blocks.push(ContentBlock::Compaction(block));
                }
                "web_search_call" | "x_search_call" => (),
                "computer_call" | "approval_request" | "compaction" | "program"
                | "program_output" | "file_search_call" => return Err(invalid()),
                _ if kind.starts_with("function_call")
                    || kind.starts_with("custom_tool_call")
                    || kind.starts_with("message") =>
                {
                    return Err(invalid());
                }
                _ => (),
            }
            if let Some(account) = self.account
                && kind != "compaction"
            {
                replay::retain(descriptor, account, item, &mut blocks)?;
            }
            total += blocks.len();
            if total > MAX_BLOCKS {
                return Err(invalid());
            }
            output.push(
                ConversationItem::new(entry, Actor::Assistant, blocks, Provenance::ModelOutput)
                    .map_err(|_| invalid())?,
            );
        }
        let reason = if incomplete {
            FinishReason::Length
        } else if !calls.is_empty() {
            FinishReason::ToolCalls
        } else if refusal {
            FinishReason::Refusal
        } else if terminal["end_turn"] == false {
            FinishReason::AssistantContinuation
        } else {
            FinishReason::Stop
        };
        let finish = FinishDetails::new(reason, incomplete.then(|| "max_output_tokens".to_owned()));
        let mut response =
            ModelResponse::new(output, finish, usage, Some(id), self.codec.binding.plan)
                .with_metadata(ModelResponseMetadata::new(
                    Some(model.clone()),
                    self.codec.request_id.clone(),
                ));
        if flags.stored_continuation
            && let Some(plan) = &self.codec.plan
            && let Some(account) = self.account
            && let Some(state) =
                replay::stored_state(plan.request(), descriptor, account, &response)
        {
            response = response.with_provider_state(state);
        }
        Ok(response)
    }

    fn tool(&self, item: &Value, flags: ResponsesCompat) -> Result<ToolCallBlock, DecodeError> {
        let (name, correlation) = call_fields(item, flags)?;
        let custom = item["type"] == "custom_tool_call";
        let Some(meta) = self.codec.binding.tools.get(&name) else {
            return Err(self.error(
                ModelErrorKind::InvalidEvent,
                "Responses raw output disagreed with canonical semantics",
                None,
            ));
        };
        if meta.custom != custom {
            return Err(self.error(
                ModelErrorKind::InvalidEvent,
                "Responses raw output disagreed with canonical semantics",
                None,
            ));
        }
        let raw = if custom {
            serde_json::to_string(field(item, "input")?).map_err(|_| invalid())?
        } else {
            let arguments = field(item, "arguments")?;
            if !SemanticJsonV1::parse_document(arguments, MAX_BYTES).is_ok_and(|v| v.is_object()) {
                return Err(invalid());
            }
            arguments.to_owned()
        };
        let mut call = ToolCallBlock::new(
            call_id()?,
            name,
            meta.owner.clone(),
            ToolCallState::Requested,
            correlation,
            raw,
        )
        .map_err(|_| invalid())?;
        if let Some(canonical) = &meta.canonical {
            call = call.with_canonical_name(canonical.clone());
        }
        Ok(call)
    }
}

fn call_fields(
    item: &Value,
    flags: ResponsesCompat,
) -> Result<(ToolName, ToolCorrelation), DecodeError> {
    if item.get("caller_id").is_some()
        || item.get("container_id").is_some()
        || !(item["caller"].is_null() || item["caller"] == json!({"type":"direct"}))
        || !(item["namespace"].is_null()
            || flags.instructions == Instructions::CodexLite && item["namespace"] == "functions")
        || (!flags.custom_tools && item["type"] == "custom_tool_call")
    {
        return Err(invalid());
    }
    let name = ToolName::new(field(item, "name")?).map_err(|_| invalid())?;
    let correlation = ToolCorrelation::new(
        Some(field(item, "call_id")?.to_owned()),
        None,
        ToolCallerLineage::Direct,
    )
    .map_err(|_| invalid())?;
    Ok((name, correlation))
}

// Platform may re-encrypt reasoning between item.done and response.completed.
// Compare the other fields in both directions and keep the terminal token.
fn correlates(protocol: &str, completed: &Value, terminal: &Value) -> bool {
    if completed == terminal {
        return true;
    }
    if protocol != "openai.responses" || completed["type"] != "reasoning" {
        return false;
    }
    let (Some(a), Some(b)) = (completed.as_object(), terminal.as_object()) else {
        return false;
    };
    a.keys()
        .chain(b.keys())
        .all(|key| key == "encrypted_content" || a.get(key) == b.get(key))
}

fn usage(value: &Value, require_total: bool) -> Result<Option<Usage>, DecodeError> {
    if value.is_null() {
        return Ok(None);
    }
    let input = value["input_tokens"].as_u64().ok_or_else(invalid)?;
    let output = value["output_tokens"].as_u64().ok_or_else(invalid)?;
    let total = input.checked_add(output).ok_or_else(invalid)?;
    let detail = |group: &str, key: &str| {
        if !value[group].is_null() && !value[group].is_object() {
            return Err(invalid());
        }
        let count = &value[group][key];
        if count.is_null() {
            Ok(0)
        } else {
            count.as_u64().ok_or_else(invalid)
        }
    };
    let cached = detail("input_tokens_details", "cached_tokens")?;
    let reasoning = detail("output_tokens_details", "reasoning_tokens")?;
    if cached > input
        || reasoning > output
        || ((require_total || !value["total_tokens"].is_null()) && value["total_tokens"] != total)
    {
        return Err(DecodeError::invalid_event(
            "inconsistent Responses token usage",
        ));
    }
    Ok(Some(Usage::new(input, output, reasoning, cached, 0)))
}

fn citation(
    value: &Value,
    entry: EntryId,
    target: u32,
    id: String,
) -> Result<CitationBlock, DecodeError> {
    let url = field(value, "url")?;
    let title = field(value, "title")?;
    if title.len() > 4096 {
        return Err(invalid());
    }
    let source = CitationSource::new(url, id, Some(url.to_owned()), Some(title.to_owned()))
        .map_err(|_| invalid())?;
    let range = CitationRange::new(
        value["start_index"].as_u64().ok_or_else(invalid)?,
        value["end_index"].as_u64().ok_or_else(invalid)?,
        CitationUnit::UnicodeScalar,
    )
    .map_err(|_| invalid())?;
    Ok(CitationBlock::new(
        CitationTarget::new(entry, target),
        source,
        Some(range),
    ))
}

fn message(
    item: &Value,
    pos: usize,
    entry: EntryId,
    blocks: &mut Vec<ContentBlock>,
) -> Result<(), DecodeError> {
    if item["role"] != "assistant" {
        return Err(invalid());
    }
    let phase = phase(item)?;
    let id = item["id"].as_str().unwrap_or("output");
    for (i, part) in item["content"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .enumerate()
    {
        match field(part, "type")? {
            "output_text" => {
                let text = field(part, "text")?;
                if text.is_empty() {
                    continue;
                }
                let target = u32::try_from(blocks.len()).map_err(|_| invalid())?;
                blocks.push(ContentBlock::Text(
                    TextBlock::new(text, Some(phase)).map_err(|_| invalid())?,
                ));
                if let Some(annotations) = part.get("annotations").filter(|v| !v.is_null()) {
                    let len = text.chars().count() as u64;
                    for (j, annotation) in annotations
                        .as_array()
                        .ok_or_else(invalid)?
                        .iter()
                        .enumerate()
                    {
                        if annotation["type"] == "url_citation" {
                            if annotation["end_index"].as_u64().ok_or_else(invalid)? > len {
                                return Err(invalid());
                            }
                            let block =
                                citation(annotation, entry, target, format!("{id}:{pos}:{i}:{j}"))?;
                            blocks.push(ContentBlock::Citation(block));
                        }
                    }
                }
            }
            "refusal" => {
                let text = field(part, "refusal")?;
                if !text.is_empty() {
                    blocks.push(ContentBlock::Refusal(
                        RefusalBlock::new(text).map_err(|_| invalid())?,
                    ));
                }
            }
            _ => (),
        }
    }
    Ok(())
}

fn reasoning(
    item: &Value,
    flags: ResponsesCompat,
    blocks: &mut Vec<ContentBlock>,
) -> Result<(), DecodeError> {
    if flags.reasoning_include.is_some()
        && !flags.drop_unreplayable_reasoning
        && item["encrypted_content"].as_str().is_none_or(str::is_empty)
    {
        return Err(DecodeError::invalid_event(
            "Responses omitted encrypted reasoning",
        ));
    }
    for (field_name, visibility) in [
        ("summary", ReasoningVisibility::Summary),
        ("content", ReasoningVisibility::Visible),
    ] {
        if item[field_name].is_null() {
            continue;
        }
        for part in item[field_name].as_array().ok_or_else(invalid)? {
            if !matches!(
                part["type"].as_str(),
                Some("summary_text" | "reasoning_text") | None
            ) {
                continue;
            }
            let text = field(part, "text")?;
            if !text.is_empty() {
                blocks.push(ContentBlock::Reasoning(
                    ReasoningBlock::new(visibility, Some(text.to_owned()), None)
                        .map_err(|_| invalid())?,
                ));
            }
        }
    }
    Ok(())
}

/// One finished streamed tool call.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct AssembledToolCall {
    /// The provider's call id.
    pub(super) id: String,
    /// The tool name.
    pub(super) name: String,
    /// The raw input: JSON arguments, or a custom tool's text.
    pub(super) input: String,
}

/// Streamed tool calls keyed by their output index.
#[derive(Clone, Debug, Default)]
pub(super) struct ToolCallAssembler {
    open: BTreeMap<u64, AssembledToolCall>,
}

impl ToolCallAssembler {
    /// Opens the call at `index`.
    ///
    /// # Errors
    /// Fails when a call is already open at `index`.
    pub(super) fn start(
        &mut self,
        index: u64,
        id: String,
        name: String,
    ) -> Result<(), DecodeError> {
        if self.open.contains_key(&index) {
            return Err(DecodeError::invalid_event(
                "a tool call index was opened twice",
            ));
        }
        self.open.insert(
            index,
            AssembledToolCall {
                id,
                name,
                input: String::new(),
            },
        );
        Ok(())
    }

    /// Appends an input fragment to the call at `index`.
    ///
    /// # Errors
    /// Fails when no call is open at `index`.
    pub(super) fn append(&mut self, index: u64, fragment: &str) -> Result<(), DecodeError> {
        let call = self
            .open
            .get_mut(&index)
            .ok_or_else(|| DecodeError::invalid_event("a tool call delta names no open call"))?;
        call.input.push_str(fragment);
        Ok(())
    }

    /// Whether a call is open at `index`.
    #[must_use]
    pub(super) fn is_open(&self, index: u64) -> bool {
        self.open.contains_key(&index)
    }

    /// Closes the call at `index`.
    ///
    /// # Errors
    /// Fails when no call is open at `index`.
    pub(super) fn finish(&mut self, index: u64) -> Result<AssembledToolCall, DecodeError> {
        self.open
            .remove(&index)
            .ok_or_else(|| DecodeError::invalid_event("a tool call end names no open call"))
    }
}
