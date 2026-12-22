use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior, params_from_iter};
use rustix::fs::OFlags;

use super::{
    Bind, Cell, Database, Error, QueryOutcome, Row, STATEMENT_LIMIT, Sql, check_cell, prepare,
};

/// Releases the advisory lock immediately on drop so a concurrently forked
/// child waiting on `exec` cannot prolong lock ownership past database close.
struct StoreLock(File);

impl Drop for StoreLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn io_error(error: std::io::Error) -> Error {
    match error.kind() {
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded => Error::StorageFull,
        _ => Error::Unavailable,
    }
}

fn lock_path(database: &Path) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push(".lock");
    PathBuf::from(name)
}

fn regular_file(path: &Path) -> Result<File, Error> {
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
    if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
        return Err(Error::Unavailable);
    }
    Ok(file)
}

fn take_lock(database: &Path) -> Result<StoreLock, Error> {
    let file = regular_file(&lock_path(database))?;
    match file.try_lock() {
        Ok(()) => Ok(StoreLock(file)),
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => Err(Error::Unavailable),
    }
}

/// Native SQLite adapter. The caller supplies the connection or opens a private
/// WAL file with single-writer locking. A hosted database also refuses raw
/// INTEGER cells, as the Durable Object adapter does.
pub struct NativeDatabase {
    // Field order matters: close the SQLite connection before releasing the lock.
    connection: Mutex<Connection>,
    hosted: bool,
    _lock: Option<StoreLock>,
}

impl NativeDatabase {
    /// Takes ownership of a SQLite connection.
    pub const fn new(connection: Connection) -> Self {
        Self {
            connection: Mutex::new(connection),
            hosted: false,
            _lock: None,
        }
    }

    /// Takes ownership of a SQLite connection whose reads read integers only
    /// through [`sql_i64!`](crate::sql_i64), as in a Durable Object.
    pub const fn hosted(connection: Connection) -> Self {
        Self {
            connection: Mutex::new(connection),
            hosted: true,
            _lock: None,
        }
    }

    /// Opens or creates a private (`0600`) WAL-mode SQLite file at an absolute,
    /// symlink-free path under an exclusive `<path>.lock` advisory lock, with
    /// hosted integer enforcement (reads require [`sql_i64!`](crate::sql_i64)),
    /// foreign keys enabled, a 5-second busy timeout, full durability, and
    /// trusted schema disabled.
    ///
    /// # Errors
    /// Returns [`Error::Unavailable`] if the path is relative/unsafe, locked by
    /// another owner, has unsafe permissions/links, or cannot be opened, or
    /// [`Error::StorageFull`] if SQLite reports disk full.
    pub fn open_hosted_file(path: &Path) -> Result<Self, Error> {
        if !path.is_absolute()
            || path.file_name().is_none()
            || path
                .components()
                .any(|component| matches!(component, Component::ParentDir))
            || path.ancestors().any(Path::is_symlink)
        {
            return Err(Error::Unavailable);
        }
        let lock = take_lock(path)?;
        let database = regular_file(path)?;
        drop(database);
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(native_error)?;
        connection
            .busy_timeout(Duration::from_millis(5000))
            .map_err(native_error)?;
        let journal_mode: String = connection
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .map_err(native_error)?;
        if !journal_mode.eq_ignore_ascii_case("wal") {
            return Err(Error::Unavailable);
        }
        connection
            .execute_batch(
                "PRAGMA synchronous = FULL;
                 PRAGMA foreign_keys = ON;
                 PRAGMA trusted_schema = OFF;",
            )
            .map_err(native_error)?;
        Ok(Self {
            connection: Mutex::new(connection),
            hosted: true,
            _lock: Some(lock),
        })
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` for clean drain or backup.
    ///
    /// # Errors
    /// Returns [`Error::Unavailable`] if a transaction is active, the database
    /// is not in WAL mode, or another connection prevents full WAL truncation,
    /// or [`Error::StorageFull`] if SQLite reports disk full.
    pub fn checkpoint_truncate(&self) -> Result<(), Error> {
        let connection = self.connection.try_lock().map_err(|_| Error::Unavailable)?;
        let result: (i64, i64, i64) = connection
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .map_err(native_error)?;
        if result != (0, 0, 0) {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}

/// A closure-scoped native transaction.
pub struct NativeTransaction<'a>(Transaction<'a>, bool);

impl Database for NativeDatabase {
    type Tx<'a> = NativeTransaction<'a>;

    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E> {
        let mut connection = self.connection.try_lock().map_err(|_| Error::Unavailable)?;
        let tx = NativeTransaction(
            connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(native_error)?,
            self.hosted,
        );
        let value = operation(&tx)?;
        tx.0.commit().map_err(native_error)?;
        Ok(value)
    }
}

impl Sql for NativeTransaction<'_> {
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> Result<usize, Error> {
        let statement = prepare(statement, binds)?;
        self.0
            .execute(
                &statement,
                params_from_iter(binds.iter().copied().map(value)),
            )
            .map_err(native_error)
    }

    fn query(&self, statement: &str, max_rows: usize) -> Result<QueryOutcome, Error> {
        const MAX_COLUMNS: usize = 65;
        const MAX_COLUMN_NAME_BYTES: usize = 129;
        const MAX_CELL_BYTES: usize = 16 * 1024 + 1;
        const MAX_QUERY_BYTES: usize = 128 * 1024;
        if statement.len() > STATEMENT_LIMIT {
            return Err(Error::Limit);
        }
        let failed = |error: rusqlite::Error| QueryOutcome::Failed {
            message: error.to_string(),
        };
        let mut stmt = match self.0.prepare(statement) {
            Ok(stmt) => stmt,
            Err(error) => return Ok(failed(error)),
        };
        // The engine's own verdict backs the caller's lexical proof.
        if !stmt.readonly() {
            return Ok(QueryOutcome::Failed {
                message: "the statement is not read-only".to_owned(),
            });
        }
        let columns: Vec<String> = stmt
            .column_names()
            .take(MAX_COLUMNS)
            .map(|name| truncate_utf8(name, MAX_COLUMN_NAME_BYTES).to_owned())
            .collect();
        let mut rows = match stmt.query([]) {
            Ok(rows) => rows,
            Err(error) => return Ok(failed(error)),
        };
        let mut out = Vec::new();
        let mut approx_bytes = columns.iter().map(String::len).sum::<usize>();
        while out.len() < max_rows {
            let row = match rows.next() {
                Ok(Some(row)) => row,
                Ok(None) => break,
                Err(error) => return Ok(failed(error)),
            };
            let mut cells = Vec::with_capacity(columns.len());
            for index in 0..columns.len() {
                let raw = row.get_ref(index).map_err(|_| Error::Shape)?;
                let cell_val = json_bounded(raw, MAX_CELL_BYTES);
                approx_bytes = approx_bytes.saturating_add(match &cell_val {
                    serde_json::Value::String(s) => s.len() + 2,
                    _ => 16,
                });
                cells.push(cell_val);
            }
            out.push(cells);
            if approx_bytes >= MAX_QUERY_BYTES {
                break;
            }
        }
        Ok(QueryOutcome::Rows { columns, rows: out })
    }

    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        mut visit: impl FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let statement = prepare(statement, binds)?;
        let mut stmt = self.0.prepare(&statement).map_err(native_error)?;
        let width = stmt.column_count();
        let mut rows = stmt
            .query(params_from_iter(binds.iter().copied().map(value)))
            .map_err(native_error)?;
        while let Some(row) = rows.next().map_err(native_error)? {
            let cells = (0..width)
                .map(|index| cell(row.get_ref(index).map_err(|_| Error::Shape)?, self.1))
                .collect::<Result<_, _>>()?;
            visit(&Row(cells))?;
        }
        Ok(())
    }
}

fn value(bind: Bind<'_>) -> Value {
    match bind {
        Bind::Null => Value::Null,
        Bind::I64(value) => Value::Integer(value),
        Bind::U64(value) => Value::Blob(value.to_be_bytes().to_vec()),
        Bind::Text(value) => Value::Text(value.to_owned()),
        Bind::Blob(value) => Value::Blob(value.to_vec()),
    }
}

fn cell(value: ValueRef<'_>, hosted: bool) -> Result<Cell, Error> {
    Ok(match value {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(_) if hosted => return Err(Error::Shape),
        ValueRef::Integer(value) => Cell::Integer(value),
        ValueRef::Text(value) => {
            check_cell(value.len())?;
            Cell::Text(
                std::str::from_utf8(value)
                    .map_err(|_| Error::Shape)?
                    .to_owned(),
            )
        }
        ValueRef::Blob(value) => {
            check_cell(value.len())?;
            Cell::Blob(value.to_vec())
        }
        ValueRef::Real(_) => return Err(Error::Shape),
    })
}

fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn json_bounded(value: ValueRef<'_>, max_bytes: usize) -> serde_json::Value {
    match value {
        ValueRef::Null => serde_json::Value::Null,
        ValueRef::Integer(value) => value.into(),
        ValueRef::Real(value) => {
            serde_json::Number::from_f64(value).map_or(serde_json::Value::Null, Into::into)
        }
        ValueRef::Text(value) => {
            let slice = if value.len() > max_bytes {
                &value[..max_bytes]
            } else {
                value
            };
            String::from_utf8_lossy(slice).into_owned().into()
        }
        ValueRef::Blob(value) => serde_json::json!({ "blob_bytes": value.len() }),
    }
}

fn native_error(error: rusqlite::Error) -> Error {
    if error.sqlite_error_code() == Some(rusqlite::ErrorCode::DiskFull) {
        Error::StorageFull
    } else {
        Error::Unavailable
    }
}
