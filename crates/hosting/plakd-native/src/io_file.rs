//! Private owner-only filesystem helpers (`0700` directories, `0600` regular
//! files, `O_NOFOLLOW`, atomic publish).

use std::fs::{self, File};
use std::io::{self, Read as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Component, Path};

use plakous::auth::private_fs::{self, WriteError};
use rustix::fs::{Mode, OFlags, open};
use zeroize::Zeroizing;

/// Rejects relative paths, `..` segments, NUL bytes, or any existing symlink
/// along the path's ancestors.
pub(crate) fn reject_unsafe_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute()
        || path.as_os_str().is_empty()
        || path.as_os_str().as_encoded_bytes().contains(&0)
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path must be an absolute normalized path without parent traversal",
        ));
    }
    for ancestor in path.ancestors() {
        if ancestor.as_os_str().is_empty() {
            break;
        }
        match fs::symlink_metadata(ancestor) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "path must not traverse a symlink",
                ));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Ensures `path` exists as an owner-only (`0700`) non-symlink directory.
pub(crate) fn ensure_private_dir(path: &Path) -> io::Result<()> {
    reject_unsafe_path(path)?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    let directory = private_fs::open_directory(path)?;
    validate_owner_dir(&directory.metadata()?)
}

pub(crate) fn validate_owner_dir(metadata: &fs::Metadata) -> io::Result<()> {
    if !metadata.is_dir() || !private_fs::owner_only(metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory must be owner-only (0700)",
        ));
    }
    Ok(())
}

/// Opens or creates a `0600` single-link regular file without following symlinks.
pub(crate) fn open_private_rw(path: &Path) -> io::Result<File> {
    reject_unsafe_path(path)?;
    open_private(path, OFlags::RDWR | OFlags::CREATE)
}

/// Opens an existing `0600` single-link regular file read-only without following symlinks.
pub(crate) fn open_private_ro(path: &Path) -> io::Result<File> {
    reject_unsafe_path(path)?;
    open_private(path, OFlags::RDONLY | OFlags::NONBLOCK)
}

fn open_private(path: &Path, flags: OFlags) -> io::Result<File> {
    let fd = open(
        path,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || !private_fs::owner_only(&metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file must be a single-link owner-only regular file (0600)",
        ));
    }
    Ok(file)
}

/// Reads an existing `0600` file up to `max_bytes`, returning zeroizing bytes.
pub(crate) fn read_private_bytes(path: &Path, max_bytes: usize) -> io::Result<Zeroizing<Vec<u8>>> {
    let file = open_private_ro(path)?;
    let cap = u64::try_from(max_bytes.saturating_add(1)).unwrap_or(u64::MAX);
    let mut bytes = Zeroizing::new(Vec::new());
    file.take(cap).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "private file exceeds maximum allowed size",
        ));
    }
    Ok(bytes)
}

/// Pre-validates that `path` is safe to atomically write as a private `0600`
/// regular file: rejects relative paths, `..`, symlinks along any ancestor or
/// on `path` itself, non-regular existing targets, and existing parent
/// directories that are not owner-only (`0700`).
pub(crate) fn validate_private_out_path(path: &Path) -> io::Result<()> {
    reject_unsafe_path(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to write through symlink",
            ));
        }
        Ok(meta) if !meta.is_file() => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target path exists and is not a regular file",
            ));
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        match fs::symlink_metadata(parent) {
            Ok(meta) => validate_owner_dir(&meta)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Atomically writes `bytes` to `path` at mode `0600` (temp + fsync + rename + dir fsync).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    validate_private_out_path(path)?;
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        ensure_private_dir(parent)?;
    }
    private_fs::replace_with_hook(path, bytes, validate_owner_dir, |_| Ok(()))
}
