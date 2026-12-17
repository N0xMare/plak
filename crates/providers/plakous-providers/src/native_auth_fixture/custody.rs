use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::auth::custody::local::{self, LocalCustody};
use crate::auth::custody::{
    CustodyError, CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest,
};
use crate::auth::{CredentialRecord, CredentialStatus, PrivateCredentialStore, SecretBytes};

use super::TestResult;

/// A fields read must use the exact Ready record and keep its lease alive.
///
/// # Errors
/// Returns any fixture credential-read or fence-construction error.
///
/// # Panics
/// Panics if the credential fields or their lease do not match the fence.
pub(crate) async fn fields_hold_exact_fence(
    manager: &impl LocalCustody,
    slot: &CustodySlot,
    headers: &[(&str, &[u8])],
) -> TestResult {
    let fence = local::facts(manager, slot)
        .await?
        .expected_fence()
        .ok_or("no fence")?;
    let mut fields = local::fields(manager, slot, &fence).await?;
    assert!(fields.take_hold().is_some(), "the Ready lease is held");
    assert!(fields.names().eq(headers.iter().map(|(name, _)| *name)));
    for (name, value) in headers {
        assert_eq!(
            fields
                .take(name)
                .ok_or("missing field")?
                .into_header_bytes(),
            *value
        );
    }
    let moved = ExpectedFence {
        generation: fence.generation.next()?,
        ..fence
    };
    assert!(matches!(
        local::fields(manager, slot, &moved).await,
        Err(CustodyError::FenceMoved { .. })
    ));
    let foreign = ExpectedFence {
        account_binding: IdentityDigest::from_bytes([7; 32]),
        ..fence
    };
    assert!(matches!(
        local::fields(manager, slot, &foreign).await,
        Err(CustodyError::AccountChanged)
    ));
    Ok(())
}

/// A rejection naming another login selection must not claim the current record.
///
/// # Errors
/// Returns a fixture read error.
///
/// # Panics
/// Panics if the refusal does not name the current, unchanged fence.
pub(crate) async fn rejection_names_current_selection(
    manager: &impl LocalCustody,
    slot: &CustodySlot,
) -> TestResult {
    let before = local::facts(manager, slot).await?;
    let fence = before.expected_fence().ok_or("no fence")?;
    let mut other = *before
        .selection_epoch_digest
        .ok_or("no selection")?
        .as_bytes();
    other[0] ^= 1;
    let refusal = local::after_rejection(
        manager,
        slot,
        &fence,
        Some(IdentityDigest::from_bytes(other)),
    )
    .await;
    assert_eq!(
        refusal,
        Err(CustodyError::FenceMoved {
            facts: Box::new(before.clone())
        })
    );
    assert_eq!(local::facts(manager, slot).await?, before);
    Ok(())
}

/// The custody read whose lease a fixture can race.
#[derive(Clone, Copy, Eq, PartialEq)]
pub(crate) enum LeaseRead {
    /// The payload read that projects the snapshot's facts.
    Snapshot,
    /// The exact Ready lease that keeps the returned fields live.
    Fields,
}

type Hook = Box<dyn FnOnce(&PrivateCredentialStore) + Send>;
type InstalledHook = (PathBuf, LeaseRead, Hook);
static BEFORE_LEASE: Mutex<Vec<InstalledHook>> = Mutex::new(Vec::new());

/// Installs a one-shot action before the next matching lease on this store.
pub(crate) fn install_before_lease(path: &Path, read: LeaseRead, hook: Hook) {
    BEFORE_LEASE
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push((path.to_owned(), read, hook));
}

/// Runs the one-shot action, outside the hook registry lock.
pub(crate) fn run_before_lease(store: &PrivateCredentialStore, read: LeaseRead) {
    let hook = {
        let mut hooks = BEFORE_LEASE.lock().unwrap_or_else(PoisonError::into_inner);
        hooks
            .iter()
            .position(|(path, point, _)| path == store.path() && *point == read)
            .map(|index| hooks.remove(index).2)
    };
    if let Some(hook) = hook {
        hook(store);
    }
}

/// Simulates a peer's completed refresh without changing the payload.
///
/// # Panics
/// Panics if the fixture does not have a writable Ready record.
#[allow(clippy::expect_used, reason = "a fixture's peer store write")]
pub(crate) fn advance_ready_unchanged(store: &PrivateCredentialStore) {
    let fence = store.load().ok().flatten().expect("a stored record");
    let payload = {
        let lease = store.acquire_ready(&fence).expect("a Ready record");
        SecretBytes::new(lease.payload().expose_secret().to_vec())
    };
    let record = CredentialRecord::new(
        fence.profile_id().clone(),
        fence.account_binding().clone(),
        fence.generation().next().expect("a next generation"),
        CredentialStatus::Ready,
        payload,
    )
    .expect("a record");
    store
        .replace(fence.generation(), &record)
        .expect("the refresh commits");
}

/// A custodian answering fixed facts, recording each refresh it is asked
/// for and answering it with the same facts, except that a claimed refresh
/// in flight settles first, as a gateway's `IfDue` waits for it: Ready, a
/// new generation and an hour's access. Its fields are fixture bytes.
pub(crate) struct ScriptedCustodian {
    facts: Mutex<crate::auth::custody::AccountFacts>,
    refreshes: Mutex<Vec<crate::auth::custody::RefreshRequest>>,
    fields: &'static [&'static str],
}

impl ScriptedCustodian {
    /// Ready facts for `slot` whose access token expires `expires_in` from
    /// now, with `wire_identity`; `fields` names the injected headers.
    pub(crate) fn ready(
        slot: &CustodySlot,
        expires_in: Duration,
        wire_identity: &[(&str, &str)],
        fields: &'static [&'static str],
    ) -> TestResult<Arc<Self>> {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        let facts = crate::auth::custody::AccountFacts {
            status: CustodyStatus::Ready,
            generation: Some(crate::auth::CredentialGeneration::new(1)?),
            access_expires_at_unix_ms: Some(u64::try_from((now + expires_in).as_millis())?),
            selection_epoch_digest: Some(IdentityDigest::from_bytes([3; 32])),
            account_binding: Some(IdentityDigest::from_bytes([1; 32])),
            credential_authority: Some(IdentityDigest::from_bytes([2; 32])),
            wire_identity: wire_identity
                .iter()
                .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                .collect(),
            ..crate::auth::custody::AccountFacts::signed_out(slot.clone())
        };
        Ok(Arc::new(Self {
            facts: Mutex::new(facts),
            refreshes: Mutex::new(Vec::new()),
            fields,
        }))
    }

    /// Changes the facts every later call answers.
    pub(crate) fn set(&self, change: impl FnOnce(&mut crate::auth::custody::AccountFacts)) {
        change(&mut self.facts.lock().unwrap_or_else(PoisonError::into_inner));
    }

    /// The refreshes asked for since the last take.
    pub(crate) fn take_refreshes(&self) -> Vec<crate::auth::custody::RefreshRequest> {
        std::mem::take(
            &mut *self
                .refreshes
                .lock()
                .unwrap_or_else(PoisonError::into_inner),
        )
    }

    fn current(&self) -> crate::auth::custody::AccountFacts {
        self.facts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl crate::auth::custody::CredentialCustodian for ScriptedCustodian {
    fn facts<'a>(
        &'a self,
        _slot: &'a CustodySlot,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::AccountFacts> {
        Box::pin(async move { Ok(self.current()) })
    }

    fn refresh<'a>(
        &'a self,
        _slot: &'a CustodySlot,
        request: crate::auth::custody::RefreshRequest,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::AccountFacts> {
        self.refreshes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        self.set(|facts| {
            if facts.status == CustodyStatus::Refreshing {
                facts.status = CustodyStatus::Ready;
                facts.generation = facts.generation.and_then(|generation| {
                    crate::auth::CredentialGeneration::new(generation.get() + 1).ok()
                });
                let hour = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|now| now + Duration::from_secs(60 * 60));
                facts.access_expires_at_unix_ms =
                    hour.ok().and_then(|at| u64::try_from(at.as_millis()).ok());
            }
        });
        Box::pin(async move { Ok(self.current()) })
    }

    fn fields<'a>(
        &'a self,
        _slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> crate::auth::custody::CustodyFuture<'a, crate::auth::custody::CredentialFields> {
        Box::pin(async move {
            self.current().check_fence(expected)?;
            let mut fields = crate::auth::custody::CredentialFields::new();
            for name in self.fields {
                fields.push(
                    name,
                    crate::auth::custody::CredentialField::exact(b"fixture".to_vec()),
                );
            }
            Ok(fields)
        })
    }
}
