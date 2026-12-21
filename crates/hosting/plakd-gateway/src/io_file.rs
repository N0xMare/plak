//! Private files and directories for the gateway home. Mode, ownership, link
//! count and symlink refusal are checked on the opened descriptor.

use plakous::auth::private_fs::{self, WriteError};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::Path;

use rustix::fs::{Mode, OFlags, open};

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    let directory = private_fs::open_directory(path)?;
    validate_parent(&directory.metadata()?)
}

fn validate_parent(metadata: &fs::Metadata) -> io::Result<()> {
    if !private_fs::owner_only(metadata) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "gateway directory must be owner-only",
        ));
    }
    Ok(())
}

pub fn private_file(path: &Path) -> io::Result<File> {
    open_private(path, OFlags::RDWR | OFlags::CREATE)
}

pub fn read_private(path: &Path) -> io::Result<File> {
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
            format!(
                "{} must be a single-link regular file accessible only to the current user",
                path.display()
            ),
        ));
    }
    Ok(file)
}

/// Atomically replaces `path` with `bytes` at mode 0600 via a randomized
/// exclusive temporary file (`O_CREAT | O_EXCL | O_NOFOLLOW`), syncing both
/// the file and its parent directory.
pub fn write_private(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    #[cfg(not(test))]
    let hook = |_| Ok(());
    #[cfg(test)]
    let hook = |stage| {
        if stage == private_fs::AtomicWriteStage::BeforeDirectorySync && FAIL_SYNC.replace(false) {
            return Err(io::Error::other("injected directory sync failure"));
        }
        Ok(())
    };
    private_fs::replace_with_hook(path, bytes, validate_parent, hook)
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}
