use crate::exchange::catalog::listing;
use crate::test_http::{http_response, serve};
use crate::transport::{Client, Origin};

pub(crate) async fn check_listing_failures<T: std::fmt::Debug, E: std::fmt::Display>(
    key: &str,
    list: impl AsyncFn(&Client, Origin) -> Result<T, E>,
) {
    for status in ["401 Unauthorized", "400 Bad Request"] {
        let (client, origin, _server) = serve(vec![http_response(status, b"{}")]).await;
        let error = list(&client, origin).await.expect_err("status").to_string();
        assert!(error.contains(&format!("HTTP {}", &status[..3])), "{error}");
        assert!(!error.contains(key));
    }
    assert_eq!(listing::MAX_BODY_BYTES, 4 * 1024 * 1024);
    let mut body = vec![b' '; listing::MAX_BODY_BYTES + 1];
    body[0] = b'{';
    let (client, origin, _server) = serve(vec![http_response("200 OK", &body)]).await;
    let error = list(&client, origin).await.expect_err("bound").to_string();
    assert!(
        error.contains("body bound") || error.contains("request failed"),
        "{error}"
    );
}

#[cfg(any(feature = "openai", feature = "xai"))]
#[tokio::test]
async fn expired_bearer_listing_does_not_connect() -> crate::test_http::TestResult {
    crate::test_http::expired_listing(async |client, origin, deadline| {
        listing::authorized_page(
            client,
            origin,
            "/v1/models",
            crate::transport::HeaderValue::from_static("Bearer unused"),
            deadline,
        )
        .await
    })
    .await
}
