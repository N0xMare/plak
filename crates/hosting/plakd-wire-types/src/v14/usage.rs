use plakous_host_protocol::views::UsageRepair;
use plakous_host_protocol::views::presentation::{SessionLedgerView, UsageVertical};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UsageLimitsView {
    pub verticals: Vec<VerticalUsageView>,
    pub session: SessionLedgerView,
    pub stale_age_seconds: Option<u64>,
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
