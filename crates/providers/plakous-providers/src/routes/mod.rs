//! One file per route: its static [`RouteSpec`](crate::registry::RouteSpec)
//! row, the hooks unique to it and its thin connectors.

#[cfg(feature = "anthropic")]
pub mod anthropic_api;
#[cfg(feature = "anthropic")]
pub mod claude_cch;
#[cfg(feature = "anthropic")]
pub mod claude_oauth;
#[cfg(feature = "anthropic")]
pub mod claude_usage;
#[cfg(feature = "openai")]
pub mod codex_oauth;
#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
pub(crate) mod custodied;
#[cfg(feature = "openai")]
pub mod openai_api;
#[cfg(feature = "openai-compat")]
pub mod openai_compat;
#[cfg(feature = "openrouter")]
pub mod openrouter;
#[cfg(any(feature = "openai", feature = "xai"))]
mod platform;
#[cfg(feature = "xai")]
pub mod supergrok_oauth;
#[cfg(feature = "xai")]
pub mod xai_api;
