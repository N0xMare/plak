//! Dialect defaults and the error shapes shared by HTTP and in-band refusals.

use plakous_model::{
    ModelErrorKind, ReasoningEffort, SafeDiagnostic, provider_rejection_is_context_overflow,
};
use serde_json::Value;

use crate::codec::{ProviderErrorFacts, is_error_code};
use crate::dispatch::errors::terminal_usage_error;
use crate::registry::{CacheKey, Instructions, ResponsesCompat, StrictField};

const ALL: &[ReasoningEffort] = &[
    ReasoningEffort::None,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
    ReasoningEffort::Max,
    ReasoningEffort::Ultra,
];

pub const OPENAI: ResponsesCompat = ResponsesCompat {
    service_tiers: &[],
    max_output_tokens: true,
    function_strict: StrictField::False,
    custom_tools: true,
    tool_choice_always: true,
    stored_continuation: false,
    store_field: true,
    prompt_cache: CacheKey::Affinity,
    structured_output: true,
    tool_result_images: true,
    parallel_tool_calls_field: true,
    reasoning_efforts: ALL,
    reasoning_summary: Some("auto"),
    reasoning_include: Some("reasoning.encrypted_content"),
    reasoning_include_always: false,
    drop_unreplayable_reasoning: false,
    instructions: Instructions::TopLevel,
    request_id: true,
};

pub const STORE_RESPONSES: ResponsesCompat = ResponsesCompat {
    stored_continuation: true,
    reasoning_include: None,
    ..OPENAI
};

pub const CODEX: ResponsesCompat = ResponsesCompat {
    service_tiers: &["priority", "ultrafast"],
    max_output_tokens: false,
    reasoning_include_always: true,
    instructions: Instructions::CodexDeveloper,
    ..OPENAI
};

pub const XAI: ResponsesCompat = ResponsesCompat {
    function_strict: StrictField::Omit,
    custom_tools: false,
    tool_choice_always: false,
    prompt_cache: CacheKey::None,
    structured_output: false,
    reasoning_efforts: &[
        ReasoningEffort::None,
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
    ],
    reasoning_summary: None,
    ..OPENAI
};

pub const SUPERGROK: ResponsesCompat = ResponsesCompat {
    parallel_tool_calls_field: false,
    instructions: Instructions::InputSystemFirst,
    reasoning_efforts: ALL,
    reasoning_summary: Some("concise"),
    reasoning_include_always: true,
    ..XAI
};

pub const OPENROUTER: ResponsesCompat = ResponsesCompat {
    function_strict: StrictField::Null,
    prompt_cache: CacheKey::GatewaySession,
    reasoning_efforts: &[
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
    ],
    reasoning_include: None,
    drop_unreplayable_reasoning: true,
    parallel_tool_calls_field: false,
    request_id: false,
    ..XAI
};

pub(super) fn provider_error(status: u16, body: &[u8]) -> ProviderErrorFacts {
    serde_json::from_slice::<Value>(body).map_or_else(
        |_| ProviderErrorFacts::default(),
        |root| facts(status, &root),
    )
}

pub(super) fn facts(status: u16, root: &Value) -> ProviderErrorFacts {
    let error = root.get("error").filter(|e| e.is_object()).unwrap_or(root);
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| error.get("error").and_then(Value::as_str));
    let mut labels = ["code", "type", "kind"]
        .into_iter()
        .filter_map(|field| error.get(field)?.as_str())
        .filter(|s| is_error_code(s) && *s != "error" && *s != "ClientVersion");
    let code = if status == 426
        && root
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(version_gate)
    {
        Some("ClientVersion")
    } else if error.get("code").and_then(Value::as_u64) == Some(402) {
        Some("payment_required")
    } else {
        labels
            .clone()
            .find(|s| terminal_usage_error(s))
            .or_else(|| {
                labels.clone().find(|s| {
                    matches!(
                        *s,
                        "content_filter"
                            | "content_policy_violation"
                            | "cyber_policy"
                            | "cyber_safety_violation"
                    )
                })
            })
            .or_else(|| labels.next())
    };
    ProviderErrorFacts {
        code: code.map(str::to_owned),
        context_overflow: provider_rejection_is_context_overflow(code, message.unwrap_or_default()),
        message: message.map(SafeDiagnostic::new),
    }
}

fn version_gate(message: &str) -> bool {
    let Some((current, required)) = message
        .strip_prefix("Your Grok CLI version (")
        .and_then(|s| {
            s.strip_suffix(" or later via `grok update` or the installation documentation.")
        })
        .and_then(|s| s.split_once(") is outdated. Please update to version "))
    else {
        return false;
    };
    [current, required].iter().all(|v| {
        v.split('.').count() == 3
            && v.split('.')
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// The replay rule of a typed terminal error: a server or internal error
/// is replayed only before answer output.
pub(super) fn in_band_class(facts: &ProviderErrorFacts) -> Option<crate::codec::InBand> {
    use crate::codec::InBand;
    match (facts.code.as_deref(), error_kind(facts)) {
        (Some("server_error" | "internal_error"), _) => Some(InBand::ServerError),
        (_, ModelErrorKind::Unavailable | ModelErrorKind::RateLimited) => Some(InBand::Overloaded),
        _ => None,
    }
}

pub(super) fn error_kind(facts: &ProviderErrorFacts) -> ModelErrorKind {
    match facts.code.as_deref().unwrap_or_default() {
        code if terminal_usage_error(code) => ModelErrorKind::QuotaExceeded,
        "authentication_error" | "invalid_api_key" | "authentication" | "unauthorized" => {
            ModelErrorKind::Authentication
        }
        "permission-denied"
        | "content_policy_violation"
        | "content_filter"
        | "cyber_safety_violation"
        | "cyber_policy" => ModelErrorKind::Policy,
        "permission_denied" => ModelErrorKind::Authorization,
        "rate_limit_exceeded" | "rate_limit_error" => ModelErrorKind::RateLimited,
        "server_error"
        | "internal_error"
        | "server_is_overloaded"
        | "provider_overloaded"
        | "provider_unavailable"
        | "timeout"
        | "server" => ModelErrorKind::Unavailable,
        _ if facts.context_overflow => ModelErrorKind::ContextLimit,
        _ => ModelErrorKind::Protocol,
    }
}
