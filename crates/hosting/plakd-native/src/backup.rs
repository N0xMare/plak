//! Atomic SQLite state snapshots with bounded retention and pre-migration
//! backup triggers.
//!
//! Snapshots copy ONLY actor SQLite state (`home.sqlite3`,
//! `trees/<id>.sqlite3`, `lines/<id>/{line,session}.sqlite3`) plus an optional
//! exported `settings.json`. Secret files (keys, tokens, cookie keys) are NEVER
//! copied into backups.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use plakous::auth::private_fs;
use rusqlite::{Connection, OpenFlags};
use rustix::fs::{Mode, OFlags, open};
use serde::{Deserialize, Serialize};

use crate::holder::HostLock;
use crate::io_file::{ensure_private_dir, reject_unsafe_path, write_private};
use crate::lifecycle::{HOME_OLDEST_REVISION, HOME_SCHEMA_REVISION};
use crate::storage::validate_actor_id;

/// Default number of completed snapshots retained under `<state_dir>/backups/`.
pub const DEFAULT_BACKUP_RETENTION: usize = 3;
const MAX_LABEL_BYTES: usize = 64;

/// Failure creating or pruning a state snapshot.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    /// Snapshot label failed strict filename validation.
    #[error("invalid backup label: {0}")]
    InvalidLabel(&'static str),
    /// Retention count must be at least 1.
    #[error("backup retention must be at least 1")]
    InvalidRetention,
    /// SQLite consistent copy (`VACUUM INTO`) failed.
    #[error("sqlite snapshot failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    /// Filesystem or permission failure.
    #[error("backup I/O failed: {0}")]
    Io(#[from] io::Error),
    /// Atomic write of `settings.json` failed.
    #[error("backup settings write failed: {0}")]
    Write(#[from] private_fs::WriteError),
}

/// Receipt returned after an atomic backup snapshot completes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupReceipt {
    /// Final directory `<state_dir>/backups/<timestamp>-<label>`.
    pub path: PathBuf,
    /// Number of SQLite databases snapshotted.
    pub databases_copied: usize,
    /// Whether `settings.json` was included.
    pub included_settings: bool,
    /// Number of older snapshots pruned to honor retention.
    pub pruned: usize,
}

/// Failure validating or restoring a state snapshot.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    /// Caller supplied a lock for a different state directory.
    #[error("host lock does not match target state directory")]
    LockMismatch,
    /// Snapshot contains a forbidden secret file.
    #[error("refusing snapshot containing forbidden secret file: {0}")]
    ForbiddenFile(String),
    /// Snapshot directory structure or file type is invalid.
    #[error("invalid backup snapshot: {0}")]
    InvalidSnapshot(String),
    /// Snapshot SQLite database failed integrity verification.
    #[error("snapshot database failed integrity check ({path}): {detail}")]
    CorruptDatabase {
        /// Snapshot-relative path of the corrupt database.
        path: String,
        /// Verification failure detail.
        detail: String,
    },
    /// Snapshot Home database schema revision is incompatible with this host build.
    #[error(
        "snapshot home.sqlite3 schema revision {stored} is incompatible with supported revision {supported}"
    )]
    IncompatibleSchemaRevision {
        /// Schema revision stored in the snapshot's `home.sqlite3`.
        stored: u64,
        /// Schema revision supported by this host build.
        supported: u64,
    },
    /// Underlying filesystem or permission failure.
    #[error("restore I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// Receipt returned after an offline snapshot restore completes.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RestoreReceipt {
    /// Source snapshot directory that was restored.
    pub snapshot: PathBuf,
    /// Target state directory that was restored.
    pub state_dir: PathBuf,
    /// Restored Home UUID read from `home.sqlite3`, if present.
    pub home_id: Option<String>,
    /// Total SQLite databases restored (`home.sqlite3` + trees + lines).
    pub databases_restored: usize,
    /// Number of Tree SQLite databases restored.
    pub trees_restored: usize,
    /// Number of Line directories restored.
    pub lines_restored: usize,
}

struct ValidatedSnapshot {
    home_db: PathBuf,
    home_id: Option<String>,
    trees: Vec<(String, PathBuf)>,
    lines: Vec<(String, Option<PathBuf>, Option<PathBuf>)>,
}

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";

/// Validates `snapshot_dir` strictly (refusing symlinks, non-regular files,
/// forbidden secret files, missing `home.sqlite3`, or corrupt SQLite DBs) and
/// atomically swaps actor SQLite databases (`home.sqlite3`, `trees/`, `lines/`)
/// into `state_dir` while removing stale `-wal`/`-shm` sidecars and preserving
/// `host.lock`, `admin.sock*`, `backups/`, and `runners.toml`.
///
/// Caller MUST hold an exclusive [`HostLock`] for `state_dir` so restore can
/// never race a running `plak-host`.
pub fn restore_backup(
    state_dir: &Path,
    snapshot_dir: &Path,
    lock: &HostLock,
) -> Result<RestoreReceipt, RestoreError> {
    if lock.path() != HostLock::lock_path(state_dir) {
        return Err(RestoreError::LockMismatch);
    }
    reject_unsafe_path(state_dir)?;
    ensure_private_dir(state_dir)?;
    reject_unsafe_path(snapshot_dir)?;

    if snapshot_dir == state_dir {
        return Err(RestoreError::InvalidSnapshot(
            "snapshot directory must not be the live state directory".to_owned(),
        ));
    }

    let validated = validate_snapshot_dir(snapshot_dir)?;
    prevalidate_live_targets(state_dir)?;

    let staging_dir = state_dir.join(format!(".restore-staging-{}", uuid::Uuid::new_v4()));
    create_private_subdir(&staging_dir)?;

    let stage_result = stage_restored_databases(&validated, &staging_dir);
    let databases_restored = match stage_result {
        Ok(count) => count,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
    };

    if let Err(error) = commit_staged_restore(state_dir, &staging_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(error);
    }
    let _ = fs::remove_dir_all(&staging_dir);
    sync_dir(state_dir)?;

    Ok(RestoreReceipt {
        snapshot: snapshot_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        home_id: validated.home_id,
        databases_restored,
        trees_restored: validated.trees.len(),
        lines_restored: validated.lines.len(),
    })
}

fn is_forbidden_secret_name(name: &str) -> bool {
    if name.eq_ignore_ascii_case("tokens.toml")
        || name.eq_ignore_ascii_case("cookie.key")
        || name.eq_ignore_ascii_case("host.toml")
        || name.eq_ignore_ascii_case("runners.toml")
    {
        return true;
    }
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("key")
                || ext.eq_ignore_ascii_case("token")
                || ext.eq_ignore_ascii_case("pem")
                || ext.eq_ignore_ascii_case("secret")
        })
}

fn verify_snapshot_owner_dir(meta: &fs::Metadata, label: &str) -> Result<(), RestoreError> {
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(RestoreError::InvalidSnapshot(format!(
            "{label} must be a non-symlink directory"
        )));
    }
    if !private_fs::owner_only(meta) {
        return Err(RestoreError::InvalidSnapshot(format!(
            "{label} must be owner-only (no group/world permissions)"
        )));
    }
    Ok(())
}

fn verify_snapshot_regular_file(path: &Path, label: &str) -> Result<(), RestoreError> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(RestoreError::InvalidSnapshot(format!(
            "{label} must not be a symlink"
        )));
    }
    if !meta.is_file() || meta.nlink() != 1 || !private_fs::owner_only(&meta) {
        return Err(RestoreError::InvalidSnapshot(format!(
            "{label} must be an owner-only single-link regular file"
        )));
    }
    Ok(())
}

fn sqlite_immutable_uri(path: &Path) -> Result<String, RestoreError> {
    use std::fmt::Write as _;

    let raw = path.to_str().ok_or_else(|| {
        RestoreError::InvalidSnapshot("snapshot database path must be valid UTF-8".to_owned())
    })?;
    if !raw.starts_with('/') {
        return Err(RestoreError::InvalidSnapshot(
            "snapshot database path must be absolute".to_owned(),
        ));
    }
    let trimmed = raw.trim_start_matches('/');
    let mut encoded = String::with_capacity(trimmed.len() + 24);
    encoded.push_str("file:///");
    for byte in trimmed.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded.push_str("?immutable=1");
    Ok(encoded)
}

fn verify_snapshot_sqlite(
    path: &Path,
    label: &str,
    is_home: bool,
) -> Result<Option<String>, RestoreError> {
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let mut file = File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || !private_fs::owner_only(&meta) {
        return Err(RestoreError::InvalidSnapshot(format!(
            "{label} must be an owner-only single-link regular file"
        )));
    }
    if meta.len() < 100 {
        return Err(RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: "file is too small to be a valid SQLite database".to_owned(),
        });
    }
    let mut header = [0_u8; 100];
    file.read_exact(&mut header)
        .map_err(|error| RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: format!("failed reading SQLite header: {error}"),
        })?;
    if &header[..16] != SQLITE_MAGIC {
        return Err(RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: "missing SQLite format 3 header".to_owned(),
        });
    }
    // Standalone snapshots created via VACUUM INTO use rollback journal format (1),
    // never WAL format (2), so opening them read-only cannot depend on external WAL bytes.
    if header[18] == 2 || header[19] == 2 {
        return Err(RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: "snapshot database is in WAL journal mode rather than standalone format"
                .to_owned(),
        });
    }
    drop(file);

    let uri = sqlite_immutable_uri(path)?;
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_URI,
    )
    .map_err(|error| RestoreError::CorruptDatabase {
        path: label.to_owned(),
        detail: error.to_string(),
    })?;

    let mut stmt =
        conn.prepare("PRAGMA quick_check")
            .map_err(|error| RestoreError::CorruptDatabase {
                path: label.to_owned(),
                detail: error.to_string(),
            })?;
    let rows: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: error.to_string(),
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: error.to_string(),
        })?;
    if rows.as_slice() != ["ok"] {
        return Err(RestoreError::CorruptDatabase {
            path: label.to_owned(),
            detail: format!("PRAGMA quick_check failed: {}", rows.join("; ")),
        });
    }

    if is_home {
        let table_count: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
            .map_err(|error| RestoreError::CorruptDatabase {
                path: label.to_owned(),
                detail: error.to_string(),
            })?;
        if table_count == 0 {
            return Err(RestoreError::CorruptDatabase {
                path: label.to_owned(),
                detail: "database contains no tables".to_owned(),
            });
        }
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT schema_revision FROM cloud_admission WHERE singleton = 1 AND app = 'home'",
                [],
                |row| row.get(0),
            )
            .map_err(|error| RestoreError::CorruptDatabase {
                path: label.to_owned(),
                detail: format!("missing home cloud_admission metadata: {error}"),
            })?;
        let arr: [u8; 8] = bytes
            .try_into()
            .map_err(|_| RestoreError::CorruptDatabase {
                path: label.to_owned(),
                detail: "malformed cloud_admission schema_revision".to_owned(),
            })?;
        let stored = u64::from_be_bytes(arr);
        if !(HOME_OLDEST_REVISION..=HOME_SCHEMA_REVISION).contains(&stored) {
            return Err(RestoreError::IncompatibleSchemaRevision {
                stored,
                supported: HOME_SCHEMA_REVISION,
            });
        }
    }

    let home_id = conn
        .query_row(
            "SELECT id FROM home_identity WHERE singleton = 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .ok();
    Ok(home_id)
}

fn validate_snapshot_dir(snapshot_dir: &Path) -> Result<ValidatedSnapshot, RestoreError> {
    let meta = fs::symlink_metadata(snapshot_dir).map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            RestoreError::InvalidSnapshot(format!(
                "snapshot directory does not exist: {}",
                snapshot_dir.display()
            ))
        } else {
            RestoreError::Io(error)
        }
    })?;
    verify_snapshot_owner_dir(&meta, "snapshot directory")?;

    let mut home_db: Option<PathBuf> = None;
    let mut trees = Vec::new();
    let mut lines = Vec::new();

    for entry in fs::read_dir(snapshot_dir)? {
        let entry = entry?;
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            return Err(RestoreError::InvalidSnapshot(
                "snapshot contains non-UTF-8 entry name".to_owned(),
            ));
        };
        if is_forbidden_secret_name(&name) {
            return Err(RestoreError::ForbiddenFile(name));
        }
        let entry_meta = fs::symlink_metadata(&path)?;
        if entry_meta.file_type().is_symlink() {
            return Err(RestoreError::InvalidSnapshot(format!(
                "snapshot contains symlink: {name}"
            )));
        }
        match name.as_str() {
            "home.sqlite3" => {
                verify_snapshot_regular_file(&path, "home.sqlite3")?;
                home_db = Some(path);
            }
            "settings.json" => {
                verify_snapshot_regular_file(&path, "settings.json")?;
            }
            "trees" => {
                verify_snapshot_owner_dir(&entry_meta, "trees")?;
                for tree_entry in fs::read_dir(&path)? {
                    let tree_entry = tree_entry?;
                    let tree_path = tree_entry.path();
                    let Some(tree_name) = tree_entry.file_name().to_str().map(str::to_owned) else {
                        return Err(RestoreError::InvalidSnapshot(
                            "trees/ contains non-UTF-8 entry name".to_owned(),
                        ));
                    };
                    if is_forbidden_secret_name(&tree_name) {
                        return Err(RestoreError::ForbiddenFile(format!("trees/{tree_name}")));
                    }
                    let label = format!("trees/{tree_name}");
                    verify_snapshot_regular_file(&tree_path, &label)?;
                    let Some(stem) = tree_name.strip_suffix(".sqlite3") else {
                        return Err(RestoreError::InvalidSnapshot(format!(
                            "unexpected file in trees/: {tree_name}"
                        )));
                    };
                    if validate_actor_id(stem).is_err() {
                        return Err(RestoreError::InvalidSnapshot(format!(
                            "invalid tree actor id in snapshot: {stem}"
                        )));
                    }
                    let _ = verify_snapshot_sqlite(&tree_path, &label, false)?;
                    trees.push((tree_name, tree_path));
                }
            }
            "lines" => {
                verify_snapshot_owner_dir(&entry_meta, "lines")?;
                for line_entry in fs::read_dir(&path)? {
                    let line_entry = line_entry?;
                    let line_path = line_entry.path();
                    let Some(line_id) = line_entry.file_name().to_str().map(str::to_owned) else {
                        return Err(RestoreError::InvalidSnapshot(
                            "lines/ contains non-UTF-8 entry name".to_owned(),
                        ));
                    };
                    if is_forbidden_secret_name(&line_id) {
                        return Err(RestoreError::ForbiddenFile(format!("lines/{line_id}")));
                    }
                    let line_meta = fs::symlink_metadata(&line_path)?;
                    verify_snapshot_owner_dir(&line_meta, &format!("lines/{line_id}"))?;
                    if validate_actor_id(&line_id).is_err() {
                        return Err(RestoreError::InvalidSnapshot(format!(
                            "invalid line actor id in snapshot: {line_id}"
                        )));
                    }
                    let mut state_db: Option<PathBuf> = None;
                    let mut session_db: Option<PathBuf> = None;
                    for file_entry in fs::read_dir(&line_path)? {
                        let file_entry = file_entry?;
                        let file_path = file_entry.path();
                        let Some(file_name) = file_entry.file_name().to_str().map(str::to_owned)
                        else {
                            return Err(RestoreError::InvalidSnapshot(format!(
                                "lines/{line_id} contains non-UTF-8 entry name"
                            )));
                        };
                        if is_forbidden_secret_name(&file_name) {
                            return Err(RestoreError::ForbiddenFile(format!(
                                "lines/{line_id}/{file_name}"
                            )));
                        }
                        let label = format!("lines/{line_id}/{file_name}");
                        verify_snapshot_regular_file(&file_path, &label)?;
                        match file_name.as_str() {
                            "line.sqlite3" => {
                                let _ = verify_snapshot_sqlite(&file_path, &label, false)?;
                                state_db = Some(file_path);
                            }
                            "session.sqlite3" => {
                                let _ = verify_snapshot_sqlite(&file_path, &label, false)?;
                                session_db = Some(file_path);
                            }
                            _ => {
                                return Err(RestoreError::InvalidSnapshot(format!(
                                    "unexpected file in lines/{line_id}: {file_name}"
                                )));
                            }
                        }
                    }
                    if state_db.is_none() && session_db.is_none() {
                        return Err(RestoreError::InvalidSnapshot(format!(
                            "empty line directory in snapshot: lines/{line_id}"
                        )));
                    }
                    lines.push((line_id, state_db, session_db));
                }
            }
            _ => {
                return Err(RestoreError::InvalidSnapshot(format!(
                    "unexpected entry in snapshot root: {name}"
                )));
            }
        }
    }

    let home_db = home_db.ok_or_else(|| {
        RestoreError::InvalidSnapshot("snapshot is missing required home.sqlite3".to_owned())
    })?;
    let home_id = verify_snapshot_sqlite(&home_db, "home.sqlite3", true)?;

    trees.sort_by(|a, b| a.0.cmp(&b.0));
    lines.sort_by(|a, b| a.0.cmp(&b.0));

    Ok(ValidatedSnapshot {
        home_db,
        home_id,
        trees,
        lines,
    })
}

fn copy_private_file(src: &Path, dst: &Path) -> io::Result<()> {
    let src_fd = open(
        src,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?;
    let mut reader = File::from(src_fd);
    let src_meta = reader.metadata()?;
    if !src_meta.is_file() || src_meta.nlink() != 1 || !private_fs::owner_only(&src_meta) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "snapshot source must be an owner-only single-link regular file",
        ));
    }
    let dst_fd = open(
        dst,
        OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::from_raw_mode(0o600),
    )
    .map_err(io::Error::from)?;
    let mut writer = File::from(dst_fd);
    io::copy(&mut reader, &mut writer)?;
    writer.flush()?;
    writer.sync_all()?;
    Ok(())
}

fn stage_restored_databases(
    validated: &ValidatedSnapshot,
    staging_dir: &Path,
) -> Result<usize, RestoreError> {
    let mut count = 0_usize;
    copy_private_file(&validated.home_db, &staging_dir.join("home.sqlite3"))?;
    count += 1;

    let trees_dir = staging_dir.join("trees");
    create_private_subdir(&trees_dir)?;
    for (name, src) in &validated.trees {
        copy_private_file(src, &trees_dir.join(name))?;
        count += 1;
    }
    sync_dir(&trees_dir)?;

    let lines_dir = staging_dir.join("lines");
    create_private_subdir(&lines_dir)?;
    for (line_id, state_src, session_src) in &validated.lines {
        let dst_dir = lines_dir.join(line_id);
        create_private_subdir(&dst_dir)?;
        if let Some(src) = state_src {
            copy_private_file(src, &dst_dir.join("line.sqlite3"))?;
            count += 1;
        }
        if let Some(src) = session_src {
            copy_private_file(src, &dst_dir.join("session.sqlite3"))?;
            count += 1;
        }
        sync_dir(&dst_dir)?;
    }
    sync_dir(&lines_dir)?;
    sync_dir(staging_dir)?;

    Ok(count)
}

const LIVE_HOME_FILES: [&str; 4] = [
    "home.sqlite3",
    "home.sqlite3-wal",
    "home.sqlite3-shm",
    "home.sqlite3.lock",
];
const LIVE_ACTOR_DIRS: [&str; 2] = ["trees", "lines"];
const STAGED_TARGETS: [&str; 3] = ["home.sqlite3", "trees", "lines"];

fn prevalidate_live_targets(state_dir: &Path) -> Result<(), RestoreError> {
    for name in LIVE_HOME_FILES {
        let path = state_dir.join(name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RestoreError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to replace symlinked live {name}"),
                )));
            }
            Ok(meta) if !meta.is_file() => {
                return Err(RestoreError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("live {name} exists and is not a regular file"),
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(RestoreError::Io(error)),
        }
    }
    for dir_name in LIVE_ACTOR_DIRS {
        let path = state_dir.join(dir_name);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                return Err(RestoreError::Io(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing to replace symlinked live {dir_name} directory"),
                )));
            }
            Ok(meta) if !meta.is_dir() => {
                return Err(RestoreError::Io(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("live {dir_name} exists and is not a directory"),
                )));
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(RestoreError::Io(error)),
        }
    }
    Ok(())
}

fn rollback_live_restore(
    state_dir: &Path,
    staging_dir: &Path,
    old_dir: &Path,
    placed: Vec<&'static str>,
    moved_live: Vec<&'static str>,
    cause: io::Error,
) -> RestoreError {
    let mut rollback_ok = true;
    for put in placed.into_iter().rev() {
        if fs::rename(state_dir.join(put), staging_dir.join(put)).is_err() {
            rollback_ok = false;
        }
    }
    for moved in moved_live.into_iter().rev() {
        if fs::rename(old_dir.join(moved), state_dir.join(moved)).is_err() {
            rollback_ok = false;
        }
    }
    if rollback_ok {
        let _ = fs::remove_dir_all(old_dir);
        RestoreError::Io(cause)
    } else {
        RestoreError::Io(io::Error::new(
            cause.kind(),
            format!(
                "{cause} (rollback incomplete; prior live state preserved in {})",
                old_dir.display()
            ),
        ))
    }
}

fn commit_staged_restore(state_dir: &Path, staging_dir: &Path) -> Result<(), RestoreError> {
    prevalidate_live_targets(state_dir)?;

    let old_dir = state_dir.join(format!(".restore-old-{}", uuid::Uuid::new_v4()));
    create_private_subdir(&old_dir)?;

    // Move all existing live targets (including home.sqlite3 sidecars) into
    // `.restore-old-<uuid>/` before placing any staged target so any failure can
    // roll back the entire live state cleanly.
    let mut moved_live: Vec<&'static str> = Vec::new();
    for name in LIVE_HOME_FILES.into_iter().chain(LIVE_ACTOR_DIRS) {
        let live_path = state_dir.join(name);
        match fs::symlink_metadata(&live_path) {
            Ok(_) => {
                if let Err(error) = fs::rename(&live_path, old_dir.join(name)) {
                    return Err(rollback_live_restore(
                        state_dir,
                        staging_dir,
                        &old_dir,
                        Vec::new(),
                        moved_live,
                        error,
                    ));
                }
                moved_live.push(name);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(rollback_live_restore(
                    state_dir,
                    staging_dir,
                    &old_dir,
                    Vec::new(),
                    moved_live,
                    error,
                ));
            }
        }
    }

    let mut placed: Vec<&'static str> = Vec::new();
    for name in STAGED_TARGETS {
        if let Err(error) = fs::rename(staging_dir.join(name), state_dir.join(name)) {
            return Err(rollback_live_restore(
                state_dir,
                staging_dir,
                &old_dir,
                placed,
                moved_live,
                error,
            ));
        }
        placed.push(name);
    }

    let _ = sync_dir(state_dir);
    let _ = fs::remove_dir_all(&old_dir);
    Ok(())
}

/// Validates a snapshot label (`[A-Za-z0-9_-]{1,64}`, starting with alphanumeric).
pub fn validate_label(label: &str) -> Result<(), BackupError> {
    if label.is_empty() || label.len() > MAX_LABEL_BYTES {
        return Err(BackupError::InvalidLabel("label must be 1..=64 bytes"));
    }
    let bytes = label.as_bytes();
    if !bytes[0].is_ascii_alphanumeric() {
        return Err(BackupError::InvalidLabel(
            "label must start with an ASCII letter or digit",
        ));
    }
    if !bytes
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(BackupError::InvalidLabel(
            "label may contain only ASCII letters, digits, '-' and '_'",
        ));
    }
    Ok(())
}

/// Creates an atomic snapshot under `<state_dir>/backups/<timestamp>-<label>/`
/// with `0700` directories and `0600` files, copying only actor SQLite state
/// and an optional exported `settings.json`, then pruning older snapshots past
/// `retain` (default [`DEFAULT_BACKUP_RETENTION`]).
pub fn create_backup(
    state_dir: &Path,
    label: &str,
    settings_json: Option<&str>,
    retain: usize,
) -> Result<BackupReceipt, BackupError> {
    create_backup_in(
        state_dir,
        &state_dir.join("backups"),
        label,
        settings_json,
        retain,
    )
}

/// Creates an atomic snapshot inside `backups_dir/<timestamp>-<label>/` with
/// `0700` directories and `0600` files, copying only actor SQLite state and an
/// optional exported `settings.json`, then pruning older snapshots past `retain`.
pub fn create_backup_in(
    state_dir: &Path,
    backups_dir: &Path,
    label: &str,
    settings_json: Option<&str>,
    retain: usize,
) -> Result<BackupReceipt, BackupError> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
    create_backup_in_at(state_dir, backups_dir, label, settings_json, retain, now_ms)
}

/// Deterministic-clock variant of [`create_backup`] for tests and repeatable naming.
pub fn create_backup_at(
    state_dir: &Path,
    label: &str,
    settings_json: Option<&str>,
    retain: usize,
    now_ms: u64,
) -> Result<BackupReceipt, BackupError> {
    create_backup_in_at(
        state_dir,
        &state_dir.join("backups"),
        label,
        settings_json,
        retain,
        now_ms,
    )
}

/// Deterministic-clock variant of [`create_backup_in`].
pub fn create_backup_in_at(
    state_dir: &Path,
    backups_dir: &Path,
    label: &str,
    settings_json: Option<&str>,
    retain: usize,
    now_ms: u64,
) -> Result<BackupReceipt, BackupError> {
    validate_label(label)?;
    if retain == 0 {
        return Err(BackupError::InvalidRetention);
    }
    reject_unsafe_path(state_dir)?;
    ensure_private_dir(state_dir)?;
    reject_unsafe_path(backups_dir)?;
    ensure_private_dir(backups_dir)?;

    let stamp = format_utc_millis(now_ms);
    let final_name = format!("{stamp}-{label}");
    let final_dir = backups_dir.join(&final_name);
    let staging_name = format!(".staging-{}", uuid::Uuid::new_v4());
    let staging_dir = backups_dir.join(&staging_name);

    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(&staging_dir)?;

    let result = populate_staging(state_dir, &staging_dir, settings_json);
    let databases_copied = match result {
        Ok(count) => count,
        Err(error) => {
            let _ = fs::remove_dir_all(&staging_dir);
            return Err(error);
        }
    };

    if final_dir.exists() {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(BackupError::Io(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "backup destination already exists",
        )));
    }
    if let Err(error) = fs::rename(&staging_dir, &final_dir) {
        let _ = fs::remove_dir_all(&staging_dir);
        return Err(BackupError::Io(error));
    }
    sync_dir(backups_dir)?;

    let pruned = prune_old_backups(backups_dir, retain)?;
    Ok(BackupReceipt {
        path: final_dir,
        databases_copied,
        included_settings: settings_json.is_some(),
        pruned,
    })
}

/// Automatic pre-migration trigger: when `from_revision < to_revision` and at
/// least one persisted actor SQLite file exists under `state_dir`, creates an
/// atomic snapshot labeled `pre-migrate-r<from>-to-r<to>`. Returns `Ok(None)`
/// when no migration is needed or the state directory is fresh.
pub fn backup_before_migration(
    state_dir: &Path,
    from_revision: u64,
    to_revision: u64,
    settings_json: Option<&str>,
    retain: usize,
) -> Result<Option<BackupReceipt>, BackupError> {
    if from_revision >= to_revision || !has_persisted_sqlite(state_dir)? {
        return Ok(None);
    }
    let label = format!("pre-migrate-r{from_revision}-to-r{to_revision}");
    let receipt = create_backup(state_dir, &label, settings_json, retain)?;
    Ok(Some(receipt))
}

fn has_persisted_sqlite(state_dir: &Path) -> Result<bool, BackupError> {
    reject_unsafe_path(state_dir)?;
    if is_regular_file(&state_dir.join("home.sqlite3"))? {
        return Ok(true);
    }
    let trees_dir = state_dir.join("trees");
    if is_real_dir(&trees_dir)? {
        for entry in fs::read_dir(&trees_dir)? {
            let entry = entry?;
            if is_regular_file(&entry.path())?
                && entry
                    .file_name()
                    .to_str()
                    .and_then(|name| name.strip_suffix(".sqlite3"))
                    .is_some_and(|stem| validate_actor_id(stem).is_ok())
            {
                return Ok(true);
            }
        }
    }
    let lines_dir = state_dir.join("lines");
    if is_real_dir(&lines_dir)? {
        for entry in fs::read_dir(&lines_dir)? {
            let entry = entry?;
            let path = entry.path();
            if is_real_dir(&path)?
                && entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| validate_actor_id(name).is_ok())
                && (is_regular_file(&path.join("line.sqlite3"))?
                    || is_regular_file(&path.join("session.sqlite3"))?)
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn populate_staging(
    state_dir: &Path,
    staging_dir: &Path,
    settings_json: Option<&str>,
) -> Result<usize, BackupError> {
    let mut copied = 0_usize;

    let home_src = state_dir.join("home.sqlite3");
    if is_regular_file(&home_src)? {
        snapshot_sqlite(&home_src, &staging_dir.join("home.sqlite3"))?;
        copied += 1;
    }

    let trees_src = state_dir.join("trees");
    if is_real_dir(&trees_src)? {
        let mut tree_entries = Vec::new();
        for entry in fs::read_dir(&trees_src)? {
            let entry = entry?;
            let path = entry.path();
            if !is_regular_file(&path)? {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let Some(stem) = name.strip_suffix(".sqlite3") else {
                continue;
            };
            if validate_actor_id(stem).is_ok() {
                tree_entries.push((name, path));
            }
        }
        if !tree_entries.is_empty() {
            let trees_dst = staging_dir.join("trees");
            create_private_subdir(&trees_dst)?;
            for (name, src) in tree_entries {
                snapshot_sqlite(&src, &trees_dst.join(name))?;
                copied += 1;
            }
            sync_dir(&trees_dst)?;
        }
    }

    let lines_src = state_dir.join("lines");
    if is_real_dir(&lines_src)? {
        let mut line_dirs = Vec::new();
        for entry in fs::read_dir(&lines_src)? {
            let entry = entry?;
            let path = entry.path();
            if !is_real_dir(&path)? {
                continue;
            }
            let Some(line_id) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if validate_actor_id(&line_id).is_err() {
                continue;
            }
            let state_file = path.join("line.sqlite3");
            let session_file = path.join("session.sqlite3");
            let has_state = is_regular_file(&state_file)?;
            let has_session = is_regular_file(&session_file)?;
            if has_state || has_session {
                line_dirs.push((
                    line_id,
                    has_state.then_some(state_file),
                    has_session.then_some(session_file),
                ));
            }
        }
        if !line_dirs.is_empty() {
            let lines_dst = staging_dir.join("lines");
            create_private_subdir(&lines_dst)?;
            for (line_id, state_file, session_file) in line_dirs {
                let target_dir = lines_dst.join(line_id);
                create_private_subdir(&target_dir)?;
                if let Some(src) = state_file {
                    snapshot_sqlite(&src, &target_dir.join("line.sqlite3"))?;
                    copied += 1;
                }
                if let Some(src) = session_file {
                    snapshot_sqlite(&src, &target_dir.join("session.sqlite3"))?;
                    copied += 1;
                }
                sync_dir(&target_dir)?;
            }
            sync_dir(&lines_dst)?;
        }
    }

    if let Some(settings) = settings_json {
        write_private(&staging_dir.join("settings.json"), settings.as_bytes())?;
    }

    sync_dir(staging_dir)?;
    Ok(copied)
}

/// Copies a live (possibly WAL-mode) SQLite database into a standalone,
/// consistent `0600` file using `VACUUM INTO` inside the private staging dir.
fn snapshot_sqlite(src: &Path, dst: &Path) -> Result<(), BackupError> {
    let dst_str = dst.to_str().ok_or_else(|| {
        BackupError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            "backup destination path must be valid UTF-8",
        ))
    })?;
    let conn = Connection::open_with_flags(
        src,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    conn.busy_timeout(Duration::from_secs(5))?;
    conn.execute("VACUUM INTO ?1", [dst_str])?;
    drop(conn);
    fs::set_permissions(dst, fs::Permissions::from_mode(0o600))?;
    File::open(dst)?.sync_all()?;
    Ok(())
}

fn create_private_subdir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.mode(0o700);
    builder.create(path)
}

fn sync_dir(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn is_regular_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_file() && !meta.file_type().is_symlink()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn is_real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir() && !meta.file_type().is_symlink()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn prune_old_backups(backups_dir: &Path, retain: usize) -> io::Result<usize> {
    let mut completed = Vec::new();
    for entry in fs::read_dir(backups_dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = fs::symlink_metadata(&path)?;
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') || !is_plak_snapshot_dir_name(&name) {
            continue;
        }
        completed.push((name, path));
    }
    completed.sort_by(|a, b| a.0.cmp(&b.0));
    let mut pruned = 0_usize;
    if completed.len() > retain {
        let remove_count = completed.len() - retain;
        for (_, path) in completed.into_iter().take(remove_count) {
            fs::remove_dir_all(path)?;
            pruned += 1;
        }
        sync_dir(backups_dir)?;
    }
    Ok(pruned)
}

/// Returns `true` only for snapshot directory names created by Plak:
/// `YYYYMMDDTHHMMSS.mmmZ-<valid-label>`.
fn is_plak_snapshot_dir_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.len() < 22 {
        return false;
    }
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    digits(0..8)
        && bytes[8] == b'T'
        && digits(9..15)
        && bytes[15] == b'.'
        && digits(16..19)
        && bytes[19] == b'Z'
        && bytes[20] == b'-'
        && validate_label(&name[21..]).is_ok()
}

/// Formats milliseconds since Unix epoch as `YYYYMMDDTHHMMSS.mmmZ` (strictly
/// chronological under lexicographic sort).
fn format_utc_millis(millis: u64) -> String {
    let secs = millis / 1_000;
    let ms = millis % 1_000;
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hour = rem / 3_600;
    let minute = (rem % 3_600) / 60;
    let second = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}{month:02}{day:02}T{hour:02}{minute:02}{second:02}.{ms:03}Z")
}

/// Howard Hinnant's civil-from-days algorithm for non-negative days since 1970-01-01.
#[expect(
    clippy::cast_possible_wrap,
    reason = "days since epoch for realistic dates fit well within i64"
)]
fn civil_from_days(days: u64) -> (i64, u64, u64) {
    let z = (days as i64) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m, d)
}

#[cfg(test)]
mod tests {
    use plakd_core::sql::{Bind, Database as _, Sql as _};

    use super::*;
    use crate::storage::ActorStoreManager;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let root = dir.path().canonicalize().unwrap();
        (dir, root)
    }

    #[test]
    fn creates_atomic_backup_without_secrets_and_enforces_retention() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        let manager = ActorStoreManager::new(&state_dir).unwrap();

        let home = manager.open_home().unwrap();
        home.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run(
                "CREATE TABLE items(k TEXT PRIMARY KEY, v TEXT NOT NULL)",
                &[],
            )?;
            tx.run(
                "INSERT INTO items(k, v) VALUES(?1, ?2)",
                &[Bind::Text("hello"), Bind::Text("world")],
            )?;
            Ok(())
        })
        .unwrap();
        let tree = manager.open_tree("t1").unwrap();
        tree.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE nodes(id TEXT PRIMARY KEY)", &[])?;
            tx.run("INSERT INTO nodes(id) VALUES(?1)", &[Bind::Text("root")])?;
            Ok(())
        })
        .unwrap();
        let line = manager.open_line_state("l1").unwrap();
        line.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE meta(k TEXT PRIMARY KEY)", &[])?;
            Ok(())
        })
        .unwrap();
        let _session = manager.open_line_session("l1").unwrap();

        // Plant secret-looking decoy files in state_dir; backup MUST NOT copy them.
        fs::write(state_dir.join("cookie.key"), b"not-for-backup").unwrap();
        fs::write(state_dir.join("tokens.toml"), b"not-for-backup").unwrap();
        fs::write(state_dir.join("host.lock"), b"12345\n").unwrap();

        let r1 = create_backup_at(
            &state_dir,
            "manual",
            Some(r#"{"revision":1}"#),
            2,
            1_700_000_001_000,
        )
        .unwrap();
        assert_eq!(r1.databases_copied, 4);
        assert!(r1.included_settings);
        assert_eq!(r1.pruned, 0);
        assert_eq!(
            fs::symlink_metadata(&r1.path).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(r1.path.join("home.sqlite3"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert!(!r1.path.join("cookie.key").exists());
        assert!(!r1.path.join("tokens.toml").exists());
        assert!(!r1.path.join("host.lock").exists());
        assert_eq!(
            fs::read_to_string(r1.path.join("settings.json")).unwrap(),
            r#"{"revision":1}"#
        );

        // Verify the snapshotted SQLite database is readable and intact.
        let conn = Connection::open_with_flags(
            r1.path.join("home.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let val: String = conn
            .query_row("SELECT v FROM items WHERE k = 'hello'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(val, "world");

        // Retention = 2: creating two more snapshots prunes the oldest (r1).
        let r2 = create_backup_at(&state_dir, "second", None, 2, 1_700_000_002_000).unwrap();
        assert_eq!(r2.pruned, 0);
        let r3 = create_backup_at(&state_dir, "third", None, 2, 1_700_000_003_000).unwrap();
        assert_eq!(r3.pruned, 1);
        assert!(!r1.path.exists());
        assert!(r2.path.exists());
        assert!(r3.path.exists());
    }

    #[test]
    fn pre_migration_trigger_runs_only_when_revision_advances_with_existing_state() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        let manager = ActorStoreManager::new(&state_dir).unwrap();

        // Fresh empty state dir -> skipped even when revision advances.
        assert!(
            backup_before_migration(&state_dir, 4, 5, None, DEFAULT_BACKUP_RETENTION)
                .unwrap()
                .is_none()
        );

        let _home = manager.open_home().unwrap();

        // Same revision -> skipped.
        assert!(
            backup_before_migration(&state_dir, 5, 5, None, DEFAULT_BACKUP_RETENTION)
                .unwrap()
                .is_none()
        );

        // Advancing revision with persisted state -> creates pre-migrate snapshot.
        let receipt = backup_before_migration(&state_dir, 4, 5, None, DEFAULT_BACKUP_RETENTION)
            .unwrap()
            .unwrap();
        assert!(
            receipt
                .path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .ends_with("-pre-migrate-r4-to-r5")
        );
        assert_eq!(receipt.databases_copied, 1);
    }

    #[test]
    fn rejects_invalid_labels_and_zero_retention() {
        let (_dir, root) = private_tempdir();
        assert!(matches!(
            create_backup(&root, "../evil", None, 3),
            Err(BackupError::InvalidLabel(_))
        ));
        assert!(matches!(
            create_backup(&root, "", None, 3),
            Err(BackupError::InvalidLabel(_))
        ));
        assert!(matches!(
            create_backup(&root, "ok", None, 0),
            Err(BackupError::InvalidRetention)
        ));
    }

    #[test]
    fn formats_utc_timestamps_chronologically() {
        assert_eq!(format_utc_millis(0), "19700101T000000.000Z");
        assert_eq!(format_utc_millis(1_700_000_000_123), "20231114T221320.123Z");
    }

    #[test]
    fn prune_leaves_unrelated_subdirectories_untouched() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        let custom_dest = root.join("custom-backups");
        fs::create_dir_all(&custom_dest).unwrap();
        fs::set_permissions(&custom_dest, fs::Permissions::from_mode(0o700)).unwrap();

        // Plant unrelated directories that must never be deleted by retention pruning.
        let keep_a = custom_dest.join("user-notes");
        let keep_b = custom_dest.join("2026-not-a-snapshot");
        let keep_c = custom_dest.join("20261222T120000.000Z-../bad");
        fs::create_dir_all(&keep_a).unwrap();
        fs::write(keep_a.join("important.txt"), "do not delete").unwrap();
        fs::create_dir_all(&keep_b).unwrap();
        assert!(!is_plak_snapshot_dir_name("user-notes"));
        assert!(!is_plak_snapshot_dir_name("2026-not-a-snapshot"));
        assert!(!is_plak_snapshot_dir_name("20261222T120000.000Z-"));
        assert!(!is_plak_snapshot_dir_name("20261222T120000.000Z-bad/label"));
        assert!(is_plak_snapshot_dir_name("20261222T120000.000Z-manual"));
        let _ = keep_c;

        let manager = ActorStoreManager::new(&state_dir).unwrap();
        let _home = manager.open_home().unwrap();

        let r1 = create_backup_in_at(
            &state_dir,
            &custom_dest,
            "manual",
            None,
            1,
            1_700_000_001_000,
        )
        .unwrap();
        let r2 = create_backup_in_at(
            &state_dir,
            &custom_dest,
            "manual",
            None,
            1,
            1_700_000_002_000,
        )
        .unwrap();
        assert_eq!(r2.pruned, 1);
        assert!(!r1.path.exists());
        assert!(r2.path.exists());
        assert!(keep_a.join("important.txt").exists());
        assert!(keep_b.exists());
    }

    #[test]
    fn restore_backup_swaps_actor_dbs_cleans_wal_and_preserves_host_files() {
        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        let manager = ActorStoreManager::new(&state_dir).unwrap();

        let home = manager.open_home().unwrap();
        plakd_core::home::Home::open(&*home, "12345678-1234-4000-8000-123456789abc", 0).unwrap();
        home.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL)", &[])?;
            tx.run("INSERT INTO kv(k, v) VALUES('state', 'v1')", &[])?;
            Ok(())
        })
        .unwrap();
        let tree = manager.open_tree("t1").unwrap();
        tree.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE nodes(id TEXT PRIMARY KEY)", &[])?;
            tx.run("INSERT INTO nodes(id) VALUES('n1')", &[])?;
            Ok(())
        })
        .unwrap();
        let line = manager.open_line_state("l1").unwrap();
        line.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE meta(k TEXT PRIMARY KEY)", &[])?;
            tx.run("INSERT INTO meta(k) VALUES('m1')", &[])?;
            Ok(())
        })
        .unwrap();
        drop(home);
        drop(tree);
        drop(line);
        manager.checkpoint_all_and_close().unwrap();

        let snap = create_backup_at(&state_dir, "before", None, 3, 1_700_000_010_000).unwrap();

        // Mutate live state to v2, add an extra tree/line, plant stale WAL/SHM + runners.toml.
        let home2 = manager.open_home().unwrap();
        home2
            .transaction::<_, plakd_core::sql::Error>(|tx| {
                tx.run("UPDATE kv SET v = 'v2' WHERE k = 'state'", &[])?;
                Ok(())
            })
            .unwrap();
        let extra_tree = manager.open_tree("t2").unwrap();
        let extra_line = manager.open_line_state("l2").unwrap();
        drop(home2);
        drop(extra_tree);
        drop(extra_line);
        manager.checkpoint_all_and_close().unwrap();

        fs::write(state_dir.join("home.sqlite3-wal"), b"stale-wal").unwrap();
        fs::write(state_dir.join("home.sqlite3-shm"), b"stale-shm").unwrap();
        write_private(&state_dir.join("runners.toml"), b"version = 1\n").unwrap();

        let lock = HostLock::acquire(&state_dir).unwrap();
        let receipt = restore_backup(&state_dir, &snap.path, &lock).unwrap();
        assert_eq!(receipt.databases_restored, 3);
        assert_eq!(receipt.trees_restored, 1);
        assert_eq!(receipt.lines_restored, 1);

        // Stale sidecars and extra actors gone; host.lock, backups/, runners.toml preserved!
        assert!(!state_dir.join("home.sqlite3-wal").exists());
        assert!(!state_dir.join("home.sqlite3-shm").exists());
        assert!(!state_dir.join("trees/t2.sqlite3").exists());
        assert!(!state_dir.join("lines/l2").exists());
        assert!(state_dir.join("trees/t1.sqlite3").is_file());
        assert!(state_dir.join("lines/l1/line.sqlite3").is_file());
        assert!(state_dir.join("host.lock").is_file());
        assert!(state_dir.join("runners.toml").is_file());
        assert!(snap.path.is_dir());
        assert_eq!(
            fs::symlink_metadata(state_dir.join("home.sqlite3"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let conn = Connection::open_with_flags(
            state_dir.join("home.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let val: String = conn
            .query_row("SELECT v FROM kv WHERE k = 'state'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(val, "v1");
        drop(conn);

        // One taken before the last migration restores: Home migrates it. Home
        // opens no store with a table it does not know.
        let old = Connection::open(snap.path.join("home.sqlite3")).unwrap();
        old.execute_batch(
            "DROP TABLE kv; DROP TABLE home_project; DROP TABLE home_session_folder;",
        )
        .unwrap();
        old.execute(
            "UPDATE cloud_admission SET schema_revision = ?1",
            [HOME_OLDEST_REVISION.to_be_bytes().as_slice()],
        )
        .unwrap();
        drop(old);
        restore_backup(&state_dir, &snap.path, &lock).unwrap();
        let home = manager.open_home().unwrap();
        plakd_core::home::Home::open(&*home, "ignored", 1).unwrap();
    }

    #[test]
    fn restore_backup_refuses_corrupt_missing_symlink_and_secret_tainted_snapshots() {
        use std::os::unix::fs::symlink;

        let (_dir, root) = private_tempdir();
        let state_dir = root.join("state");
        let manager = ActorStoreManager::new(&state_dir).unwrap();
        let home = manager.open_home().unwrap();
        plakd_core::home::Home::open(&*home, "12345678-1234-4000-8000-123456789abd", 0).unwrap();
        home.transaction::<_, plakd_core::sql::Error>(|tx| {
            tx.run("CREATE TABLE kv(k TEXT PRIMARY KEY, v TEXT NOT NULL)", &[])?;
            tx.run("INSERT INTO kv(k, v) VALUES('live', 'intact')", &[])?;
            Ok(())
        })
        .unwrap();
        drop(home);
        manager.checkpoint_all_and_close().unwrap();

        let valid_snap = create_backup_at(&state_dir, "good", None, 3, 1_700_000_020_000).unwrap();
        let lock = HostLock::acquire(&state_dir).unwrap();

        // 1. Missing home.sqlite3
        let missing_dir = root.join("snap-missing");
        fs::create_dir(&missing_dir).unwrap();
        fs::set_permissions(&missing_dir, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &missing_dir, &lock),
            Err(RestoreError::InvalidSnapshot(_))
        ));

        // 2. Corrupt home.sqlite3
        let corrupt_dir = root.join("snap-corrupt");
        fs::create_dir(&corrupt_dir).unwrap();
        fs::set_permissions(&corrupt_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let corrupt_db = corrupt_dir.join("home.sqlite3");
        fs::write(&corrupt_db, vec![0xde_u8; 4096]).unwrap();
        fs::set_permissions(&corrupt_db, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &corrupt_dir, &lock),
            Err(RestoreError::CorruptDatabase { .. })
        ));

        // 3. Forbidden secret files
        for secret_name in [
            "tokens.toml",
            "cookie.key",
            "runner-edge.key",
            "relay.token",
        ] {
            let tainted = root.join(format!("snap-tainted-{secret_name}"));
            fs::create_dir(&tainted).unwrap();
            fs::set_permissions(&tainted, fs::Permissions::from_mode(0o700)).unwrap();
            let dst = tainted.join("home.sqlite3");
            fs::copy(valid_snap.path.join("home.sqlite3"), &dst).unwrap();
            fs::set_permissions(&dst, fs::Permissions::from_mode(0o600)).unwrap();
            fs::write(tainted.join(secret_name), b"secret").unwrap();
            assert!(
                matches!(
                    restore_backup(&state_dir, &tainted, &lock),
                    Err(RestoreError::ForbiddenFile(_))
                ),
                "expected ForbiddenFile for {secret_name}"
            );
        }

        // 4. Group/world-accessible snapshot dir (0755) and file (0644) are refused.
        let loose_dir = root.join("snap-loose-dir");
        fs::create_dir(&loose_dir).unwrap();
        fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let loose_db = loose_dir.join("home.sqlite3");
        fs::copy(valid_snap.path.join("home.sqlite3"), &loose_db).unwrap();
        fs::set_permissions(&loose_db, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &loose_dir, &lock),
            Err(RestoreError::InvalidSnapshot(_))
        ));
        fs::set_permissions(&loose_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&loose_db, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &loose_dir, &lock),
            Err(RestoreError::InvalidSnapshot(_))
        ));

        // 5. A cloud_admission schema revision Home cannot open (older or newer) is refused.
        for bad_rev in [HOME_OLDEST_REVISION - 1, HOME_SCHEMA_REVISION + 1] {
            let rev_dir = root.join(format!("snap-rev-{bad_rev}"));
            fs::create_dir(&rev_dir).unwrap();
            fs::set_permissions(&rev_dir, fs::Permissions::from_mode(0o700)).unwrap();
            let rev_db = rev_dir.join("home.sqlite3");
            {
                let conn = Connection::open(&rev_db).unwrap();
                conn.execute_batch(
                    "CREATE TABLE cloud_admission(
                        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
                        app TEXT NOT NULL,
                        schema_revision BLOB NOT NULL,
                        generation BLOB NOT NULL
                    );",
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO cloud_admission VALUES(1, 'home', ?1, ?2)",
                    rusqlite::params![
                        bad_rev.to_be_bytes().as_slice(),
                        1_u64.to_be_bytes().as_slice()
                    ],
                )
                .unwrap();
            }
            fs::set_permissions(&rev_db, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(
                matches!(
                    restore_backup(&state_dir, &rev_dir, &lock),
                    Err(RestoreError::IncompatibleSchemaRevision { stored, supported })
                        if stored == bad_rev && supported == HOME_SCHEMA_REVISION
                ),
                "expected IncompatibleSchemaRevision for rev {bad_rev}"
            );
        }

        // 6. Symlinked home.sqlite3 and symlinked snapshot dir
        let sym_snap = root.join("snap-sym-file");
        fs::create_dir(&sym_snap).unwrap();
        fs::set_permissions(&sym_snap, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(
            valid_snap.path.join("home.sqlite3"),
            sym_snap.join("home.sqlite3"),
        )
        .unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &sym_snap, &lock),
            Err(RestoreError::InvalidSnapshot(_))
        ));

        let sym_dir = root.join("snap-sym-dir");
        symlink(&valid_snap.path, &sym_dir).unwrap();
        assert!(restore_backup(&state_dir, &sym_dir, &lock).is_err());

        // 7. Lock mismatch
        let other_state = root.join("other-state");
        let other_lock = HostLock::acquire(&other_state).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &valid_snap.path, &other_lock),
            Err(RestoreError::LockMismatch)
        ));

        // 8. Pre-validation failure (symlinked live trees dir) leaves live home.sqlite3
        //    and its WAL sidecar untouched.
        fs::remove_dir(state_dir.join("trees")).unwrap();
        let decoy_dir = root.join("decoy-trees");
        fs::create_dir(&decoy_dir).unwrap();
        symlink(&decoy_dir, state_dir.join("trees")).unwrap();
        let wal_file = state_dir.join("home.sqlite3-wal");
        fs::write(&wal_file, b"keep-wal-intact").unwrap();
        assert!(restore_backup(&state_dir, &valid_snap.path, &lock).is_err());
        assert_eq!(fs::read(&wal_file).unwrap(), b"keep-wal-intact");
        fs::remove_file(state_dir.join("trees")).unwrap();
        fs::create_dir(state_dir.join("trees")).unwrap();
        fs::set_permissions(state_dir.join("trees"), fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_file(&wal_file).unwrap();

        // 9. Read-only 0500 snapshot dir with 0400 home.sqlite3 restores cleanly
        //    without creating SQLite sidecars inside the snapshot directory.
        let ro_snap = root.join("snap-readonly");
        fs::create_dir(&ro_snap).unwrap();
        let ro_db = ro_snap.join("home.sqlite3");
        fs::copy(valid_snap.path.join("home.sqlite3"), &ro_db).unwrap();
        fs::set_permissions(&ro_db, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&ro_snap, fs::Permissions::from_mode(0o500)).unwrap();
        let ro_receipt = restore_backup(&state_dir, &ro_snap, &lock).unwrap();
        assert_eq!(ro_receipt.databases_restored, 1);
        assert!(!ro_snap.join("home.sqlite3-shm").exists());
        assert!(!ro_snap.join("home.sqlite3-wal").exists());
        fs::set_permissions(&ro_snap, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&ro_db, fs::Permissions::from_mode(0o600)).unwrap();

        // 10. Non-ASCII UTF-8 and URI-special characters in snapshot path restore cleanly.
        let utf8_snap = root.join("snap-josé-日本語-100%#? dir");
        fs::create_dir(&utf8_snap).unwrap();
        fs::set_permissions(&utf8_snap, fs::Permissions::from_mode(0o700)).unwrap();
        let utf8_db = utf8_snap.join("home.sqlite3");
        fs::copy(valid_snap.path.join("home.sqlite3"), &utf8_db).unwrap();
        fs::set_permissions(&utf8_db, fs::Permissions::from_mode(0o600)).unwrap();
        let utf8_receipt = restore_backup(&state_dir, &utf8_snap, &lock).unwrap();
        assert_eq!(utf8_receipt.databases_restored, 1);
        assert_eq!(
            utf8_receipt.home_id.as_deref(),
            Some("12345678-1234-4000-8000-123456789abd")
        );

        // 11. Unrelated SQLite database lacking home cloud_admission metadata is refused.
        let no_admit = root.join("snap-no-admission");
        fs::create_dir(&no_admit).unwrap();
        fs::set_permissions(&no_admit, fs::Permissions::from_mode(0o700)).unwrap();
        let no_admit_db = no_admit.join("home.sqlite3");
        {
            let conn = Connection::open(&no_admit_db).unwrap();
            conn.execute_batch("CREATE TABLE unrelated(x INTEGER);")
                .unwrap();
        }
        fs::set_permissions(&no_admit_db, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(matches!(
            restore_backup(&state_dir, &no_admit, &lock),
            Err(RestoreError::CorruptDatabase { .. })
        ));

        // Live state remains valid and intact.
        let conn = Connection::open_with_flags(
            state_dir.join("home.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let val: String = conn
            .query_row("SELECT v FROM kv WHERE k = 'live'", [], |row| row.get(0))
            .unwrap();
        assert_eq!(val, "intact");
    }
}
