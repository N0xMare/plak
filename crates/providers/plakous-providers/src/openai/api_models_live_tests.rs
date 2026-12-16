//! Loopback coverage of the real `GET /v1/models` listing. Only the dial
//! origin and trust root differ from production; there is no public dial seam.

use crate::test_http::{TestResult, expired_listing, http_response, serve};

use super::{get_models, list_via};
use crate::openai::{ApiKey, CredentialAuthorityId, CredentialReference, StaticOpenAiKeySource};

fn reference() -> CredentialReference {
    CredentialReference::application("openai-list-fixture-reference").expect("reference")
}

fn fixture_source() -> StaticOpenAiKeySource {
    crate::openai::static_openai_api_key_source(
        ApiKey::new("plak-test-openai-models-key").expect("key"),
        reference(),
        CredentialAuthorityId::new("openai-list-fixture").expect("authority"),
    )
}

#[tokio::test]
async fn past_deadline_does_not_connect() -> TestResult {
    expired_listing(async |client, origin, deadline| {
        get_models(
            client,
            origin,
            crate::auth::custody::CredentialField::bearer(b"unused"),
            deadline,
        )
        .await
    })
    .await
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

#[tokio::test]
async fn permanent_non_200_fails_the_list() {
    let (client, origin, _server) = serve(vec![http_response("400 Bad Request", b"{}")]).await;
    let error = list_via(&reference(), &fixture_source(), &client, origin)
        .await
        .expect_err("status");
    assert!(error.to_string().contains("HTTP 400"), "{error}");
}

#[tokio::test]
async fn oversized_body_fails_the_list() {
    let mut body = vec![b' '; crate::exchange::catalog::listing::MAX_BODY_BYTES + 1];
    body[0] = b'{';
    let (client, origin, _server) = serve(vec![http_response("200 OK", &body)]).await;
    let error = list_via(&reference(), &fixture_source(), &client, origin)
        .await
        .expect_err("bound");
    assert!(
        error.to_string().contains("body bound") || error.to_string().contains("request failed"),
        "{error}"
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
