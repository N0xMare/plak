use super::Error;

/// A route or binding configuration failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ConfigError {
    /// A required configuration value was empty.
    #[error("{0} cannot be empty")]
    EmptyField(&'static str),
    /// An endpoint was not a credential-safe HTTPS origin.
    #[error("endpoint must be an HTTPS origin without credentials, path, query, or fragment")]
    InvalidOrigin,
    /// The first-party Platform route was assigned a non-OpenAI origin.
    #[error("first-party OpenAI Platform route requires the official API origin")]
    NonOfficialPlatformOrigin,
    /// The direct subscription route was assigned a non-ChatGPT origin.
    #[error("direct Codex subscription route requires the official ChatGPT origin")]
    NonOfficialCodexSubscriptionOrigin,
    /// A credential reference used an unsupported or unsafe shape.
    #[error("credential reference must be a bounded application identifier")]
    InvalidCredentialReference,
    /// A credential authority used an unsupported or unsafe shape.
    #[error("credential authority must be a bounded application identifier")]
    InvalidCredentialAuthority,
    /// An explicit project identifier was empty, oversized, or non-ASCII.
    #[error("OpenAI project identifier must be nonempty, bounded, ASCII text")]
    InvalidProjectId,
    /// A local execution fixture was not exact HTTPS loopback with an explicit port.
    #[error("OpenAI local fixture origin must be HTTPS loopback with an explicit port")]
    NonLocalFixtureOrigin,
    /// Fixture-only capacity or measurement authority could not be sealed.
    #[error("OpenAI local fixture context authority is invalid")]
    LocalFixtureContext,
}

/// A redaction-safe credential resolution error.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum AuthError {
    /// No current credential exists for the configured source.
    #[error("configured credential is unavailable")]
    Unavailable,
    /// The credential is not authorized for the route origin or audience.
    #[error("credential is not authorized for the configured route binding")]
    BindingMismatch,
    /// This physical request already spent its single credential-resolution allowance.
    #[error("subscription authorization was already resolved for this physical request")]
    AuthorizationAlreadyResolved,
    /// Refresh or source access failed without exposing secret details.
    #[error("credential source failed")]
    SourceFailure,
    /// The credential's authority or custodian could not be reached.
    #[error("credential authority could not be reached")]
    Unreachable,
    /// The turn-scoped inference input bound rejected this request body.
    #[error("subscription inference input bound was exceeded")]
    InferenceInputLimit,
    /// Inference class, thread scope, or classified allowance was unavailable.
    #[error("subscription inference reserved {reserved} of allowance {allowance}")]
    InferenceClassLimit {
        /// Reservations already charged, including abandoned permits.
        reserved: u32,
        /// Immutable inference-class allowance.
        allowance: u32,
    },
}

impl From<crate::auth::api_key::ApiKeyError> for AuthError {
    fn from(error: crate::auth::api_key::ApiKeyError) -> Self {
        match error {
            crate::auth::api_key::ApiKeyError::BindingMismatch => Self::BindingMismatch,
            crate::auth::api_key::ApiKeyError::Unavailable => Self::Unavailable,
            crate::auth::api_key::ApiKeyError::Unreachable => Self::Unreachable,
            _ => Self::SourceFailure,
        }
    }
}
