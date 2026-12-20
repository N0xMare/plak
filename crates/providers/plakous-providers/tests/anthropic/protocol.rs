//! What the two Anthropic routes put on the wire: exact headers, the Claude
//! costume per enrolled model, the `cch` attestation and the refusals made
//! before anything is sent.

#[allow(dead_code, reason = "each binary uses part of the shared support")]
mod support;

use plakous_model::{CancellationToken, ReasoningEffort, ToolChoice, ToolName};
use plakous_providers::routes::claude_cch::claude_oauth_cch_matches_body;
use plakous_providers::routes::{anthropic_api, claude_oauth};
use serde_json::json;

use support::{Custodian, Shape, TestResult};

async fn api_request(shape: &Shape) -> TestResult<(String, serde_json::Value)> {
    let peer = support::peer(vec![support::sse(
        "req_api",
        &support::success(shape.model),
    )])
    .await?;
    let configured = support::api(shape, &peer).await?;
    let outcome = support::turn(&configured, "hello", CancellationToken::new()).await?;
    assert!(
        outcome.response().is_some(),
        "{:?}",
        outcome.error().map(plakous_model::ModelError::message)
    );
    let sent = peer.take();
    assert_eq!(sent.len(), 1);
    support::split(&sent[0])
}

/// The one request a Claude turn sends, or the refusal it ended with.
async fn claude_request(shape: &Shape) -> TestResult<Result<(String, Vec<u8>), String>> {
    let peer = support::peer(vec![support::sse(
        "req_claude",
        &support::success(shape.model),
    )])
    .await?;
    let configured = support::claude(shape, Custodian::ready(false)?, &peer).await?;
    let outcome = support::turn_with(
        &configured,
        "hello",
        shape.choice.clone(),
        CancellationToken::new(),
    )
    .await?;
    let sent = peer.take();
    if let support::Outcome::Refused(message) = outcome {
        assert!(sent.is_empty(), "a refusal sends nothing");
        return Ok(Err(message));
    }
    assert!(
        outcome.response().is_some(),
        "{:?}",
        outcome.error().map(plakous_model::ModelError::message)
    );
    assert_eq!(sent.len(), 1);
    let end = sent[0]
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("head")?
        + 4;
    Ok(Ok((
        String::from_utf8_lossy(&sent[0][..end]).to_ascii_lowercase(),
        sent[0][end..].to_vec(),
    )))
}

#[tokio::test]
async fn api_key_requests_carry_exact_headers_and_adaptive_thinking() -> TestResult {
    let (head, body) = api_request(&Shape::new(
        anthropic_api::CLAUDE_SONNET_5_MODEL_ID,
        Some(ReasoningEffort::Low),
    ))
    .await?;
    assert!(head.starts_with("post /v1/messages http/1.1\r\n"), "{head}");
    let names: Vec<_> = head
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':').map(|(name, _)| name))
        .collect();
    assert_eq!(
        names,
        [
            "x-api-key",
            "anthropic-version",
            "content-type",
            "accept",
            "host",
            "content-length"
        ]
    );
    assert_eq!(support::header(&head, "x-api-key"), Some(support::API_KEY));
    assert_eq!(
        support::header(&head, "anthropic-version"),
        Some(anthropic_api::ANTHROPIC_API_VERSION)
    );
    assert_eq!(support::header(&head, "accept"), Some("text/event-stream"));
    assert_eq!(body["thinking"], json!({"type": "adaptive"}));
    assert_eq!(body["output_config"], json!({"effort": "low"}));
    assert!(body.get("system").is_none() && body.get("metadata").is_none());
    Ok(())
}

#[tokio::test]
async fn an_api_model_outside_the_reviewed_families_is_refused() {
    assert!(anthropic_api::AnthropicApiModel::bundled("claude-3-5-haiku").is_err());
    assert!(anthropic_api::AnthropicApiModel::bundled("claude-sonnet-5").is_ok());
}

#[tokio::test]
async fn claude_oauth_costume_is_per_enrolled_model() -> TestResult {
    let models = [
        "claude-sonnet-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-fable-5-1",
        "claude-fable-5-2",
        "claude-opus-5",
        "claude-opus-5-5",
    ];
    assert!(
        models
            .iter()
            .all(|model| claude_oauth::claude_enrollment(model).is_some())
    );
    for model in models {
        let (head, raw) = claude_request(&Shape::new(model, Some(ReasoningEffort::Low)))
            .await?
            .map_err(|refusal| format!("{model}: {refusal}"))?;
        assert!(
            head.starts_with("post /v1/messages?beta=true http/1.1\r\n"),
            "{head}"
        );
        assert_eq!(
            support::header(&head, "authorization"),
            Some(format!("bearer {}", support::CLAUDE_TOKEN).as_str())
        );
        assert_eq!(
            support::header(&head, "anthropic-beta"),
            Some(claude_oauth::claude_oauth_beta_header(model)),
            "{model}"
        );
        assert_eq!(
            support::header(&head, "user-agent"),
            Some("claude-cli/2.1.346 (external, cli)")
        );
        assert_eq!(support::header(&head, "x-app"), Some("cli"));
        assert_eq!(support::header(&head, "accept"), Some("application/json"));
        assert!(support::header(&head, "x-claude-code-session-id").is_some());
        assert!(claude_oauth_cch_matches_body(&raw), "{model}: cch");
        let body: serde_json::Value = serde_json::from_slice(&raw)?;
        assert_eq!(body["model"], model);
        let system = body["system"].as_array().ok_or("system")?;
        let billing = system[0]["text"].as_str().ok_or("billing")?;
        assert!(
            billing.starts_with("x-anthropic-billing-header: cc_version=2.1.346."),
            "{billing}"
        );
        assert!(!billing.contains("cch=00000"), "{billing}");
        assert_eq!(system[1]["text"], claude_oauth::CLAUDE_OAUTH_IDENTITY);
        let user = body["metadata"]["user_id"].as_str().ok_or("user id")?;
        let user: serde_json::Value = serde_json::from_str(user)?;
        assert_eq!(user["account_uuid"], support::CLAUDE_ACCOUNT);
    }
    Ok(())
}

#[tokio::test]
async fn claude_oauth_effort_projects_adaptive_thinking_and_exact_output_config() -> TestResult {
    let (_, raw) = claude_request(&Shape::new("claude-opus-5", Some(ReasoningEffort::XHigh)))
        .await?
        .map_err(|refusal| refusal.clone())?;
    let body: serde_json::Value = serde_json::from_slice(&raw)?;
    assert_eq!(
        body["thinking"],
        json!({"type": "adaptive", "display": "updates"})
    );
    assert_eq!(body["output_config"], json!({"effort": "xhigh"}));
    assert!(body.get("context_management").is_some());
    Ok(())
}

#[tokio::test]
async fn disabled_thinking_omits_claude_oauth_context_management() -> TestResult {
    let (_, raw) = claude_request(&Shape::new("claude-sonnet-5", None))
        .await?
        .map_err(|refusal| refusal.clone())?;
    let body: serde_json::Value = serde_json::from_slice(&raw)?;
    assert_eq!(body["thinking"], json!({"type": "disabled"}));
    assert!(body.get("context_management").is_none());
    assert!(body.get("output_config").is_none());
    Ok(())
}

#[tokio::test]
async fn claude_models_that_require_adaptive_thinking_refuse_it_disabled() -> TestResult {
    for (model, message) in [
        (
            "claude-fable-5-2",
            "Claude Fable 5.2 requires adaptive thinking",
        ),
        ("claude-opus-5-5", "Claude 5.5 requires adaptive thinking"),
        ("claude-sonnet-5-5", "Claude 5.5 requires adaptive thinking"),
        ("claude-haiku-5-5", "Claude 5.5 requires adaptive thinking"),
    ] {
        let refusal = claude_request(&Shape::new(model, None))
            .await?
            .err()
            .ok_or_else(|| format!("{model} must refuse disabled thinking"))?;
        assert!(refusal.contains(message), "{model}: {refusal}");
        for effort in [ReasoningEffort::Low, ReasoningEffort::Max] {
            claude_request(&Shape::new(model, Some(effort)))
                .await?
                .map_err(|refusal| format!("{model} {effort:?}: {refusal}"))?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn sonnet_5_5_refuses_forced_tool_choice_and_haiku_5_5_admits_it() -> TestResult {
    let adaptive = Some(ReasoningEffort::Medium);
    let (_, raw) =
        claude_request(&Shape::new("claude-sonnet-5-5", adaptive).with_tools(ToolChoice::Auto)?)
            .await?
            .map_err(|refusal| refusal.clone())?;
    let body: serde_json::Value = serde_json::from_slice(&raw)?;
    assert_eq!(body["tool_choice"], json!({"type": "auto"}));
    for choice in [
        ToolChoice::Required,
        ToolChoice::Specific(ToolName::new("lookup")?),
    ] {
        let refusal =
            claude_request(&Shape::new("claude-sonnet-5-5", adaptive).with_tools(choice.clone())?)
                .await?
                .err()
                .ok_or("Sonnet 5.5 must refuse forced tool choice")?;
        assert!(
            refusal.contains("does not admit forced tool choice"),
            "{refusal}"
        );
        claude_request(&Shape::new("claude-haiku-5-5", adaptive).with_tools(choice)?)
            .await?
            .map_err(|refusal| format!("Haiku 5.5: {refusal}"))?;
    }
    Ok(())
}

#[test]
fn unknown_ids_fall_back_to_the_baseline_beta_and_a_closed_output_ceiling() {
    assert!(claude_oauth::claude_enrollment("claude-unknown").is_none());
    assert_eq!(
        claude_oauth::claude_max_output_tokens("claude-unknown"),
        64_000
    );
    assert!(
        claude_oauth::claude_oauth_beta_header("claude-unknown")
            .split(',')
            .any(|beta| beta == "oauth-2025-04-20")
    );
}
