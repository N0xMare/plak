//! Descriptor-relative publication shared by native stores and runner homes.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;

use rustix::fs::{AtFlags, FileType, Mode, OFlags};

/// Open the parent without following a final symlink.
pub fn open_directory(path: &Path) -> io::Result<File> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// Owner-only access allows a narrower owner mode and inherited setgid.
pub fn owner_only(metadata: &Metadata) -> bool {
    let mode = Mode::from_raw_mode((metadata.mode() & 0o7777) as rustix::fs::RawMode);
    metadata.uid() == rustix::process::geteuid().as_raw()
        && !mode.intersects(Mode::RWXG | Mode::RWXO)
}

/// The two durability boundaries of an atomic write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomicWriteStage {
    /// Staging has not yet committed.
    BeforeFileSync,
    /// Rename succeeded, but the directory is not yet synced.
    BeforeDirectorySync,
}

/// Whether a failed write changed the visible file.
#[derive(Debug, thiserror::Error)]
pub enum WriteError {
    /// No rename took place.
    #[error("private write refused: {0}")]
    Refused(#[from] io::Error),
    /// The new file is visible but may not survive a crash.
    #[error("private file published but directory sync failed: {0}")]
    Published(#[source] io::Error),
}

/// Only the writer that created the staging file may remove it on failure.
pub fn write_at(
    directory: &File,
    name: &OsStr,
    temporary: &OsStr,
    bytes: &[u8],
    mut hook: impl FnMut(AtomicWriteStage) -> io::Result<()>,
) -> Result<(), WriteError> {
    let parent = directory.metadata()?;
    if !parent.is_dir() || !owner_only(&parent) {
        return Err(io::Error::from(io::ErrorKind::PermissionDenied).into());
    }
    if name == temporary
        || [name, temporary]
            .iter()
            .any(|part| Path::new(part).file_name() != Some(*part))
    {
        return Err(io::Error::from(io::ErrorKind::InvalidInput).into());
    }
    let mode = Mode::RUSR | Mode::WUSR;
    let descriptor = rustix::fs::openat(
        directory,
        temporary,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        mode,
    )
    .map_err(io::Error::from)?;
    let mut file = File::from(descriptor);
    let result = (|| -> io::Result<()> {
        rustix::fs::fchmod(&file, mode)?;
        file.write_all(bytes)?;
        hook(AtomicWriteStage::BeforeFileSync)?;
        file.sync_all()?;
        let staged = file.metadata()?;
        if !staged.is_file()
            || staged.nlink() != 1
            || !owner_only(&staged)
            || staged.mode() & 0o7777 != 0o600
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat)
                if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
                    || stat.st_nlink != 1 =>
            {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "expected a single-link regular file",
                ));
            }
            Ok(_) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        rustix::fs::renameat(directory, temporary, directory, name)?;
        Ok(())
    })();
    if let Err(error) = result {
        let _ = rustix::fs::unlinkat(directory, temporary, AtFlags::empty());
        return Err(error.into());
    }
    hook(AtomicWriteStage::BeforeDirectorySync)
        .and_then(|()| directory.sync_all())
        .map_err(WriteError::Published)
}
