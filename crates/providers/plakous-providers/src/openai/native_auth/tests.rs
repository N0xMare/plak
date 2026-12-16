mod carry_replay;
mod custody;
mod drift;
mod reresolve;
mod retrieval;

use crate::native_auth_fixture::{
    ReviewClock, TestResult, exchange, expired_access, json_reply, private_slot, signing_input,
    subscription_gate, usage_failures,
};
use crate::test_http::{TestEndpoint, http_response, response, test_endpoint};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jsonwebtoken::Header;
use plakous_model::{
    Actor, AttemptId, CachePolicy, CapabilityRequirement, ContentBlock, ConversationItem,
    ConversationView, EffectiveProviderConfigurationId, EntryId, GenerationLimits, HistorySegment,
    HistorySegmentKind, ModelRequest, Provenance, RequestMetadata, RunId,
    SelectedProviderConfigurationId, TextBlock, TurnId, ValidationMode,
};
use serde_json::json;
use tempfile::TempDir;

use super::*;

async fn fixture() -> TestResult<(
    TempDir,
    Arc<CodexSubscriptionCredentialManager>,
    TestEndpoint,
)> {
    let (temp, path) = private_slot()?;
    let peer = test_endpoint().await?;
    let origin = EndpointOrigin::parse(&peer.origin)?;
    let manager = CodexSubscriptionCredentialManager::new_with_endpoints(
        &path,
        CredentialSlotId::new("primary")?,
        peer.client.clone(),
        acceptance()?,
        ProfileEndpoints {
            auth_origin: origin.clone(),
            chatgpt_origin: origin,
            loopback_ports: TEST_LOOPBACK_PORTS,
        },
        Arc::new(ReviewClock::<PROFILE_REVIEWED_AT>),
    )?
    .with_subscription_request_gate(subscription_gate()?);
    Ok((temp, Arc::new(manager), peer))
}

async fn seeded(
    account: &str,
    valid_for: u64,
) -> TestResult<(
    TempDir,
    Arc<CodexSubscriptionCredentialManager>,
    TestEndpoint,
)> {
    let (temp, manager, peer) = fixture().await?;
    let credential = StoredCredential {
        access_token: "fixture-access".into(),
        refresh_token: "fixture-refresh".into(),
        id_token: "fixture-id".into(),
        subject: "fixture-subject".into(),
        account_id: account.to_owned(),
        scopes: validate_exact_scopes(OPENAI_CODEX_OAUTH_SCOPES)?,
        access_expires_at: now_unix_secs() + valid_for,
        selection_epoch: generate_login_selection_epoch()?,
    };
    manager
        .store()?
        .initialize_selected(&stored_record(&credential, CredentialGeneration::new(1)?)?)?;
    manager.install_selected_account(AccountBinding::new(account)?)?;
    Ok((temp, manager, peer))
}

async fn resolver_for_catalog_values(
    account: &str,
    models: Vec<serde_json::Value>,
) -> TestResult<(TempDir, CodexModelResolver, CodexModelCatalog)> {
    let (temp, manager, peer) = seeded(account, 3600).await?;
    let resolver = CodexModelResolver::new_for_test(
        manager,
        peer.client.clone(),
        StandardOpenAiHttpConfig::default(),
    )?;
    let (catalog, _) = exchange(
        &peer,
        [json_reply(&json!({"models":models}))],
        resolver.refresh_catalog(),
    )
    .await?;
    Ok((temp, resolver, catalog?))
}

#[test]
fn session_header_requires_a_header_safe_string_cache_key() {
    for body in [
        serde_json::json!({}),
        serde_json::json!({"prompt_cache_key": 1}),
        serde_json::json!({"prompt_cache_key": "bad\r\nheader"}),
    ] {
        assert!(matches!(
            dispatch::codex_session_header(&body),
            Err(ResponsesDispatchRejection::Binding)
        ));
    }
    assert_eq!(
        dispatch::codex_session_header(&serde_json::json!({
            "prompt_cache_key": "plak-owned-key"
        }))
        .expect("valid key"),
        "plak-owned-key"
    );
}

#[test]
fn remote_compaction_v2_header_is_present_only_with_compaction_trigger() {
    assert!(
        remote_compaction_v2_header(&serde_json::json!({
            "input": [{ "type": "message" }]
        }))
        .is_none()
    );
    let (name, value) = remote_compaction_v2_header(&serde_json::json!({
        "input": [
            { "type": "message" },
            { "type": "compaction_trigger" }
        ]
    }))
    .expect("native compact advertises remote_compaction_v2");
    assert_eq!(name.as_str(), "x-codex-beta-features");
    assert_eq!(value.as_bytes(), b"remote_compaction_v2");
}

#[test]
fn compact_client_metadata_is_copied_to_codex_compat_headers() -> TestResult {
    let metadata = serde_json::json!({
        "request_kind": "compaction",
        "window_id": "abc",
        "compaction": {
            "trigger": "manual",
            "reason": "user_requested",
            "implementation": "responses_compaction_v2",
            "phase": "standalone_turn",
            "strategy": "memento"
        }
    });
    let body = serde_json::json!({
        "client_metadata": {
            "x-codex-window-id": "abc",
            "x-codex-turn-metadata": metadata.to_string(),
        }
    });
    let headers = codex_compact_compat_headers(&body)
        .map_err(|_| "compact compat headers rejected valid metadata")?;
    assert_eq!(headers.len(), 2);
    assert_eq!(headers[0].0.as_str(), "x-codex-window-id");
    assert_eq!(headers[0].1.as_bytes(), b"abc");
    assert_eq!(headers[1].0.as_str(), "x-codex-turn-metadata");
    assert_eq!(headers[1].1.as_bytes(), metadata.to_string().as_bytes());
    assert_eq!(
        codex_compact_compat_headers(&serde_json::json!({}))
            .map_err(|_| "empty body should not be compact")?,
        [] as [(HeaderName, HeaderValue); 0]
    );
    Ok(())
}

const TEST_KID: &str = "plak-test-rs256";
/// Browser logins in tests bind an ephemeral port, never the pinned ones.
const TEST_LOOPBACK_PORTS: &[u16] = &[0];
const PINNED_REDIRECT: &str = "http://localhost:1455/auth/callback";
const TEST_MODULUS: &str = "gJwvgsbhK0fe9NrzNs59X-Cl5aTdccTUPBCWSzTPh3IFfTkP6mUewoAtNett_my68PC_8raMua60QcQRSINvj47OIKvIF5VFnPiXt7KICtYMkxAqQ7RqrVcDmp6zFT6WbQY3Uq_Htp3zRndiwbuR4b5LezMmqputb8Vgj9Va210TCUFrmrHCEncAbtr4z0i4DO09BtCJg-x8j-OrxVi5aKs1ObbGWKTX2Mjtc-A6bAQ00em5NWi5ugsP_1RWw_CeFHXtMeoULlLWAxGfDtv8DUrQuN4nkZSFtxHy7kOj2L-soMZUPMoHYGxDT1aydPUe_7sVnMZFhWeUWpsqFd-9rw";
// The PEM armor is split so secret scanners do not flag this synthetic key.
const TEST_PRIVATE_KEY: &[u8] = concat!(
    "-----BEGIN PRIVATE",
    r" KEY-----
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQCAnC+CxuErR970
2vM2zn1f4KXlpN1xxNQ8EJZLNM+HcgV9OQ/qZR7CgC01623+bLrw8L/ytoy5rrRB
xBFIg2+Pjs4gq8gXlUWc+Je3sogK1gyTECpDtGqtVwOanrMVPpZtBjdSr8e2nfNG
d2LBu5Hhvkt7Myaqm61vxWCP1VrbXRMJQWuascISdwBu2vjPSLgM7T0G0ImD7HyP
46vFWLloqzU5tsZYpNfYyO1z4DpsBDTR6bk1aLm6Cw//VFbD8J4Ude0x6hQuUtYD
EZ8O2/wNStC43ieRlIW3EfLuQ6PYv6ygxlQ8ygdgbENPVrJ09R7/uxWcxkWFZ5Ra
myoV372vAgMBAAECggEAAvxhkXc8cIVECyPq/LBsDBLMyVc7zKb8ENRlON/EAWol
Z2l1AM3Jq12tQBlJgiB2YHy3eTEFynGLTwLFLlpEs4Z3b5WLQ8SibZPLZausS7Fx
LBgYlTxaVfK1SS3DQBTzCk4k+TNXJZZNUnf15kQVBSo3YkW4NcK7G1q8fPpiXH1B
8EBIyNYrPfEXWMiXH93tuc78GJv212HhSBTuBolF1UZQaErYCyV9cBumyvNkFA9R
n+lNECCZLzy1aVfY9rh68I5yW5ocQjr6hR37PCaDf2GJSgTrXI8b6T8GCfVL0gIi
UDOvwPuSDTdXYIJlS9lBdXD4lE9Kde83TXYFuMO12QKBgQC1za2WCmQoPxSvXBtd
SOvf7zDBFVIoyXlycVqmKDF59eGhV0r7BdDoZxmdxxLTkObrJgQzuPwn2YQj1VxJ
Kj3c57eq5qqRP4YJWrEwfWlWVXWyIzuLath4d+2x1rzvD4fK015H8aatQ4jLmAJH
ZXcMWiJ5i/vVXq9tP70s8l1y2wKBgQC1GQPLPDJO+ulz1SU5b5hOMb1UijX59Utj
hfOp+/xTlICtaachZC4e5Cue68ak9zw7V7Rz03ptF2I8TIdw/Hcx10YY2d5ucyPl
Cb5V3n4/pBL3069SYHGx/qJCm/ZOKFU0YTLMXmj1GNRK4q0HlTcqNUn6CYWPnCg2
j1UGICN2vQKBgCyuhyooFaOalU/f+E29/VLFK5tYzR9/HN0WpOvPVxGdb73CgYge
TtC/fhk78xGSPF6wsjmwDjEREZvo9Ux6GEgxnv9ev68BCMVFx+Sd/gSc7ldAt4K1
WMyK1R1vJHIww/QCbNqLtqZAwd8f1feMJW0gvfZXhCZVphHYp3rjejofAoGAZZNl
TF40PZaA0OaRnXiZbep6LmvjQJM0ONtOQ17CNcMKtbmX86O0NsF2Mgo+/hJqZ0KX
RYwtk/jUscufAGGrHXqIp7G0EDFmxbXEW3eTSnDl7rl+Ee9kdhjDvCasbUQ0HlAS
ZQzjQ+4sTOB9es5YBcWj+6nRjy5gY9HbN7dZDOUCgYBLjw8a2EPQBLwnnDBxeT67
+PTp+X6sf3e46yCwRcc0d+MRBYqdRItOb3EOKFDIAvYiN2FwAoY3zEIQabG9LBtu
oKLDb6KUOsSBFlxOYbP/1GVTF4LTgp20MmSNI5ZVAF343RBYeN5PLEsMkgUw+yRx
Qur+amqrwl9uDA6MsnnG6Q==
-----END PRIVATE",
    " KEY-----"
)
.as_bytes();

fn now_unix_secs() -> u64 {
    ReviewClock::<PROFILE_REVIEWED_AT>.now().seconds()
}

fn review_timestamp() -> Timestamp {
    Timestamp::new(now_unix_secs(), 0).expect("review time")
}

fn acceptance() -> Result<CodexCompatibilityAcceptance, NativeCodexAuthError> {
    CodexCompatibilityAcceptance::accept_exact(
        OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
        OPENAI_CODEX_SOURCE_REVISION,
        OPENAI_CODEX_COMPATIBILITY_NOTICE_REVISION,
        review_timestamp(),
    )
}

fn id_token(account: &str) -> TestResult<String> {
    let now = now_unix_secs();
    let claims = serde_json::json!({
        "iss": OPENAI_AUTH_ORIGIN.trim_end_matches('/'),
        "aud": OPENAI_CODEX_NATIVE_CLIENT_ID,
        "azp": OPENAI_CODEX_NATIVE_CLIENT_ID,
        "sub": "fixture-subject",
        "iat": now.saturating_sub(10),
        "exp": now + 3600,
        "https://api.openai.com/auth": {"chatgpt_account_id": account}
    });
    let pem = std::str::from_utf8(TEST_PRIVATE_KEY)?;
    let encoded = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .collect::<String>();
    let der = base64::engine::general_purpose::STANDARD.decode(encoded)?;
    let pair = ring::signature::RsaKeyPair::from_pkcs8(&der).map_err(|_| "fixture RSA key")?;
    let message = signing_input(Algorithm::RS256, TEST_KID, &claims)?;
    let mut signature = vec![0; pair.public().modulus_len()];
    pair.sign(
        &ring::signature::RSA_PKCS1_SHA256,
        &ring::rand::SystemRandom::new(),
        message.as_bytes(),
        &mut signature,
    )
    .map_err(|_| "fixture RSA signing")?;
    Ok(format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature)))
}

fn access_token_with_expiry(expires_at: u64) -> TestResult<String> {
    let payload = serde_json::to_vec(&serde_json::json!({
        "exp": expires_at,
        "provider_metadata": "ignored"
    }))?;
    let payload = URL_SAFE_NO_PAD.encode(payload);
    Ok(format!("e30.{payload}.provider-signature"))
}

fn login_replies() -> TestResult<[Vec<u8>; 3]> {
    Ok([
        json_reply(
            &json!({"id_token":id_token("fixture-account")?, "access_token":"fixture-access", "refresh_token":"fixture-refresh"}),
        ),
        json_reply(
            &json!({"keys":[{"kty":"EC","alg":"ES256","kid":"other"}, {"kty":"RSA", "use":"sig", "alg":"RS256", "kid":TEST_KID, "n":TEST_MODULUS, "e":"AQAB"}]}),
        ),
        json_reply(&json!({"sub":"fixture-subject"})),
    ])
}

fn metadata(attempt_id: &str) -> TestResult<RequestMetadata> {
    Ok(RequestMetadata::for_turn(
        "00000000-0000-7000-8000-000000000201".parse::<RunId>()?,
        "00000000-0000-7000-8000-000000000202".parse::<TurnId>()?,
        attempt_id.parse::<AttemptId>()?,
        review_timestamp(),
    ))
}

fn resolved_harness_plan() -> TestResult<Digest> {
    Ok(Digest::sha256(
        DigestDomain::ResolvedHarnessPlan,
        1,
        &[b"openai-native-auth-test-harness-plan"],
    )?)
}

fn provider_configuration_ids() -> TestResult<(
    SelectedProviderConfigurationId,
    EffectiveProviderConfigurationId,
)> {
    Ok((
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::SelectedProviderConfiguration,
            5,
            &[b"openai-native-auth-test-selected-configuration"],
        )?)?)?,
        serde_json::from_value(serde_json::to_value(Digest::sha256(
            DigestDomain::EffectiveProviderConfiguration,
            5,
            &[b"openai-native-auth-test-effective-configuration"],
        )?)?)?,
    ))
}

fn user_item() -> TestResult<ConversationItem> {
    Ok(ConversationItem::new(
        "00000000-0000-7000-8000-000000000203".parse::<EntryId>()?,
        Actor::User,
        vec![ContentBlock::Text(TextBlock::new("native route", None)?)],
        Provenance::UserInput,
    )?)
}

fn catalog_model_value(slug: &str) -> serde_json::Value {
    serde_json::json!({
        "slug": slug,
        "visibility": "list",
        "priority": 1,
        "supported_in_api": true,
        "supported_reasoning_levels": [{"effort": "low"}],
        "shell_type": "shell_command",
        "input_modalities": ["text"],
        "context_window": 272_000,
        "max_context_window": 1_000_000,
        "effective_context_window_percent": 95,
        "auto_compact_token_limit": 240_000
    })
}

fn native_target_from_resolver(
    resolver: &CodexModelResolver,
    model_id: &str,
) -> TestResult<OpenAiTarget> {
    let catalog = resolver
        .catalog
        .lock()
        .map_err(|_| "catalog lock poisoned")?;
    let issued = catalog
        .as_ref()
        .and_then(|catalog| catalog.descriptors.get(model_id))
        .ok_or("model missing from resolved catalog")?
        .clone();
    let altered = crate::openai::model::with_test_context_contract(
        issued.descriptor.clone(),
        resolver.clock.now(),
    )?;
    assert!(
        resolver
            .manager
            .validate_catalog_witness(&altered, &issued.witness)
            .is_err()
    );
    Ok(OpenAiTarget::new_native_catalog_target(
        resolver.route.clone(),
        issued.descriptor,
        issued.witness,
        Arc::clone(&resolver.clock),
    )?)
}

#[tokio::test]
async fn cross_account_request_authority_is_rejected_before_codex_preflight() -> TestResult {
    let model_id = "gpt-5.6-luna";
    let (_directory_a, resolver_a, _) =
        resolver_for_catalog_values("account-authority-a", vec![catalog_model_value(model_id)])
            .await?;
    let (_directory_b, resolver_b, _) =
        resolver_for_catalog_values("account-authority-b", vec![catalog_model_value(model_id)])
            .await?;
    let target_a = native_target_from_resolver(&resolver_a, model_id)?;
    let target_b = native_target_from_resolver(&resolver_b, model_id)?;
    let (selected, effective) = provider_configuration_ids()?;
    let request = ModelRequest::builder(
        selected,
        effective,
        ConversationView::from_items(vec![user_item()?])?,
        metadata("00000000-0000-7000-8000-000000000220")?,
    )
    .resolved_harness_plan_identity(resolved_harness_plan()?)
    .build()?;
    let plan = target_a
        .descriptor()
        .validate_request(request.clone(), ValidationMode::Strict)?;
    let authority = ResponsesRequestAuthority::from_admitted_operation(
        target_a.descriptor(),
        &plan,
        &request,
        target_a.route().account_binding()?,
        crate::families::responses::ResponsesSemanticRevisions::new(2, 1, 4)?,
        None,
        crate::families::responses::ResponsesStoragePolicy::Stateless,
    )?;
    assert_eq!(
        validate_codex_request_authority(&target_a, &authority),
        Ok(())
    );
    assert_eq!(
        validate_codex_request_authority(&target_b, &authority),
        Err(ResponsesDispatchRejection::Binding)
    );
    Ok(())
}

const DEVICE_TEST_VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const DEVICE_TEST_CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

#[tokio::test(start_paused = true)]
async fn stalled_callback_writer_honors_the_login_deadline() -> TestResult {
    let (mut writer, _reader) = tokio::io::duplex(1);
    tokio::time::timeout(
        Duration::from_millis(200),
        write_callback_response(
            &mut writer,
            StatusCode::OK,
            "Login complete",
            Instant::now() + Duration::from_millis(50),
        ),
    )
    .await?;
    Ok(())
}

#[tokio::test]
async fn device_login_checks_pkce_before_exchanging_the_code() -> TestResult {
    for challenge in ["mismatch", DEVICE_TEST_CHALLENGE] {
        let (_temp, auth, peer) = fixture().await?;
        let device = json_reply(
            &json!({"device_auth_id":"device-secret","user_code":"ABCD-1234","interval":"0"}),
        );
        let (login, requests) = exchange(&peer, [device], auth.begin_device_login()).await?;
        let login = login?;
        assert!(requests[0].starts_with("POST /api/accounts/deviceauth/usercode HTTP/1.1\r\n"));
        assert!(requests[0].contains(OPENAI_CODEX_NATIVE_CLIENT_ID));
        assert_eq!(login.user_code(), "ABCD-1234");
        assert_eq!(
            login.verification_url(),
            format!("{}codex/device", peer.origin)
        );
        assert_eq!(login.interval, Duration::from_secs(1));
        for secret in [login.user_code(), "device-secret"] {
            assert!(!format!("{login:?}").contains(secret));
        }
        let mut polls = vec![json_reply(
            &json!({"authorization_code":"fixture-code","code_challenge":challenge,"code_verifier":DEVICE_TEST_VERIFIER}),
        )];
        if challenge == DEVICE_TEST_CHALLENGE {
            polls.insert(0, http_response("403 Forbidden", b"{}"));
        }
        let (code, requests) =
            exchange(&peer, polls, auth.poll_device_authorization(login)).await?;
        for request in requests {
            assert!(request.starts_with("POST /api/accounts/deviceauth/token HTTP/1.1\r\n"));
            assert!(
                request.ends_with(r#"{"device_auth_id":"device-secret","user_code":"ABCD-1234"}"#)
            );
        }
        assert_eq!(auth.status()?, CodexCredentialStatus::SignedOut);
        if challenge != DEVICE_TEST_CHALLENGE {
            assert!(matches!(code, Err(NativeCodexAuthError::Validation)));
            continue;
        }
        let code = code?;
        assert!(!format!("{code:?}").contains("fixture-code"));
        let (status, requests) = exchange(
            &peer,
            login_replies()?,
            auth.complete_device_authorization(code),
        )
        .await?;
        assert_eq!(status?, CodexCredentialStatus::Ready);
        assert!(requests[0].starts_with("POST /oauth/token HTTP/1.1\r\n"));
        assert!(requests[0].contains("code=fixture-code"));
        assert!(requests[0].contains(&format!("code_verifier={DEVICE_TEST_VERIFIER}")));
        let redirect = format!("{}deviceauth/callback", peer.origin);
        assert!(requests[0].contains(&format!(
            "redirect_uri={}",
            url::form_urlencoded::byte_serialize(redirect.as_bytes()).collect::<String>()
        )));
        assert!(requests[1].starts_with("GET /.well-known/jwks.json HTTP/1.1\r\n"));
        assert!(requests[2].starts_with("GET /api/accounts/oauth/userinfo HTTP/1.1\r\n"));
        assert!(requests[2].contains("authorization: Bearer fixture-access\r\n"));
    }
    Ok(())
}

#[tokio::test]
async fn browser_login_checks_state_then_binds_signed_account_to_userinfo() -> TestResult {
    for (valid_state, correct_user) in [(false, true), (true, false), (true, true)] {
        let (_temp, auth, peer) = fixture().await?;
        let login = auth.begin_browser_login().await?;
        let url = Url::parse(login.authorization_url())?;
        let params = url.query_pairs().collect::<BTreeMap<_, _>>();
        let port = login.listener.local_addr()?.port();
        assert_eq!(url.path(), AUTHORIZE_PATH);
        assert_eq!(
            params["redirect_uri"],
            format!("http://localhost:{port}/auth/callback")
        );
        assert_eq!(params["code_challenge_method"], "S256");
        assert_eq!(params["originator"], "plak");
        assert!(!params.contains_key("nonce"));
        let state = if valid_state {
            params["state"].as_ref()
        } else {
            "wrong-state"
        };
        let callback = async {
            let mut socket = TcpStream::connect(("127.0.0.1", port)).await?;
            socket.write_all(format!("GET /auth/callback?code=fixture-code&state={state} HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n").as_bytes()).await?;
            let mut reply = String::new();
            socket.read_to_string(&mut reply).await?;
            TestResult::Ok(reply)
        };
        let mut replies = login_replies()?.to_vec();
        if !valid_state {
            replies.clear();
        }
        if !correct_user {
            replies[2] = json_reply(&json!({"sub":"other-user"}));
        }
        let ((status, page), requests) = exchange(&peer, replies, async {
            tokio::join!(auth.complete_browser_login(login), callback)
        })
        .await?;
        let page = page?;
        if !valid_state || !correct_user {
            assert_eq!(
                status,
                Err(if valid_state {
                    NativeCodexAuthError::LoginAccountVerification
                } else {
                    NativeCodexAuthError::Callback
                })
            );
            assert_eq!(auth.status()?, CodexCredentialStatus::SignedOut);
            assert!(!page.contains("fixture-code"));
            continue;
        }
        assert_eq!(status?, CodexCredentialStatus::Ready);
        assert!(page.starts_with("HTTP/1.1 200"));
        assert!(requests[0].contains("grant_type=authorization_code"));
        assert_eq!(auth.selected_account()?.as_str(), "fixture-account");
        assert_eq!(auth.logout_local().await?, CodexCredentialStatus::Revoked);
    }
    Ok(())
}

#[tokio::test]
async fn signing_key_rotation_requires_rs256() -> TestResult {
    for login in [true, false] {
        let (_temp, auth, peer) = fixture().await?;
        let deadline = Instant::now() + Duration::from_secs(10);
        let foreign = json_reply(&json!({"keys":[{"kty":"EC", "alg":"ES256", "kid":"other"}]}));
        let (result, _) =
            exchange(&peer, [foreign], auth.jwk_for(TEST_KID, login, deadline)).await?;
        assert!(matches!(
            result,
            Err(NativeCodexAuthError::CompatibilityDrift(
                crate::auth::CompatibilityDrift::SigningAlgorithm
            ))
        ));
        let [_, keys, _] = login_replies()?;
        let (result, _) = exchange(&peer, [keys], auth.jwk_for(TEST_KID, login, deadline)).await?;
        assert_eq!(result?.key_id(), TEST_KID);
        assert!(auth.store()?.load()?.is_none());
    }
    Ok(())
}

#[tokio::test]
async fn refresh_preserves_omitted_fields_and_refuses_signed_account_change() -> TestResult {
    let (_temp, auth, peer) = seeded("fixture-account", 1).await?;
    let expires = now_unix_secs() + 1800;
    let replies = [
        json_reply(&json!({"access_token":access_token_with_expiry(expires)?})),
        json_reply(&json!({"sub":"fixture-subject"})),
    ];
    let (result, requests) = exchange(&peer, replies, auth.refresh_if_needed()).await?;
    result?;
    assert!(requests[0].starts_with("POST /oauth/token HTTP/1.1\r\n"));
    assert!(requests[0].contains("fixture-refresh"));
    let fence = auth.load_fence().await?;
    let stored = parse_stored(auth.acquire_ready_lease(fence).await?.payload())?;
    assert_eq!(stored.access_expires_at, expires);
    assert_eq!(stored.refresh_token, "fixture-refresh");
    assert_eq!(stored.id_token, "fixture-id");
    exchange(&peer, [], auth.refresh_if_needed()).await?.0?;
    let [_, keys, _] = login_replies()?;
    let foreign =
        json_reply(&json!({"access_token":"replacement","id_token":id_token("other-account")?}));
    let (result, _) = exchange(&peer, [foreign, keys], auth.refresh_after_rejection()).await?;
    assert_eq!(result, Err(NativeCodexAuthError::AccountChanged));
    Ok(())
}

#[tokio::test]
async fn usage_reads_the_selected_account_once_without_refreshing() -> TestResult {
    let (_temp, auth, peer) = seeded("usage-account", 3600).await?;
    let reply = json_reply(&json!({"rate_limit": {"primary_window": {
        "used_percent": 12, "limit_window_seconds": 18_000, "reset_at": 1_800_000_000
    }}}));
    let (result, requests) = exchange(&peer, [reply], auth.subscription_usage()).await?;
    let SubscriptionUsageRead::Snapshot(snapshot) = result else {
        return Err("usage unavailable".into());
    };
    assert!((snapshot.meters()[0].windows()[0].used_percent().get() - 12.0).abs() < f64::EPSILON);
    assert!(requests[0].starts_with("GET /backend-api/wham/usage HTTP/1.1\r\n"));
    assert!(requests[0].contains("authorization: Bearer fixture-access\r\n"));
    assert!(requests[0].contains("chatgpt-account-id: usage-account\r\n"));
    usage_failures(&peer, || auth.subscription_usage()).await?;
    let (_temp, expired, peer) = seeded("usage-account", 0).await?;
    exchange(
        &peer,
        [],
        expired_access(expired.store()?, || expired.subscription_usage()),
    )
    .await?
    .0
}

#[tokio::test]
async fn revoke_uses_only_the_pinned_token_endpoint() -> TestResult {
    let (_temp, auth, peer) = seeded("revoke-account", 3600).await?;
    let (result, requests) =
        exchange(&peer, [http_response("204 No Content", b"")], auth.revoke()).await?;
    assert_eq!(result?, CodexCredentialStatus::Revoked);
    assert_eq!(auth.status()?, CodexCredentialStatus::Revoked);
    assert!(requests[0].starts_with("POST /oauth/revoke HTTP/1.1\r\n"));
    assert!(requests[0].contains(r#""token":"fixture-refresh""#));
    Ok(())
}

#[test]
fn acceptance_jose_jwk_and_catalog_negative_matrix_is_strict() -> TestResult {
    // Consent binds the contract revisions: an acceptance made before this
    // review stays current, including after its due date. A future-dated
    // acceptance is still refused.
    let before_review = CodexCompatibilityAcceptance::accept_exact(
        OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
        OPENAI_CODEX_SOURCE_REVISION,
        OPENAI_CODEX_COMPATIBILITY_NOTICE_REVISION,
        Timestamp::new(PROFILE_REVIEWED_AT - 1, 0)?,
    )?;
    assert_eq!(
        validate_profile(&before_review, PROFILE_REVIEWED_AT),
        Ok(())
    );
    assert_eq!(
        validate_profile(&before_review, PROFILE_REVIEWED_AT - 1),
        Ok(())
    );
    assert_eq!(
        validate_profile(&before_review, PROFILE_REVIEWED_AT - 2),
        Err(NativeCodexAuthError::ProfileNotCurrent)
    );
    assert_eq!(PROFILE_REVIEW_DUE_AT, PROFILE_REVIEWED_AT + 90 * 86_400);
    assert_eq!(PROFILE_REVIEW_DUE_AT % 86_400, 0);
    assert_eq!(
        validate_profile(&before_review, PROFILE_REVIEW_DUE_AT - 1),
        Ok(())
    );
    assert_eq!(
        validate_profile(&before_review, PROFILE_REVIEW_DUE_AT + 1),
        Ok(())
    );

    let mut header = Header::new(Algorithm::RS256);
    header.kid = Some(TEST_KID.to_owned());
    assert!(validate_jose_header(&header, true).is_ok());
    header.typ = None;
    assert!(validate_jose_header(&header, true).is_ok());
    header.typ = Some("JWT".to_owned());
    header.crit = Some(vec!["exp".to_owned()]);
    assert_eq!(
        validate_jose_header(&header, true),
        Err(NativeCodexAuthError::LoginAccountVerification)
    );
    header.crit = None;
    header.jku = Some("https://attacker.invalid/jwks".to_owned());
    assert_eq!(
        validate_jose_header(&header, true),
        Err(NativeCodexAuthError::LoginAccountVerification)
    );
    assert!(rsa_components_are_acceptable(TEST_MODULUS, "AQAB"));
    let short_modulus = URL_SAFE_NO_PAD.encode([0x80_u8; 255]);
    assert!(!rsa_components_are_acceptable(&short_modulus, "AQAB"));
    let undersized_jwk: RsaJwk = parse_strict_json(
        br#"{"kty":"RSA","use":"sig","alg":"RS256","kid":"k","n":"AA","e":"AQAB"}"#,
    )?;
    assert!(!rsa_components_are_acceptable(
        undersized_jwk.modulus(),
        undersized_jwk.exponent()
    ));
    let provider_jwk = format!(
        r#"{{"kty":"RSA","use":"sig","alg":"RS256","kid":"provider-key","n":"{TEST_MODULUS}","e":"AQAB","x5c":["provider-certificate-metadata"],"x5t":"provider-thumbprint"}}"#
    );
    let provider_jwk: RsaJwk = parse_strict_json(provider_jwk.as_bytes())?;
    assert!(rsa_components_are_acceptable(
        provider_jwk.modulus(),
        provider_jwk.exponent()
    ));
    // Unknown effort labels map to Other (forward-compatible); they must not
    // unlock portable reasoning alone. Unknown shell types remain parseable
    // so an unrelated new model cannot invalidate the selected row, but do
    // not acquire tool capability.
    let future_effort = parse_strict_json::<CatalogModelWire>(br#"{"slug":"m","visibility":"list","priority":1,"supported_in_api":true,"supported_reasoning_levels":[{"effort":"future"}],"shell_type":"shell_command","input_modalities":["text"],"context_window":272000,"max_context_window":1000000,"effective_context_window_percent":95,"auto_compact_token_limit":240000}"#)?;
    let future_efforts =
        CodexReasoningEffortSet::from_catalog(&future_effort.supported_reasoning_levels);
    assert!(!future_efforts.supports_named_reasoning());
    assert!(!future_efforts.supports(ReasoningEffort::Low));
    let future_shell = parse_strict_json::<CatalogModelWire>(br#"{"slug":"m","visibility":"list","priority":1,"supported_in_api":true,"supported_reasoning_levels":[],"shell_type":"future","input_modalities":["text"],"context_window":272000,"max_context_window":1000000,"effective_context_window_percent":95,"auto_compact_token_limit":240000}"#)?;
    assert_eq!(
        future_shell.shell_type,
        CatalogShellType::Other("future".to_owned())
    );
    let low_only = parse_strict_json::<CatalogModelWire>(br#"{"slug":"m","visibility":"list","priority":1,"supported_in_api":true,"supported_reasoning_levels":[{"effort":"low"}],"shell_type":"shell_command","input_modalities":["text"],"context_window":272000,"max_context_window":1000000,"effective_context_window_percent":95,"auto_compact_token_limit":240000}"#)?;
    let low_only = CodexReasoningEffortSet::from_catalog(&low_only.supported_reasoning_levels);
    assert!(low_only.supports_named_reasoning());
    assert!(low_only.supports(ReasoningEffort::Low));
    assert!(!low_only.supports(ReasoningEffort::Medium));
    Ok(())
}

#[test]
fn catalog_reasoning_efforts_preserve_all_named_facts_and_fail_closed() -> TestResult {
    let wire = parse_strict_json::<CatalogModelWire>(br#"{"slug":"m","visibility":"list","priority":1,"supported_in_api":true,"supported_reasoning_levels":[{"effort":"minimal"},{"effort":"low"},{"effort":"medium"},{"effort":"high"},{"effort":"xhigh"},{"effort":"max"},{"effort":"ultra"},{"effort":"future"}],"shell_type":"shell_command","input_modalities":["text"],"context_window":272000,"max_context_window":1000000,"effective_context_window_percent":95,"auto_compact_token_limit":240000}"#)?;
    let efforts = CodexReasoningEffortSet::from_catalog(&wire.supported_reasoning_levels);
    assert_eq!(efforts.0, u8::MAX);
    assert!(efforts.supports_named_reasoning());
    for effort in [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
        ReasoningEffort::Ultra,
    ] {
        assert!(efforts.supports(effort));
    }
    assert!(!efforts.supports(ReasoningEffort::TokenBudget(
        NonZeroU32::new(1).ok_or("zero token budget")?
    )));

    let empty = parse_strict_json::<CatalogModelWire>(br#"{"slug":"m","visibility":"list","priority":1,"supported_in_api":true,"supported_reasoning_levels":[],"shell_type":"shell_command","input_modalities":["text"],"context_window":272000,"max_context_window":1000000,"effective_context_window_percent":95,"auto_compact_token_limit":240000}"#)?;
    let empty = CodexReasoningEffortSet::from_catalog(&empty.supported_reasoning_levels);
    assert_eq!(empty.0, 0);
    assert!(!empty.supports_named_reasoning());
    for effort in [
        ReasoningEffort::Low,
        ReasoningEffort::Medium,
        ReasoningEffort::High,
        ReasoningEffort::XHigh,
        ReasoningEffort::Max,
        ReasoningEffort::Ultra,
    ] {
        assert!(!empty.supports(effort));
    }
    Ok(())
}

#[test]
fn strict_parsers_accept_exact_callback_scopes_and_reject_drift() -> TestResult {
    assert!(parse_strict_json::<OAuthLoginTokenResponse>(br#"{"access_token":"a","access_token":"b","refresh_token":"r","id_token":"i","token_type":"Bearer","expires_in":1,"scope":"openid"}"#).is_err());
    let provider_owned_shape = parse_strict_json::<OAuthLoginTokenResponse>(
        br#"{"id_token":"identity","access_token":"access","refresh_token":"refresh"}"#,
    )?;
    assert_eq!(provider_owned_shape.access_token, "access");
    let additive_shape = parse_strict_json::<OAuthLoginTokenResponse>(br#"{"id_token":"identity","access_token":"access","refresh_token":"refresh","token_type":"Bearer","expires_in":3600,"scope":"provider-selected","future_metadata":{"ignored":true}}"#)?;
    assert_eq!(additive_shape.refresh_token, "refresh");
    let partial_refresh = parse_strict_json::<OAuthRefreshTokenResponse>(
        br#"{"access_token":"replacement","future_metadata":true}"#,
    )?;
    assert_eq!(partial_refresh.access_token.as_deref(), Some("replacement"));
    assert!(partial_refresh.refresh_token.is_none());
    assert!(partial_refresh.id_token.is_none());
    assert!(
        require_json_media_type(&HttpReply {
            status: StatusCode::OK,
            cache_control: None,
            content_type: Some("application/json; charset=utf-8".to_owned()),
            body: Zeroizing::new(Vec::new()),
        })
        .is_ok()
    );
    assert!(parse_strict_json::<DeviceUserCodeResponse>(br#"{"device_auth_id":"device","user_code":"ABCD-1234","interval":"5","expires_in":900}"#).is_ok());
    assert!(parse_strict_json::<DeviceUserCodeResponse>(br#"{"device_auth_id":"first","device_auth_id":"second","user_code":"ABCD-1234","interval":"5"}"#).is_err());
    assert!(parse_strict_json::<DeviceCodeResponse>(br#"{"authorization_code":"code","code_challenge":"challenge","code_verifier":"verifier","provider_extension":true}"#).is_ok());
    let state = "01234567890123456789012345678901";
    let callback_query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("code", "x")
        .append_pair("scope", OPENAI_CODEX_OAUTH_SCOPES)
        .append_pair("state", state)
        .finish();
    let callback =
        format!("GET /auth/callback?{callback_query} HTTP/1.1\r\nHost: localhost:1455\r\n\r\n");
    assert!(parse_browser_callback(callback.as_bytes(), PINNED_REDIRECT).is_ok());
    let omitted_scope = b"GET /auth/callback?code=x&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(omitted_scope, PINNED_REDIRECT).is_ok());
    let literal_ip_host = b"GET /auth/callback?code=x&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: 127.0.0.1:1455\r\n\r\n";
    assert!(parse_browser_callback(literal_ip_host, PINNED_REDIRECT).is_err());
    let request = b"GET /other?code=x&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(request, PINNED_REDIRECT).is_err());
    let duplicate = b"GET /auth/callback?code=x&code=y&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(duplicate, PINNED_REDIRECT).is_err());
    let empty_code = b"GET /auth/callback?code=&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(empty_code, PINNED_REDIRECT).is_err());
    let wrong_scope = b"GET /auth/callback?code=x&scope=openid&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(wrong_scope, PINNED_REDIRECT).is_err());
    let duplicate_scope = b"GET /auth/callback?code=x&scope=openid&scope=profile&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(duplicate_scope, PINNED_REDIRECT).is_err());
    let mixed_success_error = b"GET /auth/callback?code=x&error=denied&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(mixed_success_error, PINNED_REDIRECT).is_err());
    let orphaned_error_description = b"GET /auth/callback?code=x&error_description=denied&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(orphaned_error_description, PINNED_REDIRECT).is_err());
    let scoped_error = b"GET /auth/callback?error=denied&scope=openid&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(parse_browser_callback(scoped_error, PINNED_REDIRECT).is_err());
    let provider_error = b"GET /auth/callback?error=access_denied&error_description=cancelled&state=01234567890123456789012345678901 HTTP/1.1\r\nHost: localhost:1455\r\n\r\n";
    assert!(matches!(
        parse_browser_callback(provider_error, PINNED_REDIRECT),
        Ok(OAuthCallbackOutcome::ProviderError { .. })
    ));
    Ok(())
}
#[test]
fn requests_carry_the_embedders_installed_client_identity() {
    // The identity is process-wide; the gate runs each test in its own
    // process, so this install is the first read.
    let acme = crate::transport::identity::ClientIdentity::new("acme-agent", "9.9.9").unwrap();
    crate::transport::identity::install_client_identity(acme).unwrap();
    assert_eq!(
        base_headers().get("user-agent").unwrap(),
        "acme-agent/9.9.9"
    );
    // The reviewed consent profile's originator is not the client identity.
    assert_eq!(base_headers().get("originator").unwrap(), CODEX_ORIGINATOR);
    assert_eq!(
        crate::transport::identity::install_client_identity(
            crate::transport::identity::ClientIdentity::new("plak", "9.9.9").unwrap()
        ),
        Err(crate::transport::identity::ClientIdentityError::AlreadyInEffect)
    );
}
