//! What the two Anthropic routes do on a real loopback exchange: provider
//! request ids, retries and their declines, the 401 refresh claim, typed
//! subscription limits and cancellation.

#[allow(dead_code, reason = "each binary uses part of the shared support")]
mod support;

use std::sync::atomic::Ordering;
use std::time::Duration;

use plakous_model::{CancellationToken, ModelErrorKind, ModelRetryDeclineReason, ReasoningEffort};
use plakous_providers::routes::anthropic_api;

use support::{Custodian, Outcome, Shape, TestResult};

const SONNET: &str = anthropic_api::CLAUDE_SONNET_5_MODEL_ID;

fn api_shape() -> Shape {
    Shape::new(SONNET, Some(ReasoningEffort::Low))
}

/// Every enrolled model admits low effort; some refuse disabled thinking.
fn claude_shape(model: &'static str) -> Shape {
    Shape::new(model, Some(ReasoningEffort::Low))
}

fn json_error(status: &str, headers: &str, kind: &str, message: &str) -> Vec<u8> {
    let body = format!(r#"{{"type":"error","error":{{"type":"{kind}","message":"{message}"}}}}"#);
    support::response(status, "application/json", headers, body.as_bytes())
}

async fn api_turn(replies: Vec<Vec<u8>>) -> TestResult<(Outcome, usize)> {
    let peer = support::peer(replies).await?;
    let configured = support::api(&api_shape(), &peer).await?;
    let outcome = support::turn(&configured, "hello", CancellationToken::new()).await?;
    Ok((outcome, peer.take().len()))
}

async fn claude_turn(
    model: &'static str,
    custodian: std::sync::Arc<Custodian>,
    replies: Vec<Vec<u8>>,
) -> TestResult<(Outcome, usize)> {
    let peer = support::peer(replies).await?;
    let configured = support::claude(&claude_shape(model), custodian, &peer).await?;
    let outcome = support::turn(&configured, "hello", CancellationToken::new()).await?;
    Ok((outcome, peer.take().len()))
}

#[tokio::test]
async fn the_provider_request_id_reaches_the_terminal_response() -> TestResult {
    let (outcome, sent) = api_turn(vec![support::sse(
        "req_local_01",
        &support::success(SONNET),
    )])
    .await?;
    let response = outcome.response().ok_or("completed")?;
    assert_eq!(response.provider_request_id(), Some("req_local_01"));
    assert_eq!(outcome.retries().len(), 0);
    assert_eq!(sent, 1);
    Ok(())
}

#[tokio::test]
async fn a_dropped_cost_only_turn_is_replayed_once() -> TestResult {
    let (outcome, sent) = api_turn(vec![
        Vec::new(),
        support::sse("req_retry_01", &support::success(SONNET)),
    ])
    .await?;
    assert!(
        outcome.response().is_some(),
        "{:?}",
        outcome.error().map(plakous_model::ModelError::message)
    );
    assert_eq!(outcome.retries().len(), 1);
    assert_eq!(sent, 2);
    Ok(())
}

#[tokio::test]
async fn a_401_claims_one_refresh_and_one_redispatch() -> TestResult {
    let unauthorized = || {
        json_error(
            "401 Unauthorized",
            "",
            "authentication_error",
            "invalid bearer",
        )
    };
    let ok = support::sse("req_retry_01", &support::success(SONNET));

    let custodian = Custodian::ready(true)?;
    let (outcome, sent) = claude_turn(SONNET, custodian.clone(), vec![unauthorized(), ok]).await?;
    assert!(
        outcome.response().is_some(),
        "{:?}",
        outcome.error().map(plakous_model::ModelError::message)
    );
    assert_eq!(custodian.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(sent, 2);

    // A second 401 ends the call: no further refresh or dispatch.
    let custodian = Custodian::ready(true)?;
    let (outcome, sent) = claude_turn(
        SONNET,
        custodian.clone(),
        vec![unauthorized(), unauthorized()],
    )
    .await?;
    let error = outcome.error().ok_or("a repeated 401 fails")?;
    assert_eq!(
        error.kind(),
        ModelErrorKind::Authentication,
        "{}",
        error.message()
    );
    assert_eq!(custodian.refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(sent, 2);
    Ok(())
}

#[tokio::test]
async fn a_refresh_that_keeps_the_rejected_grant_sends_nothing_more() -> TestResult {
    let (outcome, sent) = claude_turn(
        SONNET,
        Custodian::ready(false)?,
        vec![json_error(
            "401 Unauthorized",
            "",
            "authentication_error",
            "invalid bearer",
        )],
    )
    .await?;
    assert!(outcome.error().is_some());
    assert_eq!(sent, 1);
    Ok(())
}

#[tokio::test]
async fn an_attested_claude_subscription_limit_is_typed_quota_with_its_reset() -> TestResult {
    let reset = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs()
        + 86_400;
    let weekly = format!(
        "retry-after: 172800\r\nanthropic-ratelimit-unified-status: rejected\r\nanthropic-ratelimit-unified-representative-claim: seven_day\r\nanthropic-ratelimit-unified-reset: {reset}\r\n"
    );
    let notice = format!(
        "You've hit your Claude weekly limit; try again after {}, or switch to another Claude account.",
        httpdate::fmt_http_date(std::time::UNIX_EPOCH + Duration::from_secs(reset))
    );
    let limited = |headers: &str| {
        json_error(
            "429 Too Many Requests",
            headers,
            "rate_limit_error",
            "fixture rate limit",
        )
    };
    for (claude, headers, quota) in [
        (true, weekly.as_str(), true),
        (false, weekly.as_str(), false),
        (true, "retry-after: 172800\r\n", false),
        (
            true,
            "retry-after: 172800\r\nanthropic-ratelimit-unified-status: allowed\r\nanthropic-ratelimit-unified-representative-claim: seven_day\r\n",
            false,
        ),
    ] {
        let (outcome, sent) = if claude {
            claude_turn(SONNET, Custodian::ready(false)?, vec![limited(headers)]).await?
        } else {
            api_turn(vec![limited(headers)]).await?
        };
        let error = outcome.error().ok_or("a 429 fails")?;
        assert_eq!(
            error.kind() == ModelErrorKind::QuotaExceeded,
            quota,
            "claude={claude}: {}",
            error.message()
        );
        assert_eq!(
            error.message().contains(&notice),
            quota,
            "{}",
            error.message()
        );
        assert_eq!(sent, 1, "claude={claude}");
    }
    Ok(())
}

#[tokio::test]
async fn the_fable_included_limit_needs_one_exact_claim_on_a_429() -> TestResult {
    let included =
        "anthropic-ratelimit-unified-representative-claim: seven_day_overage_included\r\n";
    let unknown = "anthropic-ratelimit-unified-representative-claim: unknown_limit\r\n";
    let duplicate = format!("{included}{included}");
    for model in ["claude-fable-5-1", "claude-fable-5-2"] {
        for (status, headers, quota) in [
            ("429 Too Many Requests", included, true),
            ("429 Too Many Requests", "", false),
            ("429 Too Many Requests", unknown, false),
            ("429 Too Many Requests", duplicate.as_str(), false),
            ("400 Bad Request", included, false),
        ] {
            let headers = format!("retry-after: 172800\r\n{headers}");
            let reply = json_error(status, &headers, "rate_limit_error", "fixture rate limit");
            let (outcome, sent) = claude_turn(model, Custodian::ready(false)?, vec![reply]).await?;
            let error = outcome.error().ok_or("an error status fails")?;
            assert_eq!(
                error.kind() == ModelErrorKind::QuotaExceeded,
                quota,
                "{model} {status} {headers}"
            );
            assert_eq!(
                error.message().contains("You've reached your Fable limit."),
                quota,
                "{model} {}",
                error.message()
            );
            assert_eq!(sent, 1, "{model}");
        }
    }
    Ok(())
}

#[tokio::test]
async fn retry_advice_beyond_the_wait_budget_is_declined_at_once() -> TestResult {
    let (outcome, sent) = api_turn(vec![json_error(
        "429 Too Many Requests",
        "retry-after: 3600\r\n",
        "rate_limit_error",
        "fixture rate limit",
    )])
    .await?;
    let error = outcome.error().ok_or("a 429 fails")?;
    assert_eq!(error.kind(), ModelErrorKind::RateLimited);
    assert_eq!(outcome.retries().len(), 0);
    assert_eq!(
        outcome.declined(),
        [ModelRetryDeclineReason::AdviceBeyondBudget]
    );
    assert_eq!(sent, 1);
    Ok(())
}

#[tokio::test]
async fn terminal_retry_advice_and_billing_bodies_never_replay() -> TestResult {
    for (kind, header) in [
        ("rate_limit_error", "x-should-retry: false\r\n"),
        ("billing_error", ""),
        ("usage_not_included", ""),
    ] {
        let headers = format!("retry-after: 0\r\n{header}");
        let (outcome, sent) = api_turn(vec![json_error(
            "429 Too Many Requests",
            &headers,
            kind,
            "fixture refusal",
        )])
        .await?;
        assert!(outcome.error().is_some(), "{kind}");
        assert!(outcome.retries().is_empty(), "{kind}");
        assert_eq!(sent, 1, "{kind}");
    }
    Ok(())
}

#[tokio::test]
async fn a_context_window_stop_on_a_cost_only_request_is_one_attempt() -> TestResult {
    let body =
        support::success(SONNET).replace("\"end_turn\"", "\"model_context_window_exceeded\"");
    let (outcome, sent) = api_turn(vec![support::sse("req_ctx", &body)]).await?;
    let error = outcome.error().ok_or("context window fails")?;
    assert_eq!(
        error.kind(),
        ModelErrorKind::ContextLimit,
        "{}",
        error.message()
    );
    assert_eq!(outcome.retries().len(), 0);
    assert_eq!(sent, 1);
    Ok(())
}

/// An accepted `overloaded_error` before any output cost nothing to replay:
/// one replay, then the turn completes.
#[tokio::test]
async fn an_accepted_overload_before_output_is_replayed_once() -> TestResult {
    let body = String::from_utf8(include_bytes!("fixtures/stream_error.sse").to_vec())?;
    let (outcome, sent) = api_turn(vec![
        support::sse("req_stream_01", &body),
        support::sse("req_stream_02", &support::success(SONNET)),
    ])
    .await?;
    let response = outcome.response().ok_or("the replay completed")?;
    assert_eq!(response.provider_request_id(), Some("req_stream_02"));
    assert_eq!(outcome.retries().len(), 1);
    assert_eq!(sent, 2);
    Ok(())
}

#[tokio::test]
async fn cancellation_during_the_retry_wait_sends_nothing_more() -> TestResult {
    let peer = support::peer(vec![
        json_error("503 Service Unavailable", "", "overloaded_error", "busy"),
        support::sse("req_late", &support::success(SONNET)),
    ])
    .await?;
    let configured = support::api(&api_shape(), &peer).await?;
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        cancel.cancel();
    });
    let started = std::time::Instant::now();
    let outcome = support::turn(&configured, "hello", cancellation).await?;
    let error = outcome.error().ok_or("cancelled")?;
    assert_eq!(
        error.kind(),
        ModelErrorKind::Cancelled,
        "{}",
        error.message()
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert_eq!(peer.take().len(), 1);
    Ok(())
}
