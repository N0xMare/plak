//! One local custodian per account. Handles opened for the same path share
//! a mutex; no filesystem lock or mutex guard lives across a network await.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fmt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use super::{
    CredentialFence, CredentialGeneration, CredentialRecord, CredentialSlotId, CredentialStatus,
    OfflineCredentialLifecycle, SecretBytes, SubscriptionIntegrationProfileId,
};

mod error;
pub use error::{LoginReplacement, PrivateStoreError};
#[cfg(all(feature = "auth-refresh", feature = "dispatch"))]
mod http;
#[cfg(all(feature = "auth-refresh", feature = "dispatch"))]
pub use http::*;
#[cfg_attr(unix, path = "private_store/unix.rs")]
#[cfg_attr(not(unix), path = "private_store/unsupported.rs")]
mod platform;
mod record;
#[cfg(all(test, unix))]
mod tests;

const FORMAT_VERSION: u32 = 2;
const MAX_RECORD_FILE_BYTES: u64 = 384 * 1024;

struct Slot {
    readers: usize,
    refreshing: bool,
}

type SharedSlot = Arc<Mutex<Slot>>;

fn shared_slot(
    directory: &platform::DirectoryHandle,
    record_name: &std::ffi::OsStr,
) -> Result<SharedSlot, PrivateStoreError> {
    static SLOTS: Mutex<BTreeMap<platform::SlotKey, Weak<Mutex<Slot>>>> =
        Mutex::new(BTreeMap::new());
    let key = platform::slot_key(directory, record_name)?;
    let mut slots = SLOTS.lock().map_err(|_| PrivateStoreError::LockFailed)?;
    if let Some(slot) = slots.get(&key).and_then(Weak::upgrade) {
        return Ok(slot);
    }
    slots.retain(|_, slot| slot.strong_count() != 0);
    let slot = Arc::new(Mutex::new(Slot {
        readers: 0,
        refreshing: false,
    }));
    slots.insert(key, Arc::downgrade(&slot));
    Ok(slot)
}

/// Pins a Ready generation in this process until the request finishes.
pub struct ReadyCredentialLease {
    record: CredentialRecord,
    slot: SharedSlot,
}

impl Drop for ReadyCredentialLease {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.readers -= 1;
        }
    }
}

impl ReadyCredentialLease {
    #[must_use]
    pub const fn payload(&self) -> &SecretBytes {
        self.record.payload()
    }

    #[must_use]
    pub fn fence(&self) -> CredentialFence {
        self.record.fence()
    }
}

impl fmt::Debug for ReadyCredentialLease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReadyCredentialLease(<redacted>)")
    }
}

pub struct RefreshClaim {
    record: CredentialRecord,
    previous: CredentialStatus,
    slot: SharedSlot,
    slot_id: CredentialSlotId,
}

impl Drop for RefreshClaim {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.slot.lock() {
            slot.refreshing = false;
        }
    }
}

impl RefreshClaim {
    #[must_use]
    pub fn fence(&self) -> CredentialFence {
        self.record.fence()
    }

    #[must_use]
    pub const fn payload(&self) -> &SecretBytes {
        self.record.payload()
    }

    #[cfg(all(
        feature = "auth-refresh",
        feature = "dispatch",
        not(target_arch = "wasm32")
    ))]
    #[must_use]
    pub(crate) const fn previous_status(&self) -> CredentialStatus {
        self.previous
    }

    #[must_use]
    pub fn start(self) -> StartedRefreshClaim {
        StartedRefreshClaim(self)
    }
}

impl fmt::Debug for RefreshClaim {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("RefreshClaim(<redacted>)")
    }
}

#[derive(Debug)]
pub struct StartedRefreshClaim(RefreshClaim);

impl StartedRefreshClaim {
    #[must_use]
    pub fn fence(&self) -> CredentialFence {
        self.0.fence()
    }
}

#[derive(Clone)]
pub struct PrivateCredentialStore {
    path: PathBuf,
    directory: Arc<platform::DirectoryHandle>,
    record_name: OsString,
    profile_id: SubscriptionIntegrationProfileId,
    slot_id: CredentialSlotId,
    slot: SharedSlot,
}

fn next(generation: CredentialGeneration) -> Result<CredentialGeneration, PrivateStoreError> {
    generation
        .next()
        .map_err(|_| PrivateStoreError::GenerationExhausted)
}

impl PrivateCredentialStore {
    pub fn open_slot(
        path: impl Into<PathBuf>,
        profile_id: SubscriptionIntegrationProfileId,
        slot_id: CredentialSlotId,
    ) -> Result<Self, PrivateStoreError> {
        let path = path.into();
        if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
            return Err(PrivateStoreError::InvalidPath);
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(PrivateStoreError::InvalidPath)?;
        if name.len() > 128
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
        {
            return Err(PrivateStoreError::InvalidPath);
        }
        let directory = Arc::new(platform::open_private_directory(&path)?);
        let record_name: OsString = name.into();
        let slot = shared_slot(&directory, &record_name)?;
        Ok(Self {
            path,
            directory,
            record_name,
            profile_id,
            slot_id,
            slot,
        })
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
    #[must_use]
    pub const fn slot_id(&self) -> &CredentialSlotId {
        &self.slot_id
    }
    #[must_use]
    pub const fn profile_id(&self) -> &SubscriptionIntegrationProfileId {
        &self.profile_id
    }

    fn lock(&self) -> Result<MutexGuard<'_, Slot>, PrivateStoreError> {
        self.slot.lock().map_err(|_| PrivateStoreError::LockFailed)
    }

    fn writer(&self) -> Result<MutexGuard<'_, Slot>, PrivateStoreError> {
        let slot = self.lock()?;
        if slot.refreshing || slot.readers != 0 {
            return Err(PrivateStoreError::StoreBusy);
        }
        Ok(slot)
    }

    fn current(&self) -> Result<CredentialRecord, PrivateStoreError> {
        platform::load_record(self)?.ok_or(PrivateStoreError::RecordMissing)
    }

    fn exact(&self, expected: &CredentialFence) -> Result<CredentialRecord, PrivateStoreError> {
        let current = self.current()?;
        if current.fence() != *expected {
            return Err(PrivateStoreError::FenceMismatch);
        }
        Ok(current)
    }

    fn write(&self, record: &CredentialRecord) -> Result<(), PrivateStoreError> {
        if record.profile_id() != &self.profile_id {
            return Err(PrivateStoreError::ForeignProfile);
        }
        platform::write_record(self, record)
    }

    fn read_fence(&self) -> Result<Option<CredentialFence>, PrivateStoreError> {
        Ok(platform::load_record(self)?.map(CredentialRecord::into_fence))
    }

    fn read_record(&self) -> Result<Option<CredentialRecord>, PrivateStoreError> {
        let _slot = self.lock()?;
        platform::load_record(self)
    }

    pub fn load(&self) -> Result<Option<CredentialFence>, PrivateStoreError> {
        Ok(self.read_record()?.map(CredentialRecord::into_fence))
    }

    pub fn status(&self) -> Result<Option<CredentialStatus>, PrivateStoreError> {
        Ok(self.load()?.map(|f| f.status()))
    }

    pub fn offline_lifecycle(&self) -> Result<OfflineCredentialLifecycle, PrivateStoreError> {
        let slot = self.lock()?;
        if slot.refreshing {
            return Ok(OfflineCredentialLifecycle::Refreshing);
        }
        Ok(OfflineCredentialLifecycle::classify(
            self.read_fence()?.map(|f| f.status()),
        ))
    }

    pub fn inspect_payload<T>(
        &self,
        inspect: impl FnOnce(&SecretBytes) -> T,
    ) -> Result<Option<T>, PrivateStoreError> {
        Ok(self.read_record()?.map(|r| inspect(r.payload())))
    }

    fn ready(
        &self,
        record: CredentialRecord,
        mut slot: MutexGuard<'_, Slot>,
    ) -> Result<ReadyCredentialLease, PrivateStoreError> {
        if slot.refreshing {
            return Err(PrivateStoreError::StoreBusy);
        }
        match record.status() {
            CredentialStatus::Ready => {}
            CredentialStatus::Revoked => return Err(PrivateStoreError::CredentialRevoked),
            CredentialStatus::RefreshOutcomeUnknown => {
                return Err(PrivateStoreError::CredentialQuarantined);
            }
            CredentialStatus::RefreshRequired => return Err(PrivateStoreError::CredentialNotReady),
        }
        slot.readers += 1;
        Ok(ReadyCredentialLease {
            record,
            slot: self.slot.clone(),
        })
    }

    #[cfg(all(
        feature = "dispatch",
        feature = "auth-refresh",
        not(target_arch = "wasm32")
    ))]
    pub(crate) fn snapshot(
        &self,
    ) -> Result<
        (
            OfflineCredentialLifecycle,
            Option<CredentialFence>,
            Option<ReadyCredentialLease>,
        ),
        PrivateStoreError,
    > {
        let slot = self.lock()?;
        let record = platform::load_record(self)?;
        let fence = record.as_ref().map(CredentialRecord::fence);
        let state = if slot.refreshing {
            OfflineCredentialLifecycle::Refreshing
        } else {
            OfflineCredentialLifecycle::classify(record.as_ref().map(CredentialRecord::status))
        };
        let lease = match record {
            Some(record) if state == OfflineCredentialLifecycle::Ready => {
                Some(self.ready(record, slot)?)
            }
            _ => None,
        };
        Ok((state, fence, lease))
    }

    pub fn acquire_ready(
        &self,
        expected: &CredentialFence,
    ) -> Result<ReadyCredentialLease, PrivateStoreError> {
        let slot = self.lock()?;
        self.ready(self.exact(expected)?, slot)
    }

    /// Pin the selected record in one read without waiting behind a writer.
    pub fn try_current_ready(&self) -> Result<ReadyCredentialLease, PrivateStoreError> {
        let slot = self
            .slot
            .try_lock()
            .map_err(|_| PrivateStoreError::StoreBusy)?;
        self.ready(self.current()?, slot)
    }

    pub fn try_acquire_ready(
        &self,
        expected: &CredentialFence,
    ) -> Result<Option<ReadyCredentialLease>, PrivateStoreError> {
        let Ok(slot) = self.slot.try_lock() else {
            return Ok(None);
        };
        self.ready(self.exact(expected)?, slot).map(Some)
    }

    pub fn initialize_selected(&self, record: &CredentialRecord) -> Result<(), PrivateStoreError> {
        let _slot = self.writer()?;
        if record.status() != CredentialStatus::Ready {
            return Err(PrivateStoreError::CredentialNotReady);
        }
        if self.read_fence()?.is_some() {
            return Err(PrivateStoreError::AlreadyInitialized);
        }
        self.write(record)
    }

    pub fn save_login(
        &self,
        expected: Option<&CredentialFence>,
        replacement: CredentialRecord,
        policy: LoginReplacement,
    ) -> Result<CredentialFence, PrivateStoreError> {
        let Some(expected) = expected else {
            if policy == LoginReplacement::SameAccount {
                return Err(PrivateStoreError::AccountReplacementRefused);
            }
            self.initialize_selected(&replacement)?;
            return Ok(replacement.into_fence());
        };
        let _slot = self.writer()?;
        self.exact(expected)?;
        if policy == LoginReplacement::SameAccount
            && expected.account_binding() != replacement.account_binding()
        {
            return Err(PrivateStoreError::AccountReplacementRefused);
        }
        self.publish_ready(expected, replacement)
    }

    pub fn replace_selected_login(
        &self,
        expected: &CredentialFence,
        replacement: CredentialRecord,
    ) -> Result<CredentialFence, PrivateStoreError> {
        self.save_login(Some(expected), replacement, LoginReplacement::AnyAccount)
    }

    fn publish_ready(
        &self,
        expected: &CredentialFence,
        replacement: CredentialRecord,
    ) -> Result<CredentialFence, PrivateStoreError> {
        if replacement.status() != CredentialStatus::Ready {
            return Err(PrivateStoreError::CredentialNotReady);
        }
        if replacement.generation() != next(expected.generation())? {
            return Err(PrivateStoreError::GenerationNotSequential);
        }
        self.write(&replacement)?;
        Ok(replacement.into_fence())
    }

    pub fn replace(
        &self,
        generation: CredentialGeneration,
        replacement: &CredentialRecord,
    ) -> Result<(), PrivateStoreError> {
        let _slot = self.writer()?;
        let current = self.current()?;
        if generation != current.generation() {
            return Err(PrivateStoreError::StaleWriter);
        }
        if generation >= replacement.generation() {
            return Err(PrivateStoreError::GenerationRollback);
        }
        if current.account_binding() != replacement.account_binding() {
            return Err(PrivateStoreError::ForeignAccount);
        }
        if current.status() == CredentialStatus::RefreshOutcomeUnknown {
            return Err(PrivateStoreError::CredentialQuarantined);
        }
        self.write(replacement)
    }

    fn retire(
        &self,
        current: &CredentialRecord,
    ) -> Result<CredentialGeneration, PrivateStoreError> {
        let generation = next(current.generation())?;
        let record = CredentialRecord::new(
            self.profile_id.clone(),
            current.account_binding().clone(),
            generation,
            CredentialStatus::Revoked,
            SecretBytes::empty(),
        )
        .map_err(|_| PrivateStoreError::InvalidRecord)?;
        self.write(&record)?;
        Ok(generation)
    }

    pub fn logout(
        &self,
        generation: CredentialGeneration,
    ) -> Result<CredentialGeneration, PrivateStoreError> {
        let _slot = self.writer()?;
        let current = self.current()?;
        if current.generation() != generation {
            return Err(PrivateStoreError::StaleWriter);
        }
        self.retire(&current)
    }

    pub fn logout_local(&self) -> Result<OfflineCredentialLifecycle, PrivateStoreError> {
        let _slot = self.writer()?;
        match platform::load_record_for_local_retirement(self) {
            Ok(Some(record)) => {
                if record.status() != CredentialStatus::Revoked
                    || record.profile_id() != &self.profile_id
                {
                    self.retire(&record)?;
                }
                Ok(OfflineCredentialLifecycle::Revoked)
            }
            Ok(None) => Ok(OfflineCredentialLifecycle::SignedOut),
            Err(PrivateStoreError::WrittenByNewerBuild) => {
                platform::remove_record(self)?;
                Ok(OfflineCredentialLifecycle::SignedOut)
            }
            Err(error) => Err(error),
        }
    }

    pub fn begin_refresh(
        &self,
        expected: &CredentialFence,
    ) -> Result<RefreshClaim, PrivateStoreError> {
        self.claim(expected, false)
    }

    fn claim(
        &self,
        expected: &CredentialFence,
        reclaim: bool,
    ) -> Result<RefreshClaim, PrivateStoreError> {
        let mut slot = self.writer()?;
        let mut record = self.exact(expected)?;
        let previous = record.status();
        match previous {
            CredentialStatus::Revoked => return Err(PrivateStoreError::CredentialRevoked),
            CredentialStatus::RefreshOutcomeUnknown if !reclaim => {
                return Err(PrivateStoreError::CredentialQuarantined);
            }
            _ => {}
        }
        // Reserve both generations before sending a rotating token. An ambiguous
        // POST must not leave the old generation usable for a second grant.
        let generation = next(record.generation())?;
        next(generation)?;
        record.set_generation(generation);
        record.set_status(CredentialStatus::RefreshOutcomeUnknown);
        self.write(&record)?;
        slot.refreshing = true;
        Ok(RefreshClaim {
            record,
            previous,
            slot: self.slot.clone(),
            slot_id: self.slot_id.clone(),
        })
    }

    pub fn mark_refresh_intent(
        &self,
        generation: CredentialGeneration,
    ) -> Result<CredentialFence, PrivateStoreError> {
        let fence = self.load()?.ok_or(PrivateStoreError::RecordMissing)?;
        if fence.generation() != generation {
            return Err(PrivateStoreError::StaleWriter);
        }
        Ok(self.begin_refresh(&fence)?.fence())
    }

    fn check_claim(&self, claim: &RefreshClaim) -> Result<(), PrivateStoreError> {
        if !Arc::ptr_eq(&self.slot, &claim.slot)
            || self.slot_id != claim.slot_id
            || claim.record.profile_id() != &self.profile_id
        {
            return Err(PrivateStoreError::RefreshClaimMismatch);
        }
        Ok(())
    }

    fn finish<T>(
        &self,
        claim: RefreshClaim,
        publish: impl FnOnce(CredentialRecord) -> Result<T, PrivateStoreError>,
    ) -> Result<T, PrivateStoreError> {
        self.check_claim(&claim)?;
        let result = {
            let _slot = self.lock()?;
            publish(self.exact(&claim.fence())?)
        };
        drop(claim);
        result
    }

    pub fn complete_refresh(
        &self,
        claim: StartedRefreshClaim,
        replacement: CredentialRecord,
    ) -> Result<CredentialFence, PrivateStoreError> {
        self.finish(claim.0, |current| {
            if replacement.account_binding() != current.account_binding() {
                return Err(PrivateStoreError::ForeignAccount);
            }
            self.publish_ready(&current.into_fence(), replacement)
        })
    }

    fn restore_with_payload(
        &self,
        current: CredentialRecord,
        status: CredentialStatus,
        payload: Option<SecretBytes>,
    ) -> Result<CredentialFence, PrivateStoreError> {
        if current.status() != CredentialStatus::RefreshOutcomeUnknown {
            return Err(PrivateStoreError::CredentialNotReady);
        }
        let record = if let Some(payload) = payload {
            CredentialRecord::new(
                self.profile_id.clone(),
                current.account_binding().clone(),
                next(current.generation())?,
                status,
                payload,
            )
            .map_err(|_| PrivateStoreError::InvalidRecord)?
        } else {
            let mut record = current;
            record.set_generation(next(record.generation())?);
            record.set_status(status);
            record
        };
        self.write(&record)?;
        Ok(record.into_fence())
    }

    pub fn restore_refresh_definitely_not_started(
        &self,
        claim: RefreshClaim,
    ) -> Result<CredentialFence, PrivateStoreError> {
        let previous = claim.previous;
        let original = SecretBytes::new(claim.record.payload().expose_secret().to_vec());
        self.finish(claim, |current| {
            self.restore_with_payload(current, previous, Some(original))
        })
    }

    /// Restores Ready after a started refresh whose failure was retryable,
    /// only while the record still stands at the claimed Unknown generation.
    #[cfg(all(feature = "auth-refresh", feature = "dispatch"))]
    pub(in crate::auth) fn restore_unknown_to_ready(
        &self,
        claimed: &CredentialFence,
        payload: Option<SecretBytes>,
    ) -> Result<CredentialFence, PrivateStoreError> {
        let _slot = self.writer()?;
        self.restore_with_payload(self.exact(claimed)?, CredentialStatus::Ready, payload)
    }

    /// Replaces the payload of an active claimed Unknown record in place while
    /// the claim still holds the slot, preventing a reclaimable dialect from
    /// replaying a superseded grant if secondary validation fails or is interrupted.
    #[cfg(all(feature = "auth-refresh", feature = "dispatch"))]
    pub(in crate::auth) fn seal_active_claim_unknown(
        &self,
        claimed: &CredentialFence,
        payload: SecretBytes,
    ) -> Result<(), PrivateStoreError> {
        let slot = self.lock()?;
        if !slot.refreshing {
            return Err(PrivateStoreError::RefreshClaimMismatch);
        }
        let current = self.exact(claimed)?;
        if current.status() != CredentialStatus::RefreshOutcomeUnknown {
            return Err(PrivateStoreError::CredentialNotReady);
        }
        let record = CredentialRecord::new(
            self.profile_id.clone(),
            current.account_binding().clone(),
            current.generation(),
            CredentialStatus::RefreshOutcomeUnknown,
            payload,
        )
        .map_err(|_| PrivateStoreError::InvalidRecord)?;
        self.write(&record)
    }
}
