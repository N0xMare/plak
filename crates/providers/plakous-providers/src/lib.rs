//! Provider adapters, protocol families, shared transport and authentication.

#![forbid(unsafe_code)]

#[cfg(feature = "anthropic")]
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
    not(feature = "hosted-retrieval"),
    any(
        feature = "anthropic",
        feature = "openai",
        feature = "openrouter",
        feature = "xai"
    )
))]
mod hosted_retrieval;
#[cfg(all(
    test,
    any(
        feature = "anthropic-native-auth",
        feature = "openai-native-auth",
        feature = "xai-native-auth",
    ),
))]
mod native_auth_fixture;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(feature = "openai-compat")]
pub mod openai_compat;
#[cfg(feature = "openrouter")]
pub mod openrouter;
#[cfg(feature = "transport")]
pub mod transport;
#[cfg(feature = "xai")]
pub mod xai;
