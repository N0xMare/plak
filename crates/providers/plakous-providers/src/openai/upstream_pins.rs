//! The exact upstream request shapes an OpenAI credential may be relayed to.
//! wasm32 names only the credential headers: the gateway enforces the pins.

#[cfg(not(target_arch = "wasm32"))]
use crate::auth::custody::{PinPath, PinQuery, UpstreamPin};

#[cfg(not(target_arch = "wasm32"))]
use crate::openai::config::{
    OPENAI_CHATGPT_ORIGIN, OPENAI_CODEX_MODELS_PATH, OPENAI_CODEX_RESPONSES_PATH,
    OPENAI_PLATFORM_ORIGIN, OPENAI_PLATFORM_RESPONSES_PATH,
};

/// The Platform key's credential header.
pub const OPENAI_API_CREDENTIAL_HEADERS: &[&str] = &["authorization"];
/// The Codex subscription's credential headers, in injection order.
pub const CODEX_CREDENTIAL_HEADERS: &[&str] = &["authorization", "chatgpt-account-id"];

#[cfg(not(target_arch = "wasm32"))]
const fn api(method: &'static str, path: &'static str, query: PinQuery) -> UpstreamPin {
    UpstreamPin {
        origin: OPENAI_PLATFORM_ORIGIN,
        method,
        path: PinPath::Exact(path),
        query,
        credential_headers: OPENAI_API_CREDENTIAL_HEADERS,
        pool_inference: false,
    }
}

#[cfg(not(target_arch = "wasm32"))]
const fn codex(method: &'static str, path: &'static str, query: PinQuery) -> UpstreamPin {
    UpstreamPin {
        origin: OPENAI_CHATGPT_ORIGIN,
        method,
        path: PinPath::Exact(path),
        query,
        credential_headers: CODEX_CREDENTIAL_HEADERS,
        pool_inference: false,
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Platform API-key rows: Responses, the model list and images.
pub const OPENAI_API_UPSTREAM_PINS: &[UpstreamPin] = &[
    api("POST", OPENAI_PLATFORM_RESPONSES_PATH, PinQuery::None).pooled(),
    api(
        "GET",
        crate::openai::api_models::OPENAI_MODELS_PATH,
        PinQuery::None,
    ),
    api(
        "POST",
        crate::openai::images::OPENAI_IMAGE_GENERATIONS_PATH,
        PinQuery::None,
    ),
    api(
        "POST",
        crate::openai::images::OPENAI_IMAGE_EDITS_PATH,
        PinQuery::None,
    ),
];

#[cfg(not(target_arch = "wasm32"))]
/// Codex subscription rows: Responses, the versioned catalog, usage, search
/// and images. Login, token, revoke, JWKS and userinfo are never relayed.
pub const CODEX_UPSTREAM_PINS: &[UpstreamPin] = &[
    codex("POST", OPENAI_CODEX_RESPONSES_PATH, PinQuery::None).pooled(),
    codex(
        "GET",
        OPENAI_CODEX_MODELS_PATH,
        PinQuery::Keys(&["client_version"]),
    ),
    codex(
        "GET",
        crate::openai::subscription_usage::CODEX_SUBSCRIPTION_USAGE_PATH,
        PinQuery::None,
    ),
    codex(
        "POST",
        crate::openai::codex_search::CODEX_SEARCH_PATH,
        PinQuery::None,
    ),
    codex(
        "POST",
        crate::openai::images::CODEX_IMAGE_GENERATIONS_PATH,
        PinQuery::None,
    ),
    codex(
        "POST",
        crate::openai::images::CODEX_IMAGE_EDITS_PATH,
        PinQuery::None,
    ),
];

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use crate::auth::custody::pinned;

    use super::*;

    #[test]
    fn only_responses_pins_are_pooled() {
        for (pins, origin, path) in [
            (
                OPENAI_API_UPSTREAM_PINS,
                OPENAI_PLATFORM_ORIGIN,
                "/v1/responses",
            ),
            (
                CODEX_UPSTREAM_PINS,
                OPENAI_CHATGPT_ORIGIN,
                "/backend-api/codex/responses",
            ),
        ] {
            assert_eq!(
                pins.iter()
                    .filter(|pin| pin.pool_inference)
                    .collect::<Vec<_>>(),
                [pinned(pins, "POST", origin.trim_end_matches('/'), path).unwrap()],
            );
        }
    }

    #[test]
    fn the_send_sites_match_their_rows_and_nothing_else_does() {
        let platform = OPENAI_PLATFORM_ORIGIN.trim_end_matches('/');
        let chatgpt = OPENAI_CHATGPT_ORIGIN.trim_end_matches('/');
        assert!(pinned(OPENAI_API_UPSTREAM_PINS, "POST", platform, "/v1/responses").is_some());
        let catalog = format!(
            "{OPENAI_CODEX_MODELS_PATH}?client_version={}",
            crate::openai::OPENAI_CODEX_REFERENCE_CLIENT_VERSION
        );
        let row = pinned(CODEX_UPSTREAM_PINS, "GET", chatgpt, &catalog).unwrap();
        assert_eq!(row.credential_headers, CODEX_CREDENTIAL_HEADERS);
        assert!(
            pinned(
                CODEX_UPSTREAM_PINS,
                "POST",
                chatgpt,
                "/backend-api/codex/responses"
            )
            .is_some()
        );
        for (origin, path) in [
            ("https://auth.openai.com", "/oauth/token"),
            ("https://auth.openai.com", "/.well-known/jwks.json"),
            ("https://auth.openai.com", "/api/accounts/oauth/userinfo"),
            (
                "https://auth.openai.com",
                "/api/accounts/deviceauth/usercode",
            ),
            (platform, "/backend-api/codex/responses"),
            (chatgpt, "/v1/responses"),
        ] {
            assert!(
                pinned(OPENAI_API_UPSTREAM_PINS, "POST", chatgpt, path).is_none(),
                "{path}"
            );
            assert!(
                pinned(CODEX_UPSTREAM_PINS, "POST", origin, path).is_none(),
                "{path}"
            );
        }
    }
}
