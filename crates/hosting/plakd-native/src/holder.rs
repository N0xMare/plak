//! Exclusive process custody lock on `<state_dir>/host.lock` (`0600`,
//! `O_NOFOLLOW`), preventing two native host instances from opening the same
//! state directory simultaneously.

use std::fs::File;
use std::io::{self, Seek as _, Write as _};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, flock};

use crate::io_file::{ensure_private_dir, open_private_rw};

/// Failure acquiring the exclusive host state-directory lock.
#[derive(Debug, thiserror::Error)]
pub enum HostLockError {
    /// Another `plak-host` process already holds the state-directory lock.
    #[error("state directory is already locked by another host process: {}", path.display())]
    Busy {
        /// Path to the contended lock file.
        path: PathBuf,
    },
    /// The state directory or lock file could not be opened or locked safely.
    #[error("could not acquire host lock {}: {source}", path.display())]
    Io {
        /// Path to the lock file.
        path: PathBuf,
        /// Underlying OS or permission error.
        #[source]
        source: io::Error,
    },
}

/// Exclusive `flock` held for the lifetime of one native host process.
///
/// Dropping `HostLock` explicitly unlocks the descriptor before closing so a
/// concurrently forked child cannot prolong lock ownership.
#[derive(Debug)]
pub struct HostLock {
    path: PathBuf,
    file: File,
}

impl HostLock {
    /// Canonical lock file path inside `state_dir`.
    pub fn lock_path(state_dir: &Path) -> PathBuf {
        state_dir.join("host.lock")
    }

    /// Acquires an exclusive non-blocking `flock` on `<state_dir>/host.lock`.
    ///
    /// Enforces `0700` on `state_dir` and `0600`, single-link, `O_NOFOLLOW`
    /// regular file semantics on `host.lock`.
    pub fn acquire(state_dir: &Path) -> Result<Self, HostLockError> {
        let path = Self::lock_path(state_dir);
        ensure_private_dir(state_dir).map_err(|source| HostLockError::Io {
            path: path.clone(),
            source,
        })?;
        let mut file = open_private_rw(&path).map_err(|source| HostLockError::Io {
            path: path.clone(),
            source,
        })?;
        match flock(&file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => {}
            Err(error) if is_busy_errno(error) => {
                return Err(HostLockError::Busy { path });
            }
            Err(error) => {
                return Err(HostLockError::Io {
                    path,
                    source: error.into(),
                });
            }
        }
        // Record our PID for operator diagnostics; the kernel flock is authoritative.
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let write_result = (|| -> io::Result<()> {
            file.set_len(0)?;
            file.seek(io::SeekFrom::Start(0))?;
            writeln!(file, "{pid}")?;
            file.sync_all()
        })();
        if let Err(source) = write_result {
            let _ = flock(&file, FlockOperation::Unlock);
            return Err(HostLockError::Io { path, source });
        }
        Ok(Self { path, file })
    }

    /// Path to the held lock file.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for HostLock {
    fn drop(&mut self) {
        let _ = flock(&self.file, FlockOperation::Unlock);
    }
}

fn is_busy_errno(errno: rustix::io::Errno) -> bool {
    errno == rustix::io::Errno::WOULDBLOCK || errno == rustix::io::Errno::AGAIN
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn exclusive_lock_blocks_second_holder_and_releases_on_drop() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");

        let lock = HostLock::acquire(&state_dir).unwrap();
        assert_eq!(lock.path(), state_dir.join("host.lock"));
        let meta = fs::symlink_metadata(lock.path()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);

        let err = HostLock::acquire(&state_dir).unwrap_err();
        assert!(matches!(err, HostLockError::Busy { .. }), "{err}");

        drop(lock);

        let reacquired = HostLock::acquire(&state_dir).unwrap();
        assert_eq!(reacquired.path(), state_dir.join("host.lock"));
    }

    #[test]
    fn refuses_symlink_and_group_readable_lock_file() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        fs::create_dir(&state_dir).unwrap();
        fs::set_permissions(&state_dir, fs::Permissions::from_mode(0o700)).unwrap();

        let target = root.join("other");
        fs::write(&target, b"").unwrap();
        symlink(&target, state_dir.join("host.lock")).unwrap();
        assert!(matches!(
            HostLock::acquire(&state_dir),
            Err(HostLockError::Io { .. })
        ));

        fs::remove_file(state_dir.join("host.lock")).unwrap();
        fs::write(state_dir.join("host.lock"), b"").unwrap();
        fs::set_permissions(
            state_dir.join("host.lock"),
            fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        assert!(matches!(
            HostLock::acquire(&state_dir),
            Err(HostLockError::Io { .. })
        ));
    }

    #[test]
    fn refuses_relative_state_dir() {
        assert!(matches!(
            HostLock::acquire(Path::new("relative/state")),
            Err(HostLockError::Io { .. })
        ));
    }
}
