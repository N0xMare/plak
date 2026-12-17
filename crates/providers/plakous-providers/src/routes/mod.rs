//! Provider registry rows and their route-specific admission rules.

#[cfg(feature = "openai")]
pub mod codex_oauth;
#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
mod custodied;
#[cfg(feature = "openai")]
pub mod openai_api;
#[cfg(feature = "openai-compat")]
pub mod openai_compat;
#[cfg(feature = "openai")]
mod openai_support;
#[cfg(feature = "openrouter")]
pub mod openrouter;
#[cfg(feature = "openrouter")]
mod openrouter_support;
#[cfg(feature = "xai")]
pub mod supergrok_oauth;
#[cfg(feature = "xai")]
pub mod xai_api;
#[cfg(feature = "xai")]
pub(crate) mod xai_hosted;
