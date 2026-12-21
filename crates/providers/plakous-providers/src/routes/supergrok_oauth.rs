//! The `SuperGrok` OAuth route: Responses at `https://cli-chat-proxy.grok.com`
//! with the Grok Build client headers. A 426 naming the Grok CLI version is
//! a proven version gate and is never retried.

#[cfg(feature = "xai-native-auth")]
mod error;
#[cfg(feature = "xai-native-auth")]
mod login;
#[cfg(feature = "xai-native-auth")]
mod resolver;
pub mod usage;

#[cfg(feature = "xai-native-auth")]
pub use error::XaiNativeAuthError;
#[cfg(feature = "xai-native-auth")]
pub use login::*;
#[cfg(feature = "xai-native-auth")]
pub use resolver::*;

use plakous_model::{ModelError, ReasoningEffort};

use crate::auth::CompatibilityDrift;
use crate::codec::LowerError;
use crate::registry::pins::{PinQuery, UpstreamPin, pin};
use crate::registry::{
    Api, AuthSpec, Compat, HeaderList, RecordSpec, RequestCx, RouteHooks, RouteSpec,
};
use crate::transport::Headers;

pub use super::xai_api::{
    IMAGE_EDITS_PATH, IMAGE_GENERATIONS_PATH, WIRE_DOMAIN, XaiImages, XaiRetrieval,
};
pub use usage::decode_grok_subscription_usage;

/// The persisted route id.
pub const ROUTE: &str = "xai.grok_subscription";
/// The persisted protocol id.
pub const PROTOCOL: &str = "xai.responses.grok-subscription.2026-07";
/// The exact origin every request of this credential reaches.
pub const ORIGIN: &str = "https://cli-chat-proxy.grok.com";
/// The inference path.
pub const RESPONSES_PATH: &str = "/v1/responses";
/// The authenticated catalog path.
pub const MODELS_PATH: &str = "/v1/models";
/// Every credential header, in injection order: the bearer and the account
/// subject the catalog and billing reads carry.
pub const CREDENTIAL_HEADERS: &[&str] = &["authorization", "x-userid"];
/// Version gate captured on Grok Build 1.0.116 (d45bc0d81417) Responses
/// requests. Plakous keeps its own user agent and client identifier.
pub const REFERENCE_CLIENT_VERSION: &str = "1.0.116";
/// The reviewed lowering revision, with images inside tool results.
pub const ADAPTER_REVISION: &str = "plakous-xai-responses-adapter-v10-tool-images";
/// The canonical projection revision.
pub const PROJECTION_REVISION: &str = "responses-canonical-grok-v3";
/// The wire accounting revision.
pub const ACCOUNTING_REVISION: &str = "responses-wire-accounting-v4";

/// The compatibility profile a login is accepted and stored under.
pub const XAI_GROK_COMPATIBILITY_PROFILE: &str = "xai.grok.compat.2026-07-31.r1";
/// The Grok Build source revision reviewed for the login and its headers.
pub const XAI_GROK_BUILD_SOURCE_REVISION: &str = "afbc0fb710320c7add294c2106d447ecc3e3af2e";
/// The public-client source revision reviewed for the OAuth exchange.
pub const XAI_GROK_OPENCODE_SOURCE_REVISION: &str = "19231fce4b70aa5f7894a0a0eb20ff29bd417db5";
/// When the compatibility profile was reviewed (00:00Z).
pub const REVIEWED_UNIX: u64 = 1_797_811_200;
/// [`ADAPTER_REVISION`] under its facade name.
pub const XAI_RESPONSES_ADAPTER_REVISION: &str = ADAPTER_REVISION;
/// [`ORIGIN`] under its facade name.
pub const SUPERGROK_RESPONSES_ORIGIN: &str = ORIGIN;
/// [`RESPONSES_PATH`] under its facade name.
pub const SUPERGROK_RESPONSES_PATH: &str = RESPONSES_PATH;
/// [`REFERENCE_CLIENT_VERSION`] under its facade name.
pub const SUPERGROK_REFERENCE_CLIENT_VERSION: &str = REFERENCE_CLIENT_VERSION;
/// Tool results may carry images.
pub const SUPERGROK_ALLOW_TOOL_RESULT_IMAGES: bool = true;

/// The adapter revision of either tool-image admission.
#[must_use]
pub const fn supergrok_tool_image_adapter_revision(allowed: bool) -> &'static str {
    if allowed {
        ADAPTER_REVISION
    } else {
        "plakous-xai-responses-adapter-v10-text-tool-results"
    }
}

/// The route's persisted protocol and route ids.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SuperGrokResponsesDialect;
/// The route id half of [`SuperGrokResponsesDialect`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct XaiGrokSubscriptionRoute;

impl SuperGrokResponsesDialect {
    /// The persisted protocol id.
    #[must_use]
    pub const fn protocol_id(self) -> &'static str {
        PROTOCOL
    }
    /// The route.
    #[must_use]
    pub const fn route(self) -> XaiGrokSubscriptionRoute {
        XaiGrokSubscriptionRoute
    }
}

impl XaiGrokSubscriptionRoute {
    /// The persisted route id.
    #[must_use]
    pub const fn route_id(self) -> &'static str {
        ROUTE
    }
}

/// The route's ids.
pub const SUPERGROK_RESPONSES_DIALECT: SuperGrokResponsesDialect = SuperGrokResponsesDialect;

/// The reviewed enrollment of exactly `model`; aliases never match.
pub(crate) fn enrollment(model: &str) -> Option<&'static crate::registry::models::SuperGrokRow> {
    use crate::registry::models::{ModelRow, ModelTable, bundled};
    match bundled().ok()?.row(ModelTable::SuperGrok, model)? {
        ModelRow::SuperGrok(row) => Some(row),
        _ => None,
    }
}

/// The enrolled model's per-response output ceiling, reasoning included.
#[must_use]
pub fn grok_max_output_tokens(model: &str) -> Option<u32> {
    enrollment(model).map(|row| row.max_tokens)
}

/// Every enrolled model id, in review order.
pub fn subscription_coding_model_ids() -> impl Iterator<Item = &'static str> {
    crate::registry::models::bundled()
        .into_iter()
        .flat_map(|tables| tables.rows(crate::registry::models::ModelTable::SuperGrok))
        .map(crate::registry::models::ModelRow::id)
}

/// Whether `model` is exactly an enrolled id.
#[must_use]
pub fn is_subscription_coding_model_id(model: &str) -> bool {
    enrollment(model).is_some()
}

/// The reviewed efforts of `model`; none outside the enrollment.
#[must_use]
pub fn subscription_model_reasoning_effort_options(model: &str) -> &'static [ReasoningEffort] {
    enrollment(model).map_or(&[], |row| &row.efforts)
}

/// The billing read the credential probe sends.
#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
#[must_use]
pub fn usage_probe() -> crate::auth::custody::ProbeRead {
    let mut headers = crate::transport::HeaderMap::new();
    for (name, value) in [
        ("x-xai-token-auth", "xai-grok-cli"),
        ("x-grok-client-version", REFERENCE_CLIENT_VERSION),
        ("x-grok-client-mode", "interactive"),
    ] {
        headers.insert(name, crate::transport::HeaderValue::from_static(value));
    }
    crate::auth::custody::ProbeRead::new(ORIGIN, usage::USAGE_PATH, headers)
}

const BEARER: &[&str] = &["authorization"];
/// Larger error bodies are not a version gate.
const MAX_ERROR_BODY_BYTES: usize = 256 * 1024;

/// Responses (pooled) and images with the bearer alone; the catalog and the
/// credits billing read with the subject as well. OAuth, JWKS and userinfo
/// are never relayed.
pub const UPSTREAM_PINS: &[UpstreamPin] = &[
    pin(ORIGIN, "POST", RESPONSES_PATH, PinQuery::None, BEARER).pooled(),
    pin(
        ORIGIN,
        "POST",
        IMAGE_GENERATIONS_PATH,
        PinQuery::None,
        BEARER,
    ),
    pin(ORIGIN, "POST", IMAGE_EDITS_PATH, PinQuery::None, BEARER),
    pin(
        ORIGIN,
        "GET",
        MODELS_PATH,
        PinQuery::None,
        CREDENTIAL_HEADERS,
    ),
    pin(
        ORIGIN,
        "GET",
        "/v1/billing",
        PinQuery::Exact("format=credits"),
        CREDENTIAL_HEADERS,
    ),
];

/// The Grok Build client headers every request carries, after the bearer.
/// The conversation id is the runtime's cache affinity, when one is set.
fn headers(cx: &RequestCx<'_>, list: &mut HeaderList) -> Result<(), LowerError> {
    list.push(cx.spec, "accept", "text/event-stream")?;
    list.push(cx.spec, "content-type", "application/json")?;
    list.credentials_here();
    let agent = crate::transport::identity::client_identity().user_agent();
    list.push(cx.spec, "user-agent", agent)?;
    list.push(cx.spec, "x-xai-token-auth", "xai-grok-cli")?;
    list.push(cx.spec, "x-authenticateresponse", "authenticate-response")?;
    list.push(cx.spec, "x-grok-client-version", REFERENCE_CLIENT_VERSION)?;
    list.push(cx.spec, "x-grok-client-identifier", "plakous")?;
    list.push(cx.spec, "x-grok-client-mode", "interactive")?;
    if let Some(affinity) = cx.context.cache_affinity() {
        list.push(cx.spec, "x-grok-conv-id", &affinity.identity().to_string())?;
    }
    Ok(())
}

/// The 426 that names the Grok CLI version: only a newer build can help.
/// A 403 usage-guideline refusal is a policy refusal, as on the xAI API.
fn classify_error(model: &str, status: u16, headers: &Headers, body: &[u8]) -> Option<ModelError> {
    if version_gate(status, body) {
        return Some(crate::dispatch::errors::compatibility_drift(
            &CompatibilityDrift::VersionGate,
            "Grok",
        ));
    }
    super::xai_api::refusal(model, status, headers, body)
}

/// Whether `status` and `body` are the proven client-version gate.
#[must_use]
pub fn version_gate(status: u16, body: &[u8]) -> bool {
    status == 426
        && body.len() <= MAX_ERROR_BODY_BYTES
        && crate::codec::for_api(Api::Responses).is_some_and(|codec| {
            codec.provider_error(status, body).code.as_deref() == Some("ClientVersion")
        })
}

/// The row.
pub static SPEC: RouteSpec = RouteSpec {
    route: ROUTE,
    protocol: PROTOCOL,
    account_kind: "grok",
    origin: ORIGIN,
    path: RESPONSES_PATH,
    auth: AuthSpec::OAuth(&crate::oauth::grok::Grok),
    pins: UPSTREAM_PINS,
    compat: Compat::Responses(crate::codec::responses::compat::SUPERGROK),
    hooks: RouteHooks {
        headers,
        finalize_body: None,
        classify_error: Some(classify_error),
        wrapped_overload: false,
        untyped_stream: false,
        input_tokens: None,
    },
    record: RecordSpec {
        family: "responses-family",
        lowering_revision: ADAPTER_REVISION,
        projection_revision: PROJECTION_REVISION,
        accounting_revision: ACCOUNTING_REVISION,
        wire_domain: WIRE_DOMAIN,
        output_field: "max_output_tokens",
        image_maximum: Some(plakous_model::CONSERVATIVE_IMAGE_MAX_TOKENS),
        missing_measurement: None,
    },
    review_due_unix: REVIEWED_UNIX + 90 * 86_400,
};

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;
    use crate::registry::pins::pinned;

    const GATE: &[u8] = br#"{"error":"Your Grok CLI version (1.0.0) is outdated. Please update to version 1.0.200 or later via `grok update` or the installation documentation."}"#;

    #[test]
    fn only_the_proven_426_is_the_version_gate_and_it_ends_the_call() {
        assert!(version_gate(426, GATE));
        assert!(!version_gate(400, GATE));
        assert!(!version_gate(426, br#"{"error":"Upgrade Required"}"#));
        assert!(!version_gate(
            426,
            br#"{"error":"Your Grok CLI version (1.0) is outdated. Please update to version 1.0.200 or later via `grok update` or the installation documentation."}"#
        ));
        assert!(SPEC.hooks.classify_error.is_some());
    }

    #[test]
    fn the_send_sites_match_their_rows_and_nothing_else_does() {
        let pooled: Vec<_> = UPSTREAM_PINS
            .iter()
            .filter(|pin| pin.pool_inference)
            .collect();
        assert_eq!(
            pooled,
            [pinned(UPSTREAM_PINS, "POST", ORIGIN, RESPONSES_PATH).unwrap()]
        );
        let billing = pinned(UPSTREAM_PINS, "GET", ORIGIN, usage::USAGE_PATH).unwrap();
        assert_eq!(billing.credential_headers, CREDENTIAL_HEADERS);
        #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
        assert_eq!(usage_probe().headers["x-grok-client-version"], "1.0.116");
        assert!(pinned(UPSTREAM_PINS, "GET", ORIGIN, "/v1/billing").is_none());
        for path in [IMAGE_GENERATIONS_PATH, IMAGE_EDITS_PATH] {
            let images = pinned(UPSTREAM_PINS, "POST", ORIGIN, path).unwrap();
            assert_eq!(images.credential_headers, BEARER);
            assert!(pinned(UPSTREAM_PINS, "GET", ORIGIN, path).is_none());
            assert!(pinned(UPSTREAM_PINS, "POST", ORIGIN, &format!("{path}?n=2")).is_none());
        }
        assert!(pinned(UPSTREAM_PINS, "POST", "https://auth.x.ai", "/oauth2/token").is_none());
        let api = super::super::xai_api::UPSTREAM_PINS;
        assert!(pinned(api, "POST", ORIGIN, RESPONSES_PATH).is_none());
    }
}
