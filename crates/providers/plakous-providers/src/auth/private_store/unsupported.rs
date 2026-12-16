//! Fail-closed storage operations on unsupported platforms.

use super::{PrivateCredentialStore, PrivateStoreError};
use crate::auth::CredentialRecord;
use std::ffi::OsStr;
use std::path::Path;

/// Uninhabited: no store handle can be constructed on this target.
pub(super) type DirectoryHandle = std::convert::Infallible;
pub(super) type SlotKey = ();
pub(super) type OwnerLock = std::convert::Infallible;

pub(super) fn slot_key(
    _directory: &DirectoryHandle,
    _record_name: &OsStr,
) -> Result<SlotKey, PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}

pub(super) fn acquire_owner_lock(
    _directory: &DirectoryHandle,
    _record_name: &OsStr,
) -> Result<OwnerLock, PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}

pub(super) fn open_private_directory(_path: &Path) -> Result<DirectoryHandle, PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}
pub(super) fn load_record(
    _store: &PrivateCredentialStore,
) -> Result<Option<CredentialRecord>, PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}

pub(super) fn load_record_for_local_retirement(
    _store: &PrivateCredentialStore,
) -> Result<Option<CredentialRecord>, PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}

pub(super) fn remove_record(_store: &PrivateCredentialStore) -> Result<(), PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}

pub(super) fn write_record(
    _store: &PrivateCredentialStore,
    _record: &CredentialRecord,
) -> Result<(), PrivateStoreError> {
    Err(PrivateStoreError::UnsupportedPlatform)
}
