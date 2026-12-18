//! Occupancy git-redirect fence for minted child copies.
//!
//! Path tools are already contained by `plakous::tools::WorkspacePolicy`. Process
//! tools (`exec_command`, `run_terminal_command`, `Bash`) start an enrolled shell
//! inside that copy and can still `git -C <parent>` or `cd <parent> && git`.
//! This module installs a basename `git` shim under `{copy}/.plak/bin/git` so
//! the process PATH hits occupancy identity before `/usr/bin/git`.
//!
//! Isolation remains Host: explicit repository access through absolute Git or
//! a deliberately cleared discovery ceiling,
//! `git worktree add` outside the copy, and a hostile shim overwrite are
//! residual, not a VM. Login shells (`/bin/sh -l`) re-export the fence PATH
//! after profile scripts run.
//!
//! The git and jj shims under this module are `format!` templates (`include_str!`)
//! rendered byte-for-byte into the copy. A test compares each render with a frozen copy.

use std::ffi::OsStr;
use std::path::{Component, Path, PathBuf};

const FENCE_BIN: &str = ".plak/bin";
const GIT_SHIM_NAME: &str = "git";
const JJ_SHIM_NAME: &str = "jj";

/// True when `path` is under `{launch}/.plak/worktrees/{id}/` or
/// `{launch}/.plak/workspaces/{id}/`.
#[must_use]
pub fn is_minted_occupancy_copy(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor.parent().and_then(Path::file_name) == Some(OsStr::new(".plak"))
            && matches!(
                ancestor.file_name(),
                Some(name) if name == OsStr::new("worktrees") || name == OsStr::new("workspaces")
            )
    })
}

/// True for a minted JJ-copy layout, even if its `.jj` machinery disappeared.
#[must_use]
pub fn is_minted_jj_copy(path: &Path) -> bool {
    path.ancestors().any(|ancestor| {
        ancestor.file_name() == Some(OsStr::new("workspaces"))
            && ancestor.parent().and_then(Path::file_name) == Some(OsStr::new(".plak"))
    })
}

/// Writes `{copy}/.plak/bin/git` so process PATH can intercept basename `git`.
pub fn install(copy: &Path) -> Result<PathBuf, String> {
    let copy = canonicalize_or_normalize(copy);
    let bin = copy.join(FENCE_BIN);
    std::fs::create_dir_all(&bin).map_err(|error| format!("git fence bin: {error}"))?;
    let shim = bin.join(GIT_SHIM_NAME);
    let script = git_fence_body(&copy);
    write_executable(&shim, &script).map_err(|error| format!("git fence shim: {error}"))?;
    Ok(shim)
}

/// Publishes an executable by writing a sibling temp file and renaming it into
/// place.
///
/// Writing the shim path directly races any concurrent `fork`: the child
/// inherits the still-open write descriptor, and its `exec` of the shim fails
/// `ETXTBSY`. The rename target inode is never open for write, so it cannot.
fn write_executable(path: &Path, body: &str) -> std::io::Result<()> {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let stamp = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("shim")
        .to_owned();
    let temp = path.with_file_name(format!(".{name}.{}.{stamp}.tmp", std::process::id()));
    std::fs::write(&temp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o755))?;
    }
    match std::fs::rename(&temp, path) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            Err(error)
        }
    }
}

/// Writes `{copy}/.plak/bin/jj` so process PATH can intercept basename `jj`.
pub fn install_jj(copy: &Path, base: &str) -> Result<PathBuf, String> {
    if !matches!(base.len(), 40 | 64) || !base.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("jj copy base is not an exact commit identity".into());
    }
    let copy = canonicalize_or_normalize(copy);
    let bin = copy.join(FENCE_BIN);
    std::fs::create_dir_all(&bin).map_err(|error| format!("jj fence bin: {error}"))?;
    let shim = bin.join(JJ_SHIM_NAME);
    let script = jj_fence_body(&copy, base);
    write_executable(&shim, &script).map_err(|error| format!("jj fence shim: {error}"))?;
    Ok(shim)
}

fn git_fence_body(copy: &Path) -> String {
    if is_minted_jj_copy(copy) {
        return jj_copy_git_shim(discover_real_git().ok().as_deref());
    }
    discover_real_git().ok().as_deref().map_or_else(
        || "#!/bin/sh\nprintf 'Git CLI is not installed; native workspace operations remain available\\n' >&2\nexit 127\n".to_owned(),
        |real_git| shim_script(copy, real_git, &own_branch(copy)),
    )
}

/// Exact shim bodies recognized as Plak-managed on disk when reclaiming or
/// inspecting an occupancy copy: the current hardened shim plus the immediate
/// predecessor (cut 9k) shim so closed predecessor copies reclaim cleanly
/// without leaking or requiring a child reopen first. `install()` always
/// writes the current shim.
fn accepted_git_fence_bodies(copy: &Path) -> Vec<String> {
    let mut bodies = vec![git_fence_body(copy)];
    if !is_minted_jj_copy(copy)
        && let Ok(real_git) = discover_real_git()
    {
        bodies.push(prev_shim_script(copy, &real_git, &own_branch(copy)));
    }
    bodies
}

fn jj_fence_body(copy: &Path, base: &str) -> String {
    discover_real_jj().ok().as_deref().map_or_else(
        || "#!/bin/sh\nprintf 'JJ CLI is not installed\\n' >&2\nexit 127\n".to_owned(),
        |real_jj| jj_shim_script(copy, real_jj, base),
    )
}

/// An ignored directory is exempt only if every leaf is an exact minted fence.
/// Never follow links or exempt user content merely because it is under .plak.
pub fn ignored_path_is_managed(copy: &Path, relative: &Path, base: Option<&str>) -> bool {
    let bin = Path::new(FENCE_BIN);
    let Some(root) = bin.parent() else {
        return false;
    };
    for directory in [root, bin] {
        if !std::fs::symlink_metadata(copy.join(directory)).is_ok_and(|metadata| metadata.is_dir())
        {
            return false;
        }
    }
    if relative == root || relative == bin {
        return std::fs::read_dir(copy.join(relative)).is_ok_and(|entries| {
            entries.into_iter().all(|entry| {
                entry.is_ok_and(|entry| {
                    ignored_path_is_managed(copy, &relative.join(entry.file_name()), base)
                })
            })
        });
    }
    let Ok(canonical) = std::fs::canonicalize(copy) else {
        return false;
    };
    let accepted = if relative == bin.join(GIT_SHIM_NAME) {
        accepted_git_fence_bodies(&canonical)
    } else if relative == bin.join(JJ_SHIM_NAME) {
        let Some(base) = base else {
            return false;
        };
        vec![jj_fence_body(&canonical, base)]
    } else {
        return false;
    };
    let path = copy.join(relative);
    std::fs::symlink_metadata(&path).is_ok_and(|metadata| {
        metadata.is_file()
            && accepted
                .iter()
                .any(|expected| metadata.len() == expected.len() as u64)
    }) && std::fs::read(path)
        .is_ok_and(|bytes| accepted.iter().any(|expected| bytes == expected.as_bytes()))
}

/// True when `{root}/.plak/bin/git` or `{root}/.plak/bin/jj` exists so the process
/// backend should prepend that directory to PATH.
#[must_use]
pub fn shim_present(root: &Path) -> bool {
    let bin = root.join(FENCE_BIN);
    bin.join(GIT_SHIM_NAME).is_file() || bin.join(JJ_SHIM_NAME).is_file()
}

/// The process options a workspace rooted at the canonical `root` is served
/// with: a forked copy, or any root holding a shim, puts `.plak/bin` first on
/// PATH, and a JJ copy also stops repository discovery at its parent. `None`
/// for an ordinary checkout.
///
/// # Errors
///
/// Refuses a forked copy whose shim is missing.
pub fn process_options(
    root: &Path,
) -> Result<Option<plakous::tools::HostProcessOptions>, plakous::tools::ExecutionEnvironmentError> {
    let known_copy = is_minted_occupancy_copy(root);
    let shim = shim_present(root);
    if known_copy && !shim {
        return Err(plakous::tools::runner::copy_fence_refusal());
    }
    if !known_copy && !shim {
        return Ok(None);
    }
    plakous::tools::HostProcessOptions::new(Some(PathBuf::from(FENCE_BIN)))
        .map(|options| Some(options.with_discovery_ceiling(is_minted_jj_copy(root))))
}

fn canonicalize_or_normalize(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| normalize(path))
}

fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from("/")
    } else {
        out
    }
}

fn discover_real_git() -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.ends_with(".plak/bin") {
                continue;
            }
            let candidate = dir.join("git");
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    for candidate in [
        "/usr/bin/git",
        "/usr/local/bin/git",
        "/opt/homebrew/bin/git",
        "/bin/git",
    ] {
        let path = Path::new(candidate);
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
    }
    Err("real git executable was not found".into())
}

fn sh_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The real `jj`: `PLAK_TEST_JJ` when set, else `jj`, found on `PATH` outside
/// any fence directory unless it is already a path.
pub fn discover_real_jj() -> Result<PathBuf, String> {
    let name = std::env::var_os("PLAK_TEST_JJ")
        .filter(|name| !name.is_empty())
        .map_or_else(|| PathBuf::from("jj"), PathBuf::from);
    if name.components().count() > 1 {
        return Ok(name);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.ends_with(".plak/bin") {
                continue;
            }
            let candidate = dir.join(&name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
        let path = Path::new(dir).join(&name);
        if path.is_file() {
            return Ok(path);
        }
    }
    Err("real jj executable was not found".into())
}

fn jj_copy_git_shim(real_git: Option<&Path>) -> String {
    format!(
        include_str!("git_redirect_fence/jj_copy_git_shim.sh"),
        real_git = sh_single_quote(&real_git.map_or_default(|path| path.display().to_string()))
    )
}

fn jj_shim_script(allowed: &Path, real_jj: &Path, base: &str) -> String {
    format!(
        include_str!("git_redirect_fence/jj_shim.sh"),
        allowed = sh_single_quote(&allowed.display().to_string()),
        real_jj = sh_single_quote(&real_jj.display().to_string()),
        base_config = sh_single_quote(&format!("revset-aliases.\"plak_base()\"=\"{base}\"")),
        immutable_config = sh_single_quote(
            "revset-aliases.\"immutable_heads()\"=\"(all() ~ plak_base()+::) | (working_copies() ~ @)\""
        ),
        snapshot_config = sh_single_quote(&format!(
            "snapshot.auto-track=\"all() ~ ({})\"",
            super::occupancy_vcs::secret_fileset()
        )),
    )
}

/// `plak/<tree8>/<agent_id>` when the mint created that branch, and empty for a
/// detached snapshot. The branch ref is the record, not HEAD, so a child that
/// switches branch still owns the same name. Does not run git.
fn own_branch(copy: &Path) -> String {
    let Some(id) = copy.file_name().and_then(|name| name.to_str()) else {
        return String::new();
    };
    let Some(minted) = crate::workspace::occupancy_vcs::branch_of_copy_dir(id) else {
        return String::new();
    };
    if branch_ref_exists(copy, &minted) {
        minted
    } else {
        String::new()
    }
}

fn branch_ref_exists(copy: &Path, branch: &str) -> bool {
    let Some(common) = git_common_dir(copy) else {
        return false;
    };
    if common.join("refs/heads").join(branch).is_file() {
        return true;
    }
    let Ok(packed) = std::fs::read_to_string(common.join("packed-refs")) else {
        return false;
    };
    let needle = format!("refs/heads/{branch}");
    packed.lines().any(|line| {
        let line = line.trim();
        !line.is_empty()
            && !line.starts_with('#')
            && !line.starts_with('^')
            && line.split_whitespace().nth(1) == Some(needle.as_str())
    })
}

fn git_common_dir(copy: &Path) -> Option<PathBuf> {
    let git_dir = git_dir_of(copy)?;
    let commondir = git_dir.join("commondir");
    if let Ok(text) = std::fs::read_to_string(&commondir) {
        let raw = text.trim();
        if raw.is_empty() {
            return None;
        }
        let path = Path::new(raw);
        return Some(if path.is_absolute() {
            path.to_path_buf()
        } else {
            git_dir.join(path)
        });
    }
    Some(git_dir)
}

fn git_dir_of(copy: &Path) -> Option<PathBuf> {
    let git = copy.join(".git");
    if git.is_dir() {
        return Some(git);
    }
    let text = std::fs::read_to_string(&git).ok()?;
    let raw = text
        .lines()
        .find_map(|line| line.strip_prefix("gitdir:"))?
        .trim();
    if raw.is_empty() {
        return None;
    }
    let path = Path::new(raw);
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        copy.join(path)
    })
}

fn shim_script(allowed: &Path, real_git: &Path, own_branch: &str) -> String {
    format!(
        include_str!("git_redirect_fence/git_shim.sh"),
        allowed = sh_single_quote(&allowed.display().to_string()),
        real_git = sh_single_quote(&real_git.display().to_string()),
        own_branch = sh_single_quote(own_branch),
    )
}

fn prev_shim_script(allowed: &Path, real_git: &Path, own_branch: &str) -> String {
    format!(
        include_str!("git_redirect_fence/git_shim_prev.sh"),
        allowed = sh_single_quote(&allowed.display().to_string()),
        real_git = sh_single_quote(&real_git.display().to_string()),
        own_branch = sh_single_quote(own_branch),
    )
}

#[cfg(test)]
mod tests;
