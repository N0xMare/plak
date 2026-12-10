//! Hosted runner channels on the Workers platform: a WebSocket leg on the
//! machine's runner-link object, reached through the cross-script Durable
//! Object binding, carrying the pinned edge carrier. The relay sees only
//! ciphertext and holds no endpoint key.

pub mod carrier;
pub mod leg;
// One edge policy for both carrier ends; the native runner owns the file.
#[path = "../../../../crates/hosting/plakd-runner/src/edge/policy.rs"]
mod policy;

#[cfg(target_arch = "wasm32")]
mod channel;
#[cfg(target_arch = "wasm32")]
mod directories;
#[cfg(target_arch = "wasm32")]
mod workspace;
#[cfg(target_arch = "wasm32")]
mod workspace_view;
#[cfg(target_arch = "wasm32")]
pub use channel::{RelayHost, RunnerConfig, version};
