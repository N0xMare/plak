//! The vocabulary a hosted session is bound with: which composition the model
//! may use, which `OpenRouter` wire carries it, and the exact target the
//! session was constructed against. Session-binding facts, not configuration:
//! `config.rs` parses `config.toml` into them and the session record persists
//! them, but neither owns their meaning.
//!
//! The operator-facing selections are the host protocol's own
//! [`plakd_wire_types::CompositionSelection`] and
//! [`plakd_wire_types::ProtocolSelection`]; the product types here add
//! the CLI/config parse rules and the resolution the wire binding records.

use plakd_wire_types as wire;
use serde::{Deserialize, Serialize};

// Keep conversions exhaustive in both directions. The wire types own the
// serialized labels; the product parsers add refusal diagnostics.
macro_rules! selection_wire {
    ($selection:ident, $($variant:ident),+) => {
        impl $selection {
            const fn wire(self) -> wire::$selection {
                match self { $(Self::$variant => wire::$selection::$variant),+ }
            }
        }

        impl From<$selection> for wire::$selection {
            fn from(value: $selection) -> Self {
                value.wire()
            }
        }

        impl From<wire::$selection> for $selection {
            fn from(value: wire::$selection) -> Self {
                match value { $(wire::$selection::$variant => Self::$variant),+ }
            }
        }
    };
}

/// Product-owned user selection. `Auto` is a construction-time choice, never
/// a runtime fallback list.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(from = "wire::ProtocolSelection", into = "wire::ProtocolSelection")]
pub enum ProtocolSelection {
    /// Resolve once under the versioned product rule, not at each request.
    #[default]
    Auto,
    /// Explicit chat-completions wire semantics.
    Chat,
    /// Explicit Responses wire semantics.
    Responses,
    /// Explicit Messages wire semantics.
    Messages,
}

selection_wire!(ProtocolSelection, Auto, Chat, Responses, Messages);

impl ProtocolSelection {
    /// Stable lowercase operator and persisted token, without alias expansion.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.wire().as_str()
    }

    /// Parse the closed lowercase token set without trimming or fallback.
    ///
    /// # Errors
    /// Refuses every token other than `auto`, `chat`, `responses` or `messages`.
    pub fn parse(value: &str) -> Result<Self, String> {
        wire::ProtocolSelection::parse(value)
            .map(Self::from)
            .ok_or_else(|| "protocol must be auto|chat|responses|messages".to_owned())
    }

    const fn resolved(self) -> ResolvedProtocol {
        match self {
            Self::Auto | Self::Chat => ResolvedProtocol::Chat,
            Self::Responses => ResolvedProtocol::Responses,
            Self::Messages => ResolvedProtocol::Messages,
        }
    }
}

/// Exact wire family after product resolution.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedProtocol {
    /// Chat-completions request and stream contract.
    Chat,
    /// Responses request and stream contract.
    Responses,
    /// Messages request and stream contract.
    Messages,
}

/// Identity of the one product wire-resolution rule used by binding resolution.
pub const WIRE_RESOLUTION_REVISION: &str = "plak-openrouter-wire-resolution-v1";

/// Reconstruction-complete selected and resolved wire binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WireBinding {
    /// Original operator choice, retained even when automatic resolution ran.
    pub selection: ProtocolSelection,
    /// One exact wire family used for reconstruction and execution.
    pub resolved: ResolvedProtocol,
    /// Rule identity that must equal this build's supported resolution rule.
    pub resolution_revision: String,
}

impl WireBinding {
    /// Freeze the current resolution rule: `Auto` resolves to chat, and explicit
    /// choices retain their wire. No network discovery or credential lookup runs.
    #[must_use]
    pub fn resolve(selection: ProtocolSelection) -> Self {
        Self {
            selection,
            resolved: selection.resolved(),
            resolution_revision: WIRE_RESOLUTION_REVISION.to_owned(),
        }
    }

    /// Check that both the resolution rule and its result can be reconstructed.
    ///
    /// # Errors
    /// Refuses an unsupported revision or a result contradicting the selection.
    pub fn validate(&self) -> Result<(), String> {
        if self.resolution_revision != WIRE_RESOLUTION_REVISION {
            return Err("wire binding has an unsupported resolution revision".to_owned());
        }
        if self.selection.resolved() != self.resolved {
            return Err("wire binding contradicts its selected protocol".to_owned());
        }
        Ok(())
    }
}

/// Product-owned `OpenRouter` endpoint/fallback policy.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum OpenRouterRoutingSelection {
    /// Let the gateway choose its backend; the host adds no endpoint fallback list.
    GatewayManaged,
}

/// Separately billed, exact-origin API account selected by the product.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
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

/// Exact product target persisted on every session record.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetSelection {
    /// Native subscription target using its ordinary service tier.
    #[default]
    Native,
    /// Native Codex subscription target using the exact `priority` service tier.
    NativePriority,
    /// Native Codex subscription target using the exact `ultrafast` service tier.
    NativeUltrafast,
    /// Gateway target whose selected wire and policy are reconstruction facts.
    OpenRouter {
        /// Original and resolved protocol under a pinned rule revision.
        wire: WireBinding,
        /// Gateway backend-routing policy, not a host fallback list.
        routing: OpenRouterRoutingSelection,
    },
    /// Direct API target, separately billed and authenticated from subscriptions.
    Platform {
        /// Provider identity, retained even when its runtime feature is omitted.
        provider: PlatformProvider,
    },
}

impl TargetSelection {
    /// Validate reconstruction facts without changing the target or probing auth.
    ///
    /// # Errors
    /// Refuses an unsupported or contradictory gateway wire binding.
    pub fn validate(&self) -> Result<(), String> {
        if let Self::OpenRouter { wire, .. } = self {
            wire.validate()?;
        }
        Ok(())
    }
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

selection_wire!(
    CompositionSelection,
    Direct,
    FollowCatalog,
    CodeModeJs,
    CodeModePy
);

impl CompositionSelection {
    /// Stable explicit operator/config token, not the resolved runtime profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.wire().as_str()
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

    /// Config and session persistence spell the same token set.
    ///
    /// # Errors
    /// Returns the same unknown-token refusal as [`Self::parse`].
    pub fn parse_config(value: &str) -> Result<Self, String> {
        Self::parse(value)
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
