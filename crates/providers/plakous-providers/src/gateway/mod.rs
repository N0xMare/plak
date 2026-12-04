//! Credential relay and administration framing, with provider-owned check reads.

#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
pub mod probe;
pub mod protocol;
