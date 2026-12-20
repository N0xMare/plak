//! Unix private storage. Keep the parent descriptor through publication and sync.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{self, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path};

use rustix::fs::{AtFlags, Mode, OFlags};

use super::{PrivateStoreError, private_temps};

pub fn open_directory(path: &Path) -> io::Result<File> {
    Ok(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

pub fn open_child(parent: &File, name: &OsStr) -> io::Result<File> {
    Ok(rustix::fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

/// Refuse links at every step and require a private leaf.
pub fn open_private_directory(path: &Path) -> Result<File, PrivateStoreError> {
    if !path.is_absolute() {
        return Err(PrivateStoreError::InvalidPath);
    }
    let mut directory =
        open_directory(Path::new("/")).map_err(|_| PrivateStoreError::UnsafeDirectory)?;
    for component in path.components() {
        match component {
            Component::RootDir => {}
            Component::Normal(name) => {
                directory =
                    open_child(&directory, name).map_err(|_| PrivateStoreError::UnsafeDirectory)?;
            }
            _ => return Err(PrivateStoreError::InvalidPath),
        }
    }
    validate_directory(
        &directory
            .metadata()
            .map_err(|_| PrivateStoreError::UnsafeDirectory)?,
    )?;
    Ok(directory)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AtomicWriteStage {
    BeforeFileSync,
    BeforeDirectorySync,
}

#[derive(Debug)]
pub enum WriteError {
    Refused(io::Error),
    Published(io::Error),
}

impl From<io::Error> for WriteError {
    fn from(error: io::Error) -> Self {
        Self::Refused(error)
    }
}

/// Only the writer that created the staging file may remove it on failure.
pub fn write_at(
    directory: &File,
    name: &OsStr,
    temporary: &OsStr,
    bytes: &[u8],
    mut hook: impl FnMut(AtomicWriteStage) -> io::Result<()>,
) -> Result<(), WriteError> {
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
        validate_file(&file.metadata()?).map_err(io::Error::other)?;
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

/// Replace a host secret in its already established directory.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    use std::fmt::Write as _;
    let name = path
        .file_name()
        .ok_or(io::ErrorKind::InvalidInput)
        .map_err(io::Error::from)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let directory = open_directory(parent)?;
    match rustix::fs::statat(&directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if rustix::fs::FileType::from_raw_mode(stat.st_mode).is_symlink() => {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing to replace symlink",
            )
            .into());
        }
        Ok(_) | Err(rustix::io::Errno::NOENT) => {}
        Err(error) => return Err(io::Error::from(error).into()),
    }
    if let Some(base) = name.to_str() {
        private_temps::sweep_hex_siblings(&directory, base);
    }
    let mut entropy = [0_u8; 16];
    getrandom::fill(&mut entropy).map_err(|error| io::Error::other(error.to_string()))?;
    let mut temporary = format!(".{}.", name.to_str().unwrap_or("private"));
    for byte in entropy {
        let _ = write!(temporary, "{byte:02x}");
    }
    temporary.push_str(".tmp");
    write_at(&directory, name, OsStr::new(&temporary), bytes, |_| Ok(()))
}

pub fn validate_directory(metadata: &Metadata) -> Result<(), PrivateStoreError> {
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

pub fn validate_file(metadata: &Metadata) -> Result<(), PrivateStoreError> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn publication_failure_preserves_the_owning_writers_file() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let directory = File::open(root.path())?;
        let target = root.path().join("target");
        let temporary = root.path().join("stage");
        fs::write(&target, b"old")?;
        fs::write(&temporary, b"other writer")?;
        let publish = |fail_at| {
            write_at(
                &directory,
                OsStr::new("target"),
                OsStr::new("stage"),
                b"new",
                |stage| {
                    if stage == fail_at {
                        Err(io::Error::other("sync failed"))
                    } else {
                        Ok(())
                    }
                },
            )
        };
        assert!(
            matches!(publish(AtomicWriteStage::BeforeFileSync), Err(WriteError::Refused(error)) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&temporary)?, b"other writer");
        fs::remove_file(&temporary)?;
        assert!(matches!(
            publish(AtomicWriteStage::BeforeFileSync),
            Err(WriteError::Refused(_))
        ));
        assert!(!temporary.exists());
        assert_eq!(fs::read(&target)?, b"old");
        assert!(matches!(
            publish(AtomicWriteStage::BeforeDirectorySync),
            Err(WriteError::Published(_))
        ));
        assert_eq!(fs::read(&target)?, b"new");
        assert_eq!(fs::metadata(target)?.mode() & 0o7777, 0o600);
        Ok(())
    }
}
