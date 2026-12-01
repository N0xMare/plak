//! Shared wire protocols used by the provider adapters.

#[cfg(feature = "chat-completions")]
pub mod chat_completions;
#[cfg(feature = "messages")]
pub mod messages;
#[cfg(feature = "responses")]
pub mod responses;
