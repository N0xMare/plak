use super::{
    CallbackQueryPolicy, OAuthCallbackOutcome, loopback_redirect_authority,
    parse_absolute_redirect_query, parse_loopback_callback_target, parse_oauth_callback_query,
    parse_remote_authorization_input,
};
use crate::auth::oauth_workflow::OAuthWorkflowError;
use zeroize::Zeroizing;

const BROWSER_SCOPES: &str = "openid offline_access";
const BROWSER_REDIRECT: &str = "http://localhost:1455/callback";
const OIDC_SCOPES: &str = "openid profile offline_access";
const OIDC_REDIRECT: &str = "http://127.0.0.1:56121/callback";

#[test]
fn pinned_policies_reject_unknown_and_duplicate_keys() {
    for policy in [
        CallbackQueryPolicy::codex("openid"),
        CallbackQueryPolicy::xai("openid"),
    ] {
        for query in [
            "code=c&state=s&session_state=keycloak",
            "code=c&state=s&state=s",
            "code=c&code=c&state=s",
            "error=denied&error=denied&state=s",
            "error=denied&state=s&error_description=x&error_description=x",
        ] {
            assert!(
                parse_oauth_callback_query(query, policy).is_err(),
                "{query}"
            );
        }
    }
}

#[test]
fn browser_policy_accepts_success_and_error() {
    let policy = CallbackQueryPolicy::codex(BROWSER_SCOPES);
    let state = "state-value-state-value-state-value-01";
    let success = parse_oauth_callback_query(
        &format!(
            "code=auth-code&state={state}&scope={}",
            urlencoding_scope(BROWSER_SCOPES)
        ),
        policy,
    )
    .expect("success");
    assert_eq!(
        success,
        OAuthCallbackOutcome::AuthorizationCode {
            code: Zeroizing::new(String::from("auth-code")),
            state: Zeroizing::new(String::from(state)),
        }
    );
    let error = parse_oauth_callback_query(
        &format!("error=access_denied&error_description=cancelled&state={state}"),
        policy,
    )
    .expect("error");
    assert_eq!(
        error,
        OAuthCallbackOutcome::ProviderError {
            state: Zeroizing::new(String::from(state)),
        }
    );
    assert_eq!(
        parse_oauth_callback_query(
            &format!("code=auth-code&state={state}&scope=openid"),
            policy,
        ),
        Err(OAuthWorkflowError::Callback)
    );
}

#[test]
fn oidc_policy_parses_absolute_redirect() {
    let policy = CallbackQueryPolicy::xai(OIDC_SCOPES);
    let state = "state-value-state-value-state-value-01";
    let full = format!("{OIDC_REDIRECT}?code=browser-code&state={state}");
    let outcome = parse_absolute_redirect_query(&full, OIDC_REDIRECT, policy).expect("absolute");
    assert_eq!(
        outcome,
        OAuthCallbackOutcome::AuthorizationCode {
            code: Zeroizing::new(String::from("browser-code")),
            state: Zeroizing::new(String::from(state)),
        }
    );
    assert_eq!(
        parse_absolute_redirect_query(
            &format!("{OIDC_REDIRECT}?code=x&state={state}#frag"),
            OIDC_REDIRECT,
            policy,
        ),
        Err(OAuthWorkflowError::Callback)
    );
    assert_eq!(
        parse_absolute_redirect_query(
            "http://evil.example/callback?code=x&state=y",
            OIDC_REDIRECT,
            policy,
        ),
        Err(OAuthWorkflowError::Callback)
    );
}

#[test]
fn remote_input_accepts_exact_redirect_or_attempt_bound_bare_code() {
    let policy = CallbackQueryPolicy::codex(BROWSER_SCOPES);
    let state = "attempt-state-attempt-state-attempt-state";
    let bare = "opaque/code+safe_value=1234";
    assert_eq!(
        parse_remote_authorization_input(bare, state, BROWSER_REDIRECT, policy).expect("bare code"),
        OAuthCallbackOutcome::AuthorizationCode {
            code: Zeroizing::new(bare.to_owned()),
            state: Zeroizing::new(state.to_owned()),
        }
    );
    let full = format!("{BROWSER_REDIRECT}?code=full-code&state={state}");
    assert!(parse_remote_authorization_input(&full, state, BROWSER_REDIRECT, policy).is_ok());
}

#[test]
fn remote_input_rejection_is_payload_free() {
    let secret = "secret-code?with=query";
    let error = parse_remote_authorization_input(
        secret,
        "attempt-state-attempt-state-attempt-state",
        BROWSER_REDIRECT,
        CallbackQueryPolicy::codex(BROWSER_SCOPES),
    )
    .expect_err("invalid input");
    assert!(!format!("{error:?}").contains(secret));
}

#[test]
fn loopback_callback_host_and_path_derive_from_the_redirect_used() {
    let policy = CallbackQueryPolicy::codex("openid");
    let redirect = "http://localhost:49152/auth/callback";
    assert_eq!(
        loopback_redirect_authority(redirect),
        Some("localhost:49152")
    );
    for rejected in ["https://localhost:1/cb", "http:///cb", "http://localhost:1"] {
        assert_eq!(loopback_redirect_authority(rejected), None, "{rejected}");
    }
    let target = "/auth/callback?code=c&state=s";
    assert!(matches!(
        parse_loopback_callback_target("localhost:49152", target, redirect, policy),
        Ok(OAuthCallbackOutcome::AuthorizationCode { .. })
    ));
    for (host, target) in [
        ("localhost:1455", target),
        ("127.0.0.1:49152", target),
        ("localhost:49153", target),
        ("localhost:49152", "/other?code=c&state=s"),
        ("localhost:49152", "/auth/callback"),
        ("localhost:49152", "/auth/callback?"),
    ] {
        assert_eq!(
            parse_loopback_callback_target(host, target, redirect, policy),
            Err(OAuthWorkflowError::Callback),
            "{host}{target}"
        );
    }
}

fn urlencoding_scope(scope: &str) -> String {
    url::form_urlencoded::byte_serialize(scope.as_bytes()).collect()
}
