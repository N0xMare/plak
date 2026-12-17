//! The three Messages dialects and the additive stream fields each admits.
//!
//! A dialect is grammar, not a route: Anthropic's base Messages, the Claude
//! Code envelope (context management, input transformations, thinking token
//! estimates) and `OpenRouter`'s gateway additions (routing, usage cost,
//! interleaved blocks, unsigned thinking, a `[DONE]` trailer).

use plakous_model::{PromptCacheDiagnosis, PromptCacheMissReason};
use serde_json::{Map, Value};

use crate::codec::DecodeError;
use crate::registry::MessagesCompat;

/// The wire identity key holding the Claude account UUID.
pub(super) const ACCOUNT_UUID_IDENTITY: &str = "claude_account_uuid";
/// The wire identity key holding the Claude Code device id.
pub(super) const DEVICE_ID_IDENTITY: &str = "claude_device_id";

/// A Messages dialect.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Dialect {
    /// Anthropic's Messages API.
    Anthropic,
    /// The Claude Code envelope over a Claude subscription.
    ClaudeOAuth,
    /// `OpenRouter` Messages.
    OpenRouter,
}

impl Dialect {
    /// The dialect of a route: its persisted protocol names the `OpenRouter`
    /// gateway, and the Claude Code costume is the only one that attributes
    /// requests to an account in `metadata.user_id`.
    pub(crate) fn of(protocol: &str, compat: &MessagesCompat) -> Self {
        if protocol.starts_with("openrouter.") {
            Self::OpenRouter
        } else if compat.metadata_user_id {
            Self::ClaudeOAuth
        } else {
            Self::Anthropic
        }
    }

    /// The API version replay envelopes record.
    pub(crate) const fn api_version(self) -> &'static str {
        match self {
            Self::Anthropic | Self::ClaudeOAuth => "2023-06-01",
            Self::OpenRouter => "openrouter-messages-v1",
        }
    }
}

fn invalid(message: &str) -> DecodeError {
    DecodeError::invalid_event(message)
}

pub(super) fn unsupported(message: &str) -> DecodeError {
    DecodeError::from(plakous_model::ModelError::new(
        plakous_model::ModelErrorKind::UnsupportedCapability,
        message,
    ))
}

/// Strips the dialect's admitted `message_start.message` additions and
/// returns its advisory cache diagnosis.
pub(super) fn message_start(
    dialect: Dialect,
    message: &mut Map<String, Value>,
) -> Result<Option<PromptCacheDiagnosis>, DecodeError> {
    match dialect {
        Dialect::Anthropic => {
            reject_claude_fields(message)?;
            Ok(message
                .remove("diagnostics")
                .and_then(|value| diagnosis(&value)))
        }
        Dialect::ClaudeOAuth => {
            if let Some(context) = message.remove("context_management") {
                context_management(&context)?;
            }
            let diagnosis = message
                .remove("diagnostics")
                .and_then(|value| diagnosis(&value));
            if let Some(transformations) = message.remove("input_transformations") {
                input_transformations(&transformations)?;
            }
            Ok(diagnosis)
        }
        Dialect::OpenRouter => {
            reject_claude_fields(message)?;
            if message.contains_key("diagnostics") {
                return Err(invalid(
                    "Messages cache diagnostics are not admitted on this route",
                ));
            }
            if let Some(provider) = message.remove("provider")
                && !provider
                    .as_str()
                    .is_some_and(|value| !value.is_empty() && value.len() <= 256)
            {
                return Err(invalid(
                    "OpenRouter message_start provider was not a bounded string",
                ));
            }
            if let Some(container) = message.remove("container")
                && !container.is_null()
            {
                return Err(unsupported(
                    "OpenRouter message_start non-null context container is not admitted",
                ));
            }
            let usage = message
                .get_mut("usage")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid("OpenRouter message_start omitted usage"))?;
            openrouter_usage(usage)?;
            Ok(None)
        }
    }
}

/// Strips the dialect's admitted `message_delta` additions.
pub(super) fn message_delta(
    dialect: Dialect,
    event: &mut Map<String, Value>,
) -> Result<(), DecodeError> {
    let context = event.remove("context_management");
    match dialect {
        Dialect::Anthropic if context.is_some() => Err(invalid(
            "Claude OAuth context management is not admitted on this route",
        )),
        Dialect::Anthropic => Ok(()),
        Dialect::ClaudeOAuth => context.map_or(Ok(()), |context| context_management(&context)),
        Dialect::OpenRouter => {
            if context.is_some_and(|context| !context.is_null()) {
                return Err(unsupported(
                    "OpenRouter non-null context_management is not admitted",
                ));
            }
            let usage = event
                .get_mut("usage")
                .and_then(Value::as_object_mut)
                .ok_or_else(|| invalid("OpenRouter message_delta omitted usage"))?;
            openrouter_usage(usage)
        }
    }
}

/// Strips Claude Code's `estimated_tokens` from a thinking delta.
pub(super) fn thinking_delta(
    dialect: Dialect,
    delta: &mut Map<String, Value>,
) -> Result<(), DecodeError> {
    if dialect == Dialect::ClaudeOAuth
        && let Some(estimate) = delta.remove("estimated_tokens")
        && !estimate.is_null()
        && estimate.as_u64().is_none()
    {
        return Err(invalid(
            "Claude OAuth thinking token estimate had an unsupported shape",
        ));
    }
    Ok(())
}

fn reject_claude_fields(message: &Map<String, Value>) -> Result<(), DecodeError> {
    if message.contains_key("context_management") || message.contains_key("input_transformations") {
        return Err(invalid(
            "Claude OAuth context or input transformations are not admitted on this route",
        ));
    }
    Ok(())
}

/// Advisory cache telemetry: a malformed value records nothing and never
/// fails the turn. Only `type` and `cache_missed_input_tokens` are read.
fn diagnosis(diagnostics: &Value) -> Option<PromptCacheDiagnosis> {
    let reason = diagnostics.get("cache_miss_reason")?.as_object()?;
    let missed_input_tokens = match reason.get("cache_missed_input_tokens") {
        None => None,
        Some(value) => Some(value.as_u64()?),
    };
    let reason = match reason.get("type")?.as_str()? {
        "model_changed" => PromptCacheMissReason::ModelChanged,
        "system_changed" => PromptCacheMissReason::SystemChanged,
        "tools_changed" => PromptCacheMissReason::ToolsChanged,
        "messages_changed" => PromptCacheMissReason::MessagesChanged,
        "previous_message_not_found" => PromptCacheMissReason::PreviousMessageNotFound,
        "unavailable" => PromptCacheMissReason::Unavailable,
        _ => PromptCacheMissReason::Other,
    };
    Some(PromptCacheDiagnosis {
        reason,
        missed_input_tokens,
    })
}

/// Applied edits describe provider-local input processing for this call;
/// they grant no replay or recovery authority, so only their shape is bounded.
fn context_management(value: &Value) -> Result<(), DecodeError> {
    if value.is_null() {
        return Ok(());
    }
    let edits = value
        .as_object()
        .filter(|object| object.len() == 1)
        .and_then(|object| object.get("applied_edits"))
        .and_then(Value::as_array)
        .ok_or_else(|| invalid("Claude OAuth context_management had an unsupported shape"))?;
    let bounded = edits.len() <= 64
        && edits.iter().all(|edit| {
            edit.is_object() && serde_json::to_vec(edit).is_ok_and(|bytes| bytes.len() <= 16 * 1024)
        });
    if bounded {
        Ok(())
    } else {
        Err(invalid(
            "Claude OAuth context_management applied edits were not bounded",
        ))
    }
}

/// The pinned client keeps its signed thinking after this notice; it is not
/// authority for history surgery, so only its exact shape is admitted.
fn input_transformations(value: &Value) -> Result<(), DecodeError> {
    let index = |value: &str| {
        !value.is_empty() && value.len() <= 6 && value.bytes().all(|byte| byte.is_ascii_digit())
    };
    let valid = value.as_array().is_some_and(|items| {
        items.iter().all(|item| {
            item.as_object().is_some_and(|object| {
                object.len() == 3
                    && object.get("type").and_then(Value::as_str) == Some("thinking_dropped")
                    && object.get("reason").and_then(Value::as_str)
                        == Some("prefix_binding_mismatch")
                    && object
                        .get("path")
                        .and_then(Value::as_str)
                        .and_then(|path| path.strip_prefix("messages."))
                        .and_then(|path| path.split_once(".content."))
                        .is_some_and(|(message, block)| index(message) && index(block))
            })
        })
    });
    if valid {
        Ok(())
    } else {
        Err(invalid(
            "Claude OAuth input transformation had an unsupported shape",
        ))
    }
}

/// Drops `OpenRouter`'s null cache counters and checks its cost fields.
fn openrouter_usage(usage: &mut Map<String, Value>) -> Result<(), DecodeError> {
    for field in ["cache_creation_input_tokens", "cache_read_input_tokens"] {
        if usage.get(field).is_some_and(Value::is_null) {
            usage.remove(field);
        }
    }
    if usage.remove("cost").is_some_and(|cost| !cost.is_number()) {
        return Err(invalid("OpenRouter usage cost was not a number"));
    }
    if usage
        .remove("is_byok")
        .is_some_and(|byok| !byok.is_boolean())
    {
        return Err(invalid("OpenRouter usage is_byok was not a boolean"));
    }
    if let Some(details) = usage.remove("cost_details") {
        let costs = [
            "upstream_inference_cost",
            "upstream_inference_prompt_cost",
            "upstream_inference_completions_cost",
        ];
        let valid = details.as_object().is_some_and(|details| {
            details
                .iter()
                .all(|(name, value)| !costs.contains(&name.as_str()) || value.is_number())
        });
        if !valid {
            return Err(invalid(
                "OpenRouter usage cost_details had a non-numeric cost",
            ));
        }
    }
    Ok(())
}
/// The Messages flags both Anthropic rows start from.
pub const ANTHROPIC: MessagesCompat = MessagesCompat {
    prompt_cache: true,
    top_level_prompt_cache: false,
    prompt_cache_ttl: Some("1h"),
    omit_disabled_thinking: false,
    strict_thinking_replay: true,
    thinking_display: None,
    system_prefixes: &[],
    metadata_user_id: false,
    context_management: false,
    diagnostics: false,
    output_cap_from_model_default: false,
};
