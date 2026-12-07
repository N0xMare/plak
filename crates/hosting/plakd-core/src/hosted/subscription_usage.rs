//! The single host-owned Usage projection.
//!
//! Every text Usage surface — `plakd usage`, `plakd usage --session`, and the
//! `UsageLimits` host event — is built from [`project_limits`](crate::hosted::subscription_usage::project_limits) and rendered
//! from [`render_limits_text`](crate::hosted::subscription_usage::render_limits_text), so they can never disagree. `SubscriptionUsageView`
//! is now only the disposition of that read — loading, unavailable with a
//! reason, or landed — and carries no second projection of its own.
//!
//! The honesty clauses of spec 02 §7.2 are enforced here:
//!
//! - all four verticals are always listed, a vertical with no data by reason;
//! - a plan/tier line appears only when the authenticated endpoint reported it;
//! - a non-Ready vertical carries no numbers and draws no bar;
//! - an unknown cost is `not available`, never `$0`;
//! - idle `/usage` reuses a projection younger than [`USAGE_PROJECTION_FRESHNESS`](crate::hosted::subscription_usage::USAGE_PROJECTION_FRESHNESS);
//! - while the Usage tab is open during a turn, allowances are re-read on that
//!   same interval over the coalesced request path, and not while it is closed;
//! - a rate-limited or Busy vertical keeps the last Ready meters rather than replacing them;
//! - a projection that is only Busy is not treated as fresh.

use std::fmt::Write as _;
use std::time::Duration;

use crate::hosted::openrouter::OpenRouterKeyUsage;
use plakous::model::SubscriptionUsageRead;
pub use plakd_accounts::usage::{
    USAGE_BUSY_REASON, USAGE_RATE_LIMITED_REASON, format_reset_wall_clock, format_unix_seconds,
    unavailable_reason,
};
#[path = "subscription_usage/openrouter.rs"]
mod openrouter_usage;
use plakous::subscriptions::NativeProvider;
use plakous_host_protocol::views::presentation::{
    SessionLedgerView, UsageCostView, UsageLimitsView, UsageMeterReading,
    UsageMeterView, UsageMoney, UsageMoneyOverflow, UsageMoneyView, UsageVertical,
    VerticalUsageState, VerticalUsageView,
};

/// Width of the Limits bar, in cells. The fill is the floored percent *left*,
/// matching provider truncation, so a bar never overstates the allowance that
/// remains: a full bar is an untouched limit, an empty bar a reached one.
pub const LIMIT_BAR_CELLS: usize = 20;

/// Black square (U+25A0). Fill and empty share this glyph so the unused track
/// cannot overrun the fill. It is mid-cell like `[` `]` in Ghostty, iTerm,
/// tmux, and herdr — a lower-block sits on the baseline, a box-drawing
/// horizontal is centered but too thin. Empty cells are painted grey.
pub const LIMIT_BAR_FILL: char = '\u{25a0}';

/// Grey SGR wrapped around unused bar cells. The glyph is still
/// [`LIMIT_BAR_FILL`]; only the colour recedes.
const LIMIT_BAR_EMPTY_SGR: &str = "\u{1b}[90m";
const LIMIT_BAR_RESET_SGR: &str = "\u{1b}[0m";

/// How long a successful Usage projection stays current for idle `/usage` and
/// Usage/Context tab opens. The meters are 5-hour and weekly windows; a minute
/// is enough to stop Claude's `/api/oauth/usage` 429s from tab switching, and
/// short enough that a real reset is not hidden. In-turn `/usage` still serves
/// the held projection with its age instead of re-querying.
pub const USAGE_PROJECTION_FRESHNESS: Duration = Duration::from_secs(60);

/// Returns whether `age` is still within [`USAGE_PROJECTION_FRESHNESS`].
///
/// A fresh cache is served as current (`stale_age_seconds = None`), not as the
/// in-turn stale overlay.
#[must_use]
pub fn cached_if_fresh(view: &UsageLimitsView, age: Duration) -> Option<UsageLimitsView> {
    if projection_is_lock_contention(view) {
        return None;
    }
    (age < USAGE_PROJECTION_FRESHNESS).then(|| {
        let mut view = view.clone();
        view.stale_age_seconds = None;
        view
    })
}

/// Keeps a previous Ready vertical when the new read is only a rate-limit
/// or a Busy lock miss.
///
/// Claude's usage GET 429s under rapid tab opens, and a sibling flock can
/// miss as Busy. The last Ready meters are still a true observation;
/// replacing them with those sentences throws away numbers the host already
/// holds.
#[must_use]
pub fn preserve_ready_across_rate_limit(
    mut incoming: UsageLimitsView,
    previous: Option<&UsageLimitsView>,
) -> UsageLimitsView {
    let Some(previous) = previous else {
        return incoming;
    };
    for vertical in &mut incoming.verticals {
        // Named retention needs credential/consent fences. Until those are
        // carried here, a scoped Busy/429 is more honest than an old quota.
        if vertical
            .vertical
            .account()
            .parse::<crate::hosted::account::AccountRef>()
            .is_ok_and(|account| account.is_named())
        {
            continue;
        }
        if !matches!(
            &vertical.state,
            VerticalUsageState::Unavailable { reason }
                if is_rate_limited_reason(reason) || is_busy_reason(reason)
        ) {
            continue;
        }
        if let Some(kept) = previous.verticals.iter().find(|candidate| {
            candidate.vertical == vertical.vertical
                && matches!(candidate.state, VerticalUsageState::Ready { .. })
        }) {
            *vertical = kept.clone();
        }
    }
    incoming
}

/// Whether `reason` is the rate-limit sentence [`unavailable_reason`] emits.
#[must_use]
pub fn is_rate_limited_reason(reason: &str) -> bool {
    reason == USAGE_RATE_LIMITED_REASON
}

/// Plak's Usage roster, in presentation order.
///
/// The protocol carries a vertical as an account id plus its operator-facing
/// label; the roster that fills it is product data and lives here, so the
/// neutral crate holds no closed list of Plak's accounts.
#[must_use]
pub fn product_verticals() -> [UsageVertical; 4] {
    let verticals: Vec<_> = crate::hosted::capabilities::ROUTES
        .iter()
        .filter_map(|route| {
            route
                .usage_label
                .map(|label| UsageVertical::new(route.account, label))
        })
        .collect();
    // Preserve the existing fixed-array API without a second route roster.
    match verticals.try_into() {
        Ok(verticals) => verticals,
        Err(_) => unreachable!("Usage registry must contain four verticals"),
    }
}

/// The ChatGPT/Codex OAuth subscription vertical.
#[must_use]
pub fn codex_vertical() -> UsageVertical {
    vertical_for_route(&crate::hosted::capabilities::CODEX)
}

/// The `SuperGrok` OAuth subscription vertical.
#[must_use]
pub fn supergrok_vertical() -> UsageVertical {
    vertical_for_route(&crate::hosted::capabilities::GROK)
}

/// The Claude OAuth subscription vertical.
#[must_use]
pub fn claude_vertical() -> UsageVertical {
    vertical_for_route(&crate::hosted::capabilities::CLAUDE)
}

/// The `OpenRouter` inference-key vertical.
#[must_use]
pub fn openrouter_vertical() -> UsageVertical {
    vertical_for_route(&crate::hosted::capabilities::OPENROUTER)
}

fn vertical_for_route(route: &crate::hosted::capabilities::RouteCapability) -> UsageVertical {
    match route.usage_label {
        Some(label) => UsageVertical::new(route.account, label),
        None => unreachable!("route must have a Usage vertical"),
    }
}

/// Whether `reason` is the Busy sentence [`unavailable_reason`] emits.
#[must_use]
pub fn is_busy_reason(reason: &str) -> bool {
    reason == USAGE_BUSY_REASON
}

/// Whether this projection is only a lock miss — no Ready meters, at least
/// one Busy vertical.
///
/// A lock miss is contention, not a stable observation. Serving it as a
/// fresh idle cache would paint Busy for a minute and make the operator
/// bounce through `plakd usage` to unstick the client.
#[must_use]
pub fn projection_is_lock_contention(view: &UsageLimitsView) -> bool {
    let mut any_busy = false;
    for vertical in &view.verticals {
        match &vertical.state {
            VerticalUsageState::Ready { .. } => return false,
            VerticalUsageState::Unavailable { reason } if is_busy_reason(reason) => {
                any_busy = true;
            }
            _ => {}
        }
    }
    any_busy
}

/// One vertical's terminal observation, as the host collected it.
#[derive(Clone, Debug)]
pub enum VerticalObservation {
    /// No ready credential exists for this vertical.
    NotConnected,
    /// A native subscription allowance read completed.
    Native(SubscriptionUsageRead),
    /// An `OpenRouter` allowance read and its product-supplied safe key label.
    OpenRouterKey(Box<OpenRouterKeyUsage>, String),
    /// A credential exists but no allowance can truthfully be reported.
    Unavailable(String),
    /// The selected inference key was rejected, with its original source retained.
    RejectedKey {
        /// Neutral failure facts.
        reason: String,
        /// Selected key source.
        source: plakous_host_protocol::views::KeySource,
    },
}

/// Builds the one Usage projection every surface renders.
///
/// `observations` need not be complete or ordered: any vertical the caller did
/// not supply is listed as `NotConnected`, so all four are always present.
#[must_use]
pub fn project_limits(
    observations: impl IntoIterator<Item = (UsageVertical, VerticalObservation)>,
    session: SessionLedgerView,
) -> UsageLimitsView {
    let collected: Vec<(UsageVertical, VerticalObservation)> = observations.into_iter().collect();
    let mut roster = product_verticals().to_vec();
    for (vertical, _) in &collected {
        if !roster.contains(vertical) {
            roster.push(vertical.clone());
        }
    }
    let verticals = roster
        .into_iter()
        .map(|vertical| {
            let observation = collected
                .iter()
                .find(|(candidate, _)| *candidate == vertical)
                .map_or(&VerticalObservation::NotConnected, |(_, value)| value);
            project_vertical(vertical, observation)
        })
        .collect();
    UsageLimitsView {
        verticals,
        session,
        stale_age_seconds: None,
    }
}

fn project_vertical(
    vertical: UsageVertical,
    observation: &VerticalObservation,
) -> VerticalUsageView {
    match observation {
        VerticalObservation::NotConnected => VerticalUsageView {
            vertical,
            account_email: None,
            plan_label: None,
            observed_at: None,
            state: VerticalUsageState::NotConnected,
            balances: Vec::new(),
            money: None,
            repair: None,
        },
        VerticalObservation::Unavailable(reason) => VerticalUsageView {
            vertical,
            account_email: None,
            plan_label: None,
            observed_at: None,
            state: VerticalUsageState::Unavailable {
                reason: reason.clone(),
            },
            balances: Vec::new(),
            money: None,
            repair: None,
        },
        VerticalObservation::Native(read) => plakd_accounts::usage::project_native(vertical, read),
        VerticalObservation::RejectedKey { reason, source } => VerticalUsageView {
            vertical,
            account_email: None,
            plan_label: None,
            observed_at: None,
            state: VerticalUsageState::Unavailable {
                reason: reason.clone(),
            },
            balances: Vec::new(),
            money: None,
            repair: Some(plakous_host_protocol::views::UsageRepair::RejectedKey(
                *source,
            )),
        },
        VerticalObservation::OpenRouterKey(usage, label) => {
            openrouter_usage::project(vertical, usage, label)
        }
    }
}

/// Builds the session ledger the Usage surfaces report.
///
/// `cost` is always `not available`: no Plakous provider route reports a cost,
/// and `$0` for an unknown cost is forbidden.
#[must_use]
pub fn project_session_ledger(
    input_tokens: u64,
    cached_input_tokens: u64,
    output_tokens: u64,
    reasoning_tokens: u64,
    model_calls: u64,
    reporting_model_calls: u64,
    turn_wall_time: Option<Duration>,
) -> SessionLedgerView {
    SessionLedgerView {
        input_tokens,
        cached_input_tokens,
        output_tokens,
        reasoning_tokens,
        model_calls,
        reporting_model_calls,
        turn_wall_time: turn_wall_time.map(format_duration),
        cost: UsageCostView::NotAvailable {
            reason: if model_calls > reporting_model_calls {
                "not reported for some calls".to_owned()
            } else {
                "no provider reported a cost".to_owned()
            },
        },
    }
}

/// Renders the projection as the shared plain-text Limits block.
#[must_use]
pub fn render_limits_text(view: &UsageLimitsView) -> String {
    let mut out = String::from("Limits\n");
    if let Some(age) = view.stale_age_seconds {
        let _ = writeln!(
            out,
            "\nShowing the last projection, {} old; a turn is in flight.",
            format_duration(Duration::from_secs(age))
        );
    }
    let label_width = limits_label_width(view);
    for vertical in &view.verticals {
        out.push('\n');
        let _ = writeln!(out, "{}", vertical.vertical.provider_label());
        // The account and its plan are their own line; the header names only
        // the vertical (spec 02 §7.2).
        match (
            vertical.account_email.as_deref(),
            vertical.plan_label.as_deref(),
        ) {
            (Some(email), Some(plan)) => {
                let _ = writeln!(out, "  Account: {email} ({plan})");
            }
            (Some(email), None) => {
                let _ = writeln!(out, "  Account: {email}");
            }
            (None, Some(plan)) => {
                let _ = writeln!(out, "  Account: {plan}");
            }
            (None, None) => {}
        }
        match &vertical.state {
            VerticalUsageState::NotConnected => {
                let _ = writeln!(out, "not connected");
            }
            VerticalUsageState::Unavailable { reason } => {
                let _ = writeln!(out, "  {reason}");
            }
            VerticalUsageState::Ready { meters } => {
                if meters.is_empty() {
                    let _ = writeln!(
                        out,
                        "  the provider reported no allowance meters; usage is unknown"
                    );
                }
                for meter in meters.iter().filter(|meter| meter.group.is_none()) {
                    render_meter(&mut out, meter, "", label_width);
                }
                // Grouped meters follow as indented sub-blocks under their
                // own name, in first-seen order.
                let mut seen: Vec<&str> = Vec::new();
                for group in meters.iter().filter_map(|meter| meter.group.as_deref()) {
                    if seen.contains(&group) {
                        continue;
                    }
                    seen.push(group);
                    let _ = writeln!(out, "  {group}:");
                    for meter in meters
                        .iter()
                        .filter(|meter| meter.group.as_deref() == Some(group))
                    {
                        render_meter(&mut out, meter, "  ", label_width);
                    }
                }
            }
        }
        // Provider-reported balances close the block: they are amounts, not
        // allowances, so they never take a bar.
        for balance in &vertical.balances {
            let _ = writeln!(out, "  {:<label_width$}  {}", balance.label, balance.value);
        }
    }
    out.push('\n');
    render_session_ledger(&mut out, &view.session);
    out
}

/// Shared label column: the widest ungrouped label, group name, or indented
/// grouped label, so every bar starts in the same column.
fn limits_label_width(view: &UsageLimitsView) -> usize {
    let mut width = 0;
    for vertical in &view.verticals {
        for balance in &vertical.balances {
            width = width.max(balance.label.chars().count());
        }
        let VerticalUsageState::Ready { meters } = &vertical.state else {
            continue;
        };
        for meter in meters {
            let indent = if meter.group.is_some() { 2 } else { 0 };
            width = width.max(indent + meter.label.chars().count());
            if let Some(group) = meter.group.as_deref() {
                width = width.max(group.chars().count());
            }
        }
    }
    width
}

fn render_meter(out: &mut String, meter: &UsageMeterView, indent: &str, label_width: usize) {
    let reset = meter
        .resets_at
        .as_ref()
        .map_or_else(String::new, |resets| format!(" (resets {resets})"));
    let label = format!("{indent}{}", meter.label);
    match &meter.reading {
        UsageMeterReading::Percent {
            floored_percent,
            percent_left,
            ..
        } => {
            let left = percent_left.map_or_else(
                || 100_u8.saturating_sub(*floored_percent),
                |left| left.min(100),
            );
            let _ = writeln!(
                out,
                "  {label:<label_width$}  {} {left:>3}% left{reset}",
                limit_bar(left)
            );
        }
        UsageMeterReading::Amounts { entries } => {
            let rendered: Vec<String> = entries
                .iter()
                .map(|entry| format!("{} {}", entry.value, entry.label))
                .collect();
            let _ = writeln!(
                out,
                "  {label:<label_width$}  {}{reset}",
                rendered.join(" · ")
            );
        }
        UsageMeterReading::Unreported => {
            let _ = writeln!(
                out,
                "  {label:<label_width$}  {}{reset}",
                plakous_host_protocol::views::presentation::USAGE_NOT_REPORTED
            );
        }
    }
}

fn render_session_ledger(out: &mut String, session: &SessionLedgerView) {
    let _ = writeln!(out, "Session usage (since opened; resets on host restart):");
    let _ = writeln!(
        out,
        "  Input tokens:   {} ({} cached)",
        session.input_tokens, session.cached_input_tokens
    );
    let _ = writeln!(
        out,
        "  Output tokens:  {} ({} reasoning)",
        session.output_tokens, session.reasoning_tokens
    );
    // Host-measured turn wall time, not a provider-reported API duration: it
    // includes local tool execution and any approval wait (spec 02 §7.2).
    let wall_time = session.turn_wall_time.as_deref().unwrap_or("not available");
    let _ = writeln!(
        out,
        "  Model calls:    {} · turn wall time (host-measured): {wall_time}",
        session.model_calls
    );
    let cost = match &session.cost {
        UsageCostView::NotAvailable { reason } => format!("not available ({reason})"),
        UsageCostView::Reported { amount } => amount.clone(),
    };
    let _ = writeln!(out, "  Cost:           {cost}");
}

/// Renders the exactly-`LIMIT_BAR_CELLS`-wide bracketed bar whose fill is the
/// floored percent **left**: a full bar is an untouched limit (spec 02 §7.2).
/// Empty cells use the same mid-cell square as fill and a grey SGR, so they
/// cannot sit taller than the fill.
#[must_use]
pub fn limit_bar(percent_left: u8) -> String {
    let filled = usize::from(percent_left.min(100))
        .saturating_mul(LIMIT_BAR_CELLS)
        .saturating_div(100);
    let empty = LIMIT_BAR_CELLS.saturating_sub(filled);
    let mut bar = String::with_capacity(LIMIT_BAR_CELLS * 3 + 16);
    bar.push('[');
    bar.extend(std::iter::repeat_n(LIMIT_BAR_FILL, filled));
    if empty > 0 {
        bar.push_str(LIMIT_BAR_EMPTY_SGR);
        bar.extend(std::iter::repeat_n(LIMIT_BAR_FILL, empty));
        bar.push_str(LIMIT_BAR_RESET_SGR);
    }
    bar.push(']');
    bar
}

fn format_duration(value: Duration) -> String {
    let seconds = value.as_secs();
    let (hours, minutes, seconds) = (seconds / 3_600, (seconds % 3_600) / 60, seconds % 60);
    if hours > 0 {
        format!("{hours}h{minutes:02}m{seconds:02}s")
    } else if minutes > 0 {
        format!("{minutes}m{seconds:02}s")
    } else {
        format!("{seconds}s")
    }
}

/// Returns the operator-facing label for one native subscription vertical.
#[must_use]
pub const fn subscription_provider_label(provider: NativeProvider) -> &'static str {
    let Some(route) = crate::hosted::capabilities::for_native(provider) else {
        unreachable!()
    };
    match route.subscription_label {
        Some(label) => label,
        None => unreachable!(),
    }
}

#[cfg(test)]
mod tests;
