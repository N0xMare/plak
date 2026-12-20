//! Private files and directories for the gateway home. Mode, ownership, link
//! count and symlink refusal are checked on the opened descriptor.

use plakous::auth::private_fs::{self, WriteError};
use std::fs::{self, File};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::Path;

use rustix::fs::{Mode, OFlags, open};

pub fn ensure_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)?;
    let directory = private_fs::open_directory(path)?;
    private_fs::validate_directory(&directory.metadata()?).map_err(|_| {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} must be a private directory", path.display()),
        )
    })
}

pub fn private_file(path: &Path) -> io::Result<File> {
    let fd = open(
        path,
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let file = File::from(fd);
    if private_fs::validate_file(&file.metadata()?).is_err() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} must be a single-link regular file owned by the current user with mode 0600",
                path.display()
            ),
        ));
    }
    Ok(file)
}

/// Atomically replaces `path` with `bytes` at mode 0600 via a randomized
/// exclusive temporary file (`O_CREAT | O_EXCL | O_NOFOLLOW`), syncing both
/// the file and its parent directory.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    if let Some(parent) = parent {
        ensure_private_dir(parent)?;
    }
    private_fs::replace(path, bytes).map_err(|error| match error {
        WriteError::Refused(error) | WriteError::Published(error) => error,
    })
}
