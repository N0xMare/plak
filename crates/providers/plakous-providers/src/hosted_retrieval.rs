#[cfg(any(feature = "hosted-retrieval", feature = "anthropic"))]
#[path = "anthropic/hosted_support.rs"]
mod anthropic;
#[cfg(any(feature = "hosted-retrieval", feature = "openai"))]
#[path = "openai/hosted_support.rs"]
mod openai;
#[cfg(any(feature = "hosted-retrieval", feature = "openrouter"))]
#[path = "openrouter/hosted_support.rs"]
mod openrouter;
#[cfg(any(feature = "hosted-retrieval", feature = "xai"))]
#[path = "xai/hosted_support.rs"]
mod xai;

#[cfg(any(feature = "hosted-retrieval", feature = "anthropic"))]
pub use anthropic::{ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL};
#[cfg(any(feature = "hosted-retrieval", feature = "openai"))]
pub use openai::{CODEX_HOSTED_RETRIEVAL, OPENAI_API_HOSTED_RETRIEVAL};
#[cfg(any(feature = "hosted-retrieval", feature = "openrouter"))]
pub use openrouter::OPENROUTER_HOSTED_RETRIEVAL;
#[cfg(any(feature = "hosted-retrieval", feature = "xai"))]
pub use xai::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL};
