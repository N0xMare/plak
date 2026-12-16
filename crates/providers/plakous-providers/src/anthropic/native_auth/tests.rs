use super::*;
use crate::anthropic::oauth::{CLAUDE_OAUTH_REVIEW_DUE_AT_UNIX, CLAUDE_OAUTH_REVIEWED_AT_UNIX};
use crate::native_auth_fixture::{TestResult, custody, exchange, expired_access, json_reply};
use crate::test_http::{TestEndpoint, http_response, test_endpoint};
use serde_json::json;
use tempfile::TempDir;

pub(super) fn private_store(temp: &TempDir) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    temp.path().join("claude.json")
}

pub(super) fn manager(path: PathBuf) -> ClaudeNativeAuthManager {
    let acceptance = ClaudeCompatibilityAcceptance::accept_exact(
        CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
        CLAUDE_OAUTH_SOURCE_REVISION,
        CLAUDE_OAUTH_NOTICE_REVISION,
        CLAUDE_OAUTH_KILL_SWITCH_REVISION,
        Timestamp::new(CLAUDE_OAUTH_REVIEWED_AT_UNIX, 0).unwrap(),
    )
    .unwrap();
    ClaudeNativeAuthManager::open_selected_slot(
        path,
        CredentialSlotId::new("primary").unwrap(),
        Client::new_http1(crate::transport::Limits::default()).unwrap(),
        acceptance,
        crate::anthropic::ClaudeClientDeviceId::new("ab".repeat(32)).unwrap(),
    )
    .unwrap()
}

pub(super) async fn fixture() -> TestResult<(TempDir, ClaudeNativeAuthManager, TestEndpoint)> {
    let temp = tempfile::tempdir()?;
    let mut manager = manager(private_store(&temp));
    let peer = test_endpoint().await?;
    let core = Arc::get_mut(&mut manager.core).unwrap();
    core.client = peer.client.clone();
    core.token_origin = peer.origin.trim_end_matches('/').to_owned();
    core.control_origin = Some(core.token_origin.clone());
    Ok((temp, manager, peer))
}

pub(super) fn grant() -> serde_json::Value {
    json!({"access_token":"fixture-access", "refresh_token":"fixture-refresh", "expires_in":3600, "scope":"user:inference"})
}

pub(super) fn paste(login: &ClaudeOAuthLogin) -> String {
    format!(
        "{}#{}",
        "fixture-code".repeat(3),
        login.state.expose_secret()
    )
}

#[tokio::test]
async fn callback_requires_the_attempt_state_not_the_verifier() -> TestResult {
    let (_temp, manager, peer) = fixture().await?;
    let login = manager.begin_login()?;
    let url = login.authorization_url();
    assert!(url.starts_with("https://claude.com/cai/oauth/authorize?"));
    assert!(url.contains("code_challenge_method=S256"));
    assert!(url.ends_with(login.state.expose_secret()));
    assert!(!url.contains(login.pkce.verifier().expose_secret()));
    assert!(!format!("{login:?}").contains(login.state.expose_secret()));
    let wrong = format!(
        "{}#{}",
        "fixture-code".repeat(3),
        login.pkce.verifier().expose_secret()
    );
    for input in ["nope", &wrong] {
        assert!(matches!(
            login.validate_authorization_input(input),
            Err(ClaudeNativeAuthError::InvalidCallback)
        ));
    }
    login.validate_authorization_input(&paste(&login))?;
    let (result, _) = exchange(&peer, [], login.complete(&wrong)).await?;
    assert!(matches!(
        result,
        Err(ClaudeNativeAuthError::InvalidCallback)
    ));
    assert!(manager.status()?.is_none());
    Ok(())
}

#[tokio::test]
async fn login_requires_inference_membership_and_a_refresh_token() -> TestResult {
    for (scope, admitted) in [
        ("user:profile", false),
        ("user:inference", true),
        ("future:scope user:profile user:inference", true),
    ] {
        let (_temp, manager, peer) = fixture().await?;
        let mut body = grant();
        body["scope"] = json!(scope);
        let login = manager.begin_login()?;
        let input = paste(&login);
        let verifier = login.pkce.verifier().expose_secret().to_owned();
        let (result, requests) =
            exchange(&peer, [json_reply(&body)], login.complete(&input)).await?;
        assert!(requests[0].starts_with("POST /v1/oauth/token HTTP/1.1\r\n"));
        assert!(requests[0].contains(&verifier));
        if admitted {
            assert_eq!(result?.status(), CredentialStatus::Ready);
        } else {
            let failure = result.unwrap_err();
            assert!(matches!(
                failure,
                ClaudeNativeAuthError::CompatibilityDrift(
                    crate::auth::CompatibilityDrift::GrantedScope
                )
            ));
            assert!(failure.to_string().contains("install a newer build"));
        }
        assert_eq!(manager.status()?.is_some(), admitted);
    }
    Ok(())
}

#[tokio::test]
async fn token_refusal_and_invalid_grants_never_install_or_disclose_credentials() -> TestResult {
    let (_temp, manager, peer) = fixture().await?;
    for reply in [
        http_response("400 Bad Request", br#"{"error":"fixture-secret"}"#),
        json_reply(
            &json!({"access_token":"fixture-secret","scope":"user:inference","expires_in":3600}),
        ),
    ] {
        let login = manager.begin_login()?;
        let input = paste(&login);
        let (result, _) = exchange(&peer, [reply], login.complete(&input)).await?;
        let failure = result.unwrap_err();
        assert!(matches!(failure, ClaudeNativeAuthError::LoginTokenExchange));
        assert!(!format!("{failure:?} {failure}").contains("fixture-secret"));
    }
    let oversized = json_reply(&json!("x".repeat(MAX_TOKEN_BYTES)));
    let (result, _) = exchange(&peer, [oversized], manager.core.post_json("{}".into())).await?;
    assert!(matches!(
        result,
        Err(ClaudeNativeAuthError::InvalidTokenResponse)
    ));
    assert!(manager.status()?.is_none());
    Ok(())
}

#[tokio::test]
async fn usage_reads_only_usage_and_profile_and_never_refreshes() -> TestResult {
    let (_temp, manager, peer) = fixture().await?;
    manager.persist_test_grant(
        "fixture-access",
        "refresh",
        3600,
        CLAUDE_OAUTH_INFERENCE_SCOPE,
    )?;
    let response =
        json_reply(&json!({"five_hour":{"utilization":12,"resets_at":"2036-08-27T12:00:00Z"}}));
    let (result, requests) = exchange(
        &peer,
        [response.clone(), response],
        manager.subscription_usage(),
    )
    .await?;
    let SubscriptionUsageRead::Snapshot(snapshot) = result else {
        return Err("usage unavailable".into());
    };
    assert!((snapshot.meters()[0].windows()[0].used_percent().get() - 12.0).abs() < f64::EPSILON);
    for path in ["/api/oauth/usage", "/api/oauth/profile"] {
        assert!(
            requests
                .iter()
                .any(|r| r.starts_with(&format!("GET {path} HTTP/1.1\r\n"))
                    && r.contains("authorization: Bearer fixture-access\r\n"))
        );
    }
    let store = manager.core.store()?;
    let fence = store.load()?.ok_or("no grant")?;
    let mut stored = manager.core.read_stored(&fence)?;
    stored.expires_at = 1;
    store.replace(
        fence.generation(),
        &credential_record(fence.generation().next()?, &stored)?,
    )?;
    exchange(
        &peer,
        [],
        expired_access(store, || manager.subscription_usage()),
    )
    .await?
    .0
}

#[tokio::test]
async fn custody_checks_selection_and_profile_before_delivering_fields() -> TestResult {
    let (_temp, mut manager, _peer) = fixture().await?;
    manager.persist_test_grant("access", "refresh", 3600, CLAUDE_OAUTH_INFERENCE_SCOPE)?;
    let slot = crate::auth::custody::CustodySlot::new("claude")?;
    custody::moving_snapshots_are_busy(&manager, &slot, manager.core.store()?).await?;
    custody::rejection_names_current_selection(&manager, &slot).await?;
    Arc::get_mut(&mut manager.core)
        .unwrap()
        .acceptance
        .accepted_at = u64::MAX;
    custody::inactive_profile_refuses_fields(&manager, &slot).await
}

#[test]
fn accepted_profile_and_offline_logout() -> TestResult {
    let temp = tempfile::tempdir()?;
    let path = private_store(&temp);
    let manager = manager(path.clone());
    validate_acceptance(
        &manager.core.acceptance,
        CLAUDE_OAUTH_REVIEW_DUE_AT_UNIX + 1,
    )?;
    assert!(
        validate_acceptance(&manager.core.acceptance, CLAUDE_OAUTH_REVIEWED_AT_UNIX - 1).is_err()
    );
    manager.persist_test_grant("access", "refresh", 3600, CLAUDE_OAUTH_INFERENCE_SCOPE)?;
    let catalog = manager.enrolled_catalog()?;
    assert_eq!(catalog[0].exact_id(), "claude-sonnet-5");
    assert!(
        catalog
            .iter()
            .any(|row| row.exact_id() == "claude-fable-5-1")
    );
    assert!(!catalog.iter().any(|row| row.exact_id() == "claude-fable-5"));
    manager.logout_local()?;
    let slot = ClaudeOfflineSelectedSlot::open_explicit(path, CredentialSlotId::new("primary")?)?;
    assert_eq!(slot.status()?, OfflineCredentialLifecycle::Revoked);
    Ok(())
}
