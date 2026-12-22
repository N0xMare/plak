//! The native row store: bundled SQLite, file-backed under a
//! process-lifetime lock, or `:memory:`.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::num::NonZeroUsize;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use plakous_agent::internal::rows::{
    Commit, Committed, FeedRows, Head, ItemsRead, NewSession, OpenedRows, PruneReceipt,
    PruneSession, ROW_SCHEMA_REVISION, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, FeedSeq,
    FeedTail, Page, RuntimeDurability, SessionId, SessionQuery, SessionStoreError, SessionSummary,
    StoreFuture, StoreReclaimMode, StoreReclaimReport, StoreUsage,
};
use plakous_model::HistorySegment;
use rusqlite::{Connection, OpenFlags};
use rustix::fs::OFlags;
use tokio::sync::Mutex;

use super::MemoryStoreLimits;
use super::rows::{self, Meta};
use super::sql::map_error as sqlite;

/// `application_id` of a row store file ("PLK6").
pub(super) const APPLICATION_ID: i64 = 0x504c_4b36;
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);

/// Releases the advisory lock immediately on drop so a concurrently forked
/// child waiting on `exec` cannot prolong lock ownership past store close.
struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// One process's handle to a row store. Opening takes the next writer
/// generation; a file store also holds `<database>.lock` until dropped, so
/// a second process is refused with `StoreOwned`.
pub struct SqliteRowStore {
    database: Arc<Mutex<Database>>,
    generation: u64,
}

struct Database {
    connection: Connection,
    meta: Meta,
    _lock: Option<StoreLock>,
}

impl std::fmt::Debug for SqliteRowStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteRowStore")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

fn io_error(error: std::io::Error) -> SessionStoreError {
    let kind = error.kind();
    drop(error);
    match kind {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => {
            SessionStoreError::StorageFull
        }
        _ => SessionStoreError::BackendUnavailable,
    }
}

/// `runtime.sqlite3` locks `runtime.sqlite3.lock` beside it.
fn lock_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

fn regular_file(path: &Path) -> Result<File, SessionStoreError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed())
        .open(path)
        .map_err(io_error)?;
    let metadata = file.metadata().map_err(io_error)?;
    if !metadata.is_file() || metadata.nlink() != 1 {
        return Err(SessionStoreError::BackendUnavailable);
    }
    Ok(file)
}

fn take_lock(database: &Path) -> Result<StoreLock, SessionStoreError> {
    let file = regular_file(&lock_path(database))?;
    match file.try_lock() {
        Ok(()) => Ok(StoreLock(file)),
        Err(TryLockError::WouldBlock) => Err(SessionStoreError::StoreOwned),
        Err(TryLockError::Error(_)) => Err(SessionStoreError::BackendUnavailable),
    }
}

impl SqliteRowStore {
    /// Opens or creates the store at `path`. A store of another schema
    /// revision, an older epoch or a foreign database is refused and left
    /// unchanged.
    ///
    /// # Errors
    /// `StoreOwned` while another handle holds the lock, `UnsupportedSchema`
    /// for another format, or a backend failure.
    pub fn open(path: &Path, limits: MemoryStoreLimits) -> Result<Self, SessionStoreError> {
        let (store, _) = Self::open_with_seed(path, false, None, limits)?;
        Ok(store)
    }

    pub(in crate::sessions) fn open_hosted(
        path: &Path,
        seed: Option<&str>,
        limits: MemoryStoreLimits,
    ) -> Result<(Self, Option<String>), SessionStoreError> {
        Self::open_with_seed(path, true, seed, limits)
    }

    fn open_with_seed(
        path: &Path,
        hosted: bool,
        seed: Option<&str>,
        limits: MemoryStoreLimits,
    ) -> Result<(Self, Option<String>), SessionStoreError> {
        if path == Path::new(":memory:")
            || path.as_os_str().is_empty()
            || path.ancestors().any(Path::is_symlink)
        {
            return Err(SessionStoreError::BackendUnavailable);
        }
        let lock = take_lock(path)?;
        let database = regular_file(path)?;
        // Even closing a writable SQLite connection can checkpoint a pending WAL.
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sqlite)?;
        let app: i64 = connection
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(sqlite)?;
        let version: i64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sqlite)?;
        let fresh: bool = connection
            .query_row(
                "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*')",
                [],
                |row| row.get(0),
            )
            .map_err(sqlite)?;
        let identity = if fresh {
            (0, 0)
        } else {
            (APPLICATION_ID, i64::from(ROW_SCHEMA_REVISION))
        };
        if (app, version) != identity {
            return Err(SessionStoreError::UnsupportedSchema);
        }
        if !fresh {
            rows::reject_legacy_tables(&connection)?;
            rows::check_format(&connection)?;
            if !hosted {
                rows::reject_seeded(&connection)?;
            }
        }
        drop(connection);
        if database.metadata().map_err(io_error)?.mode() & 0o077 != 0 {
            return Err(SessionStoreError::BackendUnavailable);
        }
        drop(database);
        let mut connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sqlite)?;
        connection.busy_timeout(BUSY_TIMEOUT).map_err(sqlite)?;
        // On an existing file this pragma rewrites the header, so only a
        // fresh file sets it; a refused store stays byte-identical.
        if fresh {
            connection
                .execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
                .map_err(sqlite)?;
        }
        connection
            .execute_batch(
                "PRAGMA journal_mode = WAL; PRAGMA synchronous = FULL;
                 PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF;",
            )
            .map_err(sqlite)?;
        let (generation, recorded_seed) = rows::bootstrap(&mut connection, seed)?;
        if !hosted && recorded_seed.is_some() {
            return Err(SessionStoreError::IdentityConflict);
        }
        #[cfg(feature = "test-support")]
        rows::trace::install(&mut connection, "runtime").map_err(sqlite)?;
        let meta = Meta::new(generation, limits, RuntimeDurability::Required);
        rows::resume(&mut connection, &meta)?;
        Ok((Self::new(connection, meta, Some(lock)), recorded_seed))
    }

    /// A process-memory store. No lock: nothing else can open it.
    ///
    /// # Errors
    /// A backend failure.
    pub fn in_memory(limits: MemoryStoreLimits) -> Result<Self, SessionStoreError> {
        let mut connection = Connection::open_in_memory().map_err(sqlite)?;
        connection
            .execute_batch("PRAGMA foreign_keys = ON; PRAGMA trusted_schema = OFF;")
            .map_err(sqlite)?;
        let (generation, _) = rows::bootstrap(&mut connection, None)?;
        let meta = Meta::new(generation, limits, RuntimeDurability::Disabled);
        Ok(Self::new(connection, meta, None))
    }

    fn new(connection: Connection, meta: Meta, lock: Option<StoreLock>) -> Self {
        Self {
            generation: meta.generation,
            database: Arc::new(Mutex::new(Database {
                connection,
                meta,
                _lock: lock,
            })),
        }
    }

    /// The writer generation this handle holds.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.generation
    }

    #[cfg(test)]
    pub(in crate::sessions) async fn block_reads(&self) -> impl Drop + '_ {
        self.database.lock().await
    }

    fn with<T: Send + 'static>(
        &self,
        operation: impl FnOnce(&mut Connection, &Meta) -> Result<T, SessionStoreError> + Send + 'static,
    ) -> StoreFuture<'_, T> {
        Box::pin(async move {
            // Queue in poll order before dispatch. Even if the waiter times out,
            // the operation owns the connection and file lock until it finishes.
            let mut database = Arc::clone(&self.database).lock_owned().await;
            let run = move || {
                let Database {
                    connection, meta, ..
                } = &mut *database;
                operation(connection, meta)
            };
            match tokio::runtime::Handle::try_current() {
                Ok(runtime) => runtime
                    .spawn_blocking(run)
                    .await
                    .map_err(|_| SessionStoreError::BackendUnavailable)?,
                Err(_) => run(),
            }
        })
    }
}

rows::impl_row_store!(SqliteRowStore);

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "current_thread")]
    async fn blocked_sqlite_yields_to_timeout_and_keeps_its_place()
    -> Result<(), Box<dyn std::error::Error>> {
        let store = SqliteRowStore::in_memory(MemoryStoreLimits::default())?;
        let (resume, wait) = std::sync::mpsc::channel();
        let blocked = store.with(move |connection, _| {
            wait.recv_timeout(Duration::from_secs(5))
                .map_err(|_| SessionStoreError::BackendUnavailable)?;
            connection
                .execute_batch("PRAGMA user_version = 42")
                .map_err(sqlite)
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), blocked)
                .await
                .is_err()
        );
        let mut next = store.with(|connection, _| {
            connection
                .pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .map_err(sqlite)
        });
        assert!(futures::poll!(&mut next).is_pending());
        resume.send(())?;
        assert_eq!(next.await?, 42);
        Ok(())
    }
}
