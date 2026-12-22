//! Allowlisted presentation fields. Never forward a gateway object wholesale.

use serde::Serialize;
use serde_json::{Value, json};

fn identifier(text: &str, limit: usize, extra: &[u8]) -> bool {
    text.len() <= limit
        && text.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && text
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || extra.contains(&b))
}

pub(super) fn valid_account(account: &str) -> bool {
    let (provider, name) = account
        .split_once('/')
        .map_or((account, None), |(a, b)| (a, Some(b)));
    identifier(provider, 32, b"-") && name.is_none_or(|n| identifier(n, 32, b"-"))
}

pub(super) fn code(value: &Value, hyphen: bool) -> Option<&str> {
    value
        .as_str()
        .filter(|s| identifier(s, 64, if hyphen { b"_-" } else { b"_" }))
}

fn text(value: &Value, limit: usize) -> Option<&str> {
    let s = value
        .as_str()?
        .trim_matches(|c: char| c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}'));
    (!s.is_empty() && s.chars().count() <= limit && !s.bytes().any(|b| b.is_ascii_control()))
        .then_some(s)
}

// Match the browser's safe-integer boundary, including for refresh fences.
pub(super) fn integer(value: &Value) -> Option<i64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0).then_some(n as i64)
}

fn present(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

#[derive(Serialize)]
pub(super) struct Row {
    pub account: String,
    pub provider: String,
    credential: Option<&'static str>,
    status: String,
    consent: Option<String>,
    pub ready: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    allowance: Option<Allowance>,
}

impl Row {
    pub fn from_facts(facts: &Value) -> Option<Self> {
        let account = facts["account"].as_str().filter(|s| valid_account(s))?;
        let status = facts["credential"]["status"]
            .as_str()
            .filter(|s| {
                matches!(
                    *s,
                    "signed_out"
                        | "ready"
                        | "refresh_required"
                        | "refreshing"
                        | "quarantined"
                        | "login_required"
                        | "profile_changed"
                        | "written_by_newer_build"
                        | "revoked"
                )
            })
            .unwrap_or("unknown");
        let consent = facts["profile"]["consent"]
            .as_str()
            .filter(|s| matches!(*s, "current" | "required" | "inactive"));
        // Subscription accounts may have neither a key nor a profile.
        let credential = if present(&facts["key"]) {
            Some("api_key")
        } else if present(&facts["profile"]) || status != "unknown" {
            Some("subscription")
        } else {
            None
        };
        Some(Self {
            account: account.to_owned(),
            provider: account.split('/').next()?.to_owned(),
            credential,
            status: status.to_owned(),
            consent: consent.map(str::to_owned),
            ready: status == "ready" && matches!(consent, None | Some("current")),
            email: text(&facts["identity"]["email"], 320).map(str::to_owned),
            plan: text(&facts["identity"]["plan"], 64).map(str::to_owned),
            allowance: None,
        })
    }

    pub fn current_subscription(&self) -> bool {
        self.credential == Some("subscription")
            && matches!(self.consent.as_deref(), None | Some("current"))
    }

    pub fn has_live_view(&self, refresh: bool) -> bool {
        (self.ready && (self.provider == "openrouter" || self.current_subscription()))
            || (refresh && self.current_subscription() && self.status == "refresh_required")
    }
}

fn pairs(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .take(8)
        .filter_map(|pair| {
            let label = text(&pair["label"], 128)?;
            let value = text(&pair["value"], 128)?;
            Some(json!({"label":label,"value":value}))
        })
        .collect()
}

#[derive(Serialize)]
struct Meter {
    label: String,
    group: Option<String>,
    percent_used: Option<i64>,
    percent_left: Option<i64>,
    exact_percent: Option<String>,
    amounts: Option<Vec<Value>>,
    resets_at: Option<String>,
}

fn meter(value: &Value) -> Option<Meter> {
    let label = text(&value["label"], 128)?;
    let reading = &value["reading"];
    let percent = &reading["percent"];
    let pct = |v: &Value| integer(v).filter(|n| (0..=100).contains(n));
    let used = pct(&percent["floored_percent"]);
    let left = pct(&percent["percent_left"]).or_else(|| used.map(|n| 100 - n));
    let amounts = (!percent.is_object() && !percent.is_array())
        .then(|| pairs(&reading["amounts"]["entries"]))
        .filter(|entries| !entries.is_empty());
    Some(Meter {
        label: label.to_owned(),
        group: text(&value["group"], 128).map(str::to_owned),
        percent_used: used,
        percent_left: left,
        exact_percent: text(&percent["exact_percent"], 128).map(str::to_owned),
        amounts,
        resets_at: text(&value["resets_at"], 128).map(str::to_owned),
    })
}

#[derive(Serialize)]
#[serde(untagged)]
enum Usage {
    Meters {
        meters: Vec<Meter>,
        balances: Vec<Value>,
    },
    OpenRouter {
        limit_usd: Option<f64>,
        remaining_usd: Option<f64>,
        limit_reset: Option<String>,
        usage_usd: Option<f64>,
        usage_daily_usd: Option<f64>,
        usage_weekly_usd: Option<f64>,
        usage_monthly_usd: Option<f64>,
        is_free_tier: Option<bool>,
    },
}

#[derive(Serialize)]
pub(super) struct Allowance {
    kind: &'static str,
    observed_at: Option<i64>,
    #[serde(flatten)]
    usage: Option<Usage>,
    unavailable: Option<String>,
    // Identity fallbacks belong to the final read only, never the meter.
    #[serde(skip)]
    email: Option<String>,
    #[serde(skip)]
    plan: Option<String>,
}

impl Allowance {
    pub fn failed(row: &Row, reason: &str) -> Self {
        Self {
            kind: if row.provider == "openrouter" {
                "openrouter"
            } else {
                "meters"
            },
            observed_at: None,
            usage: None,
            unavailable: Some(reason.to_owned()),
            email: None,
            plan: None,
        }
    }

    pub fn unavailable(&self) -> Option<&str> {
        self.unavailable.as_deref()
    }

    pub fn apply(mut self, row: &mut Row) {
        row.email = row.email.take().or(self.email.take());
        row.plan = row.plan.take().or(self.plan.take());
        row.allowance = Some(self);
    }

    pub fn project(row: &Row, reply: &Value) -> Self {
        let observed = integer(&reply["observed_at_unix_ms"]).filter(|n| *n >= 0);
        let mut unavailable = code(&reply["unavailable"], true);
        let view = &reply["view"];
        if row.provider == "openrouter" {
            let amount = |field: &str| view[field].as_f64().filter(|n| n.is_finite() && *n >= 0.0);
            return Self {
                email: None,
                plan: None,
                kind: "openrouter",
                observed_at: observed,
                unavailable: unavailable.map(str::to_owned),
                usage: Some(Usage::OpenRouter {
                    limit_usd: amount("limit"),
                    remaining_usd: amount("limit_remaining"),
                    limit_reset: text(&view["limit_reset"], 128).map(str::to_owned),
                    usage_usd: amount("usage"),
                    usage_daily_usd: amount("usage_daily"),
                    usage_weekly_usd: amount("usage_weekly"),
                    usage_monthly_usd: amount("usage_monthly"),
                    is_free_tier: view["is_free_tier"].as_bool(),
                }),
            };
        }
        let state = &view["state"];
        let meters: Vec<_> = state["ready"]["meters"]
            .as_array()
            .into_iter()
            .flatten()
            .take(16)
            .filter_map(meter)
            .collect();
        let balances = pairs(&view["balances"]);
        if meters.is_empty()
            && balances.is_empty()
            && unavailable.is_none()
            && text(&state["unavailable"]["reason"], 128).is_some()
        {
            unavailable = Some("unavailable");
        }
        Self {
            email: text(&view["account_email"], 320).map(str::to_owned),
            plan: text(&view["plan_label"], 64).map(str::to_owned),
            kind: "meters",
            observed_at: observed,
            unavailable: unavailable.map(str::to_owned),
            usage: Some(Usage::Meters { meters, balances }),
        }
    }
}
