//! Monotonic timing and detached tasks for shared family operations.

/// Runs `work` as its own task and awaits its output. Dropping the caller
/// detaches the task instead of cancelling it, so a started credential claim
/// still completes and records its outcome. `None` is a task that ended
/// without output.
#[cfg(not(target_arch = "wasm32"))]
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    tokio::spawn(work).await.ok()
}

/// Runs `work` as its own task on the scoped host runtime, which has no Tokio
/// executor, and awaits its output. Dropping the caller detaches the task.
/// `None` is a task that ended without output.
///
/// # Panics
/// Outside an agent runtime scope.
#[cfg(target_arch = "wasm32")]
pub async fn detached<T: Send + 'static>(
    work: impl Future<Output = T> + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    drop(
        plakous_model::local_runtime::current().spawn(Box::pin(async move {
            let _ = sender.send(work.await);
        })),
    );
    receiver.await.ok()
}

#[cfg(target_arch = "wasm32")]
pub use Instant as FamilyInstant;
#[cfg(target_arch = "wasm32")]
pub use plakous_model::local_runtime::{Instant, sleep, sleep_until, timeout};
#[cfg(not(target_arch = "wasm32"))]
pub use std::time::Instant;
#[cfg(not(target_arch = "wasm32"))]
pub use tokio::time::{Instant as FamilyInstant, sleep, sleep_until, timeout};

/// Converts a family deadline to the clock used by the model boundary.
#[cfg(not(target_arch = "wasm32"))]
pub fn to_model(at: FamilyInstant) -> Instant {
    at.into_std()
}

/// Converts a family deadline to the clock used by the model boundary.
#[cfg(target_arch = "wasm32")]
pub const fn to_model(at: FamilyInstant) -> Instant {
    at
}

/// Converts a model deadline to the family clock.
#[cfg(not(target_arch = "wasm32"))]
pub fn from_model(at: Instant) -> FamilyInstant {
    FamilyInstant::from_std(at)
}

/// Converts a model deadline to the family clock.
#[cfg(target_arch = "wasm32")]
pub const fn from_model(at: Instant) -> FamilyInstant {
    at
}

/// UTC for HTTP-date interpretation, independent of elapsed time.
#[cfg(not(target_arch = "wasm32"))]
pub fn wall_now() -> Option<std::time::SystemTime> {
    Some(std::time::SystemTime::now())
}

/// UTC for HTTP-date interpretation. Unscoped local callers have no wall clock.
#[cfg(target_arch = "wasm32")]
pub fn wall_now() -> Option<std::time::SystemTime> {
    let now = plakous_model::local_runtime::wall_now()?;
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::new(now.seconds(), now.nanoseconds()))
}
