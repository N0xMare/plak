//! The Usage projection of one native subscription allowance read: the
//! meters, balances and wording a host renders, and the view the credential
//! gateway returns for an allowance read. The product's full Usage roster,
//! `OpenRouter` keys and the session ledger stay with the host.

use plakd_wire_types::views::presentation::{
    UsageBalanceView, UsageMeterReading, UsageMeterView, UsageMoney, UsageMoneyOverflow,
    UsageMoneyView, UsageVertical, VerticalUsageState, VerticalUsageView,
};
use plakous::model::{
    SUBSCRIPTION_BALANCE_PAY_AS_YOU_GO, SUBSCRIPTION_BALANCE_PREPAID_CREDITS,
    SubscriptionUsageBalance, SubscriptionUsagePeriod, SubscriptionUsageSnapshot,
};

use crate::{AccountRef, Vertical};

/// The Usage vertical for one account: a named account is labelled by its
/// own name, a default by its route's label. `None` for routes without one.
#[must_use]
pub fn usage_vertical(account: &AccountRef) -> Option<UsageVertical> {
    let label = account.vertical().usage_label()?;
    Some(UsageVertical::new(
        account.as_str(),
        if account.is_named() {
            account.as_str()
        } else {
            label
        },
    ))
}

/// Whether `account` names an account on `vertical`.
fn on(account: &str, vertical: Vertical) -> bool {
    account
        .parse::<AccountRef>()
        .is_ok_and(|account| account.vertical() == vertical)
}

/// Projects one native subscription allowance read for `vertical`: the
/// Usage row a host shows and the credential gateway returns for it.
#[must_use]
pub fn project_native(
    vertical: UsageVertical,
    snapshot: &SubscriptionUsageSnapshot,
) -> VerticalUsageView {
    let meters = native_meters(&vertical, snapshot);
    VerticalUsageView {
        vertical,
        account_email: snapshot.account().map(str::to_owned),
        plan_label: snapshot.plan().map(title_case),
        observed_at: Some(format_unix_seconds(snapshot.observed_at().seconds())),
        state: VerticalUsageState::Ready { meters },
        balances: snapshot
            .balances()
            .iter()
            .filter(|balance| report_balance(balance))
            .map(balance_view)
            .collect(),
        money: Some(native_money(snapshot)),
        repair: None,
    }
}

fn native_money(
    snapshot: &SubscriptionUsageSnapshot,
) -> Result<UsageMoneyView, UsageMoneyOverflow> {
    fn micros(value: Option<i64>) -> Result<Option<i64>, UsageMoneyOverflow> {
        value
            .map(|cents| cents.checked_mul(10_000).ok_or(UsageMoneyOverflow))
            .transpose()
    }
    let mut balances = Vec::new();
    for balance in snapshot.balances() {
        let (remaining_micros, used_micros, cap_micros) = (
            micros(balance.remaining_cents())?,
            micros(balance.used_cents())?,
            micros(balance.cap_cents())?,
        );
        if remaining_micros.is_none() && used_micros.is_none() && cap_micros.is_none() {
            continue;
        }
        let view = balance_view(balance);
        balances.push(UsageMoney {
            currency: "USD",
            remaining_micros,
            used_micros,
            cap_micros,
            display: format!("{}: {}", view.label, view.value),
        });
    }
    Ok(UsageMoneyView {
        balances,
        meters: Vec::new(),
    })
}

/// Whether a provider-reported balance is worth a product line.
///
/// A prepaid remaining of `$0` and a pay-as-you-go cap of `$0` are the
/// provider saying those features are unused / switched off. Grok Build's
/// `/usage` omits them; printing `$0.00` here made `SuperGrok` look empty.
fn report_balance(balance: &SubscriptionUsageBalance) -> bool {
    match balance.id() {
        SUBSCRIPTION_BALANCE_PREPAID_CREDITS => balance.remaining_cents() != Some(0),
        SUBSCRIPTION_BALANCE_PAY_AS_YOU_GO => balance.cap_cents() != Some(0),
        _ => true,
    }
}

/// Names one provider-reported balance and formats the amounts it carries.
///
/// The label is chosen from the neutral balance identity; an amount the
/// provider did not report is omitted from the clause, never printed as `$0`.
fn balance_view(balance: &SubscriptionUsageBalance) -> UsageBalanceView {
    let label = match balance.id() {
        SUBSCRIPTION_BALANCE_PREPAID_CREDITS => "Credits",
        SUBSCRIPTION_BALANCE_PAY_AS_YOU_GO => "Pay as you go",
        other => other,
    };
    let mut clauses = Vec::new();
    // A reported zero cap is the provider stating the allowance is switched
    // off, which reads better as words than as `$0.00 used of $0.00 cap`.
    if balance.id() == SUBSCRIPTION_BALANCE_PAY_AS_YOU_GO && balance.cap_cents() == Some(0) {
        return UsageBalanceView {
            label: label.to_owned(),
            value: "not enabled".to_owned(),
        };
    }
    if let Some(remaining) = balance.remaining_cents() {
        clauses.push(format_cents(remaining));
    }
    if let Some(used) = balance.used_cents() {
        clauses.push(format!("{} used", format_cents(used)));
    }
    if let Some(cap) = balance.cap_cents() {
        clauses.push(format!("of {} cap", format_cents(cap)));
    }
    UsageBalanceView {
        label: label.to_owned(),
        value: if clauses.is_empty() {
            "not reported".to_owned()
        } else {
            clauses.join(" ")
        },
    }
}

/// Formats a provider-reported minor-unit amount as USD.
fn format_cents(cents: i64) -> String {
    #[expect(
        clippy::cast_precision_loss,
        reason = "cent counts stay far below 2^53 and the rendering is display-only"
    )]
    let dollars = cents as f64 / 100.0;
    format!("${dollars:.2}")
}

/// Projects native percent meters, longest window first so the spec's
/// weekly-before-5h ordering falls out of the provider's own durations.
fn native_meters(
    vertical: &UsageVertical,
    snapshot: &SubscriptionUsageSnapshot,
) -> Vec<UsageMeterView> {
    let mut meters = Vec::new();
    for meter in snapshot.meters() {
        let mut windows: Vec<_> = meter
            .windows()
            .iter()
            .map(|window| {
                let seconds = match window.period() {
                    Some(SubscriptionUsagePeriod::Rolling { duration_seconds }) => {
                        *duration_seconds
                    }
                    Some(SubscriptionUsagePeriod::ProviderPeriod { .. }) | None => 0,
                };
                (seconds, window)
            })
            .collect();
        windows.sort_by_key(|(seconds, _)| std::cmp::Reverse(*seconds));
        for (seconds, window) in windows {
            let exact = window.used_percent().get();
            let (group, label) = meter_identity(
                vertical,
                meter.id(),
                meter.name(),
                window.name(),
                seconds,
                window.period(),
            );
            meters.push(UsageMeterView {
                label,
                group,
                reading: UsageMeterReading::Percent {
                    floored_percent: floor_percent(exact),
                    exact_percent: format_percent(exact),
                    percent_left: Some(floor_percent_left(exact)),
                },
                resets_at: window
                    .ends_at()
                    .and_then(|timestamp| reset_instant(timestamp.seconds())),
            });
        }
    }
    meters
}

/// A meter's `(group, label)`: the primary meter of a vertical sits at the
/// vertical's own level, and every extra metered feature names itself as a
/// group so two windows can never be confused for one (spec 02 §7.2).
fn meter_identity(
    vertical: &UsageVertical,
    meter_id: &str,
    meter_name: Option<&str>,
    window_name: Option<&str>,
    duration_seconds: u64,
    period: Option<&SubscriptionUsagePeriod>,
) -> (Option<String>, String) {
    // SuperGrok reports exactly one included-credit window, and names its own
    // cadence in the period type. An unnamed cadence stays "Usage limit"
    // rather than being guessed as weekly.
    if on(vertical.account(), Vertical::Grok) {
        let kind = match period {
            Some(SubscriptionUsagePeriod::ProviderPeriod { kind, .. }) => kind.as_str(),
            Some(SubscriptionUsagePeriod::Rolling { .. }) | None => "",
        };
        let label = if kind.contains("WEEKLY") {
            "Weekly limit"
        } else if kind.contains("MONTHLY") {
            "Monthly limit"
        } else {
            "Usage limit"
        };
        return (None, label.to_owned());
    }
    if on(vertical.account(), Vertical::Claude) {
        let window = match (window_name, duration_seconds) {
            (Some("five_hour"), _) | (_, 18_000) => "5h limit".to_owned(),
            (Some("seven_day"), _) | (_, 604_800) => "Weekly limit".to_owned(),
            (Some(name), _) => format!("{name} limit"),
            (None, _) => "Limit".to_owned(),
        };
        if meter_id == "claude" {
            return (None, window);
        }
        let feature = meter_name.unwrap_or(meter_id);
        return (Some(format!("{feature} limit")), window);
    }
    let window = match (window_name, duration_seconds) {
        (_, 18_000) => "5h limit".to_owned(),
        (_, 604_800) => "Weekly limit".to_owned(),
        (_, seconds) if seconds > 0 && seconds % 86_400 == 0 => {
            format!("{}-day limit", seconds / 86_400)
        }
        (_, seconds) if seconds > 0 && seconds % 3_600 == 0 => {
            format!("{}h limit", seconds / 3_600)
        }
        (Some(name), _) => format!("{name} limit"),
        (None, _) => "Limit".to_owned(),
    };
    // The Codex primary meter is the plan itself; every other metered feature
    // becomes its own indented sub-block.
    if meter_id == "codex" {
        return (None, window);
    }
    let feature = meter_name.unwrap_or(meter_id);
    (Some(format!("{feature} limit")), window)
}

/// The whole percent of the allowance that remains, floored the same way the
/// provider truncates the percent it reports as used.
fn floor_percent_left(used_percent: f64) -> u8 {
    if !used_percent.is_finite() || used_percent <= 0.0 {
        return 100;
    }
    100_u8.saturating_sub(floor_percent(used_percent.ceil()))
}

fn floor_percent(value: f64) -> u8 {
    if !value.is_finite() || value <= 0.0 {
        return 0;
    }
    let floored = value.floor();
    if floored >= 100.0 {
        return 100;
    }
    // `floored` is finite and within 0..100 here, so the cast is exact.
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "value is finite and bounded to 0 through 99 immediately above"
    )]
    let percent = floored as u8;
    percent
}

fn format_percent(value: f64) -> String {
    let text = format!("{value:.2}");
    let trimmed = text.trim_end_matches('0').trim_end_matches('.');
    if trimmed.is_empty() {
        "0".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Formats a Unix second count as an operator-facing wall-clock timestamp.
///
/// Spec 02 §7.2: an observation is read against the operator's own clock, so it is
/// rendered in the local offset. When the process cannot determine that offset
/// the value is rendered in UTC and says so, rather than presenting a UTC
/// instant as if it were local time.
#[must_use]
pub fn format_unix_seconds(seconds: u64) -> String {
    let Ok(seconds) = i64::try_from(seconds) else {
        return seconds.to_string();
    };
    let Ok(timestamp) = time::OffsetDateTime::from_unix_timestamp(seconds) else {
        return seconds.to_string();
    };
    let (timestamp, suffix) = match time::UtcOffset::current_local_offset() {
        Ok(offset) => (timestamp.to_offset(offset), ""),
        Err(_) => (timestamp, " UTC"),
    };
    let Ok(description) = time::format_description::parse_borrowed::<2>(WALL_CLOCK_FORMAT) else {
        return seconds.to_string();
    };
    timestamp.format(&description).map_or_else(
        |_| seconds.to_string(),
        |rendered| format!("{rendered}{suffix}"),
    )
}

const WALL_CLOCK_FORMAT: &str = "[year]-[month]-[day] [hour]:[minute]";

/// Formats a reset as the RFC 3339 instant a client counts down from and
/// shows on its own clock. `None` for one past the years that form can name.
fn reset_instant(seconds: u64) -> Option<String> {
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(seconds).ok()?)
        .ok()?
        .format(&time::format_description::well_known::Rfc3339)
        .ok()
}

/// Title-cases a provider plan token for display: `pro` becomes `Pro`;
/// `ChatGPT Pro` is left alone because only a leading lowercase letter of each
/// word is raised. Nothing else about the wire value is changed.
fn title_case(plan: &str) -> String {
    plan.split(' ')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| {
                first.to_uppercase().chain(chars).collect()
            })
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakous::model::{
        SubscriptionUsageMeter, SubscriptionUsagePercent, SubscriptionUsageWindow, Timestamp,
    };

    /// A client counts down from a reset, so it leaves here as an instant
    /// with its zone and year, not as this machine's wall clock.
    #[test]
    fn a_reset_is_sent_as_an_instant() -> Result<(), Box<dyn std::error::Error>> {
        let window = SubscriptionUsageWindow::new(
            Some("five_hour".to_owned()),
            SubscriptionUsagePercent::new(12.0)?,
            None,
            Some(Timestamp::new(1_799_983_800, 0)?),
        )?;
        let meter = SubscriptionUsageMeter::new("claude".to_owned(), None, vec![window])?;
        let snapshot =
            SubscriptionUsageSnapshot::new(Timestamp::new(1_799_970_000, 0)?, None, vec![meter])?;
        let vertical = usage_vertical(&"claude".parse()?).ok_or("claude reports usage")?;
        let VerticalUsageState::Ready { meters } = project_native(vertical, &snapshot).state else {
            return Err("a snapshot is ready".into());
        };
        assert_eq!(meters[0].resets_at.as_deref(), Some("2027-01-15T03:30:00Z"));
        Ok(())
    }
}
