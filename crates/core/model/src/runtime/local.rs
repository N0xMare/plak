//! Scoped host runtime for shared code whose futures must remain Send.

use std::cell::RefCell;
use std::future::{Future, poll_fn};
use std::ops::{Add, Sub};
use std::sync::Arc;
use std::time::Duration;

use super::Runtime;
pub use super::local_timer::{AbortOnDrop, sleep_on};
use crate::{Clock, Timestamp};

#[derive(Clone)]
struct Binding {
    runtime: Arc<dyn Runtime + Send + Sync>,
    clock: Arc<dyn Clock>,
}

thread_local! {
    static CURRENT: RefCell<Option<Binding>> = const { RefCell::new(None) };
}

struct Restore(Option<Binding>);

impl Drop for Restore {
    fn drop(&mut self) {
        CURRENT.replace(self.0.take());
    }
}

/// Binds the runtime and an independent UTC clock each time the returned future is polled.
///
/// # Panics
/// Panics if the supplied clock reads from the runtime scope, as `SystemClock` does on wasm.
pub async fn scope<F: Future>(
    runtime: Arc<dyn Runtime + Send + Sync>,
    clock: Arc<dyn Clock>,
    future: F,
) -> F::Output {
    assert!(
        !clock.uses_scoped_wall_clock(),
        "runtime scope requires an independent host wall clock, not SystemClock"
    );
    let binding = Binding { runtime, clock };
    let mut future = std::pin::pin!(future);
    poll_fn(|cx| {
        let _restore = Restore(CURRENT.replace(Some(binding.clone())));
        future.as_mut().poll(cx)
    })
    .await
}

/// The runtime of the current agent.
///
/// # Panics
/// Outside an agent runtime scope.
pub fn current() -> Arc<dyn Runtime + Send + Sync> {
    CURRENT.with_borrow(|binding| {
        let Some(binding) = binding.as_ref() else {
            panic!("outside an agent runtime scope");
        };
        binding.runtime.clone()
    })
}

/// The independent UTC clock in the current host scope.
#[must_use]
pub fn clock() -> Option<Arc<dyn Clock>> {
    CURRENT.with_borrow(|binding| binding.as_ref().map(|binding| binding.clock.clone()))
}

/// Reads UTC in the current host scope, if one exists.
#[must_use]
pub fn wall_now() -> Option<Timestamp> {
    clock().map(|clock| clock.now())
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

/// Sleeps on the scoped runtime.
pub fn sleep(duration: Duration) -> impl Future<Output = ()> + Send {
    sleep_on(current().as_ref(), duration)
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
