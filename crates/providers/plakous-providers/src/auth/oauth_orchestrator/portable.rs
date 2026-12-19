//! The portable half of the OAuth orchestrators: content-free refresh
//! observations and authentication body refusals, which a custodied
//! subscription manager reports without running a local refresh. On wasm32
//! this file is the whole `oauth_orchestrator` module.

use std::time::Duration;

use thiserror::Error;

use crate::transport::Failure;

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
}

/// Dialect-supplied observer for claimed-refresh ladder exits.
///
/// The auth crate does not depend on `plakous-agent`. Product code maps these
/// events onto `plakous_agent::TelemetryObservationKind::CredentialRefresh`.
pub trait CredentialRefreshObserver: Send + Sync {
    /// Accepts one content-free ladder observation. Must not block.
    fn observe(&self, event: CredentialRefreshEvent);
}
