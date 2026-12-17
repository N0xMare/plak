//! Lower a validated plan once. Prefix elision changes the wire input, not
//! the history in which tool results must find their calls.

use std::collections::{BTreeMap, BTreeSet};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use plakous_model::{
    Actor, CachePolicy, CallId, Capability, ContentBlock, ConversationItem, Digest, ImageBlock,
    ImageDetailHint, MediaSource, ModelRequest, OpaqueFallback, OutputFormat, PreparedCacheUse,
    ProcessingTierDisposition, ProjectedToolPresentationV2, ReasoningEffort, ReasoningPolicy,
    Support, ToolCallBlock, ToolCallState, ToolCallerDisposition, ToolCallerLineage, ToolChoice,
    ToolCorrelation, ToolExecutionDisposition, ToolExecutionOwner, ToolInputContract, ToolName,
    ToolResultKind, ToolResultPart, sha256_bytes,
};
use serde_json::{Map, Value, json};

use super::replay;
use crate::codec::{LowerCx, LowerError, Lowered, ReplaySafety, replay_safety, to_body};
use crate::registry::{CacheKey, Instructions, ResponsesCompat, StrictField};

type Body = Map<String, Value>;

pub(super) fn request(
    request: &ModelRequest,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
) -> Result<Lowered, LowerError> {
    if !request.limits().stop_sequences().is_empty()
        || !request.hosted_tools().is_empty()
        || request.tools().iter().any(|t| {
            t.execution() != ToolExecutionDisposition::Local
                || t.caller() != ToolCallerDisposition::DirectOnly
        })
    {
        return Err(LowerError::unsupported(
            "unsupported Responses generation or execution policy",
        ));
    }
    if matches!(request.cache(), CachePolicy::Enabled { .. })
        && flags.prompt_cache == CacheKey::None
    {
        return Err(LowerError::unsupported(
            "this route has no prompt cache key",
        ));
    }
    let mut body = Body::new();
    body.insert("model".into(), json!(cx.model));
    body.insert("stream".into(), json!(true));
    if flags.store_field {
        body.insert("store".into(), json!(flags.stored_continuation));
    }
    if let ProcessingTierDisposition::ProviderNamed(tier) = request.processing_tier() {
        if !flags.service_tiers.contains(&tier.as_str()) {
            return Err(LowerError::unsupported(
                "unsupported Responses service tier",
            ));
        }
        body.insert("service_tier".into(), json!(tier.as_str()));
    }
    let output_limit = flags.max_output_tokens.then(|| {
        request
            .limits()
            .max_output_tokens()
            .unwrap_or(cx.max_output)
            .min(cx.max_output)
    });
    if let Some(limit) = output_limit {
        body.insert("max_output_tokens".into(), json!(limit));
    }
    let affinity = cx
        .context
        .cache_affinity()
        .map(plakous_model::ModelCacheAffinity::identity);
    let cache_use = match (flags.prompt_cache, affinity) {
        (key @ (CacheKey::Affinity | CacheKey::GatewaySession), Some(affinity)) => {
            let field = if key == CacheKey::Affinity {
                "prompt_cache_key"
            } else {
                "session_id"
            };
            body.insert(field.into(), json!(affinity.to_string()));
            PreparedCacheUse::RuntimeAffinity { affinity }
        }
        _ if matches!(request.cache(), CachePolicy::Enabled { .. }) => {
            return Err(LowerError::invalid("missing cache affinity"));
        }
        _ => PreparedCacheUse::None,
    };
    output(request, flags, &mut body)?;
    let tools = definitions(request, cx, flags)?;
    let mut input = prefix(request, cx, flags, affinity, tools, &mut body)?;
    let cursor = replay::continuation(request, cx, flags);
    let covered = cursor.map_or(0, |(count, id)| {
        body.insert("previous_response_id".into(), json!(id));
        count
    });
    let mut history = History::default();
    for (index, item) in request.input().items().iter().enumerate() {
        let covered = index < covered;
        let native = if covered {
            None
        } else {
            replay::output(item, cx, flags)?
        };
        for block in item.blocks() {
            if let ContentBlock::ToolCall(call) = block {
                let custom = native.as_ref().map_or_else(
                    || tool_kind(request, call.exposed_name()) == Some("custom"),
                    |value| value["type"] == "custom_tool_call",
                );
                history.record(item.actor(), call, custom)?;
            }
        }
        if let Some(native) = native {
            input.push(native);
        } else {
            history.item(item, cx, flags, covered, &mut input)?;
        }
    }
    if !history.open.is_empty() {
        return Err(LowerError::invalid("missing Responses tool result"));
    }
    let entries = request.native().entries();
    if !entries.is_empty() {
        if !matches!(
            flags.instructions,
            Instructions::CodexLite | Instructions::CodexDeveloper
        ) || entries.len() != 1
            || !entries.iter().any(|(key, value)| {
                key.as_str() == "plakous.compaction" && value == "native_responses_trigger_v1"
            })
        {
            return Err(LowerError::unsupported(
                "unsupported Responses native option",
            ));
        }
        input.push(json!({"type":"compaction_trigger"}));
    }
    body.insert("input".into(), Value::Array(input));
    let mut safety = ReplaySafety::CostOnly;
    for (key, value) in cx.extensions {
        if body.contains_key(key)
            || matches!(
                key.as_str(),
                "previous_response_id"
                    | "store"
                    | "prompt_cache_key"
                    | "session_id"
                    | "max_output_tokens"
            )
        {
            return Err(LowerError::invalid(
                "route extension conflicts with Responses request",
            ));
        }
        let pure = match key.as_str() {
            "provider" | "metadata" | "temperature" | "top_p" => true,
            "plugins" => value
                .as_array()
                .is_some_and(|plugins| plugins.iter().all(|p| p["enabled"] == false)),
            "tools" => {
                value
                    .as_array()
                    .is_some_and(|tools| tools.iter().all(|t| t.get("type").is_some()))
                    && replay_safety(Some(value), &["function", "custom"]) == ReplaySafety::CostOnly
            }
            _ => false,
        };
        if !pure {
            safety = ReplaySafety::ServerEffect;
        }
        body.insert(key.clone(), value.clone());
    }
    Ok(Lowered {
        body: to_body(&body)?,
        replay_safety: safety,
        output_limit,
        cache_use,
        image_count: history.images,
    })
}

fn native(cx: &LowerCx<'_>, capability: Capability) -> bool {
    cx.descriptor
        .capabilities()
        .get(capability)
        .is_some_and(|s| s.support() == Support::Native)
}

fn output(
    request: &ModelRequest,
    flags: ResponsesCompat,
    body: &mut Body,
) -> Result<(), LowerError> {
    let lite = flags.instructions == Instructions::CodexLite;
    let enabled = match request.reasoning() {
        ReasoningPolicy::Disabled if !lite => false,
        ReasoningPolicy::Enabled { effort, .. } => {
            let mut reasoning = json!({});
            if let Some(effort) = effort {
                if !flags.reasoning_efforts.contains(&effort) {
                    return Err(LowerError::unsupported(
                        "unsupported Responses reasoning effort",
                    ));
                }
                reasoning["effort"] = json!(match effort {
                    ReasoningEffort::None => "none",
                    ReasoningEffort::Low => "low",
                    ReasoningEffort::Medium => "medium",
                    ReasoningEffort::High => "high",
                    ReasoningEffort::XHigh => "xhigh",
                    ReasoningEffort::Max => "max",
                    ReasoningEffort::Ultra => "ultra",
                    _ => return Err(LowerError::unsupported("Responses requires a named effort")),
                });
            }
            if let Some(summary) = flags.reasoning_summary {
                reasoning["summary"] = json!(summary);
            }
            if lite {
                reasoning["context"] = json!("all_turns");
            }
            body.insert("reasoning".into(), reasoning);
            true
        }
        _ => {
            return Err(LowerError::unsupported(
                "unsupported Responses reasoning policy",
            ));
        }
    };
    if let Some(include) = flags.reasoning_include
        && (enabled || flags.reasoning_include_always)
    {
        body.insert("include".into(), json!([include]));
    }
    match request.output().format() {
        OutputFormat::Text => (),
        OutputFormat::Structured(schema) if flags.structured_output => {
            body.insert("text".into(), json!({"format":{"type":"json_schema","name":"plak_response","strict":true,"schema":schema.document().value()}}));
        }
        _ => {
            return Err(LowerError::unsupported(
                "unsupported Responses output format",
            ));
        }
    }
    if lite {
        body.entry("text").or_insert_with(|| json!({}))["verbosity"] = json!("low");
    }
    Ok(())
}

fn definitions(
    request: &ModelRequest,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
) -> Result<Vec<Value>, LowerError> {
    let function = |name: &ToolName, description: &str, parameters: Value| {
        let mut tool = json!({"type":"function", "name":name.as_str(), "description":description, "parameters":parameters});
        match flags.function_strict {
            StrictField::Omit => (),
            StrictField::True => tool["strict"] = json!(true),
            StrictField::False => tool["strict"] = json!(false),
            StrictField::Null => tool["strict"] = Value::Null,
        }
        tool
    };
    let custom = |name: &ToolName, description: &str| {
        if !flags.custom_tools {
            return Err(LowerError::unsupported(
                "custom tools are unavailable on this Responses route",
            ));
        }
        Ok(json!({"type":"custom", "name":name.as_str(), "description":description}))
    };
    if let Some(projection) = request.tool_projection() {
        let target = projection.target();
        let descriptor = cx.descriptor;
        if target.protocol() != descriptor.protocol().as_str()
            || target.route() != descriptor.route().as_str()
            || target.integration_profile() != descriptor.profile().as_str()
            || target.family()
                != descriptor.model_family().map_or(
                    descriptor.protocol().as_str(),
                    plakous_model::ModelFamilyId::as_str,
                )
            || target.requested_model() != cx.model
            || target.effective_model()
                != descriptor
                    .reported_model()
                    .map_or(cx.model, plakous_model::ModelId::as_str)
            || target.effective_provider_configuration()
                != request.effective_provider_configuration_id()
        {
            return Err(LowerError::invalid(
                "Responses tool projection belongs to another target",
            ));
        }
        return projection.definitions().iter().map(|tool| {
            if !request.tools().iter().any(|t| tool.covers_canonical_name(t.definition().name())) {
                return Err(LowerError::invalid("unconfigured projected tool"));
            }
            let name = tool.exposed_name();
            match tool.presentation() {
                ProjectedToolPresentationV2::StructuredFunction { input_schema } =>
                    Ok(function(name, tool.description(), input_schema.wire_document())),
                ProjectedToolPresentationV2::CustomUtf8 { format, .. } => {
                    let mut wire = custom(name, tool.description())?;
                    wire["format"] = json!({"type":"grammar", "syntax":"lark", "definition":format.definition()});
                    Ok(wire)
                }
            }
        }).collect();
    }
    request
        .tools()
        .iter()
        .map(|t| {
            let tool = t.definition();
            match tool.input() {
                ToolInputContract::Structured(schema) => Ok(function(
                    tool.name(),
                    tool.description(),
                    schema.wire_document(),
                )),
                ToolInputContract::Utf8(_) => custom(tool.name(), tool.description()),
                _ => Err(LowerError::unsupported("unsupported Responses tool input")),
            }
        })
        .collect()
}

pub(super) fn tool_kind(request: &ModelRequest, name: &ToolName) -> Option<&'static str> {
    let custom = if let Some(projection) = request.tool_projection() {
        projection
            .definitions()
            .iter()
            .find(|t| t.exposed_name() == name)?
            .presentation()
            .custom_format()
            .is_some()
    } else {
        let tool = request
            .tools()
            .iter()
            .find(|t| t.definition().name() == name)?;
        matches!(tool.definition().input(), ToolInputContract::Utf8(_))
    };
    Some(if custom { "custom" } else { "function" })
}

fn choice(request: &ModelRequest) -> Result<Value, LowerError> {
    Ok(match request.tool_choice() {
        ToolChoice::Auto => json!("auto"),
        ToolChoice::None => json!("none"),
        ToolChoice::Required => json!("required"),
        ToolChoice::Specific(name) => {
            let mut matches = request
                .tool_projection()
                .into_iter()
                .flat_map(plakous_model::CompiledToolProjectionV2::definitions)
                .filter(|t| t.covers_canonical_name(name));
            let exposed = matches
                .next()
                .map_or(name, plakous_model::ProjectedToolDefinitionV2::exposed_name);
            if matches.next().is_some() {
                return Err(LowerError::invalid("ambiguous tool choice"));
            }
            let kind = tool_kind(request, exposed)
                .ok_or_else(|| LowerError::invalid("tool choice not advertised"))?;
            json!({"type":kind,"name":exposed.as_str()})
        }
        _ => return Err(LowerError::unsupported("unsupported Responses tool choice")),
    })
}

// Codex derives the UUIDv8 prefix identities from the branch and content,
// so the same tool or developer prefix survives a session reopen.
fn prefix_id(
    domain: &[u8],
    affinity: Option<Digest>,
    content: &[u8],
) -> Result<String, LowerError> {
    let affinity = affinity.ok_or_else(|| LowerError::invalid("Codex requires cache affinity"))?;
    let mut bytes = sha256_bytes(&[domain, &affinity.identity_bytes(), content]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (index, byte) in bytes[..16].iter().enumerate() {
        use std::fmt::Write as _;
        if matches!(index, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

fn prefix(
    request: &ModelRequest,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
    affinity: Option<Digest>,
    tools: Vec<Value>,
    body: &mut Body,
) -> Result<Vec<Value>, LowerError> {
    let mut input = Vec::new();
    if flags.tool_choice_always || !tools.is_empty() {
        body.insert("tool_choice".into(), choice(request)?);
    }
    if flags.instructions == Instructions::CodexLite {
        if affinity.is_none() {
            return Err(LowerError::invalid("Codex Lite requires cache affinity"));
        }
        if !tools.is_empty() {
            let id = prefix_id(
                b"codex-responses-lite-tools-v1",
                affinity,
                &to_body(&tools)?,
            )?;
            input.push(
                json!({"type":"additional_tools", "id":format!("at_{id}"), "role":"developer",
                "tools":[{"type":"namespace","name":"functions","description":"","tools":tools}]}),
            );
        }
        body.insert("parallel_tool_calls".into(), json!(false));
    } else if !tools.is_empty() {
        body.insert("tools".into(), Value::Array(tools));
        if flags.parallel_tool_calls_field {
            body.insert(
                "parallel_tool_calls".into(),
                json!(native(cx, Capability::ParallelTools)),
            );
        }
    }
    let text = request
        .instructions()
        .iter()
        .map(plakous_model::InstructionBlock::text)
        .collect::<Vec<_>>()
        .join("\n\n");
    if !text.is_empty() {
        match flags.instructions {
            Instructions::TopLevel => {
                body.insert("instructions".into(), Value::String(text));
            }
            Instructions::InputSystemFirst => input.push(
                json!({"type":"message", "role":"system", "content":[text_part("system", &text)]}),
            ),
            Instructions::CodexDeveloper | Instructions::CodexLite => {
                let id = prefix_id(
                    b"codex-responses-lite-instructions-v1",
                    affinity,
                    text.as_bytes(),
                )?;
                input.push(json!({"type":"message", "id":format!("msg_{id}"), "role":"developer", "content":[text_part("developer", &text)]}));
            }
        }
    }
    Ok(input)
}

fn text_part(role: &str, text: &str) -> Value {
    let kind = if role == "assistant" {
        "output_text"
    } else {
        "input_text"
    };
    json!({"type":kind, "text":text})
}

struct Call<'a> {
    block: &'a ToolCallBlock,
    custom: bool,
    updates: Vec<Value>,
}

#[derive(Default)]
struct History<'a> {
    seen: BTreeSet<String>,
    open: BTreeMap<String, Call<'a>>,
    images: u32,
}

fn remote(id: CallId, correlation: &ToolCorrelation) -> String {
    correlation
        .remote_call_id()
        .map_or_else(|| id.to_string(), str::to_owned)
}

fn bad_call() -> LowerError {
    LowerError::invalid("invalid or uncorrelated Responses tool exchange")
}

impl<'a> History<'a> {
    fn record(
        &mut self,
        actor: Actor,
        call: &'a ToolCallBlock,
        custom: bool,
    ) -> Result<(), LowerError> {
        let id = remote(call.call_id(), call.correlation());
        if actor != Actor::Assistant
            || call.state() != ToolCallState::Requested
            || !matches!(
                call.owner(),
                ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. }
            )
            || !matches!(
                call.correlation().caller_lineage(),
                ToolCallerLineage::Direct
            )
            || !self.seen.insert(id.clone())
        {
            return Err(bad_call());
        }
        self.open.insert(
            id,
            Call {
                block: call,
                custom,
                updates: Vec::new(),
            },
        );
        Ok(())
    }

    fn item(
        &mut self,
        item: &ConversationItem,
        cx: &LowerCx<'_>,
        flags: ResponsesCompat,
        covered: bool,
        input: &mut Vec<Value>,
    ) -> Result<(), LowerError> {
        let role = match item.actor() {
            Actor::Tool | Actor::Harness => "user",
            actor => actor.as_str(),
        };
        let mut parts = Vec::new();
        let flush = |parts: &mut Vec<Value>, input: &mut Vec<Value>| {
            if !parts.is_empty() {
                input.push(json!({"type":"message", "role":role, "content":std::mem::take(parts)}));
            }
        };
        for block in item.blocks() {
            if let ContentBlock::ToolResult(result) = block {
                flush(&mut parts, input);
                let id = remote(result.call_id(), result.correlation());
                let call = self.open.remove(&id).ok_or_else(bad_call)?;
                if item.actor() != Actor::Tool
                    || call.block.call_id() != result.call_id()
                    || call.block.owner() != result.owner()
                    || call.block.correlation() != result.correlation()
                    || !matches!(
                        result.kind(),
                        ToolResultKind::Success | ToolResultKind::Failure
                    )
                    || (call.block.arguments().is_none()
                        && result.kind() != ToolResultKind::Failure)
                {
                    return Err(bad_call());
                }
                if !covered {
                    let kind = if call.custom {
                        "custom_tool_call_output"
                    } else {
                        "function_call_output"
                    };
                    let value = self.result(result.parts(), flags, call.updates)?;
                    input.push(json!({"type":kind,"call_id":id,"output":value}));
                }
                continue;
            }
            if let ContentBlock::ToolResultUpdate(update) = block {
                flush(&mut parts, input);
                let id = remote(update.call_id(), update.correlation());
                let call = self.open.get_mut(&id).ok_or_else(bad_call)?;
                if item.actor() != Actor::Tool
                    || call.block.call_id() != update.call_id()
                    || call.block.owner() != update.owner()
                    || call.block.correlation() != update.correlation()
                    || call.block.arguments().is_none()
                {
                    return Err(bad_call());
                }
                if !covered {
                    let text = update.text().text();
                    if call.custom {
                        input.push(json!({"type":"custom_tool_call_output", "call_id":id, "name":call.block.exposed_name().as_str(), "output":text}));
                    } else {
                        call.updates.push(text_part("user", text));
                    }
                }
                continue;
            }
            if covered {
                continue;
            }
            match block {
                ContentBlock::Text(text) => parts.push(text_part(role, text.text())),
                ContentBlock::Image(image) if native(cx, Capability::ImageInput) => {
                    parts.push(self.image(image)?);
                }
                ContentBlock::ToolCall(call) => {
                    flush(&mut parts, input);
                    let id = remote(call.call_id(), call.correlation());
                    let name = call.exposed_name().as_str();
                    if self.open.get(&id).ok_or_else(bad_call)?.custom {
                        let raw = match call.arguments() {
                            Some(Value::String(s)) => s,
                            None => call.raw_arguments(),
                            Some(_) => return Err(bad_call()),
                        };
                        input.push(json!({"type":"custom_tool_call", "name":name, "input":raw, "call_id":id}));
                    } else {
                        let raw = match call.arguments() {
                            Some(Value::String(s)) => json!({"input":s}).to_string(),
                            None => json!({"input":call.raw_arguments()}).to_string(),
                            Some(_) => call.raw_arguments().to_owned(),
                        };
                        input.push(json!({"type":"function_call", "name":name, "arguments":raw, "call_id":id}));
                    }
                }
                ContentBlock::Reasoning(_) => flush(&mut parts, input),
                ContentBlock::Opaque(opaque) => match opaque.fallback() {
                    OpaqueFallback::Omit => (),
                    OpaqueFallback::SemanticSummary(text) => parts.push(text_part(role, text)),
                    OpaqueFallback::CompatibleReplay
                        if item.blocks().iter().any(|b| {
                            matches!(
                                b,
                                ContentBlock::Text(_)
                                    | ContentBlock::ToolCall(_)
                                    | ContentBlock::Compaction(_)
                            )
                        }) => {}
                    _ => {
                        return Err(LowerError::unsupported(
                            "Responses history requires exact replay",
                        ));
                    }
                },
                ContentBlock::Compaction(compaction) if item.actor() == Actor::Assistant => {
                    flush(&mut parts, input);
                    if let Some(value) = replay::compaction(compaction, cx, flags)? {
                        input.push(value);
                    } else {
                        parts.push(text_part(role, compaction.summary()));
                    }
                }
                _ => return Err(LowerError::unsupported("unsupported Responses input block")),
            }
        }
        flush(&mut parts, input);
        Ok(())
    }

    fn result(
        &mut self,
        parts: &[ToolResultPart],
        flags: ResponsesCompat,
        mut output: Vec<Value>,
    ) -> Result<Value, LowerError> {
        if output.is_empty()
            && let [ToolResultPart::Text(text)] = parts
        {
            return Ok(json!(text.text()));
        }
        for part in parts {
            output.push(match part {
                ToolResultPart::Text(text) => text_part("user", text.text()),
                ToolResultPart::Image(image) if flags.tool_result_images => self.image(image)?,
                ToolResultPart::Audio(audio) => {
                    json!({"type":"input_audio","audio_url":url(audio.source())?})
                }
                _ => return Err(LowerError::unsupported("unsupported Responses tool result")),
            });
        }
        Ok(Value::Array(output))
    }

    fn image(&mut self, image: &ImageBlock) -> Result<Value, LowerError> {
        let source = image.source();
        let data = if let Some(bytes) = source.as_bytes() {
            format!(
                "data:{};base64,{}",
                image.media_type(),
                STANDARD.encode(bytes)
            )
        } else {
            url(source)?.to_owned()
        };
        let mut part = json!({"type":"input_image", "image_url":data});
        if let Some(detail) = image.detail() {
            part["detail"] = json!(match detail {
                ImageDetailHint::Auto => "auto",
                ImageDetailHint::Low => "low",
                ImageDetailHint::High => "high",
                ImageDetailHint::Original => "original",
                _ =>
                    return Err(LowerError::unsupported(
                        "unsupported Responses image detail"
                    )),
            });
        }
        self.images = self
            .images
            .checked_add(1)
            .ok_or_else(|| LowerError::invalid("too many images"))?;
        Ok(part)
    }
}

fn url(source: &MediaSource) -> Result<&str, LowerError> {
    source
        .as_data_url()
        .or_else(|| source.as_uri())
        .ok_or_else(|| LowerError::unsupported("expected a media URL"))
}
