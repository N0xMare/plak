//! Provider registry rows and their route-specific admission rules.

#[cfg(feature = "openai")]
pub mod codex_oauth;
#[cfg(feature = "openai")]
pub mod openai_api;
#[cfg(feature = "openai")]
mod openai_support;
