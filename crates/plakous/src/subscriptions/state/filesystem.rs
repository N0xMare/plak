use super::{MAX_RECEIPT_BYTES, NativeSubscriptionError};
#[cfg(unix)]
use plakous_providers::auth::private_fs;
#[cfg(unix)]
use rustix::fs::{AtFlags, Mode, OFlags};
use std::ffi::OsStr;
#[cfg(unix)]
use std::ffi::OsString;
use std::fs::File;
#[cfg(unix)]
use std::io::Read as _;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(unix)]
static NEXT_TEMPORARY: AtomicU64 = AtomicU64::new(0);

use super::super::paths::{SubscriptionPaths, validate_state_root};

#[cfg(unix)]
pub(super) fn ensure_state_root(path: &Path) -> Result<File, NativeSubscriptionError> {
    validate_state_root(path)?;
    let mut directory = open_filesystem_root()?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let created =
                    match rustix::fs::mkdirat(&directory, name, Mode::from_raw_mode(0o700)) {
                        Ok(()) => true,
                        Err(rustix::io::Errno::EXIST) => false,
                        Err(_) => return Err(NativeSubscriptionError::UnsafeStorage),
                    };
                directory = open_directory_child(&directory, name)?;
                if created {
                    validate_private_directory(&directory)?;
                }
            }
            Component::Prefix(_) | Component::CurDir | Component::ParentDir => {
                return Err(NativeSubscriptionError::UnsafeStorage);
            }
        }
    }
    validate_external_state_root(&directory)?;
    Ok(directory)
}

#[cfg(not(unix))]
pub(super) fn ensure_state_root(_path: &Path) -> Result<File, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
fn open_filesystem_root() -> Result<File, NativeSubscriptionError> {
    private_fs::open_directory(Path::new("/")).map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(unix)]
fn open_directory_child(parent: &File, name: &OsStr) -> Result<File, NativeSubscriptionError> {
    private_fs::open_child(parent, name).map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(unix)]
fn open_absolute_directory(path: &Path) -> Result<File, NativeSubscriptionError> {
    validate_state_root(path)?;
    private_fs::open_private_directory(path).map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(not(unix))]
fn open_absolute_directory(_path: &Path) -> Result<File, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

/// Reports whether the application's fixed layout under its state root
/// exists, without creating anything; present directories are still validated.
#[cfg(unix)]
pub(super) fn existing_layout(paths: &SubscriptionPaths) -> Result<bool, NativeSubscriptionError> {
    let state_root = paths.state_root.as_path();
    validate_state_root(state_root)?;
    let mut directory = open_filesystem_root()?;
    for component in state_root.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                let Some(child) = open_existing_child(&directory, name)? else {
                    return Ok(false);
                };
                directory = child;
            }
            Component::Prefix(_) | Component::CurDir | Component::ParentDir => {
                return Err(NativeSubscriptionError::UnsafeStorage);
            }
        }
    }
    validate_external_state_root(&directory)?;
    for name in [paths.application.as_str(), "subscriptions"] {
        let Some(child) = open_existing_child(&directory, OsStr::new(name))? else {
            return Ok(false);
        };
        validate_private_directory(&child)?;
        directory = child;
    }
    Ok(true)
}

#[cfg(not(unix))]
pub(super) fn existing_layout(_paths: &SubscriptionPaths) -> Result<bool, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
fn open_existing_child(
    parent: &File,
    name: &OsStr,
) -> Result<Option<File>, NativeSubscriptionError> {
    match private_fs::open_child(parent, name) {
        Ok(directory) => Ok(Some(directory)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(NativeSubscriptionError::UnsafeStorage),
    }
}

#[cfg(unix)]
pub(super) fn named_parent(
    paths: &SubscriptionPaths,
    vertical: &str,
) -> Result<Option<File>, NativeSubscriptionError> {
    if !existing_layout(paths)? {
        return Ok(None);
    }
    let mut directory = open_absolute_directory(&paths.subscriptions_root())?;
    for name in ["accounts", vertical] {
        let Some(child) = open_existing_child(&directory, OsStr::new(name))? else {
            return Ok(None);
        };
        validate_private_directory(&child)?;
        directory = child;
    }
    Ok(Some(directory))
}

#[cfg(not(unix))]
pub(super) fn named_parent(
    _paths: &SubscriptionPaths,
    _vertical: &str,
) -> Result<Option<File>, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn open_or_create_private_child(
    parent: &File,
    name: &OsStr,
) -> Result<File, NativeSubscriptionError> {
    match rustix::fs::mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => {}
        Err(_) => return Err(NativeSubscriptionError::UnsafeStorage),
    }
    let directory = open_directory_child(parent, name)?;
    validate_private_directory(&directory)?;
    Ok(directory)
}

#[cfg(unix)]
pub(super) fn existing_named_layout(
    paths: &SubscriptionPaths,
    vertical: &str,
    name: &str,
) -> Result<bool, NativeSubscriptionError> {
    if !existing_layout(paths)? {
        return Ok(false);
    }
    let mut directory = open_absolute_directory(&paths.subscriptions_root())?;
    for name in ["accounts", vertical, name] {
        let Some(child) = open_existing_child(&directory, OsStr::new(name))? else {
            return Ok(false);
        };
        validate_private_directory(&child)?;
        directory = child;
    }
    Ok(true)
}

#[cfg(not(unix))]
pub(super) fn existing_named_layout(
    _paths: &SubscriptionPaths,
    _vertical: &str,
    _name: &str,
) -> Result<bool, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(not(unix))]
pub(super) fn open_or_create_private_child(
    _parent: &File,
    _name: &OsStr,
) -> Result<File, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn validate_private_directory(directory: &File) -> Result<(), NativeSubscriptionError> {
    let metadata = directory
        .metadata()
        .map_err(|_| NativeSubscriptionError::UnsafeStorage)?;
    private_fs::validate_directory(&metadata).map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(unix)]
fn validate_external_state_root(directory: &File) -> Result<(), NativeSubscriptionError> {
    let metadata = directory
        .metadata()
        .map_err(|_| NativeSubscriptionError::UnsafeStorage)?;
    let permissions = metadata.mode() & 0o7777;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || permissions & 0o700 != 0o700
        || permissions & 0o022 != 0
        || permissions & !0o777 != 0
    {
        return Err(NativeSubscriptionError::UnsafeStorage);
    }
    Ok(())
}

#[cfg(unix)]
pub(super) fn open_private_parent(
    path: &Path,
) -> Result<(File, OsString), NativeSubscriptionError> {
    let parent = path
        .parent()
        .ok_or(NativeSubscriptionError::UnsafeStorage)?;
    let name = path
        .file_name()
        .ok_or(NativeSubscriptionError::UnsafeStorage)?
        .to_owned();
    Ok((open_absolute_directory(parent)?, name))
}

#[cfg(unix)]
fn validate_existing_private_file(
    directory: &File,
    name: &OsStr,
) -> Result<(), NativeSubscriptionError> {
    match rustix::fs::openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => validate_private_file(&File::from(descriptor)),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(_) => Err(NativeSubscriptionError::UnsafeStorage),
    }
}

#[cfg(unix)]
pub(super) fn read_private_bounded(path: &Path) -> Result<Vec<u8>, NativeSubscriptionError> {
    read_private_limited(path, MAX_RECEIPT_BYTES)
}

#[cfg(unix)]
pub(super) fn read_private_limited(
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, NativeSubscriptionError> {
    let (parent, name) = open_private_parent(path)?;
    let descriptor = match rustix::fs::openat(
        &parent,
        &name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(descriptor) => descriptor,
        Err(rustix::io::Errno::NOENT) => {
            return Err(NativeSubscriptionError::AcceptanceRequired);
        }
        Err(_) => return Err(NativeSubscriptionError::UnsafeStorage),
    };
    let file = File::from(descriptor);
    let metadata = file
        .metadata()
        .map_err(|_| NativeSubscriptionError::UnsafeStorage)?;
    validate_private_file_metadata(&metadata)?;
    if metadata.len() == 0 || metadata.len() > max_bytes {
        return Err(NativeSubscriptionError::InvalidReceipt);
    }
    let mut bytes = Vec::new();
    (&file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| NativeSubscriptionError::InvalidReceipt)?;
    if bytes.len() as u64 != metadata.len() {
        return Err(NativeSubscriptionError::InvalidReceipt);
    }
    Ok(bytes)
}

#[cfg(not(unix))]
pub(super) fn read_private_bounded(_path: &Path) -> Result<Vec<u8>, NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn remove_private_file_durable(path: &Path) -> Result<(), NativeSubscriptionError> {
    let (directory, name) = open_private_parent(path)?;
    validate_existing_private_file(&directory, &name)?;
    match rustix::fs::unlinkat(&directory, &name, AtFlags::empty()) {
        Ok(()) => directory
            .sync_all()
            .map_err(|_| NativeSubscriptionError::UnsafeStorage),
        Err(rustix::io::Errno::NOENT) => Ok(()),
        Err(_) => Err(NativeSubscriptionError::UnsafeStorage),
    }
}

#[cfg(not(unix))]
pub(super) fn remove_private_file_durable(_path: &Path) -> Result<(), NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn write_private_atomic(
    path: &Path,
    bytes: &[u8],
) -> Result<(), NativeSubscriptionError> {
    write_private_atomic_with_hook(path, bytes, |_| Ok(()))
}

#[cfg(unix)]
pub(crate) use private_fs::AtomicWriteStage;

/// Publishes `bytes` by writing a private temporary file in the same
/// directory, syncing it and renaming it over `path`; a crash leaves the old
/// file or the new one.
#[cfg(unix)]
pub(super) fn write_private_atomic_with_hook(
    path: &Path,
    bytes: &[u8],
    mut hook: impl FnMut(AtomicWriteStage) -> Result<(), NativeSubscriptionError>,
) -> Result<(), NativeSubscriptionError> {
    let (directory, name) = open_private_parent(path)?;
    validate_existing_private_file(&directory, &name)?;
    let prefix = format!(".{}.tmp-", name.to_string_lossy());
    plakous_providers::auth::private_temps::sweep_at(&directory, |name| {
        name.strip_prefix(&prefix)
            .and_then(|suffix| suffix.split_once('-'))
            .is_some_and(|(pid, nonce)| pid.parse::<u32>().is_ok() && nonce.parse::<u64>().is_ok())
    });
    let temporary = OsString::from(format!(
        ".{}.tmp-{}-{}",
        name.to_string_lossy(),
        std::process::id(),
        NEXT_TEMPORARY.fetch_add(1, Ordering::Relaxed)
    ));
    private_fs::write_at(&directory, &name, &temporary, bytes, |stage| {
        hook(stage).map_err(|_| std::io::Error::other("private write interrupted"))
    })
    .map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(not(unix))]
pub(super) fn write_private_atomic(
    _path: &Path,
    _bytes: &[u8],
) -> Result<(), NativeSubscriptionError> {
    Err(NativeSubscriptionError::UnsupportedPlatform)
}

#[cfg(unix)]
pub(super) fn validate_private_file(file: &File) -> Result<(), NativeSubscriptionError> {
    let metadata = file
        .metadata()
        .map_err(|_| NativeSubscriptionError::UnsafeStorage)?;
    validate_private_file_metadata(&metadata)
}

#[cfg(unix)]
pub(super) fn validate_private_file_metadata(
    metadata: &std::fs::Metadata,
) -> Result<(), NativeSubscriptionError> {
    private_fs::validate_file(metadata).map_err(|_| NativeSubscriptionError::UnsafeStorage)
}

#[cfg(unix)]
#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct PrivateFileIdentity {
    device: u64,
    inode: u64,
}

#[cfg(unix)]
pub(super) fn private_file_identity(metadata: &std::fs::Metadata) -> PrivateFileIdentity {
    PrivateFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
    }
}
