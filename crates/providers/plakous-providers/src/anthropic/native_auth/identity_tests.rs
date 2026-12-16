use super::tests::{fixture, grant, manager, paste, private_store};
use super::*;
use crate::auth::LoginReplacement::{AnyAccount, SameAccount};
use crate::native_auth_fixture::{TestResult, exchange, json_reply};
use serde_json::json;

const ACCOUNT: &str = "12345678-1234-4234-8234-123456789abc";
const OTHER_ACCOUNT: &str = "87654321-4321-4321-8321-cba987654321";

#[test]
fn upstream_identity_follows_uuid_not_tokens_or_path() -> TestResult {
    let fingerprint = |account: &str, access: &str| -> TestResult<_> {
        let temp = tempfile::tempdir()?;
        let path = private_store(&temp);
        manager(path.clone()).persist_test_grant_for_account(
            access,
            "refresh",
            3600,
            "user:inference",
            account,
        )?;
        let offline =
            ClaudeOfflineSelectedSlot::open_explicit(path, CredentialSlotId::new("primary")?)?;
        Ok(offline
            .upstream_account_fingerprint()?
            .ok_or("no identity")?)
    };
    let first = fingerprint(ACCOUNT, "first")?;
    assert_eq!(first, fingerprint(ACCOUNT, "second")?);
    assert_ne!(first, fingerprint(OTHER_ACCOUNT, "first")?);
    Ok(())
}

#[tokio::test]
async fn login_replacement_policy_is_applied_before_writing() -> TestResult {
    for (incoming, policy, admitted) in [
        (OTHER_ACCOUNT, SameAccount, false),
        (ACCOUNT, SameAccount, true),
        (OTHER_ACCOUNT, AnyAccount, true),
    ] {
        let (_temp, auth, peer) = fixture().await?;
        auth.persist_test_grant_for_account(
            "first",
            "old-refresh",
            3600,
            "user:inference",
            ACCOUNT,
        )?;
        let before = auth.core.store()?.load()?;
        let mut login = auth.begin_login()?;
        login.set_replacement(policy);
        let input = paste(&login);
        let mut body = grant();
        body["account"] = json!({"uuid":incoming});
        let (result, _) = exchange(&peer, [json_reply(&body)], login.complete(&input)).await?;
        if admitted {
            result?;
            assert_eq!(auth.request_identity()?.account_uuid().as_str(), incoming);
        } else {
            assert!(matches!(
                result,
                Err(ClaudeNativeAuthError::Store(
                    PrivateStoreError::AccountReplacementRefused
                ))
            ));
        }
        assert_eq!(auth.core.store()?.load()? != before, admitted);
    }
    Ok(())
}

#[tokio::test]
async fn profile_hydration_requires_uuid_and_survives_reopen() -> TestResult {
    let (temp, auth, peer) = fixture().await?;
    let tokens = parse_claude_oauth_token_grant(&serde_json::to_vec(&grant())?)?;
    auth.core.persist_grant(None, &tokens, AnyAccount)?;
    let before = auth.dispatch_credentials()?;
    let missing = json_reply(&json!({"account":{"email":"fixture@example.invalid"}}));
    let (result, _) = exchange(&peer, [missing], auth.ensure_account_identity()).await?;
    assert!(matches!(
        result,
        Err(ClaudeNativeAuthError::AccountIdentityUnavailable)
    ));
    assert_eq!(auth.dispatch_credentials()?.1, before.1);
    assert!(auth.request_identity().is_err());

    let profile = json_reply(&json!({"account":{"uuid":ACCOUNT}}));
    let (result, requests) = exchange(&peer, [profile], auth.ensure_account_identity()).await?;
    result?;
    assert!(requests[0].starts_with("GET /api/oauth/profile HTTP/1.1\r\n"));
    let ((token, generation, binding), identity) = auth.identity_credentials()?;
    assert_eq!(token.token(), before.0.token());
    assert_eq!(generation, before.1 + 1);
    assert_eq!(binding, before.2);
    assert_eq!(identity.account_uuid().as_str(), ACCOUNT);
    assert_eq!(identity.device_id().as_str(), "ab".repeat(32));
    assert_eq!(manager(private_store(&temp)).request_identity()?, identity);
    Ok(())
}

#[tokio::test]
async fn refresh_preserves_uuid_and_named_authority_but_rejects_a_different_account() -> TestResult
{
    for uuid in [None, Some(ACCOUNT), Some(OTHER_ACCOUNT)] {
        let (_temp, auth, peer) = fixture().await?;
        auth.persist_test_grant("first", "old-refresh", 3600, "user:inference")?;
        let resolve = async |auth: &ClaudeNativeAuthManager| {
            auth.resolve_model(
                "claude-sonnet-5",
                peer.client.clone(),
                plakous_model::SessionLineage::Root,
            )
            .await
        };
        let (_, original, _) = resolve(&auth).await?;
        let named = auth.with_credential_source_scope("claude/work".into());
        let (model, authority, _) = resolve(&named).await?;
        assert_eq!(original.account_binding(), authority.account_binding());
        assert_ne!(
            original.credential_authority_binding(),
            authority.credential_authority_binding()
        );
        let mut body = grant();
        if let Some(uuid) = uuid {
            body["account"] = json!({"uuid":uuid});
        }
        let (result, requests) =
            exchange(&peer, [json_reply(&body)], named.refresh_after_rejection()).await?;
        assert!(requests[0].starts_with("POST /v1/oauth/token HTTP/1.1\r\n"));
        assert!(requests[0].contains("old-refresh"));
        if uuid == Some(OTHER_ACCOUNT) {
            assert!(result.is_err());
            continue;
        }
        result?;
        assert_eq!(named.request_identity()?.account_uuid().as_str(), ACCOUNT);
        let renewed = model
            .revalidate_runtime_authority(authority.observed_at())
            .await?;
        assert!(renewed.credential_generation() > authority.credential_generation());
        assert_eq!(renewed.account_binding(), authority.account_binding());
        assert_eq!(
            renewed.credential_authority_binding(),
            authority.credential_authority_binding()
        );
    }
    Ok(())
}
