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

use sha2::{Digest, Sha256};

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

pub use git::git_query;
#[cfg(test)]
use git::{
    FALLBACK_EMAIL, GIT_QUERY_TIMEOUT, STDERR_EXCERPT_BYTES, git_command, git_text, output_within,
    parse_merge_tree_conflicts, stderr_excerpt, strip_git_environment,
};
use git::{
    ensure_plak_mint_excludes, git_adopt, git_ahead_behind, git_branch, git_run, git_snapshot,
    git_worktree_dirty, git_worktree_registered, reclaim_orphan_worktree, unmint_git_dest,
};
pub(super) use git::{is_secret_git_path, secret_fileset};
#[cfg(test)]
use jj::jj_detached_copy;
pub use jj::validate_jj_copy_base;
use jj::{jj_adopt, jj_ahead_behind, jj_snapshot, jj_workspace_dirty};
pub use jj::{jj_copy_is_over_candidate, jj_diverged_from_base};
pub use mint::run_mint_hook;
#[cfg(test)]
use mint::run_mint_hook_bounded;
use mint::{mint_git_worktree, mint_jj_workspace};
pub use names::{branch_of_copy_dir, copy_names};
pub(crate) use ops::{history_left_base, jj_copy_dirs, path_exists, restore_copy_base};
pub use transfer::{BUNDLE_CHUNK_BYTES, transfer_ref};

pub use plakd_wire_types::topology::ConflictPath;
use plakd_wire_types::topology::WorkspaceMode;
pub use plakd_wire_types::vcs::{
    ADOPT_RECEIPT_FILE_LIMIT, AdoptFailure, AdoptLanding, AdoptRequest, BundleFacts, ChangeKind,
    ChangedPath, MintRequest, MintedCopy, OwnedAdopt, OwnedMint, ReclamationRefusal,
    RefreshApplied, RefreshPlan, RefreshPreparation, RefreshRequest, VcsError, VcsErrorKind,
    VcsSnapshot,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionVcs {
    Git,
    Jj,
}

/// Whether this path is exactly a minted JJ copy root, not a nested directory.
#[must_use]
pub fn is_jj_copy_root(path: &Path) -> bool {
    copy_layout_kind(path) == Some(SessionVcs::Jj)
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
    match detect_vcs(path).or_else(|_| detect_parent_vcs(path))? {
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
        jj::jj_require_workspace(child_path)?;
        return jj::seal(child_path, namespace, candidate_id, base_commit);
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
        pins::reference(namespace, "candidate-bases", candidate_id),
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
    let refs = [
        (candidate_ref(namespace, candidate_id), None),
        (
            pins::reference(namespace, "candidate-bases", candidate_id),
            None,
        ),
        (
            pins::reference(namespace, "adopted", &format!("{candidate_id}-before")),
            None,
        ),
        (
            pins::reference(namespace, "adopted", &format!("{candidate_id}-after")),
            None,
        ),
    ];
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

/// Unmints the copy. `refs/plak/*/candidates/*` is deliberately untouched: the
/// worktree and its `plak/<tree8>/<agent_id>` branch go, the sealed commit stays reachable
/// through its pin.
pub fn unmint_copy(launch: &Path, path: &Path, namespace: &str) -> Result<(), VcsError> {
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
    match SessionVcs::of_copy(path)? {
        SessionVcs::Jj => {
            jj::forget(launch, path, namespace)?;
        }
        SessionVcs::Git => {
            let common = pins::common(launch)?;
            if copy_namespace_owner(&common, agent_id)?.0 != namespace {
                return Err(VcsError::mint_unavailable(
                    "copy namespace owner differs; retained",
                ));
            }
            let _namespace_guard = reserve_copy_namespace(&common, namespace)?;
            let path_text = path.display().to_string();
            // A copy whose directory and registration are both gone was
            // already removed, by an earlier attempt or by hand; only its
            // branch may remain, and `git worktree remove` refuses the path.
            let directory_gone = std::fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            if !directory_gone || git_worktree_registered(launch, path)? {
                let output = git_run(
                    launch,
                    &["worktree", "remove", "--force", path_text.as_str()],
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
            }
            let reference = format!("refs/heads/{branch}");
            let present = git_run(
                launch,
                &["show-ref", "--verify", "--quiet", reference.as_str()],
            )
            .map_err(|_| {
                VcsError::new(
                    VcsErrorKind::RecoveryRequired,
                    "worktree removed but branch state could not be checked",
                )
            })?;
            if present.status.success() {
                let removed =
                    git_run(launch, &["branch", "-D", branch.as_str()]).map_err(|_| {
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
            pins::update_reserved(
                launch,
                &[(pins::reference(namespace, "bases", logical_agent), None)],
                false,
            )?;
        }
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

/// Parent observations shared only within one occupancy-probe run, by path and base.
pub type ParentBehindCache = BTreeMap<(PathBuf, String), Option<u64>>;

fn detect_target_vcs(path: &Path) -> Result<SessionVcs, VcsError> {
    detect_vcs(path).or_else(|_| detect_parent_vcs(path))
}

fn detect_parent_vcs(path: &Path) -> Result<SessionVcs, VcsError> {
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
