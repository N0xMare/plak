//! Grok and Claude both issue a paste-complete browser login.
use super::NativeAuthStatus;

macro_rules! paste_login {
    ($login:ty, $error:path, $now:expr) => {
        impl super::login::NativePendingLogin for $login {
            fn keep_signed_in_account(&mut self) {
                self.set_replacement(plakous_providers::auth::LoginReplacement::SameAccount);
            }

            fn validate_remote_input(&self, input: &str) -> Result<(), NativeSubscriptionError> {
                self.validate_authorization_input(input).map_err($error)
            }

            fn instructions(&self) -> super::NativeLoginInstructions<'_> {
                super::NativeLoginInstructions {
                    verification_uri: self.authorization_url(),
                    completion: super::NativeLoginCompletion::AuthorizationCodeOrRedirectUrl,
                    device_code: None,
                }
            }

            fn complete_remote(
                self: Box<Self>,
                consent: super::login::PendingCompatibilityConsent,
                input: &str,
            ) -> Operation<'_, NativeAuthStatus> {
                Box::pin(async move {
                    super::login::complete_pending_with_consent(
                        &consent,
                        || ($now)(&consent),
                        || async move {
                            (*self)
                                .complete(input)
                                .await
                                .map(|status| super::paste::map_credential_status(status.status()))
                                .map_err($error)
                        },
                    )
                    .await
                })
            }
        }
    };
}
pub(super) use paste_login;

// The provider error types are intentionally distinct. Translate the shared
// cases once and keep exceptional store and authentication policies local.
macro_rules! login_error {
    ($error:expr, $($pattern:pat => $result:expr),* $(,)?) => {{
        use plakous_providers::auth::PrivateStoreError as Store;
        use super::NativeSubscriptionError as Refusal;
        match $error {
            AuthError::CompatibilityDrift(reason) => Refusal::CompatibilityDrift {
                provider: Manager::PROVIDER, reason,
            },
            AuthError::CompatibilityNotAccepted => Refusal::AcceptanceRequired,
            AuthError::CompatibilityInactive => Refusal::ProfileInactive,
            AuthError::Store(Store::ForeignProfile) | AuthError::StoredCredentialFormatRetired => Refusal::CredentialProfileChanged,
            AuthError::Store(Store::WrittenByNewerBuild) | AuthError::StoredCredentialWrittenByNewerBuild => Refusal::CredentialWrittenByNewerBuild,
            AuthError::Store(Store::StoreBusy) => Refusal::AccountBusy,
            AuthError::NotLoggedIn | AuthError::NotReady | AuthError::RefreshQuarantined => Refusal::CredentialUnavailable,
            AuthError::Transport(cause) => Refusal::Transport(cause),
            AuthError::HttpRequest(_) => Refusal::Transport(None),
            AuthError::LoginTokenExchange => Refusal::LoginTokenExchange,
            AuthError::LoginAccountVerification => Refusal::LoginAccountVerification,
            AuthError::LoginPersistence => Refusal::LoginPersistence,
            AuthError::InvalidCallback | AuthError::LoginExpired => Refusal::InvalidCallback,
            $($pattern => $result,)*
            AuthError::Store(_) => Refusal::UnsafeStorage,
            _ => Refusal::Internal,
        }
    }};
}
pub(super) use login_error;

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
