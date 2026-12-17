//! Protocol 10 reserves the operator namespace but has no terminal service.

use serde::{Deserialize, Serialize};

/// Fixed operator verbs, independent of agent process/session verbs.
pub const VERBS: &[&str] = &[
    "operator.scope.inventory",
    "operator.scope.reconcile",
    "operator.workspace.reclaim",
    "operator.namespace.renew",
    "operator.namespace.close",
    "operator.terminal.open",
    "operator.terminal.list",
    "operator.terminal.attach",
    "operator.terminal.resize",
    "operator.terminal.close",
];

/// A bounded opaque operator identity component.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct OperatorId(String);

impl TryFrom<String> for OperatorId {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        if value.is_empty()
            || value.len() > 128
            || value
                .chars()
                .any(|c| c.is_control() || c.escape_debug().to_string().starts_with("\\u{"))
        {
            return Err("operator identity must contain 1..=128 non-control bytes");
        }
        Ok(Self(value))
    }
}

impl From<OperatorId> for String {
    fn from(value: OperatorId) -> Self {
        value.0
    }
}

/// Host-local state and authenticated principal. Host id/generation come from Bind.
#[derive(Clone, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OperatorNamespace {
    /// Product state namespace.
    pub state_key: OperatorId,
    /// Authenticated operator, asserted only by the paired host.
    pub principal: OperatorId,
}

/// Unsupported capabilities use the existing native refusal envelope.
pub use super::Refusal as OperatorRefusal;

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "protocol 10 payload pins"
)]
#[path = "operator/tests.rs"]
mod tests;
