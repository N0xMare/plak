//! Provider registry rows and their route-specific admission rules.

#[cfg(feature = "openai")]
pub mod codex_oauth;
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
