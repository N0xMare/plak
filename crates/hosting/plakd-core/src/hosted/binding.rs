//! The vocabulary a hosted line is bound with: which wire family its route
//! speaks and which API account it bills.
//!
//! The operator-facing selections are the host protocol's own
//! [`plakd_wire_types::CompositionSelection`] and
//! [`plakd_wire_types::ProtocolSelection`].

use plakd_wire_types as wire;

/// Exact wire family after product resolution.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ResolvedProtocol {
    /// Chat-completions request and stream contract.
    Chat,
    /// Responses request and stream contract.
    Responses,
    /// Messages request and stream contract.
    Messages,
}

impl ResolvedProtocol {
    /// The wire an `OpenRouter` line speaks for its template's selection:
    /// `auto` resolves to chat, and an explicit choice keeps its wire. No
    /// network discovery or credential lookup runs.
    #[must_use]
    pub const fn for_selection(selection: wire::ProtocolSelection) -> Self {
        match selection {
            wire::ProtocolSelection::Auto | wire::ProtocolSelection::Chat => Self::Chat,
            wire::ProtocolSelection::Responses => Self::Responses,
            wire::ProtocolSelection::Messages => Self::Messages,
        }
    }
}

/// Separately billed, exact-origin API account selected by the product.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformProvider {
    /// `OpenAI` API-key account, independent of a `ChatGPT` subscription.
    OpenAi,
    /// Anthropic API-key account, independent of a Claude subscription.
    Anthropic,
    /// xAI API-key account, independent of a Grok subscription.
    Xai,
    /// Operator-configured OpenAI-compatible Chat endpoint.
    OpenAiCompat,
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
