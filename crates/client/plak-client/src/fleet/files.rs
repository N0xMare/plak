//! Staging keeps an interrupted download out of the published manifest.
use crate::{Error, Result};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;

// O_NOFOLLOW | O_NONBLOCK differs by ABI. Never block on
// an archive supplied as a FIFO, even if substituted during the open.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const OPEN_FLAGS: i32 = 0x2_0000 | 0x800;
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const OPEN_FLAGS: i32 = 0x8000 | 0x800;
#[cfg(target_os = "macos")]
const OPEN_FLAGS: i32 = 0x100 | 0x4;

#[allow(clippy::needless_pass_by_value, reason = "map_err adapter")]
fn file_error(e: io::Error) -> Error {
    Error::Config(format!("fleet archive: {e}"))
}

pub(super) fn directory(path: &Path) -> Result<File> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(path)
        .map_err(file_error)?;
    if !dir.metadata().map_err(file_error)?.is_dir() {
        return Err(Error::Config("expected a real archive directory".into()));
    }
    Ok(dir)
}

fn make_private(dir: &File) -> Result<()> {
    if dir.metadata().map_err(file_error)?.permissions().mode() & 0o7777 != 0o700 {
        dir.set_permissions(fs::Permissions::from_mode(0o700))
            .map_err(file_error)?;
    }
    Ok(())
}

fn private_directory(path: &Path) -> Result<File> {
    create_directory(path)?;
    let dir = directory(path)?;
    make_private(&dir)?;
    Ok(dir)
}

const MAX_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn read(path: &Path) -> Result<Vec<u8>> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(OPEN_FLAGS)
        .open(path)
        .map_err(file_error)?;
    let metadata = file.metadata().map_err(file_error)?;
    if !metadata.is_file() {
        return Err(Error::Config("expected a regular archive file".into()));
    }
    let too_large = || Error::Config("archive file exceeds 32 MiB".into());
    if metadata.len() > MAX_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    if file
        .take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(file_error)? as u64
        > MAX_BYTES
    {
        return Err(too_large());
    }
    Ok(bytes)
}

// Dropped after the staging directory. Never recursively remove a destination
// or remove one that was already there when the export started.
struct Target<'a> {
    path: &'a Path,
    created: bool,
}
impl Drop for Target<'_> {
    fn drop(&mut self) {
        if self.created {
            let _ = fs::remove_dir(self.path);
        }
    }
}

fn create_directory(path: &Path) -> Result<bool> {
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(file_error(e)),
    }
}

pub(super) struct Stage<'a> {
    temp: tempfile::TempDir,
    target: Target<'a>,
    root: File,
    files: Vec<String>,
    force: bool,
}
impl<'a> Stage<'a> {
    pub(super) fn new(target: &'a Path, force: bool) -> Result<Self> {
        if let Some(parent) = target.parent() {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)
                .map_err(file_error)?;
        }
        let guard = Target {
            path: target,
            created: create_directory(target)?,
        };
        let root = directory(target)?;
        root.try_lock()
            .map_err(|_| Error::Config("archive directory is locked".into()))?;
        if !force && target.read_dir().map_err(file_error)?.next().is_some() {
            return Err(Error::Config(
                "archive directory is not empty; use --force".into(),
            ));
        }
        make_private(&root)?;
        let temp = tempfile::tempdir_in(target).map_err(file_error)?;
        private_directory(&temp.path().join("sessions"))?;
        Ok(Self {
            target: guard,
            root,
            temp,
            files: Vec::new(),
            force,
        })
    }
    pub(super) fn write(&mut self, name: &str, bytes: &[u8]) -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(OPEN_FLAGS)
            .open(self.temp.path().join(name))
            .map_err(file_error)?;
        file.write_all(bytes)
            .and_then(|()| file.sync_all())
            .map_err(file_error)?;
        self.files.push(name.to_owned());
        Ok(())
    }
    pub(super) fn publish(mut self) -> Result<()> {
        let sessions = private_directory(&self.target.path.join("sessions"))?;
        for name in &self.files {
            match self.target.path.join(name).symlink_metadata() {
                Ok(meta) if self.force && meta.is_file() => (),
                Err(e) if e.kind() == io::ErrorKind::NotFound => (),
                _ => return Err(Error::Config("refusing to replace archive entry".into())),
            }
        }
        for name in self.files {
            fs::rename(self.temp.path().join(&name), self.target.path.join(name))
                .map_err(file_error)?;
        }
        self.target.created = false;
        sessions
            .sync_all()
            .and_then(|()| self.root.sync_all())
            .map_err(file_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn bounded_reads_and_exclusive_staging() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("oversized");
        File::create(&path).unwrap().set_len(MAX_BYTES + 1).unwrap();
        assert!(read(&path).unwrap_err().to_string().contains("32 MiB"));
        let stage = Stage::new(temp.path(), true).unwrap();
        assert!(
            Stage::new(temp.path(), false)
                .err()
                .unwrap()
                .to_string()
                .contains("locked")
        );
        drop(stage);
    }

    #[test]
    fn publishing_refuses_links_even_with_force_and_leaves_other_files_alone() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("backup");
        fs::create_dir(&dir).unwrap();
        let other = dir.join("other");
        fs::write(&other, "original").unwrap();
        assert!(Stage::new(&dir, false).is_err());
        let manifest = dir.join("manifest.json");
        symlink(&other, &manifest).unwrap();
        let publish = || {
            let mut stage = Stage::new(&dir, true).unwrap();
            stage.write("manifest.json", b"replacement").unwrap();
            stage.publish()
        };
        assert!(publish().is_err());
        fs::remove_file(&manifest).unwrap();
        fs::write(&manifest, "old").unwrap();
        publish().unwrap();
        assert_eq!(fs::read_to_string(&manifest).unwrap(), "replacement");
        assert_eq!(fs::read_to_string(other).unwrap(), "original");
        let alias = root.path().join("alias");
        symlink(&dir, &alias).unwrap();
        assert!(Stage::new(&alias, true).is_err());
    }
}
