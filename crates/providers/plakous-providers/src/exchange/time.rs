//! Monotonic timing for shared family operations.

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
