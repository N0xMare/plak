//! The credential gateway seam: custody, the protocol, the relay client and
//! the remote custodian, each provider's upstream pins, and the relay server
//! core over local custody (`server`).

#[cfg(target_arch = "wasm32")]
pub use plakous_model::local_runtime::Instant;
pub use plakous_providers::auth::custody;
pub use plakous_providers::gateway::protocol;
pub use plakous_providers::transport::SensitiveBytes;
#[cfg(not(target_arch = "wasm32"))]
pub use plakous_providers::transport::relay::{GatewayEndpoint, InMemoryGateway};
pub use plakous_providers::transport::relay::{
    MAX_FENCE_REPREPARATIONS, RelayCallError, RelayClient, custodied_placeholder,
};
#[cfg(target_arch = "wasm32")]
pub use plakous_providers::transport::relay::{RelayBodyFrame, RelayResponse};
#[cfg(target_arch = "wasm32")]
pub use plakous_providers::transport::{ExchangeControl, Limits, Origin, Request};

#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
mod api_canary;
mod client;
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
mod credential_probe;
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
pub mod server;
#[cfg(all(test, feature = "gateway", feature = "codex"))]
pub(crate) mod test_upstream;

#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
pub use api_canary::{ApiCanaryFailure, PreparedApiCanary};
pub use client::{CustodiedKeySource, GatewayCustody};
#[cfg(any(
    feature = "gateway",
    all(target_arch = "wasm32", feature = "openai-compat")
))]
pub(crate) const CONFIGURED_POST_BINDING: &str = "configured_post_binding";
#[cfg(all(feature = "gateway", not(target_arch = "wasm32")))]
pub use credential_probe::CredentialProbeFailure;

/// Each compiled provider's exact upstream pins and credential header names.
pub mod pins {
    /// Anthropic Platform and Claude subscription rows.
    #[cfg(any(feature = "anthropic", feature = "claude"))]
    pub mod anthropic {
        pub use plakous_providers::anthropic::{
            ANTHROPIC_API_CREDENTIAL_HEADERS, ANTHROPIC_API_UPSTREAM_PINS,
            CLAUDE_CREDENTIAL_HEADERS, CLAUDE_UPSTREAM_PINS,
        };
    }
    /// OpenAI Platform and Codex subscription rows.
    #[cfg(any(feature = "openai", feature = "codex"))]
    pub mod openai {
        pub use plakous_providers::openai::{
            CODEX_CREDENTIAL_HEADERS, OPENAI_API_CREDENTIAL_HEADERS,
        };
        #[cfg(not(target_arch = "wasm32"))]
        pub use plakous_providers::openai::{CODEX_UPSTREAM_PINS, OPENAI_API_UPSTREAM_PINS};
    }
    /// OpenRouter rows.
    #[cfg(feature = "openrouter")]
    pub mod openrouter {
        pub use plakous_providers::openrouter::{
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
        pub use plakous_providers::xai::{
            SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_UPSTREAM_PINS, XAI_API_CREDENTIAL_HEADERS,
            XAI_API_UPSTREAM_PINS,
        };
    }
}
