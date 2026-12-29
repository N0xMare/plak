//! The accounts of the host's gateway: how much is left of each, and what Plak
//! used of them.

use std::collections::BTreeMap;

use plak_client::{Body, Call};
use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::fetched::UNREADABLE;
use crate::{Fetched, NoAnswer, Out, Ticket};

/// For how many seconds [`crate::Action::LoadAccounts`] takes what was read as
/// new.
const FRESH: u64 = 60;

#[derive(Debug, Default)]
pub struct Accounts {
    gateway: Fetched<Gateway>,
    /// When it was last asked for.
    asked_at: Option<u64>,
    all: Vec<Account>,
}

impl Accounts {
    /// Whether the gateway answers, and what Plak used.
    pub const fn gateway(&self) -> &Fetched<Gateway> {
        &self.gateway
    }

    /// By [`Family`], and in each as the gateway lists them. They stay while
    /// it does not answer.
    pub fn all(&self) -> &[Account] {
        &self.all
    }

    /// What Plak used in `period` of accounts that are not in the list, as one
    /// that was removed.
    pub fn unlisted(&self, period: Period) -> impl Iterator<Item = (&str, Used)> {
        let usage = self.gateway.value().and_then(|told| told.usage.as_ref());
        let used = usage.and_then(|usage| usage.0.get(period.key()));
        used.into_iter()
            .flatten()
            .filter(|(name, _)| self.all.iter().all(|account| account.name != **name))
            .map(|(name, used)| (name.as_str(), *used))
    }

    /// Whether every account is being refreshed.
    pub fn refreshing(&self) -> bool {
        self.gateway.loading() && self.all.iter().all(|account| account.refreshing)
    }

    /// Reads the list and then each account, unless that was just done, and
    /// tells whether it does.
    pub(crate) fn load(&mut self, now: u64, out: &mut Out) -> bool {
        let fresh = self.asked_at.is_some_and(|at| now.abs_diff(at) < FRESH);
        if !fresh {
            self.list(now, out);
        }
        !fresh
    }

    fn list(&mut self, now: u64, out: &mut Out) {
        self.asked_at = Some(now);
        self.gateway.read(Call::get("/api/gateway/accounts"), out);
    }

    /// Reads `name`, or the list and each account, and lets the gateway renew
    /// logins that are due.
    pub(crate) fn refresh(&mut self, name: Option<&str>, now: u64, out: &mut Out) {
        if name.is_none() {
            self.list(now, out);
        }
        for account in &mut self.all {
            if !account.refreshing && name.is_none_or(|name| name == account.name) {
                account.refreshing = true;
                account.ask(now, out);
            }
        }
    }

    /// Takes the answer to one of its calls, and tells whether it was one.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        now: u64,
        out: &mut Out,
    ) -> bool {
        let mut listed = None;
        let parse = |body: &Body| {
            listed = Listed::deserialize(&body.value).ok()?.accounts;
            Gateway::deserialize(&body.value).ok()
        };
        if !self.gateway.answered(ticket, answer, parse) {
            let mut all = self.all.iter_mut();
            return all.any(|account| account.answered(ticket, answer, now));
        }
        let Some(listed) = listed else {
            return true;
        };
        let held = std::mem::take(&mut self.all).into_iter();
        let mut held: BTreeMap<_, _> = held.map(|held| (held.name.clone(), held)).collect();
        for row in listed {
            let mut account = held.remove(&row.account).unwrap_or_default();
            account.take(row);
            // A refresh of all asked for it together with the list.
            if account.asked.is_none() && account.asked_at < self.asked_at {
                account.ask(now, out);
            }
            self.all.push(account);
        }
        self.all.sort_by_key(|account| account.family);
        true
    }
}

/// What the gateway's status tells.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Gateway {
    #[serde(rename = "gateway")]
    pub state: GatewayState,
    pub latency_ms: Option<u64>,
    /// The code of why it lists no accounts, when it said why.
    #[serde(alias = "accounts_error")]
    pub error: Option<String>,
    /// `None` when the host does not tell.
    pub usage: Option<Usage>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum GatewayState {
    Reachable,
    /// The host has no gateway, or no key for it.
    Unconfigured,
    Unreachable,
    Refused,
    /// It and the host share no version of their protocol.
    Incompatible,
    #[serde(other)]
    Unknown,
}

/// A time up to now that the host adds up use over.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum Period {
    #[default]
    Day,
    Week,
    Month,
}

impl Period {
    pub const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];

    const fn key(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
        }
    }
}

/// What Plak used, by period and account.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Usage(BTreeMap<String, BTreeMap<String, Used>>);

impl Usage {
    /// What `account` used; `None` when the host does not tell about `period`.
    pub fn of(&self, period: Period, account: &str) -> Option<Used> {
        let used = self.0.get(period.key())?.get(account);
        Some(used.copied().unwrap_or_default())
    }

    /// What all accounts used, also those that are gone.
    pub fn total(&self, period: Period) -> Option<Used> {
        let all = self.0.get(period.key())?.values();
        Some(all.fold(Used::default(), |sum, used| Used {
            turns: sum.turns + used.turns,
            input_tokens: sum.input_tokens + used.input_tokens,
            cached_input_tokens: sum.cached_input_tokens + used.cached_input_tokens,
            output_tokens: sum.output_tokens + used.output_tokens,
            cost_micros: match (sum.cost_micros, used.cost_micros) {
                (Some(sum), Some(cost)) => Some(sum + cost),
                (sum, cost) => sum.or(cost),
            },
        }))
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq)]
pub struct Used {
    pub turns: u64,
    /// With the cached ones.
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    /// Millionths of a dollar, of the turns whose cost is known.
    pub cost_micros: Option<u64>,
}

/// Who an account is with, in the order they are listed.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum Family {
    Claude,
    Codex,
    Grok,
    OpenRouter,
    Amp,
    ApiKeys,
    #[default]
    Other,
}

impl Family {
    fn of(provider: &str) -> Self {
        match provider {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "grok" => Self::Grok,
            "openrouter" => Self::OpenRouter,
            "amp" => Self::Amp,
            "anthropic" | "openai" | "openai-compat" | "xai-api" => Self::ApiKeys,
            _ => Self::Other,
        }
    }
}

/// An account as the gateway last told.
#[derive(Debug, Default)]
pub struct Account {
    /// As in `claude/work`.
    pub name: String,
    pub family: Family,
    pub status: AccountStatus,
    /// Whether sessions can use it.
    pub ready: bool,
    pub email: Option<String>,
    pub plan: Option<String>,
    limits: Option<Limits>,
    error: Option<String>,
    asked: Option<Ticket>,
    asked_at: Option<u64>,
    refreshing: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AccountStatus {
    Ready,
    SignedOut,
    RefreshRequired,
    Refreshing,
    Quarantined,
    LoginRequired,
    ProfileChanged,
    WrittenByNewerBuild,
    Revoked,
    #[default]
    #[serde(other)]
    Unknown,
}

/// What makes an account ready.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Fix {
    /// [`crate::Action::RefreshAccounts`].
    Refresh,
    /// This command, on the machine that runs the gateway.
    Run(String),
    /// The address of its server, in the gateway's configuration.
    Configure,
}

impl Account {
    /// What was read last. It stays while it is read again or cannot be.
    pub const fn limits(&self) -> Option<&Limits> {
        self.limits.as_ref()
    }

    /// Why the last read told no limits, until one does.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub const fn loading(&self) -> bool {
        self.asked.is_some()
    }

    /// Whether [`crate::Action::RefreshAccounts`] still runs.
    pub const fn refreshing(&self) -> bool {
        self.refreshing
    }

    /// What makes it ready, when it is not and something does.
    pub fn fix(&self) -> Option<Fix> {
        match (self.status, self.family) {
            _ if self.ready => None,
            (AccountStatus::RefreshRequired, _) => Some(Fix::Refresh),
            (AccountStatus::Refreshing | AccountStatus::Unknown, _) | (_, Family::Other) => None,
            // With the status ready it lacks a consent, which a login asks for.
            (_, Family::Claude | Family::Codex | Family::Grok) => {
                Some(Fix::Run(format!("plak-gateway login {}", self.name)))
            }
            _ if self.name == "openai-compat" => Some(Fix::Configure),
            _ => Some(Fix::Run(format!("plak-gateway key set {}", self.name))),
        }
    }

    fn take(&mut self, row: Row) {
        self.family = Family::of(&row.provider);
        self.name = row.account;
        self.status = row.status;
        self.ready = row.ready;
        // Those of a login it no longer has are gone with it. Else the list may
        // not know what the provider told when the account itself was read.
        if matches!(self.fix(), Some(Fix::Run(_) | Fix::Configure)) {
            (self.limits, self.email, self.plan) = (None, None, None);
        }
        self.email = row.email.or(self.email.take());
        self.plan = row.plan.or(self.plan.take());
    }

    fn ask(&mut self, now: u64, out: &mut Out) {
        let path = format!("/api/gateway/account/{}", self.name);
        self.asked_at = Some(now);
        let method = if self.refreshing { "POST" } else { "GET" };
        self.asked = Some(out.call(Call {
            method,
            ..Call::get(path)
        }));
    }

    fn answered(&mut self, ticket: Ticket, answer: &Result<Body, NoAnswer>, now: u64) -> bool {
        if self.asked.take_if(|asked| *asked == ticket).is_none() {
            return false;
        }
        self.refreshing = false;
        let told = answer.as_ref().map_err(ToString::to_string);
        match told.and_then(row_of) {
            Ok(mut row) => {
                let allowance = row.allowance.take().unwrap_or_default();
                self.take(row);
                self.error = allowance.unavailable.as_deref().map(plain);
                let limits = allowance.limits(now);
                if self.error.is_none() || !limits.all.is_empty() {
                    self.limits = Some(limits);
                }
            }
            Err(error) => self.error = Some(error),
        }
        true
    }
}

/// The account of an answer, or why it has none.
fn row_of(body: &Body) -> Result<Row, String> {
    let code = |name: &str| body.value[name].as_str().map(plain);
    match (code("gateway"), code("error")) {
        (Some(_), Some(error)) => Err(format!("the gateway refused: {error}")),
        (Some(gateway), None) => Err(format!("the gateway is {gateway}")),
        _ => Row::deserialize(&body.value["account"]).map_err(|_| UNREADABLE.into()),
    }
}

/// A code such as `rate-limited` in words.
fn plain(code: &str) -> String {
    code.replace(['_', '-'], " ")
}

/// How much is left of an account.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limits {
    pub all: Vec<Limit>,
    /// Money and use without a limit.
    pub figures: Vec<Figure>,
    /// When the provider told, in Unix seconds.
    pub told_at: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    /// As in `Weekly limit`.
    pub label: String,
    /// The model or function it is for, when it is not for all.
    pub group: Option<String>,
    /// Percent.
    pub left: Option<u8>,
    /// What is left or used in money, when the provider counts that.
    pub amounts: Vec<Figure>,
    pub resets: Option<Reset>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Figure {
    pub label: String,
    pub value: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reset {
    /// Unix seconds.
    At(u64),
    /// In words: how often, or the time on the clock of a gateway too old to
    /// tell its time zone.
    Told(String),
}

impl From<String> for Reset {
    fn from(told: String) -> Self {
        let at = OffsetDateTime::parse(&told, &Rfc3339).ok();
        let at = at.and_then(|at| u64::try_from(at.unix_timestamp()).ok());
        at.map_or(Self::Told(told), Self::At)
    }
}

#[derive(Deserialize)]
struct Listed {
    /// `None` when the gateway did not tell.
    accounts: Option<Vec<Row>>,
}

#[derive(Deserialize)]
struct Row {
    account: String,
    provider: String,
    status: AccountStatus,
    ready: bool,
    email: Option<String>,
    plan: Option<String>,
    allowance: Option<Allowance>,
}

/// What a provider tells of an account: a subscription's meters, or the money
/// of an `OpenRouter` key.
#[derive(Default, Deserialize)]
struct Allowance {
    /// Unix milliseconds.
    observed_at: Option<u64>,
    unavailable: Option<String>,
    meters: Option<Vec<Meter>>,
    balances: Option<Vec<Figure>>,
    limit_usd: Option<f64>,
    remaining_usd: Option<f64>,
    limit_reset: Option<String>,
    usage_usd: Option<f64>,
    usage_daily_usd: Option<f64>,
    usage_weekly_usd: Option<f64>,
    usage_monthly_usd: Option<f64>,
}

#[derive(Deserialize)]
struct Meter {
    label: String,
    group: Option<String>,
    percent_left: Option<f64>,
    amounts: Option<Vec<Figure>>,
    resets_at: Option<String>,
}

impl Allowance {
    fn limits(self, now: u64) -> Limits {
        let meters = self.meters.into_iter().flatten().map(|meter| Limit {
            label: meter.label,
            group: meter.group,
            left: meter.percent_left.map(percent),
            amounts: meter.amounts.unwrap_or_default(),
            resets: meter.resets_at.map(Reset::from),
        });
        let usd = |label: &str, usd: Option<f64>| {
            Some(Figure {
                label: label.into(),
                value: format!("${:.2}", usd?),
            })
        };
        let credit = self.limit_usd.zip(self.remaining_usd);
        let credit = credit.map(|(limit, left)| Limit {
            label: "Credit limit".into(),
            group: None,
            left: Some(percent(left / limit * 100.0)),
            amounts: usd("left", Some(left)).into_iter().collect(),
            resets: self.limit_reset.map(Reset::from),
        });
        let spent = [
            usd("Today", self.usage_daily_usd),
            usd("This week", self.usage_weekly_usd),
            usd("This month", self.usage_monthly_usd),
            usd("In total", self.usage_usd),
        ];
        let balances = self.balances.into_iter().flatten();
        Limits {
            all: meters.chain(credit).collect(),
            figures: balances.chain(spent.into_iter().flatten()).collect(),
            told_at: self.observed_at.map_or(now, |ms| now.min(ms / 1000)),
        }
    }
}

/// Rounded down: 99.6 percent used is not all of it, but 0.4 left is no 1.
fn percent(left: f64) -> u8 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a cast stops at the ends of its type"
    )]
    let whole = left as u8;
    whole.min(100)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
