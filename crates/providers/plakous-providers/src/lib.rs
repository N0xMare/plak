//! Provider adapters, protocol families, shared transport and authentication.

#![forbid(unsafe_code)]

#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "anthropic"
))]
pub mod anthropic;
#[cfg(feature = "auth")]
pub mod auth;
#[cfg(feature = "exchange")]
pub mod exchange;
pub mod families;
#[cfg(feature = "gateway-protocol")]
pub mod gateway;
/// Release-qualified retrieval tables without provider transports.
#[cfg(feature = "hosted-retrieval")]
pub mod hosted_retrieval;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(
        feature = "anthropic-native-auth",
        feature = "openai-native-auth",
        feature = "xai-native-auth",
    ),
))]
mod native_auth_fixture;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "openai-compat"
))]
pub mod openai_compat;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "openrouter"
))]
pub mod openrouter;
#[cfg(all(
    test,
    not(target_arch = "wasm32"),
    any(feature = "responses", feature = "anthropic", feature = "auth-refresh")
))]
mod test_http;
#[cfg(feature = "transport")]
pub mod transport;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    feature = "xai"
))]
pub mod xai;
