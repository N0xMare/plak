//! Loopback coverage of the real `GET /v1/models` listing. Only the dial
//! origin and trust root differ from production; there is no public dial seam.

use crate::test_http::{TestResult, expired_listing, http_response, serve};

use super::{get_models, list_via};
use crate::xai::{ApiKey, XaiPlatformApiKeyAuthority};

fn fixture() -> crate::auth::api_key::StaticApiKeySource<XaiPlatformApiKeyAuthority> {
    crate::auth::api_key::StaticApiKeySource::for_key(
        ApiKey::new("plak-test-xai-models-key").expect("key"),
        crate::auth::api_key::CredentialProviderTag::XaiPlatform,
        crate::xai::platform::XAI_PLATFORM_API_KEY_ORIGIN,
        None,
        XaiPlatformApiKeyAuthority::new("plak", "xai-list-fixture", 1).expect("authority"),
    )
}

#[tokio::test]
async fn past_deadline_does_not_connect() -> TestResult {
    expired_listing(async |client, origin, deadline| {
        get_models(
            client,
            origin,
            crate::transport::HeaderValue::from_static("Bearer unused"),
            deadline,
        )
        .await
    })
    .await
}

#[tokio::test]
async fn loopback_list_sends_the_bearer_and_rejects_a_cursor() {
    let body =
        br#"{"has_more":true,"data":[{"id":"grok-4.7","created":1,"context_length":500000}]}"#;
    let (client, origin, server) = serve(vec![http_response("200 OK", body)]).await;
    let error = list_via(&fixture(), &client, origin)
        .await
        .expect_err("cursor");
    assert!(error.to_string().contains("another page"), "{error}");
    let request = server.await.expect("server").remove(0);
    let head = request.to_ascii_lowercase();
    assert!(head.starts_with("get /v1/models "), "{request}");
    assert!(head.contains("accept: application/json"), "{request}");
    assert!(
        head.contains("authorization: bearer plak-test-xai-models-key"),
        "{request}"
    );
}

#[tokio::test]
async fn permanent_non_200_fails_the_list() {
    let (client, origin, _server) = serve(vec![http_response("400 Bad Request", b"{}")]).await;
    let error = list_via(&fixture(), &client, origin)
        .await
        .expect_err("status");
    assert!(error.to_string().contains("HTTP 400"), "{error}");
}

#[tokio::test]
async fn oversized_body_fails_the_list() {
    let mut body = vec![b' '; crate::exchange::catalog::listing::MAX_BODY_BYTES + 1];
    body[0] = b'{';
    let (client, origin, _server) = serve(vec![http_response("200 OK", &body)]).await;
    let error = list_via(&fixture(), &client, origin)
        .await
        .expect_err("bound");
    assert!(
        error.to_string().contains("body bound") || error.to_string().contains("request failed"),
        "{error}"
    );
}
