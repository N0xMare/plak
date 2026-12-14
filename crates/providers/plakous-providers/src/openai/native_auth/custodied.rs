//! A Codex login a credential custodian holds (spec 01 §7.1): the manager's
//! credential reads answer from the custodian's facts, its credential
//! headers are the custodian's fields, and refresh is the custodian's.
//!
//! The facts' identity digests are the exact bytes a direct-custody route
//! binds, so a session bound to the login revalidates unchanged. The
//! manager's opaque account binding is the account digest's hex, which no
//! wire or persisted value carries.

use crate::auth::custody::login::{
    CustodiedAccount, CustodiedError, access_expires_at, binding_digest, credential_status,
    offline_lifecycle, opaque_binding,
};
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CustodyError, CustodySlot, CustodyStatus, ExpectedFence,
    IdentityDigest, RefreshRequest,
};

use super::{
    AccountBinding, Arc, AuthProfileId, CodexCredentialStatus, CredentialFence, CredentialStatus,
    Digest, HeaderValue, NativeCodexAuthError, OPENAI_CODEX_COMPATIBILITY_PROFILE_ID,
    sensitive_header_value,
};

/// The Ready state of a custodied login, as one prepared request uses it.
pub(super) struct CustodiedReady {
    pub(super) fence: CredentialFence,
    pub(super) expected: ExpectedFence,
    pub(super) selection_epoch: Digest,
    pub(super) access_expires_at: u64,
}

/// One Codex login a custodian holds.
pub(super) struct CustodiedLogin {
    account_facts: CustodiedAccount<NativeCodexAuthError>,
    /// The route account fingerprint, fixed when the manager opened.
    pub(super) account: Digest,
    /// The credential authority, fixed when the manager opened.
    pub(super) authority: Digest,
    /// The opaque account binding of [`Self::account`].
    pub(super) binding: AccountBinding,
}

fn route_digest(value: IdentityDigest, version: u32) -> Result<Digest, NativeCodexAuthError> {
    binding_digest(value, version).ok_or(NativeCodexAuthError::Validation)
}

fn opaque(account: IdentityDigest) -> Result<AccountBinding, NativeCodexAuthError> {
    opaque_binding(account).ok_or(NativeCodexAuthError::Validation)
}

impl CustodiedError for NativeCodexAuthError {
    fn transport() -> Self {
        Self::Transport(None)
    }

    fn lifecycle(status: CustodyStatus) -> Self {
        match status {
            CustodyStatus::LoginRequired => Self::LoginRequired,
            CustodyStatus::ProfileChanged => Self::ProfileChanged,
            CustodyStatus::WrittenByNewerBuild => Self::WrittenByNewerBuild,
            _ => Self::Unavailable,
        }
    }

    fn refused(error: CustodyError) -> Self {
        match error {
            CustodyError::AccountChanged => Self::AccountChanged,
            CustodyError::Store => Self::Store,
            _ => Self::Unavailable,
        }
    }
}

fn lifecycle_error(status: CustodyStatus) -> NativeCodexAuthError {
    NativeCodexAuthError::lifecycle(status)
}

impl CustodiedLogin {
    /// Opens `slot` at `custodian`: one facts read naming the login's
    /// account and credential authority.
    pub(super) async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
    ) -> Result<Self, NativeCodexAuthError> {
        let account_facts = CustodiedAccount::open(custodian, slot).await?;
        let facts = account_facts.facts();
        let (Some(account), Some(authority)) = (facts.account_binding, facts.credential_authority)
        else {
            return Err(lifecycle_error(facts.status));
        };
        Ok(Self {
            account: route_digest(account, 1)?,
            authority: route_digest(authority, 1)?,
            binding: opaque(account)?,
            account_facts,
        })
    }

    /// Current facts, read fresh.
    pub(super) async fn facts(&self) -> Result<AccountFacts, NativeCodexAuthError> {
        self.account_facts.observe().await
    }

    fn last(&self) -> AccountFacts {
        self.account_facts.facts()
    }

    /// The fence of `facts`, in the manager's vocabulary.
    fn fence_of(facts: &AccountFacts) -> Result<CredentialFence, NativeCodexAuthError> {
        let status =
            credential_status(facts.status).ok_or_else(|| lifecycle_error(facts.status))?;
        let (Some(account), Some(generation)) = (facts.account_binding, facts.generation) else {
            return Err(NativeCodexAuthError::Unavailable);
        };
        Ok(CredentialFence::new(
            AuthProfileId::new(OPENAI_CODEX_COMPATIBILITY_PROFILE_ID)
                .map_err(|_| NativeCodexAuthError::Validation)?,
            opaque(account)?,
            generation,
            status,
        ))
    }

    /// The current fence, read fresh.
    pub(super) async fn load_fence(&self) -> Result<CredentialFence, NativeCodexAuthError> {
        Self::fence_of(&self.facts().await?)
    }

    /// The fence of the latest facts, for a synchronous check.
    pub(super) fn last_fence(&self) -> Result<CredentialFence, NativeCodexAuthError> {
        Self::fence_of(&self.last())
    }

    /// The lifecycle of the latest facts.
    pub(super) fn last_status(&self) -> CodexCredentialStatus {
        offline_lifecycle(self.last().status)
    }

    /// The access-token expiry of the latest Ready facts, in Unix seconds.
    pub(super) fn last_access_expires_at(&self) -> Result<u64, NativeCodexAuthError> {
        let facts = self.last();
        if facts.status != CustodyStatus::Ready {
            return Err(NativeCodexAuthError::Unavailable);
        }
        access_expires_at(&facts).ok_or(NativeCodexAuthError::Unavailable)
    }

    fn ready_of(facts: &AccountFacts) -> Result<CustodiedReady, NativeCodexAuthError> {
        let fence = Self::fence_of(facts)?;
        if fence.status() != CredentialStatus::Ready {
            return Err(NativeCodexAuthError::Unavailable);
        }
        let expected = facts
            .expected_fence()
            .ok_or(NativeCodexAuthError::Unavailable)?;
        let selection_epoch = route_digest(
            facts
                .selection_epoch_digest
                .ok_or(NativeCodexAuthError::Unavailable)?,
            2,
        )?;
        let access_expires_at =
            access_expires_at(facts).ok_or(NativeCodexAuthError::Unavailable)?;
        Ok(CustodiedReady {
            fence,
            expected,
            selection_epoch,
            access_expires_at,
        })
    }

    /// The current Ready state, read fresh. While a claimed refresh is in
    /// flight, the custodian's `IfDue` answers once it has settled.
    pub(super) async fn ready(&self) -> Result<CustodiedReady, NativeCodexAuthError> {
        Self::ready_of(&self.account_facts.read().await?)
    }

    /// The Ready state of the facts the last read or refresh settled, for a
    /// check that runs right after an `IfDue` refresh under the same
    /// lifecycle lock; the custodian checks the fence again at injection.
    pub(super) fn settled_ready(&self) -> Result<CustodiedReady, NativeCodexAuthError> {
        Self::ready_of(&self.last())
    }

    /// The custodian's fence for `fence`, a fence of this login's facts.
    pub(super) fn expected(fence: &CredentialFence) -> Result<ExpectedFence, NativeCodexAuthError> {
        Ok(ExpectedFence {
            account_binding: IdentityDigest::from_hex(fence.account_binding().as_str())
                .ok_or(NativeCodexAuthError::AccountChanged)?,
            generation: fence.generation(),
        })
    }

    /// The `authorization` and `chatgpt-account-id` values of one request
    /// prepared against `expected`.
    pub(super) async fn fields(
        &self,
        expected: &ExpectedFence,
    ) -> Result<(HeaderValue, HeaderValue), NativeCodexAuthError> {
        let mut fields = self.account_facts.fields(expected).await?;
        let mut value = |name: &str| {
            let field = fields.take(name).ok_or(NativeCodexAuthError::Validation)?;
            sensitive_header_value(field.into_header_bytes())
                .map_err(|_| NativeCodexAuthError::Validation)
        };
        Ok((value("authorization")?, value("chatgpt-account-id")?))
    }

    /// One refresh by the custodian, then the facts it answers with.
    pub(super) async fn refresh(
        &self,
        request: RefreshRequest,
    ) -> Result<AccountFacts, NativeCodexAuthError> {
        self.account_facts.refresh(request).await
    }

    /// The custodian's facts as this login's Ready state after a refresh,
    /// held to the account (and, when given, the login selection) the
    /// caller expected.
    pub(super) fn after_refresh(
        &self,
        facts: &AccountFacts,
        selection_epoch: Option<Digest>,
    ) -> Result<(), NativeCodexAuthError> {
        if facts.account_binding.map(|digest| *digest.as_bytes()) != Some(*self.account.bytes()) {
            return Err(NativeCodexAuthError::AccountChanged);
        }
        let ready = Self::ready_of(facts)?;
        if selection_epoch.is_some_and(|epoch| epoch != ready.selection_epoch) {
            return Err(NativeCodexAuthError::SelectionChanged);
        }
        Ok(())
    }
}

impl std::fmt::Debug for CustodiedLogin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CustodiedLogin(<custodied>)")
    }
}
