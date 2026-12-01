use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous::mcp::{
    HeaderName, McpHttpEndpoint, McpHttpSecret, McpHttpSecretResolver, McpServerSpec,
    SensitiveBytes,
};
use plakous_mcp_fake_server::http::{HttpFixture, HttpGate};
use plakous_tools::McpServerName;

use crate::common::TestResult;

pub(super) const TOKEN: &str = "tok-7f3a9c";
pub(super) const API_KEY: &str = "key-51d0e2";

pub(super) fn gate() -> HttpGate {
    HttpGate {
        bearer: Some(TOKEN.to_owned()),
        header: Some(("x-api-key".to_owned(), API_KEY.to_owned())),
        oauth: None,
    }
}

/// A definition whose bearer token is read from `token` at each start, as
/// a host reads its secret store.
pub(super) fn spec(
    fixture: &HttpFixture,
    token: Arc<Mutex<&'static str>>,
) -> TestResult<McpServerSpec> {
    let api_key = HeaderName::from_static("x-api-key");
    let slots = [
        McpHttpSecret::Bearer,
        McpHttpSecret::Header(api_key.clone()),
    ];
    let resolver: McpHttpSecretResolver = Arc::new(move || {
        let token = *token.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(vec![
            (
                McpHttpSecret::Bearer,
                SensitiveBytes::new(token.as_bytes().to_vec()),
            ),
            (
                McpHttpSecret::Header(api_key.clone()),
                SensitiveBytes::new(API_KEY.as_bytes().to_vec()),
            ),
        ])
    });
    Ok(McpServerSpec::http(
        McpServerName::new("remote")?,
        McpHttpEndpoint::new(&fixture.url())?.with_secret_headers(slots, resolver)?,
    )
    .with_startup_timeout(Duration::from_secs(20))
    .with_call_timeout(Duration::from_secs(20)))
}
