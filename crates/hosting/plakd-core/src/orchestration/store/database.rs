//! Exact product database admission for the tree port.

use std::path::{Path, PathBuf};

use crate::orchestration::tree::PersistedTree;
use rusqlite::{Connection, OpenFlags};

use crate::orchestration::store::admission::{AdmissionError, BUSY_TIMEOUT};
use crate::orchestration::store::rows::load_agent_tree;

use super::schema::SCHEMA;
#[cfg(test)]
use super::schema::SCHEMA_OBJECTS;
pub use super::schema::schema;

/// Current revision of the common product file.
pub const SCHEMA_VERSION: i64 = SCHEMA.version();

/// Why the tree database could not be admitted.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenErrorKind {
    /// The file belongs to a schema cohort this build does not read.
    UnsupportedPersistence,
    /// An in-generation revision requires a stopped-store upgrade.
    UpgradePending,
    /// The database was locked by another connection.
    Busy,
    /// It could not be opened exactly, for any other reason.
    Unavailable,
}

/// Exact read-only tree inspection result. Neither absence class proves that
/// an earlier child effect or external process did not run.
#[derive(Debug)]
pub enum TreeInspection {
    /// No tree database file exists at the selected home.
    StoreAbsent,
    /// The admitted tree database contains no tree with this identity.
    TreeAbsent,
    /// Exact persisted rows, without applying the in-memory reopen law.
    Tree(Box<PersistedTree>),
}

/// Redaction-safe admission failure.
#[derive(Debug)]
pub struct OpenError {
    kind: OpenErrorKind,
    message: String,
}

impl OpenError {
    /// An unavailable failure the caller already has as text.
    #[must_use]
    pub fn unavailable_text(message: impl Into<String>) -> Self {
        Self::unavailable(message)
    }

    pub(crate) fn unavailable(message: impl Into<String>) -> Self {
        Self {
            kind: OpenErrorKind::Unavailable,
            message: message.into(),
        }
    }

    /// Which admission law refused the file, so a caller can tell a
    /// retirable schema mismatch from an unreadable file.
    #[must_use]
    pub const fn kind(&self) -> OpenErrorKind {
        self.kind
    }

    /// The operator-facing sentence, already naming the file and the exact
    /// mismatch; it is the refusal the doctor prints verbatim.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for OpenError {}

impl From<AdmissionError> for OpenError {
    fn from(error: AdmissionError) -> Self {
        let (kind, message) = match error {
            AdmissionError::Unsupported(message) => {
                (OpenErrorKind::UnsupportedPersistence, message)
            }
            AdmissionError::Unavailable(message) => (OpenErrorKind::Unavailable, message),
            AdmissionError::UpgradePending(message) => (OpenErrorKind::UpgradePending, message),
            AdmissionError::Busy(message) => (OpenErrorKind::Busy, message),
        };
        Self { kind, message }
    }
}

/// One connection to the tree's database, held for the life of the runtime
/// that owns it.
pub struct SubagentsDatabase {
    pub(crate) connection: Connection,
}

impl SubagentsDatabase {
    pub(crate) fn inspect_tree_with_custody(
        database: &Path,
        tree_id: &str,
    ) -> Result<Option<(PersistedTree, crate::orchestration::tree::CustodyRecord)>, OpenError> {
        Self::inspect_rows(database, None, |tx| {
            let Some(tree) = load_agent_tree(tx, tree_id).map_err(OpenError::unavailable)? else {
                return Ok(None);
            };
            let custody = crate::orchestration::store::custody::read(tx, tree_id)
                .map_err(|error| OpenError::unavailable(error.detail))?
                .ok_or_else(|| OpenError::unavailable("move source tree has no custody floor"))?;
            Ok(Some((tree, custody)))
        })
    }

    /// Reads an existing tree on one read-only snapshot without opening a
    /// writer, creating directories, or applying the tree reopen law.
    pub(crate) fn inspect_tree(
        database: &Path,
        tree_id: &str,
    ) -> Result<TreeInspection, OpenError> {
        Self::inspect_rows(database, TreeInspection::StoreAbsent, |tx| {
            load_agent_tree(tx, tree_id)
                .map(|tree| {
                    tree.map_or(TreeInspection::TreeAbsent, |tree| {
                        TreeInspection::Tree(Box::new(tree))
                    })
                })
                .map_err(OpenError::unavailable)
        })
    }

    pub(crate) fn inspect_node_locators(
        database: &Path,
    ) -> Result<Vec<(String, String, Option<bool>)>, OpenError> {
        Self::inspect_rows(database, Vec::new(), |tx| {
            let mut rows = tx
                .prepare(
                    "SELECT n.tree_id,COALESCE(h.root_locator,c.locator),
                CASE WHEN n.parent_agent_id IS NOT NULL THEN n.status='closed' END
                FROM agent_nodes n JOIN node_session_heads h USING(tree_id,agent_id)
                LEFT JOIN child_conversations c ON c.id=h.child_id
                WHERE h.root_locator IS NOT NULL OR c.locator IS NOT NULL ORDER BY n.tree_id,n.agent_id",
                )
                .map_err(|_| OpenError::unavailable("could not inspect node bindings"))?;
            rows.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
                .map_err(|_| OpenError::unavailable("could not inspect node bindings"))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| OpenError::unavailable("could not inspect node bindings"))
        })
    }

    pub(crate) fn tree_ids_with_children_on(
        database: &Path,
        runner_id: &str,
    ) -> Result<Vec<String>, OpenError> {
        Self::inspect_rows(database, Vec::new(), |tx| {
            let unreadable =
                |_| OpenError::unavailable("could not inspect child runner placements");
            let mut statement = tx
                .prepare(
                    "SELECT DISTINCT tree_id FROM agent_nodes
                     WHERE parent_agent_id IS NOT NULL AND runner_id=?1 ORDER BY tree_id",
                )
                .map_err(unreadable)?;
            statement
                .query_map([runner_id], |row| row.get(0))
                .map_err(unreadable)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(unreadable)
        })
    }

    pub(crate) fn inspect_rows<T>(
        database: &Path,
        absent: T,
        read: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, OpenError>,
    ) -> Result<T, OpenError> {
        let parent = database
            .parent()
            .ok_or_else(|| OpenError::unavailable("tree store path has no parent"))?;
        let parent = match std::fs::canonicalize(parent) {
            Ok(parent) => parent,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(absent);
            }
            Err(_) => {
                return Err(OpenError::unavailable(
                    "tree store directory is unavailable",
                ));
            }
        };
        let path = parent.join(
            database
                .file_name()
                .ok_or_else(|| OpenError::unavailable("tree store file name is missing"))?,
        );
        let metadata = match path.symlink_metadata() {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(absent);
            }
            Err(_) => {
                return Err(OpenError::unavailable(
                    "tree store is unavailable for inspection",
                ));
            }
        };
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err(OpenError::unavailable(
                "tree store is not a regular file for inspection",
            ));
        }
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(|_| OpenError::unavailable("could not open tree store for inspection"))?;
        connection
            .busy_timeout(BUSY_TIMEOUT)
            .map_err(|_| OpenError::unavailable("could not configure tree inspection timeout"))?;
        connection
            .execute_batch("PRAGMA foreign_keys=ON;")
            .map_err(|_| OpenError::unavailable("could not configure tree inspection"))?;
        let tx = connection
            .unchecked_transaction()
            .map_err(|_| OpenError::unavailable("could not start tree inspection"))?;
        schema().require_current(&tx)?;
        read(&tx)
    }

    /// Opens `database`, creating and versioning it when it is new and
    /// refusing it when it belongs to any other cohort.
    pub fn open(database: &Path) -> Result<Self, OpenError> {
        let database = resolved_path(database)?;
        let connection = schema().open_writer(&database, |connection| {
            let _ = connection;
            #[cfg(feature = "test-support")]
            plakous::sessions::test_support::commit_trace::install(connection, "tree").map_err(
                |_| AdmissionError::Unavailable("could not install commit trace".into()),
            )?;
            Ok(())
        })?;
        Ok(Self { connection })
    }

    pub(crate) fn readmit(&self) -> Result<(), OpenError> {
        let snapshot = self
            .connection
            .unchecked_transaction()
            .map_err(|_| OpenError::unavailable("tree admission snapshot could not start"))?;
        schema().require_current(&snapshot).map_err(Into::into)
    }
}

/// The database path with its directory canonicalised, so a symlinked parent
/// cannot redirect the `NOFOLLOW` open.
fn resolved_path(database: &Path) -> Result<PathBuf, OpenError> {
    let parent = database
        .parent()
        .ok_or_else(|| OpenError::unavailable("tree store path has no parent"))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)
            .map_err(|_| OpenError::unavailable("could not create tree store directory"))?;
    }
    let parent = std::fs::canonicalize(parent)
        .map_err(|_| OpenError::unavailable("could not resolve tree store directory"))?;
    Ok(parent.join(
        database
            .file_name()
            .ok_or_else(|| OpenError::unavailable("tree store file name is missing"))?,
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests")]
mod tests;
