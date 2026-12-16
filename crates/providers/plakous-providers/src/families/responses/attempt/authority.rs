use super::{CredentialGenerationFingerprint, Digest, HeaderName, ResponsesAttemptBuildError};

/// One exact route credential, plus the account binding on account-scoped routes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResponsesCredentialAuthority {
    pub generation: CredentialGenerationFingerprint,
    pub account: Option<Digest>,
}

impl ResponsesCredentialAuthority {
    #[must_use]
    pub const fn new(generation: CredentialGenerationFingerprint) -> Self {
        Self {
            generation,
            account: None,
        }
    }
}

pub(super) fn validate_header_authority(
    bindings: &[ResponsesHeaderBinding],
    authority: &ResponsesCredentialAuthority,
) -> Result<(), ResponsesAttemptBuildError> {
    let mut credential = false;
    let mut account = None;
    for binding in bindings {
        match binding {
            ResponsesHeaderBinding::CredentialSecret { .. } if !credential => credential = true,
            ResponsesHeaderBinding::AccountSecret { authority, .. }
                if account.is_none() && authority.version() != 0 =>
            {
                account = Some(*authority);
            }
            ResponsesHeaderBinding::PublicExact { .. }
            | ResponsesHeaderBinding::CredentialMarkerExact { .. } => {}
            _ => return Err(ResponsesAttemptBuildError::Binding),
        }
    }
    if credential && account == authority.account {
        Ok(())
    } else {
        Err(ResponsesAttemptBuildError::Binding)
    }
}

/// Complete closed semantic classification for one immutable request header.
#[derive(Clone, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ResponsesHeaderBinding {
    /// A non-secret wire value pinned exactly by the dialect.
    PublicExact {
        /// Exact header name.
        name: HeaderName,
        /// Exact canonical public bytes expected on the request.
        value: Vec<u8>,
    },
    /// A non-secret exact routing marker whose presence is authorized by one
    /// credential. This covers provider headers whose names look secret
    /// (for example, contain `token`) while their pinned value is public.
    CredentialMarkerExact {
        /// Exact header name.
        name: HeaderName,
        /// Exact canonical public bytes expected on the request.
        value: Vec<u8>,
    },
    /// A credential-bearing value bound without hashing credential bytes.
    CredentialSecret {
        /// Exact header name.
        name: HeaderName,
    },
    /// An account-bearing value bound by a distinct non-secret authority digest.
    AccountSecret {
        /// Exact header name.
        name: HeaderName,
        /// Non-secret exact account-authority fingerprint.
        authority: Digest,
    },
}

impl ResponsesHeaderBinding {
    pub(super) const fn name(&self) -> &HeaderName {
        match self {
            Self::PublicExact { name, .. }
            | Self::CredentialMarkerExact { name, .. }
            | Self::CredentialSecret { name, .. }
            | Self::AccountSecret { name, .. } => name,
        }
    }
}

pub(super) fn header_name_requires_secret(name: &HeaderName) -> bool {
    let name = name.as_str();
    name.contains("authorization")
        || name.contains("api-key")
        || name.contains("apikey")
        || name.contains("token")
        || name.contains("cookie")
        || name.contains("account")
}
