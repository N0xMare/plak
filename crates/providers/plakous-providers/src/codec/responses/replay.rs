//! Exact-account output replay and the optional server-side cursor are
//! independent. A stale cursor falls back to lowering the whole history.

use plakous_model::{
    Actor, CompactionBlock, ContentBlock, ConversationItem, DataClassification, Digest, ModelId,
    ModelRequest, ModelResponse, OpaqueBlock, OpaqueFallback, ProtocolId, Provenance,
    ProviderState, ProviderStateKind, ReasoningBlock, ReasoningVisibility, ReplayEnvelope,
    ReplayKindId, ReplayScope, ResolvedModelDescriptor, RouteId,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json, value::to_raw_value};

use crate::codec::{DecodeError, LowerCx, LowerError};
use crate::registry::{Instructions, ResponsesCompat};

const STATE: &str = "responses";
// Version 1 was the family state. It cannot supply a cursor to this codec.
const VERSION: u32 = 2;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    protocol: ProtocolId,
    route: RouteId,
    account: Digest,
    model: ModelId,
    id: String,
    items: usize,
    prefix: Digest,
}

pub(super) fn stored_state(
    request: &ModelRequest,
    descriptor: &ResolvedModelDescriptor,
    account: Digest,
    response: &ModelResponse,
) -> Option<ProviderState> {
    let prefix = request
        .input()
        .staged_canonical_item_prefix_identity(response.output())
        .ok()?;
    let cursor = Cursor {
        protocol: descriptor.protocol().clone(),
        route: descriptor.route().clone(),
        account,
        model: descriptor.requested_model().clone(),
        id: response.response_id()?.to_owned(),
        items: prefix.item_count(),
        prefix: prefix.identity(),
    };
    ProviderState::new(
        ProviderStateKind::new(STATE).ok()?,
        VERSION,
        serde_json::to_vec(&cursor).ok()?,
    )
    .ok()
}

pub(super) fn continuation(
    request: &ModelRequest,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
) -> Option<(usize, String)> {
    if !flags.stored_continuation {
        return None;
    }
    let state = cx.context.provider_state()?.bytes_for(STATE, VERSION)?;
    let cursor: Cursor = serde_json::from_slice(state).ok()?;
    if cursor.id.is_empty()
        || cursor.id.len() > 1024
        || cursor.id.chars().any(char::is_control)
        || cursor.protocol != *cx.descriptor.protocol()
        || cursor.route != *cx.descriptor.route()
        || cursor.account != cx.context.authority().account_binding()
        || cursor.model.as_str() != cx.model
        || cursor.items == 0
        || cursor.items >= request.input().items().len()
        || request
            .input()
            .canonical_item_prefix_identity(cursor.items)
            .ok()?
            .identity()
            != cursor.prefix
    {
        return None;
    }
    Some((cursor.items, cursor.id))
}

fn kind(protocol: &str, item: &Value) -> (&'static str, u32) {
    match protocol {
        "openrouter.responses.v1" => ("openrouter.responses.output-item", 3),
        "xai.platform.responses.2026-08" => ("xai.platform.output_item", 1),
        "xai.responses.grok-subscription.2026-07" => match item["type"].as_str() {
            Some("message" | "function_call" | "custom_tool_call" | "reasoning") => {
                ("xai.output_item", 2)
            }
            _ => ("xai.opaque_output", 1),
        },
        _ => ("responses.output_item", 1),
    }
}

pub(super) fn retain(
    descriptor: &ResolvedModelDescriptor,
    account: Digest,
    item: &Value,
    blocks: &mut Vec<ContentBlock>,
) -> Result<(), DecodeError> {
    let invalid = || DecodeError::invalid_event("invalid Responses replay material");
    let (name, version) = kind(descriptor.protocol().as_str(), item);
    let envelope = ReplayEnvelope::new(
        descriptor.protocol().clone(),
        descriptor.model_family().cloned(),
        ReplayScope::ExactAccountModel {
            model: descriptor.requested_model().clone(),
            account,
        },
        ReplayKindId::new(name).map_err(|_| invalid())?,
        version,
        DataClassification::Sensitive,
        to_raw_value(item).map_err(|_| invalid())?,
    )
    .map_err(|_| invalid())?;
    // Platform streams expose a visible summary's original item as an
    // optional companion. It is never independent authority for replay.
    let summary_companion = descriptor.protocol().as_str() == "openai.responses"
        && item["type"] == "reasoning"
        && !blocks.is_empty();
    if item["type"] == "reasoning" && !summary_companion {
        // CanonicalHistory::without_invalidated_reasoning strips this block
        // at the first rewritten position. A generic Opaque block would
        // survive the rewrite and resurrect the old ciphertext.
        blocks.push(ContentBlock::Reasoning(
            ReasoningBlock::new(ReasoningVisibility::OpaqueReplay, None, Some(envelope))
                .map_err(|_| invalid())?,
        ));
    } else {
        let fallback = if summary_companion || (item["type"] == "message" && blocks.is_empty()) {
            OpaqueFallback::Omit
        } else {
            OpaqueFallback::CompatibleReplay
        };
        blocks.push(ContentBlock::Opaque(
            OpaqueBlock::new(envelope, fallback).map_err(|_| invalid())?,
        ));
    }
    Ok(())
}

pub(super) fn output(
    item: &ConversationItem,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
) -> Result<Option<Value>, LowerError> {
    if item.actor() != Actor::Assistant
        || item.provenance() != Provenance::ModelOutput
        || flags.stored_continuation
        || flags.prompt_cache == crate::registry::CacheKey::GatewaySession
    {
        return Ok(None);
    }
    let mut envelopes = item.blocks().iter().filter_map(|block| match block {
        ContentBlock::Opaque(opaque) => Some((opaque.replay(), false)),
        ContentBlock::Reasoning(reasoning) => reasoning.replay().map(|r| (r, true)),
        _ => None,
    });
    let Some((envelope, reasoning)) = envelopes.next() else {
        return Ok(None);
    };
    if envelopes.next().is_some() {
        return Err(LowerError::invalid("ambiguous Responses replay"));
    }
    let descriptor = cx.descriptor;
    if envelope.classification() != DataClassification::Sensitive
        || !envelope.is_compatible(
            descriptor.protocol(),
            descriptor.model_family(),
            descriptor.requested_model(),
            Some(cx.context.authority().account_binding()),
        )
    {
        return Ok(None);
    }
    let mut value: Value = serde_json::from_str(envelope.payload().get())
        .map_err(|_| LowerError::invalid("invalid replay payload"))?;
    if kind(descriptor.protocol().as_str(), &value)
        != (envelope.kind().as_str(), envelope.version())
    {
        return Ok(None);
    }
    let Some(wire) = value.as_object_mut() else {
        return Err(LowerError::invalid("invalid Responses replay item"));
    };
    let grok = flags.instructions == Instructions::InputSystemFirst;
    match wire.get("type").and_then(Value::as_str) {
        Some("reasoning") if reasoning => {
            if !item
                .blocks()
                .iter()
                .all(|b| matches!(b, ContentBlock::Reasoning(_)))
                || wire
                    .get("encrypted_content")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                || wire.get("status").is_some_and(|s| s != "completed")
            {
                if flags.drop_unreplayable_reasoning {
                    return Ok(None);
                }
                return Err(LowerError::invalid("Responses reasoning is not replayable"));
            }
            if grok {
                wire.remove("status");
                if let Some(content) = wire.get_mut("content").and_then(Value::as_array_mut) {
                    for part in content.iter_mut().filter_map(Value::as_object_mut) {
                        part.entry("type")
                            .or_insert_with(|| json!("reasoning_text"));
                    }
                }
            }
        }
        Some("reasoning") => return Ok(None),
        _ if reasoning => return Err(LowerError::invalid("unexpected reasoning payload")),
        Some("function_call" | "custom_tool_call") => {
            let [ContentBlock::ToolCall(call), ContentBlock::Opaque(_)] = item.blocks() else {
                return Ok(None);
            };
            if wire.get("name").and_then(Value::as_str) != Some(call.exposed_name().as_str())
                || wire.get("call_id").and_then(Value::as_str)
                    != call.correlation().remote_call_id()
                || if wire["type"] == "function_call" {
                    wire.get("arguments").and_then(Value::as_str) != Some(call.raw_arguments())
                } else {
                    !flags.custom_tools || wire.get("input") != call.arguments()
                }
            {
                return Ok(None);
            }
            if grok {
                wire.remove("id");
                wire.remove("status");
            }
        }
        Some("message") if wire.get("role").and_then(Value::as_str) == Some("assistant") => {
            // A rewritten assistant message must use its new portable text.
            let mut parts = wire
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|part| part["text"] != "" && part["refusal"] != "");
            for block in item.blocks() {
                let matches = match block {
                    ContentBlock::Text(t) => parts
                        .next()
                        .is_some_and(|p| p["type"] == "output_text" && p["text"] == t.text()),
                    ContentBlock::Refusal(t) => parts
                        .next()
                        .is_some_and(|p| p["type"] == "refusal" && p["refusal"] == t.text()),
                    ContentBlock::Citation(_) | ContentBlock::Opaque(_) => true,
                    _ => false,
                };
                if !matches {
                    return Ok(None);
                }
            }
            if parts.next().is_some() {
                return Ok(None);
            }
        }
        Some("web_search_call" | "x_search_call") if item.blocks().len() == 1 => (),
        _ => return Ok(None),
    }
    Ok(Some(value))
}

pub(super) fn compaction(
    block: &CompactionBlock,
    cx: &LowerCx<'_>,
    flags: ResponsesCompat,
) -> Result<Option<Value>, LowerError> {
    let Some(raw) = block.native_item() else {
        return Ok(None);
    };
    let invalid = || LowerError::invalid("incompatible native compaction item");
    let descriptor = cx.descriptor;
    if !matches!(
        flags.instructions,
        Instructions::CodexDeveloper | Instructions::CodexLite
    ) || !block.native_binding().is_some_and(|b| {
        b.is_compatible(
            descriptor.protocol(),
            descriptor.model_family(),
            descriptor.requested_model(),
            cx.context.authority().account_binding(),
        )
    }) {
        return Err(invalid());
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| invalid())?;
    if value["type"] != "compaction" || value["encrypted_content"] != block.summary() {
        return Err(invalid());
    }
    Ok(Some(
        json!({"type":"compaction","encrypted_content":block.summary()}),
    ))
}
