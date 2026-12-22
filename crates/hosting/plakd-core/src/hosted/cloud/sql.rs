//! Synchronous SQLite transactions within one hosted object.

mod admission;
#[cfg(not(target_arch = "wasm32"))]
mod native;

pub use admission::{
    Admission, SchemaStep, admit_in, has_schema, older_revision_refusal, refuse_older,
};
#[cfg(not(target_arch = "wasm32"))]
pub use native::{NativeDatabase, NativeTransaction};

/// Longest statement any adapter sends to the engine.
pub const STATEMENT_LIMIT: usize = 100_000;

/// A typed, redacted SQL failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    /// The statement, binding count, or encoded row exceeds the DO budget.
    Limit,
    /// A statement or a returned row did not have the expected shape.
    Shape,
    /// SQLite could not commit because its storage is full.
    StorageFull,
    /// The engine did not acknowledge the operation.
    Unavailable,
    /// This store or schema revision cannot be opened.
    Admission,
    /// The stored schema is newer than this build can read.
    NewerRevision {
        /// Revision found in the admission row.
        stored: u64,
        /// Highest revision supported by this build.
        readable: u64,
    },
    /// The stored schema is older than the oldest revision this build reads.
    OlderRevision {
        /// Revision found in the admission row.
        stored: u64,
        /// Oldest revision this build reads.
        supported: u64,
    },
    /// The instance no longer owns this database.
    Fenced,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OlderRevision { stored, supported } => write!(
                f,
                "hosted SQLite: storage at revision {stored} is older than revision \
                 {supported}, the oldest this build reads"
            ),
            _ => write!(f, "hosted SQLite: {self:?}"),
        }
    }
}

impl std::error::Error for Error {}

/// A bound value. Full-range unsigned integers use ordered big-endian BLOBs;
/// signed integers use SQLite INTEGER, never a JavaScript Number bind.
#[derive(Clone, Copy, Debug)]
pub enum Bind<'a> {
    /// SQL NULL.
    Null,
    /// Signed SQLite integer.
    I64(i64),
    /// Ordered eight-byte unsigned integer.
    U64(u64),
    /// UTF-8 text.
    Text(&'a str),
    /// Binary data.
    Blob(&'a [u8]),
}

impl Bind<'_> {
    const fn bytes(self) -> usize {
        match self {
            Self::Null => 1,
            Self::I64(_) | Self::U64(_) => 8,
            Self::Text(text) => text.len(),
            Self::Blob(bytes) => bytes.len(),
        }
    }
}

/// A decoded positional SQL value for use by database adapters.
#[derive(Clone)]
pub enum Cell {
    /// SQL NULL.
    Null,
    #[cfg(not(target_arch = "wasm32"))]
    /// A native SQLite INTEGER.
    Integer(i64),
    /// UTF-8 text.
    Text(String),
    /// Binary data.
    Blob(Vec<u8>),
}

/// A positional row with owned values.
#[derive(Clone)]
pub struct Row(Vec<Cell>);

impl Row {
    /// Builds a row from values validated by the database adapter.
    pub fn new(cells: Vec<Cell>) -> Self {
        Self(cells)
    }

    /// Whether a column holds SQL NULL.
    pub fn is_null(&self, index: usize) -> Result<bool, Error> {
        self.0
            .get(index)
            .map(|cell| matches!(cell, Cell::Null))
            .ok_or(Error::Shape)
    }

    /// Reads a TEXT column.
    pub fn text(&self, index: usize) -> Result<&str, Error> {
        match self.0.get(index) {
            Some(Cell::Text(text)) => Ok(text),
            _ => Err(Error::Shape),
        }
    }

    /// Reads an INTEGER projected through [`sql_i64!`](crate::sql_i64).
    pub fn i64(&self, index: usize) -> Result<i64, Error> {
        match self.0.get(index) {
            #[cfg(not(target_arch = "wasm32"))]
            Some(Cell::Integer(value)) => Ok(*value),
            Some(Cell::Text(value)) => value.parse().map_err(|_| Error::Shape),
            _ => Err(Error::Shape),
        }
    }

    /// Reads an unsigned integer written with [`Bind::U64`].
    pub fn u64(&self, index: usize) -> Result<u64, Error> {
        self.blob(index)?
            .try_into()
            .map(u64::from_be_bytes)
            .map_err(|_| Error::Shape)
    }

    /// Reads a BLOB column.
    pub fn blob(&self, index: usize) -> Result<&[u8], Error> {
        match self.0.get(index) {
            Some(Cell::Blob(bytes)) => Ok(bytes),
            _ => Err(Error::Shape),
        }
    }
}

/// Projects a trusted INTEGER SQL expression as exact signed decimal text.
/// The storage-class check prevents coercing malformed data to zero.
#[macro_export]
macro_rules! sql_i64 {
    ($column:literal) => {
        concat!(
            "CASE typeof(",
            $column,
            ") WHEN 'integer' THEN CAST(",
            $column,
            " AS TEXT) WHEN 'null' THEN NULL ELSE 0.5 END"
        )
    };
}

pub use sql_i64;

/// The result of one dynamic read-only query: its column names and up to the
/// requested number of rows as JSON values, or the engine's refusal.
#[derive(Clone, Debug, PartialEq, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum QueryOutcome {
    /// The statement ran.
    Rows {
        /// Result column names, in order.
        columns: Vec<String>,
        /// Rows, each with one JSON value per column. A BLOB is
        /// `{"blob_bytes": n}`.
        rows: Vec<Vec<serde_json::Value>>,
    },
    /// The engine refused or failed the statement.
    Failed {
        /// The engine's message, which names no stored data.
        message: String,
    },
}

/// Operations available inside a synchronous transaction. Statements are
/// trusted single statements, with numbered bindings and no transaction SQL.
/// Do not use embedded semicolons or question marks outside numbered binds.
pub trait Sql {
    /// Runs one statement, returning SQLite's immediate affected-row count.
    fn run(&self, statement: &str, binds: &[Bind<'_>]) -> Result<usize, Error>;

    /// Runs one statement that a caller already proved read-only, without
    /// bindings, and returns at most `max_rows` rows with dynamic types.
    /// Run it only in a transaction that rolls back.
    fn query(&self, statement: &str, max_rows: usize) -> Result<QueryOutcome, Error>;

    /// Visits rows from one statement (including RETURNING) in order.
    /// The visitor must not reenter SQL while the cursor is open.
    fn visit(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        visit: impl FnMut(&Row) -> Result<(), Error>,
    ) -> Result<(), Error>;

    /// Reads zero or one row. More than one row is a shape error.
    fn optional<T>(
        &self,
        statement: &str,
        binds: &[Bind<'_>],
        decode: impl FnOnce(&Row) -> Result<T, Error>,
    ) -> Result<Option<T>, Error> {
        let mut decode = Some(decode);
        let mut found = None;
        self.visit(statement, binds, |row| {
            found = Some(decode.take().ok_or(Error::Shape)?(row)?);
            Ok(())
        })?;
        Ok(found)
    }
}

/// The authority for transactions on one local database.
pub trait Database {
    /// Adapter transaction; cannot outlive the calling closure.
    type Tx<'a>: Sql
    where
        Self: 'a;

    /// Runs a synchronous operation. Returning an error rolls back everything
    /// it wrote; a successful value is returned only after acknowledgement.
    fn transaction<T, E: From<Error>>(
        &self,
        operation: impl FnOnce(&Self::Tx<'_>) -> Result<T, E>,
    ) -> Result<T, E>;
}

const CELL_LIMIT: usize = 2_000_000;
const ROW_BUDGET: usize = CELL_LIMIT - 1024;

/// Checks a port statement and prepares exact signed integer bindings.
pub fn prepare(statement: &str, binds: &[Bind<'_>]) -> Result<String, Error> {
    let body = statement.trim().trim_end_matches(';');
    if body.contains(';') || body.starts_with("--") || body.starts_with("/*") {
        return Err(Error::Shape);
    }
    let first = statement
        .trim_start()
        .split(|ch: char| !ch.is_ascii_alphabetic())
        .next();
    if first.is_some_and(|first| {
        ["BEGIN", "END", "COMMIT", "ROLLBACK", "SAVEPOINT", "RELEASE"]
            .iter()
            .any(|word| first.eq_ignore_ascii_case(word))
    }) {
        return Err(Error::Shape);
    }
    if statement.len() > STATEMENT_LIMIT
        || binds.len() > 100
        || binds
            .iter()
            .fold(0usize, |bytes, bind| bytes.saturating_add(bind.bytes()))
            > ROW_BUDGET
    {
        return Err(Error::Limit);
    }
    if !statement.contains('?') {
        return Ok(statement.to_owned());
    }
    // Bound statements use numbered parameters and no '?' in SQL literals.
    let mut parts = statement.split('?');
    let mut exact = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let length = part.bytes().take_while(u8::is_ascii_digit).count();
        let (number, suffix) = part.split_at(length);
        let index = number
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .ok_or(Error::Shape)?;
        if matches!(binds.get(index).ok_or(Error::Shape)?, Bind::I64(_)) {
            exact.push_str("CAST(?");
            exact.push_str(number);
            exact.push_str(" AS INTEGER)");
        } else {
            exact.push('?');
            exact.push_str(number);
        }
        exact.push_str(suffix);
    }
    if exact.len() > STATEMENT_LIMIT {
        return Err(Error::Limit);
    }
    Ok(exact)
}

/// Checks the byte length of a returned text or binary value.
pub fn check_cell(bytes: usize) -> Result<(), Error> {
    if bytes > CELL_LIMIT {
        Err(Error::Limit)
    } else {
        Ok(())
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{Admission, Bind, Database, Error, NativeDatabase, SchemaStep, Sql, admit_in};

    /// Admission in a transaction of its own.
    fn admit<D: Database, E: From<Error>>(
        database: &D,
        app: &str,
        write_revision: u64,
        max_readable_revision: u64,
        schema: impl FnMut(&D::Tx<'_>, SchemaStep) -> Result<(), E>,
    ) -> Result<Admission, E> {
        database.transaction(|tx| admit_in(tx, app, write_revision, max_readable_revision, schema))
    }

    #[test]
    fn a_compatible_writer_preserves_a_newer_schema_revision() {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let first = admit::<_, Error>(&db, "test", 1, 2, |_, _| Ok(())).unwrap();
        let upgraded = admit::<_, Error>(&db, "test", 2, 2, |_, _| Ok(())).unwrap();
        assert_eq!(
            admit::<_, Error>(&db, "test", 1, 1, |_, _| panic!("unreadable catalog")),
            Err(Error::NewerRevision {
                stored: 2,
                readable: 1
            })
        );
        let compatible = admit::<_, Error>(&db, "test", 1, 2, |_, step| {
            assert_eq!(step, SchemaStep::Validate(2));
            Ok(())
        })
        .unwrap();
        assert_eq!(compatible.generation(), 3);
        assert_eq!(compatible.schema_revision(), 2);
        assert_eq!(db.transaction(|tx| compatible.require_current(tx)), Ok(()));
        assert_eq!(
            db.transaction(|tx| first.require_current(tx)),
            Err(Error::Fenced)
        );
        assert_eq!(
            db.transaction(|tx| upgraded.require_current(tx)),
            Err(Error::Fenced)
        );
        assert_eq!(
            db.transaction(|tx| tx.optional(
                "SELECT schema_revision FROM cloud_admission",
                &[],
                |row| row.u64(0)
            )),
            Ok(Some(2))
        );
    }

    fn stored(db: &NativeDatabase) -> Option<(String, u64, u64)> {
        db.transaction(|tx| {
            tx.optional(
                "SELECT app,schema_revision,generation FROM cloud_admission",
                &[],
                |row| Ok((row.text(0)?.to_owned(), row.u64(1)?, row.u64(2)?)),
            )
        })
        .unwrap()
    }

    #[test]
    fn admission_refuses_unwritable_and_newer_revisions_without_writing() {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        for (written, readable) in [(0, 1), (2, 1)] {
            assert_eq!(
                admit::<_, Error>(&db, "test", written, readable, |_, _| panic!("no schema")),
                Err(Error::Admission)
            );
        }
        assert_eq!(
            db.transaction(|tx| tx.optional(
                "SELECT name FROM sqlite_schema WHERE name='cloud_admission'",
                &[],
                |_| Ok(())
            )),
            Ok(None)
        );

        let mut created = Vec::new();
        admit::<_, Error>(&db, "test", 1, 1, |tx, step| {
            created.push(step);
            if step == SchemaStep::Create(1) {
                tx.run("CREATE TABLE object(value TEXT)", &[])?;
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(created, [SchemaStep::Create(1), SchemaStep::Validate(1)]);
        admit::<_, Error>(&db, "test", 2, 3, |_, _| Ok(())).unwrap();
        assert_eq!(stored(&db), Some(("test".to_owned(), 2, 2)));

        assert_eq!(
            admit::<_, Error>(&db, "test", 1, 1, |_, _| panic!("newer store")),
            Err(Error::NewerRevision {
                stored: 2,
                readable: 1
            })
        );
        assert_eq!(stored(&db), Some(("test".to_owned(), 2, 2)));
        assert_eq!(
            admit::<_, Error>(&db, "other", 2, 2, |_, _| panic!("foreign store")),
            Err(Error::Admission)
        );

        let mut steps = Vec::new();
        let kept = admit::<_, Error>(&db, "test", 1, 2, |_, step| {
            steps.push(step);
            Ok(())
        })
        .unwrap();
        assert_eq!(steps, [SchemaStep::Validate(2)]);
        assert_eq!((kept.schema_revision(), kept.generation()), (2, 3));
        assert_eq!(stored(&db), Some(("test".to_owned(), 2, 3)));
    }

    #[test]
    fn scoped_admission_migrates_in_order_and_rolls_back_with_its_caller() {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let first = admit::<_, Error>(&db, "test", 1, 1, |_, _| Ok(())).unwrap();
        for refuse in [true, false] {
            let mut visited = Vec::new();
            let result = db.transaction(|tx| {
                let next = admit_in(tx, "test", 3, 4, |tx, step| {
                    visited.push(step);
                    match step {
                        SchemaStep::MigrateTo(2) => {
                            tx.run("CREATE TABLE migrated(value TEXT)", &[])?;
                        }
                        SchemaStep::MigrateTo(3) => {
                            tx.run("INSERT INTO migrated VALUES('three')", &[])?;
                        }
                        _ => {}
                    }
                    Ok::<(), Error>(())
                })?;
                next.require_current(tx)?;
                tx.run("INSERT INTO migrated VALUES('caller')", &[])?;
                if refuse {
                    Err(Error::Unavailable)
                } else {
                    Ok(next)
                }
            });
            assert_eq!(
                visited,
                [
                    SchemaStep::Validate(1),
                    SchemaStep::MigrateTo(2),
                    SchemaStep::MigrateTo(3),
                    SchemaStep::Validate(3),
                ]
            );
            if refuse {
                assert_eq!(result, Err(Error::Unavailable));
                db.transaction(|tx| {
                    first.require_current(tx)?;
                    assert_eq!(
                        tx.optional(
                            "SELECT name FROM sqlite_schema WHERE name='migrated'",
                            &[],
                            |row| Ok(row.text(0)?.to_owned()),
                        )?,
                        None
                    );
                    Ok::<(), Error>(())
                })
                .unwrap();
            } else {
                let next = result.unwrap();
                assert_eq!(next.generation(), 2);
                assert_eq!(next.schema_revision(), 3);
            }
        }
    }

    #[test]
    fn admits_exact_integers_and_fences_old_transactions() {
        let db = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        let first = admit::<_, Error>(&db, "test", 1, 1, |tx, step| {
            if step == SchemaStep::Create(1) {
                tx.run("CREATE TABLE entries(n INTEGER, u BLOB)", &[])?;
            } else {
                assert_eq!(step, SchemaStep::Validate(1));
            }
            Ok(())
        })
        .unwrap();
        let second = admit::<_, Error>(&db, "test", 1, 1, |_, step| {
            assert_eq!(step, SchemaStep::Validate(1));
            Ok(())
        })
        .unwrap();
        assert_eq!(first.generation(), 1);
        assert_eq!(second.generation(), 2);
        assert_eq!(
            db.transaction(|tx| first.require_current(tx)),
            Err(Error::Fenced)
        );
        let signed = -9_007_199_254_740_993;
        let refused = db.transaction(|tx| {
            second.require_current(tx)?;
            assert_eq!(
                tx.run(
                    "INSERT INTO entries VALUES(?1,?2)",
                    &[Bind::I64(signed), Bind::U64(u64::MAX)]
                )?,
                1
            );
            assert_eq!(
                tx.optional(
                    concat!("SELECT ", sql_i64!("n"), ", u FROM entries"),
                    &[],
                    |row| Ok((row.i64(0)?, row.u64(1)?))
                )?,
                Some((signed, u64::MAX))
            );
            Err::<(), _>(Error::Admission)
        });
        assert_eq!(refused, Err(Error::Admission));
        assert_eq!(
            db.transaction(|tx| tx.optional("SELECT u FROM entries", &[], |row| row.u64(0)))
                .unwrap(),
            None
        );
    }

    #[test]
    fn open_hosted_file_enables_wal_pragmas_and_hosted_integer_refusal() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("hosted.sqlite3");

        // Relative paths, URIs, empty paths, and parent-dir segments are refused.
        for bad in [
            "",
            ":memory:",
            "relative.sqlite3",
            "file:x?mode=memory",
            "file:x?nolock=1",
        ] {
            assert_eq!(
                NativeDatabase::open_hosted_file(std::path::Path::new(bad)).err(),
                Some(Error::Unavailable),
                "{bad:?}"
            );
        }
        assert_eq!(
            NativeDatabase::open_hosted_file(&root.join("..").join("hosted.sqlite3")).err(),
            Some(Error::Unavailable)
        );

        let db = NativeDatabase::open_hosted_file(&path).unwrap();

        // File and lock are created 0600, and a second open is refused by the advisory lock.
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        assert_eq!(
            NativeDatabase::open_hosted_file(&path).err(),
            Some(Error::Unavailable)
        );

        let (journal_mode, foreign_keys, busy_timeout, synchronous) = db
            .transaction(|tx| {
                let journal_mode = tx
                    .optional("PRAGMA journal_mode", &[], |row| {
                        Ok(row.text(0)?.to_owned())
                    })?
                    .unwrap();
                // Hosted mode refuses raw INTEGER cells, so check numeric pragmas via query().
                let pragma_i64 = |name: &str| -> Result<i64, Error> {
                    match tx.query(&format!("PRAGMA {name}"), 1)? {
                        super::QueryOutcome::Rows { rows, .. } => Ok(rows[0][0].as_i64().unwrap()),
                        super::QueryOutcome::Failed { .. } => Err(Error::Shape),
                    }
                };
                Ok::<_, Error>((
                    journal_mode,
                    pragma_i64("foreign_keys")?,
                    pragma_i64("busy_timeout")?,
                    pragma_i64("synchronous")?,
                ))
            })
            .unwrap();
        assert!(journal_mode.eq_ignore_ascii_case("wal"));
        assert_eq!(foreign_keys, 1);
        assert_eq!(busy_timeout, 5000);
        assert_eq!(synchronous, 2);

        let signed = -9_007_199_254_740_993;
        db.transaction(|tx| {
            tx.run("CREATE TABLE items(n INTEGER NOT NULL)", &[])?;
            tx.run("INSERT INTO items VALUES(?1)", &[Bind::I64(signed)])?;
            // Raw INTEGER reads are refused just like in Cloudflare Durable Objects.
            assert_eq!(
                tx.optional("SELECT n FROM items", &[], |row| row.i64(0)),
                Err(Error::Shape)
            );
            assert_eq!(
                tx.optional(
                    concat!("SELECT ", sql_i64!("n"), " FROM items"),
                    &[],
                    |row| { row.i64(0) }
                )?,
                Some(signed)
            );
            Ok::<(), Error>(())
        })
        .unwrap();
        drop(db);

        // Symlink leaf, symlink ancestor, hardlink, and permissive file modes are refused.
        let link = root.join("link.sqlite3");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert_eq!(
            NativeDatabase::open_hosted_file(&link).err(),
            Some(Error::Unavailable)
        );
        let dir_link = root.join("dirlink");
        std::os::unix::fs::symlink(&root, &dir_link).unwrap();
        assert_eq!(
            NativeDatabase::open_hosted_file(&dir_link.join("hosted.sqlite3")).err(),
            Some(Error::Unavailable)
        );
        let hard = root.join("hard.sqlite3");
        std::fs::hard_link(&path, &hard).unwrap();
        assert_eq!(
            NativeDatabase::open_hosted_file(&path).err(),
            Some(Error::Unavailable)
        );
        std::fs::remove_file(&hard).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            NativeDatabase::open_hosted_file(&path).err(),
            Some(Error::Unavailable)
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(NativeDatabase::open_hosted_file(&path).is_ok());
    }

    #[test]
    fn checkpoint_truncate_flushes_wal_and_refuses_busy_reentrant_or_non_wal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("checkpoint.sqlite3");
        let db = NativeDatabase::open_hosted_file(&path).unwrap();
        db.transaction(|tx| {
            tx.run("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL)", &[])?;
            tx.run(
                "INSERT INTO kv VALUES(?1, ?2)",
                &[Bind::Text("a"), Bind::Text("alpha")],
            )?;
            Ok::<(), Error>(())
        })
        .unwrap();

        // Reentrant checkpoint inside an active transaction is refused without deadlocking.
        assert_eq!(
            db.transaction(|_| db.checkpoint_truncate()),
            Err(Error::Unavailable)
        );

        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        assert!(wal.exists());
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        // An open read transaction on a second connection prevents WAL truncation.
        let reader = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.execute_batch("BEGIN DEFERRED").unwrap();
        let _: i64 = reader
            .query_row("SELECT COUNT(*) FROM kv", [], |row| row.get(0))
            .unwrap();
        assert_eq!(db.checkpoint_truncate(), Err(Error::Unavailable));
        drop(reader);

        db.checkpoint_truncate().unwrap();
        assert_eq!(std::fs::metadata(&wal).map_or(0, |meta| meta.len()), 0);
        drop(db);

        let reopened = NativeDatabase::open_hosted_file(&path).unwrap();
        let value = reopened
            .transaction(|tx| {
                tx.optional("SELECT v FROM kv WHERE k = ?1", &[Bind::Text("a")], |row| {
                    Ok(row.text(0)?.to_owned())
                })
            })
            .unwrap();
        assert_eq!(value.as_deref(), Some("alpha"));

        // Non-WAL databases return (0, -1, -1) from wal_checkpoint and must be refused.
        let mem = NativeDatabase::new(rusqlite::Connection::open_in_memory().unwrap());
        assert_eq!(mem.checkpoint_truncate(), Err(Error::Unavailable));
        let rollback_path = root.join("rollback.sqlite3");
        let rollback_conn = rusqlite::Connection::open(&rollback_path).unwrap();
        rollback_conn
            .execute_batch("PRAGMA journal_mode = DELETE; CREATE TABLE t(x INTEGER);")
            .unwrap();
        let rollback_db = NativeDatabase::new(rollback_conn);
        assert_eq!(rollback_db.checkpoint_truncate(), Err(Error::Unavailable));
    }
}
