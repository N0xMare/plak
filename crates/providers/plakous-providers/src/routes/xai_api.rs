//! The xAI API route: Responses at `https://api.x.ai` with a bearer API key.
//! Its hooks order the content headers before the key and read a 403
//! usage-guideline refusal; hosted search and images run as `codec::side`
//! requests over the same pins.

mod listing;
mod model;
mod ports;

pub use listing::*;
pub use model::*;
pub use ports::*;

use plakous_model::{ModelError, ModelErrorKind};

use crate::auth::custody::KeyHeaderForm;
use crate::codec::LowerError;
use crate::registry::pins::{PinQuery, UpstreamPin, pin};
use crate::registry::{
    Api, AuthSpec, Compat, HeaderList, RecordSpec, RequestCx, RouteHooks, RouteSpec,
};
use crate::transport::Headers;

pub use super::xai_hosted::XAI_API_HOSTED_RETRIEVAL;

/// The persisted route id.
pub const ROUTE: &str = "xai.platform_api_key";
/// The persisted protocol id.
pub const PROTOCOL: &str = "xai.platform.responses.2026-08";
/// The exact origin every request of this credential reaches.
pub const ORIGIN: &str = "https://api.x.ai";
/// The inference path.
pub const RESPONSES_PATH: &str = "/v1/responses";
/// The model list path.
pub const MODELS_PATH: &str = "/v1/models";
/// The image generation path, shared with `SuperGrok`.
pub const IMAGE_GENERATIONS_PATH: &str = "/v1/images/generations";
/// The image edit path, shared with `SuperGrok`.
pub const IMAGE_EDITS_PATH: &str = "/v1/images/edits";
/// The key's credential header.
pub const CREDENTIAL_HEADERS: &[&str] = &["authorization"];

/// Executable local-tool profile; context is a caller declaration.
pub const PROFILE: &str = "xai.platform.grok-4.6.custom-envelope.v1";
/// The reviewed lowering revision.
pub const EXECUTION_REVISION: &str = "xai-platform-responses-2026-09-14-v1";
/// Domain bytes of the prepared wire digest, as the old Responses host used.
pub const WIRE_DOMAIN: &[u8] = b"responses-prepared-wire-body-v1";
/// The canonical projection revision.
pub const PROJECTION_REVISION: &str = "responses-canonical-xai-platform-v1";
/// The wire accounting revision.
pub const ACCOUNTING_REVISION: &str = "responses-wire-bytes-xai-platform-v1";
// Reviewed 2026-11-15: docs.x.ai/developers/release-notes, models/grok-4.7,
// model-capabilities/text/{generate-text,reasoning} and tools/function-calling.
/// When the row's facts were reviewed, in Unix seconds.
pub const REVIEWED_UNIX: u64 = 1_794_700_800;
/// When the row is due for re-review. It drives notes only; the route never
/// refuses on the calendar.
pub const REVIEW_DUE_UNIX: u64 = REVIEWED_UNIX + 90 * 86_400;
/// [`REVIEW_DUE_UNIX`] under its facade name.
pub const XAI_PLATFORM_REVIEW_DUE_AT_UNIX_SECONDS: u64 = REVIEW_DUE_UNIX;

const fn api(method: &'static str, path: &'static str) -> UpstreamPin {
    pin(ORIGIN, method, path, PinQuery::None, CREDENTIAL_HEADERS)
}

/// Responses (pooled), the model list and images.
pub const UPSTREAM_PINS: &[UpstreamPin] = &[
    api("POST", RESPONSES_PATH).pooled(),
    api("GET", MODELS_PATH),
    api("POST", IMAGE_GENERATIONS_PATH),
    api("POST", IMAGE_EDITS_PATH),
];

/// `accept`, then `content-type`, then the key.
fn headers(cx: &RequestCx<'_>, list: &mut HeaderList) -> Result<(), LowerError> {
    list.push(cx.spec, "accept", "text/event-stream")?;
    list.push(cx.spec, "content-type", "application/json")
}

/// xAI's usage-guideline check answers HTTP 403 with exactly the code
/// `permission-denied` before any generation; a credential failure carries
/// another code. That refusal ends the call as a policy refusal.
pub(super) fn refusal(_: &str, status: u16, _: &Headers, body: &[u8]) -> Option<ModelError> {
    let codec = crate::codec::for_api(Api::Responses)?;
    (status == 403
        && codec.provider_error(status, body).code.as_deref() == Some("permission-denied"))
    .then(|| {
        let error = crate::dispatch::errors::status_error(codec, status, body);
        ModelError::new(ModelErrorKind::Policy, error.message())
    })
}

/// The row.
pub static SPEC: RouteSpec = RouteSpec {
    route: ROUTE,
    protocol: PROTOCOL,
    account_kind: "xai-api",
    api: Api::Responses,
    origin: ORIGIN,
    path: RESPONSES_PATH,
    auth: AuthSpec::ApiKey {
        header: KeyHeaderForm::Bearer,
    },
    pins: UPSTREAM_PINS,
    compat: Compat::Responses(crate::codec::responses::compat::XAI),
    hooks: RouteHooks {
        headers,
        classify_error: Some(refusal),
        ..RouteHooks::NONE
    },
    record: RecordSpec {
        family: "responses-family",
        lowering_revision: EXECUTION_REVISION,
        projection_revision: PROJECTION_REVISION,
        accounting_revision: ACCOUNTING_REVISION,
        wire_domain: WIRE_DOMAIN,
        output_field: "max_output_tokens",
        image_maximum: Some(plakous_model::CONSERVATIVE_IMAGE_MAX_TOKENS),
        missing_measurement: None,
    },
    review_due_unix: REVIEW_DUE_UNIX,
};
