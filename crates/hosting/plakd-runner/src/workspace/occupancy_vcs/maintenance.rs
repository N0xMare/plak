//! Explicit maintenance over an owner's recorded physical artifact names.

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;

use super::{ReclamationRefusal, VcsError, git_query};

/// A normal seal omits secrets and ignored content. Never delete those bytes
/// merely because a checkout is idle. Only exact minted fences and the local
/// build cache are disposable; uncertainty retains the entire checkout.
pub fn check_reclaimable(path: &Path, sealed: Option<&super::VcsSnapshot>) -> Result<(), VcsError> {
    if super::SessionVcs::of_copy(path)? == super::SessionVcs::Jj {
        return super::jj::check_reclaimable(path, sealed);
    }
    let index = git(path, &["ls-files", "--stage", "-z"])?;
    if index
        .split(|byte| *byte == 0)
        .any(|entry| entry.starts_with(b"160000 "))
    {
        return Err(VcsError::reclamation_refused(
            ReclamationRefusal::StaticCoverage,
            "submodule contents are not covered by normal sealing; workspace retained",
        ));
    }
    let names = git(
        path,
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
    )?;
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let text = String::from_utf8_lossy(name);
        if text.ends_with('/') || super::is_secret_git_path(&text) {
            return Err(VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                "secret content is not covered by normal sealing; workspace retained",
            ));
        }
    }
    let ignored = git(
        path,
        &[
            "ls-files",
            "-z",
            "--others",
            "--ignored",
            "--exclude-standard",
        ],
    )?;
    for name in ignored
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        if name.ends_with(b"/") {
            return Err(VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                "nested repository content is not covered by normal sealing; workspace retained",
            ));
        }
        let relative = Path::new(std::ffi::OsStr::from_bytes(name));
        if super::is_secret_git_path(&String::from_utf8_lossy(name)) {
            return Err(VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                "ignored secret content is not covered by normal sealing; workspace retained",
            ));
        }
        if relative.starts_with("target")
            || crate::workspace::git_redirect_fence::ignored_path_is_managed(path, relative, None)
        {
            continue;
        }
        if crate::workspace::git_redirect_fence::is_fence_path(relative) {
            return Err(VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                format!(
                    "{}; workspace retained",
                    crate::workspace::git_redirect_fence::FENCE_NOT_INSTALLED
                ),
            ));
        }
        return Err(VcsError::reclamation_refused(
            ReclamationRefusal::StaticCoverage,
            "ignored content is not covered by normal sealing; workspace retained",
        ));
    }
    if has_exact_target_entry(path)? {
        let target = path.join("target");
        if let Ok(meta) = std::fs::symlink_metadata(&target)
            && (meta.file_type().is_symlink()
                || (meta.file_type().is_dir()
                    && contains_repository(&target).map_err(|_| {
                        VcsError::mint_unavailable("nested repository inspection failed")
                    })?))
        {
            return Err(VcsError::reclamation_refused(
                ReclamationRefusal::StaticCoverage,
                "nested repository or linked target is not covered by normal sealing; workspace retained",
            ));
        }
    }
    // A staged version that differs from the working tree is independent work.
    // A normal seal captures only the working tree, not that second version.
    let staged = git(path, &["diff", "--cached", "--name-only", "-z"])?;
    let unstaged = git(path, &["diff", "--name-only", "-z"])?;
    if staged
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .any(|name| unstaged.split(|byte| *byte == 0).any(|other| other == name))
    {
        return Err(VcsError::reclamation_refused(
            ReclamationRefusal::StaticCoverage,
            "independent staged content is not covered by normal sealing; workspace retained",
        ));
    }
    if let Some(sealed) = sealed
        && super::snapshot(path, "reclaim-check")?.content != sealed.content
    {
        return Err(VcsError::reclamation_refused(
            ReclamationRefusal::ChangedAfterSeal,
            "workspace changed after sealing; workspace retained",
        ));
    }
    Ok(())
}

/// Removes only the exact root build cache after proving every leaf disposable.
/// The caller has fenced the copy with a reclamation intent and stopped its jobs.
pub fn trim_disposable_target(path: &Path) -> Result<bool, VcsError> {
    if !has_exact_target_entry(path)? {
        return Ok(false);
    }
    let target = path.join("target");
    let Ok(metadata) = std::fs::symlink_metadata(&target) else {
        return Ok(false);
    };
    if !metadata.file_type().is_dir() || super::SessionVcs::of_copy(path)? != super::SessionVcs::Git
    {
        return Ok(false);
    }
    if contains_repository(&target)
        .map_err(|_| VcsError::mint_unavailable("nested repository inspection failed"))?
    {
        return Ok(false);
    }
    if !git(path, &["ls-files", "--cached", "-z", "--", "target"])?.is_empty()
        || !git(
            path,
            &[
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z",
                "--",
                "target",
            ],
        )?
        .is_empty()
    {
        return Ok(false);
    }
    // Root ignore proof alone is insufficient: negation rules can retain leaves.
    git(path, &["check-ignore", "-q", "--", "target/"])?;
    let ignored = git(
        path,
        &[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "-z",
            "--",
            "target",
        ],
    )?;
    if ignored.split(|byte| *byte == 0).any(|name| {
        name.ends_with(b"/") || super::is_secret_git_path(&String::from_utf8_lossy(name))
    }) {
        return Ok(false);
    }
    // remove_dir_all does not follow directory symlinks, including nested ones.
    std::fs::remove_dir_all(target)
        .map_err(|_| VcsError::mint_unavailable("disposable target trim failed"))?;
    Ok(true)
}

/// Exact-case check so case-insensitive filesystems do not match `Target` as `target`.
fn has_exact_target_entry(path: &Path) -> Result<bool, VcsError> {
    let entries = std::fs::read_dir(path)
        .map_err(|_| VcsError::mint_unavailable("target entry inspection failed"))?;
    for entry in entries {
        let entry =
            entry.map_err(|_| VcsError::mint_unavailable("target entry inspection failed"))?;
        if entry.file_name().as_bytes() == b"target" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contains_repository(path: &Path) -> std::io::Result<bool> {
    if super::is_bare_git_dir(path) {
        return Ok(true);
    }
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if matches!(entry.file_name().as_bytes(), b".git" | b".jj")
            || entry.file_type()?.is_dir() && contains_repository(&entry.path())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn git(launch: &Path, args: &[&str]) -> Result<Vec<u8>, VcsError> {
    let output =
        git_query(launch, args).map_err(|error| VcsError::mint_unavailable(error.to_string()))?;
    if !output.status.success() {
        return Err(VcsError::mint_unavailable(
            String::from_utf8_lossy(&output.stderr).into_owned(),
        ));
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests;
