//! Per-actor SQLite file layout and lifecycle management:
//!
//! - `<state_dir>/home.sqlite3`
//! - `<state_dir>/trees/<tree_id>.sqlite3`
//! - `<state_dir>/lines/<line_id>/line.sqlite3`
//! - `<state_dir>/lines/<line_id>/session.sqlite3`

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use plakd_core::sql::{Error as SqlError, NativeDatabase};
use plakous::sessions::{AgentSessionsError, SessionBackend};
use rustix::fs::OFlags;

use crate::alarms::ActorTarget;
use crate::io_file::{ensure_private_dir, reject_unsafe_path};

/// Maximum byte length of a validated actor identifier (`tree_id` or `line_id`).
pub const MAX_ACTOR_ID_BYTES: usize = 128;

/// How long an erased store is remembered: well past any alarm that was on its
/// way when it was erased.
const ERASED_KEPT: Duration = Duration::from_secs(60);

/// Failure opening, listing, checkpointing, or forgetting actor storage.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    /// Actor ID failed strict filename validation.
    #[error("invalid actor id: {0}")]
    InvalidActorId(&'static str),
    /// Actor database is still actively held outside the store manager.
    #[error("actor store is still in use: {0}")]
    Busy(String),
    /// Underlying hosted SQLite database failure.
    #[error("hosted SQLite error: {0}")]
    Sql(#[from] SqlError),
    /// Underlying Plakous session backend failure.
    #[error("session backend error: {0}")]
    Session(#[from] AgentSessionsError),
    /// Filesystem or permission failure.
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Validates a `tree_id` or `line_id` before deriving filesystem paths.
///
/// Admits 1..=128 lowercase ASCII bytes starting with `[a-z0-9]` and
/// containing only `[a-z0-9_-]`. Lowercase-only prevents case-insensitive
/// filesystem collisions on macOS APFS/HFS+. Refuses `/`, `\`, `.`, `..`,
/// NUL, uppercase letters, and any whitespace or control characters.
pub fn validate_actor_id(id: &str) -> Result<(), StorageError> {
    if id.is_empty() || id.len() > MAX_ACTOR_ID_BYTES {
        return Err(StorageError::InvalidActorId(
            "actor id must be 1..=128 bytes",
        ));
    }
    let bytes = id.as_bytes();
    if !(bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit()) {
        return Err(StorageError::InvalidActorId(
            "actor id must start with a lowercase ASCII letter or digit",
        ));
    }
    if !bytes.iter().all(|byte| {
        byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'-' | b'_')
    }) {
        return Err(StorageError::InvalidActorId(
            "actor id may contain only lowercase ASCII letters, digits, '-' and '_'",
        ));
    }
    Ok(())
}

/// Inventory of persisted actor stores discovered on disk for boot alarm rebuild.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PersistedActors {
    /// Whether `<state_dir>/home.sqlite3` exists as a regular file.
    pub has_home: bool,
    /// Sorted list of persisted `tree_id`s.
    pub trees: Vec<String>,
    /// Sorted list of persisted `line_id`s.
    pub lines: Vec<String>,
}

#[derive(Default)]
struct OpenStores {
    home: Option<Arc<NativeDatabase>>,
    trees: BTreeMap<String, Arc<NativeDatabase>>,
    lines: BTreeMap<String, Arc<NativeDatabase>>,
    /// The database files erased lately, and when.
    erased: BTreeMap<PathBuf, Instant>,
}

/// Whether what happened at `at` still counts as lately.
fn lately(at: Instant) -> bool {
    at.elapsed() < ERASED_KEPT
}

impl OpenStores {
    fn note_erased(&mut self, db_path: PathBuf) {
        self.erased.retain(|_, at| lately(*at));
        self.erased.insert(db_path, Instant::now());
    }
}

/// What is left on disk of an actor's store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StoreFile {
    /// It is there, or it cannot be told.
    Present,
    /// This host erased it lately.
    Erased,
    /// It is gone, and this host did not erase it lately.
    Missing,
}

/// Manages per-actor SQLite files under a single host `state_dir`.
pub struct ActorStoreManager {
    state_dir: PathBuf,
    open: Mutex<OpenStores>,
}

impl ActorStoreManager {
    /// Initializes the store layout under `state_dir` (`0700` directories for
    /// `state_dir`, `trees/`, and `lines/`).
    pub fn new(state_dir: impl AsRef<Path>) -> Result<Self, StorageError> {
        let state_dir = state_dir.as_ref().to_path_buf();
        ensure_private_dir(&state_dir)?;
        ensure_private_dir(&state_dir.join("trees"))?;
        ensure_private_dir(&state_dir.join("lines"))?;
        Ok(Self {
            state_dir,
            open: Mutex::new(OpenStores::default()),
        })
    }

    /// Root state directory managed by this instance.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Path to `<state_dir>/home.sqlite3`.
    pub fn home_db_path(&self) -> PathBuf {
        self.state_dir.join("home.sqlite3")
    }

    /// Path to `<state_dir>/trees/<tree_id>.sqlite3`.
    pub fn tree_db_path(&self, tree_id: &str) -> Result<PathBuf, StorageError> {
        validate_actor_id(tree_id)?;
        Ok(self
            .state_dir
            .join("trees")
            .join(format!("{tree_id}.sqlite3")))
    }

    /// Path to `<state_dir>/lines/<line_id>`.
    pub fn line_dir_path(&self, line_id: &str) -> Result<PathBuf, StorageError> {
        validate_actor_id(line_id)?;
        Ok(self.state_dir.join("lines").join(line_id))
    }

    /// Path to `<state_dir>/lines/<line_id>/line.sqlite3`.
    pub fn line_db_path(&self, line_id: &str) -> Result<PathBuf, StorageError> {
        Ok(self.line_dir_path(line_id)?.join("line.sqlite3"))
    }

    /// Path to `<state_dir>/lines/<line_id>/session.sqlite3`.
    pub fn line_session_db_path(&self, line_id: &str) -> Result<PathBuf, StorageError> {
        Ok(self.line_dir_path(line_id)?.join("session.sqlite3"))
    }

    /// Looks for the database file of `target`, without opening it.
    pub(crate) fn store_file(&self, target: &ActorTarget) -> StoreFile {
        let path = match target {
            ActorTarget::Home => Ok(self.home_db_path()),
            ActorTarget::Tree(tree_id) => self.tree_db_path(tree_id),
            ActorTarget::Line(line_id) => self.line_db_path(line_id),
        };
        let Ok(path) = path else {
            return StoreFile::Present;
        };
        if !matches!(path.try_exists(), Ok(false)) {
            return StoreFile::Present;
        }
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if open.erased.get(&path).is_some_and(|at| lately(*at)) {
            StoreFile::Erased
        } else {
            StoreFile::Missing
        }
    }

    /// Opens (or returns the cached handle for) `<state_dir>/home.sqlite3`.
    pub fn open_home(&self) -> Result<Arc<NativeDatabase>, StorageError> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = &open.home {
            return Ok(Arc::clone(existing));
        }
        let db = Arc::new(NativeDatabase::open_hosted_file(&self.home_db_path())?);
        open.home = Some(Arc::clone(&db));
        Ok(db)
    }

    /// Opens (or returns the cached handle for) `<state_dir>/trees/<tree_id>.sqlite3`.
    pub fn open_tree(&self, tree_id: &str) -> Result<Arc<NativeDatabase>, StorageError> {
        let path = self.tree_db_path(tree_id)?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = open.trees.get(tree_id) {
            return Ok(Arc::clone(existing));
        }
        let db = Arc::new(NativeDatabase::open_hosted_file(&path)?);
        open.trees.insert(tree_id.to_owned(), Arc::clone(&db));
        Ok(db)
    }

    /// Opens (or returns the cached handle for) `<state_dir>/lines/<line_id>/line.sqlite3`.
    pub fn open_line_state(&self, line_id: &str) -> Result<Arc<NativeDatabase>, StorageError> {
        let dir = self.line_dir_path(line_id)?;
        let path = dir.join("line.sqlite3");
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = open.lines.get(line_id) {
            return Ok(Arc::clone(existing));
        }
        ensure_private_dir(&dir)?;
        let db = Arc::new(NativeDatabase::open_hosted_file(&path)?);
        open.lines.insert(line_id.to_owned(), Arc::clone(&db));
        Ok(db)
    }

    /// Opens `<state_dir>/lines/<line_id>/session.sqlite3` via
    /// [`SessionBackend::open_hosted_sqlite`].
    pub fn open_line_session(&self, line_id: &str) -> Result<SessionBackend, StorageError> {
        let dir = self.line_dir_path(line_id)?;
        let _open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        ensure_private_dir(&dir)?;
        Ok(SessionBackend::open_hosted_sqlite(
            dir.join("session.sqlite3"),
        )?)
    }

    /// Opens `<state_dir>/lines/<line_id>/session.sqlite3` with a trusted
    /// seed commitment via [`SessionBackend::open_seeded_hosted_sqlite`].
    pub fn open_seeded_line_session(
        &self,
        line_id: &str,
        recorded_seed: &str,
    ) -> Result<SessionBackend, StorageError> {
        let dir = self.line_dir_path(line_id)?;
        let _open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        ensure_private_dir(&dir)?;
        Ok(SessionBackend::open_seeded_hosted_sqlite(
            dir.join("session.sqlite3"),
            recorded_seed,
        )?)
    }

    /// Checkpoints and evicts one open tree store from the manager cache.
    ///
    /// Refuses with [`StorageError::Busy`] while an external caller still holds
    /// an [`Arc<NativeDatabase>`] clone so the store remains tracked for
    /// subsequent close/forget checks.
    pub fn close_tree(&self, tree_id: &str) -> Result<(), StorageError> {
        validate_actor_id(tree_id)?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = open.trees.get(tree_id) {
            if Arc::strong_count(db) > 1 {
                return Err(StorageError::Busy(format!("tree:{tree_id}")));
            }
            db.checkpoint_truncate()?;
            open.trees.remove(tree_id);
        }
        Ok(())
    }

    /// Checkpoints and evicts one open line state store from the manager cache.
    ///
    /// Refuses with [`StorageError::Busy`] while an external caller still holds
    /// an [`Arc<NativeDatabase>`] clone so the store remains tracked for
    /// subsequent close/forget checks.
    pub fn close_line(&self, line_id: &str) -> Result<(), StorageError> {
        validate_actor_id(line_id)?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = open.lines.get(line_id) {
            if Arc::strong_count(db) > 1 {
                return Err(StorageError::Busy(format!("line:{line_id}")));
            }
            db.checkpoint_truncate()?;
            open.lines.remove(line_id);
        }
        Ok(())
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` on every currently open actor
    /// database without evicting cached handles (used before online backups).
    pub fn checkpoint_all(&self) -> Result<(), StorageError> {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let mut first_error = None;
        if let Some(home) = &open.home
            && let Err(error) = home.checkpoint_truncate()
            && first_error.is_none()
        {
            first_error = Some(error);
        }
        for db in open.trees.values() {
            if let Err(error) = db.checkpoint_truncate()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        for db in open.lines.values() {
            if let Err(error) = db.checkpoint_truncate()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        drop(open);
        match first_error {
            Some(error) => Err(StorageError::Sql(error)),
            None => Ok(()),
        }
    }

    /// Runs `PRAGMA wal_checkpoint(TRUNCATE)` on every open actor database and
    /// releases all unreferenced cached handles for a clean drain/shutdown.
    ///
    /// Any handle still held externally remains tracked in the manager and
    /// causes [`StorageError::Busy`] to be returned after checkpointing all
    /// open stores.
    pub fn checkpoint_all_and_close(&self) -> Result<(), StorageError> {
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let mut first_error = None;
        let mut busy = Vec::new();

        if let Some(home) = &open.home {
            if let Err(error) = home.checkpoint_truncate()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
            if Arc::strong_count(home) > 1 {
                busy.push("home".to_owned());
            } else {
                open.home = None;
            }
        }

        let mut close_trees = Vec::new();
        for (tree_id, db) in &open.trees {
            if let Err(error) = db.checkpoint_truncate()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
            if Arc::strong_count(db) > 1 {
                busy.push(format!("tree:{tree_id}"));
            } else {
                close_trees.push(tree_id.clone());
            }
        }
        for tree_id in close_trees {
            open.trees.remove(&tree_id);
        }

        let mut close_lines = Vec::new();
        for (line_id, db) in &open.lines {
            if let Err(error) = db.checkpoint_truncate()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
            if Arc::strong_count(db) > 1 {
                busy.push(format!("line:{line_id}"));
            } else {
                close_lines.push(line_id.clone());
            }
        }
        for line_id in close_lines {
            open.lines.remove(&line_id);
        }
        drop(open);

        if let Some(error) = first_error {
            return Err(StorageError::Sql(error));
        }
        if !busy.is_empty() {
            return Err(StorageError::Busy(busy.join(", ")));
        }
        Ok(())
    }

    /// Safely deletes a persisted tree SQLite file plus its WAL, SHM, and lock
    /// sidecars. Refuses symlinks and refuses if the tree handle or its
    /// `<db>.lock` file is still held.
    pub fn forget_tree(&self, tree_id: &str) -> Result<(), StorageError> {
        let db_path = self.tree_db_path(tree_id)?;
        reject_unsafe_path(&db_path)?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = open.get_tree_ref(tree_id)
            && Arc::strong_count(db) > 1
        {
            return Err(StorageError::Busy(format!("tree:{tree_id}")));
        }
        drop(open.trees.remove(tree_id));
        let _lock = acquire_forget_lock(&db_path, &format!("tree:{tree_id}"))?;
        remove_sqlite_family(&db_path)?;
        open.note_erased(db_path);
        Ok(())
    }

    /// Safely deletes a persisted line directory (`line.sqlite3`,
    /// `session.sqlite3`, their WAL/SHM/lock sidecars, and the directory).
    /// Refuses symlinks and refuses if either `line.sqlite3` or
    /// `session.sqlite3` is still open or locked.
    pub fn forget_line(&self, line_id: &str) -> Result<(), StorageError> {
        let dir = self.line_dir_path(line_id)?;
        reject_unsafe_path(&dir)?;
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(db) = open.lines.get(line_id)
            && Arc::strong_count(db) > 1
        {
            return Err(StorageError::Busy(format!("line:{line_id}")));
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(StorageError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to forget symlinked line directory",
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(StorageError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "line entry is not a directory",
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                open.lines.remove(line_id);
                return Ok(());
            }
            Err(error) => return Err(StorageError::Io(error)),
        }
        let line_db = dir.join("line.sqlite3");
        let session_db = dir.join("session.sqlite3");

        // Acquire the session lock first so a live SessionBackend returns Busy
        // before we evict or unlink any file in the line directory.
        let _session_lock = acquire_forget_lock(&session_db, &format!("line:{line_id}:session"))?;
        drop(open.lines.remove(line_id));
        let _line_lock = acquire_forget_lock(&line_db, &format!("line:{line_id}"))?;

        remove_sqlite_family(&line_db)?;
        remove_sqlite_family(&session_db)?;
        open.note_erased(line_db);
        match fs::remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(StorageError::Io(error)),
        }
    }

    /// Scans `state_dir` for persisted Home, Tree, and Line stores (ignoring
    /// symlinks and malformed entries) so boot can rebuild scheduled alarms.
    pub fn list_persisted_actors(&self) -> Result<PersistedActors, StorageError> {
        let has_home = match fs::symlink_metadata(self.home_db_path()) {
            Ok(meta) => meta.is_file() && !meta.file_type().is_symlink(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(StorageError::Io(error)),
        };

        let mut trees = Vec::new();
        let trees_dir = self.state_dir.join("trees");
        if trees_dir.exists() {
            for entry in fs::read_dir(&trees_dir)? {
                let entry = entry?;
                let meta = fs::symlink_metadata(entry.path())?;
                if meta.file_type().is_symlink() || !meta.is_file() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Some(stem) = name.strip_suffix(".sqlite3") else {
                    continue;
                };
                if validate_actor_id(stem).is_ok() {
                    trees.push(stem.to_owned());
                }
            }
        }
        trees.sort();

        let mut lines = Vec::new();
        let lines_dir = self.state_dir.join("lines");
        if lines_dir.exists() {
            for entry in fs::read_dir(&lines_dir)? {
                let entry = entry?;
                let path = entry.path();
                let meta = fs::symlink_metadata(&path)?;
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                if validate_actor_id(&name).is_err() {
                    continue;
                }
                let has_state = is_regular_non_symlink(&path.join("line.sqlite3"))?;
                let has_session = is_regular_non_symlink(&path.join("session.sqlite3"))?;
                if has_state || has_session {
                    lines.push(name);
                }
            }
        }
        lines.sort();

        Ok(PersistedActors {
            has_home,
            trees,
            lines,
        })
    }
}

impl OpenStores {
    fn get_tree_ref(&self, tree_id: &str) -> Option<&Arc<NativeDatabase>> {
        self.trees.get(tree_id)
    }
}

fn is_regular_non_symlink(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file() && !meta.file_type().is_symlink()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn sidecar_path(base: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(base.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

struct ForgetLock(File);

impl Drop for ForgetLock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn acquire_forget_lock(db_path: &Path, label: &str) -> Result<Option<ForgetLock>, StorageError> {
    let lock_path = sidecar_path(db_path, ".lock");
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed())
        .open(&lock_path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StorageError::Io(error)),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err(StorageError::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected regular single-link SQLite lock file",
        )));
    }
    match file.try_lock() {
        Ok(()) => Ok(Some(ForgetLock(file))),
        Err(TryLockError::WouldBlock) => Err(StorageError::Busy(label.to_owned())),
        Err(TryLockError::Error(error)) => Err(StorageError::Io(error)),
    }
}

fn remove_sqlite_family(db_path: &Path) -> io::Result<()> {
    // Unlink WAL, SHM, and main database before removing the `.lock` sidecar.
    for path in [
        sidecar_path(db_path, "-wal"),
        sidecar_path(db_path, "-shm"),
        db_path.to_path_buf(),
        sidecar_path(db_path, ".lock"),
    ] {
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "refusing to remove symlinked SQLite file",
                ));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected regular SQLite file",
                ));
            }
            Ok(_) => fs::remove_file(&path)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use plakd_core::sql::{Bind, Database as _, Sql as _};

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, canonical)
    }

    #[test]
    fn validates_actor_ids_strictly() {
        for valid in [
            "home",
            "t1",
            "550e8400-e29b-41d4-a716-446655440000",
            "line_01-abc",
        ] {
            assert!(validate_actor_id(valid).is_ok(), "{valid}");
        }
        for invalid in [
            "",
            ".",
            "..",
            "Line-Upper",
            "ABC",
            "-leading-dash",
            "_leading_underscore",
            "a/b",
            "a\\b",
            "../escape",
            "tree.sqlite3",
            "has space",
            "has\0nul",
            &"a".repeat(MAX_ACTOR_ID_BYTES + 1),
        ] {
            assert!(
                matches!(
                    validate_actor_id(invalid),
                    Err(StorageError::InvalidActorId(_))
                ),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn opens_lists_checkpoints_and_forgets_actors() {
        let (_guard, dir) = private_tempdir();
        let manager = ActorStoreManager::new(dir.join("state")).unwrap();

        let home = manager.open_home().unwrap();
        home.transaction::<_, SqlError>(|tx| {
            tx.run("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL)", &[])?;
            tx.run(
                "INSERT INTO kv(k, v) VALUES(?1, ?2)",
                &[Bind::Text("a"), Bind::Text("b")],
            )?;
            Ok(())
        })
        .unwrap();

        let tree = manager.open_tree("tree-1").unwrap();
        tree.transaction::<_, SqlError>(|tx| {
            tx.run("CREATE TABLE t(id TEXT PRIMARY KEY)", &[])?;
            tx.run("INSERT INTO t(id) VALUES(?1)", &[Bind::Text("row-1")])?;
            Ok(())
        })
        .unwrap();

        let line = manager.open_line_state("line-1").unwrap();
        line.transaction::<_, SqlError>(|tx| {
            tx.run("CREATE TABLE l(id TEXT PRIMARY KEY)", &[])?;
            Ok(())
        })
        .unwrap();

        let session = manager.open_line_session("line-1").unwrap();
        drop(session);

        // Seeded session store opens cleanly with a valid hex seed commitment.
        let seed_digest = "0".repeat(64);
        let seeded = manager
            .open_seeded_line_session("line-2", &seed_digest)
            .unwrap();
        drop(seeded);

        let listed = manager.list_persisted_actors().unwrap();
        assert_eq!(
            listed,
            PersistedActors {
                has_home: true,
                trees: vec!["tree-1".to_owned()],
                lines: vec!["line-1".to_owned(), "line-2".to_owned()],
            }
        );

        // Cannot close or forget while caller still holds an Arc.
        assert!(matches!(
            manager.close_tree("tree-1"),
            Err(StorageError::Busy(_))
        ));
        assert!(matches!(
            manager.close_line("line-1"),
            Err(StorageError::Busy(_))
        ));
        assert!(matches!(
            manager.checkpoint_all_and_close(),
            Err(StorageError::Busy(_))
        ));
        assert!(matches!(
            manager.forget_tree("tree-1"),
            Err(StorageError::Busy(_))
        ));
        assert!(matches!(
            manager.forget_line("line-1"),
            Err(StorageError::Busy(_))
        ));

        drop(home);
        drop(tree);
        drop(line);
        manager.checkpoint_all_and_close().unwrap();

        let (tree_1, line_1) = (
            ActorTarget::Tree("tree-1".to_owned()),
            ActorTarget::Line("line-1".to_owned()),
        );
        assert_eq!(manager.store_file(&tree_1), StoreFile::Present);
        assert_eq!(manager.store_file(&line_1), StoreFile::Present);

        manager.forget_tree("tree-1").unwrap();
        assert!(!manager.tree_db_path("tree-1").unwrap().exists());
        assert!(!sidecar_path(&manager.tree_db_path("tree-1").unwrap(), ".lock").exists());

        manager.forget_line("line-1").unwrap();
        assert!(!manager.line_dir_path("line-1").unwrap().exists());
        assert_eq!(manager.store_file(&tree_1), StoreFile::Erased);
        assert_eq!(manager.store_file(&line_1), StoreFile::Erased);
        // Nothing else was erased since, and the time is up.
        let long_ago = Instant::now().checked_sub(ERASED_KEPT).unwrap();
        for at in manager.open.lock().unwrap().erased.values_mut() {
            *at = long_ago;
        }
        assert_eq!(manager.store_file(&tree_1), StoreFile::Missing);
        assert_eq!(manager.store_file(&line_1), StoreFile::Missing);

        // A file somebody else removed is not taken for an erased one.
        drop(manager.open_tree("tree-2").unwrap());
        manager.close_tree("tree-2").unwrap();
        fs::remove_file(manager.tree_db_path("tree-2").unwrap()).unwrap();
        let tree_2 = ActorTarget::Tree("tree-2".to_owned());
        assert_eq!(manager.store_file(&tree_2), StoreFile::Missing);

        let after = manager.list_persisted_actors().unwrap();
        assert_eq!(
            after,
            PersistedActors {
                has_home: true,
                trees: Vec::new(),
                lines: vec!["line-2".to_owned()],
            }
        );
    }

    #[test]
    fn forget_line_refuses_while_session_backend_is_open() {
        let (_guard, dir) = private_tempdir();
        let manager = ActorStoreManager::new(dir.join("state")).unwrap();

        let line = manager.open_line_state("line-busy").unwrap();
        drop(line);
        let session = manager.open_line_session("line-busy").unwrap();

        // While SessionBackend holds session.sqlite3.lock, forget_line MUST
        // fail with Busy and leave both line.sqlite3 and session.sqlite3 intact.
        assert!(matches!(
            manager.forget_line("line-busy"),
            Err(StorageError::Busy(_))
        ));
        assert!(manager.line_db_path("line-busy").unwrap().exists());
        assert!(manager.line_session_db_path("line-busy").unwrap().exists());

        // Once SessionBackend is dropped, forget_line removes the whole directory cleanly.
        drop(session);
        manager.forget_line("line-busy").unwrap();
        assert!(!manager.line_dir_path("line-busy").unwrap().exists());
    }

    #[test]
    fn refuses_symlinked_line_directory() {
        let (_guard, dir) = private_tempdir();
        let manager = ActorStoreManager::new(dir.join("state")).unwrap();
        let outside = dir.join("outside");
        fs::create_dir(&outside).unwrap();
        symlink(&outside, manager.state_dir().join("lines").join("evil")).unwrap();

        assert!(manager.open_line_state("evil").is_err());
        assert!(manager.forget_line("evil").is_err());
        // Symlinked entry is ignored by list_persisted_actors.
        assert_eq!(
            manager.list_persisted_actors().unwrap().lines,
            Vec::<String>::new()
        );
    }
}
