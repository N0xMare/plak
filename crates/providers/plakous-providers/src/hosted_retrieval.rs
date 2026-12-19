//! Hosted retrieval support per route: web fetch, web search and X search.
//! A row moves to `Supported` only with a reviewed live qualification.

use plakous_model::{HostedRetrievalSupport, HostedRetrievalTable};

/// Claude subscription (OAuth Messages) route.
pub const CLAUDE_OAUTH_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
);

/// Anthropic API (Messages) route.
pub const ANTHROPIC_API_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
);

/// `ChatGPT` subscription (Codex Responses) route.
pub const CODEX_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
    HostedRetrievalSupport::NOT_OFFERED,
);

/// `OpenAI` API (Responses) route.
pub const OPENAI_API_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
    HostedRetrievalSupport::NOT_OFFERED,
);

/// `OpenRouter` route, every wire.
pub const OPENROUTER_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
    HostedRetrievalSupport::NOT_OFFERED,
);

/// `SuperGrok` subscription route.
pub const SUPERGROK_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
    HostedRetrievalSupport::Supported,
);

/// xAI API route.
pub const XAI_API_HOSTED_RETRIEVAL: HostedRetrievalTable = HostedRetrievalTable::new(
    HostedRetrievalSupport::Supported,
    HostedRetrievalSupport::NOT_OFFERED,
    HostedRetrievalSupport::Supported,
);
