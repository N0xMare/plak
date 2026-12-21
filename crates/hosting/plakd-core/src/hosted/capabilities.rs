//! Route policy, independent of runtime construction.
//!
//! Account identity and its aliases are `plakd-accounts`' parser; this
//! registry adds each vertical's credential family, fixed wire and hosted
//! retrieval table. It never selects a different route when an exact account
//! is absent.

use crate::hosted::binding::{PlatformProvider, ResolvedProtocol};
use plakous::model::HostedRetrievalTable;
use plakous::model::HostedRetrievalTool::{self, WebFetch, WebSearch, XSearch};
use plakous::subscriptions::NativeProvider;

#[cfg(target_arch = "wasm32")]
use plakous::hosted_retrieval::{
    ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL, CODEX_HOSTED_RETRIEVAL,
    OPENAI_API_HOSTED_RETRIEVAL, OPENROUTER_HOSTED_RETRIEVAL, SUPERGROK_HOSTED_RETRIEVAL,
    XAI_API_HOSTED_RETRIEVAL,
};
#[cfg(not(target_arch = "wasm32"))]
use plakous::{
    anthropic::{ANTHROPIC_API_HOSTED_RETRIEVAL, CLAUDE_OAUTH_HOSTED_RETRIEVAL},
    openai::{CODEX_HOSTED_RETRIEVAL, OPENAI_API_HOSTED_RETRIEVAL},
    openrouter::OPENROUTER_HOSTED_RETRIEVAL,
    xai::{SUPERGROK_HOSTED_RETRIEVAL, XAI_API_HOSTED_RETRIEVAL},
};

/// Credential and model-construction family, independent of build admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteKind {
    /// Subscription OAuth and the provider's native model implementation.
    Native(NativeProvider),
    /// Direct API-key authentication with reviewed provider model facts.
    Platform(PlatformProvider),
    /// Gateway API-key authentication with separately selected wire semantics.
    OpenRouter,
}

/// Static route policy for one vertical.
#[derive(Debug)]
pub struct RouteCapability {
    pub(crate) hosted_retrieval: Option<HostedRetrievalTable>,
    /// Absent without a qualified image port; otherwise whether it takes size.
    pub(crate) image_size: Option<bool>,
    pub(crate) retrieval_ports: &'static [HostedRetrievalTool],
    /// Authentication and model-construction family, never a fallback order.
    pub kind: RouteKind,
    /// `OpenRouter` resolves its wire from the explicit selection instead.
    pub(crate) protocol: Option<ResolvedProtocol>,
}

impl RouteCapability {
    /// The route's fixed wire, if the operator cannot select it.
    #[must_use]
    pub const fn protocol(&self) -> Option<ResolvedProtocol> {
        self.protocol
    }

    /// Native identity only for subscription routes, never an API alias.
    #[must_use]
    pub const fn native_provider(&self) -> Option<NativeProvider> {
        match self.kind {
            RouteKind::Native(provider) => Some(provider),
            RouteKind::Platform(_) | RouteKind::OpenRouter => None,
        }
    }
}

pub(crate) static CODEX: RouteCapability = RouteCapability {
    kind: RouteKind::Native(NativeProvider::Codex),
    protocol: Some(ResolvedProtocol::Responses),
    hosted_retrieval: Some(CODEX_HOSTED_RETRIEVAL),
    image_size: Some(true),
    retrieval_ports: &[WebSearch],
};
pub(crate) static GROK: RouteCapability = RouteCapability {
    kind: RouteKind::Native(NativeProvider::Xai),
    protocol: Some(ResolvedProtocol::Responses),
    hosted_retrieval: Some(SUPERGROK_HOSTED_RETRIEVAL),
    image_size: Some(false),
    retrieval_ports: &[WebSearch, XSearch],
};
pub(crate) static CLAUDE: RouteCapability = RouteCapability {
    kind: RouteKind::Native(NativeProvider::Claude),
    protocol: Some(ResolvedProtocol::Messages),
    hosted_retrieval: Some(CLAUDE_OAUTH_HOSTED_RETRIEVAL),
    image_size: None,
    retrieval_ports: &[WebSearch, WebFetch],
};
pub(crate) static OPENAI: RouteCapability = RouteCapability {
    kind: RouteKind::Platform(PlatformProvider::OpenAi),
    protocol: Some(ResolvedProtocol::Responses),
    hosted_retrieval: Some(OPENAI_API_HOSTED_RETRIEVAL),
    image_size: Some(true),
    retrieval_ports: &[WebSearch],
};
pub(crate) static XAI: RouteCapability = RouteCapability {
    kind: RouteKind::Platform(PlatformProvider::Xai),
    protocol: Some(ResolvedProtocol::Responses),
    hosted_retrieval: Some(XAI_API_HOSTED_RETRIEVAL),
    image_size: Some(false),
    retrieval_ports: &[WebSearch, XSearch],
};
pub(crate) static ANTHROPIC: RouteCapability = RouteCapability {
    kind: RouteKind::Platform(PlatformProvider::Anthropic),
    protocol: Some(ResolvedProtocol::Messages),
    hosted_retrieval: Some(ANTHROPIC_API_HOSTED_RETRIEVAL),
    image_size: None,
    retrieval_ports: &[WebSearch, WebFetch],
};
pub(crate) static OPENROUTER: RouteCapability = RouteCapability {
    kind: RouteKind::OpenRouter,
    protocol: None,
    hosted_retrieval: Some(OPENROUTER_HOSTED_RETRIEVAL),
    image_size: None,
    retrieval_ports: &[WebSearch],
};
pub(crate) static OPENAI_COMPAT: RouteCapability = RouteCapability {
    kind: RouteKind::Platform(PlatformProvider::OpenAiCompat),
    protocol: Some(ResolvedProtocol::Chat),
    hosted_retrieval: None,
    image_size: None,
    retrieval_ports: &[],
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hosted::account::{Vertical, VerticalRoute as _};

    /// Exactly the subscription verticals construct natively, each on a fixed
    /// wire, and each direct API provider has one vertical.
    #[test]
    fn native_and_platform_identities_are_exact() {
        for vertical in Vertical::ALL {
            let route = vertical.capability();
            let native = match vertical {
                Vertical::Codex => Some(NativeProvider::Codex),
                Vertical::Grok => Some(NativeProvider::Xai),
                Vertical::Claude => Some(NativeProvider::Claude),
                _ => None,
            };
            assert_eq!(route.native_provider(), native, "{vertical:?}");
            assert!(native.is_none() || route.protocol().is_some());
        }
        for provider in [
            PlatformProvider::OpenAi,
            PlatformProvider::Anthropic,
            PlatformProvider::Xai,
        ] {
            let routes = Vertical::ALL
                .iter()
                .filter(|vertical| vertical.capability().kind == RouteKind::Platform(provider));
            assert_eq!(routes.count(), 1);
        }
    }
}
