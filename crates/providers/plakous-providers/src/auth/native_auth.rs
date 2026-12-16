//! Provider-neutral primitives shared by native subscription adapters.

use plakous_model::{
    ProviderConfigurationError, ProviderSemanticEvidence, SubscriptionUsageCredentialState,
    SubscriptionUsageUnavailable,
};
use serde::Serialize;

use crate::auth::CredentialStatus;

/// Only a settled Unknown is quarantined. Keep the exact shared lease alive
/// across the read rather than reacquiring its record lock after the exchange.
#[cfg(all(
    not(target_arch = "wasm32"),
    any(
        feature = "openai-native-auth",
        feature = "xai-native-auth",
        feature = "anthropic-native-auth"
    )
))]
pub(crate) fn usage_lease(
    store: &super::PrivateCredentialStore,
) -> Result<(super::CredentialFence, super::ReadyCredentialLease), SubscriptionUsageUnavailable> {
    use SubscriptionUsageUnavailable::{Busy, LocalState, NotConnected};
    let fence = store
        .try_load()
        .map_err(|error| match error {
            super::PrivateStoreError::StoreBusy => Busy,
            _ => LocalState,
        })?
        .ok_or(NotConnected)?;
    if fence.status() == CredentialStatus::RefreshOutcomeUnknown
        && !store
            .refresh_outcome_settled(&fence)
            .map_err(|_| LocalState)?
    {
        return Err(Busy);
    }
    if let Some(reason) = usage_credential_refusal(fence.status()) {
        return Err(reason);
    }
    let lease = store
        .try_acquire_ready(&fence)
        .map_err(|_| LocalState)?
        .ok_or(Busy)?;
    Ok((fence, lease))
}

#[cfg(any(
    feature = "openai-native-auth",
    all(
        not(target_arch = "wasm32"),
        any(feature = "xai-native-auth", feature = "anthropic-native-auth")
    )
))]
pub(crate) fn usage_reply(
    observed_at: plakous_model::Timestamp,
    status: u16,
    is_json: bool,
    held: impl FnOnce() -> bool,
    decode: impl FnOnce() -> Result<
        plakous_model::SubscriptionUsageSnapshot,
        SubscriptionUsageUnavailable,
    >,
) -> plakous_model::SubscriptionUsageRead {
    use SubscriptionUsageUnavailable as Reason;
    use plakous_model::SubscriptionUsageRead;
    let reason = match status {
        401 | 403 => Reason::Unauthorized,
        429 => Reason::RateLimited,
        200 if !is_json => Reason::InvalidResponse,
        200 if !held() => Reason::AccountChanged,
        200 => match decode() {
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

/// Names the exact local refusal for a record that is not Ready; `None` means
/// the record is Ready and the read may proceed to lease it.
#[must_use]
pub const fn usage_credential_refusal(
    status: CredentialStatus,
) -> Option<SubscriptionUsageUnavailable> {
    match status {
        CredentialStatus::Ready => None,
        CredentialStatus::RefreshRequired => Some(SubscriptionUsageUnavailable::CredentialState(
            SubscriptionUsageCredentialState::RefreshRequired,
        )),
        CredentialStatus::RefreshOutcomeUnknown => {
            Some(SubscriptionUsageUnavailable::CredentialState(
                SubscriptionUsageCredentialState::Quarantined,
            ))
        }
        CredentialStatus::Revoked => Some(SubscriptionUsageUnavailable::CredentialState(
            SubscriptionUsageCredentialState::Revoked,
        )),
    }
}

/// Encodes the adapter-owned semantic projection without changing its JSON shape.
///
/// # Errors
///
/// Returns the same identity error for invalid serialization or evidence.
pub fn semantic_provider_evidence(
    revision: u32,
    projection: &impl Serialize,
) -> Result<ProviderSemanticEvidence, ProviderConfigurationError> {
    let bytes = serde_json::to_vec(projection).map_err(|_| ProviderConfigurationError::Identity)?;
    ProviderSemanticEvidence::new(revision, bytes)
}

/// The current Unix time in whole seconds: the system clock natively, the
/// host scope's clock on wasm32. `None` before the epoch or outside a host
/// scope.
#[must_use]
pub fn unix_seconds() -> Option<u64> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_secs())
    }
    #[cfg(target_arch = "wasm32")]
    {
        plakous_model::local_runtime::wall_now().map(plakous_model::Timestamp::seconds)
    }
}
