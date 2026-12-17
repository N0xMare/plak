//! The native epoch-42 row store: bundled SQLite, file-backed under a
//! process-lifetime lock, or `:memory:`.

use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use plakous_agent::internal::rows::{
    Commit, Committed, FeedRows, ForkSession, Head, ItemsRead, NewSession, OpenedRows,
    PruneReceipt, PruneSession, ROW_SCHEMA_REVISION, RowStore, RowsAt, RowsRead,
};
use plakous_agent::internal::{
    ArchiveReceipt, ArchiveSession, DeleteReceipt, DeleteSession, DurabilityReport, FeedSeq,
    FeedTail, Page, RuntimeDurability, SessionId, SessionQuery, SessionStoreError, SessionSummary,
    StoreFuture, StoreReclaimMode, StoreReclaimReport, StoreUsage,
};
use plakous_model::HistorySegment;
use rusqlite::Connection;

use super::MemoryStoreLimits;
use super::rows::{self, Meta};

/// `application_id` of an epoch-42 store ("PLK6").
const APPLICATION_ID: i64 = 0x504c_4b36;
const BUSY_TIMEOUT: Duration = Duration::from_secs(15);

/// One process's handle to an epoch-42 store. Opening takes the next writer
/// generation; a file store also holds `<database>.lock` until dropped, so
/// a second process is refused with `StoreOwned`.
pub struct SqliteRowStore {
    connection: Mutex<Connection>,
    meta: Meta,
    durability: RuntimeDurability,
    _lock: Option<File>,
}

impl std::fmt::Debug for SqliteRowStore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SqliteRowStore")
            .field("generation", &self.meta.generation)
            .finish_non_exhaustive()
    }
}

fn sqlite(error: rusqlite::Error) -> SessionStoreError {
    super::sqlite::sql::map_error(error)
}

/// `runtime.sqlite3` locks `runtime.sqlite3.lock` beside it.
fn lock_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

fn take_lock(database: &Path) -> Result<File, SessionStoreError> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path(database))
        .map_err(|_| SessionStoreError::BackendUnavailable)?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(SessionStoreError::StoreOwned),
        Err(TryLockError::Error(_)) => Err(SessionStoreError::BackendUnavailable),
    }
}

impl SqliteRowStore {
    /// Opens or creates the store at `path`. An epoch-41 or foreign
    /// database is refused and left unchanged.
    ///
    /// # Errors
    /// `StoreOwned` while another handle holds the lock, `UnsupportedSchema`
    /// for another format, or a backend failure.
    pub fn open(path: &Path, limits: MemoryStoreLimits) -> Result<Self, SessionStoreError> {
        let lock = take_lock(path)?;
        let mut connection = Connection::open(path).map_err(sqlite)?;
        let app: i64 = connection
            .pragma_query_value(None, "application_id", |row| row.get(0))
            .map_err(sqlite)?;
        let version: i64 = connection
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(sqlite)?;
        if (app != 0 && app != APPLICATION_ID)
            || (version != 0 && version != i64::from(ROW_SCHEMA_REVISION))
        {
            return Err(SessionStoreError::UnsupportedSchema);
        }
        connection.busy_timeout(BUSY_TIMEOUT).map_err(sqlite)?;
        connection
            .execute_batch(
                "PRAGMA auto_vacuum = INCREMENTAL; PRAGMA journal_mode = WAL;
                 PRAGMA synchronous = FULL; PRAGMA foreign_keys = ON;
                 PRAGMA trusted_schema = OFF;",
            )
            .map_err(sqlite)?;
        let (generation, _) = rows::bootstrap(&mut connection, None)?;
        connection
            .execute_batch(&format!(
                "PRAGMA application_id = {APPLICATION_ID}; PRAGMA user_version = {ROW_SCHEMA_REVISION};"
            ))
            .map_err(sqlite)?;
        Ok(Self {
            connection: Mutex::new(connection),
            meta: Meta::new(generation, limits),
            durability: RuntimeDurability::Required,
            _lock: Some(lock),
        })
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
        Ok(Self {
            connection: Mutex::new(connection),
            meta: Meta::new(generation, limits),
            durability: RuntimeDurability::Disabled,
            _lock: None,
        })
    }

    /// The writer generation this handle holds.
    #[must_use]
    pub const fn generation(&self) -> u64 {
        self.meta.generation
    }

    fn connection(&self) -> Result<MutexGuard<'_, Connection>, SessionStoreError> {
        self.connection
            .lock()
            .map_err(|_| SessionStoreError::BackendUnavailable)
    }

    fn report(&self) -> DurabilityReport {
        DurabilityReport::from_store(self.durability, 0, None)
    }
}

impl SqliteRowStore {
    fn with<T>(
        &self,
        operation: impl FnOnce(&mut Connection, &Meta) -> Result<T, SessionStoreError>,
    ) -> Result<T, SessionStoreError> {
        operation(&mut *self.connection()?, &self.meta)
    }

    const fn meta(&self) -> &Meta {
        &self.meta
    }

    fn vacuum(&self) -> Result<(), SessionStoreError> {
        self.connection()?
            .execute_batch("PRAGMA incremental_vacuum;")
            .map_err(sqlite)
    }
}

rows::impl_row_store!(SqliteRowStore);
