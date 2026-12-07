//! Local account identity, distinct from the vertical's model behavior. The
//! identity itself lives in `plakd-accounts`, which the credential gateway
//! shares; this module joins it to the route registry.

pub use plakd_accounts::{AccountName, AccountRef, Vertical};

use crate::hosted::capabilities::{self, RouteCapability};

/// A vertical's static route facts.
pub trait VerticalRoute {
    /// Static route facts; reading these does not perform capability admission.
    fn capability(self) -> &'static RouteCapability;
}

impl VerticalRoute for Vertical {
    fn capability(self) -> &'static RouteCapability {
        route(self)
    }
}

/// [`VerticalRoute::capability`] for const contexts.
#[must_use]
pub const fn route(vertical: Vertical) -> &'static RouteCapability {
    match vertical {
        Vertical::Claude => &capabilities::CLAUDE,
        Vertical::Codex => &capabilities::CODEX,
        Vertical::Grok => &capabilities::GROK,
        Vertical::Anthropic => &capabilities::ANTHROPIC,
        Vertical::OpenAi => &capabilities::OPENAI,
        Vertical::XaiApi => &capabilities::XAI,
        Vertical::OpenRouter => &capabilities::OPENROUTER,
        Vertical::OpenAiCompat => &capabilities::OPENAI_COMPAT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The identity's prefix and the registry's account are one vocabulary,
    /// and a named account keeps its default's route.
    #[test]
    fn every_vertical_names_its_registered_route() {
        for vertical in Vertical::ALL {
            assert_eq!(vertical.capability().account, vertical.as_str());
            assert!(std::ptr::eq(
                capabilities::for_account(vertical.as_str()).unwrap(),
                vertical.capability()
            ));
            if vertical != Vertical::OpenAiCompat {
                let named = format!("{}/work", vertical.as_str());
                assert!(std::ptr::eq(
                    capabilities::for_account(&named).unwrap(),
                    vertical.capability()
                ));
            }
        }
    }
}
