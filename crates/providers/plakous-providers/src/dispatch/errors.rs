//! The model errors a logical call ends with: HTTP statuses, provider error
//! bodies, transport failures and guard refusals.

use plakous_model::{
    ModelDispatchRejection, ModelDispatchRejectionClass, ModelDispatchRejectionPhase, ModelError,
    ModelErrorKind,
};
use serde_json::Value;

use super::guard::GuardError;
use crate::auth::CompatibilityDrift;
use crate::auth::custody::CustodyError;
use crate::codec::WireCodec;
use crate::registry::RouteSpec;
use crate::transport::{ErrorKind, Failure, Headers, TransmissionFact};

/// The route's own reading of a non-success response, such as `SuperGrok`'s
/// 426 version gate. It ends the call: no retry and no refresh follow.
#[must_use]
pub fn route_error(
    spec: &RouteSpec,
    model: &str,
    status: u16,
    headers: &Headers,
    body: &[u8],
) -> Option<ModelError> {
    spec.hooks
        .classify_error
        .and_then(|classify| classify(model, status, headers, body))
}

/// The error for a non-success response the route did not classify, from
/// the status and the codec's reading of the body.
#[must_use]
pub fn status_error(codec: &dyn WireCodec, status: u16, body: &[u8]) -> ModelError {
    let facts = codec.provider_error(status, body);
    let kind = terminal_body_kind(body).unwrap_or(match status {
        400 | 413 if facts.context_overflow => ModelErrorKind::ContextLimit,
        400 | 422 => ModelErrorKind::InvalidRequest,
        401 => ModelErrorKind::Authentication,
        402 => ModelErrorKind::QuotaExceeded,
        403 => ModelErrorKind::Authorization,
        404 | 426 => ModelErrorKind::InvalidConfiguration,
        408 | 504 => ModelErrorKind::Timeout,
        413 => ModelErrorKind::ResourceLimit,
        429 => ModelErrorKind::RateLimited,
        500..=599 => ModelErrorKind::Unavailable,
        _ => ModelErrorKind::Protocol,
    });
    let mut message = match &facts.code {
        Some(code) => format!("provider returned HTTP {status} ({code})"),
        None => format!("provider returned HTTP {status}"),
    };
    if let Some(detail) = &facts.message {
        message.push_str(": ");
        message.push_str(detail.as_str());
    }
    ModelError::new(kind, message)
}

/// The operator error for a proven compatibility drift, such as `SuperGrok`'s
/// 426 client-version gate. Never retried: only a newer build can help.
#[must_use]
pub fn compatibility_drift(drift: &CompatibilityDrift, route: &str) -> ModelError {
    ModelError::new(ModelErrorKind::InvalidConfiguration, drift.message(route))
}

/// The error for a transport failure no retry follows.
#[must_use]
pub fn transport_error(failure: Failure) -> ModelError {
    let kind = match failure.kind() {
        ErrorKind::Cancelled => return ModelError::cancelled(),
        ErrorKind::DeadlineExceeded => ModelErrorKind::Timeout,
        ErrorKind::LimitExceeded(_) => ModelErrorKind::ResourceLimit,
        _ => ModelErrorKind::Transport,
    };
    let sent = match failure.transmission() {
        TransmissionFact::NotStarted => "was not sent",
        TransmissionFact::RequestIncomplete => "was not sent completely",
        TransmissionFact::MayHaveTransmitted => "may have been sent",
    };
    let phase = failure.phase();
    ModelError::new(
        kind,
        format!("the provider exchange failed in {phase:?}; the request {sent}"),
    )
}

/// The error for a guard refusal, with proof that nothing was sent.
#[must_use]
pub fn guard_error(error: &GuardError) -> ModelError {
    use CustodyError as C;
    use ModelDispatchRejectionClass as Class;
    use ModelErrorKind as Kind;
    let (kind, class) = match error {
        GuardError::Limit(_) => (Kind::ResourceLimit, Class::Admission),
        GuardError::NotReady | GuardError::Custody(C::NotReady { .. } | C::UnknownAccount) => {
            (Kind::ReauthenticationRequired, Class::Authentication)
        }
        GuardError::Custody(C::FenceMoved { .. } | C::AccountChanged) => {
            (Kind::Authentication, Class::Binding)
        }
        GuardError::Custody(
            C::UpstreamNotPinned | C::ReservedHeader | C::CustodiedHeadersMismatch,
        ) => (Kind::InvalidConfiguration, Class::Binding),
        GuardError::Custody(C::Disabled | C::ScopeDenied) => {
            (Kind::Authorization, Class::Authorization)
        }
        GuardError::Custody(_) => (Kind::Unavailable, Class::Unavailable),
        GuardError::AlreadyRefreshed | GuardError::StillRejected => {
            (Kind::Authentication, Class::Authentication)
        }
    };
    unsent(kind, class, error.to_string())
}

/// An error that proves no physical request crossed the transport.
#[must_use]
pub fn unsent(
    kind: ModelErrorKind,
    class: ModelDispatchRejectionClass,
    message: impl Into<String>,
) -> ModelError {
    let error = ModelError::new(kind, message);
    error
        .clone()
        .with_dispatch_rejection(ModelDispatchRejection::new(
            class,
            ModelDispatchRejectionPhase::Revalidation,
        ))
        .unwrap_or(error)
}

/// The last second the HTTP-date formatter takes.
#[cfg(any(feature = "anthropic", feature = "openai"))]
const MAX_RESET_SECONDS: u64 = 253_402_300_799;

/// Whether a provider's reset time is still ahead, and can be shown.
#[cfg(any(feature = "anthropic", feature = "openai"))]
pub(crate) fn coming_reset(seconds: u64) -> bool {
    #[cfg(target_arch = "wasm32")]
    let now = plakous_model::local_runtime::wall_now().map(plakous_model::Timestamp::seconds);
    #[cfg(not(target_arch = "wasm32"))]
    let now = Some(plakous_model::Clock::now(&plakous_model::SystemClock).seconds());
    seconds <= MAX_RESET_SECONDS && now.is_some_and(|now| seconds > now)
}

/// Typed labels that name exhausted entitlement rather than a rate limit.
const USAGE_LIMIT_LABELS: &[&str] = &[
    "insufficient_quota",
    "quota_exceeded",
    "payment_required",
    "billing_error",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "usage_not_included",
    "usage_limit_reached",
];

/// Whether a bounded error body names exhausted entitlement, by its typed
/// labels, never its prose.
#[must_use]
pub fn body_reports_usage_limit(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    value_reports_usage_limit(&value)
}

fn terminal_body_kind(body: &[u8]) -> Option<ModelErrorKind> {
    terminal_kind(&serde_json::from_slice(body).ok()?)
}

pub(crate) fn terminal_kind(value: &Value) -> Option<ModelErrorKind> {
    if value_reports_usage_limit(value) {
        return Some(ModelErrorKind::QuotaExceeded);
    }
    error_labels(value)
        .any(|label| {
            matches!(
                label,
                "content_filter"
                    | "content_policy_violation"
                    | "cyber_policy"
                    | "cyber_safety_violation"
            )
        })
        .then_some(ModelErrorKind::Policy)
}

fn error_labels(value: &Value) -> impl Iterator<Item = &str> {
    [value, &value["error"]]
        .into_iter()
        .flat_map(|object| [object.get("code"), object.get("type")])
        .flatten()
        .filter_map(Value::as_str)
}

fn value_reports_usage_limit(value: &Value) -> bool {
    value["code"] == 402
        || value["error"]["code"] == 402
        || error_labels(value).any(terminal_usage_error)
}

pub(crate) fn terminal_usage_error(label: &str) -> bool {
    USAGE_LIMIT_LABELS.contains(&label)
}

/// Whether a 401 body is the Codex subscription's `authentication_error`
/// wrapping an upstream 503 overload, which is no credential rejection.
pub(crate) fn wraps_upstream_overload(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let error = value.get("error").unwrap_or(&value);
    let kind = error.get("type").or_else(|| error.get("code"));
    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
    kind.and_then(Value::as_str) == Some("authentication_error")
        && message.starts_with("authentication failed (status=503)")
        && message.contains("Too many concurrent requests")
}
