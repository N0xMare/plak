//! Shared selected-slot login commit and read-only subscription observation.

use plakous_model::{
    SubscriptionUsageCredentialState, SubscriptionUsageRead, SubscriptionUsageSnapshot,
    SubscriptionUsageUnavailable as Reason, Timestamp,
};
use zeroize::Zeroizing;

#[cfg(not(target_arch = "wasm32"))]
use crate::auth::{
    AccountBinding, CredentialFence, CredentialGeneration, CredentialRecord, CredentialValueError,
    LoginReplacement, PrivateCredentialStore, PrivateStoreError, ReadyCredentialLease,
};
use crate::transport::{HeaderMap, StatusCode};
#[cfg(target_arch = "wasm32")]
use plakous_model::local_runtime::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

pub(crate) type UsageReply = (StatusCode, bool, Zeroizing<Vec<u8>>);

pub(crate) struct UsageRequest {
    headers: HeaderMap,
    checked_at: u64,
    #[cfg(not(target_arch = "wasm32"))]
    local: Option<ReadyCredentialLease>,
}

impl UsageRequest {
    pub(crate) fn custodied(headers: HeaderMap, checked_at: u64) -> Self {
        Self {
            headers,
            checked_at,
            #[cfg(not(target_arch = "wasm32"))]
            local: None,
        }
    }
}

/// Dialects own admission, credential encoding and exact routes. A usage read
/// never claims a refresh, even for expired access: a timeout mid-rotation
/// could leave the selected login quarantined.
pub(crate) trait OAuthDialect {
    #[cfg(not(target_arch = "wasm32"))]
    type LoginError;

    #[cfg(not(target_arch = "wasm32"))]
    fn generation_error(error: CredentialValueError) -> Self::LoginError;

    #[cfg(not(target_arch = "wasm32"))]
    fn persistence_error(error: PrivateStoreError) -> Self::LoginError;

    #[cfg(not(target_arch = "wasm32"))]
    fn save_login(
        store: &PrivateCredentialStore,
        baseline: Option<&CredentialFence>,
        policy: LoginReplacement,
        build: impl FnOnce(CredentialGeneration) -> Result<CredentialRecord, Self::LoginError>,
    ) -> Result<CredentialFence, Self::LoginError> {
        let generation = match baseline {
            Some(fence) => fence.generation().next(),
            None => CredentialGeneration::new(1),
        }
        .map_err(Self::generation_error)?;
        store
            .save_login(baseline, build(generation)?, policy)
            .map_err(Self::persistence_error)
    }

    type Supplement;

    fn usage_now(&self) -> Option<u64> {
        super::unix_seconds()
    }

    /// Keep the dialect's lifecycle guard through the exchange and decode.
    fn admit_usage(&self) -> Result<impl Send + '_, Reason>;

    async fn prepare_usage(&self) -> Result<UsageRequest, Reason>;

    async fn send_usage(
        &self,
        headers: HeaderMap,
        started: Instant,
    ) -> Result<(UsageReply, Self::Supplement), Reason>;

    fn decode_usage(
        body: &[u8],
        observed_at: Timestamp,
        supplement: Self::Supplement,
    ) -> Result<SubscriptionUsageSnapshot, Reason>;

    fn check_expiry(&self, expires_at: u64) -> Result<u64, Reason> {
        let now = self.usage_now().ok_or(Reason::LocalState)?;
        if expires_at <= now {
            return Err(Reason::CredentialState(
                SubscriptionUsageCredentialState::RefreshRequired,
            ));
        }
        Ok(now)
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn selected_for_usage(&self, _account: &AccountBinding) -> bool {
        true
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn local_usage(
        &self,
        local: ReadyCredentialLease,
        expires_at: u64,
        account: &str,
        headers: impl FnOnce() -> Result<HeaderMap, Reason>,
    ) -> Result<UsageRequest, Reason> {
        let checked_at = self.check_expiry(expires_at)?;
        let fence = local.fence();
        if fence.account_binding().as_str() != account
            || !self.selected_for_usage(fence.account_binding())
        {
            return Err(Reason::AccountChanged);
        }
        Ok(UsageRequest {
            headers: headers()?,
            checked_at,
            local: Some(local),
        })
    }

    /// For dialects whose local account binding is also a separate wire field.
    #[cfg(all(
        not(target_arch = "wasm32"),
        any(feature = "openai-native-auth", feature = "xai-native-auth")
    ))]
    fn local_account_usage(
        &self,
        local: ReadyCredentialLease,
        expires_at: u64,
        account: &str,
        token: &str,
        headers: impl FnOnce(crate::transport::HeaderValue, crate::transport::HeaderValue) -> HeaderMap,
    ) -> Result<UsageRequest, Reason> {
        use crate::auth::custody::CredentialField;
        use crate::transport::sensitive_header_value;
        self.local_usage(local, expires_at, account, || {
            let bearer = CredentialField::bearer(token.as_bytes());
            let account = CredentialField::exact(account.as_bytes().to_vec());
            Ok(headers(
                sensitive_header_value(bearer.into_header_bytes())
                    .map_err(|_| Reason::InvalidResponse)?,
                sensitive_header_value(account.into_header_bytes())
                    .map_err(|_| Reason::AccountChanged)?,
            ))
        })
    }

    fn observed_at(&self, fallback: u64) -> Timestamp {
        Timestamp::new(self.usage_now().unwrap_or(fallback), 0)
            .unwrap_or_else(|_| unreachable!("whole Unix seconds are a valid timestamp"))
    }

    async fn read_usage(&self) -> SubscriptionUsageRead {
        let started = Instant::now();
        let unavailable = |reason| SubscriptionUsageRead::Unavailable {
            observed_at: self.observed_at(0),
            reason,
        };
        let _guard = match self.admit_usage() {
            Ok(guard) => guard,
            Err(reason) => return unavailable(reason),
        };
        let request = match self.prepare_usage().await {
            Ok(request) => request,
            Err(reason) => return unavailable(reason),
        };
        let ((status, is_json, body), supplement) =
            match self.send_usage(request.headers, started).await {
                Ok(reply) => reply,
                Err(reason) => return unavailable(reason),
            };
        let observed_at = self.observed_at(request.checked_at);
        #[cfg(not(target_arch = "wasm32"))]
        let held = || {
            request
                .local
                .as_ref()
                .is_none_or(|local| self.selected_for_usage(local.fence().account_binding()))
        };
        let reason = match status.as_u16() {
            401 | 403 => Reason::Unauthorized,
            429 => Reason::RateLimited,
            200 if !is_json => Reason::InvalidResponse,
            #[cfg(not(target_arch = "wasm32"))]
            200 if !held() => Reason::AccountChanged,
            200 => match Self::decode_usage(&body, observed_at, supplement) {
                Ok(snapshot) => return SubscriptionUsageRead::Snapshot(snapshot),
                Err(reason) => reason,
            },
            _ => Reason::ProviderUnavailable,
        };
        SubscriptionUsageRead::Unavailable {
            observed_at,
            reason,
        }
    }
}

#[cfg(all(
    not(target_arch = "wasm32"),
    any(feature = "anthropic-native-auth", feature = "xai-native-auth")
))]
pub(crate) fn usage_reply(
    reply: Result<UsageReply, crate::auth::oauth_orchestrator::AuthBodyError>,
    network_failure: fn(crate::transport::Failure) -> Option<plakous_model::ModelNetworkFailure>,
) -> Result<UsageReply, Reason> {
    use crate::auth::oauth_orchestrator::AuthBodyError;
    reply.map_err(|error| match error {
        AuthBodyError::TooLarge => Reason::InvalidResponse,
        AuthBodyError::Failure(failure) => Reason::Transport(network_failure(failure)),
    })
}
