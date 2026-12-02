//! Artifact evidence for the stopped cut, not permission to replay a job.

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use plakous::model::{BranchId, SessionId};
use serde::Serialize;
use sha2::{Digest as _, Sha256};

use super::{CliResult, artifact, frame, io_error, private_directory, refuse};

#[derive(Debug, Eq, PartialEq, Serialize)]
pub(super) struct Inventory {
    jobs: Summary,
    session_logs: Summary,
}

pub(super) fn inventory(original: &Path) -> CliResult<Inventory> {
    let mut jobs = InventoryBuilder::default();
    for session in directory(&original.join("jobs"))? {
        let session_name = name(&session)?;
        if !canonical::<SessionId>(session_name) {
            return Err(refuse("unknown job output session directory"));
        }
        private_directory(&session)?;
        for output in directory(&session)? {
            let output_name = name(&output)?;
            if !job_name(output_name) {
                return Err(refuse("unknown job output file layout"));
            }
            jobs.add(&output, &format!("{session_name}/{output_name}"))?;
        }
    }
    let mut session_logs = InventoryBuilder::default();
    for log in directory(&original.join("sessions"))? {
        let file = name(&log)?;
        if let Some(id) = file.strip_suffix(".events.jsonl")
            && canonical::<uuid::Uuid>(id)
        {
            session_logs.add(&log, file)?;
        } else if !log_index(file) {
            return Err(refuse("unknown session log file layout"));
        }
    }
    Ok(Inventory {
        jobs: jobs.finish(),
        session_logs: session_logs.finish(),
    })
}

#[derive(Default)]
struct InventoryBuilder {
    count: u64,
    bytes: u64,
    digest: Sha256,
}

impl InventoryBuilder {
    fn add(&mut self, path: &Path, identity: &str) -> CliResult<()> {
        let mut file = artifact::open(path)?;
        let before = file.metadata().map_err(io_error)?;
        if !before.is_file()
            || before.nlink() != 1
            || before.uid() != rustix::process::geteuid().as_raw()
            || before.mode() & 0o077 != 0
        {
            return Err(refuse("retained artifact is not a private owned file"));
        }
        let (bytes, hash) = artifact::hash_reader(&mut file, before.len(), &mut io::sink())?;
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

fn directory(path: &Path) -> CliResult<Vec<PathBuf>> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(io_error(error)),
        Ok(_) => private_directory(path)?,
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

fn job_name(file: &str) -> bool {
    let Some((identity, owner)) = file
        .strip_suffix(".log")
        .and_then(|name| name.rsplit_once('-'))
    else {
        return false;
    };
    let Some((branch, number)) = identity.rsplit_once("-p") else {
        return false;
    };
    owner.len() == 16
        && owner
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && number.parse::<u32>().is_ok_and(|n| n.to_string() == number)
        && canonical::<BranchId>(branch)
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
    use std::os::unix::fs::{DirBuilderExt as _, symlink};

    use super::*;

    #[test]
    fn stopped_artifact_inventory_tracks_outputs_and_logs_but_not_indexes() {
        const ID: &str = "10000000-0000-4000-8000-000000000000";
        let root = tempfile::tempdir().unwrap();
        let output = root.path().join("jobs").join(ID);
        let logs = root.path().join("sessions");
        let private_dir = || {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder
        };
        private_dir().create(&output).unwrap();
        private_dir().create(&logs).unwrap();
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
        let index = logs.join(format!("{ID}.events.count.json"));
        fs::write(index, b"derived index").unwrap();
        assert_eq!(inventory(root.path()).unwrap(), before);
        fs::write(&output, b"abcdef").unwrap();
        assert_ne!(inventory(root.path()).unwrap().jobs, before.jobs);
        fs::remove_file(&output).unwrap();
        symlink(&log, &output).unwrap();
        assert!(inventory(root.path()).is_err());
    }
}
