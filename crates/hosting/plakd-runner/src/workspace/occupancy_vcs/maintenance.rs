//! Explicit maintenance over an owner's recorded physical artifact names.

use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

pub use super::{candidate_ref, candidate_refs, copy_base_ref, digest_text};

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
    // On case-insensitive filesystems, path.join("target") may resolve Target.
    if !std::fs::read_dir(path)
        .map_err(|_| VcsError::mint_unavailable("target entry inspection failed"))?
        .any(|entry| entry.is_ok_and(|entry| entry.file_name().as_bytes() == b"target"))
    {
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

fn contains_repository(path: &Path) -> std::io::Result<bool> {
    for entry in std::fs::read_dir(path)? {
        let entry = entry?;
        if entry.file_name().as_bytes() == b".git"
            || entry.file_type()?.is_dir() && contains_repository(&entry.path())?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A read-only changes probe; callers retain unresolved work on probe failure.
pub fn dirty(path: &Path) -> Result<bool, VcsError> {
    match super::SessionVcs::of_copy(path)? {
        // The conservative occupancy probe is not an export coverage proof.
        // Keep an unresolved native checkout as an inert reference.
        super::SessionVcs::Jj => Err(VcsError::mint_unavailable(
            "read-only JJ changes inspection unavailable",
        )),
        super::SessionVcs::Git => {
            Ok(!git(path, &["status", "--porcelain", "--untracked-files=all"])?.is_empty())
        }
    }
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

/// Validates exact registered worktrees and refs; returns whether each copy
/// has uncommitted changes. No repository mutation occurs here.
pub fn inspect(
    launch: &Path,
    worktrees: &[PathBuf],
    references: &[String],
) -> Result<Vec<bool>, VcsError> {
    let git_copy = worktrees
        .iter()
        .any(|path| matches!(super::SessionVcs::of_copy(path), Ok(super::SessionVcs::Git)));
    let jj_copy = worktrees
        .iter()
        .any(|path| matches!(super::SessionVcs::of_copy(path), Ok(super::SessionVcs::Jj)));
    if jj_copy || (matches!(super::detect_vcs(launch), Ok(super::SessionVcs::Jj)) && !git_copy) {
        return Err(VcsError::mint_unavailable(
            "JJ artifacts retained: read-only ownership and reachability inspection unavailable",
        ));
    }
    let registrations = git(launch, &["worktree", "list", "--porcelain", "-z"])?;
    let launch_head = git(launch, &["rev-parse", "HEAD"])?;
    let launch_head = String::from_utf8_lossy(&launch_head).trim().to_owned();
    let mut dirty = Vec::new();
    for path in worktrees {
        let parent = path
            .parent()
            .ok_or_else(|| VcsError::mint_unavailable("invalid worktree path"))?;
        if parent != launch.join(".plak/worktrees") && parent != launch.join(".plak/workspaces") {
            return Err(VcsError::mint_unavailable(
                "refusing worktree outside its recorded launch repository",
            ));
        }
        for ancestor in [launch.join(".plak"), parent.to_path_buf(), path.clone()] {
            match std::fs::symlink_metadata(&ancestor) {
                Ok(metadata) if metadata.file_type().is_symlink() => {
                    return Err(VcsError::mint_unavailable("refusing linked worktree path"));
                }
                Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                    return Err(VcsError::mint_unavailable(error.to_string()));
                }
                _ => {}
            }
        }
        let registered = registrations
            .split(|byte| *byte == 0)
            .any(|field| field == format!("worktree {}", path.display()).as_bytes());
        if path.exists() && !registered {
            return Err(VcsError::mint_unavailable(format!(
                "unregistered directory retained: {}",
                path.display()
            )));
        }
        dirty.push(if path.exists() {
            let count = git(
                path,
                &["rev-list", "--count", "HEAD", "--not", &launch_head],
            )?;
            if String::from_utf8_lossy(&count).trim() != "0" {
                return Err(VcsError::mint_unavailable(format!(
                    "UNADOPTED COMMITS; worktree retained: {}",
                    path.display()
                )));
            }
            let status = git(
                path,
                &[
                    "status",
                    "--porcelain",
                    "-z",
                    "--untracked-files=all",
                    "--ignored=matching",
                ],
            )?;
            let mut changed = false;
            for entry in status
                .split(|byte| *byte == 0)
                .filter(|entry| !entry.is_empty())
            {
                if let Some(ignored) = entry.strip_prefix(b"!! ") {
                    let relative = Path::new(std::ffi::OsStr::from_bytes(ignored));
                    if !crate::workspace::git_redirect_fence::ignored_path_is_managed(
                        path, relative, None,
                    ) {
                        let what = if crate::workspace::git_redirect_fence::is_fence_path(relative)
                        {
                            crate::workspace::git_redirect_fence::FENCE_NOT_INSTALLED
                        } else {
                            "ignored files"
                        };
                        return Err(VcsError::mint_unavailable(format!(
                            "{what}; worktree retained: {} ({})",
                            path.display(),
                            relative.display()
                        )));
                    }
                } else {
                    changed = true;
                }
            }
            changed
        } else {
            false
        });
    }
    inspect_references(launch, worktrees, references, &registrations)?;
    Ok(dirty)
}

fn inspect_references(
    launch: &Path,
    worktrees: &[PathBuf],
    references: &[String],
    registrations: &[u8],
) -> Result<(), VcsError> {
    for reference in references {
        if !reference.starts_with("refs/heads/plak/") && !reference.starts_with("refs/plak/") {
            return Err(VcsError::mint_unavailable("refusing non-Plak reference"));
        }
        git(launch, &["check-ref-format", reference])?;
        // A clean status says nothing about committed but unlanded work.
        let exists = git_query(launch, &["show-ref", "--verify", "--quiet", reference])
            .map_err(|error| VcsError::mint_unavailable(error.to_string()))?;
        if exists.status.success() {
            let count = git(launch, &["rev-list", "--count", reference, "--not", "HEAD"])?;
            if String::from_utf8_lossy(&count).trim() != "0" {
                return Err(VcsError::mint_unavailable(format!(
                    "UNADOPTED COMMITS; reference retained: {reference}"
                )));
            }
        } else if exists.status.code() != Some(1) {
            return Err(VcsError::mint_unavailable("cannot inspect owned reference"));
        }

        let mut checkout = None;
        for field in registrations.split(|byte| *byte == 0) {
            if let Some(path) = field.strip_prefix(b"worktree ") {
                checkout = Some(String::from_utf8_lossy(path).into_owned());
            }
            if field == format!("branch {reference}").as_bytes()
                && checkout.as_ref().is_some_and(|checkout| {
                    !worktrees
                        .iter()
                        .any(|path| path.to_string_lossy() == checkout.as_str())
                })
            {
                return Err(VcsError::mint_unavailable(format!(
                    "reference is checked out outside the selected worktrees; retained: {reference}"
                )));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
