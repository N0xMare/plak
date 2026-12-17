//! Codex Responses over a catalog-admitted OAuth login.
#[cfg(feature = "openai-native-auth")]
mod login;
mod usage;
#[cfg(feature = "openai-native-auth")]
pub use login::*;
#[cfg(feature = "openai-native-auth")]
mod resolver;
#[cfg(feature = "openai-native-auth")]
pub use resolver::*;
#[cfg(feature = "openai-native-auth")]
mod error;
use super::openai_api::{OPENAI_API, usage_error};
pub use super::openai_api::{OpenAiImages as CodexImages, OpenAiRetrieval as CodexRetrieval};
pub use super::openai_support::CODEX_HOSTED_RETRIEVAL;
use crate::codec::{LowerError, responses::compat};
use crate::registry::{
    AuthSpec, Compat, HeaderList, Instructions, RecordSpec, RequestCx, ResponsesCompat, RouteHooks,
    RouteSpec,
    pins::{PinQuery, UpstreamPin, pin},
};
pub use crate::seam::RouteModel as OpenAiLanguageModel;
#[cfg(feature = "openai-native-auth")]
pub use error::*;
#[cfg(feature = "openai-native-auth")]
use thiserror::Error;
pub use usage::decode_codex_subscription_usage;

pub const OPENAI_CHATGPT_ORIGIN: &str = "https://chatgpt.com/";
pub const OPENAI_CODEX_RESPONSES_PROTOCOL_ID: &str = "openai.codex.responses";
pub const OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID: &str = "openai.codex_subscription";
pub const OPENAI_CODEX_RESPONSES_PATH: &str = "/backend-api/codex/responses";
pub const OPENAI_CODEX_REFERENCE_CLIENT_VERSION: &str = "0.177.3";
pub const OPENAI_CODEX_COMPATIBILITY_PROFILE_ID: &str = "openai.codex.compat.2026-07-31.r1";
pub const OPENAI_CODEX_SOURCE_REVISION: &str = "c4f2746c43a3ab87c2978657d7f2c274546e97fe";
pub const CODEX_IMAGE_MODEL: &str = "gpt-image-2";
pub const CODEX_IMAGE_GENERATIONS_PATH: &str = "/backend-api/codex/images/generations";
pub const CODEX_IMAGE_EDITS_PATH: &str = "/backend-api/codex/images/edits";
pub const CODEX_SEARCH_PATH: &str = "/backend-api/codex/alpha/search";
pub const CODEX_CREDENTIAL_HEADERS: &[&str] = &["authorization", "chatgpt-account-id"];
const fn post(path: &'static str) -> UpstreamPin {
    pin(
        OPENAI_CHATGPT_ORIGIN,
        "POST",
        path,
        PinQuery::None,
        CODEX_CREDENTIAL_HEADERS,
    )
}
pub const CODEX_UPSTREAM_PINS: &[UpstreamPin] = &[
    post(OPENAI_CODEX_RESPONSES_PATH).pooled(),
    pin(
        OPENAI_CHATGPT_ORIGIN,
        "GET",
        "/backend-api/codex/models",
        PinQuery::Keys(&["client_version"]),
        CODEX_CREDENTIAL_HEADERS,
    ),
    pin(
        OPENAI_CHATGPT_ORIGIN,
        "GET",
        usage::CODEX_SUBSCRIPTION_USAGE_PATH,
        PinQuery::None,
        CODEX_CREDENTIAL_HEADERS,
    ),
    post(CODEX_SEARCH_PATH),
    post(CODEX_IMAGE_GENERATIONS_PATH),
    post(CODEX_IMAGE_EDITS_PATH),
];
pub const CODEX_OAUTH: RouteSpec = RouteSpec {
    route: OPENAI_CODEX_SUBSCRIPTION_ROUTE_ID,
    protocol: OPENAI_CODEX_RESPONSES_PROTOCOL_ID,
    account_kind: "codex",
    api: OPENAI_API.api,
    origin: OPENAI_CHATGPT_ORIGIN,
    path: OPENAI_CODEX_RESPONSES_PATH,
    auth: AuthSpec::OAuth(&crate::oauth::codex::Codex),
    pins: CODEX_UPSTREAM_PINS,
    compat: Compat::Responses(compat::CODEX),
    hooks: RouteHooks {
        headers,
        classify_error: Some(|_, status, _, body| usage_error(status, body, true)),
        finalize_body: None,
        wrapped_overload: true,
        untyped_stream: true,
        input_tokens: Some(input_tokens),
    },
    record: RecordSpec {
        projection_revision: "responses-canonical-projection-v4",
        accounting_revision: "responses-exact-wire-accounting-v3",
        ..OPENAI_API.record
    },
    review_due_unix: 1_797_033_600 + 90 * 86400,
};
#[cfg(feature = "openai-native-auth")]
static LITE: RouteSpec = RouteSpec {
    compat: Compat::Responses(ResponsesCompat {
        instructions: Instructions::CodexLite,
        ..compat::CODEX
    }),
    ..CODEX_OAUTH
};

/// The reference client's complete-input count: ceil(bytes / 4), with each
/// encrypted reasoning or compaction item counted as Codex's
/// `estimate_reasoning_length` does, its base64-decoded length less 650.
fn input_tokens(body: &[u8]) -> Option<u64> {
    let mut bytes = u64::try_from(body.len()).ok()?;
    let value = serde_json::from_slice::<serde_json::Value>(body).ok();
    for item in value
        .iter()
        .filter_map(|value| value["input"].as_array())
        .flatten()
    {
        let (Some("compaction" | "reasoning"), Some(encrypted)) =
            (item["type"].as_str(), item["encrypted_content"].as_str())
        else {
            continue;
        };
        let encoded = u64::try_from(serde_json::to_vec(item).ok()?.len()).ok()?;
        let decoded = u64::try_from(encrypted.len()).ok()?.checked_mul(3)? / 4;
        bytes = bytes
            .checked_sub(encoded)?
            .checked_add(decoded.saturating_sub(650))?;
    }
    Some(bytes.div_ceil(4))
}

fn base_headers(headers: &mut HeaderList) -> Result<(), LowerError> {
    headers.push(&CODEX_OAUTH, "originator", "plak")?;
    headers.push(
        &CODEX_OAUTH,
        "user-agent",
        crate::transport::identity::client_identity().user_agent(),
    )
}
fn headers(cx: &RequestCx<'_>, headers: &mut HeaderList) -> Result<(), LowerError> {
    super::openai_api::stream_headers(cx.spec, headers)?;
    base_headers(headers)?;
    let invalid = || LowerError::invalid("invalid Codex session metadata");
    let body: serde_json::Value = serde_json::from_slice(cx.body).map_err(|_| invalid())?;
    let meta = &body["client_metadata"];
    if meta.get("x-codex-window-id").is_some() {
        for key in ["x-codex-window-id", "x-codex-turn-metadata"] {
            headers.push(cx.spec, key, meta[key].as_str().ok_or_else(invalid)?)?;
        }
    }
    if body["input"].as_array().is_some_and(|items| {
        items
            .iter()
            .any(|item| item["type"] == "compaction_trigger")
    }) {
        headers.push(cx.spec, "x-codex-beta-features", "remote_compaction_v2")?;
    }
    headers.push(
        cx.spec,
        "session-id",
        body["prompt_cache_key"].as_str().ok_or_else(invalid)?,
    )?;
    if matches!(
        cx.spec.compat,
        Compat::Responses(ResponsesCompat {
            instructions: Instructions::CodexLite,
            ..
        })
    ) {
        headers.push(cx.spec, "x-openai-internal-codex-responses-lite", "true")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    /// An encrypted item counts its base64-decoded length less 650, as Codex's
    /// `estimate_reasoning_length` does, never its ciphertext bytes.
    #[test]
    fn an_encrypted_item_counts_its_decoded_length() {
        let item = format!(
            r#"{{"encrypted_content":"{}","type":"reasoning"}}"#,
            "A".repeat(4000)
        );
        let body = format!(r#"{{"input":[{item},{{"role":"user","content":"hi"}}]}}"#);
        let expected = (body.len() - item.len() + 4000 * 3 / 4 - 650).div_ceil(4);
        assert_eq!(
            super::input_tokens(body.as_bytes()),
            u64::try_from(expected).ok()
        );
    }
}
