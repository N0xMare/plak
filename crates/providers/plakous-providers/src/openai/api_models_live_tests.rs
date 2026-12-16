//! Loopback coverage of the real `GET /v1/models` listing. Only the dial
//! origin and trust root differ from production; there is no public dial seam.

use crate::test_http::{http_response, serve};

use super::list_via;
use crate::openai::{ApiKey, CredentialAuthorityId, CredentialReference, StaticOpenAiKeySource};

const KEY: &str = "plak-test-openai-models-key";

fn reference() -> CredentialReference {
    CredentialReference::application("openai-list-fixture-reference").expect("reference")
}

fn fixture_source() -> StaticOpenAiKeySource {
    crate::openai::static_openai_api_key_source(
        ApiKey::new(KEY).expect("key"),
        reference(),
        CredentialAuthorityId::new("openai-list-fixture").expect("authority"),
    )
}

#[tokio::test]
async fn rejects_error_status_and_oversized_body() {
    crate::exchange::catalog::reviewed::tests::check_listing_failures(
        KEY,
        async |client, origin| list_via(&reference(), &fixture_source(), client, origin).await,
    )
    .await;
}

#[tokio::test]
async fn loopback_list_sends_the_bearer_and_ignores_a_cursor() {
    let body =
        br#"{"object":"list","has_more":true,"data":[{"id":"gpt-6-luna","context_window":9}]}"#;
    let (client, origin, server) = serve(vec![http_response("200 OK", body)]).await;
    let listed = list_via(&reference(), &fixture_source(), &client, origin)
        .await
        .expect("list");
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, "gpt-6-luna");
    let request = server.await.expect("server").remove(0);
    let head = request.to_ascii_lowercase();
    assert!(head.starts_with("get /v1/models "), "{request}");
    assert!(head.contains("accept: application/json"), "{request}");
    assert!(
        head.contains("authorization: bearer plak-test-openai-models-key"),
        "{request}"
    );
}

#[test]
fn the_fingerprint_reads_the_key_under_the_callers_reference() {
    let fingerprint =
        super::openai_api_key_fingerprint(&reference(), &fixture_source()).expect("fingerprint");
    assert_eq!(fingerprint.len(), 16);
    let other = CredentialReference::application("plak/openai").expect("reference");
    assert!(super::openai_api_key_fingerprint(&other, &fixture_source()).is_err());
}
