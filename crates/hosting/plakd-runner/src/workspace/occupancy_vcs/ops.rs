//! Repository operations run synchronously on the runner’s blocking pool.

use std::collections::BTreeSet;

use super::{Path, SessionVcs, VcsError, detect_vcs};

/// A presence question the filesystem could not answer.
fn presence_unknown(path: &Path, error: &std::io::Error) -> VcsError {
    VcsError::mint_unavailable(format!(
        "{} could not be inspected ({})",
        path.display(),
        error.kind()
    ))
}

pub(crate) fn restore_copy_base(
    path: &Path,
    namespace: &str,
    agent: &str,
    base: &str,
) -> Result<(), VcsError> {
    let refs = [(super::copy_base_ref(namespace, agent), Some(base))];
    match SessionVcs::of_copy(path)? {
        SessionVcs::Git => super::pins::update(path, namespace, &refs, false),
        SessionVcs::Jj => {
            super::jj::pin_references(path, namespace, &refs, false)?;
            crate::workspace::git_redirect_fence::install_jj(path, base)
                .map(|_| ())
                .map_err(|error| VcsError::new(super::VcsErrorKind::RecoveryRequired, error))
        }
    }
}

/// Whether `path` exists. A path that cannot be inspected (permission,
/// I/O) is an error, never "absent".
pub(crate) fn path_exists(path: &Path) -> Result<bool, VcsError> {
    path.try_exists()
        .map_err(|error| presence_unknown(path, &error))
}

/// The directory names under the JJ copy root. A root that does not exist
/// lists nothing; one that cannot be read, or an entry that cannot be
/// inspected, is an error rather than an empty or shorter listing.
pub(crate) fn jj_copy_dirs(launch: &Path) -> Result<BTreeSet<String>, VcsError> {
    let root = launch.join(".plak/workspaces");
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BTreeSet::new());
        }
        Err(error) => return Err(presence_unknown(&root, &error)),
    };
    let mut dirs = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| presence_unknown(&root, &error))?;
        let path = entry.path();
        if !path
            .try_exists()
            .map_err(|error| presence_unknown(&path, &error))?
        {
            continue;
        }
        if let Ok(name) = entry.file_name().into_string() {
            dirs.insert(name);
        }
    }
    Ok(dirs)
}

pub(crate) fn history_left_base(path: &Path, base: &str, sealed: &str) -> Result<bool, VcsError> {
    match detect_vcs(path)? {
        SessionVcs::Jj => super::jj::history_left_base(path, base, sealed),
        SessionVcs::Git => Ok(false),
    }
}
