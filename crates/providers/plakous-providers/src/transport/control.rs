#[cfg(target_arch = "wasm32")]
pub(crate) use plakous_model::local_runtime::Instant;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::Instant;

use tokio::sync::Notify;

/// A clonable, race-free cancellation signal for one or more exchanges.
#[derive(Clone, Default)]
pub struct CancellationToken {
    inner: Arc<CancellationInner>,
}

#[derive(Default)]
struct CancellationInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancellationToken {
    /// Creates a token in the non-cancelled state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels this token and wakes all current waiters.
    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::AcqRel) {
            self.inner.notify.notify_waiters();
        }
    }

    /// Returns whether cancellation has been requested.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }

    /// Waits for cancellation, including cancellation before this call.
    #[cfg(target_arch = "wasm32")]
    pub async fn host_cancelled(&self) {
        self.cancelled().await;
    }

    pub(in crate::transport) async fn cancelled(&self) {
        loop {
            let notified = self.inner.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

impl fmt::Debug for CancellationToken {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CancellationToken")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// Cancellation and an absolute deadline for one physical exchange.
///
/// A [`Self::new`] or [`Self::with_cancellation`] deadline bounds the whole
/// exchange, body included. A [`Self::streaming`] deadline bounds the exchange
/// only up to its response head; after that each body pull is bounded by the
/// client's `response_body_timeout` alone, which restarts on every received
/// frame, so a stream that keeps making progress has no absolute cap.
#[derive(Clone, Debug)]
pub struct ExchangeControl {
    cancellation: CancellationToken,
    deadline: Instant,
    body_deadline: Option<Instant>,
    fresh_connection: bool,
    #[cfg(feature = "gateway-client")]
    exact_fence: bool,
    #[cfg(feature = "gateway-client")]
    resumable: bool,
    #[cfg(feature = "gateway-client")]
    relay_deadline: Option<Instant>,
    #[cfg(feature = "gateway-client")]
    dispatch_fence: Option<plakous_model::ModelDispatchFence>,
    #[cfg(feature = "gateway-client")]
    dispatch_parking: Option<plakous_model::ModelDispatchParking>,
}

impl ExchangeControl {
    /// Creates control state with a new cancellation token.
    #[must_use]
    pub fn new(deadline: Instant) -> Self {
        Self::with_cancellation(deadline, CancellationToken::new())
    }

    /// Creates control state using a caller-owned cancellation token.
    #[must_use]
    pub const fn with_cancellation(deadline: Instant, cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            deadline,
            body_deadline: Some(deadline),
            fresh_connection: false,
            #[cfg(feature = "gateway-client")]
            exact_fence: false,
            #[cfg(feature = "gateway-client")]
            resumable: false,
            #[cfg(feature = "gateway-client")]
            relay_deadline: None,
            #[cfg(feature = "gateway-client")]
            dispatch_fence: None,
            #[cfg(feature = "gateway-client")]
            dispatch_parking: None,
        }
    }

    /// Creates streaming control: `deadline` bounds connection setup, request
    /// write and the response head; the response body is bounded only by the
    /// per-pull idle timeout and cancellation.
    #[must_use]
    pub const fn streaming(deadline: Instant, cancellation: CancellationToken) -> Self {
        Self {
            cancellation,
            deadline,
            body_deadline: None,
            fresh_connection: false,
            #[cfg(feature = "gateway-client")]
            exact_fence: false,
            #[cfg(feature = "gateway-client")]
            resumable: false,
            #[cfg(feature = "gateway-client")]
            relay_deadline: None,
            #[cfg(feature = "gateway-client")]
            dispatch_fence: None,
            #[cfg(feature = "gateway-client")]
            dispatch_parking: None,
        }
    }

    /// Adds a genuine caller hard deadline without extending the head budget.
    #[must_use]
    pub const fn with_body_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.body_deadline = deadline;
        self
    }

    /// Refuse a changed gateway fence instead of using a newer generation.
    #[cfg(feature = "gateway-client")]
    #[must_use]
    pub const fn with_exact_fence(mut self) -> Self {
        self.exact_fence = true;
        self
    }

    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) const fn exact_fence(&self) -> bool {
        self.exact_fence
    }

    /// Opts an ordinary model round into live delivery when the gateway speaks v3.
    #[cfg(feature = "gateway-client")]
    #[must_use]
    pub const fn with_resumable_relay(mut self) -> Self {
        self.resumable = true;
        self
    }

    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) const fn resumable(&self) -> bool {
        self.resumable
    }

    /// Installs the runtime's durable pre-send acknowledgement.
    #[cfg(feature = "gateway-client")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_dispatch_fence(mut self, fence: Option<plakous_model::ModelDispatchFence>) -> Self {
        self.dispatch_fence = fence;
        self
    }

    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) const fn dispatch_fence(
        &self,
    ) -> Option<&plakous_model::ModelDispatchFence> {
        self.dispatch_fence.as_ref()
    }

    /// Installs the caller's meter of time parked before anything was sent.
    /// With one, a busy gateway is asked again after a pause instead of
    /// failing the exchange, and the head deadline moves later by the wait.
    #[cfg(feature = "gateway-client")]
    #[must_use]
    pub fn with_dispatch_parking(
        mut self,
        parking: Option<plakous_model::ModelDispatchParking>,
    ) -> Self {
        self.dispatch_parking = parking;
        self
    }

    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) const fn dispatch_parking(
        &self,
    ) -> Option<&plakous_model::ModelDispatchParking> {
        self.dispatch_parking.as_ref()
    }

    /// Moves the head deadline later by `parked`, time in which nothing was
    /// sent. The body deadline is the caller's hard deadline and stays.
    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) fn parked_by(mut self, parked: std::time::Duration) -> Self {
        self.deadline = self.deadline.checked_add(parked).unwrap_or(self.deadline);
        self
    }

    #[cfg(all(feature = "gateway-client", feature = "exchange"))]
    pub(crate) const fn with_relay_deadline(mut self, deadline: Option<Instant>) -> Self {
        self.relay_deadline = deadline;
        self
    }

    #[cfg(feature = "gateway-client")]
    pub(in crate::transport) fn relay_deadline(&self) -> Option<Instant> {
        self.body_deadline
            .into_iter()
            .chain(self.relay_deadline)
            .min()
    }

    /// Bypasses idle pool checkout for this exchange without changing the
    /// client's identity or preventing clean check-in of the new connection.
    #[must_use]
    pub const fn with_fresh_connection(mut self, fresh: bool) -> Self {
        self.fresh_connection = fresh;
        self
    }

    #[cfg(any(
        not(target_arch = "wasm32"),
        feature = "gateway-client",
        feature = "exchange"
    ))]
    pub(in crate::transport) const fn fresh_connection(&self) -> bool {
        self.fresh_connection
    }

    /// Returns the absolute deadline that also bounds the response body, if any.
    #[must_use]
    pub const fn body_deadline(&self) -> Option<Instant> {
        self.body_deadline
    }

    /// Returns the cancellation token.
    #[must_use]
    pub const fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// Returns the absolute deadline for the exchange up to its response head.
    #[must_use]
    pub const fn deadline(&self) -> Instant {
        self.deadline
    }
}
