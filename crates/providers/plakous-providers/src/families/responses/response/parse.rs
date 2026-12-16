//! Parsers and validators for output items, content, annotations and provider errors.

use std::collections::BTreeSet;

use crate::families::responses::json_fields::{optional, required, required_value};
use crate::families::responses::{
    optional_provider_label, required_provider_label, required_string,
};
use serde_json::{Map, Value};

use super::{
    MAX_URL_CITATION_TITLE_BYTES, ResponsesAnnotation, ResponsesContentPart,
    ResponsesHostDecodeError, ResponsesIncompleteDetails, ResponsesOutputItem,
    ResponsesProviderError, ResponsesProviderErrorClass, ResponsesProviderErrorPolicy,
    ResponsesReasoningContentPart, ResponsesReasoningSummaryPart, ResponsesResponseLimits,
};

type Decode<T> = Result<T, ResponsesHostDecodeError>;

fn typed<'a>(value: &'a Value, field: &'static str) -> Decode<(&'a str, &'a Map<String, Value>)> {
    let object = value
        .as_object()
        .ok_or(ResponsesHostDecodeError::InvalidField(field))?;
    Ok((required_provider_label(object, "type")?, object))
}

// Arrays may be omitted, but an explicit null is not an empty array. Borrow
// the native parts to preserve unknown fields and avoid a second tree copy.
fn parts<T>(
    value: Option<&Value>,
    field: &'static str,
    parse: impl Fn(&Value) -> Decode<T>,
) -> Decode<Vec<T>> {
    let Some(value) = value else {
        return Ok(Vec::new());
    };
    value
        .as_array()
        .ok_or(ResponsesHostDecodeError::InvalidField(field))?
        .iter()
        .map(parse)
        .collect()
}

pub(in crate::families::responses) fn parse_output_item(
    value: &Value,
) -> Decode<ResponsesOutputItem> {
    let (kind, fields) = typed(value, "output item")?;
    let label = |key| required_provider_label(fields, key).map(str::to_owned);
    let nullable = |key| optional_provider_label(fields, key).map(|v| v.map(str::to_owned));
    Ok(match kind {
        "message" => ResponsesOutputItem::Message {
            content: parts(
                Some(required_value(fields, "content")?),
                "content",
                parse_content_part,
            )?,
            id: nullable("id")?,
            status: nullable("status")?,
            role: label("role")?,
            native: value.clone(),
        },
        "reasoning" => ResponsesOutputItem::Reasoning {
            summary: parts(fields.get("summary"), "summary", |part| {
                let (kind, fields) = typed(part, "reasoning summary part")?;
                Ok(if kind == "summary_text" {
                    ResponsesReasoningSummaryPart::SummaryText(required(fields, "text")?)
                } else {
                    ResponsesReasoningSummaryPart::Opaque {
                        kind: kind.to_owned(),
                        native: part.clone(),
                    }
                })
            })?,
            content: parts(fields.get("content"), "reasoning content", |part| {
                let (kind, fields) = typed(part, "reasoning content part")?;
                if kind != "reasoning_text" {
                    return Err(ResponsesHostDecodeError::InvalidField(
                        "reasoning content part",
                    ));
                }
                Ok(ResponsesReasoningContentPart::ReasoningText(required(
                    fields, "text",
                )?))
            })?,
            id: nullable("id")?,
            status: nullable("status")?,
            encrypted_content: optional(fields, "encrypted_content")?,
            native: value.clone(),
        },
        "function_call" => ResponsesOutputItem::FunctionCall {
            id: nullable("id")?,
            status: nullable("status")?,
            call_id: label("call_id")?,
            name: label("name")?,
            arguments: required(fields, "arguments")?,
            native: value.clone(),
        },
        "custom_tool_call" => ResponsesOutputItem::CustomToolCall {
            id: nullable("id")?,
            status: nullable("status")?,
            call_id: label("call_id")?,
            name: label("name")?,
            input: required(fields, "input")?,
            native: value.clone(),
        },
        "compaction" => ResponsesOutputItem::Compaction {
            encrypted_content: required(fields, "encrypted_content")?,
            id: nullable("id")?,
            native: value.clone(),
        },
        _ => {
            required_provider_label(fields, "id")?;
            if matches!(kind, "program" | "program_output") {
                required_provider_label(fields, "call_id")?;
                if kind == "program" {
                    required_string(fields, "code")?;
                    required_string(fields, "fingerprint")?;
                } else {
                    required_string(fields, "result")?;
                    if !matches!(
                        required_provider_label(fields, "status")?,
                        "in_progress" | "completed" | "incomplete"
                    ) {
                        return Err(ResponsesHostDecodeError::InvalidField(
                            "program_output status",
                        ));
                    }
                }
            }
            ResponsesOutputItem::Opaque {
                kind: kind.to_owned(),
                native: value.clone(),
            }
        }
    })
}

fn parse_content_part(value: &Value) -> Decode<ResponsesContentPart> {
    let (kind, fields) = typed(value, "message content part")?;
    Ok(match kind {
        "output_text" => ResponsesContentPart::OutputText {
            text: required(fields, "text")?,
            annotations: parts(fields.get("annotations"), "annotations", parse_annotation)?,
        },
        "refusal" => ResponsesContentPart::Refusal {
            refusal: required(fields, "refusal")?,
        },
        _ => ResponsesContentPart::Opaque {
            kind: kind.to_owned(),
            native: value.clone(),
        },
    })
}

pub(in crate::families::responses) fn parse_annotation(
    value: &Value,
) -> Decode<ResponsesAnnotation> {
    let (kind, fields) = typed(value, "annotation")?;
    if kind != "url_citation" {
        return Ok(ResponsesAnnotation::Opaque {
            kind: kind.to_owned(),
            native: value.clone(),
        });
    }
    let start_index = required(fields, "start_index")?;
    let end_index = required(fields, "end_index")?;
    if start_index > end_index {
        return Err(ResponsesHostDecodeError::InvalidField("citation range"));
    }
    let url = required_string(fields, "url")?;
    let title = required_string(fields, "title")?;
    if url.is_empty() || title.is_empty() || title.len() > MAX_URL_CITATION_TITLE_BYTES {
        return Err(ResponsesHostDecodeError::InvalidField("citation"));
    }
    Ok(ResponsesAnnotation::UrlCitation {
        start_index,
        end_index,
        url: url.to_owned(),
        title: title.to_owned(),
        native: value.clone(),
    })
}

/// Returns the provider item status when present.
#[must_use]
pub(in crate::families::responses) fn output_item_status(
    item: &ResponsesOutputItem,
) -> Option<&str> {
    match item {
        ResponsesOutputItem::Message { status, .. }
        | ResponsesOutputItem::Reasoning { status, .. }
        | ResponsesOutputItem::FunctionCall { status, .. }
        | ResponsesOutputItem::CustomToolCall { status, .. } => status.as_deref(),
        ResponsesOutputItem::Opaque { native, .. }
        | ResponsesOutputItem::Compaction { native, .. } => {
            native.get("status").and_then(Value::as_str)
        }
    }
}

/// Validates assistant roles and unique item/call identities.
///
/// # Errors
///
/// Returns `ResponsesHostDecodeError` when roles or correlation IDs are inconsistent.
pub(in crate::families::responses) fn validate_output_identity_roles(
    output: &[ResponsesOutputItem],
) -> Result<(), ResponsesHostDecodeError> {
    let mut item_ids = BTreeSet::new();
    let mut remote_call_ids = BTreeSet::new();
    for item in output {
        let item_id = match item {
            ResponsesOutputItem::Message { id, role, .. } => {
                if role != "assistant" {
                    return Err(ResponsesHostDecodeError::invalid_field("output role"));
                }
                id.as_deref()
            }
            ResponsesOutputItem::Reasoning { id, .. }
            | ResponsesOutputItem::Compaction { id, .. } => id.as_deref(),
            ResponsesOutputItem::FunctionCall { id, call_id, .. }
            | ResponsesOutputItem::CustomToolCall { id, call_id, .. } => {
                if !remote_call_ids.insert(call_id.as_str()) {
                    return Err(ResponsesHostDecodeError::invalid_field("function call_id"));
                }
                validate_program_caller(item.native())?;
                id.as_deref()
            }
            ResponsesOutputItem::Opaque { kind, native } => {
                if kind == "program" {
                    let _call_id =
                        native
                            .get("call_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ResponsesHostDecodeError::missing_field("program call_id")
                            })?;
                } else if kind == "program_output" {
                    let _call_id =
                        native
                            .get("call_id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ResponsesHostDecodeError::missing_field("program_output call_id")
                            })?;
                }
                native.get("id").and_then(Value::as_str)
            }
        };
        if item_id.is_some_and(|item_id| !item_ids.insert(item_id)) {
            return Err(ResponsesHostDecodeError::invalid_field("output item id"));
        }
    }
    Ok(())
}

fn validate_program_caller(native: &Value) -> Result<(), ResponsesHostDecodeError> {
    let Some(caller) = native.get("caller") else {
        return Ok(());
    };
    if caller.is_null() {
        return Ok(());
    }
    let object = caller
        .as_object()
        .ok_or_else(|| ResponsesHostDecodeError::invalid_field("tool caller"))?;
    if object.len() == 1 && object.get("type").and_then(Value::as_str) == Some("direct") {
        return Ok(());
    }
    if object.len() != 2 || object.get("type").and_then(Value::as_str) != Some("program") {
        return Err(ResponsesHostDecodeError::invalid_field("tool caller"));
    }
    let _caller_id = object
        .get("caller_id")
        .and_then(Value::as_str)
        .filter(|caller_id| !caller_id.is_empty())
        .ok_or_else(|| ResponsesHostDecodeError::missing_field("tool caller_id"))?;
    Ok(())
}

/// Parses a bounded provider error using one exact classification allowlist.
///
/// # Errors
///
/// Fails closed for malformed labels or an over-limit payload.
pub fn parse_provider_error_with_policy(
    value: &Value,
    limits: ResponsesResponseLimits,
    policy: ResponsesProviderErrorPolicy,
) -> Result<ResponsesProviderError, ResponsesHostDecodeError> {
    parse_provider_error_with_canonical_type(value, limits, policy, None)
}

/// Selects the object to parse from a provider HTTP error body.
///
/// OpenAI-compatible bodies nest `{ "error": { ... } }`. SuperGrok/xAI uses
/// a top-level `{ "code": "...", "error": "<string>" }`. A string `error`
/// field is the operator message, not a nested object.
pub(in crate::families::responses) fn provider_error_object(value: &Value) -> &Value {
    match value.get("error") {
        Some(nested @ Value::Object(_)) => nested,
        _ => value,
    }
}

pub(in crate::families::responses) fn parse_provider_error_with_canonical_type(
    value: &Value,
    limits: ResponsesResponseLimits,
    policy: ResponsesProviderErrorPolicy,
    canonical_error_type: Option<&str>,
) -> Result<ResponsesProviderError, ResponsesHostDecodeError> {
    if encoded_len(value) > limits.max_unknown_bytes() {
        return Err(ResponsesHostDecodeError::ResourceLimit(
            "provider error bytes",
        ));
    }
    let object = value
        .as_object()
        .ok_or(ResponsesHostDecodeError::InvalidField("error"))?;
    let payment_required = policy == ResponsesProviderErrorPolicy::OpenRouter
        && object.get("code").and_then(Value::as_u64) == Some(402);
    let code = if payment_required {
        None
    } else {
        optional_provider_label(object, "code")?.map(str::to_owned)
    };
    let native_kind = optional_provider_label(object, "type")?
        .or(optional_provider_label(object, "kind")?)
        .map(str::to_owned);
    let native_usage_limit = native_kind
        .as_deref()
        .is_some_and(crate::exchange::attempt::terminal_usage_error);
    let kind = canonical_error_type.map(str::to_owned).or(native_kind);
    let class = if payment_required
        || code
            .as_deref()
            .is_some_and(crate::exchange::attempt::terminal_usage_error)
        || kind
            .as_deref()
            .is_some_and(crate::exchange::attempt::terminal_usage_error)
        || native_usage_limit
    {
        ResponsesProviderErrorClass::Quota
    } else {
        match policy {
            ResponsesProviderErrorPolicy::OpenAiCompatible => {
                match code.as_deref().or(kind.as_deref()) {
                    Some("authentication_error" | "invalid_api_key" | "unauthorized") => {
                        ResponsesProviderErrorClass::Authentication
                    }
                    Some("rate_limit_exceeded" | "rate_limit_error") => {
                        ResponsesProviderErrorClass::RateLimited
                    }
                    Some("server_error" | "internal_error" | "server_is_overloaded") => {
                        ResponsesProviderErrorClass::Server
                    }
                    _ => ResponsesProviderErrorClass::Unknown,
                }
            }
            ResponsesProviderErrorPolicy::OpenRouter => match canonical_error_type {
                Some("authentication" | "permission_denied") => {
                    ResponsesProviderErrorClass::Authentication
                }
                Some("rate_limit_exceeded") => ResponsesProviderErrorClass::RateLimited,
                Some("provider_overloaded" | "provider_unavailable" | "timeout" | "server") => {
                    ResponsesProviderErrorClass::Server
                }
                Some(_) => ResponsesProviderErrorClass::Unknown,
                None => match code.as_deref().or(kind.as_deref()) {
                    Some("authentication_error" | "invalid_api_key" | "unauthorized") => {
                        ResponsesProviderErrorClass::Authentication
                    }
                    Some("rate_limit_exceeded" | "rate_limit_error") => {
                        ResponsesProviderErrorClass::RateLimited
                    }
                    Some("server_error" | "internal_error" | "server_is_overloaded") => {
                        ResponsesProviderErrorClass::Server
                    }
                    _ => ResponsesProviderErrorClass::Unknown,
                },
            },
            ResponsesProviderErrorPolicy::Grok if grok_version_gate_message(value) => {
                ResponsesProviderErrorClass::ClientVersion
            }
            ResponsesProviderErrorPolicy::Grok => match (kind.as_deref(), code.as_deref()) {
                // xAI's usage-guideline check answers HTTP 403 with exactly
                // this code and a refusal sentence before any generation;
                // credential failures carry `unauthenticated:*` codes.
                (_, Some("permission-denied")) => ResponsesProviderErrorClass::ContentRefusal,
                (Some("authentication_error"), _)
                | (_, Some("invalid_api_key" | "authentication_error")) => {
                    ResponsesProviderErrorClass::Authentication
                }
                (_, Some("rate_limit_exceeded")) | (Some("rate_limit_error"), _) => {
                    ResponsesProviderErrorClass::RateLimited
                }
                (_, Some("server_error")) | (Some("server_error"), _) => {
                    ResponsesProviderErrorClass::Server
                }
                _ => ResponsesProviderErrorClass::Unknown,
            },
        }
    };
    Ok(ResponsesProviderError {
        code,
        kind,
        request_id: None,
        class,
        native: value.clone(),
    })
}

fn grok_version_gate_message(value: &Value) -> bool {
    let Some(message) = value.get("error").and_then(Value::as_str) else {
        return false;
    };
    let Some(rest) = message.strip_prefix("Your Grok CLI version (") else {
        return false;
    };
    let Some((served, required)) = rest.split_once(") is outdated. Please update to version ")
    else {
        return false;
    };
    let Some(required) =
        required.strip_suffix(" or later via `grok update` or the installation documentation.")
    else {
        return false;
    };
    [served, required].iter().all(|version| {
        let parts: Vec<_> = version.split('.').collect();
        parts.len() == 3
            && parts
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    })
}

pub(super) fn parse_incomplete_details(
    value: &Value,
    limits: ResponsesResponseLimits,
) -> Result<ResponsesIncompleteDetails, ResponsesHostDecodeError> {
    if encoded_len(value) > limits.max_unknown_bytes() {
        return Err(ResponsesHostDecodeError::ResourceLimit(
            "incomplete detail bytes",
        ));
    }
    let object = value
        .as_object()
        .ok_or(ResponsesHostDecodeError::InvalidField("incomplete_details"))?;
    let reason = optional_provider_label(object, "reason")?.map(str::to_owned);
    Ok(ResponsesIncompleteDetails {
        reason,
        native: value.clone(),
    })
}

pub(in crate::families::responses) fn validate_bounded_unknown_item(
    item: &ResponsesOutputItem,
    limits: ResponsesResponseLimits,
) -> Result<(), ResponsesHostDecodeError> {
    match item {
        ResponsesOutputItem::Opaque { native, .. }
            if encoded_len(native) > limits.max_unknown_bytes() =>
        {
            Err(ResponsesHostDecodeError::ResourceLimit(
                "unknown output item bytes",
            ))
        }
        ResponsesOutputItem::Message { content, .. } => {
            for part in content {
                match part {
                    ResponsesContentPart::Opaque { native, .. }
                        if encoded_len(native) > limits.max_unknown_bytes() =>
                    {
                        return Err(ResponsesHostDecodeError::ResourceLimit(
                            "unknown content part bytes",
                        ));
                    }
                    ResponsesContentPart::OutputText { annotations, .. } => {
                        for annotation in annotations {
                            if matches!(annotation, ResponsesAnnotation::Opaque { native, .. } if encoded_len(native) > limits.max_unknown_bytes())
                            {
                                return Err(ResponsesHostDecodeError::ResourceLimit(
                                    "unknown annotation bytes",
                                ));
                            }
                        }
                    }
                    ResponsesContentPart::Refusal { .. } | ResponsesContentPart::Opaque { .. } => {}
                }
            }
            Ok(())
        }
        ResponsesOutputItem::Reasoning { summary, .. } => {
            for part in summary {
                if matches!(part, ResponsesReasoningSummaryPart::Opaque { native, .. } if encoded_len(native) > limits.max_unknown_bytes())
                {
                    return Err(ResponsesHostDecodeError::ResourceLimit(
                        "unknown reasoning part bytes",
                    ));
                }
            }
            Ok(())
        }
        ResponsesOutputItem::FunctionCall { .. }
        | ResponsesOutputItem::CustomToolCall { .. }
        | ResponsesOutputItem::Opaque { .. }
        | ResponsesOutputItem::Compaction { .. } => Ok(()),
    }
}

pub(super) fn encoded_len(value: &Value) -> usize {
    value.to_string().len()
}
