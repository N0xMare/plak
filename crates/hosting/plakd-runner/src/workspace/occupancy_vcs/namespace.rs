//! Collision evidence for short physical ref namespaces.

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::Path;

use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};

use super::VcsError;

pub(super) fn lock(common: &Path) -> Result<fs::File, VcsError> {
    let dir = common.join("plak-namespaces");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .or_else(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                Ok(())
            } else {
                Err(error)
            }
        })
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    let guard = rustix::fs::open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(fs::File::from)
    .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    let metadata = guard
        .metadata()
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(VcsError::seal_failed("unsafe namespace directory"));
    }
    rustix::fs::flock(&guard, rustix::fs::FlockOperation::LockExclusive)
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    Ok(guard)
}

pub(super) fn reserve(common: &Path, digest: &str) -> Result<fs::File, VcsError> {
    reserve_prefixes(common, digest, &[16])
}

pub(super) fn reserve_prefix(common: &Path, digest: &str) -> Result<fs::File, VcsError> {
    reserve_prefixes(common, digest, &[8, 16])
        .map_err(|error| VcsError::mint_unavailable(error.detail))
}

fn reserve_prefixes(common: &Path, digest: &str, lengths: &[usize]) -> Result<fs::File, VcsError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(VcsError::seal_failed("invalid tree namespace digest"));
    }
    let guard = lock(common)?;
    sweep_stages(&guard);
    let dir = common.join("plak-namespaces");
    // Check every existing claim before publishing either new claim. A
    // collision must not leave evidence asserting a different prefix owner.
    for length in lengths {
        if let Some(owner) = read_owner(&dir, &digest[..*length])? {
            check_owner(&owner, digest, *length)?;
        }
    }
    // Publish the longer witness first: a process loss must not strand an
    // eight-hex claim that the sixteen-hex cleanup cannot find.
    for length in lengths.iter().rev() {
        let prefix = &digest[..*length];
        if read_owner(&dir, prefix)?.is_none() {
            publish(&dir, digest, prefix)?;
        }
        let owner = read_owner(&dir, prefix)?
            .ok_or_else(|| VcsError::seal_failed("namespace ownership disappeared"))?;
        check_owner(&owner, digest, *length)?;
    }
    Ok(guard)
}

fn sweep_stages(directory: &fs::File) {
    // Namespace publishers all hold this directory lock; no stage can be
    // active while it is held by the next publisher.
    let Ok(entries) = Dir::read_from(directory) else {
        return;
    };
    for entry in entries.take(1024).map_while(Result::ok) {
        let name = entry.file_name();
        let Some(suffix) = name.to_bytes().strip_prefix(b".tmp") else {
            continue;
        };
        if suffix.len() != 6 || !suffix.iter().all(u8::is_ascii_alphanumeric) {
            continue;
        }
        let Ok(stat) = rustix::fs::statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        if FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile
            && stat.st_uid == rustix::process::geteuid().as_raw()
            && !Mode::from_raw_mode(stat.st_mode).intersects(Mode::RWXG | Mode::RWXO)
        {
            let _ = rustix::fs::unlinkat(directory, name, AtFlags::empty());
        }
    }
}

fn publish(dir: &Path, digest: &str, prefix: &str) -> Result<(), VcsError> {
    let path = dir.join(prefix);
    // An atomic link publishes a complete immutable owner identity. Readers
    // never mistake a concurrent creator's partially written file for a collision.
    let mut scratch = tempfile::NamedTempFile::new_in(dir)
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    scratch
        .write_all(digest.as_bytes())
        .and_then(|()| scratch.as_file().sync_all())
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    match scratch.persist_noclobber(&path) {
        Ok(_) => {
            fs::File::open(dir)
                .and_then(|file| file.sync_all())
                .map_err(|error| VcsError::seal_failed(error.to_string()))?;
        }
        Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(VcsError::seal_failed(error.to_string())),
    }
    Ok(())
}

fn read_owner(dir: &Path, prefix: &str) -> Result<Option<String>, VcsError> {
    let path = dir.join(prefix);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(VcsError::seal_failed(error.to_string())),
    };
    if !metadata.is_file()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(VcsError::seal_failed("unsafe namespace ownership evidence"));
    }
    let owner =
        fs::read_to_string(path).map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if owner.len() != 64
        || !owner.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !owner.starts_with(prefix)
    {
        return Err(VcsError::seal_failed(
            "invalid namespace ownership evidence",
        ));
    }
    Ok(Some(owner))
}

fn check_owner(owner: &str, digest: &str, length: usize) -> Result<(), VcsError> {
    if owner != digest {
        return Err(VcsError::seal_failed(if length == 8 {
            "tree prefix collision with another tree in this checkout; existing artifacts retained"
        } else {
            "tree ref namespace prefix collision; existing artifacts retained"
        }));
    }
    Ok(())
}

pub(super) fn owner(common: &Path, tree8: &str) -> Result<String, VcsError> {
    if tree8.len() != 8 || !tree8.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(VcsError::mint_unavailable("invalid copy prefix"));
    }
    let _guard = lock(common)?;
    read_owner(&common.join("plak-namespaces"), tree8)?.ok_or_else(|| {
        VcsError::mint_unavailable("copy prefix ownership is missing; artifacts retained")
    })
}

/// Verifies existing 8-hex and 16-hex namespace claims for `digest` while
/// holding the namespace directory lock, bounded by `deadline`. Never creates
/// the namespace directory or missing claim files.
pub(super) fn verify_existing_owner_within(
    common: &Path,
    digest: &str,
    deadline: std::time::Instant,
) -> Result<fs::File, VcsError> {
    if digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(VcsError::mint_unavailable("invalid tree namespace digest"));
    }
    let dir = common.join("plak-namespaces");
    let guard = match rustix::fs::open(
        &dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fs::File::from(fd),
        Err(rustix::io::Errno::NOENT) => {
            return Err(VcsError::mint_unavailable(
                "copy prefix ownership is missing; artifacts retained",
            ));
        }
        Err(error) => {
            return Err(VcsError::new(
                super::VcsErrorKind::RecoveryRequired,
                format!("namespace directory could not be opened: {error}"),
            ));
        }
    };
    let metadata = guard
        .metadata()
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(VcsError::seal_failed("unsafe namespace directory"));
    }
    match super::lock_exclusive_until(&guard, deadline) {
        Ok(true) => {}
        Ok(false) => {
            return Err(VcsError::new(
                super::VcsErrorKind::RecoveryRequired,
                "namespace lock exceeded its time budget; retained",
            ));
        }
        Err(error) => {
            return Err(VcsError::new(
                super::VcsErrorKind::RecoveryRequired,
                format!("namespace lock failed: {error}"),
            ));
        }
    }
    for length in [8, 16] {
        let owner = read_owner(&dir, &digest[..length])?.ok_or_else(|| {
            VcsError::mint_unavailable("copy prefix ownership is missing; artifacts retained")
        })?;
        if owner != digest {
            return Err(VcsError::mint_unavailable(
                "copy namespace owner differs; retained",
            ));
        }
    }
    Ok(guard)
}

#[cfg(test)]
mod tests {
    #[test]
    fn reservation_sweeps_only_private_stages_under_the_namespace_lock() {
        use super::*;
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};
        let common = tempfile::tempdir().unwrap();
        let directory = common.path().join("plak-namespaces");
        let held = lock(common.path()).unwrap();
        let stage = directory.join(".tmpABC123");
        let shared = directory.join(".tmpABC124");
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&stage)
            .unwrap();
        fs::File::create(&shared)
            .unwrap()
            .set_permissions(fs::Permissions::from_mode(0o640))
            .unwrap();
        let link = directory.join(".tmpABC125");
        symlink(&shared, &link).unwrap();
        assert!(stage.exists(), "an active publisher owns its stage");
        drop(held);
        let digest = "a".repeat(64);
        let _next = reserve(common.path(), &digest).unwrap();
        assert!(!stage.exists());
        assert!(shared.is_file() && link.is_symlink());
        assert!(directory.join(&digest[..16]).is_file());
    }

    #[test]
    fn namespace_reservation_guard_fences_evidence_cleanup() {
        use rustix::fs::{FlockOperation, flock};

        let common = tempfile::tempdir().unwrap();
        let digest = "0123456789abcdef".to_owned() + &"1".repeat(48);
        let guard = super::reserve(common.path(), &digest).unwrap();
        let competing = std::fs::File::open(common.path().join("plak-namespaces")).unwrap();
        assert_eq!(
            flock(&competing, FlockOperation::NonBlockingLockExclusive),
            Err(rustix::io::Errno::WOULDBLOCK)
        );
        drop(guard);
        // A sibling test's fork can hold the same open file description until
        // exec closes its copy. Wait for release with a bound on a leaked lock.
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(flock(&competing, FlockOperation::LockExclusive));
        });
        rx.recv_timeout(std::time::Duration::from_secs(30))
            .expect("namespace lock was not released")
            .unwrap();
    }

    #[test]
    fn a_short_prefix_collision_never_reassigns_the_namespace() {
        let common = tempfile::tempdir().unwrap();
        let first = "0123456789abcdef".to_owned() + &"1".repeat(48);
        let second = "0123456789abcdef".to_owned() + &"2".repeat(48);
        super::reserve(common.path(), &first).unwrap();
        super::reserve(common.path(), &first).unwrap();
        assert!(
            super::reserve(common.path(), &second)
                .unwrap_err()
                .detail
                .contains("collision")
        );
    }
}
