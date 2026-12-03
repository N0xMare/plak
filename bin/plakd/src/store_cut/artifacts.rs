//! Artifact evidence for the stopped cut, not permission to replay a job.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use plakous::model::{BranchId, SessionId};
use rusqlite::{Connection, OpenFlags};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::{CliResult, artifact, frame, io_error, refuse, sql};

#[derive(Debug, Eq, PartialEq, Serialize)]
pub(super) struct Inventory {
    jobs: Summary,
    session_logs: Summary,
    deleted_artifacts: Summary,
}

pub(super) fn validate_source_entries(original: &Path) -> CliResult<Vec<String>> {
    let mut retained = Vec::new();
    for path in directory(original, 0o022)? {
        let entry = name(&path)?;
        // 9p's store admission and runtime bootstrap leave these rollback
        // copies in the old key. They are not inputs to the transfer.
        let rollback_copy = matches!(
            entry,
            "product.pre-revision-39.sqlite3"
                | "product.pre-revision-40.sqlite3"
                | "subagents.pre-revision-11.sqlite3"
                | "subagents.pre-revision-12.sqlite3"
                | "runtime.pre-codec-bootstrap.sqlite3"
                | "runtime.pre-codec-bootstrap.sqlite3-wal"
                | "runtime.pre-codec-bootstrap.sqlite3-shm"
        );
        let directory = [
            "jobs",
            "sessions",
            "deleted-artifacts",
            "custody-hosts",
            "runtime.sqlite3-holders",
        ]
        .contains(&entry);
        let file = entry == "host.lock"
            || super::FILES.iter().any(|db| {
                entry == *db
                    || entry
                        .strip_prefix(db)
                        .is_some_and(|suffix| ["-wal", "-shm", "-journal"].contains(&suffix))
            });
        let metadata = fs::symlink_metadata(&path).map_err(io_error)?;
        if !(directory && metadata.is_dir() || (file || rollback_copy) && metadata.is_file())
            || metadata.uid() != rustix::process::geteuid().as_raw()
            || metadata.mode() & if rollback_copy { 0o077 } else { 0o022 } != 0
            || rollback_copy && metadata.nlink() != 1
        {
            return Err(refuse(
                "unrecognized or unsafe entry in the source state key",
            ));
        }
        if rollback_copy {
            retained.push(entry.to_owned());
        }
    }
    Ok(retained)
}

pub(super) fn inventory(original: &Path) -> CliResult<Inventory> {
    validate_source_entries(original)?;
    collect(original, None, 0o022)
}

pub(super) fn verify_candidate(candidate: &Path) -> CliResult<Inventory> {
    collect(candidate, None, 0o077)
}

pub(super) fn copy(original: &Path, candidate: &Path) -> CliResult<Inventory> {
    let inventory = collect(original, Some(candidate), 0o022)?;
    for directory in ["jobs", "sessions", "deleted-artifacts"].map(|name| candidate.join(name)) {
        if directory.is_dir() {
            fs::File::open(directory)
                .and_then(|file| file.sync_all())
                .map_err(io_error)?;
        }
    }
    Ok(inventory)
}

impl Inventory {
    pub(super) fn bytes(&self) -> u64 {
        self.jobs
            .bytes
            .saturating_add(self.session_logs.bytes)
            .saturating_add(self.deleted_artifacts.bytes)
    }
}

// The predecessor's logs may be 0644 below its private home. Staging never
// changes those bytes or modes, but it creates private candidate members.
fn collect(original: &Path, candidate: Option<&Path>, forbidden_mode: u32) -> CliResult<Inventory> {
    let mut jobs = InventoryBuilder::default();
    for session in directory(&original.join("jobs"), forbidden_mode)? {
        let session_name = name(&session)?;
        if !canonical::<SessionId>(session_name) {
            return Err(refuse("unknown job output session directory"));
        }
        for output in directory(&session, forbidden_mode)? {
            let output_name = name(&output)?;
            if job_branch(output_name).is_none() {
                return Err(refuse("unknown job output file layout"));
            }
            let identity = format!("{session_name}/{output_name}");
            let dest = candidate.map(|root| root.join("jobs").join(&identity));
            jobs.add(&output, &identity, dest.as_deref(), forbidden_mode)?;
        }
        if let Some(root) = candidate {
            let copied = root.join("jobs").join(session_name);
            if copied.is_dir() {
                fs::File::open(copied)
                    .and_then(|file| file.sync_all())
                    .map_err(io_error)?;
            }
        }
    }
    let mut session_logs = InventoryBuilder::default();
    for log in directory(&original.join("sessions"), forbidden_mode)? {
        let file = name(&log)?;
        if let Some(id) = file.strip_suffix(".events.jsonl")
            && canonical::<uuid::Uuid>(id)
        {
            let dest = candidate.map(|root| root.join("sessions").join(file));
            session_logs.add(&log, file, dest.as_deref(), forbidden_mode)?;
        } else if !log_index(file) {
            return Err(refuse("unknown session log file layout"));
        }
    }
    let mut deleted_artifacts = InventoryBuilder::default();
    for entry in directory(&original.join("deleted-artifacts"), forbidden_mode)? {
        let file = name(&entry)?;
        if !file
            .strip_suffix(".json")
            .is_some_and(canonical::<uuid::Uuid>)
        {
            return Err(refuse("invalid deleted-artifact inventory name"));
        }
        // Decode the same inventory format consumed by doctor and prune.
        if !crate::home::state_artifacts::valid_deleted_artifact(&artifact::read(
            &entry,
            artifact::LIMIT,
        )?) {
            return Err(refuse("invalid deleted-artifact inventory"));
        }
        let dest = candidate.map(|root| root.join("deleted-artifacts").join(file));
        deleted_artifacts.add(&entry, file, dest.as_deref(), forbidden_mode)?;
    }
    Ok(Inventory {
        jobs: jobs.finish(),
        session_logs: session_logs.finish(),
        deleted_artifacts: deleted_artifacts.finish(),
    })
}

/// Tie retained auxiliary bytes to the sealed authority. An output from a
/// deleted branch is historical evidence only; it must not reopen a job.
pub(super) fn verify_owners(original: &Path, runtime: &Path, product: &Path) -> CliResult<()> {
    let read = |path| {
        Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(sql)
    };
    let runtime = read(runtime)?;
    let product = read(product)?;
    let mut job = runtime
        .prepare(
            "SELECT EXISTS(SELECT 1 FROM branches WHERE session_id=?1 AND branch_id=?2)
             OR EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1)",
        )
        .map_err(sql)?;
    for session in directory(&original.join("jobs"), 0o022)? {
        let session_name = name(&session)?;
        for output in directory(&session, 0o022)? {
            let branch = job_branch(name(&output)?)
                .ok_or_else(|| refuse("invalid retained job output name"))?;
            if !job
                .query_row([session_name, branch], |row| row.get::<_, bool>(0))
                .map_err(sql)?
            {
                return Err(refuse(
                    "retained job output has no runtime branch or deletion evidence",
                ));
            }
        }
    }
    let mut root = product
        .prepare(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1)
             OR EXISTS(SELECT 1 FROM identity_bindings WHERE owner_session_id=?1)",
        )
        .map_err(sql)?;
    let mut child = runtime
        .prepare(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE session_id=?1)
             OR EXISTS(SELECT 1 FROM delete_tombstones WHERE session_id=?1)",
        )
        .map_err(sql)?;
    for log in directory(&original.join("sessions"), 0o022)? {
        if let Some(id) = name(&log)?.strip_suffix(".events.jsonl")
            && !root
                .query_row([id], |row| row.get::<_, bool>(0))
                .map_err(sql)?
            && !child
                .query_row([id], |row| row.get::<_, bool>(0))
                .map_err(sql)?
        {
            return Err(refuse(
                "retained event log has no session identity evidence",
            ));
        }
    }
    Ok(())
}

#[derive(Default)]
struct InventoryBuilder {
    count: u64,
    bytes: u64,
    digest: Sha256,
}

impl InventoryBuilder {
    fn add(
        &mut self,
        path: &Path,
        identity: &str,
        destination: Option<&Path>,
        forbidden_mode: u32,
    ) -> CliResult<()> {
        let mut file = artifact::open(path)?;
        let before = file.metadata().map_err(io_error)?;
        if !before.is_file()
            || before.nlink() != 1
            || before.uid() != rustix::process::geteuid().as_raw()
            || before.mode() & forbidden_mode != 0
        {
            return Err(refuse("retained artifact is not a private owned file"));
        }
        let (bytes, hash) = if let Some(destination) = destination {
            let parent = destination
                .parent()
                .ok_or_else(|| refuse("artifact parent is missing"))?;
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(io_error)?;
            let mut output = super::create(destination)?;
            let evidence = artifact::hash_reader(&mut file, before.len(), &mut output)?;
            output.sync_all().map_err(io_error)?;
            evidence
        } else {
            artifact::hash_reader(&mut file, before.len(), &mut io::sink())?
        };
        let after = file.metadata().map_err(io_error)?;
        if bytes != before.len()
            || after.len() != before.len()
            || after.modified().map_err(io_error)? != before.modified().map_err(io_error)?
        {
            return Err(refuse("retained artifact changed during the stopped cut"));
        }
        self.count += 1;
        self.bytes = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| refuse("artifact byte count overflow"))?;
        frame(&mut self.digest, identity.as_bytes());
        frame(&mut self.digest, &bytes.to_be_bytes());
        frame(&mut self.digest, hash.as_bytes());
        Ok(())
    }

    fn finish(self) -> Summary {
        Summary {
            files: self.count,
            bytes: self.bytes,
            sha256: artifact::hex_digest(&self.digest.finalize()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, Serialize)]
struct Summary {
    files: u64,
    bytes: u64,
    sha256: String,
}

fn directory(path: &Path, forbidden_mode: u32) -> CliResult<Vec<PathBuf>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
        Ok(metadata)
            if metadata.is_dir()
                && metadata.uid() == rustix::process::geteuid().as_raw()
                && metadata.mode() & forbidden_mode == 0 => {}
        Ok(_) => {
            return Err(refuse(
                "retained artifact directory has unsafe owner or mode",
            ));
        }
    }
    let mut files = fs::read_dir(path)
        .map_err(io_error)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(io_error)?;
    files.sort_unstable();
    Ok(files)
}

fn name(path: &Path) -> CliResult<&str> {
    path.file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| refuse("invalid artifact name"))
}

fn canonical<T: std::str::FromStr + std::fmt::Display>(text: &str) -> bool {
    text.parse::<T>().is_ok_and(|id| id.to_string() == text)
}

fn job_branch(file: &str) -> Option<&str> {
    let (identity, owner) = file.strip_suffix(".log")?.rsplit_once('-')?;
    let (branch, number) = identity.rsplit_once("-p")?;
    (owner.len() == 16
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && number.parse::<u32>().is_ok_and(|n| n.to_string() == number)
        && canonical::<BranchId>(branch))
    .then_some(branch)
}

fn log_index(file: &str) -> bool {
    if let Some(id) = file.strip_suffix(".events.count.json") {
        return canonical::<uuid::Uuid>(id);
    }
    file.strip_prefix('.')
        .and_then(|name| name.strip_suffix(".tmp"))
        .and_then(|name| name.split_once(".event-count."))
        .is_some_and(|(session, nonce)| {
            canonical::<uuid::Uuid>(session) && canonical::<uuid::Uuid>(nonce)
        })
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn stopped_artifact_inventory_tracks_outputs_and_logs_but_not_indexes() {
        const ID: &str = "10000000-0000-4000-8000-000000000000";
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("jobs").join(ID);
        let logs = root.path().join("sessions");
        let tombstones = root.path().join("deleted-artifacts");
        let private_dir = || {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
        };
        private_dir().create(&output).unwrap();
        private_dir().create(&logs).unwrap();
        private_dir().create(&tombstones).unwrap();
        let tombstone = tombstones.join(format!("{ID}.json"));
        let bytes = br#"{"launch":"/synthetic","worktrees":[],"references":[]}"#;
        fs::write(&tombstone, bytes).unwrap();
        let output = output.join(format!("{ID}-p2-a1a1a1a1a1a1a1a1.log"));
        let log = logs.join(format!("{ID}.events.jsonl"));
        for path in [&output, &log] {
            super::super::create(path)
                .unwrap()
                .write_all(b"123456")
                .unwrap();
        }
        let before = inventory(root.path()).unwrap();
        assert_eq!((before.jobs.files, before.session_logs.files), (1, 1));
        assert_eq!(before.deleted_artifacts.files, 1);
        let index = logs.join(format!("{ID}.events.count.json"));
        fs::write(index, b"derived index").unwrap();
        assert_eq!(inventory(root.path()).unwrap(), before);
        let candidate = tempfile::tempdir().unwrap();
        assert_eq!(copy(root.path(), candidate.path()).unwrap(), before);
        assert_eq!(inventory(candidate.path()).unwrap(), before);
        assert_eq!(
            fs::read(
                candidate
                    .path()
                    .join("deleted-artifacts")
                    .join(tombstone.file_name().unwrap())
            )
            .unwrap(),
            bytes
        );
        let unexpected = root.path().join("unrecognized");
        fs::write(&unexpected, b"do not silently drop").unwrap();
        assert!(inventory(root.path()).is_err());
        fs::remove_file(unexpected).unwrap();
        assert_eq!(
            fs::read_dir(candidate.path().join("sessions"))
                .unwrap()
                .count(),
            1
        );
        fs::write(&output, b"abcdef").unwrap();
        assert_ne!(inventory(root.path()).unwrap().jobs, before.jobs);
        fs::remove_file(&output).unwrap();
        symlink(&log, &output).unwrap();
        assert!(inventory(root.path()).is_err());
    }
}
