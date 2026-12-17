//! The shared core of a subscription login a credential custodian holds
//! (spec 01 §7.1): the slot at its custodian and the latest facts kept for a
//! manager's synchronous checks.
//!
//! Every observation and refresh answers fresh facts and keeps them; the
//! custodian checks the fence again when it injects the fields.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex, PoisonError};

use super::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodySlot, CustodyStatus,
    ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::auth::{AccountBinding, CredentialStatus};

/// How a provider manager's error names a custodian's refusal.
pub(crate) trait CustodiedError: Sized {
    /// The custodian could not be reached, or is busy.
    fn transport() -> Self;

    /// The login is in `status`, which a dispatch cannot use.
    fn lifecycle(status: CustodyStatus) -> Self;

    /// Any other refusal.
    fn refused(error: CustodyError) -> Self;

    /// A custodian refusal as this error.
    fn from_custody(error: CustodyError) -> Self {
        match error {
            CustodyError::Unavailable | CustodyError::Busy { .. } => Self::transport(),
            CustodyError::NotReady { facts } => Self::lifecycle(facts.status),
            other => Self::refused(other),
        }
    }
}

/// One subscription login a custodian holds.
pub(crate) struct CustodiedAccount<E> {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    kept: Mutex<AccountFacts>,
    error: PhantomData<fn() -> E>,
}

impl<E: CustodiedError> CustodiedAccount<E> {
    /// Opens `slot` at `custodian` with one read.
    pub(crate) async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
    ) -> Result<Self, E> {
        let facts = custodian.facts(&slot).await.map_err(E::from_custody)?;
        Ok(Self {
            custodian,
            slot,
            kept: Mutex::new(facts),
            error: PhantomData,
        })
    }

    fn keep(&self, facts: AccountFacts) -> AccountFacts {
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = facts.clone();
        facts
    }

    /// The kept facts.
    pub(crate) fn facts(&self) -> AccountFacts {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Current facts, read fresh and kept.
    pub(crate) async fn observe(&self) -> Result<AccountFacts, E> {
        let facts = self
            .custodian
            .facts(&self.slot)
            .await
            .map_err(E::from_custody)?;
        Ok(self.keep(facts))
    }

    /// One refresh by the custodian, then its facts, kept.
    pub(crate) async fn refresh(&self, request: RefreshRequest) -> Result<AccountFacts, E> {
        let facts = self
            .custodian
            .refresh(&self.slot, request)
            .await
            .map_err(E::from_custody)?;
        Ok(self.keep(facts))
    }

    /// The custodian's fields for one request prepared against `expected`.
    pub(crate) async fn fields(&self, expected: &ExpectedFence) -> Result<CredentialFields, E> {
        self.custodian
            .fields(&self.slot, expected)
            .await
            .map_err(E::from_custody)
    }
}

/// The store lifecycle of a custodied status, when it has one.
pub(crate) const fn credential_status(status: CustodyStatus) -> Option<CredentialStatus> {
    match status {
        CustodyStatus::Ready => Some(CredentialStatus::Ready),
        CustodyStatus::RefreshRequired => Some(CredentialStatus::RefreshRequired),
        CustodyStatus::Refreshing | CustodyStatus::Quarantined => {
            Some(CredentialStatus::RefreshOutcomeUnknown)
        }
        CustodyStatus::Revoked => Some(CredentialStatus::Revoked),
        _ => None,
    }
}

/// The offline lifecycle a custodied status reports.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) const fn offline_lifecycle(
    status: CustodyStatus,
) -> crate::auth::OfflineCredentialLifecycle {
    use crate::auth::OfflineCredentialLifecycle as Lifecycle;
    match status {
        CustodyStatus::SignedOut => Lifecycle::SignedOut,
        CustodyStatus::Ready => Lifecycle::Ready,
        CustodyStatus::RefreshRequired => Lifecycle::RefreshRequired,
        CustodyStatus::Refreshing => Lifecycle::Refreshing,
        CustodyStatus::Quarantined => Lifecycle::Quarantined,
        CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => Lifecycle::LoginRequired,
        CustodyStatus::WrittenByNewerBuild => Lifecycle::WrittenByNewerBuild,
        CustodyStatus::Revoked => Lifecycle::Revoked,
    }
}

/// The access-token expiry of `facts`, in Unix seconds.
pub(crate) fn access_expires_at(facts: &AccountFacts) -> Option<u64> {
    facts.access_expires_at_unix_ms.map(|ms| ms / 1000)
}

/// Whether `facts` are Ready with an access token that expires after
/// `lead_seconds` from `now` (Unix seconds): an `IfDue` refresh would only
/// answer them again, so a caller sends none.
pub(crate) fn ready_and_not_due(facts: &AccountFacts, now: u64, lead_seconds: u64) -> bool {
    facts.status == CustodyStatus::Ready
        && facts.expected_fence().is_some()
        && access_expires_at(facts)
            .is_some_and(|expires| expires > now.saturating_add(lead_seconds))
}

/// The opaque binding a custodied identity digest stands for: its hex, which
/// no wire or persisted value carries.
pub(crate) fn opaque_binding(digest: IdentityDigest) -> Option<AccountBinding> {
    AccountBinding::new(digest.to_hex()).ok()
}

/// A custodied identity digest as the route binding digest of `version`.
pub(crate) fn binding_digest(
    digest: IdentityDigest,
    version: u32,
) -> Option<plakous_model::Digest> {
    plakous_model::Digest::from_sha256_bytes(
        plakous_model::DigestDomain::ModelBinding,
        version,
        *digest.as_bytes(),
    )
    .ok()
}

impl<E> std::fmt::Debug for CustodiedAccount<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CustodiedAccount(<custodied>)")
    }
}
