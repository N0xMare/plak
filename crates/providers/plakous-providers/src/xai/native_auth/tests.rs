mod custody;
mod drift;
mod retrieval;
mod wrap_up;

use super::*;
use crate::auth::oauth_workflow::parse_absolute_redirect_query;
use crate::native_auth_fixture::{
    TestResult, exchange, expired_access, json_reply, private_slot, signing_input,
    subscription_gate, usage_failures,
};
use crate::test_http::{TestEndpoint, http_response, response, test_endpoint};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

async fn fixture() -> TestResult<(TempDir, XaiNativeAuthManager, TestEndpoint)> {
    let peer = test_endpoint().await?;
    let (temp, path) = private_slot()?;
    let auth = XaiNativeAuthManager::open_test_slot(
        path,
        peer.client.clone(),
        peer.origin.trim_end_matches('/'),
    )?;
    Ok((temp, auth, peer))
}

async fn seeded(valid_for: u64) -> TestResult<(TempDir, XaiNativeAuthManager, TestEndpoint)> {
    let (temp, auth, peer) = fixture().await?;
    install_stored(
        &auth,
        "fixture-subject",
        "fixture-access",
        "fixture-refresh",
        system_unix_seconds()? + valid_for,
    )?;
    Ok((temp, auth, peer))
}

fn catalog() -> Vec<u8> {
    json_reply(
        &json!({"object":"list", "data":[{"id":XAI_GROK_PRIMARY_CODING_MODEL, "object":"model", "created":1, "owned_by":"xai", "contextWindow":500_000}]}),
    )
}

#[test]
fn supergrok_dispatch_generation_binds_rotation_and_login_selection() {
    let baseline = supergrok_generation_fingerprint(7, "selection-a");
    assert_ne!(baseline, supergrok_generation_fingerprint(8, "selection-a"));
    assert_ne!(baseline, supergrok_generation_fingerprint(7, "selection-b"));
}

/// Resolves the pinned primary coding model on `route`, observed now.
fn primary_resolved(route: XaiGrokSubscriptionRoute) -> TestResult<XaiResolvedModel> {
    Ok(XaiResolvedModel::new(
        route,
        XaiModel::new(ModelId::new(XAI_GROK_PRIMARY_CODING_MODEL)?, None),
        GrokCodingProfile::pinned_compatibility(),
        now_timestamp()?,
    )?)
}

const TEST_KID: &str = "xai-test-key";
const PRIVATE_DER_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgWTFfCGljY6aw3HrtkHmPRiazukxPLb6ilpRAewjW8nihRANCAATDskChT-Altkm9X7MI69T3IUmrQU0L950IxEzvw_x5BMEINRMrXLBJhqzO9Bm-d6JbqA21YQmd1Kt4RzLJR1W-";
const JWK_X: &str = "w7JAoU_gJbZJvV-zCOvU9yFJq0FNC_edCMRM78P8eQQ";
const JWK_Y: &str = "wQg1EytcsEmGrM70Gb53oluoDbVhCZ3Uq3hHMslHVb4";

fn jwks(kid: &str) -> serde_json::Value {
    json!({"keys":[{
        "kty":"EC", "crv":"P-256", "use":"sig", "alg":"ES256",
        "kid":kid, "x":JWK_X, "y":JWK_Y
    }]})
}

fn id_token(subject: &str, nonce: Option<&str>) -> TestResult<String> {
    let now = system_unix_seconds()?;
    let mut claims =
        json!({"iss":XAI_ISSUER,"aud":XAI_PUBLIC_CLIENT_ID,"sub":subject,"iat":now,"exp":now+3600});
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }
    let message = signing_input(Algorithm::ES256, TEST_KID, &claims)?;
    let random = ring::rand::SystemRandom::new();
    let pair = ring::signature::EcdsaKeyPair::from_pkcs8(
        &ring::signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &URL_SAFE_NO_PAD.decode(PRIVATE_DER_B64)?,
        &random,
    )
    .map_err(|_| "fixture EC key")?;
    let signature = pair
        .sign(&random, message.as_bytes())
        .map_err(|_| "fixture EC signing")?;
    Ok(format!(
        "{message}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

fn token_response(access: &str, refresh: &str, id: &str) -> serde_json::Value {
    json!({
        "access_token":access,
        "refresh_token":refresh,
        "id_token":id,
        "token_type":"Bearer",
        "expires_in":3600,
        "scope":XAI_OAUTH_SCOPE
    })
}

#[test]
fn oauth_objects_reject_duplicates_and_accept_provider_optional_metadata() -> TestResult {
    let duplicate = br#"{"access_token":"a","refresh_token":"r","token_type":"Bearer","expires_in":3600,"scope":"openid","future":1,"future":2}"#;
    assert!(matches!(
        decode_json::<TokenResponse>(duplicate, MAX_TOKEN_BYTES),
        Err(XaiNativeAuthError::InvalidTokenResponse(
            CredentialRefreshFailureReason::TokenShape
        ))
    ));
    let minimum = br#"{"access_token":"a","refresh_token":"r"}"#;
    let parsed = decode_json::<TokenResponse>(minimum, MAX_TOKEN_BYTES)?;
    assert!(parsed.validate().is_ok());
    assert_eq!(parsed.expires_in, None);
    let additive = br#"{"access_token":"a","refresh_token":"r","id_token":"i","token_type":"provider-owned","expires_in":7200,"scope":"provider selected","future":{"ignored":true}}"#;
    let parsed = decode_json::<TokenResponse>(additive, MAX_TOKEN_BYTES)?;
    assert!(parsed.validate().is_ok());
    assert_eq!(parsed.expires_in, Some(7_200));
    let zero_expiry = br#"{"access_token":"a","refresh_token":"r","expires_in":0}"#;
    let parsed = decode_json::<TokenResponse>(zero_expiry, MAX_TOKEN_BYTES)?;
    assert!(matches!(
        parsed.validate(),
        Err(XaiNativeAuthError::InvalidTokenResponse(
            CredentialRefreshFailureReason::ExpiresIn
        ))
    ));
    Ok(())
}

#[test]
fn browser_callback_url_parser_accepts_only_exact_success_or_provider_error_grammar() {
    assert!(matches!(
        parse_callback_url(
            "http://127.0.0.1:56121/callback?code=one%2Ftwo&state=correlation"
        ),
        Ok(BrowserCallback::AuthorizationCode { code, state })
            if code.as_str() == "one/two" && state.as_str() == "correlation"
    ));
    let scoped_success = format!(
        "http://127.0.0.1:56121/callback?code=one&state=correlation&scope={}",
        url::form_urlencoded::byte_serialize(XAI_OAUTH_SCOPE.as_bytes()).collect::<String>()
    );
    assert!(matches!(
        parse_callback_url(&scoped_success),
        Ok(BrowserCallback::AuthorizationCode { code, state })
            if code.as_str() == "one" && state.as_str() == "correlation"
    ));
    assert!(matches!(
        parse_callback_url(
            "http://127.0.0.1:56121/callback?error=access_denied&state=correlation&error_description=Owner+declined&error_uri=https%3A%2F%2Fauth.x.ai%2Ferrors%2Fdenied"
        ),
        Ok(BrowserCallback::ProviderError { state }) if state.as_str() == "correlation"
    ));

    let oversized = format!(
        "http://127.0.0.1:56121/callback?code={}&state=s",
        "x".repeat(MAX_CALLBACK_BYTES)
    );
    let invalid = [
        "https://127.0.0.1:56121/callback?code=c&state=s",
        "http://localhost:56121/callback?code=c&state=s",
        "http://127.0.0.1/callback?code=c&state=s",
        "http://127.0.0.1:56120/callback?code=c&state=s",
        "http://127.0.0.1:56121/callback/?code=c&state=s",
        "http://127.0.0.1:56121/callback/../callback?code=c&state=s",
        "http://user@127.0.0.1:56121/callback?code=c&state=s",
        "http://127.0.0.1:56121/callback?code=c&state=s#fragment",
        "/callback?code=c&state=s",
        "http://127.0.0.1:56121/callback?code=c",
        "http://127.0.0.1:56121/callback?state=s",
        "http://127.0.0.1:56121/callback?code=&state=s",
        "http://127.0.0.1:56121/callback?code=c&state=",
        "http://127.0.0.1:56121/callback?code=c&state=s&future=x",
        "http://127.0.0.1:56121/callback?code=c&code=d&state=s",
        "http://127.0.0.1:56121/callback?code=c&state=s&state=t",
        "http://127.0.0.1:56121/callback?code=c&state=s&error=access_denied",
        "http://127.0.0.1:56121/callback?error=access_denied&state=s&code=c",
        "http://127.0.0.1:56121/callback?error=access_denied",
        "http://127.0.0.1:56121/callback?error=&state=s",
        "http://127.0.0.1:56121/callback?error=access_denied&state=s&error_description=x&error_description=y",
        "http://127.0.0.1:56121/callback?error_description=x&state=s",
        "http://127.0.0.1:56121/callback?code=c&state=s&error_uri=https%3A%2F%2Fx.invalid",
        "http://127.0.0.1:56121/callback?code=c&state=s&scope=openid",
        "http://127.0.0.1:56121/callback?error=access_denied&state=s&scope=openid",
        "http://127.0.0.1:56121/callback?code=c&state=s&",
        "http://127.0.0.1:56121/callback?code=c&&state=s",
        "http://127.0.0.1:56121/callback?code=c&state",
        "http://127.0.0.1:56121/callback?code=c&state=s%0Ahidden",
    ];
    for callback in invalid {
        assert!(
            matches!(
                parse_callback_url(callback),
                Err(XaiNativeAuthError::InvalidCallback)
            ),
            "callback grammar unexpectedly accepted invalid case"
        );
    }
    assert!(matches!(
        parse_callback_url(&oversized),
        Err(XaiNativeAuthError::InvalidCallback)
    ));
}

fn parse_callback_url(full_redirect_url: &str) -> Result<BrowserCallback, XaiNativeAuthError> {
    parse_absolute_redirect_query(
        full_redirect_url,
        XAI_LOOPBACK_REDIRECT,
        xai_callback_policy(),
    )
    .map(oauth_callback_to_browser)
    .map_err(|_| XaiNativeAuthError::InvalidCallback)
}

#[test]
fn browser_callback_request_parser_requires_exact_http11_host_and_origin_form() {
    assert!(matches!(
        parse_callback_request(
            "GET /callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1:56121\r\nConnection: close\r\n\r\n",
            XAI_LOOPBACK_REDIRECT,
        ),
        Ok(BrowserCallback::AuthorizationCode { code, state })
            if code.as_str() == "c" && state.as_str() == "s"
    ));
    for request in [
        "GET /callback?code=c&state=s HTTP/1.1\r\nConnection: close\r\n\r\n",
        "GET /callback?code=c&state=s HTTP/1.1\r\nHost: localhost:56121\r\n\r\n",
        "GET /callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1:56121\r\nHost: 127.0.0.1:56121\r\n\r\n",
        "GET /callback?code=c&state=s HTTP/1.0\r\nHost: 127.0.0.1:56121\r\n\r\n",
        "GET  /callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1:56121\r\n\r\n",
        "GET http://127.0.0.1:56121/callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1:56121\r\n\r\n",
        "GET /callback?code=c&state=s HTTP/1.1\r\nHost: 127.0.0.1:56121\r\n folded: value\r\n\r\n",
        "GET /callback?code=c&state=s HTTP/1.1\nHost: 127.0.0.1:56121\n\n",
    ] {
        assert!(matches!(
            parse_callback_request(request, XAI_LOOPBACK_REDIRECT),
            Err(XaiNativeAuthError::InvalidCallback)
        ));
    }
}

#[test]
fn grok_47_requires_its_exact_catalog_identity_and_does_not_admit_fast_aliases() -> TestResult {
    assert!(is_subscription_coding_model_id(XAI_GROK_47_CODING_MODEL));
    assert_eq!(
        subscription_model_reasoning_effort_options(XAI_GROK_47_CODING_MODEL),
        &[
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh
        ]
    );
    assert_eq!(
        model_catalog_source_revision(XAI_GROK_47_CODING_MODEL),
        XAI_GROK_47_ENROLLMENT_REVISION
    );
    assert!(is_subscription_coding_model_id(
        XAI_GROK_47_FAST_CODING_MODEL
    ));
    for unreviewed in ["grok-4.7-latest", "grok-4.7-build"] {
        assert!(!is_subscription_coding_model_id(unreviewed));
    }
    let catalog: CatalogResponse = serde_json::from_value(json!({"data": [
        {"id": "grok-4.7", "model": "grok-4.7", "contextWindow": 500_000},
        {"id": "grok-4.7-build-fast", "model": "grok-4.7-build-fast", "contextWindow": 500_000}
    ]}))?;
    let entries = catalog.admitted_coding_entries()?;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].model().as_str(), "grok-4.7");
    assert_eq!(entries[1].model().as_str(), "grok-4.7-build-fast");
    assert_eq!(
        entries[0].diagnostics().reported_context_length().get(),
        500_000
    );
    let alias: CatalogResponse = serde_json::from_value(json!({"data": [
        {"id": "grok-4.7", "model": "grok-4.7-build-fast", "contextWindow": 500_000}
    ]}))?;
    assert!(matches!(
        alias.admitted_coding_entries(),
        Err(XaiNativeAuthError::CatalogUnavailable)
    ));
    Ok(())
}

#[test]
fn proxy_catalog_decoder_matches_pinned_field_precedence() -> TestResult {
    for (value, requested, effective, context) in [
        (
            json!({
                "id":"requested", "model":"from-model", "modelId":"from-model-id",
                "contextWindow":1, "context_window":2,
                "_meta":{"model":"from-meta-model","modelId":"from-meta-id",
                         "contextWindow":3,"totalContextTokens":4}
            }),
            "requested",
            "from-model",
            Some(1),
        ),
        (
            json!({
                "id":"requested", "model":false, "modelId":"from-model-id",
                "context_window":2, "_meta":{"contextWindow":3}
            }),
            "requested",
            "from-model-id",
            Some(2),
        ),
        (json!({"id":"from-id"}), "from-id", "from-id", None),
        (
            json!({"_meta":{"model":"from-meta-model","contextWindow":3}}),
            "from-meta-model",
            "from-meta-model",
            Some(3),
        ),
        (
            json!({"_meta":{"modelId":"from-meta-id","totalContextTokens":4}}),
            "from-meta-id",
            "from-meta-id",
            Some(4),
        ),
    ] {
        let decoded = ProxyCatalogModel::decode(&value)
            .ok_or("pinned proxy catalog row unexpectedly rejected")?;
        assert_eq!(decoded.requested, requested);
        assert_eq!(decoded.effective, effective);
        assert_eq!(decoded.context_window, context);
    }
    Ok(())
}

#[test]
fn catalog_subject_must_be_a_validated_auth_identity() {
    assert!(AccountBinding::new("résolver-subject").is_err());
    assert!(AccountBinding::new("resolver-subject\r\nforged: true").is_err());
}

fn install_stored(
    manager: &XaiNativeAuthManager,
    subject: &str,
    access: &str,
    refresh: &str,
    expires_at: u64,
) -> Result<(), XaiNativeAuthError> {
    let account = AccountBinding::new(subject)?;
    let stored = StoredTokens {
        version: STORED_TOKENS_VERSION,
        issuer: XAI_ISSUER.to_owned(),
        client_id: XAI_PUBLIC_CLIENT_ID.to_owned(),
        subject: subject.to_owned(),
        scope: XAI_OAUTH_SCOPE.to_owned(),
        access_token: access.to_owned(),
        refresh_token: refresh.to_owned(),
        expires_at,
        selection_epoch: "selection-epoch-one-0123456789abcdefghijklm".to_owned(),
    };
    let record = credential_record(account, CredentialGeneration::new(1)?, &stored)?;
    manager.core.store()?.initialize_selected(&record)?;
    Ok(())
}

fn login_replies(nonce: Option<&str>) -> TestResult<Vec<Vec<u8>>> {
    let id = id_token("fixture-subject", nonce)?;
    Ok(vec![
        json_reply(&token_response("fixture-access", "fixture-refresh", &id)),
        json_reply(&jwks(TEST_KID)),
        json_reply(&json!({"sub":"fixture-subject"})),
    ])
}

#[tokio::test]
async fn device_login_polls_through_pending_and_slow_down_then_validates_identity() -> TestResult {
    let (_temp, auth, peer) = fixture().await?;
    let device = json_reply(
        &json!({"device_code":"device-secret", "user_code":"ABCD-1234", "verification_uri":"https://x.ai/device", "expires_in":600, "interval":1}),
    );
    let (login, requests) = exchange(
        &peer,
        [json_reply(&drift::oidc_document()), device],
        auth.begin_device_login(),
    )
    .await?;
    let mut login = login?;
    assert_eq!(login.user_code(), "ABCD-1234");
    assert_eq!(login.verification_uri(), "https://x.ai/device");
    assert!(!format!("{login:?}").contains("device-secret"));
    assert!(requests[1].starts_with("POST /oauth2/device/code HTTP/1.1\r\n"));
    assert!(requests[1].contains(&format!("client_id={XAI_PUBLIC_CLIENT_ID}")));
    login.interval = Duration::from_millis(1);
    let mut replies = vec![
        http_response("400 Bad Request", br#"{"error":"authorization_pending"}"#),
        http_response("400 Bad Request", br#"{"error":"slow_down"}"#),
    ];
    replies.extend(login_replies(None)?);
    let (status, requests) = exchange(&peer, replies, login.complete()).await?;
    assert_eq!(status?.account_binding().as_str(), "fixture-subject");
    assert_eq!(auth.status()?.unwrap().status(), CredentialStatus::Ready);
    for poll in &requests[..3] {
        assert!(poll.starts_with("POST /oauth2/token HTTP/1.1\r\n"));
        assert!(poll.contains("device_code=device-secret"));
        assert!(poll.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"));
    }
    assert!(requests[3].starts_with("GET /.well-known/jwks.json HTTP/1.1\r\n"));
    assert!(requests[4].starts_with("GET /oauth2/userinfo HTTP/1.1\r\n"));
    assert!(requests[4].contains("authorization: Bearer fixture-access\r\n"));
    Ok(())
}

#[tokio::test]
async fn browser_callback_uses_bound_redirect_pkce_and_signed_nonce() -> TestResult {
    let (_temp, auth, peer) = fixture().await?;
    let login = auth.begin_browser_login().await?;
    let port = login.listener.local_addr()?.port();
    let url = Url::parse(login.authorization_url())?;
    let params = url.query_pairs().collect::<BTreeMap<_, _>>();
    assert_eq!(url.path(), "/oauth2/authorize");
    assert_eq!(
        params["redirect_uri"],
        format!("http://127.0.0.1:{port}/callback")
    );
    assert_eq!(params["code_challenge_method"], "S256");
    let callback = async {
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port)).await?;
        let state = &params["state"];
        socket.write_all(format!("GET /callback?code=fixture-code&state={state} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
        let mut reply = String::new();
        socket.read_to_string(&mut reply).await?;
        TestResult::Ok(reply)
    };
    let mut replies = vec![json_reply(&drift::oidc_document())];
    replies.extend(login_replies(Some(&params["nonce"]))?);
    let ((result, page), requests) = exchange(&peer, replies, async {
        tokio::join!(login.complete(), callback)
    })
    .await?;
    assert_eq!(result?.account_binding().as_str(), "fixture-subject");
    let page = page?;
    assert!(page.starts_with("HTTP/1.1 200 OK"));
    assert!(page.contains("Cache-Control: no-store\r\n"));
    assert!(requests[1].contains("grant_type=authorization_code"));
    assert!(requests[1].contains("code_verifier="));
    assert!(requests[1].contains(&format!(
        "redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2Fcallback"
    )));
    Ok(())
}

#[tokio::test]
async fn remote_login_checks_state_nonce_and_signed_subject_before_storing() -> TestResult {
    for (nonce_matches, subject_matches) in [(false, true), (true, false), (true, true)] {
        let (_temp, auth, peer) = fixture().await?;
        let login = auth.begin_remote_browser_login()?;
        let url = Url::parse(login.authorization_url())?;
        let params = url.query_pairs().collect::<BTreeMap<_, _>>();
        assert_eq!(params["redirect_uri"], XAI_LOOPBACK_REDIRECT);
        assert!(!format!("{login:?}").contains(params["nonce"].as_ref()));
        let callback =
            |state: &str| format!("{XAI_LOOPBACK_REDIRECT}?code=fixture-code&state={state}");
        assert!(matches!(
            login.validate_authorization_input(&callback("wrong")),
            Err(XaiNativeAuthError::InvalidCallback)
        ));
        let input = callback(&params["state"]);
        login.validate_authorization_input(&input)?;
        let mut replies = vec![json_reply(&drift::oidc_document())];
        replies.extend(login_replies(Some(if nonce_matches {
            &params["nonce"]
        } else {
            "other-nonce"
        }))?);
        if !nonce_matches {
            replies.pop();
        }
        if !subject_matches {
            replies[3] = json_reply(&json!({"sub":"another-account"}));
        }
        let (result, _) = exchange(&peer, replies, login.complete(&input)).await?;
        if nonce_matches && subject_matches {
            assert_eq!(result?.status(), CredentialStatus::Ready);
        } else {
            let failure = result.unwrap_err();
            assert!(matches!(
                failure,
                XaiNativeAuthError::LoginAccountVerification
            ));
            for secret in [
                "fixture-access",
                "fixture-code",
                "another-account",
                "other-nonce",
            ] {
                assert!(!format!("{failure:?} {failure}").contains(secret));
            }
            assert!(auth.status()?.is_none());
        }
    }
    Ok(())
}

#[tokio::test]
async fn concurrent_refresh_rotates_one_grant_for_the_same_subject() -> TestResult {
    let (_temp, auth, peer) = seeded(1).await?;
    let mut tokens = token_response(
        "rotated-access",
        "rotated-refresh",
        &id_token("fixture-subject", None)?,
    );
    tokens["scope"] = json!("openid");
    let replies = [json_reply(&tokens), json_reply(&jwks(TEST_KID))];
    let ((first, second), requests) = exchange(&peer, replies, async {
        tokio::join!(auth.refresh_if_needed(), auth.refresh_if_needed())
    })
    .await?;
    first?;
    second?;
    assert!(requests[0].starts_with("POST /oauth2/token HTTP/1.1\r\n"));
    assert!(requests[0].contains("grant_type=refresh_token"));
    assert!(requests[0].contains("refresh_token=fixture-refresh"));
    let fence = auth.core.store()?.load()?.ok_or("no account")?;
    let stored = auth.core.read_stored(&fence)?;
    assert_eq!(
        stored.selection_epoch,
        "selection-epoch-one-0123456789abcdefghijklm"
    );
    assert_eq!(stored.refresh_token, "rotated-refresh");
    assert_eq!(stored.access_token, "rotated-access");
    Ok(())
}

#[tokio::test]
async fn refresh_rejects_a_foreign_signed_subject_and_invalid_grants() -> TestResult {
    let (_temp, auth, peer) = seeded(1).await?;
    let foreign = token_response(
        "replacement",
        "replacement-refresh",
        &id_token("other-user", None)?,
    );
    let (result, _) = exchange(
        &peer,
        [json_reply(&foreign), json_reply(&jwks(TEST_KID))],
        auth.refresh_if_needed(),
    )
    .await?;
    assert!(matches!(result, Err(XaiNativeAuthError::AccountChanged)));
    let (_temp, auth, peer) = seeded(1).await?;
    let denied = http_response("400 Bad Request", br#"{"error":"invalid_grant"}"#);
    let (result, _) = exchange(&peer, [denied], auth.refresh_if_needed()).await?;
    assert!(!xai_refresh_failure_is_retryable(&result.unwrap_err()));
    Ok(())
}

#[tokio::test]
async fn usage_reads_the_credit_meter_with_no_retries_or_rotation() -> TestResult {
    let (_temp, auth, peer) = seeded(3600).await?;
    let body = json!({"config":{"creditUsagePercent":12.25,"currentPeriod":{"type":"USAGE_PERIOD_TYPE_WEEKLY","start":"2026-08-20T12:00:00Z","end":"2036-08-27T12:00:00Z"}}});
    let (result, requests) =
        exchange(&peer, [json_reply(&body)], auth.subscription_usage()).await?;
    let SubscriptionUsageRead::Snapshot(snapshot) = result else {
        return Err("usage unavailable".into());
    };
    assert_eq!(snapshot.meters()[0].id(), "included-credits");
    assert!((snapshot.meters()[0].windows()[0].used_percent().get() - 12.25).abs() < f64::EPSILON);
    assert!(requests[0].starts_with("GET /v1/billing?format=credits HTTP/1.1\r\n"));
    for header in [
        "authorization: Bearer fixture-access",
        "x-userid: fixture-subject",
        "x-xai-token-auth: xai-grok-cli",
        "x-grok-client-version: 1.0.106",
        "x-grok-client-mode: interactive",
    ] {
        assert!(requests[0].lines().any(|line| line == header));
    }
    assert!(!requests[0].contains("x-authenticateresponse:"));
    usage_failures(&peer, || auth.subscription_usage()).await?;
    let (_temp, expired, peer) = seeded(0).await?;
    exchange(
        &peer,
        [],
        expired_access(expired.core.store()?, || expired.subscription_usage()),
    )
    .await?
    .0
}

#[tokio::test]
async fn local_logout_and_remote_revoke_are_distinct() -> TestResult {
    for remote in [false, true] {
        let (_temp, auth, peer) = seeded(3600).await?;
        if remote {
            let (result, requests) =
                exchange(&peer, [json_reply(&json!({}))], auth.revoke()).await?;
            result?;
            assert!(requests[0].starts_with("POST /oauth2/revoke HTTP/1.1\r\n"));
            assert!(requests[0].contains("token_type_hint=refresh_token"));
            assert!(requests[0].contains("token=fixture-refresh"));
        } else {
            auth.logout()?;
        }
        assert_eq!(auth.status()?.unwrap().status(), CredentialStatus::Revoked);
    }
    Ok(())
}
