#[cfg(not(feature = "anthropic"))]
#[path = "anthropic/hosted_support.rs"]
mod anthropic;
#[cfg(not(feature = "openai"))]
#[path = "routes/openai_support.rs"]
mod openai;
#[cfg(not(feature = "openrouter"))]
#[path = "routes/openrouter_support.rs"]
mod openrouter;
#[cfg(not(feature = "xai"))]
#[path = "routes/xai_hosted.rs"]
mod xai;

#[cfg(feature = "anthropic")]
pub use crate::anthropic::{ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL};
#[cfg(feature = "openrouter")]
pub use crate::routes::openrouter::OPENROUTER_HOSTED_RETRIEVAL;
#[cfg(feature = "xai")]
pub use crate::routes::xai_hosted::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL};
#[cfg(feature = "openai")]
pub use crate::routes::{
    codex_oauth::CODEX_HOSTED_RETRIEVAL, openai_api::OPENAI_API_HOSTED_RETRIEVAL,
};
#[cfg(not(feature = "anthropic"))]
pub use anthropic::{ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL};
#[cfg(not(feature = "openai"))]
pub use openai::{CODEX_HOSTED_RETRIEVAL, OPENAI_API_HOSTED_RETRIEVAL};
#[cfg(not(feature = "openrouter"))]
pub use openrouter::OPENROUTER_HOSTED_RETRIEVAL;
#[cfg(not(feature = "xai"))]
pub use xai::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL};
