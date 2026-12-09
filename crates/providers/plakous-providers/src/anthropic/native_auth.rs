//! Plakous-owned Claude Code OAuth login and selected-slot credential authority.
//!
//! Authorize is HTTPS-callback PKCE with independent random state. There is no
//! loopback listener: local and remote product modes share this paste-complete
//! handle. Token exchange is JSON against the pinned Platform token origin.

#[cfg(not(target_arch = "wasm32"))]
use crate::auth::custody::CredentialField;
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::native_auth::usage_credential_refusal;

use std::fmt;
#[cfg(not(target_arch = "wasm32"))]
use std::future::Future;
#[cfg(not(target_arch = "wasm32"))]
use std::path::PathBuf;
use std::sync::Arc;
#[cfg(not(target_arch = "wasm32"))]
use std::time::{Duration, Instant};

#[cfg(not(target_arch = "wasm32"))]
use crate::auth::oauth_orchestrator::{
    AuthBodyError, BuildRequestFailure, ClaimedRefreshHooks, CredentialRefreshDetail,
    CredentialRefreshFailureReason, CredentialRefreshObserver, PullBodyError, pull_claimed_body,
    run_claimed_refresh,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::oauth_workflow::{access_needs_refresh, remaining_until};
use crate::auth::subscription_limit::SubscriptionRequestGate;
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::subscription_limit::{SubscriptionRequestClass, SubscriptionRequestPermit};
use crate::auth::{AccountBinding, CredentialGeneration, CredentialStatus};
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::{
    ClaimedHttpDisposition, ClaimedHttpError, ClaimedHttpResponse, CredentialFence,
    CredentialRecord, CredentialSlotId, OfflineCredentialLifecycle, PkceS256,
    PrivateCredentialStore, PrivateStoreError, RecordAge, RefreshClaim, SecretBytes,
    SubscriptionIntegrationProfileId,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::{
    Bytes, Client, ExchangeControl, HeaderName, Method, Origin, Request, SensitiveBytes, StatusCode,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::{HeaderMap, HeaderValue, sensitive_header_value};
use futures_util::lock::Mutex as AsyncMutex;
use plakous_model::Timestamp;
#[cfg(not(target_arch = "wasm32"))]
use plakous_model::{
    Digest, DigestDomain, SubscriptionUsageCredentialState, SubscriptionUsageRead,
    SubscriptionUsageSnapshot, SubscriptionUsageUnavailable,
};
#[cfg(not(target_arch = "wasm32"))]
use serde::{Deserialize, Serialize};
use thiserror::Error;
#[cfg(not(target_arch = "wasm32"))]
use zeroize::{Zeroize as _, Zeroizing};

#[cfg(not(target_arch = "wasm32"))]
use crate::anthropic::oauth::{
    CLAUDE_OAUTH_CLIENT_ID, CLAUDE_OAUTH_INFERENCE_SCOPE, CLAUDE_OAUTH_MESSAGES_ORIGIN,
    CLAUDE_OAUTH_MESSAGES_USER_AGENT, CLAUDE_OAUTH_REDIRECT_URI, CLAUDE_OAUTH_TOKEN_ORIGIN,
    CLAUDE_OAUTH_TOKEN_PATH, ClaudeOAuthTokenGrant, claude_authorize_url,
    claude_oauth_scope_admits_inference, claude_token_code_body, claude_token_refresh_body,
    parse_claude_oauth_authorization_input, parse_claude_oauth_token_grant,
};
use crate::anthropic::oauth::{
    CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID, CLAUDE_OAUTH_KILL_SWITCH_REVISION,
    CLAUDE_OAUTH_NOTICE_REVISION, CLAUDE_OAUTH_SOURCE_REVISION,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::anthropic::{
    subscription_usage::CLAUDE_SUBSCRIPTION_PROFILE_PATH,
    subscription_usage::CLAUDE_SUBSCRIPTION_USAGE_PATH,
    subscription_usage::MAX_CLAUDE_SUBSCRIPTION_USAGE_BODY_BYTES,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::exchange::network_failure;

mod custodied;
#[cfg(not(target_arch = "wasm32"))]
mod custody;
mod error;
#[cfg(not(target_arch = "wasm32"))]
mod login;
mod manager;
#[cfg(not(target_arch = "wasm32"))]
mod manager_core;
mod profile;
#[cfg(not(target_arch = "wasm32"))]
mod refresh;

pub(in crate::anthropic) use custodied::ClaudeOAuthAccess;
pub use custodied::{CLAUDE_ACCOUNT_UUID_IDENTITY, CLAUDE_DEVICE_ID_IDENTITY};
pub use error::ClaudeNativeAuthError;
#[cfg(not(target_arch = "wasm32"))]
pub use login::ClaudeOAuthLogin;
pub use manager::ClaudeNativeAuthManager;
#[cfg(not(target_arch = "wasm32"))]
pub use profile::ClaudeOfflineSelectedSlot;
pub use profile::{
    ClaudeCompatibilityAcceptance, ClaudeEnrolledModel, ClaudeSubscriptionIntegrationProfile,
    ClaudeSubscriptionStatus,
};
#[cfg(not(target_arch = "wasm32"))]
use refresh::ClaudeRefreshHooks;

/// Which refresh a dispatch or operator asks for.
type RefreshForce = crate::auth::oauth_workflow::RefreshForce<CredentialGeneration>;

#[cfg(not(target_arch = "wasm32"))]
/// The `User-Agent` of the client identity in effect for this process.
fn user_agent() -> &'static str {
    crate::transport::identity::client_identity().user_agent()
}
#[cfg(not(target_arch = "wasm32"))]
const STORED_VERSION: u32 = 3;
#[cfg(not(target_arch = "wasm32"))]
const REFRESH_SKEW_SECONDS: u64 = 120;
#[cfg(not(target_arch = "wasm32"))]
const MAX_TOKEN_BYTES: usize = 128 * 1024;
#[cfg(not(target_arch = "wasm32"))]
const MAX_STRING_BYTES: usize = 64 * 1024;
#[cfg(all(not(test), not(target_arch = "wasm32")))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(all(test, not(target_arch = "wasm32")))]
const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
#[cfg(all(not(test), not(target_arch = "wasm32")))]
const LOGIN_TIMEOUT: Duration = Duration::from_secs(600);
#[cfg(all(test, not(target_arch = "wasm32")))]
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

#[cfg(not(target_arch = "wasm32"))]
const HEADER_ACCEPT: HeaderName = HeaderName::from_static("accept");
#[cfg(not(target_arch = "wasm32"))]
const HEADER_AUTHORIZATION: HeaderName = HeaderName::from_static("authorization");
#[cfg(not(target_arch = "wasm32"))]
const HEADER_ANTHROPIC_BETA: HeaderName = HeaderName::from_static("anthropic-beta");
#[cfg(not(target_arch = "wasm32"))]
const HEADER_CONTENT_TYPE: HeaderName = HeaderName::from_static("content-type");
#[cfg(not(target_arch = "wasm32"))]
const HEADER_USER_AGENT: HeaderName = HeaderName::from_static("user-agent");
#[cfg(not(target_arch = "wasm32"))]
const CLAUDE_USAGE_BETA: &str = "oauth-2025-04-20";

#[cfg(not(target_arch = "wasm32"))]
fn oauth_control_headers(stored: &StoredTokens) -> Result<HeaderMap, SubscriptionUsageUnavailable> {
    oauth_control_headers_with(CredentialField::bearer(stored.access_token.as_bytes()))
}

/// The control-plane read headers carrying `authorization` as `field`.
#[cfg(not(target_arch = "wasm32"))]
fn oauth_control_headers_with(
    field: CredentialField,
) -> Result<HeaderMap, SubscriptionUsageUnavailable> {
    let Ok(authorization) = sensitive_header_value(field.into_header_bytes()) else {
        return Err(SubscriptionUsageUnavailable::InvalidResponse);
    };
    let mut headers = oauth_control_base_headers();
    headers.insert(HEADER_AUTHORIZATION, authorization);
    Ok(headers)
}

#[cfg(not(target_arch = "wasm32"))]
fn oauth_control_base_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(HEADER_ACCEPT, HeaderValue::from_static("application/json"));
    headers.insert(
        HEADER_CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    headers.insert(
        HEADER_USER_AGENT,
        HeaderValue::from_static(CLAUDE_OAUTH_MESSAGES_USER_AGENT),
    );
    headers.insert(
        HEADER_ANTHROPIC_BETA,
        HeaderValue::from_static(CLAUDE_USAGE_BETA),
    );
    headers.insert(
        HeaderName::from_static("anthropic-dangerous-direct-browser-access"),
        HeaderValue::from_static("true"),
    );
    headers.insert(
        HeaderName::from_static("x-app"),
        HeaderValue::from_static("cli"),
    );
    headers
}

#[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
/// Builds the reviewed Claude OAuth usage probe.
pub fn usage_probe() -> crate::auth::custody::ProbeRead {
    crate::auth::custody::ProbeRead::new(
        CLAUDE_OAUTH_MESSAGES_ORIGIN,
        CLAUDE_SUBSCRIPTION_USAGE_PATH,
        oauth_control_base_headers(),
    )
}

#[cfg(not(target_arch = "wasm32"))]
fn attach_claude_profile(
    mut snapshot: SubscriptionUsageSnapshot,
    profile_reply: Option<&(StatusCode, bool, Zeroizing<Vec<u8>>)>,
) -> SubscriptionUsageSnapshot {
    let Some((status, is_json, body)) = profile_reply else {
        return snapshot;
    };
    if status.as_u16() != 200 || !*is_json {
        return snapshot;
    }
    let Ok(profile) = crate::anthropic::decode_claude_oauth_profile(body) else {
        return snapshot;
    };
    if let Some(email) = profile.email {
        if let Ok(attached) = snapshot.clone().with_account(Some(email)) {
            snapshot = attached;
        }
    }
    if let Some(plan) = profile.plan {
        if let Ok(attached) = snapshot.clone().with_plan(Some(plan)) {
            snapshot = attached;
        }
    }
    snapshot
}

#[cfg_attr(
    target_arch = "wasm32",
    allow(
        dead_code,
        reason = "a custodied manager keeps the login's identity facts unread"
    )
)]
struct ManagerCore {
    device_id: crate::anthropic::ClaudeClientDeviceId,
    /// The private slot under local custody; `None` when a custodian holds
    /// the login.
    #[cfg(not(target_arch = "wasm32"))]
    store: Option<PrivateCredentialStore>,
    /// The token and control-plane client, under local custody.
    #[cfg(not(target_arch = "wasm32"))]
    client: Client,
    acceptance: ClaudeCompatibilityAcceptance,
    #[cfg(not(target_arch = "wasm32"))]
    token_origin: String,
    #[cfg(test)]
    control_origin: Option<String>,
    refresh_flight: AsyncMutex<()>,
    #[cfg(test)]
    refresh_probe_pause: std::sync::Mutex<Option<refresh::RefreshProbePause>>,
    /// The UTC clock admission and the custodied model read.
    clock: Arc<dyn plakous_model::Clock>,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredTokens {
    #[serde(default)]
    account_uuid: Option<crate::anthropic::ClaudeAccountUuid>,
    version: u32,
    client_id: String,
    scope: String,
    pub(in crate::anthropic) access_token: String,
    refresh_token: String,
    expires_at: u64,
    grant_binding: String,
}

#[cfg(not(target_arch = "wasm32"))]
/// Only the version of a stored payload, read when the current shape fails.
#[derive(Deserialize)]
struct StoredVersion {
    version: u32,
}

#[cfg(not(target_arch = "wasm32"))]
impl StoredTokens {
    fn validate(&self) -> Result<(), ClaudeNativeAuthError> {
        if self.version != STORED_VERSION
            || self.client_id != CLAUDE_OAUTH_CLIENT_ID
            || !claude_oauth_scope_admits_inference(&self.scope)
            || self.access_token.is_empty()
            || self.access_token.len() > MAX_STRING_BYTES
            || self.refresh_token.is_empty()
            || self.refresh_token.len() > MAX_STRING_BYTES
            || self.expires_at == 0
            || AccountBinding::new(self.grant_binding.clone()).is_err()
        {
            return Err(ClaudeNativeAuthError::InvalidStoredCredential);
        }
        Ok(())
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for StoredTokens {
    fn drop(&mut self) {
        self.access_token.zeroize();
        self.refresh_token.zeroize();
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn stored_tokens(
    access_token: &str,
    refresh_token: &str,
    expires_in: i64,
    scope: &str,
    grant_binding: &str,
    account_uuid: Option<crate::anthropic::ClaudeAccountUuid>,
) -> Result<StoredTokens, ClaudeNativeAuthError> {
    let expires_in =
        u64::try_from(expires_in).map_err(|_| ClaudeNativeAuthError::InvalidTokenResponse)?;
    let expires_at = system_unix_seconds()?
        .checked_add(expires_in)
        .ok_or(ClaudeNativeAuthError::InvalidTokenResponse)?;
    let stored = StoredTokens {
        account_uuid,
        version: STORED_VERSION,
        client_id: CLAUDE_OAUTH_CLIENT_ID.to_owned(),
        scope: scope.to_owned(),
        access_token: access_token.to_owned(),
        refresh_token: refresh_token.to_owned(),
        expires_at,
        grant_binding: grant_binding.to_owned(),
    };
    stored.validate()?;
    Ok(stored)
}

#[cfg(not(target_arch = "wasm32"))]
fn credential_record_from_grant(
    generation: CredentialGeneration,
    grant: &ClaudeOAuthTokenGrant,
) -> Result<CredentialRecord, ClaudeNativeAuthError> {
    let refresh = grant
        .refresh_token()
        .ok_or(ClaudeNativeAuthError::LoginTokenExchange)?;
    let grant_binding = oauth_grant_binding(refresh)?;
    let stored = stored_tokens(
        grant.access_token(),
        refresh,
        grant.expires_in(),
        grant.scope().unwrap_or(CLAUDE_OAUTH_INFERENCE_SCOPE),
        grant_binding.as_str(),
        grant.account_uuid().cloned(),
    )?;
    credential_record(generation, &stored)
}

#[cfg(not(target_arch = "wasm32"))]
fn credential_record(
    generation: CredentialGeneration,
    stored: &StoredTokens,
) -> Result<CredentialRecord, ClaudeNativeAuthError> {
    let payload =
        serde_json::to_vec(stored).map_err(|_| ClaudeNativeAuthError::LoginPersistence)?;
    Ok(CredentialRecord::new(
        auth_profile_id()?,
        AccountBinding::new(stored.grant_binding.clone())?,
        generation,
        CredentialStatus::Ready,
        SecretBytes::new(payload),
    )?)
}

#[cfg(not(target_arch = "wasm32"))]
/// Refuses a record in any lifecycle state whose payload a newer build wrote.
fn refuse_newer_record(store: &PrivateCredentialStore) -> Result<(), ClaudeNativeAuthError> {
    let newer = store.inspect_payload(|payload| {
        serde_json::from_slice::<StoredVersion>(payload.expose_secret()).is_ok_and(|stored| {
            RecordAge::of_version(stored.version.into(), STORED_VERSION.into()) == RecordAge::Newer
        })
    })?;
    if newer == Some(true) {
        return Err(ClaudeNativeAuthError::StoredCredentialWrittenByNewerBuild);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn validate_current_ready_record(
    store: &PrivateCredentialStore,
) -> Result<(), ClaudeNativeAuthError> {
    refuse_newer_record(store)?;
    let Some(fence) = store.load()? else {
        return Ok(());
    };
    if fence.status() != CredentialStatus::Ready {
        return Ok(());
    }
    let lease = store.acquire_ready(&fence)?;
    decode_current_ready_payload(&fence, lease.payload()).map(drop)
}

#[cfg(not(target_arch = "wasm32"))]
fn decode_current_ready_payload(
    fence: &CredentialFence,
    payload: &SecretBytes,
) -> Result<StoredTokens, ClaudeNativeAuthError> {
    let payload = payload.expose_secret();
    let Ok(current) = serde_json::from_slice::<StoredTokens>(payload) else {
        return Err(match serde_json::from_slice::<StoredVersion>(payload) {
            Ok(stored) if stored.version > STORED_VERSION => {
                ClaudeNativeAuthError::StoredCredentialWrittenByNewerBuild
            }
            Ok(stored) if stored.version < STORED_VERSION => {
                ClaudeNativeAuthError::StoredCredentialFormatRetired
            }
            _ => ClaudeNativeAuthError::InvalidStoredCredential,
        });
    };
    if current.version > STORED_VERSION {
        return Err(ClaudeNativeAuthError::StoredCredentialWrittenByNewerBuild);
    }
    current.validate()?;
    if current.grant_binding != fence.account_binding().as_str() {
        return Err(ClaudeNativeAuthError::InvalidStoredCredential);
    }
    Ok(current)
}

#[cfg(not(target_arch = "wasm32"))]
fn oauth_grant_binding(refresh_token: &str) -> Result<AccountBinding, ClaudeNativeAuthError> {
    let digest = Digest::sha256(
        DigestDomain::ProviderAuthorityBinding,
        1,
        &[
            b"anthropic-claude-oauth-grant-lineage",
            CLAUDE_OAUTH_CLIENT_ID.as_bytes(),
            refresh_token.as_bytes(),
        ],
    )
    .map_err(|_| ClaudeNativeAuthError::InvalidTokenResponse)?;
    AccountBinding::new(format!("grant-{digest}"))
        .map_err(|_| ClaudeNativeAuthError::InvalidTokenResponse)
}

#[cfg(not(target_arch = "wasm32"))]
fn auth_profile_id() -> Result<SubscriptionIntegrationProfileId, ClaudeNativeAuthError> {
    Ok(SubscriptionIntegrationProfileId::new(
        CLAUDE_OAUTH_COMPATIBILITY_PROFILE_ID,
    )?)
}

fn validate_acceptance(
    acceptance: &ClaudeCompatibilityAcceptance,
    now: u64,
) -> Result<(), ClaudeNativeAuthError> {
    if acceptance.accepted_at > now {
        return Err(ClaudeNativeAuthError::CompatibilityInactive);
    }
    Ok(())
}

#[cfg(not(target_arch = "wasm32"))]
fn system_unix_seconds() -> Result<u64, ClaudeNativeAuthError> {
    crate::auth::native_auth::unix_seconds().ok_or(ClaudeNativeAuthError::CompatibilityInactive)
}

#[cfg(not(target_arch = "wasm32"))]
async fn until_flow_deadline<T, F>(
    deadline: Instant,
    operation: F,
) -> Result<T, ClaudeNativeAuthError>
where
    F: Future<Output = Result<T, ClaudeNativeAuthError>>,
{
    let remaining =
        remaining_until(deadline, Instant::now()).ok_or(ClaudeNativeAuthError::LoginExpired)?;
    match tokio::time::timeout(remaining, operation).await {
        Ok(result) => result,
        Err(_) => Err(ClaudeNativeAuthError::LoginExpired),
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn acquire_refresh_permit(
    gate: Option<&Arc<dyn SubscriptionRequestGate>>,
) -> Result<Option<Box<dyn SubscriptionRequestPermit>>, ClaudeNativeAuthError> {
    gate.map(|gate| gate.acquire(SubscriptionRequestClass::AuthRefresh))
        .transpose()
        .map_err(|_| ClaudeNativeAuthError::NotReady)
}

#[cfg(not(target_arch = "wasm32"))]
fn map_pull_body_error(error: PullBodyError) -> ClaudeNativeAuthError {
    match error {
        PullBodyError::TooLarge => ClaudeNativeAuthError::InvalidTokenResponse,
        PullBodyError::Transport => ClaudeNativeAuthError::Transport(None),
    }
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests fail fast on invalid fixtures"
)]
mod tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "offline fixture assertions")]
mod identity_tests;
