//! The accounts of the host's gateway: how much is left of each, and what Plak
//! used of them.

use std::collections::BTreeMap;

use plak_client::{Body, Call};
use plakd_wire_types::valid_account;
use serde::Deserialize;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::fetched::UNREADABLE;
use crate::{Change, Fetched, NoAnswer, Out, Ticket};

/// For how many seconds [`crate::Action::LoadAccounts`] takes what was read as
/// new.
const FRESH: u64 = 60;

#[derive(Debug, Default)]
pub struct Accounts {
    gateway: Fetched<Gateway>,
    /// When it was last asked for.
    asked_at: Option<u64>,
    refreshing: bool,
    all: Vec<Account>,
    /// Whether the gateway ever listed them, be it none.
    known: bool,
    /// The one that the open session waits for a sign-in to.
    awaited: Option<String>,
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

    pub(crate) const fn known(&self) -> bool {
        self.known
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

    /// Whether a refresh of all accounts still runs.
    pub const fn refreshing(&self) -> bool {
        self.refreshing
    }

    /// Forgets how fresh the list was, so the next load asks the new host.
    pub(crate) const fn reconnected(&mut self) {
        self.asked_at = None;
    }

    /// Reads the list and then each account, unless that was just done, and
    /// tells whether it does.
    pub(crate) fn load(&mut self, now: u64, out: &mut Out) -> bool {
        let fresh = self.asked_at.is_some_and(|at| now.abs_diff(at) < FRESH);
        let fresh = fresh || self.refreshing;
        if !fresh {
            self.list(now, out);
        }
        !fresh
    }

    /// The open session waits for a sign-in to `name`: if the gateway still
    /// lists that subscription account as ready, take the line's word until the
    /// wait is over, without clobbering distinct non-ready statuses. Tells
    /// whether any account's visible status changed.
    pub(crate) fn wait_for(&mut self, name: Option<&str>) -> bool {
        self.awaited = name.map(str::to_owned);
        self.judge()
    }

    fn judge(&mut self) -> bool {
        let mut changed = false;
        for account in &mut self.all {
            changed |= account.judge(self.awaited.as_ref() == Some(&account.name));
        }
        changed
    }

    fn list(&mut self, now: u64, out: &mut Out) {
        self.asked_at = Some(now);
        self.gateway.read(Call::get("/api/gateway/accounts"), out);
    }

    /// Reads `name`, or the list and each account, and lets the gateway renew
    /// logins that are due.
    pub(crate) fn refresh(&mut self, name: Option<&str>, now: u64, out: &mut Out) {
        if let Some(name) = name {
            if let Some(account) = self.all.iter_mut().find(|account| account.name == name) {
                if !account.refreshing {
                    account.refreshing = true;
                    account.ask("POST", out);
                }
            } else if valid_account(name) {
                self.list(now, out);
            }
            return;
        }
        if self.refreshing {
            return;
        }
        self.refreshing = true;
        self.list(now, out);
        for account in &mut self.all {
            if !account.refreshing {
                account.refreshing = true;
                account.ask("POST", out);
            }
        }
    }

    /// Takes the answer when it is to one of its calls.
    pub(crate) fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        now: u64,
        out: &mut Out,
    ) -> Option<Change> {
        let mut all = self.all.iter_mut();
        let change = if let Some(account) = all.find(|account| account.asked == Some(ticket)) {
            account.answered(ticket, answer, now, out);
            Change::Allowance
        } else if self.listed(ticket, answer, out) {
            Change::Accounts
        } else {
            return None;
        };
        self.judge();
        self.refreshing &= self.gateway.loading() || self.all.iter().any(Account::refreshing);
        Some(change)
    }

    fn listed(&mut self, ticket: Ticket, answer: &Result<Body, NoAnswer>, out: &mut Out) -> bool {
        let used = self.gateway.value().and_then(|told| told.usage.clone());
        let mut listed = None;
        let parse = |body: &Body| {
            listed = Listed::deserialize(&body.value).ok()?.accounts;
            let mut told = Gateway::deserialize(&body.value).ok()?;
            // Without its gateway the host may not tell it.
            told.usage = told.usage.or(used);
            Some(told)
        };
        if !self.gateway.answered(ticket, answer, parse) {
            return false;
        }
        if self.gateway.error().is_some() {
            self.asked_at = None;
            return true;
        }
        if self
            .gateway
            .value()
            .is_some_and(|told| told.state != GatewayState::Reachable)
        {
            self.asked_at = None;
        }
        let Some(listed) = listed else {
            self.asked_at = None;
            return true;
        };
        self.known = true;
        let held = std::mem::take(&mut self.all).into_iter();
        let mut held: BTreeMap<_, _> = held.map(|held| (held.name.clone(), held)).collect();
        for row in listed.into_iter().filter(|row| valid_account(&row.account)) {
            let mut account = held.remove(&row.account).unwrap_or_default();
            // What it answered to a later call is newer than the list.
            if account.told < Some(ticket) {
                account.told = Some(ticket);
                account.take(row);
            }
            if account.asked.is_none() && account.read < Some(ticket) {
                // A refresh of all asked for those it knew itself.
                let new = self.refreshing && account.read.is_none();
                account.refreshing = self.refreshing;
                account.ask(if new { "POST" } else { "GET" }, out);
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
    /// As the host last told; `None` when it never did.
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
        Some(all.fold(Used::default(), |sum, used| {
            Used {
                turns: sum.turns.saturating_add(used.turns),
                input_tokens: sum.input_tokens.saturating_add(used.input_tokens),
                cached_input_tokens: sum
                    .cached_input_tokens
                    .saturating_add(used.cached_input_tokens),
                output_tokens: sum.output_tokens.saturating_add(used.output_tokens),
                cost_micros: match (sum.cost_micros, used.cost_micros) {
                    (Some(sum), Some(cost)) => Some(sum.saturating_add(cost)),
                    (sum, cost) => sum.or(cost),
                },
                costed_turns: sum
                    .costed()
                    .zip(used.costed())
                    .map(|(sum, used)| sum.saturating_add(used)),
            }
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
    /// How many those are, when the host tells.
    costed_turns: Option<u64>,
}

impl Used {
    /// How many turns [`Self::cost_micros`] is of; `None` when only some of
    /// them may be and the host does not tell.
    pub fn costed(&self) -> Option<u64> {
        self.costed_turns
            .or(self.cost_micros.is_none().then_some(0))
    }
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
    fn of(row: &Row) -> Self {
        match &*row.provider {
            "openrouter" => Self::OpenRouter,
            "amp" => Self::Amp,
            _ if row.credential.as_deref() == Some("api_key") => Self::ApiKeys,
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "grok" => Self::Grok,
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
    /// Both as the gateway tells.
    listed: (AccountStatus, bool),
    pub email: Option<String>,
    pub plan: Option<String>,
    limits: Option<Limits>,
    error: Option<String>,
    asked: Option<Ticket>,
    /// Its last call that was answered.
    read: Option<Ticket>,
    /// The latest call that told of it, which can be that of the list.
    told: Option<Ticket>,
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
    /// This command, on the machine that runs the gateway, unless
    /// [`crate::Client::sign_in`] does it from here.
    Run(String),
}

impl Account {
    /// What was read last, `None` before the first read. It stays while it is
    /// read again or cannot be.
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
            _ => Some(Fix::Run(format!("plak-gateway key set {}", self.name))),
        }
    }

    /// Whether a login at its provider makes it ready.
    pub(crate) fn needs_login(&self) -> bool {
        let logs_in = matches!(self.family, Family::Claude | Family::Codex | Family::Grok);
        logs_in && matches!(self.fix(), Some(Fix::Run(_)))
    }

    fn judge(&mut self, awaited: bool) -> bool {
        let before = (self.status, self.ready);
        (self.status, self.ready) = self.listed;
        let logs_in = matches!(self.family, Family::Claude | Family::Codex | Family::Grok);
        if awaited && logs_in && self.listed == (AccountStatus::Ready, true) {
            (self.status, self.ready) = (AccountStatus::LoginRequired, false);
        }
        (self.status, self.ready) != before
    }

    fn take(&mut self, row: Row) {
        self.family = Family::of(&row);
        self.name = row.account;
        self.listed = (row.status, row.ready);
        self.judge(false);
        // Those of a login it no longer has are gone with it. Else the list may
        // not know what the provider told when the account itself was read.
        if matches!(self.fix(), Some(Fix::Run(_))) {
            (self.limits, self.email, self.plan) = (None, None, None);
        }
        self.email = row.email.or(self.email.take());
        self.plan = row.plan.or(self.plan.take());
    }

    fn ask(&mut self, method: &'static str, out: &mut Out) {
        let path = format!("/api/gateway/account/{}", self.name);
        self.asked = Some(out.call(Call {
            method,
            ..Call::get(path)
        }));
    }

    fn answered(
        &mut self,
        ticket: Ticket,
        answer: &Result<Body, NoAnswer>,
        now: u64,
        out: &mut Out,
    ) {
        self.asked = None;
        self.read = Some(ticket);
        // A list that was asked for later came first. Which of them is newer
        // only another read tells.
        if self.told > Some(ticket) {
            self.ask("GET", out);
            return;
        }
        self.refreshing = false;
        let told = answer.as_ref().map_err(ToString::to_string);
        let mut row = match told.and_then(|body| row_of(body, &self.name)) {
            Ok(row) => row,
            Err(error) => {
                self.error = Some(error);
                return;
            }
        };
        let allowance = row.allowance.take();
        self.told = Some(ticket);
        self.take(row);
        self.error = None;
        match allowance {
            Some(told) => {
                self.error = told.unavailable.as_deref().map(plain);
                let limits = told.limits(now);
                if self.error.is_none() || !limits.is_empty() {
                    self.limits = Some(limits);
                }
            }
            // The gateway reads none of an API key.
            None if self.ready => self.limits = Some(Limits::default()),
            None => {}
        }
    }
}

/// The account of an answer, or why it has none.
fn row_of(body: &Body, name: &str) -> Result<Row, String> {
    let code = |name: &str| body.value[name].as_str().map(plain);
    match (code("gateway"), code("error")) {
        (Some(_), Some(error)) => Err(format!("the gateway refused: {error}")),
        (Some(gateway), None) => Err(format!("the gateway is {gateway}")),
        _ => Row::deserialize(&body.value["account"])
            .ok()
            .filter(|row| row.account == name)
            .ok_or_else(|| UNREADABLE.into()),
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
    /// Money beside them, such as prepaid credits.
    pub balances: Vec<Figure>,
    /// What was spent, by time.
    pub spent: Vec<Figure>,
    /// When the provider told, in Unix seconds; `None` when it tells nothing.
    pub told_at: Option<u64>,
}

impl Limits {
    const fn is_empty(&self) -> bool {
        self.all.is_empty() && self.balances.is_empty() && self.spent.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Limit {
    /// As in `Weekly limit`.
    pub label: String,
    /// The model or function it is for, when it is not for all.
    pub group: Option<String>,
    /// Percent, rounded down: 0 can still be a part of one.
    pub left: Option<u8>,
    /// Whether nothing is left.
    pub used_up: bool,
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
    credential: Option<String>,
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
    percent_used: Option<f64>,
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
            // The gateway rounds both down, so 99.6 used is 99 and leaves 0.
            used_up: match meter.percent_used {
                Some(used) => used >= 100.0,
                None => meter.percent_left == Some(0.0),
            },
            amounts: meter.amounts.unwrap_or_default(),
            resets: meter.resets_at.map(Reset::from),
        });
        let spent = |label: &str, usd: Option<f64>| {
            Some(Figure {
                label: label.into(),
                value: dollars(usd?),
            })
        };
        let credit = self.limit_usd.zip(self.remaining_usd);
        let credit = credit.map(|(limit, left)| Limit {
            label: "Credit limit".into(),
            group: None,
            left: (limit > 0.0).then(|| percent(left / limit * 100.0)),
            used_up: left <= 0.0,
            amounts: vec![Figure {
                label: format!("of {} left", dollars(limit)),
                value: dollars(left),
            }],
            resets: self.limit_reset.map(Reset::from),
        });
        let spent = [
            spent("Today", self.usage_daily_usd),
            spent("This week", self.usage_weekly_usd),
            spent("This month", self.usage_monthly_usd),
            spent("In total", self.usage_usd),
        ];
        Limits {
            all: meters.chain(credit).collect(),
            balances: self.balances.unwrap_or_default(),
            spent: spent.into_iter().flatten().collect(),
            told_at: Some(self.observed_at.map_or(now, |ms| now.min(ms / 1000))),
        }
    }
}

/// To the cent, but what is less than one is not nothing.
fn dollars(usd: f64) -> String {
    if usd > 0.0 && usd < 0.01 {
        "< $0.01".into()
    } else {
        format!("${usd:.2}")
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
