//! Hosted runner channels on the Workers platform: a WebSocket leg on the
//! machine's runner-link object, reached through the cross-script Durable
//! Object binding, carrying the pinned edge carrier. The relay sees only
//! ciphertext and holds no endpoint key.

pub mod carrier;
pub mod leg;

#[cfg(target_arch = "wasm32")]
mod channel;
#[cfg(target_arch = "wasm32")]
pub use channel::{RelayHost, RunnerConfig, version};
