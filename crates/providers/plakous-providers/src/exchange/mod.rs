//! Shared physical-exchange plumbing for protocol-family kernels and providers.
//!
//! The Chat Completions, Messages and Responses kernels, and the provider
//! clients that issue their own credential exchanges, map the bounded HTTP transport
//! failures to the same neutral `plakous-model` network facts, read error
//! bodies under the same bound and cancellation race, and decline a turn retry
//! with one precedence (spec 01 §13.1). This crate owns those pieces once.
//! It also owns the family-agnostic attempt lifecycle, observation ledger,
//! retry decision table and admitted await core, plus bounded catalog
//! transport and ordered row projection.
//! All three families share the physical-generation host here. Chat and
//! Messages also share the canonical attempt sink. Wire grammars and terminal
//! projections remain in the family kernels.
//!
//! ## Not in this crate
//!
//! - Wire grammar, SSE framing, or family event machines
//! - Provider credentials or route identities

pub mod attempt;
pub mod catalog;
pub mod family;
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub mod lookup;
#[cfg(not(target_arch = "wasm32"))]
pub mod side_request;
#[doc(hidden)]
pub mod time;

use std::future::Future;
use std::time::Duration;

use crate::exchange::attempt::{
    FailurePoint, LongStreamReplayBudget, ProviderRefusal, ReplaySafety, TerminalFacts,
};
use crate::transport::{
    CancellationToken as HttpCancellationToken, ErrorKind, Failure, Phase, TransmissionFact,
};
use family::ResponseBody;
use futures_util::future::{Either, select};
use plakous_model::{
    CancellationToken, ModelNetworkFailure, ModelNetworkTransmission, ModelRetryCause,
    ModelRetryDeclineReason, ModelRetryPhase, ModelTransportFault, Timestamp,
};

/// Maps a transport phase to its neutral retry phase; `None` for phases the
/// model vocabulary does not name.
#[must_use]
pub const fn retry_phase(phase: Phase) -> Option<ModelRetryPhase> {
    Some(match phase {
        Phase::Resolution => ModelRetryPhase::Resolution,
        Phase::Connect => ModelRetryPhase::Connect,
        Phase::Tls => ModelRetryPhase::Tls,
        Phase::RequestWrite => ModelRetryPhase::RequestWrite,
        Phase::RequestWriteOrResponseHead => ModelRetryPhase::RequestWriteOrResponseHead,
        Phase::ResponseHead => ModelRetryPhase::ResponseHead,
        Phase::ResponseBody => ModelRetryPhase::ResponseBody,
        Phase::Cleanup => ModelRetryPhase::Cleanup,
    })
}

/// Returns the content-free human network cause for a physical exchange failure.
#[must_use]
pub fn network_failure(failure: Failure) -> Option<ModelNetworkFailure> {
    Some(ModelNetworkFailure {
        phase: retry_phase(failure.phase())?,
        sent: match failure.transmission() {
            TransmissionFact::NotStarted => ModelNetworkTransmission::NotSent,
            TransmissionFact::RequestIncomplete => ModelNetworkTransmission::Incomplete,
            TransmissionFact::MayHaveTransmitted => ModelNetworkTransmission::MayHaveSent,
        },
        timed_out: failure.kind() == ErrorKind::DeadlineExceeded,
    })
}

/// Binds a credential-free probe to the executor's exact origin and route.
#[must_use]
#[cfg(not(target_arch = "wasm32"))]
pub fn bind_reachability_probe(
    client: crate::transport::Client,
    origin: crate::transport::Origin,
    route: plakous_model::RouteId,
) -> plakous_model::ReachabilityProbe {
    plakous_model::ReachabilityProbe::new(route, move |cancellation, deadline| {
        let client = client.clone();
        let origin = origin.clone();
        Box::pin(async move {
            let http_cancellation = HttpCancellationToken::new();
            let probe = client.probe(
                &origin,
                crate::transport::ExchangeControl::with_cancellation(
                    deadline,
                    http_cancellation.clone(),
                ),
            );
            tokio::pin!(probe);
            let result = tokio::select! {
                biased;
                () = cancellation.cancelled() => { http_cancellation.cancel(); probe.await }
                result = &mut probe => result,
            };
            result.map_err(|failure| {
                network_failure(failure).unwrap_or(ModelNetworkFailure {
                    phase: ModelRetryPhase::Cleanup,
                    sent: ModelNetworkTransmission::NotSent,
                    timed_out: false,
                })
            })
        })
    })
}

/// Time left from `now` until `deadline`, zero once it has passed.
#[must_use]
pub fn time_until(deadline: Timestamp, now: Timestamp) -> Duration {
    let nanos =
        |at: Timestamp| u128::from(at.seconds()) * 1_000_000_000 + u128::from(at.nanoseconds());
    Duration::from_nanos(
        u64::try_from(nanos(deadline).saturating_sub(nanos(now))).unwrap_or(u64::MAX),
    )
}

/// A future's output and whether caller cancellation raced it.
pub struct Cancellable<T> {
    /// The future's output; after cancellation, the output of its aborted run.
    pub value: T,
    /// Whether the caller cancelled before the future finished.
    pub cancelled: bool,
}

/// Runs `future` until it finishes or `cancellation` fires. On cancellation
/// the HTTP exchange is cancelled and the future still runs to its own end,
/// so transport cleanup is never detached.
pub async fn cancellable<F: Future>(
    future: F,
    cancellation: &CancellationToken,
    http_cancellation: &HttpCancellationToken,
) -> Cancellable<F::Output> {
    match select(Box::pin(future), Box::pin(cancellation.clone().cancelled())).await {
        Either::Left((value, _)) => Cancellable {
            value,
            cancelled: false,
        },
        Either::Right(((), future)) => {
            http_cancellation.cancel();
            Cancellable {
                value: future.await,
                cancelled: true,
            }
        }
    }
}

/// Retains at most `limit + 1` bytes of an error body, so the caller can tell
/// a truncated body from a complete one.
///
/// # Errors
///
/// Returns only internal transport failures (a required capture failed); a
/// read or close failure of any other kind ends the body with what was read.
pub async fn read_bounded_body(
    mut body: ResponseBody,
    cancellation: &CancellationToken,
    http_cancellation: &HttpCancellationToken,
    limit: usize,
) -> Result<Vec<u8>, Failure> {
    let mut retained = Vec::new();
    loop {
        let next = cancellable(body.next_chunk(), cancellation, http_cancellation).await;
        // Error bodies are optional, but required capture failures must end the
        // attempt before a status retry or credential refresh can dispatch.
        if let Some(Err(failure)) = &next.value
            && failure.kind() == ErrorKind::Internal
        {
            return Err(*failure);
        }
        if next.cancelled {
            close_body(body).await?;
            return Ok(retained);
        }
        match next.value {
            Some(Ok(chunk)) => {
                let remaining = limit.saturating_add(1).saturating_sub(retained.len());
                retained.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
                if retained.len() > limit {
                    close_body(body).await?;
                    return Ok(retained);
                }
            }
            Some(Err(_)) | None => return Ok(retained),
        }
    }
}

async fn close_body(body: ResponseBody) -> Result<(), Failure> {
    match body.close().await {
        Err(failure) if failure.kind() == ErrorKind::Internal => Err(failure),
        _ => Ok(()),
    }
}

/// The refusal a failed generation's provider named, for the attempt summary.
///
/// A status before the stream and the same refusal inside it name one class,
/// so every kernel records the same one. A failure the client inferred names
/// none.
#[must_use]
pub(in crate::exchange) const fn retry_cause_refusal(
    cause: ModelRetryCause,
) -> Option<ProviderRefusal> {
    match cause {
        ModelRetryCause::HttpStatus { status } => ProviderRefusal::from_http_status(status),
        ModelRetryCause::StreamInterrupted {
            fault: ModelTransportFault::Overloaded | ModelTransportFault::ServerError,
        } => Some(ProviderRefusal::Overloaded),
        ModelRetryCause::StreamInterrupted {
            fault: ModelTransportFault::RateLimited,
        } => Some(ProviderRefusal::RateLimit),
        _ => None,
    }
}

/// Everything the turn-retry decline ladder reads for one failed generation.
#[derive(Clone, Copy, Debug)]
pub(in crate::exchange) struct RetryDeclineInput {
    /// Time left before the caller's hard deadline, if it set one.
    pub deadline_remaining: Option<Duration>,
    /// A decline the exchange already established, such as a provider's
    /// retry-disabled response header.
    pub established: Option<ModelRetryDeclineReason>,
    /// Whether a resend can be re-authorized; without it the retry is disabled.
    pub redispatch_available: bool,
    /// Whether this operation is a replayable turn workflow. Other workflows
    /// retry only on typed evidence that the request was not fully sent.
    pub turn_retry: bool,
    /// The failure's typed cause.
    pub cause: ModelRetryCause,
    /// Where the failure happened.
    pub point: FailurePoint,
    /// The logical attempt's facts so far.
    pub facts: TerminalFacts,
    /// Time since the failed physical request started.
    pub elapsed: Duration,
    /// The ride-out delay before the next request; `None` when the physical or
    /// wait budget is exhausted.
    pub delay: Option<Duration>,
    /// The provider's retry advice exceeds the remaining wait budget while
    /// physical requests remain.
    pub advice_beyond_budget: bool,
}

/// Returns why a turn retry must not happen, or `None` to retry after
/// `input.delay`. Precedence: a passed deadline, an established decline, a
/// disabled retry, the workflow, a possible server effect, retry advice
/// beyond the wait budget, the budget, and a deadline the delay would cross. The long-stream budget is consulted (and
/// charged) only when every earlier rung admits the retry.
#[must_use]
pub(in crate::exchange) fn retry_decline(
    input: &RetryDeclineInput,
    long_stream_replays: &mut LongStreamReplayBudget,
) -> Option<ModelRetryDeclineReason> {
    use ModelRetryDeclineReason as Decline;
    let facts = input.facts;
    if input.deadline_remaining.is_some_and(|left| left.is_zero()) {
        Some(Decline::Deadline)
    } else if input.established.is_some() {
        input.established
    } else if !input.redispatch_available {
        Some(Decline::RetryDisabled)
    } else if !input.turn_retry
        && !matches!(
            input.cause,
            ModelRetryCause::Connect | ModelRetryCause::RecordRejectedInTransit
        )
    {
        Some(Decline::Workflow)
    } else if facts.hosted_effects_possible()
        || (facts.replay_safety() == ReplaySafety::ServerEffect
            && !matches!(
                input.point,
                FailurePoint::Unreachable
                    | FailurePoint::Refused
                    | FailurePoint::RequestIncomplete
                    | FailurePoint::RecordRejectedInTransit
            ))
    {
        Some(Decline::ServerEffect)
    } else if input.advice_beyond_budget {
        Some(Decline::AdviceBeyondBudget)
    } else if !long_stream_replays.permits(facts.physical_attempts(), input.point, input.elapsed)
        || input.delay.is_none()
    {
        Some(Decline::Budget)
    } else if input
        .deadline_remaining
        .is_some_and(|left| input.delay.unwrap_or_default() >= left)
    {
        Some(Decline::Deadline)
    } else {
        None
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    reason = "unit tests assert on infallible constants"
)]
mod tests;

#[cfg(test)]
mod lookup_tests;
