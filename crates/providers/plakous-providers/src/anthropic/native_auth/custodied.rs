//! A Claude login a credential custodian holds (spec 01 §7.1): the
//! manager's credential reads answer from the custodian's facts, its
//! `authorization` field is the custodian's, and refresh is the custodian's.
//!
//! The facts and field are read together before each dispatch (the
//! manager's refresh point) and kept for that attempt's synchronous reads;
//! the custodian checks the fence again at injection. The opaque grant
//! binding is the login selection digest's hex, which no wire or persisted
//! value carries.

use std::sync::Arc;

use crate::auth::custody::login::{
    CustodiedAccount, CustodiedError, CustodiedField, CustodiedView, access_expires_at,
    credential_status, opaque_binding, ready_and_not_due, take_field,
};
use crate::auth::custody::{
    AccountFacts, CredentialFields, CustodyError, CustodyStatus, RefreshRequest,
};
use zeroize::Zeroizing;

use super::{AccountBinding, ClaudeNativeAuthError, ClaudeSubscriptionStatus};

/// The wire-identity keys a Claude request body carries (`metadata.user_id`).
pub const CLAUDE_ACCOUNT_UUID_IDENTITY: &str = "claude_account_uuid";
/// The per-install client device id key.
pub const CLAUDE_DEVICE_ID_IDENTITY: &str = "claude_device_id";

/// The credential a Claude OAuth request carries in `authorization`.
pub(in crate::anthropic) enum ClaudeOAuthAccess {
    /// The stored access token, under local custody.
    #[cfg_attr(
        target_arch = "wasm32",
        allow(dead_code, reason = "wasm32 builds only custodied logins")
    )]
    Token(String),
    /// The custodian's exact header value for the attempt's fence.
    Custodied(Arc<Zeroizing<Vec<u8>>>),
}

impl ClaudeOAuthAccess {
    /// The access token, under local custody.
    #[cfg(test)]
    pub(in crate::anthropic) fn token(&self) -> Option<&str> {
        match self {
            Self::Token(token) => Some(token),
            Self::Custodied(_) => None,
        }
    }
}

/// The `authorization` field of Ready facts, for exactly their fence.
pub(super) struct ClaudeAuthorization(CustodiedField);

impl CustodiedView<ClaudeNativeAuthError> for ClaudeAuthorization {
    fn ready(
        _: &AccountFacts,
        fields: &mut CredentialFields,
    ) -> Result<Self, ClaudeNativeAuthError> {
        take_field(fields, "authorization")
            .map(Self)
            .ok_or(ClaudeNativeAuthError::InvalidStoredCredential)
    }
}

impl CustodiedError for ClaudeNativeAuthError {
    fn transport() -> Self {
        Self::Transport(None)
    }

    fn lifecycle(status: CustodyStatus) -> Self {
        match status {
            CustodyStatus::SignedOut => Self::NotLoggedIn,
            CustodyStatus::WrittenByNewerBuild => Self::StoredCredentialWrittenByNewerBuild,
            CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => {
                Self::InvalidStoredCredential
            }
            _ => Self::NotReady,
        }
    }

    fn refused(_: CustodyError) -> Self {
        Self::NotReady
    }
}

/// One Claude login a custodian holds.
pub(super) type ClaudeCustodiedLogin = CustodiedAccount<ClaudeNativeAuthError, ClaudeAuthorization>;

impl ClaudeCustodiedLogin {
    /// The custodian's `IfDue` refresh for the current generation, asked
    /// only when the facts read at `now` (Unix seconds) are not Ready with an
    /// access token outside the refresh skew.
    pub(super) async fn refresh_if_due(
        &self,
        now: u64,
    ) -> Result<AccountFacts, ClaudeNativeAuthError> {
        let facts = self.read().await?;
        let Some(expected) = facts.expected_fence() else {
            return Ok(facts);
        };
        if ready_and_not_due(&facts, now, super::REFRESH_SKEW_SECONDS) {
            return Ok(facts);
        }
        self.refresh(RefreshRequest::IfDue { expected }).await
    }

    /// The custodian's refresh after the provider rejected the current
    /// generation (or `generation`, when given) with HTTP 401.
    pub(super) async fn refresh_after_rejection(
        &self,
        generation: Option<crate::auth::CredentialGeneration>,
    ) -> Result<AccountFacts, ClaudeNativeAuthError> {
        let facts = self.facts();
        let Some(mut rejected) = facts.expected_fence() else {
            return self.read().await;
        };
        if let Some(generation) = generation {
            rejected.generation = generation;
        }
        self.refresh(RefreshRequest::AfterRejection {
            rejected,
            selection_epoch_digest: facts.selection_epoch_digest,
        })
        .await
    }

    /// The status of the kept facts.
    pub(super) fn status(&self) -> Option<ClaudeSubscriptionStatus> {
        let facts = self.facts();
        Some(ClaudeSubscriptionStatus {
            status: credential_status(facts.status)?,
            generation: facts.generation?,
        })
    }

    /// The kept facts, when they are Ready, and their field.
    fn ready(&self) -> Result<(AccountFacts, Option<CustodiedField>), ClaudeNativeAuthError> {
        let (facts, ready) = self.view();
        if facts.status != CustodyStatus::Ready {
            return Err(ClaudeNativeAuthError::lifecycle(facts.status));
        }
        Ok((facts, ready.map(|ready| Arc::clone(&ready.0))))
    }

    /// The kept access-token expiry in Unix seconds.
    pub(super) fn access_expires_at(&self) -> Result<u64, ClaudeNativeAuthError> {
        let (facts, _) = self.ready()?;
        access_expires_at(&facts).ok_or(ClaudeNativeAuthError::NotReady)
    }

    /// Whether the kept facts are Ready.
    pub(super) fn is_ready(&self) -> bool {
        self.facts().status == CustodyStatus::Ready
    }

    /// The kept facts' account UUID, when the custodian reported one.
    pub(super) fn has_account_identity(&self) -> bool {
        self.facts()
            .wire_identity
            .contains_key(CLAUDE_ACCOUNT_UUID_IDENTITY)
    }

    /// The kept facts' dispatch credential, generation, grant binding and
    /// request identity.
    pub(super) fn identity_credentials(
        &self,
    ) -> Result<
        (
            (ClaudeOAuthAccess, u64, AccountBinding),
            crate::anthropic::ClaudeOAuthRequestIdentity,
        ),
        ClaudeNativeAuthError,
    > {
        let (facts, field) = self.ready()?;
        let field = field.ok_or(ClaudeNativeAuthError::NotReady)?;
        let generation = facts.generation.ok_or(ClaudeNativeAuthError::NotReady)?;
        let grant = facts
            .selection_epoch_digest
            .ok_or(ClaudeNativeAuthError::NotReady)?;
        let grant = opaque_binding(grant).ok_or(ClaudeNativeAuthError::InvalidStoredCredential)?;
        let account = facts
            .wire_identity
            .get(CLAUDE_ACCOUNT_UUID_IDENTITY)
            .ok_or(ClaudeNativeAuthError::AccountIdentityUnavailable)?;
        let device = facts
            .wire_identity
            .get(CLAUDE_DEVICE_ID_IDENTITY)
            .ok_or(ClaudeNativeAuthError::AccountIdentityUnavailable)?;
        let identity = crate::anthropic::ClaudeOAuthRequestIdentity::new(
            crate::anthropic::ClaudeAccountUuid::new(account.clone())
                .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?,
            crate::anthropic::ClaudeClientDeviceId::new(device.clone())
                .map_err(|_| ClaudeNativeAuthError::InvalidStoredCredential)?,
        );
        Ok((
            (ClaudeOAuthAccess::Custodied(field), generation.get(), grant),
            identity,
        ))
    }

    /// The kept field, for a control-plane read.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn field(&self) -> Option<CustodiedField> {
        self.ready().ok().and_then(|(_, field)| field)
    }
}
