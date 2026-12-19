//! Claimed OAuth + browser loopback + JWKS orchestrators for subscription dialects.
//!
//! ## Claimed refresh / revoke
//!
//! Linear durable ladder: needs-refresh → begin-refresh →
//! execute-claimed-http → quarantine-on-fail / complete-on-success (and the
//! symmetric revoke terminal).
//!
//! ## Browser loopback
//!
//! Bind a pinned loopback port, read one bounded HTTP/1.1 request head, and
//! write the result page before a deadline; `crate::oauth::loopback` owns the
//! accept session.
//!
//! ## JWKS
//!
//! Cache ladder under a dialect-held mutex: purge negatives → fresh hit →
//! negative miss → fetch rounds → install → hit or record negative.
//!
//! The ladder is compiled with `dispatch`, beside its one caller,
//! `crate::oauth`'s `OAuthCore`, which supplies the request construction,
//! response validation and error mapping hooks.

use std::future::Future;
#[cfg(feature = "dispatch")]
use std::panic::{AssertUnwindSafe, catch_unwind};
#[cfg(feature = "dispatch")]
use std::time::Duration;
use std::time::Instant;

#[cfg(feature = "dispatch")]
use crate::transport::{ErrorKind, Failure as HttpFailure, StatusCode};

#[cfg(feature = "dispatch")]
use crate::auth::ClaimedHttpResponse;

mod body;
mod browser;
mod claims;
#[cfg(feature = "dispatch")]
mod hooks;
mod jwks;
#[cfg(feature = "dispatch")]
mod operation;
mod portable;
#[cfg(feature = "dispatch")]
mod refresh;
#[cfg(feature = "dispatch")]
mod revoke;
#[cfg(all(test, feature = "dispatch"))]
mod test_support;

/// The signed identity decode boundary (feature `auth-jwt`).
#[cfg(feature = "auth-jwt")]
pub mod jwt;

pub use body::{AuthBodyError, is_json_media_type, pull_auth_body};
pub use claims::{AudienceClaim, SubjectClaim};

pub use browser::{
    ReadRequestHeadError, bind_loopback_listener, read_http11_request_head,
    write_all_before_deadline,
};
#[cfg(feature = "dispatch")]
pub(crate) use hooks::{
    BuildRequestFailure, ClaimedRefreshHooks, ClaimedRevokeHooks, ExchangeDialect,
};
pub use jwks::{FetchedJwks, JwksCache, JwksResolvePolicy, parse_cache_control_max_age};
pub use portable::{
    CredentialRefreshDetail, CredentialRefreshEvent, CredentialRefreshFailureClass,
    CredentialRefreshFailureReason, CredentialRefreshObserver, CredentialRefreshPhase,
    HttpStatusClass,
};
#[cfg(feature = "dispatch")]
pub(crate) use refresh::run_claimed_refresh;
#[cfg(feature = "dispatch")]
pub(crate) use revoke::run_claimed_revoke;

#[cfg(feature = "dispatch")]
struct RefreshAttempt {
    generation: u64,
    started: Instant,
}

#[cfg(feature = "dispatch")]
impl RefreshAttempt {
    fn new(generation: u64, started: Instant) -> Self {
        Self {
            generation,
            started,
        }
    }
}

#[cfg(feature = "dispatch")]
fn emit_refresh(
    observer: Option<&dyn CredentialRefreshObserver>,
    attempt: &RefreshAttempt,
    phase: CredentialRefreshPhase,
    failure_class: Option<CredentialRefreshFailureClass>,
    http_status: Option<u16>,
    transport_phase: Option<crate::transport::Phase>,
) {
    let Some(observer) = observer else {
        return;
    };
    let event = CredentialRefreshEvent {
        phase,
        failure_class,
        http_status,
        transport_phase,
        elapsed: attempt.started.elapsed(),
        generation: attempt.generation,
        detail: CredentialRefreshDetail::default(),
    };
    let _ = catch_unwind(AssertUnwindSafe(|| observer.observe(event)));
}

#[cfg(feature = "dispatch")]
fn transport_failure_class(failure: Option<HttpFailure>) -> Option<CredentialRefreshFailureClass> {
    let kind = failure?.kind();
    Some(match kind {
        ErrorKind::Cancelled => CredentialRefreshFailureClass::Cancelled,
        ErrorKind::DeadlineExceeded => CredentialRefreshFailureClass::Timeout,
        _ => CredentialRefreshFailureClass::Transport,
    })
}

#[cfg(feature = "dispatch")]
fn http_status_class(status: StatusCode) -> CredentialRefreshFailureClass {
    CredentialRefreshFailureClass::HttpStatus(HttpStatusClass::from_status(status.as_u16()))
}

#[cfg(feature = "dispatch")]
const CLAIM_POLL_INITIAL: Duration = Duration::from_millis(2);
#[cfg(feature = "dispatch")]
const CLAIM_POLL_MAX: Duration = Duration::from_millis(50);

#[cfg(feature = "dispatch")]
const CLAIM_WAIT: Duration = Duration::from_secs(30);

#[cfg(feature = "dispatch")]
struct ClaimBackoff {
    deadline: tokio::time::Instant,
    delay: Duration,
}

#[cfg(feature = "dispatch")]
impl ClaimBackoff {
    fn new() -> Self {
        Self {
            deadline: tokio::time::Instant::now() + CLAIM_WAIT,
            delay: CLAIM_POLL_INITIAL,
        }
    }

    async fn retry(&mut self) -> bool {
        let now = tokio::time::Instant::now();
        if now >= self.deadline {
            return false;
        }
        tokio::time::sleep_until((now + self.delay).min(self.deadline)).await;
        self.delay = self.delay.saturating_mul(2).min(CLAIM_POLL_MAX);
        tokio::time::Instant::now() < self.deadline
    }
}

/// Runs `future` until `deadline`; past it, the future is dropped and the
/// flow fails with `expired`.
///
/// # Errors
///
/// `expired` at the deadline, otherwise the error `future` returns.
pub async fn until_deadline<F, T, E>(
    deadline: Instant,
    expired: impl FnOnce() -> E,
    future: F,
) -> Result<T, E>
where
    F: Future<Output = Result<T, E>>,
{
    tokio::time::timeout_at(tokio::time::Instant::from_std(deadline), future)
        .await
        .unwrap_or_else(|_| Err(expired()))
}

/// Pull the claimed response body through clean EOF with a hard byte bound.
#[cfg(feature = "dispatch")]
///
/// Dialects call this from validate/accept hooks. Cancellation policy is
/// dialect-owned (wrap this future or interleave `next_chunk` with a token).
///
/// # Errors
///
/// Returns [`PullBodyError::Transport`] on chunk failure or incomplete EOF, and
/// [`PullBodyError::TooLarge`] when the body would exceed `max_bytes`.
pub async fn pull_claimed_body(
    response: &mut ClaimedHttpResponse,
    max_bytes: usize,
) -> Result<zeroize::Zeroizing<Vec<u8>>, PullBodyError> {
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = response.next_chunk().await {
        let chunk = chunk.map_err(|_| PullBodyError::Transport)?;
        if bytes.len().saturating_add(chunk.len()) > max_bytes {
            return Err(PullBodyError::TooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }
    if !response.body_completed_cleanly() {
        return Err(PullBodyError::Transport);
    }
    Ok(bytes)
}

/// Bounded body-pull failure (credential-free).
#[cfg(feature = "dispatch")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum PullBodyError {
    /// Chunk transport failure or incomplete EOF.
    Transport,
    /// Body would exceed the dialect byte bound.
    TooLarge,
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn until_deadline_drops_the_future_at_the_deadline() {
        let deadline = Instant::now() + Duration::from_millis(20);
        let expired: Result<(), &str> =
            until_deadline(deadline, || "expired", std::future::pending()).await;
        assert_eq!(expired, Err("expired"));
        let later = Instant::now() + Duration::from_secs(30);
        let finished = until_deadline(later, || "expired", async { Ok::<_, &str>(7) }).await;
        assert_eq!(finished, Ok(7));
    }

    #[test]
    fn pull_body_error_is_redacted() {
        assert_eq!(format!("{:?}", PullBodyError::Transport), "Transport");
        assert_eq!(format!("{:?}", PullBodyError::TooLarge), "TooLarge");
    }
}
