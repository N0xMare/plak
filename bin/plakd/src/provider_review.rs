//! Credential-free review advisories for compiled provider contracts.

use std::io::{self, Write};

const WARNING_WINDOW: u64 = 14 * 86_400;
const SURFACES: [(&str, &str); 7] = [
    ("codex", "Codex OAuth"),
    ("openrouter", "OpenRouter Chat"),
    ("xai-api", "xAI Platform API"),
    ("openai", "OpenAI Platform API"),
    ("grok", "Grok OAuth"),
    ("claude", "Claude OAuth"),
    ("anthropic", "Anthropic API"),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum ReviewState {
    DueSoon,
    Overdue,
}

#[derive(Clone, Copy, Debug, serde::Serialize)]
pub(crate) struct ReviewNotice {
    route: &'static str,
    due_at_unix_seconds: u64,
    state: ReviewState,
    #[serde(skip)]
    label: &'static str,
}

impl std::fmt::Display for ReviewNotice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let timing = match self.state {
            ReviewState::DueSoon => "is due",
            ReviewState::Overdue => "was due",
        };
        let date = crate::presentation::format_unix_seconds(self.due_at_unix_seconds);
        write!(
            f,
            "Warning: {} compatibility review {timing} on {date}; this date does not disable the route. Check for a newly reviewed build.",
            self.label
        )
    }
}

pub(crate) fn notices(now: u64, route: Option<&str>) -> impl Iterator<Item = ReviewNotice> + '_ {
    SURFACES.into_iter().filter_map(move |(account, label)| {
        if route.is_some_and(|route| route != account) {
            return None;
        }
        let due_at_unix_seconds =
            plakous_hosted::capabilities::for_account(account)?.review_deadline()?;
        if due_at_unix_seconds > now.saturating_add(WARNING_WINDOW) {
            return None;
        }
        Some(ReviewNotice {
            route: account,
            due_at_unix_seconds,
            state: if now < due_at_unix_seconds {
                ReviewState::DueSoon
            } else {
                ReviewState::Overdue
            },
            label,
        })
    })
}

pub(crate) fn write_warnings(
    output: &mut dyn Write,
    notices: impl IntoIterator<Item = ReviewNotice>,
) -> io::Result<usize> {
    let mut count = 0;
    for notice in notices {
        writeln!(output, "{notice}")?;
        count += 1;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakous_hosted::capabilities::RouteCapability;

    #[test]
    fn each_route_reports_a_typed_advisory_across_its_review_date() {
        for (route, _) in SURFACES {
            let Some(due) = plakous_hosted::capabilities::for_account(route)
                .and_then(RouteCapability::review_deadline)
            else {
                panic!("missing review date for {route}");
            };
            assert_eq!(notices(due - WARNING_WINDOW - 1, Some(route)).count(), 0);
            for (now, state) in [
                (due - WARNING_WINDOW, ReviewState::DueSoon),
                (due, ReviewState::Overdue),
                (due + 1, ReviewState::Overdue),
            ] {
                let report: Vec<_> = notices(now, Some(route)).collect();
                assert_eq!(report.len(), 1);
                assert_eq!(report[0].state, state);
                assert_eq!(report[0].due_at_unix_seconds, due);
                assert!(report[0].to_string().contains("does not disable the route"));
            }
        }
    }
}
