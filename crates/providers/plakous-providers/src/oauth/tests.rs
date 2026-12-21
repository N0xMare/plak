use super::*;
use crate::auth::custody::{
    CredentialCustodian, CustodyError, CustodySlot, CustodyStatus, IdentityDigest, RefreshRequest,
};
use crate::auth::{
    CredentialGeneration, CredentialRecord, CredentialSlotId, CredentialStatus,
    PrivateCredentialStore, SubscriptionIntegrationProfileId,
};
use crate::test_http::{TestEndpoint, read_request, test_endpoint};
use crate::transport::{Client, Origin};
use std::{fs, os::unix::fs::PermissionsExt, path::Path, sync::Arc};
use tempfile::TempDir;
use tokio::io::AsyncWriteExt as _;

const KINDS: [&str; 3] = ["codex", "grok", "claude"];
const ROTATED: &str = r#"{"access_token":"second","refresh_token":"rotated","expires_in":3600,"scope":"user:inference"}"#;

// Frozen native_auth payloads, with synthetic values. Keep field order and
// scope order independent of the provider tables under test.
fn fixture(kind: &str) -> (&'static str, &'static str, &'static str) {
    match kind {
        "codex" => (
            "openai.codex.compat.2026-07-31.r1",
            "account",
            concat!(
                r#"{"access_token":"first","refresh_token":"initial","id_token":"synthetic","subject":"subject","account_id":"account","#,
                r#""scopes":["api.connectors.invoke","api.connectors.read","email","offline_access","openid","profile"],"#,
                r#""access_expires_at":1,"selection_epoch":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}"#
            ),
        ),
        "grok" => (
            "xai.grok.compat.2026-07-31.r1",
            "subject",
            concat!(
                r#"{"version":3,"issuer":"https://auth.x.ai","client_id":"b1a00492-073a-47ea-816f-4c329264a828","subject":"subject","#,
                r#""scope":"openid profile email offline_access grok-cli:access api:access","access_token":"first","refresh_token":"initial","#,
                r#""expires_at":1,"selection_epoch":"BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"}"#
            ),
        ),
        "claude" => (
            "anthropic.claude.oauth.compat.2026-09-22.r2",
            "grant-original",
            concat!(
                r#"{"account_uuid":"abcde123-1234-4321-9532-abcdef123456","version":3,"client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","#,
                r#""scope":"user:profile user:inference","access_token":"first","refresh_token":"initial","expires_at":1,"grant_binding":"grant-original"}"#
            ),
        ),
        _ => unreachable!(),
    }
}

fn store(dir: &Path, kind: &str) -> PrivateCredentialStore {
    PrivateCredentialStore::open_slot(
        dir.join("credential.json"),
        SubscriptionIntegrationProfileId::new(fixture(kind).0).unwrap(),
        CredentialSlotId::new("primary").unwrap(),
    )
    .unwrap()
}

fn seed(kind: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let store = store(dir.path(), kind);
    let (_, account, payload) = fixture(kind);
    let record = CredentialRecord::new(
        store.profile_id().clone(),
        AccountBinding::new(account).unwrap(),
        CredentialGeneration::new(7).unwrap(),
        CredentialStatus::Ready,
        SecretBytes::new(payload.as_bytes().to_vec()),
    )
    .unwrap();
    store.initialize_selected(&record).unwrap();
    dir
}

fn open(dir: &Path, kind: &str, client: Client, origin: Origin) -> (OAuthCore, CustodySlot) {
    let slot = CustodySlot::new(kind).unwrap();
    let mut core = OAuthCore::new(slot.clone(), store(dir, kind), client).unwrap();
    core.http.origin = Some(origin);
    (core, slot)
}

async fn local(dir: &Path, kind: &str) -> (OAuthCore, CustodySlot, TestEndpoint) {
    let endpoint = test_endpoint().await.unwrap();
    let (core, slot) = open(
        dir,
        kind,
        endpoint.client.clone(),
        Origin::parse(&endpoint.origin).unwrap(),
    );
    (core, slot, endpoint)
}

async fn serve(endpoint: &TestEndpoint, path: &str, body: &str) {
    let (socket, _) = endpoint.listener.accept().await.unwrap();
    let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
    let request = read_request(&mut tls).await.unwrap();
    assert!(request.starts_with(path.as_bytes()));
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(response.as_bytes()).await.unwrap();
    tls.shutdown().await.unwrap();
}

async fn rotate(endpoint: &TestEndpoint, kind: &str) {
    let path = match kind {
        "codex" => "POST /oauth/token ",
        "grok" => "POST /oauth2/token ",
        _ => "POST /v1/oauth/token ",
    };
    serve(endpoint, path, ROTATED).await;
    if kind == "codex" {
        serve(
            endpoint,
            "GET /api/accounts/oauth/userinfo ",
            r#"{"sub":"subject"}"#,
        )
        .await;
    }
}

#[cfg(all(
    feature = "openai-native-auth",
    feature = "xai-native-auth",
    feature = "anthropic-native-auth"
))]
async fn check_native(dir: &Path, kind: &str) {
    let path = dir.join("credential.json");
    let slot = CredentialSlotId::new("primary").unwrap();
    let state = match kind {
        "codex" => crate::routes::codex_oauth::CodexSubscriptionLocalAdmin::open(path, slot)
            .await
            .unwrap()
            .status()
            .await
            .unwrap(),
        "grok" => crate::routes::supergrok_oauth::XaiOfflineSelectedSlot::open_explicit(path, slot)
            .unwrap()
            .status()
            .unwrap(),
        _ => crate::routes::claude_oauth::ClaudeOfflineSelectedSlot::open_explicit(path, slot)
            .unwrap()
            .status()
            .unwrap(),
    };
    assert_eq!(state, crate::auth::OfflineCredentialLifecycle::Ready);
}

#[test]
fn codex_reopens_original_scope_order_without_accepting_scope_drift() {
    let provider = codex::Codex;
    let payload = fixture("codex").2.replace(
        r#""api.connectors.invoke","api.connectors.read","email","offline_access","openid","profile""#,
        r#""openid","profile","email","offline_access","api.connectors.read","api.connectors.invoke""#,
    );
    assert_ne!(payload, fixture("codex").2);
    let (tokens, identity) = provider.decode_payload(payload.as_bytes()).unwrap();
    assert!(provider.encode_payload(&tokens, &identity).expose_secret() == payload.as_bytes());
    let duplicate = payload.replace("profile", "openid");
    assert!(provider.decode_payload(duplicate.as_bytes()).is_err());
}

#[tokio::test]
async fn native_credential_json_reopens_without_login_or_rewrite() {
    for kind in KINDS {
        let dir = seed(kind);
        let path = dir.path().join("credential.json");
        let before = fs::read(&path).unwrap();
        #[cfg(all(
            feature = "openai-native-auth",
            feature = "xai-native-auth",
            feature = "anthropic-native-auth"
        ))]
        check_native(dir.path(), kind).await;
        let (core, slot, _) = local(dir.path(), kind).await;
        let table = core.provider();
        let payload = fixture(kind).2.as_bytes();
        let (tokens, identity) = table.decode_payload(payload).unwrap();
        assert!(table.encode_payload(&tokens, &identity).expose_secret() == payload);
        let custodian = OAuthCustodian::new(Arc::new(core));
        let facts = custodian.facts(&slot).await.unwrap();
        assert_eq!(facts.status, CustodyStatus::Ready);
        let fence = facts.expected_fence().unwrap();
        assert_eq!(fence.generation.get(), 7);
        let mut fields = custodian.fields(&slot, &fence).await.unwrap();
        assert!(fields.take_hold().is_some());
        assert!(fields.take("authorization").unwrap().into_header_bytes() == b"Bearer first");
        match kind {
            "codex" => assert!(
                fields
                    .take("chatgpt-account-id")
                    .unwrap()
                    .into_header_bytes()
                    == b"account"
            ),
            "grok" => assert!(fields.take("x-userid").unwrap().into_header_bytes() == b"subject"),
            _ => assert!(facts.wire_identity.contains_key("claude_account_uuid")),
        }
        assert!(fields.is_empty());
        assert!(fs::read(path).unwrap() == before);
    }
}

#[tokio::test]
async fn refresh_once_and_revoke_only_the_exact_generation() {
    for kind in KINDS {
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let before = core.facts(&slot).await.unwrap();
        let rejected = before.expected_fence().unwrap();
        let wrong = RefreshRequest::AfterRejection {
            rejected,
            selection_epoch_digest: Some(IdentityDigest::from_bytes([0; 32])),
        };
        assert_eq!(
            core.refresh(&slot, wrong).await.unwrap().expected_fence(),
            Some(rejected)
        );
        let request = RefreshRequest::AfterRejection {
            rejected,
            selection_epoch_digest: before.selection_epoch_digest,
        };
        let (one, two, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                core.refresh(&slot, request),
                core.refresh(&slot, RefreshRequest::IfDue { expected: rejected }),
                rotate(&endpoint, kind)
            )
        })
        .await
        .unwrap();
        let after = one.unwrap();
        let current = after.expected_fence().unwrap();
        assert_eq!(current.generation.get(), 9);
        assert_eq!(current.account_binding, rejected.account_binding);
        assert_eq!(two.unwrap().expected_fence(), Some(current));
        assert_eq!(after.selection_epoch_digest, before.selection_epoch_digest);
        assert_eq!(
            core.refresh(&slot, request).await.unwrap().expected_fence(),
            Some(current)
        );
        assert!(matches!(
            core.fields(&slot, &rejected).await,
            Err(CustodyError::FenceMoved { .. })
        ));
        assert!(matches!(
            core.revoke(&slot, &rejected).await,
            Err(CustodyError::FenceMoved { .. })
        ));
        let (revoked, ()) = tokio::join!(core.revoke(&slot, &current), async {
            match kind {
                "codex" => serve(&endpoint, "POST /oauth/revoke ", "{}").await,
                "grok" => serve(&endpoint, "POST /oauth2/revoke ", "{}").await,
                _ => (),
            }
        });
        assert_eq!(revoked.unwrap().status, CustodyStatus::Revoked);
        assert!(core.fields(&slot, &current).await.is_err());
    }
}

// Once a child reaches this barrier the parent kills it without unwinding
// (in particular, without dropping its live claim or closing an HTTP body).
async fn barrier(dir: &Path) {
    fs::write(dir.join("boundary"), []).unwrap();
    tokio::time::sleep(Duration::from_secs(15)).await;
}

#[tokio::test]
async fn ladder_child() {
    let Ok(path) = std::env::var("PLAK_OAUTH_TEST_DIR") else {
        return;
    };
    let kind = std::env::var("PLAK_OAUTH_TEST_KIND").unwrap();
    let dir = Path::new(&path);
    let (core, slot, endpoint) = local(dir, &kind).await;
    let refresh = core.refresh(&slot, RefreshRequest::Operator);
    match std::env::var("PLAK_OAUTH_TEST_CUT").unwrap().as_str() {
        "claimed" => {
            let store = store(dir, &kind);
            let _claim = store
                .begin_refresh(&store.load().unwrap().unwrap())
                .unwrap();
            barrier(dir).await;
        }
        "sent" => {
            let peer = async {
                let (socket, _) = endpoint.listener.accept().await.unwrap();
                let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
                assert!(read_request(&mut tls).await.unwrap().starts_with(b"POST "));
                barrier(dir).await;
            };
            let _ = tokio::join!(refresh, peer);
        }
        "restored" => {
            drop(endpoint);
            assert!(refresh.await.is_err());
            barrier(dir).await;
        }
        "committed" => {
            let (facts, ()) = tokio::join!(refresh, rotate(&endpoint, &kind));
            assert_eq!(facts.unwrap().status, CustodyStatus::Ready);
            barrier(dir).await;
        }
        _ => unreachable!(),
    }
}

#[tokio::test]
async fn killed_refresh_never_replays_the_observed_generation() {
    for kind in KINDS {
        for cut in ["claimed", "sent", "restored", "committed"] {
            let dir = seed(kind);
            let (old, slot, _) = local(dir.path(), kind).await;
            let before = old.facts(&slot).await.unwrap();
            let rejected = before.expected_fence().unwrap();
            drop(old);
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "oauth::tests::ladder_child"])
                .env("PLAK_OAUTH_TEST_DIR", dir.path())
                .env("PLAK_OAUTH_TEST_KIND", kind)
                .env("PLAK_OAUTH_TEST_CUT", cut)
                .spawn()
                .unwrap();
            let barrier = dir.path().join("boundary");
            let wait = tokio::time::timeout(Duration::from_secs(10), async {
                while !barrier.exists() {
                    assert!(child.try_wait().unwrap().is_none(), "{kind} {cut}");
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await;
            child.kill().unwrap();
            assert!(!child.wait().unwrap().success());
            wait.unwrap();
            let (core, slot, endpoint) = local(dir.path(), kind).await;
            let request = RefreshRequest::AfterRejection {
                rejected,
                selection_epoch_digest: before.selection_epoch_digest,
            };
            let facts = tokio::time::timeout(Duration::from_secs(2), core.refresh(&slot, request))
                .await
                .unwrap()
                .unwrap();
            assert!(core.fields(&slot, &rejected).await.is_err());
            if matches!(cut, "claimed" | "sent") {
                assert_eq!(facts.status, CustodyStatus::Quarantined);
                assert_eq!(facts.generation.unwrap().get(), 8);
                assert_eq!(
                    store(dir.path(), kind).status().unwrap(),
                    Some(CredentialStatus::RefreshOutcomeUnknown)
                );
            } else {
                assert_eq!(facts.status, CustodyStatus::Ready);
                assert_eq!(facts.generation.unwrap().get(), 9);
                let lease = store(dir.path(), kind).try_current_ready().unwrap();
                let bytes = lease.payload().expose_secret();
                if cut == "restored" {
                    assert!(bytes == fixture(kind).2.as_bytes());
                } else {
                    let (tokens, _) = core.provider().decode_payload(bytes).unwrap();
                    assert_eq!(tokens.refresh(), "rotated");
                    assert_eq!(tokens.access_token.expose_secret(), "second");
                }
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(10), endpoint.listener.accept())
                    .await
                    .is_err()
            );
        }
    }
}

#[test]
fn paste_correlates_every_present_state_and_rejects_malformed_escapes() {
    use pkce::parse_claude_oauth_authorization_input as parse;
    for input in [
        "abcdefghijklmnop",
        "abcdefghijklmnop#match",
        "code=abcdefghijklmnop&state=m%61tch",
    ] {
        assert_eq!(
            parse(input, "match").unwrap().expose_secret(),
            "abcdefghijklmnop"
        );
    }
    for input in [
        "abcdefghijklmnop#other",
        "code=a&state=other",
        "code=a&state=match&state=match",
        "code=a&code=b",
        "code=%zz",
        "code=%0a",
        "https://example.invalid/?code=a&state=match",
    ] {
        assert!(parse(input, "match").is_none());
    }
}

#[tokio::test]
async fn claude_legacy_uuid_is_resolved_once_under_the_same_grant() {
    let dir = seed("claude");
    let store = store(dir.path(), "claude");
    let mut legacy: serde_json::Value = serde_json::from_str(fixture("claude").2).unwrap();
    legacy.as_object_mut().unwrap().remove("account_uuid");
    legacy["expires_at"] = serde_json::json!(4_000_000_000_u64);
    let original = store.load().unwrap().unwrap();
    let record = CredentialRecord::new(
        store.profile_id().clone(),
        original.account_binding().clone(),
        original.generation().next().unwrap(),
        CredentialStatus::Ready,
        encode(&legacy),
    )
    .unwrap();
    store.replace(original.generation(), &record).unwrap();
    let (core, slot, endpoint) = local(dir.path(), "claude").await;
    let (facts, ()) = tokio::join!(
        core.facts(&slot),
        serve(
            &endpoint,
            "GET /api/oauth/profile ",
            r#"{"account":{"uuid":"abcde123-1234-4321-9532-abcdef123456"}}"#
        )
    );
    let expected = facts.unwrap().expected_fence().unwrap();
    assert_eq!(expected.generation.get(), 9);
    drop(endpoint);
    assert_eq!(
        core.facts(&slot).await.unwrap().expected_fence(),
        Some(expected)
    );
    assert_eq!(
        store.load().unwrap().unwrap().account_binding(),
        original.account_binding()
    );
}

#[tokio::test]
async fn catalog_receipt_renews_only_for_the_same_row_and_selection() {
    use catalog::Catalog;
    for (kind, model, body, projected) in [
        (
            "grok",
            "grok-4.6",
            r#"{"data":[{"id":"grok-4.6","contextWindow":100001}]}"#,
            100_001,
        ),
        (
            "codex",
            "example",
            r#"{"models":[{"slug":"example","visibility":"list","shell_type":"local","supported_reasoning_levels":[{"effort":"high"}],"context_window":100001,"priority":1}]}"#,
            95_000,
        ),
    ] {
        let dir = seed(kind);
        let (core, slot, _) = local(dir.path(), kind).await;
        let mut facts = core.facts(&slot).await.unwrap();
        let catalog = Catalog::decode(body.as_bytes(), &facts, 100).unwrap();
        let receipt = catalog.admit(model, 100).unwrap();
        assert_eq!(receipt.row().window.projected, projected);
        assert!(receipt.current(&facts, 21_699));
        assert!(!receipt.current(&facts, 21_700));
        facts.generation = Some(CredentialGeneration::new(9).unwrap());
        assert!(!receipt.current(&facts, 101));
        #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
        {
            let mut receipt = receipt;
            let changed = body.replace("100001", "200001");
            assert!(receipt.renew(&facts, 101, changed.as_bytes()).is_err());
            assert!(!receipt.current(&facts, 101));
            receipt.renew(&facts, 101, body.as_bytes()).unwrap();
            assert!(receipt.current(&facts, 101));
            assert!(!receipt.current(&facts, 21_700));
            facts.wire_identity.insert("account".into(), "other".into());
            assert!(!receipt.continues(&facts, 102));
        }
    }
}

#[tokio::test]
async fn concurrent_verifiers_share_one_jwks_fetch_and_check_nonce_audience_and_time() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    use ring::{
        rand::SystemRandom,
        signature::{ECDSA_P256_SHA256_FIXED_SIGNING as algorithm, EcdsaKeyPair, KeyPair as _},
    };
    let rng = SystemRandom::new();
    let private = EcdsaKeyPair::generate_pkcs8(&algorithm, &rng).unwrap();
    let key = EcdsaKeyPair::from_pkcs8(&algorithm, private.as_ref(), &rng).unwrap();
    let point = key.public_key().as_ref();
    let jwks = serde_json::json!({"keys":[{"kid":"test","alg":"ES256","use":"sig","kty":"EC","crv":"P-256","x":b64.encode(&point[1..33]),"y":b64.encode(&point[33..])}]}).to_string();
    let header = b64.encode(br#"{"alg":"ES256","kid":"test","typ":"JWT"}"#);
    let provider = provider("grok").unwrap();
    let audience = provider.endpoints().client_id;
    let claims = serde_json::json!({"iss":"https://auth.x.ai","aud":audience,"sub":"subject","iat":1000,"exp":1800,"nonce":"expected"});
    let input = format!("{header}.{}", b64.encode(claims.to_string()));
    let signature = key.sign(&rng, input.as_bytes()).unwrap();
    let mut tokens = provider
        .decode_payload(fixture("grok").2.as_bytes())
        .unwrap()
        .0;
    tokens.received_at = 1100;
    tokens.id_token = Some(format!("{input}.{}", b64.encode(signature.as_ref())).into());
    let dir = seed("grok");
    let (core, _, endpoint) = local(dir.path(), "grok").await;
    let keys = jwt::Keys::new(provider);
    let (a, b, ()) = tokio::time::timeout(Duration::from_secs(4), async {
        tokio::join!(
            Box::pin(keys.resolve(&core.http, &tokens, Some("expected"))),
            Box::pin(keys.resolve(&core.http, &tokens, Some("other"))),
            serve(&endpoint, "GET /.well-known/jwks.json ", &jwks)
        )
    })
    .await
    .unwrap();
    let verifier = a.unwrap();
    assert_eq!(
        provider.identity(&tokens, &verifier).unwrap().account,
        "subject"
    );
    assert!(provider.identity(&tokens, &b.unwrap()).is_err());
    let token = tokens.id_token.as_ref().unwrap();
    assert!(verifier.verify(token, "wrong", 1100).is_err());
    assert!(verifier.verify(token, audience, 1861).is_err());
    let altered = format!("{input}.{}", b64.encode([0; 64])).into();
    assert!(verifier.verify(&altered, audience, 1100).is_err());
}

#[tokio::test]
async fn loopback_ignores_unrelated_state_before_a_correlated_refusal() {
    use tokio::io::AsyncReadExt as _;
    let dir = seed("codex");
    let (core, slot, _) = local(dir.path(), "codex").await;
    let core = Arc::new(core);
    let browser = core.begin_login().await.unwrap().loopback().await.unwrap();
    let url = url::Url::parse(browser.authorization_url().expose_secret()).unwrap();
    let pairs: BTreeMap<_, _> = url.query_pairs().collect();
    assert_eq!(pairs["code_challenge_method"], "S256");
    let redirect = url::Url::parse(&pairs["redirect_uri"]).unwrap();
    let port = redirect.port().unwrap();
    assert!(!codex::PORTS.contains(&port));
    let callbacks = async {
        for state in ["unrelated", pairs["state"].as_ref()] {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .unwrap();
            let request = format!(
                "GET /auth/callback?state={state}&error=access_denied HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut page = String::new();
            stream.read_to_string(&mut page).await.unwrap();
            assert!(page.contains("Login rejected"));
        }
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            Box::pin(browser.complete(crate::auth::LoginReplacement::AnyAccount)),
            callbacks
        )
    })
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(LoginError::OAuth(OAuthError::Refused { .. }))
    ));
    assert_eq!(
        core.facts(&slot).await.unwrap().generation.unwrap().get(),
        7
    );
}

#[tokio::test]
async fn device_approval_must_prove_its_pkce_challenge() {
    let dir = seed("codex");
    let (core, _, endpoint) = local(dir.path(), "codex").await;
    let core = Arc::new(core);
    for valid in [true, false] {
        let login = core.begin_login().await.unwrap();
        let (device, ()) = tokio::join!(
            login.device(),
            serve(
                &endpoint,
                "POST /api/accounts/deviceauth/usercode ",
                r#"{"device_auth_id":"synthetic","user_code":"ABCD-1234","interval":"3"}"#
            )
        );
        let device = device.unwrap();
        assert_eq!(device.user_code(), "ABCD-1234");
        let verifier = crate::auth::PkceVerifier::generate().unwrap();
        let challenge = verifier.challenge();
        let approval = serde_json::json!({
            "authorization_code": "approved",
            "code_verifier":verifier.expose_secret(),
            "code_challenge": if valid {challenge.as_str()} else {"unrelated"}
        })
        .to_string();
        let (result, ()) = tokio::join!(
            device.poll(),
            serve(&endpoint, "POST /api/accounts/deviceauth/token ", &approval)
        );
        if valid {
            let (_, authorization) = result.unwrap();
            assert_eq!(
                authorization.redirect,
                "https://auth.openai.com/deviceauth/callback"
            );
        } else {
            assert!(matches!(result, Err(OAuthError::Identity)));
        }
    }
}

/// Without a rotated refresh grant, these invalid replies restore the stored
/// login, never a replacement.
#[tokio::test]
async fn successful_http_that_fails_validation_restores_ready() {
    for (kind, path, body) in [
        ("codex", "POST /oauth/token ", "{}"),
        ("codex", "POST /oauth/token ", r#"{"refresh_token":""}"#),
        ("grok", "POST /oauth2/token ", "{}"),
        ("claude", "POST /v1/oauth/token ", "{}"),
        (
            "grok",
            "POST /oauth2/token ",
            r#"{"access_token":"second","expires_in":1}"#,
        ),
        (
            "claude",
            "POST /v1/oauth/token ",
            r#"{"access_token":"second","expires_in":3600}"#,
        ),
    ] {
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let (result, ()) = tokio::join!(
            core.refresh(&slot, RefreshRequest::Operator),
            serve(&endpoint, path, body)
        );
        assert!(result.is_err());
        let facts = core.facts(&slot).await.unwrap();
        assert_eq!(facts.status, CustodyStatus::Ready, "{kind}");
        assert_eq!(facts.generation.unwrap().get(), 9);
        let lease = store(dir.path(), kind).try_current_ready().unwrap();
        assert!(lease.payload().expose_secret() == fixture(kind).2.as_bytes());
    }
}

/// Any provider returning a rotated refresh grant on a 2xx that fails typed
/// deserialization or secondary validation must quarantine the credential and
/// never restore or reclaim the superseded grant.
#[tokio::test]
async fn rotated_refresh_that_fails_validation_quarantines_without_replay() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    let codex_over_64k = format!(
        r#"{{"refresh_token":"{}","access_token":"second","expires_in":"3600"}}"#,
        "r".repeat(65_537)
    );
    for (kind, path, body) in [
        (
            "codex",
            "POST /oauth/token ",
            r#"{"refresh_token":"rotated","access_token":"second","expires_in":"3600"}"#,
        ),
        ("codex", "POST /oauth/token ", codex_over_64k.as_str()),
        (
            "codex",
            "POST /oauth/token ",
            r#"{"refresh_token":"rotated","error":false}"#,
        ),
        (
            "claude",
            "POST /v1/oauth/token ",
            r#"{"refresh_token":"rotated"}"#,
        ),
        (
            "claude",
            "POST /v1/oauth/token ",
            r#"{"refresh_token":"rotated","access_token":"second","expires_in":"3600"}"#,
        ),
        (
            "grok",
            "POST /oauth2/token ",
            r#"{"refresh_token":"rotated"}"#,
        ),
    ] {
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let (result, ()) = tokio::join!(
            core.refresh(&slot, RefreshRequest::Operator),
            serve(&endpoint, path, body)
        );
        assert!(matches!(result, Err(CustodyError::Unavailable)), "{kind}");
        let facts = core.facts(&slot).await.unwrap();
        assert_eq!(facts.status, CustodyStatus::Quarantined, "{kind}");
        assert_eq!(facts.generation.unwrap().get(), 8, "{kind}");
        assert_eq!(
            store(dir.path(), kind).status().unwrap(),
            Some(CredentialStatus::RefreshOutcomeUnknown),
            "{kind}"
        );
        let again = core.refresh(&slot, RefreshRequest::Operator).await.unwrap();
        assert_eq!(again.status, CustodyStatus::Quarantined, "{kind}");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), endpoint.listener.accept())
                .await
                .is_err(),
            "{kind} replayed the superseded refresh token"
        );
    }

    // Grok rotation followed by JWKS verification failure must stay quarantined
    // and never reclaim the superseded grant.
    let id_token = format!(
        "{}.{}.{}",
        b64.encode(br#"{"alg":"ES256","kid":"test","typ":"JWT"}"#),
        b64.encode(br#"{"sub":"subject"}"#),
        b64.encode(b"unsigned")
    );
    let grok_rotated = format!(
        r#"{{"access_token":"second","refresh_token":"rotated","id_token":"{id_token}","expires_in":3600}}"#
    );
    let dir = seed("grok");
    let (core, slot, endpoint) = local(dir.path(), "grok").await;
    let peer = async {
        serve(&endpoint, "POST /oauth2/token ", &grok_rotated).await;
        serve(&endpoint, "GET /.well-known/jwks.json ", r#"{"keys":[]}"#).await;
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(core.refresh(&slot, RefreshRequest::Operator), peer)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(CustodyError::Unavailable)));
    let facts = core.facts(&slot).await.unwrap();
    assert_eq!(facts.status, CustodyStatus::Quarantined);
    assert_eq!(
        store(dir.path(), "grok").status().unwrap(),
        Some(CredentialStatus::RefreshOutcomeUnknown)
    );
    let again = core.refresh(&slot, RefreshRequest::Operator).await.unwrap();
    assert_eq!(again.status, CustodyStatus::Quarantined);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), endpoint.listener.accept())
            .await
            .is_err(),
        "grok reclaimed and replayed a superseded refresh token"
    );

    // Interrupting Grok mid-JWKS after rotation must already have sealed the
    // Unknown claim on disk so reopening never replays the superseded grant.
    let dir = seed("grok");
    let (core, slot, endpoint) = local(dir.path(), "grok").await;
    let (jwks_seen, wait_jwks) = tokio::sync::oneshot::channel();
    let (release_jwks, wait_release) = tokio::sync::oneshot::channel::<()>();
    let listener = endpoint.listener;
    let acceptor = endpoint.acceptor.clone();
    let grok_rotated_task = grok_rotated.clone();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(socket).await.unwrap();
        let req = read_request(&mut tls).await.unwrap();
        assert!(req.starts_with(b"POST /oauth2/token "));
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{grok_rotated_task}",
            grok_rotated_task.len()
        );
        tls.write_all(response.as_bytes()).await.unwrap();
        tls.shutdown().await.unwrap();

        let (socket, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(socket).await.unwrap();
        let req = read_request(&mut tls).await.unwrap();
        assert!(req.starts_with(b"GET /.well-known/jwks.json "));
        jwks_seen.send(()).unwrap();
        let _ = wait_release.await;
        listener
    });
    tokio::select! {
        _ = core.refresh(&slot, RefreshRequest::Operator) => panic!("grok refresh finished early"),
        seen = wait_jwks => seen.unwrap(),
    }
    drop(core);
    let _ = release_jwks.send(());
    let listener = peer.await.unwrap();
    let endpoint = TestEndpoint {
        listener,
        ..endpoint
    };
    let reopened = OAuthCore::new(
        slot.clone(),
        store(dir.path(), "grok"),
        endpoint.client.clone(),
    )
    .unwrap();
    let again = reopened
        .refresh(&slot, RefreshRequest::Operator)
        .await
        .unwrap();
    assert_eq!(again.status, CustodyStatus::Quarantined);
    assert!(
        tokio::time::timeout(Duration::from_millis(50), endpoint.listener.accept())
            .await
            .is_err(),
        "reopened grok store replayed superseded grant after interrupted JWKS"
    );

    // Even if the credential directory becomes read-only after the Grok token
    // POST arrives (so no post-POST disk write can succeed), reopening after
    // restoring permissions must still never replay the superseded grant.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = seed("grok");
        let (core, slot, endpoint) = local(dir.path(), "grok").await;
        let cred_dir = dir.path().to_path_buf();
        let peer = async {
            let (socket, _) = endpoint.listener.accept().await.unwrap();
            let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
            let req = read_request(&mut tls).await.unwrap();
            assert!(req.starts_with(b"POST /oauth2/token "));
            fs::set_permissions(&cred_dir, fs::Permissions::from_mode(0o500)).unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{grok_rotated}",
                grok_rotated.len()
            );
            tls.write_all(response.as_bytes()).await.unwrap();
            tls.shutdown().await.unwrap();
            serve(&endpoint, "GET /.well-known/jwks.json ", r#"{"keys":[]}"#).await;
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(core.refresh(&slot, RefreshRequest::Operator), peer)
        })
        .await
        .unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(result.is_err());
        drop(core);
        let reopened = OAuthCore::new(
            slot.clone(),
            store(dir.path(), "grok"),
            endpoint.client.clone(),
        )
        .unwrap();
        let again = reopened
            .refresh(&slot, RefreshRequest::Operator)
            .await
            .unwrap();
        assert_eq!(again.status, CustodyStatus::Quarantined);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), endpoint.listener.accept())
                .await
                .is_err(),
            "reopened grok store replayed superseded grant after post-POST disk failure"
        );
    }
}

fn token_path(kind: &str) -> &'static str {
    match kind {
        "codex" => "POST /oauth/token ",
        "grok" => "POST /oauth2/token ",
        _ => "POST /v1/oauth/token ",
    }
}

async fn reply(endpoint: &TestEndpoint, path: &str, status: &str, body: &str) {
    let (socket, _) = endpoint.listener.accept().await.unwrap();
    let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
    let request = read_request(&mut tls).await.unwrap();
    assert!(request.starts_with(path.as_bytes()));
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    tls.write_all(response.as_bytes()).await.unwrap();
    tls.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_retryable_token_failure_restores_ready_at_the_claimed_generation() {
    let failures = [
        ("429 Too Many Requests", r#"{"error":"rate_limited"}"#, true),
        (
            "503 Service Unavailable",
            r#"{"error":"unavailable"}"#,
            true,
        ),
        ("400 Bad Request", r#"{"error":"invalid_grant"}"#, false),
    ];
    for kind in KINDS {
        for (status, body, restores) in failures {
            let dir = seed(kind);
            let (core, slot, endpoint) = local(dir.path(), kind).await;
            let (refreshed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(
                    core.refresh(&slot, RefreshRequest::Operator),
                    reply(&endpoint, token_path(kind), status, body)
                )
            })
            .await
            .unwrap();
            assert!(refreshed.is_err(), "{kind} {status}");
            let facts = core.facts(&slot).await.unwrap();
            if restores {
                // The claim took generation 8; Ready returns at 9 with the
                // stored token, so the next claim can exchange it.
                assert_eq!(facts.status, CustodyStatus::Ready, "{kind} {status}");
                assert_eq!(facts.generation.unwrap().get(), 9);
                let lease = store(dir.path(), kind).try_current_ready().unwrap();
                assert!(lease.payload().expose_secret() == fixture(kind).2.as_bytes());
            } else {
                assert_eq!(facts.status, CustodyStatus::Quarantined, "{kind} {status}");
                assert_eq!(facts.generation.unwrap().get(), 8);
            }
        }
    }
}

#[tokio::test]
async fn a_dropped_refresh_waiter_still_records_the_outcome() {
    for kind in KINDS {
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let custodian = OAuthCustodian::new(Arc::new(core));
        let (received, sent) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let peer = tokio::spawn(async move {
            let (socket, _) = endpoint.listener.accept().await.unwrap();
            let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
            let request = read_request(&mut tls).await.unwrap();
            assert!(request.starts_with(token_path(kind).as_bytes()));
            received.send(()).unwrap();
            released.await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ROTATED}",
                ROTATED.len()
            );
            tls.write_all(response.as_bytes()).await.unwrap();
            tls.shutdown().await.unwrap();
            if kind == "codex" {
                serve(
                    &endpoint,
                    "GET /api/accounts/oauth/userinfo ",
                    r#"{"sub":"subject"}"#,
                )
                .await;
            }
        });
        // The waiter goes away while its token request is on the wire.
        tokio::select! {
            _ = custodian.refresh(&slot, RefreshRequest::Operator) => panic!("{kind} refresh answered early"),
            sent = sent => sent.unwrap(),
        }
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), peer)
            .await
            .unwrap()
            .unwrap();
        let settled = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(lease) = store(dir.path(), kind).try_current_ready() {
                    return lease;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(settled.fence().generation().get(), 9, "{kind}");
        let tokens = custodian.facts(&slot).await.unwrap();
        assert_eq!(tokens.status, CustodyStatus::Ready);
    }
}

#[cfg(feature = "anthropic-native-auth")]
#[tokio::test]
async fn claude_reads_the_baseline_before_issuing_a_challenge() {
    use crate::routes::claude_oauth::{ClaudeClientDeviceId, ClaudeNativeAuthManager};

    let dir = seed("claude");
    let path = dir.path().join("credential.json");
    let manager = ClaudeNativeAuthManager::open_selected_slot(
        &path,
        CredentialSlotId::new("primary").unwrap(),
        CustodySlot::new("claude").unwrap(),
        test_endpoint().await.unwrap().client,
        &ClaudeClientDeviceId::new("a".repeat(64)).unwrap(),
    )
    .unwrap();
    fs::write(path, br#"{"format_version":999}"#).unwrap();
    assert!(matches!(
        manager.begin_login().await,
        Err(crate::routes::claude_oauth::ClaudeNativeAuthError::Store(
            crate::auth::PrivateStoreError::WrittenByNewerBuild
        ))
    ));
}

/// Keeping the signed-in Claude account admits a new grant lineage for the
/// same account UUID and refuses another account's login.
#[tokio::test]
async fn claude_relogin_keeping_the_account_compares_account_uuids() {
    const SAME: &str = "abcde123-1234-4321-9532-abcdef123456";
    const OTHER: &str = "fedcb321-4321-1234-2359-654321fedcba";
    for (uuid, kept) in [(SAME, true), (OTHER, false)] {
        let dir = seed("claude");
        let (core, slot, endpoint) = local(dir.path(), "claude").await;
        let core = Arc::new(core);
        let login = core.begin_login().await.unwrap();
        let authorization = pkce::Authorization {
            kind: "claude",
            code: "synthetic-code".into(),
            verifier: "synthetic-verifier".into(),
            redirect: "https://example.invalid/callback".into(),
            state: Some("synthetic-state".into()),
            nonce: None,
            deadline: std::time::Instant::now() + Duration::from_secs(60),
        };
        let grant = format!(
            r#"{{"access_token":"second","refresh_token":"new-lineage","expires_in":3600,"scope":"user:profile user:inference","account":{{"uuid":"{uuid}"}}}}"#
        );
        let (result, ()) = tokio::join!(
            login.complete(authorization, crate::auth::LoginReplacement::SameAccount),
            serve(&endpoint, "POST /v1/oauth/token ", &grant)
        );
        let facts = core.facts(&slot).await.unwrap();
        assert_eq!(facts.status, CustodyStatus::Ready, "{uuid}");
        let lease = store(dir.path(), "claude").try_current_ready().unwrap();
        if kept {
            let facts = result.unwrap();
            assert_eq!(facts.generation.unwrap().get(), 8);
            let (tokens, _) = core
                .provider()
                .decode_payload(lease.payload().expose_secret())
                .unwrap();
            assert_eq!(tokens.refresh(), "new-lineage");
        } else {
            assert_eq!(
                crate::routes::claude_oauth::ClaudeNativeAuthError::from(result.unwrap_err())
                    .to_string(),
                crate::auth::PrivateStoreError::AccountReplacementRefused.to_string()
            );
            assert_eq!(facts.generation.unwrap().get(), 7);
            assert!(lease.payload().expose_secret() == fixture("claude").2.as_bytes());
        }
    }
}

/// A failed login exchange reaches its route as its own cause: a refused
/// grant, a dropped connection, a grant without the inference scope or a
/// signing-key set without a usable key.
#[cfg(all(
    feature = "openai-native-auth",
    feature = "xai-native-auth",
    feature = "anthropic-native-auth"
))]
#[tokio::test]
async fn a_failed_login_exchange_reports_its_own_cause() {
    use crate::routes::{
        claude_oauth::ClaudeNativeAuthError, codex_oauth::NativeCodexAuthError,
        supergrok_oauth::XaiNativeAuthError,
    };
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    let signed = |alg: &str| {
        let id_token = format!(
            "{}.{}.{}",
            b64.encode(format!(r#"{{"alg":"{alg}","kid":"test","typ":"JWT"}}"#)),
            b64.encode(br#"{"sub":"subject"}"#),
            b64.encode(b"unsigned")
        );
        format!(
            r#"{{"access_token":"second","refresh_token":"lineage","id_token":"{id_token}","expires_in":3600}}"#
        )
    };
    let (grok_grant, codex_grant) = (signed("ES256"), signed("RS256"));
    let refused = ("400 Bad Request", r#"{"error":"invalid_grant"}"#);
    let narrow = (
        "200 OK",
        r#"{"access_token":"second","refresh_token":"lineage","expires_in":3600,"scope":"user:profile"}"#,
    );
    let no_keys = (
        "GET /.well-known/jwks.json ",
        Some(("200 OK", r#"{"keys":[]}"#)),
    );
    for (kind, exchanges, expected) in [
        (
            "codex",
            vec![(token_path("codex"), Some(refused))],
            "native Codex login token endpoint rejected the exchange",
        ),
        (
            "codex",
            vec![(token_path("codex"), None)],
            "native Codex login token transport failed",
        ),
        (
            "codex",
            vec![
                (token_path("codex"), Some(("200 OK", codex_grant.as_str()))),
                (
                    "GET /.well-known/jwks.json ",
                    Some((
                        "200 OK",
                        r#"{"keys":[{"kid":"test","alg":"ES256","use":"sig"}]}"#,
                    )),
                ),
            ],
            "signing keys no longer offer the pinned algorithm; this build's Codex contract is out of date; install a newer build",
        ),
        (
            "grok",
            vec![(token_path("grok"), Some(refused))],
            "the xAI login token exchange failed",
        ),
        (
            "grok",
            vec![
                (token_path("grok"), Some(("200 OK", grok_grant.as_str()))),
                no_keys,
            ],
            "the xAI login signing-key verification failed",
        ),
        (
            "claude",
            vec![(token_path("claude"), Some(refused))],
            "the OAuth provider refused the grant: invalid_grant",
        ),
        (
            "claude",
            vec![(token_path("claude"), Some(narrow))],
            "granted OAuth scopes lack a required scope; this build's subscription contract is out of date; install a newer build",
        ),
    ] {
        let dir = seed(kind);
        let (core, _, endpoint) = local(dir.path(), kind).await;
        let core = Arc::new(core);
        let login = if kind == "grok" {
            let pins = grok::Grok.endpoints();
            let discovery = serde_json::json!({
                "issuer": grok::ISSUER, "authorization_endpoint": pins.authorize,
                "token_endpoint": pins.token, "device_authorization_endpoint": pins.device,
                "revocation_endpoint": pins.revoke, "userinfo_endpoint": pins.userinfo,
                "jwks_uri": pins.jwks,
            })
            .to_string();
            let (login, ()) = tokio::join!(
                core.begin_login(),
                serve(
                    &endpoint,
                    "GET /.well-known/openid-configuration ",
                    &discovery
                )
            );
            login.unwrap()
        } else {
            core.begin_login().await.unwrap()
        };
        let authorization = pkce::Authorization {
            kind: provider(kind).unwrap().kind(),
            code: "synthetic-code".into(),
            verifier: "synthetic-verifier".into(),
            redirect: "https://example.invalid/callback".into(),
            state: (kind == "claude").then(|| "synthetic-state".into()),
            nonce: (kind == "grok").then(|| "synthetic-nonce".into()),
            deadline: std::time::Instant::now() + Duration::from_secs(60),
        };
        let peer = async {
            for (path, answer) in exchanges {
                if let Some((status, body)) = answer {
                    reply(&endpoint, path, status, body).await;
                } else {
                    let (socket, _) = endpoint.listener.accept().await.unwrap();
                    let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
                    read_request(&mut tls).await.unwrap();
                }
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                login.complete(authorization, crate::auth::LoginReplacement::AnyAccount),
                peer
            )
        })
        .await
        .unwrap();
        let error = result.unwrap_err();
        let shown = match kind {
            "codex" => NativeCodexAuthError::from(error).to_string(),
            "grok" => XaiNativeAuthError::from(error).to_string(),
            _ => ClaudeNativeAuthError::from(error).to_string(),
        };
        assert_eq!(shown, expected, "{kind}");
    }
}

/// Discovery that moved an endpoint asks for a newer build instead of
/// reporting an account or network failure.
#[cfg(feature = "xai-native-auth")]
#[tokio::test]
async fn grok_discovery_drift_asks_for_a_newer_build() {
    let pins = grok::Grok.endpoints();
    let mut discovery = serde_json::json!({
        "issuer": grok::ISSUER, "authorization_endpoint": pins.authorize,
        "token_endpoint": "https://auth.x.ai/oauth2/moved",
        "device_authorization_endpoint": pins.device, "revocation_endpoint": pins.revoke,
        "userinfo_endpoint": pins.userinfo, "jwks_uri": pins.jwks,
    });
    for field in ["token_endpoint", "scopes_supported"] {
        if field == "scopes_supported" {
            discovery["token_endpoint"] = pins.token.into();
            discovery["scopes_supported"] = serde_json::json!(["openid"]);
        }
        let dir = seed("grok");
        let (core, _, endpoint) = local(dir.path(), "grok").await;
        let core = Arc::new(core);
        let body = discovery.to_string();
        let (login, ()) = tokio::join!(
            core.begin_login(),
            serve(&endpoint, "GET /.well-known/openid-configuration ", &body)
        );
        let shown = crate::routes::supergrok_oauth::XaiNativeAuthError::from(login.err().unwrap())
            .to_string();
        assert_eq!(
            shown,
            format!(
                "OIDC metadata field {field} disagrees with the compiled pin; this build's Grok contract is out of date; install a newer build"
            )
        );
    }
}

#[tokio::test]
async fn codex_rotation_survives_a_later_token_parse_error() {
    for (case, body) in [
        ("invalid id", r#"{"refresh_token":"rotated","id_token":""}"#),
        (
            "expired access",
            r#"{"access_token":"e30.eyJleHAiOjF9.sig","refresh_token":"rotated"}"#,
        ),
    ] {
        let dir = seed("codex");
        let (core, slot, endpoint) = local(dir.path(), "codex").await;
        let (result, _) = refresh_once(
            &core,
            &slot,
            &endpoint,
            "codex",
            Answer::Status("200 OK", body),
            None,
        )
        .await;
        assert!(matches!(result, Err(CustodyError::Unavailable)));
        assert_unknown(&core, &slot, dir.path(), &endpoint, "codex", case).await;
    }
}

/// Signing-key drift is not an account change, but a rotated grant can no
/// longer be replayed even if the provider kept the old access token.
#[tokio::test]
async fn codex_jwks_drift_quarantines_only_rotated_grants() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD as b64};
    let id_token = format!(
        "{}.{}.{}",
        b64.encode(br#"{"alg":"RS256","kid":"test","typ":"JWT"}"#),
        b64.encode(br#"{"sub":"subject"}"#),
        b64.encode(b"unsigned")
    );
    for (access, refresh) in [(true, true), (false, true), (true, false)] {
        let mut body = serde_json::json!({"id_token":id_token,"expires_in":3600});
        if access {
            body["access_token"] = "second".into();
        }
        if refresh {
            body["refresh_token"] = "rotated".into();
        }
        let dir = seed("codex");
        let (core, slot, endpoint) = local(dir.path(), "codex").await;
        let (refreshed, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(core.refresh(&slot, RefreshRequest::Operator), async {
                serve(&endpoint, token_path("codex"), &body.to_string()).await;
                serve(
                    &endpoint,
                    "GET /.well-known/jwks.json ",
                    r#"{"keys":[{"kid":"test","alg":"ES256","use":"sig"}]}"#,
                )
                .await;
            })
        })
        .await
        .unwrap();
        assert!(matches!(refreshed, Err(CustodyError::Unavailable)));
        if refresh {
            assert_unknown(&core, &slot, dir.path(), &endpoint, "codex", "jwks").await;
        } else {
            let facts = core.facts(&slot).await.unwrap();
            assert_eq!(facts.status, CustodyStatus::Ready);
            assert_eq!(facts.generation.unwrap().get(), 9);
        }
    }
}

/// Codex neither offers nor accepts ultra: the admitted row's effort ladder,
/// which the route checks every requested effort against, omits it.
#[tokio::test]
async fn codex_rows_never_offer_ultra() {
    let body = r#"{"models":[{"slug":"example","visibility":"list","shell_type":"local","supported_reasoning_levels":[{"effort":"high"},{"effort":"ultra"}],"default_reasoning_level":"ultra","context_window":100001,"priority":1}]}"#;
    let dir = seed("codex");
    let (core, slot, _) = local(dir.path(), "codex").await;
    let facts = core.facts(&slot).await.unwrap();
    let catalog = catalog::Catalog::decode(body.as_bytes(), &facts, 100).unwrap();
    let row = catalog.admit("example", 100).unwrap().row().clone();
    assert_eq!(row.reasoning, ["high"]);
    assert_eq!(row.default_reasoning, None);
}

/// Only a callback port already in use means another login holds it; any
/// other failure to listen reports itself.
#[tokio::test]
async fn only_a_port_in_use_reads_as_a_busy_login() {
    let dir = seed("codex");
    let (core, _, _) = local(dir.path(), "codex").await;
    let core = Arc::new(core);
    let held = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = held.local_addr().unwrap().port();
    let busy = core.begin_login().await.unwrap().bind(&[port]).await;
    assert!(matches!(busy, Err(OAuthError::PortInUse)));
    let unavailable = core.begin_login().await.unwrap().bind(&[]).await;
    assert!(matches!(unavailable, Err(OAuthError::Transport)));
}

/// How the token endpoint answers one scripted refresh.
#[derive(Clone, Copy)]
enum Answer {
    Status(&'static str, &'static str),
    /// Reads the request, then closes the connection without a response.
    Drop,
}

/// Runs one Operator refresh against `answer`, then serves the Codex
/// `userinfo` subject when given, and returns the token request body.
async fn refresh_once(
    core: &OAuthCore,
    slot: &CustodySlot,
    endpoint: &TestEndpoint,
    kind: &str,
    answer: Answer,
    userinfo: Option<&str>,
) -> (
    Result<crate::auth::custody::AccountFacts, CustodyError>,
    String,
) {
    let peer = async {
        let (socket, _) = endpoint.listener.accept().await.unwrap();
        let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
        let request = read_request(&mut tls).await.unwrap();
        assert!(request.starts_with(token_path(kind).as_bytes()), "{kind}");
        if let Answer::Status(status, body) = answer {
            let response = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            tls.write_all(response.as_bytes()).await.unwrap();
            tls.shutdown().await.unwrap();
        }
        if let Some(body) = userinfo {
            serve(endpoint, "GET /api/accounts/oauth/userinfo ", body).await;
        }
        String::from_utf8(request).unwrap()
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(core.refresh(slot, RefreshRequest::Operator), peer)
    })
    .await
    .unwrap()
}

/// The stored refresh token as the token request carries it.
fn sends_stored_token(request: &str) -> bool {
    request.contains(r#""refresh_token":"initial""#)
}

/// Claude and Codex share Grok's retry rule: a refresh that may have reached
/// the provider but failed retryably returns the stored login to Ready, and
/// the next refresh is a new claim that sends the same stored refresh token.
#[tokio::test]
async fn a_retryable_claude_or_codex_refresh_restores_ready_and_retries() {
    let answers = [
        Answer::Drop,
        Answer::Status("408 Request Timeout", r#"{"error":"timeout"}"#),
        Answer::Status("429 Too Many Requests", r#"{"error":"rate_limited"}"#),
        Answer::Status("500 Internal Server Error", r#"{"error":"server"}"#),
        Answer::Status("503 Service Unavailable", r#"{"error":"unavailable"}"#),
        Answer::Status("200 OK", "{}"),
    ];
    for kind in ["claude", "codex"] {
        for (case, answer) in answers.into_iter().enumerate() {
            let dir = seed(kind);
            let (core, slot, endpoint) = local(dir.path(), kind).await;
            let (failed, first) = refresh_once(&core, &slot, &endpoint, kind, answer, None).await;
            assert!(failed.is_err(), "{kind} {case}");
            assert!(sends_stored_token(&first), "{kind} {case}");
            // The claim took generation 8; Ready returns at 9 with the
            // stored login unchanged.
            let facts = core.facts(&slot).await.unwrap();
            assert_eq!(facts.status, CustodyStatus::Ready, "{kind} {case}");
            assert_eq!(facts.generation.unwrap().get(), 9, "{kind} {case}");
            let lease = store(dir.path(), kind).try_current_ready().unwrap();
            assert!(lease.payload().expose_secret() == fixture(kind).2.as_bytes());
            drop(lease);
            let (renewed, retried) = refresh_once(
                &core,
                &slot,
                &endpoint,
                kind,
                Answer::Status("200 OK", ROTATED),
                (kind == "codex").then_some(r#"{"sub":"subject"}"#),
            )
            .await;
            assert!(sends_stored_token(&retried), "{kind} {case}");
            let renewed = renewed.unwrap();
            assert_eq!(renewed.status, CustodyStatus::Ready, "{kind} {case}");
            assert_eq!(renewed.generation.unwrap().get(), 11, "{kind} {case}");
        }
    }
}

/// Asserts the login is durably Unknown at the claimed generation, that a
/// request needs a new login and that nothing reclaims it to resend.
async fn assert_unknown(
    core: &OAuthCore,
    slot: &CustodySlot,
    dir: &Path,
    endpoint: &TestEndpoint,
    kind: &str,
    case: &str,
) {
    let facts = core.facts(slot).await.unwrap();
    assert_eq!(facts.status, CustodyStatus::Quarantined, "{kind} {case}");
    assert_eq!(facts.generation.unwrap().get(), 8, "{kind} {case}");
    assert_eq!(
        store(dir, kind).status().unwrap(),
        Some(CredentialStatus::RefreshOutcomeUnknown),
        "{kind} {case}"
    );
    assert!(facts.expected_fence().is_none(), "{kind} {case}");
    let again = core.refresh(slot, RefreshRequest::Operator).await.unwrap();
    assert_eq!(again.status, CustodyStatus::Quarantined, "{kind} {case}");
    assert!(
        tokio::time::timeout(Duration::from_millis(50), endpoint.listener.accept())
            .await
            .is_err(),
        "{kind} {case} replayed the refresh"
    );
}

#[tokio::test]
async fn codex_retries_only_userinfo_after_rotation_and_never_replays_the_old_grant() {
    const GET: &str = "GET /api/accounts/oauth/userinfo ";
    for recover in [true, false] {
        let dir = seed("codex");
        let (core, slot, endpoint) = local(dir.path(), "codex").await;
        let peer = async {
            serve(&endpoint, token_path("codex"), ROTATED).await;
            for attempt in 0..3 {
                if recover && attempt == 2 {
                    serve(&endpoint, GET, r#"{"sub":"subject"}"#).await;
                    break;
                }
                let (socket, _) = endpoint.listener.accept().await.unwrap();
                let mut tls = endpoint.acceptor.accept(socket).await.unwrap();
                assert!(
                    read_request(&mut tls)
                        .await
                        .unwrap()
                        .starts_with(GET.as_bytes())
                );
                if attempt != 0 {
                    tls.write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await.unwrap();
                    tls.shutdown().await.unwrap();
                }
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(core.refresh(&slot, RefreshRequest::Operator), peer)
        })
        .await
        .unwrap();
        if recover {
            assert_eq!(result.unwrap().status, CustodyStatus::Ready);
            let lease = store(dir.path(), "codex").try_current_ready().unwrap();
            let payload: serde_json::Value =
                serde_json::from_slice(lease.payload().expose_secret()).unwrap();
            assert_eq!(payload["refresh_token"], "rotated");
            assert_eq!(payload["access_token"], "second");
        } else {
            assert!(matches!(result, Err(CustodyError::Unavailable)));
            assert_unknown(&core, &slot, dir.path(), &endpoint, "codex", "userinfo").await;
        }
    }
}

/// A refused grant, any other 4xx and an account change leave Claude and
/// Codex durably Unknown: the next use needs a login and nothing is replayed.
#[tokio::test]
async fn a_refused_claude_or_codex_refresh_stays_unknown() {
    const OTHER: &str = r#"{"access_token":"second","refresh_token":"rotated","expires_in":3600,"scope":"user:inference","account":{"uuid":"fedcb321-4321-1234-2359-654321fedcba"}}"#;
    let refusals = [
        (
            "invalid_grant",
            "400 Bad Request",
            r#"{"error":"invalid_grant"}"#,
        ),
        ("401", "401 Unauthorized", r#"{"error":"unauthorized"}"#),
        ("403", "403 Forbidden", "{}"),
        ("404", "404 Not Found", "{}"),
    ];
    for kind in ["claude", "codex"] {
        for (case, status, body) in refusals {
            let dir = seed(kind);
            let (core, slot, endpoint) = local(dir.path(), kind).await;
            let (failed, _) = refresh_once(
                &core,
                &slot,
                &endpoint,
                kind,
                Answer::Status(status, body),
                None,
            )
            .await;
            assert!(failed.is_err(), "{kind} {case}");
            assert_unknown(&core, &slot, dir.path(), &endpoint, kind, case).await;
        }
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let (changed, _) = refresh_once(
            &core,
            &slot,
            &endpoint,
            kind,
            Answer::Status("200 OK", if kind == "claude" { OTHER } else { ROTATED }),
            (kind == "codex").then_some(r#"{"sub":"other"}"#),
        )
        .await;
        assert!(
            matches!(changed, Err(CustodyError::AccountChanged)),
            "{kind}"
        );
        assert_unknown(&core, &slot, dir.path(), &endpoint, kind, "account change").await;
    }
}

/// A Claude or Codex refresh dropped after its request may have reached the
/// provider leaves the login Unknown instead of restoring Ready.
#[tokio::test]
async fn a_cancelled_claude_or_codex_refresh_does_not_restore_ready() {
    for kind in ["claude", "codex"] {
        let dir = seed(kind);
        let (core, slot, endpoint) = local(dir.path(), kind).await;
        let (received, sent) = tokio::sync::oneshot::channel();
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let listener = endpoint.listener;
        let acceptor = endpoint.acceptor.clone();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut tls = acceptor.accept(socket).await.unwrap();
            read_request(&mut tls).await.unwrap();
            received.send(()).unwrap();
            let _ = released.await;
            listener
        });
        tokio::select! {
            _ = core.refresh(&slot, RefreshRequest::Operator) => panic!("{kind} refresh answered"),
            sent = sent => sent.unwrap(),
        }
        release.send(()).unwrap();
        let listener = peer.await.unwrap();
        let endpoint = TestEndpoint {
            listener,
            ..endpoint
        };
        assert_unknown(&core, &slot, dir.path(), &endpoint, kind, "cancelled").await;
    }
}
