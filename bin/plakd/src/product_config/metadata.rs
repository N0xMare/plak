use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::home::paths::PlakPaths;

/// File identity detects atomic replacement; change time also catches an edit
/// that preserves the original size and restores its modification time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct FileStamp {
    identity: (u64, u64),
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl From<&Metadata> for FileStamp {
    fn from(file: &Metadata) -> Self {
        Self {
            identity: (file.dev(), file.ino()),
            size: file.len(),
            modified: (file.mtime(), file.mtime_nsec()),
            changed: (file.ctime(), file.ctime_nsec()),
        }
    }
}

pub(crate) fn file_stamp(path: &Path) -> io::Result<Option<FileStamp>> {
    match fs::metadata(path) {
        Ok(file) => Ok(Some(FileStamp::from(&file))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) type ConfigSources = Vec<(PathBuf, Option<FileStamp>)>;

/// Watch all of the loader's inputs, not just the opt-in key: an invalid
/// template or a newly trusted overlay can change whether the load succeeds.
pub(crate) fn config_sources(paths: &PlakPaths) -> io::Result<ConfigSources> {
    let mut files = Vec::new();
    stamp(&mut files, paths.config_file())?;
    stamp_templates(&mut files, &paths.user_agents_dir())?;
    if let Some(project) = paths.project_home() {
        stamp(&mut files, paths.trusted_projects_file())?;
        stamp(&mut files, project.join("config.toml"))?;
        stamp_templates(&mut files, &project.join("agents"))?;
    }
    files.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    Ok(files)
}

fn stamp(files: &mut ConfigSources, path: PathBuf) -> io::Result<()> {
    let version = file_stamp(&path)?;
    files.push((path, version));
    Ok(())
}

fn stamp_templates(files: &mut ConfigSources, dir: &Path) -> io::Result<()> {
    stamp(files, dir.to_owned())?;
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let path = entry?.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "toml")
        {
            stamp(files, path)?;
        }
    }
    Ok(())
}
