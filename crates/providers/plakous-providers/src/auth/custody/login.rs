//! The shared core of a subscription login a credential custodian holds
//! (spec 01 §7.1): the slot at its custodian, the latest facts kept for a
//! manager's synchronous checks, and the provider's Ready view built from
//! Ready facts and the custodian's fields for exactly their fence.
//!
//! Every read and refresh answers fresh facts and settles the kept view; the
//! custodian checks the fence again when it injects the fields. While a
//! claimed refresh is in flight, a read asks the custodian's `IfDue`, which
//! answers once that refresh has settled.

use std::marker::PhantomData;
use std::sync::{Arc, Mutex, PoisonError};

use zeroize::Zeroizing;

use super::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodySlot, CustodyStatus,
    ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::auth::{AccountBinding, CredentialStatus, OfflineCredentialLifecycle};

/// One custodied credential header value, kept for the attempt that uses it.
pub(crate) type CustodiedField = Arc<Zeroizing<Vec<u8>>>;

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

/// The Ready state a provider derives from Ready facts and their fields.
pub(crate) trait CustodiedView<E>: Sized + Send + Sync + 'static {
    /// Whether Ready facts are settled with the custodian's fields; a view
    /// that reads none keeps facts only and is never built.
    const READS_FIELDS: bool = true;

    /// How many times reading fields retries with the facts the custodian
    /// reports when the fence moved between the facts and the fields read.
    const SETTLE_ATTEMPTS: usize = 1;

    /// Checks Ready `facts` before their fields are read.
    ///
    /// # Errors
    /// When the facts do not name a usable credential.
    fn admit(_facts: &AccountFacts) -> Result<(), E> {
        Ok(())
    }

    /// The view of Ready `facts`, taking what it needs of `fields`.
    ///
    /// # Errors
    /// When the facts or fields do not name a usable credential.
    fn ready(facts: &AccountFacts, fields: &mut CredentialFields) -> Result<Self, E>;
}

/// A view that keeps facts only; the manager reads fields per request.
pub(crate) struct FactsOnly;

impl<E> CustodiedView<E> for FactsOnly {
    const READS_FIELDS: bool = false;

    fn ready(_: &AccountFacts, _: &mut CredentialFields) -> Result<Self, E> {
        Ok(Self)
    }
}

/// Takes the custodied `name` field out of `fields`.
pub(crate) fn take_field(fields: &mut CredentialFields, name: &str) -> Option<CustodiedField> {
    fields
        .take(name)
        .map(|field| Arc::new(Zeroizing::new(field.into_header_bytes())))
}

struct Kept<V> {
    facts: AccountFacts,
    ready: Option<Arc<V>>,
    /// The view of the latest Ready facts, kept while later facts are not.
    last_ready: Option<Arc<V>>,
}

/// One subscription login a custodian holds.
pub(crate) struct CustodiedAccount<E, V = FactsOnly> {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    kept: Mutex<Kept<V>>,
    error: PhantomData<fn() -> E>,
}

impl<E: CustodiedError, V: CustodiedView<E>> CustodiedAccount<E, V> {
    /// Opens `slot` at `custodian` with one read, settled.
    pub(crate) async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
    ) -> Result<Self, E> {
        let facts = custodian.facts(&slot).await.map_err(E::from_custody)?;
        let login = Self {
            custodian,
            slot,
            kept: Mutex::new(Kept {
                facts: facts.clone(),
                ready: None,
                last_ready: None,
            }),
            error: PhantomData,
        };
        login.settle(facts).await?;
        Ok(login)
    }

    fn kept(&self) -> std::sync::MutexGuard<'_, Kept<V>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The kept facts.
    pub(crate) fn facts(&self) -> AccountFacts {
        self.kept().facts.clone()
    }

    /// The kept facts and, when they are Ready, their view.
    pub(crate) fn view(&self) -> (AccountFacts, Option<Arc<V>>) {
        let kept = self.kept();
        (kept.facts.clone(), kept.ready.clone())
    }

    /// The view of the latest Ready facts, even when the kept facts are not.
    pub(crate) fn last_ready(&self) -> Option<Arc<V>> {
        self.kept().last_ready.clone()
    }

    /// Keeps `facts` and, when they are Ready, their view over the
    /// custodian's fields for exactly their fence.
    async fn settle(&self, mut facts: AccountFacts) -> Result<AccountFacts, E> {
        let mut attempts = 1;
        let ready = loop {
            if facts.status != CustodyStatus::Ready || !V::READS_FIELDS {
                break None;
            }
            V::admit(&facts)?;
            let Some(expected) = facts.expected_fence() else {
                break None;
            };
            let mut fields = match self.custodian.fields(&self.slot, &expected).await {
                Ok(fields) => fields,
                Err(CustodyError::FenceMoved { facts: moved }) if attempts < V::SETTLE_ATTEMPTS => {
                    attempts += 1;
                    facts = *moved;
                    continue;
                }
                Err(error) => return Err(E::from_custody(error)),
            };
            break Some(Arc::new(V::ready(&facts, &mut fields)?));
        };
        let mut kept = self.kept();
        if ready.is_some() {
            kept.last_ready.clone_from(&ready);
        }
        kept.facts = facts.clone();
        kept.ready = ready;
        Ok(facts)
    }

    /// Current facts, read fresh and settled as they are.
    pub(crate) async fn observe(&self) -> Result<AccountFacts, E> {
        let facts = self.fresh().await?;
        self.settle(facts).await
    }

    async fn fresh(&self) -> Result<AccountFacts, E> {
        self.custodian
            .facts(&self.slot)
            .await
            .map_err(E::from_custody)
    }

    /// Current facts, read fresh and settled. While a claimed refresh is in
    /// flight, the custodian's `IfDue` answers once it has settled.
    pub(crate) async fn read(&self) -> Result<AccountFacts, E> {
        let known = self.kept().facts.account_binding;
        let facts = self.fresh().await?;
        if let Some(expected) = refreshing_fence(&facts, known) {
            return self.refresh(RefreshRequest::IfDue { expected }).await;
        }
        self.settle(facts).await
    }

    /// One refresh by the custodian, then its facts, settled.
    pub(crate) async fn refresh(&self, request: RefreshRequest) -> Result<AccountFacts, E> {
        let facts = self
            .custodian
            .refresh(&self.slot, request)
            .await
            .map_err(E::from_custody)?;
        self.settle(facts).await
    }

    /// The custodian's fields for one request prepared against `expected`.
    pub(crate) async fn fields(&self, expected: &ExpectedFence) -> Result<CredentialFields, E> {
        self.custodian
            .fields(&self.slot, expected)
            .await
            .map_err(E::from_custody)
    }
}

/// The fence an `IfDue` asks with while `facts` show a claimed refresh in
/// flight: their generation, under the account they name or the one the
/// login last showed.
fn refreshing_fence(facts: &AccountFacts, known: Option<IdentityDigest>) -> Option<ExpectedFence> {
    (facts.status == CustodyStatus::Refreshing).then_some(ExpectedFence {
        account_binding: facts.account_binding.or(known)?,
        generation: facts.generation?,
    })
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
pub(crate) const fn offline_lifecycle(status: CustodyStatus) -> OfflineCredentialLifecycle {
    use OfflineCredentialLifecycle as Lifecycle;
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

impl<E, V> std::fmt::Debug for CustodiedAccount<E, V> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CustodiedAccount(<custodied>)")
    }
}
