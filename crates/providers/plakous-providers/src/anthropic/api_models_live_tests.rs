//! Loopback TLS coverage of the real `GET /v1/models` listing path: headers,
//! `after_id` pagination, cursor checks and every bound. Only the dial origin
//! and trust root differ from production; there is no public dial seam.

use crate::transport::{Client, Origin};
use std::time::Duration;

use super::list_from;
use crate::anthropic::{AnthropicError, ApiKey};
use crate::exchange::catalog::listing::{LIST_TIMEOUT, MAX_BODY_BYTES, deadline as list_deadline};
use crate::test_http::{http_response, serve};

const KEY: &str = "plak-test-anthropic-models-key";

struct Fixture;

impl crate::auth::api_key::ApiKeySource<crate::anthropic::AnthropicApiKeyRequest> for Fixture {
    fn authority(&self) -> &() {
        &()
    }
    fn generation_grant(
        &self,
        _: &dyn crate::auth::api_key::ApiKeyRequest,
    ) -> Result<crate::auth::api_key::ApiKeyGenerationGrant, crate::auth::api_key::ApiKeyError>
    {
        Ok(ApiKey::new(KEY)?.generation_grant(
            crate::auth::api_key::CredentialProviderTag::AnthropicPlatform,
            (),
        ))
    }
    fn api_key(
        &self,
        _: &crate::anthropic::AnthropicApiKeyRequest,
        expected: &crate::auth::api_key::ApiKeyGenerationGrant,
    ) -> Result<ApiKey, crate::auth::api_key::ApiKeyError> {
        let key = ApiKey::new(KEY)?;
        if key.generation_grant(
            crate::auth::api_key::CredentialProviderTag::AnthropicPlatform,
            (),
        ) != *expected
        {
            return Err(crate::auth::api_key::ApiKeyError::BindingMismatch);
        }
        Ok(key)
    }
}

fn page(ids: &[String], has_more: bool, last_id: Option<&str>) -> Vec<u8> {
    let data: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({"id": id, "type": "model"}))
        .collect();
    let body = serde_json::json!({"data": data, "has_more": has_more, "last_id": last_id});
    http_response("200 OK", body.to_string().as_bytes())
}

fn ids(prefix: &str, count: usize) -> Vec<String> {
    (0..count)
        .map(|index| format!("{prefix}-{index}"))
        .collect()
}

async fn list(
    client: &Client,
    origin: Origin,
) -> Result<Vec<super::AnthropicListedModel>, AnthropicError> {
    list_from(&Fixture, client, origin, list_deadline().expect("deadline")).await
}

#[tokio::test]
async fn listing_sends_the_key_and_version_and_follows_after_id() {
    let first = ids("claude-a", 2);
    let second = ids("claude-b", 1);
    let (client, origin, server) = serve(vec![
        page(&first, true, Some("claude-a-1")),
        page(&second, false, None),
    ])
    .await;
    let listed = list(&client, origin).await.expect("list");
    assert_eq!(
        listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
        ["claude-a-0", "claude-a-1", "claude-b-0"]
    );
    let heads = server.await.expect("server");
    assert_eq!(heads.len(), 2);
    let first_head = heads[0].to_ascii_lowercase();
    assert!(
        first_head.starts_with("get /v1/models?limit=1000 "),
        "{first_head}"
    );
    assert!(
        first_head.contains(&format!("x-api-key: {KEY}")),
        "{first_head}"
    );
    assert!(
        first_head.contains(&format!(
            "anthropic-version: {}",
            crate::anthropic::ANTHROPIC_API_VERSION
        )),
        "{first_head}"
    );
    assert!(
        first_head.contains("accept: application/json"),
        "{first_head}"
    );
    assert!(!first_head.contains("authorization:"), "{first_head}");
    assert!(
        heads[1]
            .to_ascii_lowercase()
            .starts_with("get /v1/models?limit=1000&after_id=claude-a-1 "),
        "{}",
        heads[1]
    );
}

#[tokio::test]
async fn a_cursor_that_is_not_the_last_row_or_is_unsafe_fails_the_list() {
    for cursor in [Some("claude-elsewhere"), Some("claude-a-1&x=1"), None] {
        let (client, origin, _server) = serve(vec![page(&ids("claude-a", 2), true, cursor)]).await;
        let error = list(&client, origin).await.expect_err("cursor");
        assert!(error.to_string().contains("safe cursor"), "{error}");
    }
}

#[tokio::test]
async fn permanent_non_200_and_401_fail_the_list() {
    for status in ["401 Unauthorized", "400 Bad Request"] {
        let (client, origin, _server) = serve(vec![http_response(status, b"{}")]).await;
        let error = list(&client, origin).await.expect_err("status");
        let code = status.split(' ').next().expect("code");
        assert!(
            error.to_string().contains(&format!("HTTP {code}")),
            "{error}"
        );
        assert!(!error.to_string().contains(KEY));
    }
}

#[tokio::test]
async fn a_body_over_four_mebibytes_fails_the_list() {
    assert_eq!(MAX_BODY_BYTES, 4 * 1024 * 1024);
    let mut body = vec![b' '; MAX_BODY_BYTES + 1];
    body[0] = b'{';
    let (client, origin, _server) = serve(vec![http_response("200 OK", &body)]).await;
    let error = list(&client, origin).await.expect_err("bound");
    assert!(
        error.to_string().contains("body bound") || error.to_string().contains("request failed"),
        "{error}"
    );
}

#[tokio::test]
async fn more_than_eight_pages_fail_the_list() {
    let pages = (0..9)
        .map(|index| {
            let id = format!("claude-page-{index}");
            page(std::slice::from_ref(&id), true, Some(&id))
        })
        .collect();
    let (client, origin, server) = serve(pages).await;
    let error = list(&client, origin).await.expect_err("pages");
    assert!(error.to_string().contains("page bound"), "{error}");
    drop(server);
}

#[tokio::test]
async fn more_than_2048_rows_across_pages_fail_with_the_row_bound() {
    let first = ids("claude-a", 1000);
    let second = ids("claude-b", 1000);
    let third = ids("claude-c", 1000);
    let (client, origin, _server) = serve(vec![
        page(&first, true, Some("claude-a-999")),
        page(&second, true, Some("claude-b-999")),
        page(&third, false, None),
    ])
    .await;
    let error = list(&client, origin).await.expect_err("rows");
    assert!(error.to_string().contains("row bound"), "{error}");
    assert!(!error.to_string().contains("repeats"), "{error}");
}

#[tokio::test]
async fn a_repeated_id_across_pages_fails_the_list() {
    let (client, origin, _server) = serve(vec![
        page(&ids("claude-a", 2), true, Some("claude-a-1")),
        page(&ids("claude-a", 1), false, None),
    ])
    .await;
    let error = list(&client, origin).await.expect_err("repeat");
    assert!(error.to_string().contains("repeats a model id"), "{error}");
}

#[tokio::test]
async fn the_existing_attempt_deadline_prevents_an_expired_listing() -> crate::test_http::TestResult
{
    assert_eq!(LIST_TIMEOUT, Duration::from_secs(20));
    crate::test_http::expired_listing(async |client, origin, deadline| {
        list_from(&Fixture, client, origin, deadline).await
    })
    .await
}
