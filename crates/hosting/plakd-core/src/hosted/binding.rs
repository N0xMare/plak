//! The vocabulary a hosted line is bound with: which composition the model
//! may use and which wire family its route speaks.
//!
//! The operator-facing selections are the host protocol's own
//! [`plakd_wire_types::CompositionSelection`] and
//! [`plakd_wire_types::ProtocolSelection`]. The composition type here adds
//! the stored spellings older records still hold.

use plakd_wire_types as wire;
use serde::{Deserialize, Serialize};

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

/// Plak-owned choice of how the model may compose canonical product tools.
/// It decodes as [`Self::parse`] reads, so the records and exports that
/// hold a retired token stay readable.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(try_from = "String", into = "wire::CompositionSelection")]
pub enum CompositionSelection {
    /// Present canonical tools directly, without an evaluator wrapper.
    Direct,
    /// The versioned Plakous-recommended tool presentation for the bound
    /// provider/model, resolved once at attach and pinned for the session.
    #[default]
    FollowCatalog,
    /// JavaScript Code Mode on djs (`exec`/`wait`), on every vertical.
    CodeModeJs,
    /// Python Code Mode on micro-monty (`exec`/`wait`), on every vertical.
    CodeModePy,
}

impl From<CompositionSelection> for wire::CompositionSelection {
    fn from(value: CompositionSelection) -> Self {
        match value {
            CompositionSelection::Direct => Self::Direct,
            CompositionSelection::FollowCatalog => Self::FollowCatalog,
            CompositionSelection::CodeModeJs => Self::CodeModeJs,
            CompositionSelection::CodeModePy => Self::CodeModePy,
        }
    }
}

impl From<wire::CompositionSelection> for CompositionSelection {
    fn from(value: wire::CompositionSelection) -> Self {
        match value {
            wire::CompositionSelection::Direct => Self::Direct,
            wire::CompositionSelection::FollowCatalog => Self::FollowCatalog,
            wire::CompositionSelection::CodeModeJs => Self::CodeModeJs,
            wire::CompositionSelection::CodeModePy => Self::CodeModePy,
        }
    }
}

impl CompositionSelection {
    /// Stable explicit operator/config token, not the resolved runtime profile.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        wire::CompositionSelection::from(self).as_str()
    }

    /// A persisted token: a current one, or a retired one a stored format
    /// still holds, read as the Code Mode runtime that replaced it. A Tree's
    /// `sessions` row spells `js-ptc` and `py-ptc`, since its CHECK predates
    /// the Code Mode names, and a version-15 session export written before
    /// them spells `native-ptc`, `js-ptc`, `py-ptc` or `py-sdk`. Settings
    /// spell the wire type, which refuses them all.
    ///
    /// # Errors
    /// Refuses unknown tokens rather than choosing a default.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "native-ptc" | "js-ptc" => Ok(Self::CodeModeJs),
            "py-ptc" | "py-sdk" => Ok(Self::CodeModePy),
            _ => wire::CompositionSelection::parse(value)
                .map(Self::from)
                .ok_or_else(|| {
                    "composition must be direct|plakous-default|code-mode-js|code-mode-py"
                        .to_owned()
                }),
        }
    }
}

impl TryFrom<String> for CompositionSelection {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        Self::parse(&value)
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
