//! Loopback coverage of the real `GET /v1/models` listing. Only the dial
//! origin and trust root differ from production; there is no public dial seam.

use crate::test_http::{http_response, serve};

use super::list_via;
use crate::xai::{ApiKey, XaiPlatformApiKeyAuthority};

const KEY: &str = "plak-test-xai-models-key";

fn fixture() -> crate::auth::api_key::StaticApiKeySource<XaiPlatformApiKeyAuthority> {
    crate::auth::api_key::StaticApiKeySource::for_key(
        ApiKey::new(KEY).expect("key"),
        crate::auth::api_key::CredentialProviderTag::XaiPlatform,
        crate::xai::platform::XAI_PLATFORM_API_KEY_ORIGIN,
        None,
        XaiPlatformApiKeyAuthority::new("plak", "xai-list-fixture", 1).expect("authority"),
    )
}

#[tokio::test]
async fn rejects_error_status_and_oversized_body() {
    crate::exchange::catalog::reviewed::tests::check_listing_failures(
        KEY,
        async |client, origin| list_via(&fixture(), client, origin).await,
    )
    .await;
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
