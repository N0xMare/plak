use super::*;
use crate::auth::CompatibilityDrift;

#[test]
fn only_the_documented_426_version_shape_is_compatibility_drift() {
    let body = br#"{"error":"Your Grok CLI version (0.2.93) is outdated. Please update to version 1.0.13 or later via `grok update` or the installation documentation."}"#;
    assert_eq!(
        dispatch::version_gate(426, body),
        Some(CompatibilityDrift::VersionGate)
    );
    assert_eq!(dispatch::version_gate(400, body), None);
    assert_eq!(
        dispatch::version_gate(426, br#"{"error":"unrelated refusal"}"#),
        None
    );
}

pub(super) fn oidc_document() -> serde_json::Value {
    let p = XAI_OAUTH;
    let origin = p.auth_origin;
    json!({
        "issuer":origin,
        "authorization_endpoint":format!("{origin}{}", p.authorize_path),
        "token_endpoint":format!("{origin}{}", p.token_path),
        "device_authorization_endpoint":format!("{origin}{}", p.device_authorization_path),
        "revocation_endpoint":format!("{origin}{}", p.revoke_path),
        "userinfo_endpoint":format!("{origin}{}", p.userinfo_path),
        "jwks_uri":format!("{origin}{}", p.jwks_path),
        "scopes_supported":p.scopes.split_ascii_whitespace().collect::<Vec<_>>(),
    })
}

#[tokio::test]
async fn discovery_drift_stops_browser_and_device_login_before_code_exchange() -> TestResult {
    for (field, value) in [
        ("issuer", json!("https://foreign.invalid")),
        ("token_endpoint", json!("https://auth.x.ai/oauth2/token/")),
        (
            "device_authorization_endpoint",
            json!("https://foreign.invalid/oauth2/device/code"),
        ),
        (
            "jwks_uri",
            json!("https://auth.x.ai/.well-known/jwks.json?extra=1"),
        ),
        ("scopes_supported", json!(["openid"])),
    ] {
        let (_temp, auth, peer) = fixture().await?;
        let mut document = oidc_document();
        document[field] = value;
        let (failure, requests) = exchange(&peer, [json_reply(&document)], async {
            if field == "issuer" {
                let login = auth.begin_remote_browser_login()?;
                login
                    .complete("fixture-remote-browser-authorization-code")
                    .await
                    .map(|_| ())
            } else {
                auth.begin_device_login().await.map(|_| ())
            }
        })
        .await?;
        let failure = failure.unwrap_err();
        assert!(
            matches!(failure, XaiNativeAuthError::CompatibilityDrift(CompatibilityDrift::Endpoint { field: actual }) if actual == field)
        );
        assert!(failure.to_string().contains("install a newer build"));
        assert!(!failure.to_string().contains("foreign.invalid"));
        assert!(requests[0].starts_with("GET /.well-known/openid-configuration HTTP/1.1\r\n"));
        assert!(auth.status()?.is_none());
    }
    Ok(())
}
