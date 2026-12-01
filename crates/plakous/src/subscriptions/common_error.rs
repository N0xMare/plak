use super::NativeAuthStatus;

pub(super) fn map_optional_credential_status(
    status: Option<plakous_providers::auth::CredentialStatus>,
) -> NativeAuthStatus {
    status.map_or(NativeAuthStatus::SignedOut, map_credential_status)
}

#[allow(
    clippy::match_same_arms,
    reason = "unknown non-exhaustive lifecycle states fail closed as quarantined"
)]
pub(super) fn map_credential_status(
    status: plakous_providers::auth::CredentialStatus,
) -> NativeAuthStatus {
    match status {
        plakous_providers::auth::CredentialStatus::Ready => NativeAuthStatus::Ready,
        plakous_providers::auth::CredentialStatus::RefreshRequired => {
            NativeAuthStatus::RefreshRequired
        }
        plakous_providers::auth::CredentialStatus::RefreshOutcomeUnknown => {
            NativeAuthStatus::Quarantined
        }
        plakous_providers::auth::CredentialStatus::Revoked => NativeAuthStatus::Revoked,
        _ => NativeAuthStatus::Quarantined,
    }
}
