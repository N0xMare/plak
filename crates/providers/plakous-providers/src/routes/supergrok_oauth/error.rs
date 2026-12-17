//! Redaction-safe `SuperGrok` authentication errors.

use crate::auth::custody::{CustodyError, CustodyStatus};

/// Redaction-safe native authentication failure.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum XaiNativeAuthError {
    /// The provider no longer serves the compiled subscription contract.
    #[error("{}", .0.message("Grok"))]
    CompatibilityDrift(crate::auth::CompatibilityDrift),
    /// Transient model lookup retries exhausted their bounded budget.
    #[error(transparent)]
    Lookup(crate::dispatch::lookup::LookupError),
    /// The caller did not explicitly accept the exact pinned revision.
    #[error("the exact xAI compatibility profile was not accepted")]
    CompatibilityNotAccepted,
    /// The pinned compatibility profile is inactive or the clock is invalid.
    #[error("the pinned xAI compatibility profile is inactive")]
    CompatibilityInactive,
    /// Required local randomness was unavailable.
    #[error("secure randomness is unavailable")]
    RandomnessUnavailable,
    /// The selected slot has no credential.
    #[error("the selected xAI slot is not logged in")]
    NotLoggedIn,
    /// The selected slot is not Ready.
    #[error("the selected xAI credential is not ready")]
    NotReady,
    /// The callback was malformed or failed correlation.
    #[error("the xAI OAuth callback is invalid")]
    InvalidCallback,
    /// The login expired.
    #[error("the xAI login expired")]
    LoginExpired,
    /// The resource owner denied authorization.
    #[error("xAI authorization was denied")]
    AuthorizationDenied,
    /// The login token exchange failed.
    #[error("the xAI login token exchange failed")]
    LoginTokenExchange,
    /// The login could not resolve trusted signing keys.
    #[error("the xAI login signing-key verification failed")]
    LoginSigningKeys,
    /// The login could not verify the provider account.
    #[error("the xAI login account verification failed")]
    LoginAccountVerification,
    /// A verified login could not be committed durably.
    #[error("the xAI login credential could not be persisted")]
    LoginPersistence,
    /// The login would have replaced the signed-in provider account.
    #[error("the xAI login would replace the signed-in account")]
    AccountReplacementRefused,
    /// The token or `UserInfo` subject changed account.
    #[error("the xAI OAuth account changed")]
    AccountChanged,
    /// The login selection changed since a route was captured.
    #[error("the selected xAI login changed")]
    SelectionChanged,
    /// Stored opaque provider data was malformed or foreign.
    #[error("the stored xAI credential is invalid")]
    InvalidStoredCredential,
    /// The stored credential was written in a format this build no longer reads.
    #[error("the stored xAI credential format is retired; log in again")]
    StoredCredentialFormatRetired,
    /// A newer build wrote the stored credential.
    #[error("the stored xAI credential was written by a newer build")]
    StoredCredentialWrittenByNewerBuild,
    /// The fresh account-scoped catalog did not admit the exact model.
    #[error("the exact xAI subscription model is not available in a fresh catalog")]
    CatalogUnavailable,
    /// The caller requested an alias or a model outside the enrollment.
    #[error("the requested xAI subscription model is not exactly admitted")]
    RequestedModelNotAdmitted,
    /// Refresh entered durable Unknown and cannot be retried automatically.
    #[error("the xAI refresh outcome is quarantined")]
    RefreshQuarantined,
    /// A credential custodian holds this login, so a local-store operation
    /// (login, logout, revoke) is refused.
    #[error("a credential custodian holds this xAI login")]
    Custodied,
    /// A fixed request could not be constructed, or a shared manager was
    /// reconfigured.
    #[error("the fixed xAI authentication request is invalid")]
    Request,
    /// The fixed authentication exchange failed.
    #[error("the xAI authentication exchange failed")]
    Transport(Option<plakous_model::ModelNetworkFailure>),
    /// The provider rejected the fixed authentication exchange.
    #[error("xAI rejected the authentication exchange with HTTP {0}")]
    HttpStatus(u16),
    /// Private selected-slot storage failed.
    #[cfg(not(target_arch = "wasm32"))]
    #[error(transparent)]
    Store(#[from] crate::auth::PrivateStoreError),
    /// Fixed request construction failed.
    #[error(transparent)]
    HttpRequest(#[from] crate::transport::RequestError),
    /// The resolved model could not be built.
    #[error("the xAI subscription model could not be resolved")]
    Model,
    /// Neutral identity construction failed.
    #[error(transparent)]
    Identity(#[from] plakous_model::IdentityError),
}

impl XaiNativeAuthError {
    /// The refusal of a login in `status`.
    pub(super) const fn of_status(status: CustodyStatus) -> Self {
        match status {
            CustodyStatus::SignedOut | CustodyStatus::Revoked => Self::NotLoggedIn,
            CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => {
                Self::StoredCredentialFormatRetired
            }
            CustodyStatus::WrittenByNewerBuild => Self::StoredCredentialWrittenByNewerBuild,
            CustodyStatus::Quarantined => Self::RefreshQuarantined,
            _ => Self::NotReady,
        }
    }
}

impl From<CustodyError> for XaiNativeAuthError {
    fn from(error: CustodyError) -> Self {
        match error {
            CustodyError::NotReady { facts } => Self::of_status(facts.status),
            CustodyError::FenceMoved { .. } => Self::SelectionChanged,
            CustodyError::AccountChanged => Self::AccountChanged,
            CustodyError::Unavailable | CustodyError::Busy { .. } => Self::Transport(None),
            CustodyError::Store => Self::InvalidStoredCredential,
            _ => Self::NotReady,
        }
    }
}

impl From<crate::oauth::catalog::CatalogError> for XaiNativeAuthError {
    fn from(error: crate::oauth::catalog::CatalogError) -> Self {
        use crate::oauth::catalog::CatalogError;
        match error {
            CatalogError::Drift(reason) => Self::CompatibilityDrift(reason),
            CatalogError::Changed => Self::SelectionChanged,
            CatalogError::Missing => Self::RequestedModelNotAdmitted,
            _ => Self::CatalogUnavailable,
        }
    }
}
