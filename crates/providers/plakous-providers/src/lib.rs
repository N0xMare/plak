//! Provider adapters, wire codecs, shared transport and authentication.

#![forbid(unsafe_code)]

#[cfg(feature = "auth")]
pub mod auth;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod codec;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod dispatch;
#[cfg(feature = "gateway-protocol")]
pub mod gateway;
/// Release-qualified retrieval tables, also without provider transports.
#[cfg(any(feature = "hosted-retrieval", feature = "dispatch"))]
pub mod hosted_retrieval;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod oauth;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod registry;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod routes;
#[cfg(all(
    feature = "dispatch",
    any(not(target_arch = "wasm32"), feature = "gateway-client")
))]
pub mod seam;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(feature = "responses", feature = "anthropic", feature = "auth-refresh")
))]
mod test_http;
#[cfg(feature = "transport")]
pub mod transport;
