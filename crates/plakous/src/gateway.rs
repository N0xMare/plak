//! The credential gateway seam: custody, the protocol, the relay client and
//! the remote custodian, each provider's upstream pins, and the relay server
//! core over local custody (`server`).

pub use plakous_providers::auth::custody;
pub use plakous_providers::gateway::protocol;
/// Every compiled route row: its account kind, authentication and the exact
/// upstream pins its credential may reach, as a gateway custodies them.
#[cfg(all(
    feature = "gateway",
    any(
        feature = "anthropic",
        feature = "openai",
        feature = "xai",
        feature = "openrouter",
        feature = "openai-compat",
        feature = "claude",
        feature = "codex",
        feature = "grok",
    )
))]
pub use plakous_providers::registry::{AuthSpec, ROUTES, RouteSpec};
pub use plakous_providers::transport::SensitiveBytes;
#[cfg(not(target_arch = "wasm32"))]
pub use plakous_providers::transport::relay::{GatewayEndpoint, InMemoryGateway};
pub use plakous_providers::transport::relay::{RelayCallError, RelayClient};

mod client;
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
mod credential_probe;
mod http;
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
pub mod server;
#[cfg(all(test, feature = "gateway", feature = "codex"))]
pub(crate) mod test_upstream;

pub use client::{CustodiedKeySource, GatewayCustody};
pub use http::{GatewayHttpTransport, MCP_ACCOUNT_PREFIX, mcp_account, mcp_pin_binding};
pub(crate) const CONFIGURED_POST_BINDING: &str = "configured_post_binding";
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
pub use credential_probe::CredentialProbeFailure;

/// Each compiled provider's exact upstream pins and credential header names.
pub mod pins {
    /// Anthropic Platform and Claude subscription rows.
    #[cfg(any(feature = "anthropic", feature = "claude"))]
    pub mod anthropic {
        pub use plakous_providers::routes::anthropic_api::{
            ANTHROPIC_API_CREDENTIAL_HEADERS, ANTHROPIC_API_UPSTREAM_PINS,
        };
        pub use plakous_providers::routes::claude_oauth::{
            CLAUDE_CREDENTIAL_HEADERS, CLAUDE_UPSTREAM_PINS,
        };
    }
    /// OpenAI Platform and Codex subscription rows.
    #[cfg(any(feature = "openai", feature = "codex"))]
    pub mod openai {
        pub use plakous_providers::routes::codex_oauth::CODEX_CREDENTIAL_HEADERS;
        #[cfg(not(target_arch = "wasm32"))]
        pub use plakous_providers::routes::codex_oauth::CODEX_UPSTREAM_PINS;
        pub use plakous_providers::routes::openai_api::OPENAI_API_CREDENTIAL_HEADERS;
        pub use plakous_providers::routes::openai_api::OPENAI_API_UPSTREAM_PINS;
    }
    /// OpenRouter rows.
    #[cfg(feature = "openrouter")]
    pub mod openrouter {
        pub use plakous_providers::routes::openrouter::{
            OPENROUTER_CREDENTIAL_HEADERS, OPENROUTER_UPSTREAM_PINS,
        };
    }
    /// Amp Threads API v2 rows for a custodied Amp token.
    #[cfg(feature = "external-agents")]
    pub mod amp {
        pub use crate::external_agents::pins::{AMP_CREDENTIAL_HEADERS, AMP_UPSTREAM_PINS};
    }
    /// xAI Platform and SuperGrok subscription rows.
    #[cfg(any(feature = "xai", feature = "grok"))]
    pub mod xai {
        pub use plakous_providers::routes::supergrok_oauth::{
            CREDENTIAL_HEADERS as SUPERGROK_CREDENTIAL_HEADERS,
            UPSTREAM_PINS as SUPERGROK_UPSTREAM_PINS,
        };
        pub use plakous_providers::routes::xai_api::{
            CREDENTIAL_HEADERS as XAI_API_CREDENTIAL_HEADERS,
            UPSTREAM_PINS as XAI_API_UPSTREAM_PINS,
        };
    }
}
