//! Provider-neutral primitives shared by native subscription adapters.

use plakous_model::{
    ProviderConfigurationError, ProviderSemanticEvidence, SubscriptionUsageCredentialState,
    SubscriptionUsageUnavailable,
};
use serde::Serialize;

use crate::auth::CredentialStatus;

/// Keep the selected generation pinned until the usage response is decoded.
#[cfg(all(
    not(target_arch = "wasm32"),
    any(
        feature = "openai-native-auth",
        feature = "xai-native-auth",
        feature = "anthropic-native-auth"
    )
))]
pub(crate) async fn usage_lease(
    store: &super::PrivateCredentialStore,
) -> Result<super::ReadyCredentialLease, SubscriptionUsageUnavailable> {
    use super::PrivateStoreError as Error;
    use SubscriptionUsageCredentialState as State;
    use SubscriptionUsageUnavailable::{Busy, CredentialState, LocalState, NotConnected};
    store
        .on_disk(super::PrivateCredentialStore::try_current_ready)
        .await
        .map_err(|error| match error {
            Error::StoreBusy => Busy,
            Error::RecordMissing => NotConnected,
            Error::CredentialRevoked => CredentialState(State::Revoked),
            Error::CredentialQuarantined => CredentialState(State::Quarantined),
            Error::CredentialNotReady => CredentialState(State::RefreshRequired),
            Error::WrittenByNewerBuild => CredentialState(State::WrittenByNewerBuild),
            _ => LocalState,
        })
}

#[cfg(any(
    feature = "openai-native-auth",
    all(
        not(target_arch = "wasm32"),
        any(feature = "xai-native-auth", feature = "anthropic-native-auth")
    )
))]
pub(crate) mod oauth;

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
