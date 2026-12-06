//! The portable half of the OAuth orchestrators: content-free refresh
//! observations and authentication body refusals, which a custodied
//! subscription manager reports without running a local refresh. On wasm32
//! this file is the whole `oauth_orchestrator` module.

use std::time::Duration;

use thiserror::Error;

use crate::transport::Failure;

#[path = "diagnostic.rs"]
mod diagnostic;

/// A content-free authentication body failure.
#[derive(Debug, Error)]
pub enum AuthBodyError {
    /// The transport failed while pulling the body.
    #[error("authentication body transport failed")]
    Failure(#[from] Failure),
    /// The body exceeded the caller's bound.
    #[error("authentication body too large")]
    TooLarge,
}

/// Recognizes a JSON media type, ignoring parameters and ASCII case.
/// Header multiplicity policy remains with the caller.
#[must_use]
pub fn is_json_media_type(value: &str) -> bool {
    value
        .split(';')
        .next()
        .is_some_and(|media| media.trim().eq_ignore_ascii_case("application/json"))
}

/// Credential-refresh ladder phase (content-free).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialRefreshPhase {
    /// Durable Unknown claim was taken before provider I/O.
    Began,
    /// Replacement Ready (or revoke tombstone) was committed.
    Completed,
    /// Post-send failure left the durable generation Unknown.
    OutcomeUnknown,
    /// The claim was left quarantined without a restore.
    Quarantined,
    /// Pre-send failure restored the pre-claim record.
    Restored,
}

/// Closed failure class for a credential-refresh observation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialRefreshFailureClass {
    /// Transport or protocol failure after the claim started.
    Transport,
    /// Absolute or phase deadline elapsed.
    Timeout,
    /// Provider HTTP status class (never a reason body).
    HttpStatus(HttpStatusClass),
    /// Local token/response validation rejected a received body.
    Validation,
    /// Private-store transition failed.
    Store,
    /// Caller cancellation was observed.
    Cancelled,
    /// Pre-send request-gate or readiness denied dispatch.
    NotReady,
}

/// HTTP status class carried on credential-refresh telemetry (never a URL).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum HttpStatusClass {
    /// `4xx` client error.
    ClientError,
    /// `5xx` server error.
    ServerError,
    /// Any other status (1xx/2xx/3xx) when a class is still recorded.
    Other,
}

impl HttpStatusClass {
    /// Classifies a raw HTTP status code.
    #[must_use]
    pub const fn from_status(status: u16) -> Self {
        match status {
            400..=499 => Self::ClientError,
            500..=599 => Self::ServerError,
            _ => Self::Other,
        }
    }
}

/// Closed, content-free sub-reason for a refresh failure.
///
/// Names which local check rejected a received body (or why no request was
/// sent). It never carries token values, subjects, or account identifiers.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum CredentialRefreshFailureReason {
    /// The token response did not match the expected JSON shape or token syntax.
    TokenShape,
    /// The response body exceeded its bound.
    ResponseTooLarge,
    /// `expires_in` was missing, out of range, or overflowed the clock.
    ExpiresIn,
    /// The returned access token was already expired (or inside clock leeway).
    AccessTokenExpired,
    /// No refresh token was returned and none could be retained.
    MissingRefreshToken,
    /// The ID token header was malformed or not the pinned algorithm/shape.
    IdTokenHeader,
    /// The ID token named a signing key absent from the provider key set.
    IdTokenUnknownKid,
    /// The provider signing key set or key metadata was invalid.
    IdTokenSigningKey,
    /// The ID token signature did not verify.
    IdTokenSignature,
    /// The ID token issuer did not match.
    IdTokenIss,
    /// The ID token audience did not match.
    IdTokenAud,
    /// The ID token was expired.
    IdTokenExp,
    /// The ID token was issued in the future.
    IdTokenIat,
    /// The ID token is not valid yet.
    IdTokenNbf,
    /// The ID token authorized party did not match.
    IdTokenAzp,
    /// The ID token subject claim was missing or malformed.
    IdTokenSub,
    /// Another ID token claim was missing or malformed.
    IdTokenClaims,
    /// The refreshed identity did not match the stored account (matched / did
    /// not match only; never the subject itself).
    SubjectMismatch,
    /// The stored login selection changed while the refresh was prepared.
    SelectionChanged,
    /// The stored record was written in a retired format; no request was sent.
    RetiredFormat,
    /// The stored record could not be decoded or validated; no request was sent.
    StoredCredential,
    /// The provider answered with a non-success status.
    ProviderRejected,
}

impl CredentialRefreshFailureReason {
    /// Stable `snake_case` label for logs and telemetry.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::TokenShape => "token_shape",
            Self::ResponseTooLarge => "response_too_large",
            Self::ExpiresIn => "expires_in",
            Self::AccessTokenExpired => "access_token_expired",
            Self::MissingRefreshToken => "missing_refresh_token",
            Self::IdTokenHeader => "id_token_header",
            Self::IdTokenUnknownKid => "id_token_unknown_kid",
            Self::IdTokenSigningKey => "id_token_signing_key",
            Self::IdTokenSignature => "id_token_signature",
            Self::IdTokenIss => "id_token_iss",
            Self::IdTokenAud => "id_token_aud",
            Self::IdTokenExp => "id_token_exp",
            Self::IdTokenIat => "id_token_iat",
            Self::IdTokenNbf => "id_token_nbf",
            Self::IdTokenAzp => "id_token_azp",
            Self::IdTokenSub => "id_token_sub",
            Self::IdTokenClaims => "id_token_claims",
            Self::SubjectMismatch => "subject_mismatch",
            Self::SelectionChanged => "selection_changed",
            Self::RetiredFormat => "retired_format",
            Self::StoredCredential => "stored_credential",
            Self::ProviderRejected => "provider_rejected",
        }
    }
}

/// Content-free numbers and sub-reason attached to a refresh failure.
///
/// Deltas are seconds relative to the local clock at validation time. They
/// come from the received response only; no token value is retained.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct CredentialRefreshDetail {
    /// Which check rejected the response, when known.
    pub reason: Option<CredentialRefreshFailureReason>,
    /// The response's `expires_in`, when present.
    pub expires_in_secs: Option<u64>,
    /// `now - iat` of the returned ID token (positive means issued in the past).
    pub id_token_iat_age_secs: Option<i64>,
    /// `exp - now` of the returned ID token (negative means already expired).
    pub id_token_exp_in_secs: Option<i64>,
    /// Bounded provider OAuth error code, without response-body content.
    pub oauth_error_code: Option<String>,
    /// Bounded provider prose with credential-looking values removed.
    pub oauth_error_description: Option<String>,
}

impl CredentialRefreshDetail {
    /// Records the numbers of one received token response (no token value).
    ///
    /// `id_token` is decoded without verification for its `iat`/`exp` only.
    #[must_use]
    pub fn from_response(
        now_unix: u64,
        expires_in_secs: Option<u64>,
        id_token: Option<&str>,
        max_bytes: usize,
    ) -> Self {
        let delta = |a: u64, b: u64| i64::try_from(i128::from(a) - i128::from(b)).ok();
        let (iat, exp) = id_token
            .and_then(|token| crate::auth::oauth_workflow::unverified_jwt_timing(token, max_bytes))
            .unwrap_or((None, None));
        Self {
            reason: None,
            expires_in_secs,
            id_token_iat_age_secs: iat.and_then(|iat| delta(now_unix, iat)),
            id_token_exp_in_secs: exp.and_then(|exp| delta(exp, now_unix)),
            oauth_error_code: None,
            oauth_error_description: None,
        }
    }

    /// Retains only sanitized OAuth failure fields from a bounded body.
    pub fn record_oauth_error(&mut self, body: &[u8]) {
        (self.oauth_error_code, self.oauth_error_description) = diagnostic::decode(body);
    }

    /// Returns this detail with `reason` set.
    #[must_use]
    pub const fn with_reason(mut self, reason: Option<CredentialRefreshFailureReason>) -> Self {
        self.reason = reason;
        self
    }
}

/// One content-free claimed-refresh (or revoke) ladder observation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CredentialRefreshEvent {
    /// Ladder phase reached by this observation.
    pub phase: CredentialRefreshPhase,
    /// Closed failure class when the phase is not success.
    pub failure_class: Option<CredentialRefreshFailureClass>,
    /// Physical transport phase when a network failure was observed.
    pub transport_phase: Option<crate::transport::Phase>,
    /// Raw HTTP status when a response was received.
    pub http_status: Option<u16>,
    /// Wall time from `begin_refresh` (claim take) through this phase.
    ///
    /// The clock starts before the durable claim is taken so the claim-take
    /// itself is included.
    pub elapsed: Duration,
    /// Durable credential generation at the claim.
    pub generation: u64,
    /// Sub-reason and response numbers for a failure (empty on success).
    pub detail: CredentialRefreshDetail,
}

/// Dialect-supplied observer for claimed-refresh ladder exits.
///
/// The auth crate does not depend on `plakous-agent`. Product code maps these
/// events onto `plakous_agent::TelemetryObservationKind::CredentialRefresh`.
pub trait CredentialRefreshObserver: Send + Sync {
    /// Accepts one content-free ladder observation. Must not block.
    fn observe(&self, event: CredentialRefreshEvent);
}
