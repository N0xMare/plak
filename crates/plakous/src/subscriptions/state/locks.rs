//! The account's compatibility lock: one in-process exclusive writer per
//! account layout, keyed by the directory holding the lock path, so every
//! provider sharing a layout serializes. The process that owns the store is
//! its only writer, so no filesystem lock is taken. Hosted (wasm32) lines hold no local accounts.

#[cfg(unix)]
mod imp {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, Weak};

    use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

    use crate::subscriptions::NativeSubscriptionError;
    use std::path::{Path, PathBuf};

    /// Set once the account directory is removed: a writer that waited for
    /// the lock across the removal has no account left to write.
    type Cell = AsyncMutex<AtomicBool>;

    static CELLS: Mutex<BTreeMap<PathBuf, Weak<Cell>>> = Mutex::new(BTreeMap::new());

    pub(in crate::subscriptions) struct PrivateFilesystemLock {
        guard: OwnedMutexGuard<AtomicBool>,
        path: PathBuf,
    }

    impl PrivateFilesystemLock {
        pub(in crate::subscriptions) fn verify(&self) -> Result<(), NativeSubscriptionError> {
            if self.guard.load(Ordering::Acquire) {
                return Err(NativeSubscriptionError::UnsafeStorage);
            }
            Ok(())
        }

        /// Marks the account removed for every waiter; a later lock of the
        /// same path starts a new account.
        pub(in crate::subscriptions) fn retire(&self) {
            self.guard.store(true, Ordering::Release);
            if let Ok(mut cells) = CELLS.lock() {
                cells.remove(&self.path);
            }
        }
    }

    fn cell(path: &Path) -> Result<(Arc<Cell>, &Path), NativeSubscriptionError> {
        let path = path
            .parent()
            .filter(|_| path.is_absolute())
            .ok_or(NativeSubscriptionError::UnsafeStorage)?;
        let mut cells = CELLS
            .lock()
            .map_err(|_| NativeSubscriptionError::Internal)?;
        if let Some(cell) = cells.get(path).and_then(Weak::upgrade) {
            return Ok((cell, path));
        }
        cells.retain(|_, cell| cell.strong_count() != 0);
        let cell = Arc::new(AsyncMutex::new(AtomicBool::new(false)));
        cells.insert(path.to_owned(), Arc::downgrade(&cell));
        Ok((cell, path))
    }

    fn held(path: &Path, guard: OwnedMutexGuard<AtomicBool>) -> PrivateFilesystemLock {
        PrivateFilesystemLock {
            guard,
            path: path.to_owned(),
        }
    }

    pub(in crate::subscriptions) async fn acquire(
        path: &Path,
    ) -> Result<PrivateFilesystemLock, NativeSubscriptionError> {
        let (cell, key) = cell(path)?;
        Ok(held(key, cell.lock_owned().await))
    }

    /// Waits for the lock; only off an async executor.
    pub(in crate::subscriptions) fn blocking_acquire(
        path: &Path,
    ) -> Result<PrivateFilesystemLock, NativeSubscriptionError> {
        let (cell, key) = cell(path)?;
        Ok(held(key, cell.blocking_lock_owned()))
    }

    pub(in crate::subscriptions) fn try_acquire(
        path: &Path,
    ) -> Result<Option<PrivateFilesystemLock>, NativeSubscriptionError> {
        let (cell, key) = cell(path)?;
        Ok(cell.try_lock_owned().ok().map(|guard| held(key, guard)))
    }
}

#[cfg(not(unix))]
mod imp {
    use crate::subscriptions::NativeSubscriptionError;
    use std::path::Path;

    pub(in crate::subscriptions) struct PrivateFilesystemLock;

    impl PrivateFilesystemLock {
        pub(in crate::subscriptions) fn verify(&self) -> Result<(), NativeSubscriptionError> {
            Err(NativeSubscriptionError::UnsupportedPlatform)
        }

        pub(in crate::subscriptions) fn retire(&self) {}
    }

    #[allow(clippy::unused_async, reason = "matches the unix signature")]
    pub(in crate::subscriptions) async fn acquire(
        _path: &Path,
    ) -> Result<PrivateFilesystemLock, NativeSubscriptionError> {
        Err(NativeSubscriptionError::UnsupportedPlatform)
    }

    pub(in crate::subscriptions) fn blocking_acquire(
        _path: &Path,
    ) -> Result<PrivateFilesystemLock, NativeSubscriptionError> {
        Err(NativeSubscriptionError::UnsupportedPlatform)
    }

    pub(in crate::subscriptions) fn try_acquire(
        _path: &Path,
    ) -> Result<Option<PrivateFilesystemLock>, NativeSubscriptionError> {
        Err(NativeSubscriptionError::UnsupportedPlatform)
    }
}

pub(in crate::subscriptions) use imp::PrivateFilesystemLock;
pub(super) use imp::{
    acquire as acquire_private_filesystem_lock,
    blocking_acquire as blocking_acquire_private_filesystem_lock,
    try_acquire as try_acquire_private_filesystem_lock,
};
