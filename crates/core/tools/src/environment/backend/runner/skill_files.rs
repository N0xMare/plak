//! The skill-root read exception: regular files under a session's canonical
//! skill roots are readable even outside the workspace (spec 04 §2.1).
//!
//! The roots are canonical user skill directories that existed when the
//! session's tools were built; the project skill directory is inside the
//! workspace and never one of them. A path must name a root lexically, and its
//! canonical form must stay inside the same root, so a link never reads out of
//! the root.
//!
//! A local `read` and the runner's `read_skill_slice` answer share these
//! rules; the facade's read tool asks a runner for slices when it has one.

#[cfg(unix)]
use std::io::{Read as _, Seek as _};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

#[cfg(unix)]
use rustix::fs::{Mode, OFlags};

#[cfg(unix)]
use crate::{MAX_STANDARD_TEXT_BYTES, MAX_WORKSPACE_FILE_BYTES};
use crate::{ToolRuntimeError, ToolRuntimeErrorKind};

/// The file state pinned while a runner skill read collects its slices.
#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct SkillFileIdentity {
    device: u64,
    inode: u64,
    size: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
}

#[cfg(unix)]
fn file_identity(file: &std::fs::File) -> Result<SkillFileIdentity, ToolRuntimeError> {
    let metadata = file
        .metadata()
        .map_err(|_| refusal("skill file metadata could not be read".into()))?;
    Ok(SkillFileIdentity {
        device: metadata.dev(),
        inode: metadata.ino(),
        size: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
    })
}

/// The root an absolute, `..`-free path lexically names, if any.
pub fn containing_root<'a>(roots: &'a [PathBuf], path: &Path) -> Option<&'a Path> {
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
    {
        return None;
    }
    roots
        .iter()
        .map(PathBuf::as_path)
        .find(|root| path.starts_with(root) && path != *root)
}

/// Reads from the start of one skill file until `wanted_lines` lines are in
/// hand, the file ends, or the workspace file bound is reached, in the same
/// slices a workspace read takes. Returns the bytes and whether they reach EOF.
///
/// # Errors
/// Refuses paths outside `root`, escaping links and non-regular files.
#[cfg(unix)]
pub fn read_leading(
    root: &Path,
    path: &Path,
    wanted_lines: u64,
) -> Result<(Vec<u8>, bool), ToolRuntimeError> {
    let mut file = open_file(root, path)?;
    let shown = path.display();
    let mut bytes = Vec::new();
    let mut newlines = 0_u64;
    loop {
        let mut slice = Vec::new();
        let read = file
            .by_ref()
            .take(MAX_STANDARD_TEXT_BYTES)
            .read_to_end(&mut slice)
            .map_err(|_| refusal(format!("skill file could not be read: {shown}")))?;
        newlines += slice
            .iter()
            .fold(0_u64, |count, byte| count + u64::from(*byte == b'\n'));
        bytes.extend_from_slice(&slice);
        if (read as u64) < MAX_STANDARD_TEXT_BYTES {
            return Ok((bytes, true));
        }
        if newlines >= wanted_lines || bytes.len() as u64 >= MAX_WORKSPACE_FILE_BYTES {
            let mut probe = [0_u8; 1];
            let more = file
                .read(&mut probe)
                .map_err(|_| refusal(format!("skill file could not be read: {shown}")))?;
            return Ok((bytes, more == 0));
        }
    }
}

#[cfg(unix)]
fn open_file(root: &Path, path: &Path) -> Result<std::fs::File, ToolRuntimeError> {
    let shown = path.display();
    if containing_root(&[root.to_path_buf()], path).is_none() {
        return Err(refusal(format!(
            "path is outside the skills directory: {shown}"
        )));
    }
    let canonical = std::fs::canonicalize(path).map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => refusal(format!("path does not exist: {shown}")),
        std::io::ErrorKind::NotADirectory => {
            refusal(format!("a parent component is not a directory: {shown}"))
        }
        _ => refusal(format!("skill path could not be resolved: {shown}")),
    })?;
    if !canonical.starts_with(root) {
        return Err(refusal(format!(
            "path resolves outside the skills directory: {shown}"
        )));
    }
    // Only a regular file is opened, without following a link or blocking,
    // and the descriptor is checked again: a FIFO is refused, never read.
    let regular = |metadata: &std::fs::Metadata| -> Result<(), ToolRuntimeError> {
        if metadata.is_dir() {
            return Err(refusal(format!("path is a directory: {shown}")));
        }
        if !metadata.is_file() {
            return Err(refusal(format!("path is not a regular file: {shown}")));
        }
        Ok(())
    };
    let unopenable = || refusal(format!("skill path could not be opened: {shown}"));
    regular(&std::fs::symlink_metadata(&canonical).map_err(|_| unopenable())?)?;
    let file = std::fs::File::from(
        rustix::fs::open(
            &canonical,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC | OFlags::NOCTTY,
            Mode::empty(),
        )
        .map_err(|_| unopenable())?,
    );
    regular(&file.metadata().map_err(|_| unopenable())?)?;
    Ok(file)
}

/// Reads one bounded slice of a skill file from `offset`, whether it reaches
/// EOF, and the file state it was read under.
///
/// # Errors
/// Refuses paths outside `root`, escaping links, non-regular files and a
/// file that changes during the read.
#[cfg(unix)]
pub fn read_slice(
    root: &Path,
    path: &Path,
    offset: u64,
) -> Result<(Vec<u8>, bool, SkillFileIdentity), ToolRuntimeError> {
    if offset >= MAX_WORKSPACE_FILE_BYTES {
        return Err(refusal("skill read offset exceeds the file bound".into()));
    }
    let mut file = open_file(root, path)?;
    let identity = file_identity(&file)?;
    file.seek(std::io::SeekFrom::Start(offset))
        .map_err(|_| refusal("skill file could not be positioned".into()))?;
    let mut bytes = Vec::new();
    file.by_ref()
        .take(MAX_STANDARD_TEXT_BYTES.min(MAX_WORKSPACE_FILE_BYTES - offset))
        .read_to_end(&mut bytes)
        .map_err(|_| refusal("skill file could not be read".into()))?;
    let mut probe = [0_u8; 1];
    let complete = file
        .read(&mut probe)
        .map_err(|_| refusal("skill file could not be read".into()))?
        == 0;
    if file_identity(&file)? != identity {
        return Err(refusal("skill file changed during the read".into()));
    }
    Ok((bytes, complete, identity))
}

/// A host without a local filesystem reads skill files only on a runner.
///
/// # Errors
/// Always refuses.
#[cfg(not(unix))]
pub fn read_leading(
    _root: &Path,
    path: &Path,
    _wanted_lines: u64,
) -> Result<(Vec<u8>, bool), ToolRuntimeError> {
    Err(local_unsupported(path))
}

/// A host without a local filesystem serves no skill slices.
///
/// # Errors
/// Always refuses.
#[cfg(not(unix))]
pub fn read_slice(
    _root: &Path,
    path: &Path,
    _offset: u64,
) -> Result<(Vec<u8>, bool, SkillFileIdentity), ToolRuntimeError> {
    Err(local_unsupported(path))
}

#[cfg(not(unix))]
fn local_unsupported(path: &Path) -> ToolRuntimeError {
    refusal(format!(
        "skill files are read only on a runner on this host: {}",
        path.display()
    ))
}

fn refusal(message: String) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::WorkspacePolicy, message)
        .with_proven_no_effect(true)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
