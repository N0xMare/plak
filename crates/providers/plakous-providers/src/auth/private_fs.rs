//! Unix private storage. Keep the parent descriptor through publication and sync.

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path};

use rustix::fs::{Mode, OFlags};

use super::{PrivateStoreError, private_temps};

pub use plakous_model::private_fs::{AtomicWriteStage, WriteError, open_directory, owner_only};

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

/// Credential and subscription stores require an exact private directory mode.
pub fn write_at(
    directory: &File,
    name: &OsStr,
    temporary: &OsStr,
    bytes: &[u8],
    hook: impl FnMut(AtomicWriteStage) -> io::Result<()>,
) -> Result<(), WriteError> {
    validate_directory(&directory.metadata()?).map_err(io::Error::other)?;
    plakous_model::private_fs::write_at(directory, name, temporary, bytes, hook)
}

/// Host secret directories may inherit setgid. Only the access bits must
/// match 0700, unlike the exact mode required for subscription stores.
pub fn replace(path: &Path, bytes: &[u8]) -> Result<(), WriteError> {
    replace_with_hook(
        path,
        bytes,
        |directory| {
            if !directory.is_dir() || !owner_only(directory) || directory.mode() & 0o777 != 0o700 {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        },
        |_| Ok(()),
    )
}

pub fn replace_with_hook(
    path: &Path,
    bytes: &[u8],
    validate: impl FnOnce(&Metadata) -> io::Result<()>,
    hook: impl FnMut(AtomicWriteStage) -> io::Result<()>,
) -> Result<(), WriteError> {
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
    validate(&directory.metadata()?)?;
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
    plakous_model::private_fs::write_at(&directory, name, OsStr::new(&temporary), bytes, hook)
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
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn replacement_requires_a_private_parent_and_single_link_regular_target() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        let target = root.path().join("target");
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o750))?;
        assert!(matches!(
            replace(&target, b"new"),
            Err(WriteError::Refused(_))
        ));
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
        fs::write(&target, b"old")?;
        fs::hard_link(&target, root.path().join("alias"))?;
        assert!(matches!(
            replace(&target, b"new"),
            Err(WriteError::Refused(_))
        ));
        assert_eq!(fs::read(&target)?, b"old");
        fs::remove_file(&target)?;
        let _socket = std::os::unix::net::UnixListener::bind(&target)?;
        assert!(matches!(
            replace(&target, b"new"),
            Err(WriteError::Refused(_))
        ));
        Ok(())
    }

    #[test]
    fn publication_failure_preserves_the_owning_writers_file() -> io::Result<()> {
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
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
