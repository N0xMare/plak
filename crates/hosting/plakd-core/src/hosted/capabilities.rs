//! Route identity and catalog policy, independent of runtime construction.
//!
//! The binding vocabulary remains complete. This registry does not change
//! serialization or select a different route when an exact account is absent.

use crate::hosted::account::{Vertical, VerticalRoute as _};
use crate::hosted::binding::{PlatformProvider, ResolvedProtocol};
use plakous::model::HostedRetrievalTable;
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

/// Static route registry entry.
#[derive(Debug)]
pub struct RouteCapability {
    pub(crate) hosted_retrieval: Option<HostedRetrievalTable>,
    /// Canonical default-account prefix; named accounts retain this route.
    pub account: &'static str,
    pub(crate) aliases: &'static [&'static str],
    /// Authentication and model-construction family, never a fallback order.
    pub kind: RouteKind,
    /// `OpenRouter` resolves its wire from the explicit selection instead.
    pub(crate) protocol: Option<ResolvedProtocol>,
    /// Subscription-usage presentation label, absent on routes without one.
    pub usage_label: Option<&'static str>,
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

    /// Direct API identity only; gateway and subscription routes return `None`.
    #[must_use]
    pub const fn platform_provider(&self) -> Option<PlatformProvider> {
        match self.kind {
            RouteKind::Platform(provider) => Some(provider),
            RouteKind::Native(_) | RouteKind::OpenRouter => None,
        }
    }
}

const fn route(
    vertical: Vertical,
    aliases: &'static [&'static str],
    kind: RouteKind,
    protocol: Option<ResolvedProtocol>,
    hosted_retrieval: Option<HostedRetrievalTable>,
) -> RouteCapability {
    RouteCapability {
        account: vertical.as_str(),
        aliases,
        kind,
        protocol,
        usage_label: vertical.usage_label(),
        hosted_retrieval,
    }
}

pub(crate) static CODEX: RouteCapability = route(
    Vertical::Codex,
    &["codex", "chatgpt"],
    RouteKind::Native(NativeProvider::Codex),
    Some(ResolvedProtocol::Responses),
    Some(CODEX_HOSTED_RETRIEVAL),
);
pub(crate) static GROK: RouteCapability = route(
    Vertical::Grok,
    &["grok", "supergrok", "xai-oauth"],
    RouteKind::Native(NativeProvider::Xai),
    Some(ResolvedProtocol::Responses),
    Some(SUPERGROK_HOSTED_RETRIEVAL),
);
pub(crate) static CLAUDE: RouteCapability = route(
    Vertical::Claude,
    &["claude"],
    RouteKind::Native(NativeProvider::Claude),
    Some(ResolvedProtocol::Messages),
    Some(CLAUDE_OAUTH_HOSTED_RETRIEVAL),
);
pub(crate) static OPENAI: RouteCapability = route(
    Vertical::OpenAi,
    &["openai"],
    RouteKind::Platform(PlatformProvider::OpenAi),
    Some(ResolvedProtocol::Responses),
    Some(OPENAI_API_HOSTED_RETRIEVAL),
);
pub(crate) static XAI: RouteCapability = route(
    Vertical::XaiApi,
    &["xai-api"],
    RouteKind::Platform(PlatformProvider::Xai),
    Some(ResolvedProtocol::Responses),
    Some(XAI_API_HOSTED_RETRIEVAL),
);
pub(crate) static ANTHROPIC: RouteCapability = route(
    Vertical::Anthropic,
    &["anthropic"],
    RouteKind::Platform(PlatformProvider::Anthropic),
    Some(ResolvedProtocol::Messages),
    Some(ANTHROPIC_API_HOSTED_RETRIEVAL),
);
pub(crate) static OPENROUTER: RouteCapability = route(
    Vertical::OpenRouter,
    &["openrouter"],
    RouteKind::OpenRouter,
    None,
    Some(OPENROUTER_HOSTED_RETRIEVAL),
);
pub(crate) static OPENAI_COMPAT: RouteCapability = route(
    Vertical::OpenAiCompat,
    &["openai-compat"],
    RouteKind::Platform(PlatformProvider::OpenAiCompat),
    Some(ResolvedProtocol::Chat),
    None,
);

/// Catalog/credential presentation order, including native refresh order.
pub const ROUTES: &[&RouteCapability] = &[
    &CODEX,
    &GROK,
    &CLAUDE,
    &OPENAI,
    &XAI,
    &ANTHROPIC,
    &OPENROUTER,
    &OPENAI_COMPAT,
];

/// Parse an exact default or named account and return its route without
/// reading credentials. Invalid identities return `None`.
#[must_use]
pub fn for_account(account: &str) -> Option<&'static RouteCapability> {
    account
        .parse::<crate::hosted::account::AccountRef>()
        .ok()
        .map(|account| account.vertical().capability())
}

/// Native subscription routes in registry order; API routes are never included.
pub fn native_providers() -> impl Iterator<Item = NativeProvider> {
    ROUTES.iter().filter_map(|route| route.native_provider())
}

/// Complete, ungated account vocabulary used by frozen template bind hints.
pub fn account_ids() -> impl Iterator<Item = &'static str> {
    ROUTES
        .iter()
        .flat_map(|route| route.aliases.iter().copied())
}

pub use plakd_accounts::AccountAdmissionError;

/// Refuses invalid account syntax without choosing another route or reading credentials.
///
/// # Errors
/// Returns an unknown-account refusal for invalid syntax.
pub fn require(account: &str) -> Result<(), AccountAdmissionError> {
    account
        .parse::<crate::hosted::account::AccountRef>()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_accounts_never_acquire_a_route() {
        for account in [
            "openai/work/extra",
            "unknown",
            "",
            "xai",
            "codex/",
            "OPENAI",
        ] {
            assert_eq!(
                require(account),
                Err(AccountAdmissionError::UnknownAccount {
                    account: account.into()
                })
            );
        }
        for account in account_ids() {
            assert!(require(account).is_ok());
        }
    }

    #[test]
    fn registered_accounts_and_aliases_are_unique_and_exact() {
        let mut accounts = std::collections::BTreeSet::new();
        for route in ROUTES {
            assert!(route.aliases.contains(&route.account));
            if route.native_provider().is_some() {
                assert!(route.usage_label.is_some());
                assert!(route.protocol.is_some());
            }
            for alias in route.aliases {
                assert!(accounts.insert(*alias), "duplicate alias {alias}");
                assert!(std::ptr::eq(for_account(alias).unwrap(), *route));
            }
        }
        assert!(for_account("xai").is_none());
        assert!(for_account("CODEX").is_none());
        assert!(for_account(" codex").is_none());
    }

    #[test]
    fn native_order_and_platform_identity_coverage_are_complete() {
        assert_eq!(
            native_providers().collect::<Vec<_>>(),
            [
                NativeProvider::Codex,
                NativeProvider::Xai,
                NativeProvider::Claude,
            ]
        );
        for provider in [
            PlatformProvider::OpenAi,
            PlatformProvider::Anthropic,
            PlatformProvider::Xai,
        ] {
            assert_eq!(
                ROUTES
                    .iter()
                    .filter(|route| route.platform_provider() == Some(provider))
                    .count(),
                1
            );
        }
    }
}
