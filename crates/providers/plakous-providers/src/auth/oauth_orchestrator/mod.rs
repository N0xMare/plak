//! Claimed OAuth + browser loopback + JWKS orchestrators for subscription dialects.
//!
//! ## Claimed refresh / revoke
//!
//! Linear durable ladder: profile check → needs-refresh → begin-refresh →
//! execute-claimed-http → quarantine-on-fail / complete-on-success (and the
//! symmetric revoke terminal).
//!
//! ## Browser loopback
//!
//! Accept session ladder: bind → accept → loopback peer → read HTTP/1.1 head →
//! dialect parse → optional preflight → complete callback → write response.
//!
//! ## JWKS
//!
//! Cache ladder under a dialect-held mutex: purge negatives → fresh hit →
//! negative miss → fetch rounds → install → hit or record negative.
//!
//! Dialects supply hooks only: request construction, response parse, token
//! validation, redirect grammar, signing-key crypto, and error mapping.
//! Intentional wire deltas stay dialect-owned. Device authorization wire
//! remains dialect-owned (shared poll only).

use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::{Duration, Instant};

use crate::transport::{ErrorKind, Failure as HttpFailure, StatusCode};

use crate::auth::ClaimedHttpResponse;

mod body;
mod browser;
mod claims;
mod hooks;
mod jwks;
mod operation;
mod portable;
mod refresh;
mod revoke;
#[cfg(test)]
mod test_support;

/// Content-free signed identity rejection classification (feature `jwt`).
#[cfg(feature = "auth-jwt")]
pub mod jwt;

pub use body::{AuthBodyError, is_json_media_type, pull_auth_body};
pub use claims::{AudienceClaim, SubjectClaim};

pub use browser::{
    BrowserLoopbackHooks, LoopbackConnectionEvent, ReadRequestHeadError, bind_loopback_listener,
    read_http11_request_head, run_browser_loopback_session, write_all_before_deadline,
};
pub use hooks::{
    BuildRequestFailure, ClaimedRefreshHooks, ClaimedRevokeHooks, CredentialRefreshDetail,
    CredentialRefreshEvent, CredentialRefreshFailureClass, CredentialRefreshFailureReason,
    CredentialRefreshObserver, CredentialRefreshPhase, ExchangeDialect, HttpStatusClass,
};
pub use jwks::{FetchedJwks, JwksCache, JwksResolvePolicy, parse_cache_control_max_age};
pub use refresh::run_claimed_refresh;
pub use revoke::run_claimed_revoke;

pub use crate::auth::oauth_workflow::RefreshForce;

/// Decide whether to claim the fence returned by the store's single
/// inspection. A non-Ready payload must not be read to decide:
/// only the exact claim may open it.
///
/// # Errors
/// Returns the dialect's refusal when this record cannot be refreshed.
pub fn select_refresh_fence<E>(
    fence: crate::auth::CredentialFence,
    ready_due: Option<bool>,
    force: bool,
    reclaim_unknown: bool,
    not_refreshable: E,
) -> Result<Option<crate::auth::CredentialFence>, E> {
    use crate::auth::CredentialStatus;
    match ready_due {
        Some(false) if !force => Ok(None),
        Some(_) => Ok(Some(fence)),
        None if fence.status() == CredentialStatus::RefreshRequired
            || (reclaim_unknown && fence.status() == CredentialStatus::RefreshOutcomeUnknown) =>
        {
            Ok(Some(fence))
        }
        None => Err(not_refreshable),
    }
}

struct RefreshAttempt {
    generation: u64,
    started: Instant,
}

impl RefreshAttempt {
    fn new(generation: u64, started: Instant) -> Self {
        Self {
            generation,
            started,
        }
    }
}

fn emit_refresh(
    observer: Option<&dyn CredentialRefreshObserver>,
    attempt: &RefreshAttempt,
    phase: CredentialRefreshPhase,
    failure_class: Option<CredentialRefreshFailureClass>,
    http_status: Option<u16>,
    transport_phase: Option<crate::transport::Phase>,
) {
    emit_refresh_detailed(
        observer,
        attempt,
        phase,
        failure_class,
        http_status,
        transport_phase,
        CredentialRefreshDetail::default(),
    );
}

fn emit_refresh_detailed(
    observer: Option<&dyn CredentialRefreshObserver>,
    attempt: &RefreshAttempt,
    phase: CredentialRefreshPhase,
    failure_class: Option<CredentialRefreshFailureClass>,
    http_status: Option<u16>,
    transport_phase: Option<crate::transport::Phase>,
    detail: CredentialRefreshDetail,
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
        detail,
    };
    let _ = catch_unwind(AssertUnwindSafe(|| observer.observe(event)));
}

fn transport_failure_class(failure: Option<HttpFailure>) -> Option<CredentialRefreshFailureClass> {
    let kind = failure?.kind();
    Some(match kind {
        ErrorKind::Cancelled => CredentialRefreshFailureClass::Cancelled,
        ErrorKind::DeadlineExceeded => CredentialRefreshFailureClass::Timeout,
        _ => CredentialRefreshFailureClass::Transport,
    })
}

fn http_status_class(status: StatusCode) -> CredentialRefreshFailureClass {
    CredentialRefreshFailureClass::HttpStatus(HttpStatusClass::from_status(status.as_u16()))
}

const CLAIM_POLL_INITIAL: Duration = Duration::from_millis(2);
const CLAIM_POLL_MAX: Duration = Duration::from_millis(50);

const CLAIM_WAIT: Duration = Duration::from_secs(30);

struct ClaimBackoff {
    deadline: tokio::time::Instant,
    delay: Duration,
}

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
