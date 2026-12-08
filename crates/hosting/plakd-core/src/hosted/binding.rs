//! The vocabulary a hosted session is bound with: which composition the model
//! may use, which `OpenRouter` wire carries it, and the exact target the
//! session was constructed against. Session-binding facts, not configuration:
//! `config.rs` parses `config.toml` into them and the session record persists
//! them, but neither owns their meaning.
//!
//! The operator-facing selections are the host protocol's own
//! [`plakous_host_protocol::CompositionSelection`] and
//! [`plakous_host_protocol::ProtocolSelection`]; the product types here add
//! the CLI/config parse rules and the resolution the wire binding records.

use crate::hosted::account::VerticalRoute as _;
use serde::{Deserialize, Serialize};

/// Product-owned user selection. `Auto` is a construction-time choice, never
/// a runtime fallback list.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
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

impl ProtocolSelection {
    /// Stable lowercase operator and persisted token, without alias expansion.
    #[allow(dead_code, reason = "consumed by product target-selection wiring")]
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Chat => "chat",
            Self::Responses => "responses",
            Self::Messages => "messages",
        }
    }

    /// Parse the closed lowercase token set without trimming or fallback.
    ///
    /// # Errors
    /// Refuses every token other than `auto`, `chat`, `responses` or `messages`.
    #[allow(dead_code, reason = "consumed by product target-selection wiring")]
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "auto" => Ok(Self::Auto),
            "chat" => Ok(Self::Chat),
            "responses" => Ok(Self::Responses),
            "messages" => Ok(Self::Messages),
            _ => Err("protocol must be auto|chat|responses|messages".to_owned()),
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
    #[allow(dead_code, reason = "consumed by product target-selection wiring")]
    #[must_use]
    pub fn resolve(selection: ProtocolSelection) -> Self {
        let resolved = match selection {
            ProtocolSelection::Auto | ProtocolSelection::Chat => ResolvedProtocol::Chat,
            ProtocolSelection::Responses => ResolvedProtocol::Responses,
            ProtocolSelection::Messages => ResolvedProtocol::Messages,
        };
        Self {
            selection,
            resolved,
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
        if Self::resolve(self.selection).resolved != self.resolved {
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
    /// Returns the native target for an exact provider tier id, or Standard
    /// when no tier was selected.
    #[must_use]
    pub fn for_native_service_tier(id: Option<&str>) -> Option<Self> {
        match id {
            None => Some(Self::Native),
            Some("priority") => Some(Self::NativePriority),
            Some("ultrafast") => Some(Self::NativeUltrafast),
            Some(_) => None,
        }
    }

    /// Whether construction uses API-key rather than subscription authority.
    #[must_use]
    pub const fn is_api(&self) -> bool {
        matches!(self, Self::Platform { .. } | Self::OpenRouter { .. })
    }

    /// Check route agreement without resolving credentials or build admission.
    /// Named native service tiers are valid only for the Codex subscription route.
    ///
    /// # Errors
    /// Returns an account-target mismatch; no alternate account is tried.
    pub fn validate_account(
        &self,
        account: &crate::hosted::account::AccountRef,
    ) -> Result<(), crate::hosted::capabilities::AccountAdmissionError> {
        use crate::hosted::account::Vertical;
        let matches = match self {
            Self::Platform { provider } => {
                account.vertical().capability().platform_provider() == Some(*provider)
            }
            Self::OpenRouter { .. } => account.vertical() == Vertical::OpenRouter,
            Self::Native => !account.vertical().is_api(),
            Self::NativePriority | Self::NativeUltrafast => account.vertical() == Vertical::Codex,
        };
        if matches {
            Ok(())
        } else {
            Err(
                crate::hosted::capabilities::AccountAdmissionError::AccountTargetMismatch {
                    account: account.to_string(),
                },
            )
        }
    }

    /// Validate reconstruction facts without changing the target or probing auth.
    ///
    /// # Errors
    /// Refuses an unsupported or contradictory gateway wire binding.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::Native | Self::NativePriority | Self::NativeUltrafast | Self::Platform { .. } => {
                Ok(())
            }
            Self::OpenRouter { wire, routing: _ } => {
                wire.validate()?;
                Ok(())
            }
        }
    }
}

/// Plak-owned choice of how the model may compose canonical product tools.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompositionSelection {
    /// Present canonical tools directly, without an evaluator wrapper.
    Direct,
    /// The versioned Plakous-recommended tool presentation for the bound
    /// provider/model, resolved once at attach and pinned for the session.
    #[default]
    #[serde(rename = "plakous-default")]
    FollowCatalog,
    /// The vertical's own programmatic tool calling system. Only Codex Code
    /// Mode (`exec`/`wait`) is enrolled: Codex `CodeModeOnly` rows and `OpenAI`
    /// API models enrolled as `CodeModeOnly`.
    NativePtc,
    /// Harness JavaScript PTC (`exec_js`/`wait_js`), on every vertical.
    JsPtc,
    /// Harness Python PTC (`exec_py`/`wait_py`), on every vertical.
    PyPtc,
    /// Root-only typed Python SDK (`run_py`).
    PySdk,
}

impl CompositionSelection {
    /// Stable explicit operator/config token, not the resolved runtime profile.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::FollowCatalog => "plakous-default",
            Self::NativePtc => "native-ptc",
            Self::JsPtc => "js-ptc",
            Self::PyPtc => "py-ptc",
            Self::PySdk => "py-sdk",
        }
    }

    /// Closed CLI and explicit operator tokens.
    ///
    /// # Errors
    /// Refuses unknown tokens rather than interpreting aliases or choosing a default.
    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "direct" => Ok(Self::Direct),
            "plakous-default" => Ok(Self::FollowCatalog),
            "native-ptc" => Ok(Self::NativePtc),
            "js-ptc" => Ok(Self::JsPtc),
            "py-ptc" => Ok(Self::PyPtc),
            "py-sdk" => Ok(Self::PySdk),
            _ => Err(
                "composition must be direct|plakous-default|native-ptc|js-ptc|py-ptc|py-sdk"
                    .to_owned(),
            ),
        }
    }

    /// Config and session persistence spell the same closed token set.
    ///
    /// # Errors
    /// Returns the same unknown-token refusal as [`Self::parse`].
    pub fn parse_config(value: &str) -> Result<Self, String> {
        Self::parse(value)
    }
}

impl From<CompositionSelection> for plakous_host_protocol::CompositionSelection {
    fn from(value: CompositionSelection) -> Self {
        match value {
            CompositionSelection::Direct => Self::Direct,
            CompositionSelection::FollowCatalog => Self::FollowCatalog,
            CompositionSelection::NativePtc => Self::NativePtc,
            CompositionSelection::JsPtc => Self::JsPtc,
            CompositionSelection::PyPtc => Self::PyPtc,
            CompositionSelection::PySdk => Self::PySdk,
        }
    }
}

impl From<plakous_host_protocol::CompositionSelection> for CompositionSelection {
    fn from(value: plakous_host_protocol::CompositionSelection) -> Self {
        match value {
            plakous_host_protocol::CompositionSelection::Direct => Self::Direct,
            plakous_host_protocol::CompositionSelection::FollowCatalog => Self::FollowCatalog,
            plakous_host_protocol::CompositionSelection::NativePtc => Self::NativePtc,
            plakous_host_protocol::CompositionSelection::JsPtc => Self::JsPtc,
            plakous_host_protocol::CompositionSelection::PyPtc => Self::PyPtc,
            plakous_host_protocol::CompositionSelection::PySdk => Self::PySdk,
        }
    }
}

impl From<plakous_host_protocol::ProtocolSelection> for ProtocolSelection {
    fn from(value: plakous_host_protocol::ProtocolSelection) -> Self {
        match value {
            plakous_host_protocol::ProtocolSelection::Auto => Self::Auto,
            plakous_host_protocol::ProtocolSelection::Chat => Self::Chat,
            plakous_host_protocol::ProtocolSelection::Responses => Self::Responses,
            plakous_host_protocol::ProtocolSelection::Messages => Self::Messages,
        }
    }
}

impl From<ProtocolSelection> for plakous_host_protocol::ProtocolSelection {
    fn from(value: ProtocolSelection) -> Self {
        match value {
            ProtocolSelection::Auto => Self::Auto,
            ProtocolSelection::Chat => Self::Chat,
            ProtocolSelection::Responses => Self::Responses,
            ProtocolSelection::Messages => Self::Messages,
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
