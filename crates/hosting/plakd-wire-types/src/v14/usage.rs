use crate::views::UsageRepair;
use crate::views::presentation::{SessionLedgerView, UsageVertical};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageLimitsView {
    pub verticals: Vec<VerticalUsageView>,
    pub session: SessionLedgerView,
    pub stale_age_seconds: Option<u64>,
}

/// Recorded model usage of an attached session: its agents' totals and each
/// agent's own. Presentation only, never admission or billing authority.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionUsageView {
    /// Every listed agent's usage summed.
    pub total: UsageTotals,
    /// The attached agent and its descendants, in tree order.
    pub agents: Vec<AgentUsage>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AgentUsage {
    pub agent_id: String,
    pub usage: UsageTotals,
}

/// What the terminals of finished turns reported. Token counts are
/// provider-reported subtotals.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageTotals {
    pub turns: u64,
    pub model_calls: u64,
    pub input_tokens: u64,
    /// Included in `input_tokens`.
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Included in `output_tokens`.
    pub reasoning_tokens: u64,
    pub cache_write_tokens: u64,
    /// Reported cost in micro-USD summed over `costed_turns`. Null when no
    /// turn reported a cost; a sum short of `turns` is a lower bound.
    pub cost_micros: Option<u64>,
    pub costed_turns: u64,
}

impl UsageTotals {
    /// Adds `other` to these totals; a cost stays null only if both are.
    pub fn add(&mut self, other: &Self) {
        self.turns = self.turns.saturating_add(other.turns);
        self.model_calls = self.model_calls.saturating_add(other.model_calls);
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
        self.cache_write_tokens = self
            .cache_write_tokens
            .saturating_add(other.cache_write_tokens);
        if let Some(cost) = other.cost_micros {
            self.cost_micros = Some(self.cost_micros.unwrap_or(0).saturating_add(cost));
        }
        self.costed_turns = self.costed_turns.saturating_add(other.costed_turns);
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VerticalUsageView {
    pub repair: Option<UsageRepair>,
    pub vertical: UsageVertical,
    pub account_email: Option<String>,
    pub plan_label: Option<String>,
    pub observed_at: Option<String>,
    pub state: VerticalUsageState,
    pub balances: Vec<Money>,
}

/// Amounts in integer micro-units of the reported currency. Missing means
/// unreported; zero stays a measurement. The display string is not parsed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Money {
    pub currency: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_micros: Option<i64>,
    pub display: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum VerticalUsageState {
    Ready { meters: Vec<UsageMeterView> },
    NotConnected,
    Unavailable { reason: String },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageMeterView {
    pub label: String,
    pub group: Option<String>,
    pub reading: UsageMeterReading,
    pub resets_at: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum UsageMeterReading {
    Percent {
        floored_percent: u8,
        exact_percent: String,
        percent_left: Option<u8>,
    },
    Amounts {
        entries: Vec<Money>,
    },
    Unreported,
}
