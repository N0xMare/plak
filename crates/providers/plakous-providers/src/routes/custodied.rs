//! A subscription login a credential gateway holds, as the custodian its
//! route dispatches through (spec 01 §7.1): the slot at its custodian, the
//! latest facts kept for a manager's synchronous checks, and an `IfDue`
//! refresh answered locally while the token is not due. Every observation
//! and refresh answers fresh facts and keeps them; the custodian checks the
//! fence again when it injects the fields.

use std::sync::{Arc, Mutex, PoisonError};

use plakous_model::Clock;

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::oauth::OAuthProvider;

/// One subscription login a custodian holds.
pub(crate) struct CustodiedAccount {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    kept: Mutex<AccountFacts>,
}

impl CustodiedAccount {
    /// Opens `slot` at `custodian` with one read.
    pub(crate) async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
    ) -> Result<Self, CustodyError> {
        let facts = custodian.facts(&slot).await?;
        Ok(Self {
            custodian,
            slot,
            kept: Mutex::new(facts),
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
    pub(crate) async fn observe(&self) -> Result<AccountFacts, CustodyError> {
        Ok(self.keep(self.custodian.facts(&self.slot).await?))
    }

    /// One refresh by the custodian, then its facts, kept.
    async fn refresh(&self, request: RefreshRequest) -> Result<AccountFacts, CustodyError> {
        Ok(self.keep(self.custodian.refresh(&self.slot, request).await?))
    }
}

impl std::fmt::Debug for CustodiedAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CustodiedAccount(<custodied>)")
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

pub(crate) struct Remote {
    pub(crate) account: CustodiedAccount,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) provider: &'static dyn OAuthProvider,
}

impl CredentialCustodian for Remote {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let facts = self.account.facts();
            if &facts.slot != slot {
                return Err(CustodyError::UnknownAccount);
            }
            Ok(facts)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let facts = self.facts(slot).await?;
            if let RefreshRequest::IfDue { expected } = request
                && facts.expected_fence() == Some(expected)
                && ready_and_not_due(
                    &facts,
                    self.clock.now().seconds(),
                    self.provider.refresh_lead().as_secs(),
                )
            {
                return Ok(facts);
            }
            self.account.refresh(request).await
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            self.account
                .custodian
                .fields(&self.account.slot, expected)
                .await
        })
    }
}

/// A login dispatches only while its catalog receipt continues.
pub(crate) struct AdmittedLogin {
    pub(crate) custodian: Arc<dyn CredentialCustodian>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) receipt: crate::oauth::catalog::Receipt,
    /// Dispatch only the bearer, for a route whose other credential fields
    /// belong to its catalog and usage reads alone.
    pub(crate) bearer_only: bool,
}
impl AdmittedLogin {
    fn check(&self, facts: AccountFacts) -> Result<AccountFacts, CustodyError> {
        if self.receipt.continues(&facts, self.clock.now().seconds()) {
            Ok(facts)
        } else {
            Err(CustodyError::AccountChanged)
        }
    }
}
impl CredentialCustodian for AdmittedLogin {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.facts(slot).await?) })
    }
    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.refresh(slot, request).await?) })
    }
    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            let mut fields = self.custodian.fields(slot, expected).await?;
            if !self.bearer_only {
                return Ok(fields);
            }
            let hold = fields.take_hold();
            let bearer = fields
                .take("authorization")
                .ok_or(CustodyError::CustodiedHeadersMismatch)?;
            let mut only = CredentialFields::new();
            only.push("authorization", bearer);
            Ok(match hold {
                Some(hold) => only.holding(hold),
                None => only,
            })
        })
    }
}

/// Encodes the adapter-owned semantic projection without changing its JSON shape.
///
/// # Errors
///
/// Returns the same identity error for invalid serialization or evidence.
pub(crate) fn semantic_provider_evidence(
    revision: u32,
    projection: &impl serde::Serialize,
) -> Result<plakous_model::ProviderSemanticEvidence, plakous_model::ProviderConfigurationError> {
    let bytes = serde_json::to_vec(projection)
        .map_err(|_| plakous_model::ProviderConfigurationError::Identity)?;
    plakous_model::ProviderSemanticEvidence::new(revision, bytes)
}
