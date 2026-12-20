//! Descriptor-relative private files and atomic publication.

use crate::auth::private_fs;
use base64::Engine as _;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use zeroize::{Zeroize as _, Zeroizing};

use super::{
    MAX_RECORD_FILE_BYTES, PrivateCredentialStore, PrivateStoreError,
    record::{decode_record, encode_record},
};
use rustix::fs::{AtFlags, Mode, OFlags};

use crate::auth::{CredentialRecord, CredentialStatus, RecordAge};

pub(super) type DirectoryHandle = File;
pub(super) type SlotKey = (u64, u64, OsString);

pub(super) fn slot_key(
    directory: &DirectoryHandle,
    record_name: &OsStr,
) -> Result<SlotKey, PrivateStoreError> {
    let metadata = directory
        .metadata()
        .map_err(|_| PrivateStoreError::UnsafeDirectory)?;
    Ok((metadata.dev(), metadata.ino(), record_name.to_owned()))
}

pub(super) fn open_private_directory(path: &Path) -> Result<DirectoryHandle, PrivateStoreError> {
    let parent = path.parent().ok_or(PrivateStoreError::InvalidPath)?;
    private_fs::open_private_directory(parent)
}

pub(super) fn load_record(
    store: &PrivateCredentialStore,
) -> Result<Option<CredentialRecord>, PrivateStoreError> {
    let record = load_record_for_local_retirement(store)?;
    match record.as_ref().map(|value| {
        (
            value.profile_id().age_against(&store.profile_id),
            value.status(),
        )
    }) {
        None | Some((RecordAge::Current, _)) => Ok(record),
        // A newer build's tombstone carries no login to lose.
        Some((RecordAge::Older, _) | (RecordAge::Newer, CredentialStatus::Revoked)) => {
            Err(PrivateStoreError::ForeignProfile)
        }
        Some((RecordAge::Newer, _)) => Err(PrivateStoreError::WrittenByNewerBuild),
    }
}

pub(super) fn load_record_for_local_retirement(
    store: &PrivateCredentialStore,
) -> Result<Option<CredentialRecord>, PrivateStoreError> {
    let descriptor = match rustix::fs::openat(
        store.directory.as_ref(),
        &store.record_name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(PrivateStoreError::UnsafeRecord),
    };
    let file = File::from(descriptor);
    let before = file
        .metadata()
        .map_err(|_| PrivateStoreError::UnsafeRecord)?;
    private_fs::validate_file(&before)?;
    if before.len() > MAX_RECORD_FILE_BYTES {
        return Err(PrivateStoreError::RecordTooLarge);
    }
    let capacity = usize::try_from(before.len()).map_err(|_| PrivateStoreError::RecordTooLarge)?;
    let mut bytes = Zeroizing::new(Vec::with_capacity(capacity));
    (&file)
        .take(MAX_RECORD_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| PrivateStoreError::Io)?;
    if bytes.len() != capacity {
        return Err(PrivateStoreError::UnsafeRecord);
    }
    let record = decode_record(store, &bytes)?;
    Ok(Some(record))
}

/// Durably removes the record; local retirement of a record whose
/// envelope this build cannot decode.
pub(super) fn remove_record(store: &PrivateCredentialStore) -> Result<(), PrivateStoreError> {
    rustix::fs::unlinkat(
        store.directory.as_ref(),
        &store.record_name,
        AtFlags::empty(),
    )
    .map_err(|_| PrivateStoreError::Io)?;
    store
        .directory
        .sync_all()
        .map_err(|_| PrivateStoreError::Io)
}

pub(super) fn write_record(
    store: &PrivateCredentialStore,
    record: &CredentialRecord,
) -> Result<(), PrivateStoreError> {
    let bytes = encode_record(store, record)?;
    if let Some(record_name) = store.record_name.to_str() {
        let prefix = format!(".{record_name}.tmp.");
        crate::auth::private_temps::sweep_at(store.directory.as_ref(), |name| {
            name.strip_prefix(&prefix).is_some_and(|suffix| {
                suffix.len() == 24
                    && suffix
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            })
        });
    }
    let temporary_name = temporary_name(&store.record_name)?;
    private_fs::write_at(
        &store.directory,
        &store.record_name,
        &temporary_name,
        &bytes,
        |_| Ok(()),
    )
    .map_err(|_| PrivateStoreError::Io)
}

fn temporary_name(record_name: &OsStr) -> Result<OsString, PrivateStoreError> {
    let mut random = [0_u8; 18];
    getrandom::fill(&mut random).map_err(|_| PrivateStoreError::RandomnessUnavailable)?;
    let suffix = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    random.zeroize();
    let record = record_name.to_str().ok_or(PrivateStoreError::InvalidPath)?;
    Ok(OsString::from(format!(".{record}.tmp.{suffix}")))
}
