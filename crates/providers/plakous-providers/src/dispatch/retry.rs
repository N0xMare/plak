//! Bounded automatic retry of physical requests.
//!
//! The policy is pure: it reads the call's facts, where the physical request
//! failed, the provider's advice and a jitter sample, and returns a delay or
//! the reason no retry follows. [`super::run`] owns the one loop, the sleep,
//! cancellation and the deadline.

use std::time::Duration;

use plakous_model::{
    ModelDispatchRetry, ModelRetry, ModelRetryCause, ModelRetryDeclineReason, ModelRetryLoss,
    ModelRetryPhase, ModelTransportFault,
};

pub use crate::transport::retry_disabled;
use crate::transport::{ErrorKind, Failure, Phase, TransmissionFact};

/// What replaying one exact request body can cost, by an allowlist over the
/// body: anything not known to be pure is a server effect.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReplaySafety {
    /// A replay can only cost duplicate inference and billing.
    #[default]
    CostOnly,
    /// The request can start provider-side work beyond inference, so an
    /// ambiguous outcome is never replayed.
    ServerEffect,
}

/// Where one physical request failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FailurePoint {
    /// Resolution, connect or TLS failed with proof no request byte was sent.
    Unreachable,
    /// The provider provably refused the request before accepting it.
    Refused,
    /// The transport proves the peer never received the complete request.
    RequestIncomplete,
    /// The request may have reached the provider; no response stream started.
    AfterSend,
    /// The response stream broke after its head.
    MidStream,
}

impl FailurePoint {
    /// Whether this point proves the provider did not act on the request.
    #[must_use]
    pub const fn proves_no_effect(self) -> bool {
        matches!(
            self,
            Self::Unreachable | Self::Refused | Self::RequestIncomplete
        )
    }
}

/// The retry-relevant facts of one logical call so far.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AttemptFacts {
    /// Physical requests begun, the failed one included.
    pub physical: u32,
    /// What replaying the sealed body can cost.
    pub replay_safety: ReplaySafety,
    /// A physical request may have been accepted by the provider.
    pub possibly_accepted: bool,
    /// A server-effect body may have been accepted, so a provider-hosted
    /// effect may have started.
    pub hosted_effects_possible: bool,
}

impl AttemptFacts {
    /// Records how one physical request ended.
    pub const fn record(&mut self, point: FailurePoint) {
        if !point.proves_no_effect() {
            self.possibly_accepted = true;
            self.hosted_effects_possible |=
                matches!(self.replay_safety, ReplaySafety::ServerEffect);
        }
    }
}

/// Per-call allowances for unreachable and provably incomplete requests,
/// which do not spend ordinary retries.
#[derive(Clone, Copy, Debug, Default)]
pub struct UnreachableRideOut {
    physical: u32,
    waited: Duration,
    incomplete_physical: u32,
    incomplete_waited: Duration,
}

impl UnreachableRideOut {
    /// The physical count charged to the ordinary four-request allowance.
    #[must_use]
    pub const fn ordinary_physical(self, facts: AttemptFacts) -> u32 {
        facts
            .physical
            .saturating_sub(self.physical.saturating_add(self.incomplete_physical))
    }

    /// The current retry row's physical upper bound.
    #[must_use]
    pub fn max_physical(self, facts: AttemptFacts, point: FailurePoint) -> u32 {
        let ordinary = self.ordinary_physical(facts);
        match point {
            FailurePoint::Unreachable => 12 + self.incomplete_physical + ordinary,
            FailurePoint::RequestIncomplete => 16 + self.physical + ordinary,
            _ => RetryPolicy::TURN.max_physical + self.physical + self.incomplete_physical,
        }
    }

    /// Records one failed physical request and returns its bounded,
    /// equal-jittered wait. The outage ride-out takes no provider advice.
    pub fn next_wait(
        &mut self,
        facts: AttemptFacts,
        point: FailurePoint,
        retry_after: Option<Duration>,
        waited: Duration,
        jitter: Jitter,
    ) -> RetryWait {
        // (count, waited, physical limit, wait cap s, base s, max exponent, ceiling s)
        let (physical, total, limit, cap, base, doublings, ceiling) = match point {
            FailurePoint::Unreachable => (&mut self.physical, &mut self.waited, 12, 240, 2, 4, 30),
            FailurePoint::RequestIncomplete => {
                let (count, waited) = (&mut self.incomplete_physical, &mut self.incomplete_waited);
                (count, waited, 16, 900, 10, 3, 60)
            }
            _ => {
                let ride_out = self.waited.saturating_add(self.incomplete_waited);
                let physical = self.ordinary_physical(facts);
                let waited = waited.saturating_sub(ride_out);
                return RetryPolicy::TURN.next_wait(
                    facts,
                    physical,
                    point,
                    retry_after,
                    waited,
                    jitter,
                );
            }
        };
        *physical += 1;
        if *physical >= limit || facts.hosted_effects_possible {
            return RetryWait::Exhausted;
        }
        let exponent = (*physical - 1).min(doublings);
        let delay = jitter.spread(Duration::from_secs((base << exponent).min(ceiling)));
        let sum = total.saturating_add(delay);
        if sum > Duration::from_secs(cap) {
            return RetryWait::Exhausted;
        }
        *total = sum;
        RetryWait::After(delay)
    }
}

/// The retry policy's answer for one failed physical request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RetryWait {
    /// Wait this long, then send the next physical request.
    After(Duration),
    /// The provider's advice exceeds what remains of the wait budget.
    AdviceBeyondBudget,
    /// No physical request or wait remains, or the failure is not replayable.
    Exhausted,
}

impl RetryWait {
    /// The wait, when one is permitted.
    #[must_use]
    pub const fn delay(self) -> Option<Duration> {
        match self {
            Self::After(delay) => Some(delay),
            Self::AdviceBeyondBudget | Self::Exhausted => None,
        }
    }
}

/// Restricts a logical call to one replay after its first long stream.
#[derive(Clone, Copy, Debug, Default)]
pub struct LongStreamReplayBudget {
    last_physical: Option<u32>,
}

impl LongStreamReplayBudget {
    /// Checks the cap independently of the ordinary safety and wait budgets.
    pub fn permits(&mut self, physical: u32, point: FailurePoint, elapsed: Duration) -> bool {
        if self.last_physical.is_some_and(|last| physical >= last) {
            return false;
        }
        if point == FailurePoint::MidStream && elapsed > Duration::from_secs(300) {
            self.last_physical.get_or_insert(physical.saturating_add(1));
        }
        true
    }
}

/// One uniform sample that spreads a computed backoff.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Jitter(u32);

impl Jitter {
    /// The sample that waits half the computed backoff.
    pub const SHORTEST: Self = Self(0);
    /// The sample that waits the whole computed backoff.
    pub const LONGEST: Self = Self(u32::MAX);

    /// A sample from the operating system's random source; the longest wait
    /// when that source is unavailable.
    #[must_use]
    pub fn random() -> Self {
        getrandom::u32().map_or(Self::LONGEST, Self)
    }

    /// Equal jitter: a wait in `[backoff / 2, backoff]`.
    fn spread(self, backoff: Duration) -> Duration {
        let half = backoff / 2;
        let nanos =
            backoff.saturating_sub(half).as_nanos() * u128::from(self.0) / u128::from(u32::MAX);
        half.saturating_add(Duration::from_nanos(
            u64::try_from(nanos).unwrap_or(u64::MAX),
        ))
    }
}

/// The one retry policy every route applies to a turn request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RetryPolicy {
    max_physical: u32,
    base_delay: Duration,
    max_delay: Duration,
    max_total_delay: Duration,
}

impl RetryPolicy {
    /// Four physical requests per logical call. `Retry-After` is honored as
    /// given up to sixty seconds, unjittered, and refused when it exceeds the
    /// remaining wait budget. Without advice the wait doubles from one
    /// second with equal jitter. At most two minutes of waiting in total.
    pub const TURN: Self = Self {
        max_physical: 4,
        base_delay: Duration::from_secs(1),
        max_delay: Duration::from_secs(60),
        max_total_delay: Duration::from_secs(120),
    };

    /// The physical-request budget of one logical call.
    #[must_use]
    pub const fn max_physical(self) -> u32 {
        self.max_physical
    }

    /// Classifies a non-success status before any stream started. `429`,
    /// `503` and `529` prove a refusal; `408`, `500`, `502` and `504` may
    /// follow started work. Every other status, `401` and `426` included, is
    /// not this policy's to retry.
    #[must_use]
    pub const fn status_failure_point(status: u16) -> Option<FailurePoint> {
        match status {
            429 | 503 | 529 => Some(FailurePoint::Refused),
            408 | 500 | 502 | 504 => Some(FailurePoint::AfterSend),
            _ => None,
        }
    }

    /// The wait before physical request `physical + 1`. A proven refusal
    /// retries unless a hosted effect is possible; a failure after a possible
    /// send retries only a [`ReplaySafety::CostOnly`] body. `waited` is the
    /// backoff already spent.
    #[must_use]
    pub fn next_wait(
        self,
        facts: AttemptFacts,
        physical: u32,
        point: FailurePoint,
        retry_after: Option<Duration>,
        waited: Duration,
        jitter: Jitter,
    ) -> RetryWait {
        let replayable = point.proves_no_effect() || facts.replay_safety == ReplaySafety::CostOnly;
        if facts.hosted_effects_possible || physical >= self.max_physical || !replayable {
            return RetryWait::Exhausted;
        }
        let delay = match retry_after {
            Some(advice) if advice > self.max_total_delay.saturating_sub(waited) => {
                return RetryWait::AdviceBeyondBudget;
            }
            Some(advice) => advice.min(self.max_delay),
            None => {
                let backoff = self
                    .base_delay
                    .saturating_mul(1 << physical.saturating_sub(1).min(16));
                jitter.spread(backoff.min(self.max_delay))
            }
        };
        if waited.saturating_add(delay) <= self.max_total_delay {
            RetryWait::After(delay)
        } else {
            RetryWait::Exhausted
        }
    }
}

/// Typed proof that the provider cannot have received the entire request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportRejection {
    /// No request bytes were sent while establishing the connection.
    Unreachable,
    /// The peer did not receive the final request byte.
    Incomplete,
}

impl TransportRejection {
    /// Reads transmission evidence. Only `NotStarted` while resolving,
    /// connecting or negotiating TLS, and `RequestIncomplete`, are proof;
    /// `MayHaveTransmitted` never is.
    #[must_use]
    pub fn from_failure(failure: Failure) -> Option<Self> {
        match (failure.transmission(), failure.phase()) {
            (TransmissionFact::NotStarted, Phase::Resolution | Phase::Connect | Phase::Tls) => {
                Some(Self::Unreachable)
            }
            (TransmissionFact::RequestIncomplete, _) => Some(Self::Incomplete),
            _ => None,
        }
    }
}

/// The transport faults a turn may replay; local limits, cancellation and
/// internal failures are not transient.
#[must_use]
pub const fn transport_fault(failure: Failure) -> Option<ModelTransportFault> {
    match failure.kind() {
        ErrorKind::Io => Some(ModelTransportFault::Io),
        ErrorKind::Protocol => Some(ModelTransportFault::Protocol),
        ErrorKind::Tls => Some(ModelTransportFault::Tls),
        ErrorKind::DeadlineExceeded => Some(ModelTransportFault::Timeout),
        _ => None,
    }
}

/// The neutral retry phase of a transport phase.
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

/// One failed physical request the retry policy must evaluate.
#[derive(Debug)]
pub struct RetryFailure {
    point: FailurePoint,
    cause: ModelRetryCause,
    retry_after: Option<Duration>,
    discarded: bool,
    detail: String,
    loss: ModelRetryLoss,
}

impl RetryFailure {
    /// Classifies a transport failure before the response head; `None` when
    /// it is not transient.
    #[must_use]
    pub fn transport(failure: Failure) -> Option<Self> {
        let (point, cause) = match TransportRejection::from_failure(failure) {
            Some(TransportRejection::Unreachable) => {
                (FailurePoint::Unreachable, ModelRetryCause::Connect)
            }
            Some(TransportRejection::Incomplete) => {
                (FailurePoint::RequestIncomplete, ModelRetryCause::Connect)
            }
            None => {
                let fault = transport_fault(failure)?;
                (
                    FailurePoint::AfterSend,
                    ModelRetryCause::TransportAfterSend { fault },
                )
            }
        };
        let failure_phase = retry_phase(failure.phase());
        Some(Self::new(point, cause, format!("{failure:?}")).with_phase(failure_phase))
    }

    /// Classifies a status the retry policy owns; `None` for any other.
    #[must_use]
    pub fn status(status: u16, retry_after: Option<Duration>, detail: String) -> Option<Self> {
        let point = RetryPolicy::status_failure_point(status)?;
        let mut failure = Self::new(point, ModelRetryCause::HttpStatus { status }, detail)
            .with_phase(Some(ModelRetryPhase::ResponseHead));
        failure.retry_after = retry_after;
        Some(failure)
    }

    /// A stream that broke after its head; `discarded` when events already
    /// reached the caller.
    #[must_use]
    pub fn interrupted(
        fault: ModelTransportFault,
        detail: String,
        discarded: bool,
        loss: ModelRetryLoss,
    ) -> Self {
        let cause = ModelRetryCause::StreamInterrupted { fault };
        let phase = loss.transport_phase.or(Some(ModelRetryPhase::ResponseBody));
        let mut failure = Self::new(FailurePoint::MidStream, cause, detail);
        failure.discarded = discarded;
        failure.loss = ModelRetryLoss {
            transport_phase: phase,
            ..loss
        };
        failure
    }

    fn new(point: FailurePoint, cause: ModelRetryCause, detail: String) -> Self {
        let loss = ModelRetryLoss::default();
        Self {
            point,
            cause,
            retry_after: None,
            discarded: false,
            detail,
            loss,
        }
    }

    /// Keeps the exact failed phase.
    #[must_use]
    pub const fn with_phase(mut self, phase: Option<ModelRetryPhase>) -> Self {
        self.loss.transport_phase = phase;
        self
    }

    /// Establishes a decline ahead of the ladder, such as retry-disabled advice.
    #[must_use]
    pub const fn with_decline(mut self, decline: ModelRetryDeclineReason) -> Self {
        self.loss.declined_reason = Some(decline);
        self
    }

    /// The runtime's authority for the next physical request, were one sent.
    /// Only transport proof is [`ModelDispatchRetry::ProvenUnsent`].
    #[must_use]
    pub const fn dispatch_retry(&self) -> ModelDispatchRetry {
        match self.point {
            FailurePoint::Unreachable | FailurePoint::RequestIncomplete => {
                ModelDispatchRetry::ProvenUnsent
            }
            FailurePoint::Refused => ModelDispatchRetry::Refused,
            FailurePoint::AfterSend | FailurePoint::MidStream => ModelDispatchRetry::PolicyReplay,
        }
    }
}

/// The time bounds and call policy at one retry decision.
#[derive(Clone, Copy, Debug)]
pub struct RetryWindow {
    /// Time left under the caller's hard deadline.
    pub remaining: Option<Duration>,
    /// Wall time of the failed physical request.
    pub elapsed: Duration,
    /// An ordinary turn round; other workflows retry only on proof the
    /// request was not fully sent.
    pub turn_rooted: bool,
}

/// The retry state of one logical call.
#[derive(Debug, Default)]
pub struct RetryBudget {
    waited: Duration,
    long_stream: LongStreamReplayBudget,
    ride_out: UnreachableRideOut,
}

impl RetryBudget {
    /// Whether a 401 may still renew: nothing was possibly accepted and the
    /// ordinary physical allowance is not spent.
    #[must_use]
    pub fn permits_renewal(&self, facts: AttemptFacts) -> bool {
        !facts.possibly_accepted
            && self.ride_out.ordinary_physical(facts) < RetryPolicy::TURN.max_physical
    }

    /// Records `failure` in `facts` and returns the notice to emit; it carries
    /// a declined reason when no retry follows.
    pub fn evaluate(
        &mut self,
        facts: &mut AttemptFacts,
        window: RetryWindow,
        failure: RetryFailure,
        jitter: Jitter,
    ) -> ModelRetry {
        facts.record(failure.point);
        let wait = self.ride_out.next_wait(
            *facts,
            failure.point,
            failure.retry_after,
            self.waited,
            jitter,
        );
        let reason = decline(*facts, window, &failure, wait, &mut self.long_stream);
        let delay = match reason {
            Some(_) => Duration::ZERO,
            None => wait.delay().unwrap_or_default(),
        };
        self.waited = self.waited.saturating_add(delay);
        let max = self.ride_out.max_physical(*facts, failure.point);
        let discarded = failure.discarded && reason.is_none();
        ModelRetry::new(
            facts.physical + 1,
            max,
            delay,
            failure.cause,
            discarded,
            failure.detail,
        )
        .with_loss(ModelRetryLoss {
            elapsed_ms: u64::try_from(window.elapsed.as_millis()).unwrap_or(u64::MAX),
            server_effect: facts.replay_safety == ReplaySafety::ServerEffect,
            declined_reason: reason,
            ..failure.loss
        })
    }
}

/// Why no retry follows, or `None` to retry. Precedence: a passed deadline,
/// an established decline, the workflow, a possible server effect, advice
/// beyond the wait budget, the budget, and a deadline the delay would cross.
/// The long-stream cap is charged only when every earlier rung admits.
fn decline(
    facts: AttemptFacts,
    window: RetryWindow,
    failure: &RetryFailure,
    wait: RetryWait,
    long_stream: &mut LongStreamReplayBudget,
) -> Option<ModelRetryDeclineReason> {
    use ModelRetryDeclineReason as Decline;
    let server_effect =
        facts.replay_safety == ReplaySafety::ServerEffect && !failure.point.proves_no_effect();
    if window.remaining.is_some_and(|left| left.is_zero()) {
        Some(Decline::Deadline)
    } else if let Some(established) = failure.loss.declined_reason {
        Some(established)
    } else if !window.turn_rooted && failure.cause != ModelRetryCause::Connect {
        Some(Decline::Workflow)
    } else if facts.hosted_effects_possible || server_effect {
        Some(Decline::ServerEffect)
    } else if wait == RetryWait::AdviceBeyondBudget {
        Some(Decline::AdviceBeyondBudget)
    } else if !long_stream.permits(facts.physical, failure.point, window.elapsed) {
        Some(Decline::Budget)
    } else {
        match wait.delay() {
            None => Some(Decline::Budget),
            Some(delay) => window
                .remaining
                .is_some_and(|left| delay >= left)
                .then_some(Decline::Deadline),
        }
    }
}

/// Parses `Retry-After` in whole seconds or HTTP-date form.
#[must_use]
pub fn retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        return value.parse::<u64>().ok().map(Duration::from_secs);
    }
    let date = httpdate::parse_http_date(value).ok()?;
    Some(
        date.duration_since(super::wall_now()?)
            .unwrap_or(Duration::ZERO),
    )
}
