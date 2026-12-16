//! Descriptor-relative private files and atomic publication.

use base64::Engine as _;
use std::ffi::{OsStr, OsString};
use std::fs::{File, Metadata};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Component;
use std::path::Path;
use zeroize::{Zeroize as _, Zeroizing};

use super::{
    MAX_RECORD_FILE_BYTES, PrivateCredentialStore, PrivateStoreError,
    record::{decode_record, encode_record},
};
use rustix::fs::{AtFlags, FlockOperation, Mode, OFlags};

use crate::auth::{CredentialRecord, CredentialStatus, RecordAge};

pub(super) type DirectoryHandle = File;
pub(super) type SlotKey = (u64, u64, OsString);
pub(super) type OwnerLock = File;

pub(super) fn slot_key(
    directory: &DirectoryHandle,
    record_name: &OsStr,
) -> Result<SlotKey, PrivateStoreError> {
    let metadata = directory
        .metadata()
        .map_err(|_| PrivateStoreError::UnsafeDirectory)?;
    Ok((metadata.dev(), metadata.ino(), record_name.to_owned()))
}

/// Acquires one non-blocking exclusive process-lifetime lock on a sibling file
/// so two processes cannot refresh the same rotating-token slot concurrently.
pub(super) fn acquire_owner_lock(
    directory: &DirectoryHandle,
    record_name: &OsStr,
) -> Result<OwnerLock, PrivateStoreError> {
    let name = record_name.to_str().ok_or(PrivateStoreError::InvalidPath)?;
    let lock_name = format!(".{name}.lock");
    let descriptor = rustix::fs::openat(
        directory,
        &lock_name,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| PrivateStoreError::UnsafeDirectory)?;
    let file = File::from(descriptor);
    let metadata = file
        .metadata()
        .map_err(|_| PrivateStoreError::UnsafeRecord)?;
    validate_file(&metadata)?;
    match rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(file),
        Err(rustix::io::Errno::WOULDBLOCK) => Err(PrivateStoreError::StoreBusy),
        Err(_) => Err(PrivateStoreError::LockFailed),
    }
}

pub(super) fn open_private_directory(path: &Path) -> Result<DirectoryHandle, PrivateStoreError> {
    let parent = path.parent().ok_or(PrivateStoreError::InvalidPath)?;
    let root = rustix::fs::open(
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| PrivateStoreError::UnsafeDirectory)?;
    let mut directory = File::from(root);
    for component in parent.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let next = rustix::fs::openat(
                    &directory,
                    name,
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )
                .map_err(|_| PrivateStoreError::UnsafeDirectory)?;
                directory = File::from(next);
            }
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(PrivateStoreError::InvalidPath);
            }
        }
    }
    validate_directory(
        &directory
            .metadata()
            .map_err(|_| PrivateStoreError::UnsafeDirectory)?,
    )?;
    Ok(directory)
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
    validate_file(&before)?;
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
    let descriptor = rustix::fs::openat(
        store.directory.as_ref(),
        &temporary_name,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )
    .map_err(|_| PrivateStoreError::Io)?;
    let mut temporary = File::from(descriptor);
    let result = (|| {
        rustix::fs::fchmod(&temporary, Mode::RUSR | Mode::WUSR)
            .map_err(|_| PrivateStoreError::Io)?;
        temporary
            .write_all(&bytes)
            .map_err(|_| PrivateStoreError::Io)?;
        temporary.sync_all().map_err(|_| PrivateStoreError::Io)?;
        rustix::fs::renameat(
            store.directory.as_ref(),
            &temporary_name,
            store.directory.as_ref(),
            &store.record_name,
        )
        .map_err(|_| PrivateStoreError::Io)?;
        store
            .directory
            .sync_all()
            .map_err(|_| PrivateStoreError::Io)
    })();
    if result.is_err() {
        let _ = rustix::fs::unlinkat(store.directory.as_ref(), &temporary_name, AtFlags::empty());
    }
    result
}

fn validate_directory(metadata: &Metadata) -> Result<(), PrivateStoreError> {
    if !metadata.file_type().is_dir() {
        return Err(PrivateStoreError::UnsafeDirectory);
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(PrivateStoreError::UnsafeOwnership);
    }
    if metadata.mode() & 0o7777 != 0o700 {
        return Err(PrivateStoreError::UnsafePermissions);
    }
    Ok(())
}

fn validate_file(metadata: &Metadata) -> Result<(), PrivateStoreError> {
    if !metadata.file_type().is_file() || metadata.nlink() != 1 {
        return Err(PrivateStoreError::UnsafeRecord);
    }
    if metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(PrivateStoreError::UnsafeOwnership);
    }
    if metadata.mode() & 0o7777 != 0o600 {
        return Err(PrivateStoreError::UnsafePermissions);
    }
    Ok(())
}

fn temporary_name(record_name: &OsStr) -> Result<OsString, PrivateStoreError> {
    let mut random = [0_u8; 18];
    getrandom::fill(&mut random).map_err(|_| PrivateStoreError::RandomnessUnavailable)?;
    let suffix = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random);
    random.zeroize();
    let record = record_name.to_str().ok_or(PrivateStoreError::InvalidPath)?;
    Ok(OsString::from(format!(".{record}.tmp.{suffix}")))
}
