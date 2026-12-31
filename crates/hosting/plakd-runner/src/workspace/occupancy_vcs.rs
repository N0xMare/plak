//! Git worktree and jj workspace mint/seal/adopt.
//!
//! Session VCS prefers JJ wherever `.jj/` exists, colocated or not.
//! Probe-fail is `mint_unavailable`.
//! The host drives mint/discard; models do not prelude `git worktree add` or
//! `jj workspace add`. Both backends drive bounded CLI subprocesses: `jj` for
//! JJ repositories and `git` otherwise.
//!
//! The one primitive is [`snapshot`]: it computes the base at
//! mint, the candidate at seal, and the target at adopt. Every operation in
//! this module is expected to run with the tree mutex **released**; nothing
//! here touches `ProductAgentTree`, and nothing here names a topology type:
//! failures are [`VcsError`], which the tree converts.
//!
//! The runner dispatches each admitted request on a blocking worker.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[cfg(test)]
use sha2::{Digest, Sha256};

pub(crate) mod clone;
pub(crate) mod contained;
pub(crate) mod folder;
mod git;
mod jj;
pub mod maintenance;
mod mint;
mod names;
mod namespace;
mod ops;
mod pins;
pub(crate) mod refresh;
pub(crate) mod transfer;

pub(crate) use git::capture_output;
pub use git::git_query;
#[cfg(test)]
use git::{
    FALLBACK_EMAIL, GIT_QUERY_TIMEOUT, STDERR_EXCERPT_BYTES, git_command, git_text, output_within,
    parse_merge_tree_conflicts, stderr_excerpt, strip_git_environment,
};
use git::{
    GIT_WRITE_TIMEOUT, ensure_plak_mint_excludes, git_adopt, git_ahead_behind, git_branch, git_run,
    git_run_within, git_snapshot, git_worktree_dirty, git_worktree_registered,
    git_worktree_registered_within, reclaim_orphan_worktree, unmint_git_dest,
};
pub(super) use git::{is_secret_git_path, secret_fileset};
#[cfg(test)]
use jj::jj_detached_copy;
use jj::{jj_adopt, jj_ahead_behind, jj_snapshot, jj_workspace_dirty};
pub use jj::{jj_copy_is_over_candidate, jj_diverged_from_base};
pub use mint::run_mint_hook;
#[cfg(test)]
use mint::run_mint_hook_bounded;
use mint::{mint_git_worktree, mint_jj_workspace};
pub use names::{branch_of_copy_dir, copy_names};
pub(crate) use ops::{history_left_base, jj_copy_dirs, path_exists, restore_copy_base};

pub use plakd_wire_types::topology::ConflictPath;
use plakd_wire_types::topology::WorkspaceMode;
pub use plakd_wire_types::vcs::{
    ADOPT_RECEIPT_FILE_LIMIT, AdoptFailure, AdoptLanding, AdoptRequest, BundleFacts, ChangeKind,
    ChangedPath, MintRequest, MintedCopy, ReclamationRefusal, RefreshApplied, RefreshPlan,
    RefreshPreparation, RefreshRequest, VcsError, VcsErrorKind, VcsSnapshot,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionVcs {
    Git,
    Jj,
}

/// Only the leaf's parent and grandparent identify a minted copy.
pub fn copy_layout_kind(path: &Path) -> Option<SessionVcs> {
    let parent = path.parent()?;
    if path.file_name().is_none() || parent.parent()?.file_name()? != ".plak" {
        return None;
    }
    match parent.file_name()?.to_str()? {
        "worktrees" => Some(SessionVcs::Git),
        "workspaces" => Some(SessionVcs::Jj),
        _ => None,
    }
}

impl SessionVcs {
    /// The copy's directory decides the backend. `.plak/worktrees/` is git and
    /// `.plak/workspaces/` is jj even after the launch checkout is colocated.
    /// The layout is the leaf's grandparent and parent, not an earlier
    /// `.plak` directory the path happens to contain. Anything else is
    /// [`detect_vcs`].
    pub fn of_copy(path: &Path) -> Result<Self, VcsError> {
        if let Some(kind) = copy_layout_kind(path) {
            return Ok(kind);
        }
        detect_vcs(path)
    }
}

pub fn detect_vcs(launch: &Path) -> Result<SessionVcs, VcsError> {
    if launch.join(".jj").exists() {
        Ok(SessionVcs::Jj)
    } else if launch.join(".git").exists() {
        Ok(SessionVcs::Git)
    } else {
        Err(VcsError::mint_unavailable(
            "launch checkout has no git or jj identity",
        ))
    }
}

/// `snapshot(path) -> { commit, content, change_id }`.
///
/// git: a temp index seeded from `git rev-parse --git-path index` (**not**
/// `.git/index`, which is the wrong file inside a worktree), `git add -A`, the
/// secret unstage, `write-tree`, `commit-tree`. The working copy, the real
/// index, and `HEAD` are all left exactly as they were.
pub fn snapshot(path: &Path, label: &str) -> Result<VcsSnapshot, VcsError> {
    match detect_target_vcs(path)? {
        SessionVcs::Git => git_snapshot(path, label),
        SessionVcs::Jj => jj_snapshot(path),
    }
}

/// A fork or snapshot copy of the parent's state. The base is
/// the parent's `snapshot`, so the copy starts byte-identical to what the
/// parent had — no dirty-file copy, and no launch-vs-parent HEAD mismatch.
/// Mints a copy over an explicit base, or over the parent's live state.
///
/// A base is what a `spawn_agent` `inputs` entry means: the child
/// starts from a sealed candidate, not from whatever its parent's checkout
/// happens to hold now. It is the candidate's own snapshot, so the copy's merge
/// base is the candidate and a later adopt is still three-way.
pub fn mint_worktree_from(request: &MintRequest<'_>) -> Result<MintedCopy, VcsError> {
    match detect_vcs(request.launch)? {
        SessionVcs::Git => mint_git_worktree(request),
        SessionVcs::Jj => mint_jj_workspace(request),
    }
}

/// Seals `child_path` into a candidate: snapshot the copy and,
/// on git, pin the commit under `refs/plak/<namespace>/candidates/<candidate_id>` so
/// discarding the worktree and its `plak/<tree8>/<agent_id>` branch cannot orphan it. JJ
/// pins the exact commit in its Git store under the same ref namespace.
pub fn seal_candidate(
    child_path: &Path,
    namespace: &str,
    candidate_id: &str,
    base_commit: &str,
) -> Result<VcsSnapshot, VcsError> {
    let vcs = SessionVcs::of_copy(child_path)?;
    if vcs == SessionVcs::Jj {
        return jj::seal(child_path, namespace, candidate_id, base_commit);
    }
    if copy_layout_kind(child_path).is_some() {
        git::require_copy_root(child_path)?;
    }
    let namespace_guard = {
        let output = git_query(child_path, &["rev-parse", "--git-common-dir"])
            .map_err(|error| VcsError::seal_failed(error.to_string()))?;
        if !output.status.success() {
            return Err(VcsError::seal_failed(
                "cannot locate namespace ownership directory",
            ));
        }
        let common = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        namespace::reserve(&child_path.join(common), namespace)?
    };
    let sealed = git_snapshot(child_path, candidate_id)?;
    drop(namespace_guard);
    let refs = [
        (
            candidate_ref(namespace, candidate_id),
            Some(sealed.commit.as_str()),
        ),
        (
            candidate_base_ref(namespace, candidate_id),
            Some(base_commit),
        ),
    ];
    pins::update(
        child_path,
        namespace,
        &refs,
        candidate_id.starts_with("failed-"),
    )?;
    Ok(sealed)
}

/// The ref a sealed candidate is pinned by, so the commit survives until the
/// candidate record is collected or its unadopted work is explicitly discarded.
#[must_use]
pub fn candidate_ref(namespace: &str, candidate_id: &str) -> String {
    format!(
        "refs/plak/{}/candidates/{candidate_id}",
        namespace.get(..16).unwrap_or(namespace)
    )
}

/// All refs owned by a retained candidate record, including landing provenance.
#[must_use]
pub fn candidate_refs(namespace: &str, candidate_id: &str) -> [String; 4] {
    [
        candidate_ref(namespace, candidate_id),
        candidate_base_ref(namespace, candidate_id),
        pins::reference(namespace, "adopted", &format!("{candidate_id}-before")),
        pins::reference(namespace, "adopted", &format!("{candidate_id}-after")),
    ]
}

pub fn candidate_base_ref(namespace: &str, candidate_id: &str) -> String {
    pins::reference(namespace, "candidate-bases", candidate_id)
}

/// Ref retaining the base of one live copy independently of its input record.
#[must_use]
pub fn copy_base_ref(namespace: &str, agent: &str) -> String {
    pins::reference(namespace, "bases", agent)
}

pub fn reserve_candidate_namespace(common: &Path, digest: &str) -> Result<std::fs::File, VcsError> {
    namespace::reserve(common, digest)
}

pub fn reserve_copy_namespace(common: &Path, digest: &str) -> Result<std::fs::File, VcsError> {
    namespace::reserve_prefix(common, digest)
}

pub(super) fn verify_existing_copy_namespace_within(
    common: &Path,
    digest: &str,
    deadline: std::time::Instant,
) -> Result<std::fs::File, VcsError> {
    namespace::verify_existing_owner_within(common, digest, deadline)
}

/// Acquires an exclusive `flock` before `deadline` without blocking past it.
/// Returns `Ok(true)` when acquired or `Ok(false)` if `deadline` elapsed.
pub(super) fn lock_exclusive_until(
    file: &std::fs::File,
    deadline: std::time::Instant,
) -> std::io::Result<bool> {
    use rustix::fs::{FlockOperation, flock};
    use rustix::io::Errno;

    let mut poll = std::time::Duration::from_millis(1);
    loop {
        match flock(file, FlockOperation::NonBlockingLockExclusive) {
            Ok(()) => return Ok(true),
            Err(Errno::WOULDBLOCK | Errno::INTR) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Ok(false);
                }
                std::thread::sleep(poll.min(remaining));
                poll = (poll * 2).min(std::time::Duration::from_millis(10));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Whether `dir` has the layout of a bare Git repository (`HEAD` file plus
/// `objects/` and `refs/` or `reftable/` subdirectories, without following symlinks).
pub(super) fn is_bare_git_dir(dir: &Path) -> bool {
    let is_file = |name: &str| {
        std::fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.file_type().is_file())
    };
    let is_dir = |name: &str| {
        std::fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.file_type().is_dir())
    };
    is_file("HEAD") && is_dir("objects") && (is_dir("refs") || is_dir("reftable"))
}

pub fn copy_namespace_owner(common: &Path, dir: &str) -> Result<(String, String), VcsError> {
    let (tree8, agent) = names::copy_parts(dir).ok_or_else(|| {
        VcsError::mint_unavailable("unrecognized copy identity; artifacts retained")
    })?;
    Ok((namespace::owner(common, tree8)?, agent.to_owned()))
}

/// Drops the pin `seal_candidate` placed when the snapshot turned out not to
/// diverge from its base and no candidate is recorded. Without
/// this the tree reports `candidate: null` while the ref still exists (live
/// 2026-09-08 D-B). The JJ backend removes the same private Git ref.
pub fn unpin_candidate(
    child_path: &Path,
    namespace: &str,
    candidate_id: &str,
) -> Result<(), VcsError> {
    let refs = candidate_refs(namespace, candidate_id).map(|reference| (reference, None));
    match SessionVcs::of_copy(child_path)? {
        SessionVcs::Git => pins::update(child_path, namespace, &refs, false),
        SessionVcs::Jj => jj::pin_references(child_path, namespace, &refs, false),
    }
}

/// Three-way landing of a sealed candidate into `target_path`.
/// Git updates target files; JJ squashes into and checks out the working-copy commit.
/// Neither backend changes child files.
pub fn adopt_candidate(request: &AdoptRequest<'_>) -> Result<AdoptLanding, AdoptFailure> {
    let AdoptRequest {
        target_path,
        child_path,
        ..
    } = *request;
    match detect_target_vcs(target_path) {
        Ok(SessionVcs::Git) => git_adopt(request),
        Ok(SessionVcs::Jj) if matches!(SessionVcs::of_copy(child_path), Ok(SessionVcs::Git)) => {
            Err(AdoptFailure::Unavailable(
                "git candidate into a jj target: not yet supported".to_owned(),
            ))
        }
        Ok(SessionVcs::Jj) => jj_adopt(request),
        Err(error) => Err(AdoptFailure::Unavailable(error.detail)),
    }
}

/// Waits for `child` (spawned as its own process group) until `timeout`.
/// `Ok(None)` means the ceiling passed: the whole group was killed and reaped,
/// so nothing it started outlives the call.
fn wait_bounded(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    wait_bounded_while(child, timeout, || true)
}

fn wait_bounded_while(
    child: &mut std::process::Child,
    timeout: std::time::Duration,
    within_budget: impl Fn() -> bool,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    let group = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let started = std::time::Instant::now();
    let mut poll = std::time::Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if started.elapsed() >= timeout || !within_budget() {
            if let Some(group) = group {
                let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Ok(None);
        }
        std::thread::sleep(poll);
        poll = (poll * 2).min(std::time::Duration::from_millis(10));
    }
}

/// Presence of a verified physical copy directory under `{launch}/.plak/{subdir}/{id}`.
pub(super) enum CopyPresence {
    /// The copy directory does not exist (nor does a symlink in its place).
    Absent(PathBuf),
    /// A real, non-symlink directory strictly inside non-symlink `.plak/{subdir}`.
    Dir(PathBuf),
}

/// Verifies that `path` addresses `{launch}/.plak/{subdir}/{id}` without
/// traversing any symlink below `launch` (at `.plak`, `.plak/{subdir}`, or `{id}`).
pub(super) fn verified_copy_path(
    launch: &Path,
    subdir: &str,
    id: &str,
    path: &Path,
) -> Result<CopyPresence, VcsError> {
    let recovery = |detail: &str| VcsError::new(VcsErrorKind::RecoveryRequired, detail);
    let launch_real = launch
        .canonicalize()
        .map_err(|_| recovery("launch checkout could not be resolved; retained"))?;
    let expected_name = std::ffi::OsStr::new(id);
    let expected_subdir = std::ffi::OsStr::new(subdir);
    let expected_plak = std::ffi::OsStr::new(".plak");
    let path_launch = path
        .file_name()
        .filter(|name| *name == expected_name)
        .and_then(|_| path.parent())
        .filter(|parent| parent.file_name() == Some(expected_subdir))
        .and_then(Path::parent)
        .filter(|grandparent| grandparent.file_name() == Some(expected_plak))
        .and_then(Path::parent)
        .ok_or_else(|| recovery("copy path is outside .plak copy layout; retained"))?;
    if path_launch.canonicalize().ok().as_ref() != Some(&launch_real) {
        return Err(recovery(
            "copy path does not belong to the launch checkout; retained",
        ));
    }
    let plak_dir = launch_real.join(".plak");
    let root_dir = plak_dir.join(subdir);
    let expected = root_dir.join(id);
    for (dir, label) in [
        (
            &plak_dir,
            "copy parent .plak is redirected or not a directory; retained",
        ),
        (
            &root_dir,
            "copy root is redirected or not a directory; retained",
        ),
    ] {
        match std::fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(CopyPresence::Absent(expected));
            }
            Ok(_) | Err(_) => return Err(recovery(label)),
        }
    }
    match std::fs::symlink_metadata(&expected) {
        Ok(meta) if meta.is_dir() => Ok(CopyPresence::Dir(expected)),
        Ok(_) => Err(recovery(
            "copy path is a symlink or not a directory; retained",
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(CopyPresence::Absent(expected))
        }
        Err(_) => Err(recovery("copy path could not be inspected; retained")),
    }
}

/// Removes everything inside `root` except an optional top-level entry (such as
/// `.git` or `.jj`) without following symlinks and within `deadline`. Keeping
/// the metadata entry until last preserves ownership proof if deletion fails
/// partway through.
pub(super) fn remove_dir_contents_except(
    root: &Path,
    keep_top_entry: Option<&std::ffi::OsStr>,
    deadline: std::time::Instant,
) -> Result<(), VcsError> {
    let recovery = |detail: String| VcsError::new(VcsErrorKind::RecoveryRequired, detail);
    let check_budget = || {
        if std::time::Instant::now() >= deadline {
            Err(VcsError::new(
                VcsErrorKind::RecoveryRequired,
                "copy directory removal exceeded its time budget; retained",
            ))
        } else {
            Ok(())
        }
    };
    check_budget()?;
    if !std::fs::symlink_metadata(root).is_ok_and(|meta| meta.is_dir()) {
        return Err(recovery(
            "copy directory disappeared or became a symlink during removal".into(),
        ));
    }
    // Post-order stack: `(path, children_expanded, is_root)`.
    let mut stack = vec![(root.to_path_buf(), false, true)];
    while let Some((dir, expanded, is_root)) = stack.pop() {
        check_budget()?;
        if expanded {
            if !is_root {
                std::fs::remove_dir(&dir)
                    .map_err(|error| recovery(format!("remove copy subdirectory: {error}")))?;
            }
            continue;
        }
        if !std::fs::symlink_metadata(&dir).is_ok_and(|meta| meta.is_dir()) {
            return Err(recovery(
                "copy subdirectory became a symlink during removal".into(),
            ));
        }
        stack.push((dir.clone(), true, is_root));
        let entries = std::fs::read_dir(&dir)
            .map_err(|error| recovery(format!("list copy directory: {error}")))?;
        for entry in entries {
            check_budget()?;
            let entry =
                entry.map_err(|error| recovery(format!("read copy directory entry: {error}")))?;
            if is_root && keep_top_entry.is_some_and(|keep| entry.file_name().as_os_str() == keep) {
                continue;
            }
            let entry_path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|error| recovery(format!("inspect copy entry: {error}")))?;
            if kind.is_dir() {
                stack.push((entry_path, false, false));
            } else {
                std::fs::remove_file(&entry_path)
                    .map_err(|error| recovery(format!("remove copy entry: {error}")))?;
            }
        }
    }
    Ok(())
}

/// Removes a verified directory and all of its contents without following
/// symlinks, within `deadline`.
pub(super) fn remove_dir_within(dir: &Path, deadline: std::time::Instant) -> Result<(), VcsError> {
    remove_dir_contents_except(dir, None, deadline)?;
    if std::time::Instant::now() >= deadline {
        return Err(VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "copy directory removal exceeded its time budget; retained",
        ));
    }
    std::fs::remove_dir(dir).map_err(|error| {
        VcsError::new(
            VcsErrorKind::RecoveryRequired,
            format!("remove copy directory: {error}"),
        )
    })
}

enum CopyGitMarker {
    Absent,
    OwnedWorktree {
        admin_dir: PathBuf,
        admin_exists: bool,
    },
    Foreign,
}

fn read_small_regular_file(path: &Path) -> Option<String> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read as _;

    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    if file.take(4097).read_to_end(&mut bytes).is_err() || bytes.len() > 4096 {
        return None;
    }
    String::from_utf8(bytes).ok()
}

/// Inspects `{expected}/.git` without following symlinks to prove whether it is
/// a worktree pointer targeting `{common_real}/worktrees/<name>` for `expected`
/// itself. When the admin directory still exists, its `gitdir` back-pointer
/// must resolve to `{expected}/.git`; when Git already dropped the admin
/// directory after an earlier removal step, the admin directory name must
/// match `expected`'s own basename (`id` or `<id><ascii_digits>`).
fn inspect_copy_git_marker(expected: &Path, common_real: &Path) -> CopyGitMarker {
    let marker = expected.join(".git");
    match std::fs::symlink_metadata(&marker) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return CopyGitMarker::Absent,
        Ok(meta) if meta.is_file() => {}
        _ => return CopyGitMarker::Foreign,
    }
    let Some(text) = read_small_regular_file(&marker) else {
        return CopyGitMarker::Foreign;
    };
    let Some(target) = text
        .trim_end_matches(['\r', '\n'])
        .strip_prefix("gitdir: ")
        .filter(|target| !target.is_empty())
    else {
        return CopyGitMarker::Foreign;
    };
    let Some(resolved) = normalize_without_symlinks(&expected.join(target)) else {
        return CopyGitMarker::Foreign;
    };
    let Some(wt_name) = resolved.file_name().and_then(std::ffi::OsStr::to_str) else {
        return CopyGitMarker::Foreign;
    };
    let under_worktrees = resolved
        .parent()
        .filter(|parent| parent.file_name() == Some(std::ffi::OsStr::new("worktrees")))
        .and_then(Path::parent)
        .is_some_and(|common| common == common_real);
    if !under_worktrees {
        return CopyGitMarker::Foreign;
    }
    match std::fs::symlink_metadata(&resolved) {
        Ok(meta) if meta.is_dir() => {
            let Some(back_text) = read_small_regular_file(&resolved.join("gitdir")) else {
                return CopyGitMarker::Foreign;
            };
            let back_target = back_text.trim_end_matches(['\r', '\n']);
            if back_target.is_empty() {
                return CopyGitMarker::Foreign;
            }
            if normalize_without_symlinks(&resolved.join(back_target)).as_deref()
                == Some(marker.as_path())
            {
                CopyGitMarker::OwnedWorktree {
                    admin_dir: resolved,
                    admin_exists: true,
                }
            } else {
                CopyGitMarker::Foreign
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let Some(expected_id) = expected.file_name().and_then(std::ffi::OsStr::to_str) else {
                return CopyGitMarker::Foreign;
            };
            let matches_name = wt_name
                .strip_prefix(expected_id)
                .is_some_and(|suffix| suffix.bytes().all(|byte| byte.is_ascii_digit()));
            if matches_name {
                CopyGitMarker::OwnedWorktree {
                    admin_dir: resolved,
                    admin_exists: false,
                }
            } else {
                CopyGitMarker::Foreign
            }
        }
        _ => CopyGitMarker::Foreign,
    }
}

fn git_ref_exists_within(
    launch: &Path,
    reference: &str,
    timeout: std::time::Duration,
) -> Result<bool, VcsError> {
    let output = git::git_query_within(
        launch,
        &["show-ref", "--verify", "--quiet", reference],
        timeout,
    )
    .map_err(|_| {
        VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "copy ownership pin could not be inspected; retained",
        )
    })?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "copy ownership pin state is uncertain; retained",
        )),
    }
}

/// Lexically resolves an absolute path, refusing any existing component that is
/// a symlink. Allows missing trailing components (e.g., a deleted admin dir).
fn normalize_without_symlinks(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut at = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                if !at.pop() {
                    return None;
                }
            }
            std::path::Component::CurDir => continue,
            _ => at.push(part),
        }
        match std::fs::symlink_metadata(&at) {
            Ok(meta) if meta.is_symlink() => return None,
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    Some(at)
}

/// Unmints the copy. `refs/plak/*/candidates/*` is deliberately untouched: the
/// worktree and its `plak/<tree8>/<agent_id>` branch go, the sealed commit stays reachable
/// through its pin.
pub fn unmint_copy(launch: &Path, path: &Path, namespace: &str) -> Result<(), VcsError> {
    unmint_copy_within(launch, path, namespace, GIT_WRITE_TIMEOUT)
}

fn unmint_copy_within(
    launch: &Path,
    path: &Path,
    namespace: &str,
    budget: std::time::Duration,
) -> Result<(), VcsError> {
    let deadline = std::time::Instant::now() + budget;
    let remaining = || -> Result<std::time::Duration, VcsError> {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            Err(VcsError::new(
                VcsErrorKind::RecoveryRequired,
                "workspace unmint exceeded its time budget; retained",
            ))
        } else {
            Ok(left)
        }
    };
    let agent_id = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| VcsError::mint_unavailable("workspace path has no identity"))?;
    let branch = branch_of_copy_dir(agent_id)
        .ok_or_else(|| VcsError::mint_unavailable("unrecognized copy directory; retained"))?;
    let (tree8, logical_agent) = names::copy_parts(agent_id)
        .ok_or_else(|| VcsError::mint_unavailable("invalid copy identity"))?;
    if namespace.get(..8) != Some(tree8) {
        return Err(VcsError::mint_unavailable(
            "copy belongs to another tree; retained",
        ));
    }
    let kind = copy_layout_kind(path).ok_or_else(|| {
        VcsError::mint_unavailable("copy path is outside .plak copy layout; retained")
    })?;
    remaining()?;
    match kind {
        SessionVcs::Jj => {
            jj::forget_within(launch, path, namespace, deadline)?;
        }
        SessionVcs::Git => {
            let common = pins::common_within(launch, remaining()?)?;
            let _namespace_guard =
                verify_existing_copy_namespace_within(&common, namespace, deadline)?;
            let common_real = common.canonicalize().map_err(|_| {
                VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    "Git common directory could not be resolved; retained",
                )
            })?;
            let presence = verified_copy_path(launch, "worktrees", agent_id, path)?;
            let expected = match &presence {
                CopyPresence::Absent(path) | CopyPresence::Dir(path) => path.as_path(),
            };
            let base_ref = pins::reference(namespace, "bases", logical_agent);
            pins::check_name(&base_ref)?;
            let has_base_pin = git_ref_exists_within(launch, &base_ref, remaining()?)?;
            let registered = git_worktree_registered_within(launch, expected, remaining()?)?;
            match presence {
                CopyPresence::Dir(ref dir) => {
                    if !has_base_pin {
                        return Err(VcsError::new(
                            VcsErrorKind::RecoveryRequired,
                            "copy directory has no Plak ownership pin; retained",
                        ));
                    }
                    match inspect_copy_git_marker(dir, &common_real) {
                        CopyGitMarker::Foreign => {
                            return Err(VcsError::new(
                                VcsErrorKind::RecoveryRequired,
                                "copy directory holds foreign git metadata; retained",
                            ));
                        }
                        CopyGitMarker::Absent => {
                            return Err(VcsError::new(
                                VcsErrorKind::RecoveryRequired,
                                "copy directory has no .git worktree marker; retained",
                            ));
                        }
                        CopyGitMarker::OwnedWorktree {
                            admin_dir,
                            admin_exists,
                        } => {
                            if registered && !admin_exists {
                                return Err(VcsError::new(
                                    VcsErrorKind::RecoveryRequired,
                                    "Git worktree registration disagrees with copy .git pointer; retained",
                                ));
                            }
                            // Unregister first (keeping `admin_dir/gitdir` until last inside
                            // `admin_dir`) so a partial directory deletion never leaves a
                            // gutted copy registered as live.
                            if admin_exists {
                                remove_dir_contents_except(
                                    &admin_dir,
                                    Some(std::ffi::OsStr::new("gitdir")),
                                    deadline,
                                )?;
                                remaining()?;
                                std::fs::remove_file(admin_dir.join("gitdir")).map_err(|_| {
                                    VcsError::new(
                                        VcsErrorKind::RecoveryRequired,
                                        "worktree admin gitdir could not be removed",
                                    )
                                })?;
                                std::fs::remove_dir(&admin_dir).map_err(|_| {
                                    VcsError::new(
                                        VcsErrorKind::RecoveryRequired,
                                        "worktree admin directory could not be removed",
                                    )
                                })?;
                                let _ = std::fs::remove_dir(common_real.join("worktrees"));
                            }
                            if git_worktree_registered_within(launch, dir, remaining()?)? {
                                return Err(VcsError::new(
                                    VcsErrorKind::RecoveryRequired,
                                    "Git worktree registration remains before directory removal",
                                ));
                            }
                            // Delete directory contents keeping `{dir}/.git` last so a
                            // partial failure preserves `{dir}/.git` + `base_ref` for retry.
                            remove_dir_contents_except(
                                dir,
                                Some(std::ffi::OsStr::new(".git")),
                                deadline,
                            )?;
                            remaining()?;
                            std::fs::remove_file(dir.join(".git")).map_err(|_| {
                                VcsError::new(
                                    VcsErrorKind::RecoveryRequired,
                                    "owned copy .git file could not be removed",
                                )
                            })?;
                            std::fs::remove_dir(dir).map_err(|_| {
                                VcsError::new(
                                    VcsErrorKind::RecoveryRequired,
                                    "owned copy directory could not be removed",
                                )
                            })?;
                        }
                    }
                }
                CopyPresence::Absent(ref dir) if registered => {
                    remove_registered_worktree(launch, dir, remaining()?)?;
                }
                CopyPresence::Absent(_) => {}
            }
            if git_worktree_registered_within(launch, expected, remaining()?)? {
                return Err(VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    "Git worktree registration remains after removal",
                ));
            }
            let reference = format!("refs/heads/{branch}");
            let present = git_run_within(
                launch,
                &["show-ref", "--verify", "--quiet", reference.as_str()],
                remaining()?,
            )
            .map_err(|_| {
                VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    "worktree removed but branch state could not be checked",
                )
            })?;
            if present.status.success() {
                let removed =
                    git_run_within(launch, &["branch", "-D", branch.as_str()], remaining()?)
                        .map_err(|_| {
                            VcsError::new(
                                VcsErrorKind::RecoveryRequired,
                                "worktree removed but branch cleanup could not run",
                            )
                        })?;
                if !removed.status.success() {
                    return Err(VcsError::new(
                        VcsErrorKind::RecoveryRequired,
                        "worktree removed but branch cleanup failed",
                    ));
                }
            } else if present.status.code() != Some(1) {
                return Err(VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    "worktree removed but branch presence is uncertain",
                ));
            }
            pins::update_reserved_within(launch, &[(base_ref, None)], false, remaining()?)?;
        }
    }
    Ok(())
}

fn remove_registered_worktree(
    launch: &Path,
    expected: &Path,
    timeout: std::time::Duration,
) -> Result<(), VcsError> {
    let path_text = expected.display().to_string();
    let output = git_run_within(
        launch,
        &["worktree", "remove", "-f", "-f", path_text.as_str()],
        timeout,
    )
    .map_err(|_| {
        VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "Git worktree removal could not run",
        )
    })?;
    if !output.status.success() {
        return Err(VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "Git worktree removal failed; directory or registration remains",
        ));
    }
    Ok(())
}

pub fn copy_is_dirty(path: &Path) -> bool {
    match SessionVcs::of_copy(path) {
        Ok(SessionVcs::Jj) => jj_workspace_dirty(path),
        _ => git_worktree_dirty(path),
    }
}

/// `(ahead, behind)` of `child` relative to `parent`. Omit from list JSON when `None`.
/// The child's layout chooses the backend, not the parent's current VCS.
pub fn ahead_behind(child: &Path, parent: &Path, base: Option<&str>) -> Option<(u64, u64)> {
    match SessionVcs::of_copy(child) {
        Ok(SessionVcs::Jj) => jj_ahead_behind(child, parent, base),
        Ok(SessionVcs::Git) => git_ahead_behind(child, parent, base),
        Err(_) => None,
    }
}

/// The VCS of the nearest checkout at or above `path`.
fn detect_target_vcs(path: &Path) -> Result<SessionVcs, VcsError> {
    for ancestor in path.ancestors() {
        if ancestor.join(".jj").exists() || ancestor.join(".git").exists() {
            return detect_vcs(ancestor);
        }
    }
    Err(VcsError::mint_unavailable("path has no git or jj identity"))
}

/// Display label for `list_agents` `branch` (git branch or jj workspace name).
pub fn workspace_label(path: &Path) -> Option<String> {
    match SessionVcs::of_copy(path) {
        Ok(SessionVcs::Jj) => {
            let name = path.file_name()?.to_str()?;
            if path
                .ancestors()
                .any(|ancestor| ancestor.file_name() == Some(std::ffi::OsStr::new("workspaces")))
            {
                Some(format!("plak-{name}"))
            } else {
                Some("default".to_owned())
            }
        }
        Ok(SessionVcs::Git) => git_branch(path),
        Err(_) => None,
    }
}

/// A fresh owner-only (0700) directory for one step's scratch files; it and
/// everything in it are removed when the handle drops.
fn private_scratch() -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::PermissionsExt as _;
    tempfile::Builder::new()
        .prefix("plak-vcs-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
}

/// Creates a new owner-only (0600) file; never follows or reuses an existing one.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// How [`seed_private`] filled its new file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Seeded {
    /// The file shares the source's extents copy-on-write.
    Cloned,
    /// The file holds a byte copy.
    Copied,
}

/// Creates `dest` as a new owner-only (0600) copy of `source` with its
/// modification time, sharing its extents copy-on-write where the
/// filesystem can: `FICLONE` on Linux (btrfs, XFS, bcachefs) and
/// `fclonefileat` on APFS. Any refusal, such as ext4, tmpfs or a
/// destination on another device, falls back to a byte copy. Like
/// [`create_private`], it never follows or reuses an existing `dest`. Call
/// it with `dest` in a private directory: on APFS the clone exists with the
/// source's mode until it is narrowed to 0600.
fn seed_private(source: &Path, dest: &Path) -> std::io::Result<Seeded> {
    seed_private_with(source, dest, true)
}

/// [`seed_private`], with `clone` false forcing the byte-copy fallback so
/// a test can cover it on any filesystem.
fn seed_private_with(source: &Path, dest: &Path, clone: bool) -> std::io::Result<Seeded> {
    let mut source = std::fs::File::open(source)?;
    let modified = source.metadata()?.modified()?;
    let seeded = seed_bytes(&mut source, dest, clone)?;
    // Git rehashes an index entry instead of trusting its stat data when
    // the file's mtime is no older than the index's own, so the copy keeps
    // the source's mtime for Git to make the same call on every entry.
    let kept = rustix::fs::open(
        dest,
        rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(std::io::Error::from)
    .and_then(|fd| std::fs::File::from(fd).set_modified(modified));
    if let Err(error) = kept {
        let _ = std::fs::remove_file(dest);
        return Err(error);
    }
    Ok(seeded)
}

fn seed_bytes(source: &mut std::fs::File, dest: &Path, clone: bool) -> std::io::Result<Seeded> {
    #[cfg(target_vendor = "apple")]
    if clone
        && rustix::fs::fclonefileat(
            &source,
            rustix::fs::CWD,
            dest,
            rustix::fs::CloneFlags::NOFOLLOW | rustix::fs::CloneFlags::NOOWNERCOPY,
        )
        .is_ok()
    {
        if let Err(error) = rustix::fs::chmodat(
            rustix::fs::CWD,
            dest,
            rustix::fs::Mode::from_raw_mode(0o600),
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        ) {
            let _ = std::fs::remove_file(dest);
            return Err(std::io::Error::from(error));
        }
        return Ok(Seeded::Cloned);
    }
    let mut file = create_private(dest)?;
    #[cfg(target_os = "linux")]
    if clone && rustix::fs::ioctl_ficlone(&file, &source).is_ok() {
        return Ok(Seeded::Cloned);
    }
    let _ = clone;
    if let Err(error) = std::io::copy(source, &mut file) {
        drop(file);
        let _ = std::fs::remove_file(dest);
        return Err(error);
    }
    Ok(Seeded::Copied)
}

pub(super) fn append_exclude_lines(path: &Path) -> Result<(), VcsError> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let mut extra = String::new();
    for line in [".plak/worktrees/", ".plak/workspaces/", ".plak/bin/"] {
        if !existing.lines().any(|row| row.trim() == line) {
            extra.push_str(line);
            extra.push('\n');
        }
    }
    if extra.is_empty() {
        return Ok(());
    }
    let mut body = existing;
    if !body.is_empty() && !body.ends_with('\n') {
        body.push('\n');
    }
    body.push_str(&extra);
    std::fs::write(path, body).map_err(|_| mint_error("exclude could not be written"))
}

fn mint_error(what: &str) -> VcsError {
    VcsError::mint_unavailable(what)
}

/// Lowercase hex SHA-256 of `value`; shared with the tree's request digests.
#[cfg(test)]
pub fn digest_text(value: &str) -> String {
    let digest = Sha256::digest(value.as_bytes());
    let mut hex = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
