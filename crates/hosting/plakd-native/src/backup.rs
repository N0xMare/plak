//! Atomic SQLite state snapshots with bounded retention and pre-migration
//! backup triggers.
//!
//! Snapshots copy ONLY actor SQLite state (`home.sqlite3`,
//! `trees/<id>.sqlite3`, `lines/<id>/{line,session}.sqlite3`) plus an optional
//! exported `settings.json`. Secret files (keys, tokens, cookie keys) are NEVER
//! copied into backups.

use std::fs::{self, File};
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OpenFlags};

use crate::io_file::{ensure_private_dir, reject_unsafe_path, write_private};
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
    Write(#[from] plakous::auth::private_fs::WriteError),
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
}
