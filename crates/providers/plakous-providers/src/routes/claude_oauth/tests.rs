use super::*;
use crate::transport::{HeaderMap, HeaderName, HeaderValue};

fn envelope(message: &str, kind: &str) -> Vec<u8> {
    serde_json::json!({"type":"error","error":{"type":kind,"message":message}})
        .to_string()
        .into_bytes()
}

#[test]
fn only_a_400_naming_a_beta_this_build_sends_is_drift() {
    for docs in ["docs.anthropic.com", "docs.claude.com"] {
        let message = format!(
            "Unexpected value(s) `effort-2025-11-24` for the `anthropic-beta` header. Please consult our documentation at {docs} or try again without the header."
        );
        assert!(unknown_beta(
            400,
            &envelope(&message, "invalid_request_error")
        ));
    }
    let ours = "Unexpected value(s) `effort-2025-11-24` for the `anthropic-beta` header.";
    let foreign = "Unexpected value(s) `unrequested-beta` for the `anthropic-beta` header.";
    assert!(!unknown_beta(
        400,
        &envelope(foreign, "invalid_request_error")
    ));
    for status in [401, 403, 429, 500] {
        assert!(!unknown_beta(
            status,
            &envelope(ours, "invalid_request_error")
        ));
    }
    assert!(!unknown_beta(400, &envelope(ours, "authentication_error")));
    assert!(!unknown_beta(
        400,
        &envelope("invalid max_tokens", "invalid_request_error")
    ));
    assert!(!unknown_beta(400, b"not JSON"));
    assert!(
        CompatibilityDrift::UnknownBeta
            .message("Claude")
            .contains("install a newer build")
    );
}

fn notice(lines: &[(&'static str, &'static str)]) -> Option<(String, Option<u64>)> {
    let mut headers = HeaderMap::new();
    for (name, value) in lines {
        headers.append(
            HeaderName::from_static(name),
            HeaderValue::from_static(value),
        );
    }
    subscription_limit_notice(&headers.iter().collect::<Vec<_>>())
}

const REJECTED: (&str, &str) = ("anthropic-ratelimit-unified-status", "rejected");
const WEEKLY: (&str, &str) = (
    "anthropic-ratelimit-unified-representative-claim",
    "seven_day",
);

#[test]
fn each_reviewed_window_is_named_with_its_reset() {
    for (claim, name) in [
        ("five_hour", "session limit"),
        ("seven_day", "weekly limit"),
        ("seven_day_opus", "Opus limit"),
        ("seven_day_sonnet", "Sonnet limit"),
    ] {
        let found = notice(&[
            REJECTED,
            ("anthropic-ratelimit-unified-representative-claim", claim),
            ("anthropic-ratelimit-unified-reset", "253402300799"),
        ]);
        assert_eq!(
            found,
            Some((
                format!(
                    "You've hit your Claude {name}; try again after Fri, 31 Dec 9999 23:59:59 GMT, or switch to another Claude account."
                ),
                Some(253_402_300_799)
            ))
        );
    }
}

#[test]
fn a_missing_past_or_malformed_reset_keeps_the_limit_without_a_time() {
    for reset in [
        None,
        Some("1000000000"),
        Some("soon"),
        Some("1.5e9"),
        Some(""),
    ] {
        let mut lines = vec![REJECTED, WEEKLY];
        if let Some(reset) = reset {
            lines.push(("anthropic-ratelimit-unified-reset", reset));
        }
        assert_eq!(
            notice(&lines),
            Some((
                "You've hit your Claude weekly limit; try again after it resets, or switch to another Claude account.".to_owned(),
                None
            )),
            "{reset:?}"
        );
    }
}

#[test]
fn anything_short_of_an_exact_rejected_window_claim_establishes_nothing() {
    let claim = |value| ("anthropic-ratelimit-unified-representative-claim", value);
    let overage = |value| ("anthropic-ratelimit-unified-overage-status", value);
    for lines in [
        vec![],
        vec![WEEKLY],
        vec![REJECTED],
        vec![("anthropic-ratelimit-unified-status", "allowed"), WEEKLY],
        vec![REJECTED, REJECTED, WEEKLY],
        vec![REJECTED, WEEKLY, WEEKLY],
        vec![REJECTED, claim("overage")],
        vec![REJECTED, claim("seven_day_overage_included")],
        vec![REJECTED, claim("unknown_limit")],
        vec![REJECTED, WEEKLY, overage("allowed")],
        vec![REJECTED, WEEKLY, overage("allowed_warning")],
    ] {
        assert_eq!(notice(&lines), None, "{lines:?}");
    }
    assert!(notice(&[REJECTED, WEEKLY, overage("rejected")]).is_some());
}

/// The overage claim names the Fable family's included window only: on a
/// Fable model a 429 ends as exhausted quota, on any other model it stays a
/// retryable rate limit.
#[test]
fn the_overage_claim_is_a_fable_limit_only_on_the_fable_family() {
    let mut headers = HeaderMap::new();
    headers.append(
        HeaderName::from_static(CLAIM),
        HeaderValue::from_static("seven_day_overage_included"),
    );
    let headers = Headers::from_host(headers);
    let body = envelope("rate limited", "rate_limit_error");
    for model in ["claude-fable-5-1", "claude-fable-5-2"] {
        let error = classify_error(model, 429, &headers, &body);
        assert_eq!(
            error.as_ref().map(ModelError::kind),
            Some(plakous_model::ModelErrorKind::QuotaExceeded),
            "{model}"
        );
        assert_eq!(
            error.as_ref().map(ModelError::message),
            Some("You've reached your Fable limit."),
            "{model}"
        );
    }
    for model in ["claude-opus-5-5", "claude-sonnet-5", "claude-fable-5"] {
        assert!(
            classify_error(model, 429, &headers, &body).is_none(),
            "{model}"
        );
    }
}

/// The reset header is about the window the claim names, whichever it is.
#[test]
fn a_rejected_window_carries_its_reset_on_the_error() {
    for (model, claim) in [
        ("claude-opus-5-5", "seven_day"),
        ("claude-fable-5-2", "seven_day_overage_included"),
    ] {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            REJECTED,
            (CLAIM, claim),
            ("anthropic-ratelimit-unified-reset", "253402300799"),
        ] {
            headers.append(
                HeaderName::from_static(name),
                HeaderValue::from_static(value),
            );
        }
        let body = envelope("rate limited", "rate_limit_error");
        let error = classify_error(model, 429, &Headers::from_host(headers), &body);
        assert_eq!(
            error.and_then(|error| error.quota_resets_at()),
            Some(253_402_300_799),
            "{model}"
        );
    }
}
