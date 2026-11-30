//! Scoped host runtime for shared code whose futures must remain Send.

use std::future::Future;
use std::ops::{Add, Sub};
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{AbortHandle, Abortable};
use tokio::sync::oneshot;

use super::Runtime;
use crate::{Clock, Timestamp};

tokio::task_local! {
    static CURRENT: Arc<dyn Runtime + Send + Sync>;
    static UTC: Arc<dyn Clock>;
}

/// Binds the runtime each time the returned future is polled.
pub async fn scope<F: Future>(
    runtime: Arc<dyn Runtime + Send + Sync>,
    clock: Arc<dyn Clock>,
    future: F,
) -> F::Output {
    CURRENT.scope(runtime, UTC.scope(clock, future)).await
}

/// The runtime of the current agent.
///
/// # Panics
/// Outside an agent runtime scope.
pub fn current() -> Arc<dyn Runtime + Send + Sync> {
    CURRENT.with(Arc::clone)
}

/// The independent UTC clock in the current host scope.
#[must_use]
pub fn clock() -> Option<Arc<dyn Clock>> {
    UTC.try_with(Arc::clone).ok()
}

/// Reads UTC in the current host scope, if one exists.
#[must_use]
pub fn wall_now() -> Option<Timestamp> {
    UTC.try_with(|clock| clock.now()).ok()
}

/// Aborts an owned local task on drop.
pub struct AbortOnDrop(pub AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// An instant on the scoped runtime's clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Instant(Duration);

impl Instant {
    /// Reads the current scoped runtime's monotonic clock.
    pub fn now() -> Self {
        Self(current().now())
    }

    /// Whether this deadline elapsed on the runtime that created it.
    #[must_use]
    pub fn elapsed_on(self, runtime: &(dyn Runtime + Send + Sync)) -> bool {
        runtime.now() >= self.0
    }

    /// Time since an earlier reading in the same scope.
    pub fn saturating_duration_since(self, earlier: Self) -> Duration {
        self.0.saturating_sub(earlier.0)
    }

    /// Time since this reading.
    pub fn elapsed(self) -> Duration {
        Self::now().saturating_duration_since(self)
    }

    /// Adds a duration if representable.
    pub fn checked_add(self, duration: Duration) -> Option<Self> {
        self.0.checked_add(duration).map(Self)
    }
}

impl Add<Duration> for Instant {
    type Output = Self;
    fn add(self, duration: Duration) -> Self {
        Self(self.0.saturating_add(duration))
    }
}

impl Sub for Instant {
    type Output = Duration;
    fn sub(self, earlier: Self) -> Duration {
        self.saturating_duration_since(earlier)
    }
}

/// A cancellable Send waiter for a host-local timer.
pub fn sleep_on(
    runtime: Arc<dyn Runtime + Send + Sync>,
    duration: Duration,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
    let (elapsed, waiter) = oneshot::channel();
    let (abort, registration) = AbortHandle::new_pair();
    let timer = runtime.sleep(duration);
    drop(runtime.spawn(Box::pin(async move {
        if Abortable::new(timer, registration).await.is_ok() {
            let _ = elapsed.send(());
        }
    })));
    let guard = AbortOnDrop(abort);
    Box::pin(async move {
        let _guard = guard;
        let _ = waiter.await;
    })
}

/// Sleeps on the scoped runtime.
pub fn sleep(duration: Duration) -> impl Future<Output = ()> + Send {
    sleep_on(current(), duration)
}

/// Sleeps until the scoped monotonic deadline.
pub fn sleep_until(deadline: Instant) -> impl Future<Output = ()> + Send {
    sleep(deadline.saturating_duration_since(Instant::now()))
}

/// An injected timer elapsed first.
#[derive(Debug)]
pub struct Elapsed;

/// Times out a future using the scoped runtime.
pub async fn timeout<F: Future>(duration: Duration, future: F) -> Result<F::Output, Elapsed> {
    use futures_util::future::{Either, select};
    match select(Box::pin(future), Box::pin(sleep(duration))).await {
        Either::Left((value, _)) => Ok(value),
        Either::Right(_) => Err(Elapsed),
    }
}
