use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};
use std::time::Duration;

/// Time one model dispatch spent parked before anything was sent.
///
/// The runtime installs one per model operation. The transport adds each
/// stretch it waited without sending, such as a refused admission and the
/// pause before asking again; every deadline that runs until the response
/// starts moves later by the total. Clones share one total.
#[derive(Clone, Debug, Default)]
pub struct ModelDispatchParking(Arc<Mutex<Parked>>);

#[derive(Debug, Default)]
struct Parked {
    total: Duration,
    wakers: Vec<Waker>,
}

impl ModelDispatchParking {
    /// A meter with nothing parked.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Parked> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Adds `duration` to the parked total.
    pub fn park(&self, duration: Duration) {
        if duration.is_zero() {
            return;
        }
        let wakers = {
            let mut parked = self.lock();
            parked.total = parked.total.saturating_add(duration);
            std::mem::take(&mut parked.wakers)
        };
        for waker in wakers {
            waker.wake();
        }
    }

    /// The parked total so far.
    #[must_use]
    pub fn parked(&self) -> Duration {
        self.lock().total
    }

    /// Resolves once the total is no longer `seen`.
    fn changed_from(&self, seen: Duration) -> impl Future<Output = ()> + '_ {
        std::future::poll_fn(move |context| {
            let mut parked = self.lock();
            if parked.total != seen {
                return Poll::Ready(());
            }
            if !parked
                .wakers
                .iter()
                .any(|known| known.will_wake(context.waker()))
            {
                parked.wakers.push(context.waker().clone());
            }
            Poll::Pending
        })
    }

    /// Resolves once `expire(total)` resolves for the current parked total.
    /// Each change of the total drops the running expiry and starts it again
    /// for the new total, so a deadline built as `base + total` moves later.
    pub async fn expiry<F, E>(&self, mut expire: E)
    where
        E: FnMut(Duration) -> F,
        F: Future<Output = ()>,
    {
        loop {
            let total = self.parked();
            let expired = std::pin::pin!(expire(total));
            let changed = std::pin::pin!(self.changed_from(total));
            if let futures_util::future::Either::Left(_) =
                futures_util::future::select(expired, changed).await
            {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn park_adds_and_clones_share_one_total() {
        let parking = ModelDispatchParking::new();
        let clone = parking.clone();
        clone.park(Duration::from_secs(2));
        parking.park(Duration::ZERO);
        parking.park(Duration::from_millis(500));
        assert_eq!(parking.parked(), Duration::from_millis(2_500));
        assert_eq!(clone.parked(), Duration::from_millis(2_500));
    }

    #[test]
    fn expiry_restarts_for_each_new_total() {
        let parking = ModelDispatchParking::new();
        let started = std::cell::RefCell::new(Vec::new());
        let mut expiry = std::pin::pin!(parking.expiry(|total| {
            started.borrow_mut().push(total);
            let wait_for = total;
            async move {
                // Expires only once the total reached three seconds.
                if wait_for < Duration::from_secs(3) {
                    std::future::pending::<()>().await;
                }
            }
        }));
        let waker = Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        assert!(expiry.as_mut().poll(&mut context).is_pending());
        parking.park(Duration::from_secs(1));
        assert!(expiry.as_mut().poll(&mut context).is_pending());
        parking.park(Duration::from_secs(2));
        assert!(expiry.as_mut().poll(&mut context).is_ready());
        assert_eq!(
            *started.borrow(),
            [
                Duration::ZERO,
                Duration::from_secs(1),
                Duration::from_secs(3)
            ]
        );
    }
}
