//! In-process JJ operations. No command parsing or recovery checkout occurs here.
pub(super) const ENABLED: bool = true;

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use futures::StreamExt;
use jj_lib::backend::CommitId;
use jj_lib::commit::Commit;
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::default_backend_factories::default_working_copy_factory;
use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::matchers::{EverythingMatcher, Matcher, NothingMatcher, Visit, VisitDirs, VisitFiles};
use jj_lib::merge::Merge;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId;
use jj_lib::ref_name::WorkspaceNameBuf;
use jj_lib::repo::{ReadonlyRepo, Repo};
use jj_lib::repo_path::RepoPath;
use jj_lib::settings::UserSettings;
use jj_lib::working_copy::{SnapshotOptions, WorkingCopyFreshness};
use jj_lib::workspace::Workspace;
use sha2::{Digest, Sha256};

use super::occupancy_vcs::{
    AdoptFailure, AdoptLanding, AdoptRequest, MintedCopy, VcsError, VcsSnapshot,
};

type Error = Box<dyn std::error::Error + Send + Sync>;
type Result<T> = std::result::Result<T, Error>;

pub(crate) mod bridge;
mod conflicts;
mod git;
mod handles;
mod landing;
mod status;

use bridge::drive;
use handles::{JjRepoHandle, JjWorkspaceHandle};

#[derive(Debug)]
struct PhaseError {
    phase: &'static str,
    uncertain: bool,
    source: Error,
}

impl std::fmt::Display for PhaseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.uncertain {
            write!(f, "JJ {} outcome uncertain; recovery required", self.phase)
        } else if is_recovery(&self.source) {
            write!(f, "JJ {}: {}", self.phase, self.source)
        } else {
            write!(f, "JJ {} refused", self.phase)
        }
    }
}

impl std::error::Error for PhaseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.source)
    }
}

fn phase(phase: &'static str, source: Error) -> Error {
    Box::new(PhaseError {
        phase,
        uncertain: false,
        source,
    })
}

fn uncertain(phase: &'static str, source: Error) -> Error {
    Box::new(PhaseError {
        phase,
        uncertain: true,
        source,
    })
}

fn is_recovery(error: &Error) -> bool {
    error.is::<RecoveryRequired>()
        || error
            .downcast_ref::<PhaseError>()
            .is_some_and(|error| error.uncertain || is_recovery(&error.source))
}

#[derive(Debug)]
struct RecoveryRequired(String);
impl std::fmt::Display for RecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for RecoveryRequired {}
fn recovery(detail: impl Into<String>) -> Error {
    Box::new(RecoveryRequired(detail.into()))
}
fn failure(error: &Error) -> VcsError {
    let kind = if is_recovery(error) {
        super::occupancy_vcs::VcsErrorKind::RecoveryRequired
    } else {
        super::occupancy_vcs::VcsErrorKind::SealFailed
    };
    VcsError::new(kind, safe_detail(format!("JJ operation failed: {error}")))
}

fn safe_detail(mut detail: String) -> String {
    const LIMIT: usize = 1024;
    if detail.len() > LIMIT {
        detail.truncate(detail.floor_char_boundary(LIMIT - 3));
        detail.push_str("...");
    }
    detail
}

fn settings() -> Result<UserSettings> {
    let mut config = StackedConfig::with_defaults();
    config.add_layer(ConfigLayer::parse(ConfigSource::CommandArg, "user.name='plak'\nuser.email='plak@local'\noperation.hostname='local'\noperation.username='plak'\nsigning.behavior='drop'\n")?);
    Ok(UserSettings::from_config_and_home_dir(config, None)?)
}

#[cfg(test)]
fn load(path: &Path) -> Result<Workspace> {
    JjWorkspaceHandle::admit(path)?.open(false)?.workspace()
}

async fn current(repo: &ReadonlyRepo, ws: &Workspace) -> Result<Commit> {
    let id = repo
        .view()
        .get_wc_commit_id(ws.workspace_name())
        .ok_or_else(|| recovery("workspace no longer registered; recovery required"))?;
    Ok(repo.store().get_commit_async(id).await?)
}

fn tree_content(tree: &MergedTree) -> String {
    let mut hash = Sha256::new();
    hash.update(b"plak-jj-tree-v1\0");
    for terms in [
        tree.tree_ids()
            .iter()
            .map(ObjectId::hex)
            .collect::<Vec<_>>(),
        tree.labels().as_slice().to_vec(),
    ] {
        hash.update((terms.len() as u64).to_be_bytes());
        for term in terms {
            hash.update((term.len() as u64).to_be_bytes());
            hash.update(term.as_bytes());
        }
    }
    let mut result = String::from("jj-tree-v1:");
    for byte in hash.finalize() {
        let _ = write!(result, "{byte:02x}");
    }
    result
}
#[derive(Debug)]
struct SnapshotPaths;
impl Matcher for SnapshotPaths {
    fn matches(&self, path: &RepoPath) -> bool {
        !protected(path)
    }
    fn visit(&self, _: &RepoPath) -> Visit {
        Visit::Specific {
            dirs: VisitDirs::All,
            files: VisitFiles::All,
        }
    }
}

fn description(commit: &Commit) -> VcsSnapshot {
    let content = tree_content(&commit.tree());
    VcsSnapshot {
        history_left_base: false,
        commit: commit.id().hex(),
        content,
        change_id: Some(commit.change_id().reverse_hex()),
    }
}

fn snapshot_options() -> Result<SnapshotOptions<'static>> {
    let ignores =
        GitIgnoreFile::empty().chain(RepoPath::root(), Path::new("plak-excludes"), b".plak/\n")?;
    Ok(SnapshotOptions {
        base_ignores: ignores,
        progress: None,
        start_tracking_matcher: &SnapshotPaths,
        force_tracking_matcher: &NothingMatcher,
        max_new_file_size: 1024 * 1024 * 1024,
    })
}

/// Publish only if the exact operation we evaluated is still the sole head.
/// The standard store lock is also taken by external JJ 0.39/0.45 publishers.
async fn publish_checked(
    tx: jj_lib::transaction::Transaction,
    description: &str,
    verify: impl FnOnce() -> Result<()>,
) -> Result<Arc<ReadonlyRepo>> {
    let base = tx.base_repo().op_id().clone();
    let heads = tx.base_repo().op_heads_store().clone();
    if heads.name() != jj_lib::simple_op_heads_store::SimpleOpHeadsStore::NAME {
        return Err("only the locking standard JJ operation-head store is supported".into());
    }
    let prepared = tx
        .write(description)
        .await
        .map_err(|error| phase("prepare operation", error.into()))?;
    let lock = heads
        .lock()
        .await
        .map_err(|error| phase("lock operation heads", error.into()))?;
    if heads.get_op_heads().await? != [base.clone()] {
        prepared.leave_unpublished();
        return Err(recovery(
            "repository advanced before publication; no checkout attempted; recovery required",
        ));
    }
    if let Err(error) = verify() {
        prepared.leave_unpublished();
        return Err(error);
    }
    let result = heads
        .update_op_heads(&[base], prepared.operation().id())
        .await;
    let repo = prepared.leave_unpublished();
    drop(lock);
    result.map_err(|error| uncertain("publish operation", error.into()))?;
    Ok(repo)
}

/// Import an externally moved Git HEAD without resetting the Git index or
/// checking out files. The actual working files are snapshotted by the caller.
async fn validated_snapshot(
    handle: &JjRepoHandle<'_>,
    locked: &mut dyn jj_lib::working_copy::LockedWorkingCopy,
) -> Result<MergedTree> {
    let previous = locked.old_tree().clone();
    // The stock scanner bypasses its start-tracking matcher for existing
    // entries. Refuse protected tracked paths before it can write any blob.
    // Tree state can lag reset() within this lock, so also validate afterward.
    handle.validate_tree(&previous).await?;
    let options = snapshot_options()?;
    let (tree, stats) = locked
        .snapshot(&options)
        .await
        .map_err(|error| phase("scan working copy", error.into()))?;
    if !stats.invalid_utf8_paths.is_empty()
        || stats.untracked_paths.values().any(|reason| {
            matches!(
                reason,
                jj_lib::working_copy::UntrackedReason::FileTooLarge { .. }
            )
        })
    {
        return Err(
            "snapshot incomplete: unsupported or oversized untracked files; files preserved".into(),
        );
    }
    let mut changes = previous.diff(&tree, &EverythingMatcher);
    while let Some(entry) = changes.next().await {
        entry.values?;
        if protected(&entry.path) {
            return Err(
                "snapshot refused changes to a tracked secret path; working files preserved".into(),
            );
        }
    }
    Ok(tree)
}

fn protected(path: &RepoPath) -> bool {
    let path = path.as_internal_file_string();
    path.split('/')
        .any(|name| name.eq_ignore_ascii_case(".plak"))
        || super::occupancy_vcs::is_secret_git_path(path)
}

async fn check_fresh(
    locked: &dyn jj_lib::working_copy::LockedWorkingCopy,
    commit: &Commit,
    repo: &ReadonlyRepo,
) -> Result<()> {
    if WorkingCopyFreshness::check_stale(locked, commit, repo).await? != WorkingCopyFreshness::Fresh
    {
        return Err(recovery(
            "working copy recovery required: repository history changed; files were preserved and no checkout was attempted",
        ));
    }
    Ok(())
}

async fn stage_snapshot(
    handle: &JjRepoHandle<'_>,
    locked: &mut dyn jj_lib::working_copy::LockedWorkingCopy,
    tx: &mut jj_lib::transaction::Transaction,
    name: &jj_lib::ref_name::WorkspaceName,
    root: &Path,
    old: Commit,
    witness: Option<&git::Head>,
) -> Result<Commit> {
    let mut head = old;
    if let Some(witness) = witness
        && tx.repo().git_head(name).as_resolved() != Some(&witness.commit)
    {
        let imported = witness
            .commit
            .as_ref()
            .ok_or_else(|| recovery("Git HEAD became unborn or ambiguous; recovery required"))?;
        jj_lib::git::import_head(tx.repo_mut(), name, root)
            .await
            .map_err(|error| phase("import Git HEAD", error.into()))?;
        if tx.repo().git_head(name).as_normal() != Some(imported) {
            return Err(recovery(
                "Git HEAD moved while importing; recovery required",
            ));
        }
        let parent = tx.repo().store().get_commit_async(imported).await?;
        head = tx.repo_mut().check_out(name.to_owned(), &parent).await?;
        reject_protected_tree(&head.tree()).await?;
        locked.reset(&head).await?;
    }
    handle.verify()?;
    let tree = validated_snapshot(handle, locked).await?;
    if tree.tree_ids_and_labels() != head.tree().tree_ids_and_labels() {
        head = tx
            .repo_mut()
            .rewrite_commit(&head)
            .set_tree(tree)
            .write()
            .await?;
        tx.repo_mut()
            .set_wc_commit(name.to_owned(), head.id().clone())?;
    }
    Ok(head)
}

async fn reject_protected_tree(tree: &MergedTree) -> Result<()> {
    let mut entries = tree.entries();
    while let Some((path, value)) = entries.next().await {
        value?;
        if protected(&path) {
            return Err(
                "snapshot refused a protected tracked path; working files preserved".into(),
            );
        }
    }
    Ok(())
}

fn verify_git_head(
    handle: &JjRepoHandle<'_>,
    root: &Path,
    expected: Option<&git::Head>,
) -> Result<()> {
    handle.verify()?;
    if git::head(handle.backend()?, root)
        .map_err(|source| phase("observe colocated Git HEAD", source))?
        .as_ref()
        != expected
    {
        return Err(recovery(
            "Git HEAD moved while evaluating the working copy; recovery required",
        ));
    }
    Ok(())
}

/// A rewritten stale copy is left untouched, including files never scanned.
async fn snapshot_workspace(
    handle: &JjRepoHandle<'_>,
    ws: &mut Workspace,
) -> Result<(Arc<ReadonlyRepo>, Commit, bool)> {
    let repo = handle.head().await?;
    let commit = current(&repo, ws).await?;
    let name = ws.workspace_name().to_owned();
    let root = ws.workspace_root().to_owned();
    let mut locked = ws.start_working_copy_mutation().await?;
    handle.validate_locked_workspace(&name)?;
    check_fresh(locked.locked_wc(), &commit, &repo).await?;
    let git_head = git::head(handle.backend()?, &root)?;
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(&name);
    tx.set_is_snapshot(true);
    let commit = stage_snapshot(
        handle,
        locked.locked_wc(),
        &mut tx,
        &name,
        &root,
        commit,
        git_head.as_ref(),
    )
    .await?;
    let changed = tx.repo().has_changes();
    let repo = if changed {
        tx.repo_mut().rebase_descendants().await?;
        publish_checked(tx, "plak snapshot", || {
            verify_git_head(handle, &root, git_head.as_ref())
        })
        .await?
    } else {
        verify_git_head(handle, &root, git_head.as_ref())?;
        handle.check_head(repo.op_id(), true).await?;
        repo
    };
    locked
        .finish(repo.op_id().clone())
        .await
        .map_err(|error| uncertain("save working-copy state", error.into()))?;
    verify_git_head(handle, &root, git_head.as_ref())
        .map_err(|source| uncertain("verify saved snapshot", source))?;
    handle
        .check_head(repo.op_id(), true)
        .await
        .map_err(|source| uncertain("acknowledge saved snapshot", source))?;
    handle.remember(&repo);
    Ok((repo, commit, changed))
}

pub(super) fn snapshot(path: &Path) -> std::result::Result<VcsSnapshot, VcsError> {
    let path = path.to_owned();
    bridge::run_sync(path.clone(), move || {
        drive(async {
            let ws = JjWorkspaceHandle::admit(&path)?;
            let mutation = ws.mutation().await;
            let handle = ws.open(false)?;
            let (_, commit, _) = snapshot_workspace(&handle, &mut handle.workspace()?).await?;
            mutation.settle();
            Ok::<_, Error>(description(&commit))
        })
        .map_err(|error| failure(&error))
    })
}

fn install_excludes(handle: &JjRepoHandle<'_>) -> Result<()> {
    let excludes = handle.git_common().join("info/exclude");
    if handles::optional(excludes.symlink_metadata())?.is_some_and(|file| !file.is_file()) {
        return Err("unsupported Git info/exclude file".into());
    }
    super::occupancy_vcs::append_exclude_lines(&excludes).map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) fn mint(
    request: &super::occupancy_vcs::MintRequest<'_>,
) -> std::result::Result<MintedCopy, VcsError> {
    let super::occupancy_vcs::MintRequest {
        launch,
        agent_id,
        parent_cwd,
        base,
        namespace,
        ..
    } = *request;
    let tree8 = namespace
        .get(..8)
        .ok_or_else(|| VcsError::mint_unavailable("invalid tree namespace"))?;
    let names = super::occupancy_vcs::copy_names(tree8, agent_id);
    if super::occupancy_vcs::branch_of_copy_dir(&names.dir).is_none() {
        return Err(VcsError::mint_unavailable("invalid copy identity"));
    }
    let id = names.dir.as_str();
    let dest = launch.join(".plak/workspaces").join(id);
    let created = std::cell::Cell::new(false);
    drive(async {
        let launch_workspace = JjWorkspaceHandle::admit(launch)?;
        let parent_workspace = JjWorkspaceHandle::admit(parent_cwd)?;
        if !parent_workspace.same_repo(&launch_workspace) {
            return Err("mint parent belongs to a different JJ repository".into());
        }
        let mutation = parent_workspace.mutation().await;
        let handle = parent_workspace.open(false)?;
        let mut parent = handle.workspace()?;
        let _namespace_guard =
            super::occupancy_vcs::reserve_copy_namespace(handle.git_common(), namespace)
                .map_err(|error| error.detail)?;
        let (repo, head, _) = snapshot_workspace(&handle, &mut parent).await?;
        launch_workspace.verify_workspace()?;
        install_excludes(&handle)?;
        let supplied_base = base.is_some();
        let base = match base {
            Some(base) => {
                repo.store()
                    .get_commit_async(
                        &CommitId::try_from_hex(&base.commit).ok_or("invalid commit identity")?,
                    )
                    .await?
            }
            None => head,
        };
        handle.validate_tree(&base.tree()).await?;
        if dest.try_exists()? {
            return Err("workspace destination already exists".into());
        }
        let workspaces = dest.parent().ok_or("invalid workspace destination")?;
        let plak = workspaces.parent().ok_or("invalid workspace destination")?;
        for directory in [plak, workspaces] {
            match std::fs::create_dir(directory) {
                Ok(()) => {}
                Err(error)
                    if error.kind() == std::io::ErrorKind::AlreadyExists
                        && directory.symlink_metadata()?.is_dir() => {}
                Err(error) => return Err(error.into()),
            }
        }
        std::fs::create_dir(&dest)?;
        created.set(true);
        let name = names.jj_workspace;
        handle.verify_head(repo.op_id(), true).await?;
        let (mut ws, repo) = Workspace::init_workspace_with_existing_repo(
            &dest,
            parent.repo_path(),
            &repo,
            &*default_working_copy_factory(),
            WorkspaceNameBuf::from(name.clone()),
            Some(parent.workspace_name()),
        )
        .await?;
        // JJ initializes from the supplied repo; the live head, not that
        // operation's parent field, witnesses any competing publication.
        handle.verify_head(repo.op_id(), true).await?;
        let child_workspace = JjWorkspaceHandle::admit(&dest)?;
        if !parent_workspace.same_repo(&child_workspace) {
            return Err(recovery("new workspace points at a different repository"));
        }
        let child_handle = child_workspace.open(false)?;
        child_handle.verify_name(&ws)?;
        let old = current(&repo, &ws).await?;
        let child_name = ws.workspace_name().to_owned();
        let mut locked = ws.start_working_copy_mutation().await?;
        check_fresh(locked.locked_wc(), &old, &repo).await?;
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(&child_name);
        let base = if supplied_base {
            base
        } else {
            tx.repo_mut()
                .new_commit(base.parent_ids().to_vec(), base.tree())
                .set_description(format!("plak base {id}"))
                .write()
                .await?
        };
        let child = tx
            .repo_mut()
            .new_commit(vec![base.id().clone()], base.tree())
            .write()
            .await?;
        tx.repo_mut()
            .set_wc_commit(child_name, child.id().clone())?;
        child_handle.verify()?;
        let repo = publish_checked(tx, "plak mint workspace", || child_handle.verify()).await?;
        child_handle.verify_head(repo.op_id(), true).await?;
        let checkout = locked.locked_wc().check_out(&child).await?;
        if checkout.skipped_files != 0 {
            return Err(recovery(
                "workspace checkout skipped files; retained workspace needs recovery",
            ));
        }
        locked.finish(repo.op_id().clone()).await?;
        child_handle.acknowledge(&repo).await?;
        let base_ref = super::occupancy_vcs::copy_base_ref(namespace, agent_id);
        git::update_pins(
            child_handle.backend()?,
            &[(base_ref, Some(base.id().hex().as_str()))],
            git::PinMode::Replace,
        )?;
        child_handle.verify_head(repo.op_id(), true).await?;
        crate::workspace::git_redirect_fence::install_jj(&dest, &base.id().hex())?;
        crate::workspace::git_redirect_fence::install(&dest)?;
        mutation.settle();
        Ok::<_, Error>(MintedCopy {
            path: dest.clone(),
            branch: Some(name),
            base: description(&base),
        })
    })
    .map_err(|error| {
        if created.get() {
            failure(&recovery(format!(
                "workspace initialization incomplete; recovery required; retained at {}: {error}",
                dest.display()
            )))
        } else {
            failure(&error)
        }
    })
}

#[cfg(test)]
fn adopt(
    target: &Path,
    child: &Path,
    base: &str,
    candidate: &VcsSnapshot,
    expected: Option<&str>,
) -> std::result::Result<AdoptLanding, AdoptFailure> {
    adopt_with_pins(target, child, base, candidate, expected, None)
}

pub(super) fn adopt_with_pins(
    target: &Path,
    child: &Path,
    base: &str,
    candidate: &VcsSnapshot,
    expected: Option<&str>,
    request: Option<&AdoptRequest<'_>>,
) -> std::result::Result<AdoptLanding, AdoptFailure> {
    drive(async {
        let result: Result<_> = async {
            let target = JjWorkspaceHandle::admit(target)?;
            let child = JjWorkspaceHandle::admit(child)?;
            if !target.same_repo(&child) {
                return Err("candidate belongs to a different JJ repository".into());
            }
            let mutation = target.mutation().await;
            let handle = target.open(false)?;
            let child_handle = child.open(false)?;
            child_handle.workspace()?;
            let _namespace_guard = request.map(|request| {
                super::occupancy_vcs::reserve_candidate_namespace(handle.git_common(), request.namespace)
                    .map_err(|error| error.detail)
            }).transpose()?;
            let revert = request.and_then(|request| request.revert);
            let (base, incoming) = if let (Some(request), Some(range)) = (request, revert) {
                if !conflicts::has_revert_pins(handle.backend()?, request, range)? {
                    return Ok(Err(AdoptFailure::NotApplicable(
                        "adoption provenance pins are missing or changed; nothing was reverted".into(),
                    )));
                }
                (range.after.as_str(), range.before.as_str())
            } else {
                (base, candidate.commit.as_str())
            };
            let mut ws = handle.workspace()?;
            let repo = handle.head().await?;
            let old = current(&repo, &ws).await?;
            let name = ws.workspace_name().to_owned();
            let root = ws.workspace_root().to_owned();
            let mut locked = ws.start_working_copy_mutation().await?;
            handle.validate_locked_workspace(&name)?;
            check_fresh(locked.locked_wc(), &old, &repo).await?;
            if locked.locked_wc().sparse_patterns()? != [RepoPath::root().to_owned()] {
                return Err("native JJ adoption does not cover sparse targets".into());
            }
            let git_head = git::head(handle.backend()?, &root)?;
            let mut tx = repo.start_transaction();
            tx.set_workspace_name(&name);
            let head = stage_snapshot(&handle, locked.locked_wc(), &mut tx, &name, &root, old, git_head.as_ref()).await?;
            let before = description(&head);
            if expected.is_some_and(|e| !before.matches_expectation(e)) {
                if validated_snapshot(&handle, locked.locked_wc()).await?.tree_ids_and_labels() != head.tree().tree_ids_and_labels() {
                    return Err(recovery("target changed while proving its current snapshot"));
                }
                verify_git_head(&handle, &root, git_head.as_ref())?;
                handle.verify_head(repo.op_id(), true).await?;
                return Ok(Err(AdoptFailure::TargetChanged(before.token())));
            }
            let base = repo
                .store()
                .get_commit_async(&CommitId::try_from_hex(base).ok_or("invalid commit identity")?)
                .await?;
            let incoming = repo
                .store()
                .get_commit_async(
                    &CommitId::try_from_hex(incoming).ok_or("invalid commit identity")?,
                )
                .await?;
            if let Some(request) = request {
                let unresolved = conflicts::unresolved_paths(request, &incoming.tree()).await?;
                if !unresolved.is_empty() {
                    return Ok(Err(AdoptFailure::Conflict { paths: unresolved, candidate: None }));
                }
                if let Some(reason) = request.resolution_refusal {
                    return Ok(Err(AdoptFailure::NotApplicable(reason.to_owned())));
                }
            }
            let base_tree = base.tree();
            let target_tree = head.tree();
            let incoming_tree = incoming.tree();
            if revert.is_some() {
                let paths = conflicts::changed_revert_conflicts(&base_tree, &target_tree, &incoming_tree).await?;
                if !paths.is_empty() {
                    verify_git_head(&handle, &root, git_head.as_ref())?;
                    handle.verify_head(repo.op_id(), true).await?;
                    return Ok(Err(AdoptFailure::Conflict { paths, candidate: None }));
                }
            }
            let merged = if target_tree.tree_ids_and_labels() == base_tree.tree_ids_and_labels() {
                // Do not reconstruct the recorded conflict terms or labels for an exact apply.
                incoming_tree.clone()
            } else {
                MergedTree::merge(Merge::from_removes_adds(
                    vec![(base_tree, "base".into())],
                    vec![
                        (target_tree.clone(), "target".into()),
                        (incoming_tree.clone(), "candidate".into()),
                    ],
                )).await?
            };
            let pin = request.and_then(|request| request.conflict_pin);
            let allow_incoming_conflicts = |path: &RepoPath| {
                revert.is_some() || request.is_some_and(|request| {
                    request.accept_conflicts && request.resolver_paths.iter().any(|name| name == path.as_internal_file_string())
                })
            };
            let (paths, pinnable) = conflicts::new_conflicts(
                &merged, &target_tree, &incoming_tree, allow_incoming_conflicts, pin.is_some(),
            ).await?;
            if !paths.is_empty() {
                let candidate = if let (Some(request), Some(pin), true) = (request, pin, pinnable) {
                    handle.validate_tree(&merged).await?;
                    // A resolver publishes this ancestry. Never attach it to an
                    // unpublished rewrite of @, or make it a descendant of @.
                    let frozen = tx.repo_mut().new_commit(head.parent_ids().to_vec(), target_tree.clone())
                        .set_description("plak conflict base")
                        .write().await?;
                    let commit = tx.repo_mut().new_commit(vec![frozen.id().clone()], merged)
                        .set_description(&pin.label)
                        .write().await?;
                    if validated_snapshot(&handle, locked.locked_wc()).await?.tree_ids_and_labels() != head.tree().tree_ids_and_labels() {
                        return Err(recovery("working files changed after target snapshot; files preserved; recovery required"));
                    }
                    let heads = repo.op_heads_store();
                    let _lock = heads.lock().await?;
                    if heads.get_op_heads().await? != [repo.op_id().clone()] {
                        return Err(recovery("repository advanced before conflict pinning; recovery required"));
                    }
                    verify_git_head(&handle, &root, git_head.as_ref())?;
                    child_handle.verify()?;
                    let snapshot = description(&commit);
                    let base = description(&frozen);
                    conflicts::pin_candidate(handle.backend()?, request, pin, &snapshot, &base)?;
                    Some(Box::new(super::occupancy_vcs::ConflictCandidate {
                        snapshot,
                        base,
                    }))
                } else {
                    None
                };
                verify_git_head(&handle, &root, git_head.as_ref())?;
                handle.verify_head(repo.op_id(), candidate.is_some()).await?;
                return Ok(Err(AdoptFailure::Conflict { paths, candidate }));
            }
            let receipt = landing::plan(&root, &target_tree, &merged).await?;
            let checked_tree = validated_snapshot(&handle, locked.locked_wc()).await?;
            if checked_tree.tree_ids_and_labels() != head.tree().tree_ids_and_labels() {
                return Err(recovery("working files changed after target snapshot; files preserved; recovery required"));
            }
            let updated = if merged.tree_ids_and_labels() == head.tree().tree_ids_and_labels() {
                head.clone()
            } else {
                let updated = tx.repo_mut().rewrite_commit(&head).set_tree(merged).write().await?;
                tx.repo_mut().set_wc_commit(name, updated.id().clone())?;
                updated
            };
            let changed = tx.repo().has_changes();
            verify_git_head(&handle, &root, git_head.as_ref())?;
            child_handle.verify()?;
            receipt.verify(&root)?;
            let repo = if changed {
                tx.repo_mut().reparent_descendants().await?;
                verify_git_head(&handle, &root, git_head.as_ref())?;
                receipt.verify(&root)?;
                let action = if revert.is_some() { "plak revert adoption" } else { "plak adopt candidate" };
                let repo = publish_checked(tx, action, || {
                    verify_git_head(&handle, &root, git_head.as_ref())?;
                    child_handle.verify()
                }).await?;
                handle.verify_head(repo.op_id(), true).await
                    .map_err(|source| uncertain("verify published adoption before checkout", source))?;
                verify_git_head(&handle, &root, git_head.as_ref())
                    .map_err(|source| uncertain("verify Git HEAD before checkout", source))?;
                receipt.verify(&root).map_err(|source| uncertain("checkout precondition after publication", source))?;
                let stats = locked.locked_wc().check_out(&updated).await
                    .map_err(|error| uncertain("checkout adopted tree", error.into()))?;
                if stats.skipped_files != 0 {
                    return Err(recovery("adoption published but checkout skipped files; recovery required"));
                }
                locked.finish(repo.op_id().clone()).await
                    .map_err(|error| uncertain("save adopted working-copy state", error.into()))?;
                repo
            } else {
                repo
            };
            let after_effect = |source| if changed { uncertain("acknowledge adoption", source) } else { source };
            verify_git_head(&handle, &root, git_head.as_ref()).map_err(after_effect)?;
            handle.acknowledge(&repo).await.map_err(after_effect)?;
            if let Some(request) = request {
                let refs = super::occupancy_vcs::native_adoption_pins(request, &head.id().hex(), &updated.id().hex());
                let refs = refs.iter().map(|(name, id)| (name.clone(), Some(id.as_str()))).collect::<Vec<_>>();
                git::update_pins(handle.backend()?, &refs, git::PinMode::Replace).map_err(|source| {
                    if changed {
                        uncertain("retain adoption provenance after publication", source)
                    } else {
                        source
                    }
                })?;
                handle.verify_head(repo.op_id(), true).await
                    .map_err(|source| uncertain("acknowledge retained adoption provenance", source))?;
            }
            mutation.settle();
            Ok(Ok(AdoptLanding {
                target_before: before.token(),
                target_after: description(&updated).token(),
                files_changed: receipt.count,
                files: receipt.files,
                child_base: None,
            }))
        }
        .await;
        result.map_err(|error| adopt_failure(&error))?
    })
}

fn adopt_failure(error: &Error) -> AdoptFailure {
    if is_recovery(error) {
        AdoptFailure::RecoveryRequired(safe_detail(error.to_string()))
    } else {
        AdoptFailure::Unavailable(safe_detail(error.to_string()))
    }
}

pub(super) fn diverged(path: &Path, base: &str) -> std::result::Result<bool, VcsError> {
    drive(status::observe(path, Some(base))).map_err(|error| failure(&error))
}

pub(super) const BUILT_LIBRARY_VERSION: Option<&str> = Some(super::JJ_LIB_VERSION);

pub(super) fn validate_copy_base(path: &Path, base: &str) -> std::result::Result<(), VcsError> {
    (|| {
        let ws = JjWorkspaceHandle::admit(path)?;
        let handle = ws.open(true)?;
        let copy = handle.workspace()?;
        let id = path
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or("invalid copy path")?;
        let base = CommitId::try_from_hex(base).ok_or("invalid base")?;
        let (namespace, agent) =
            super::occupancy_vcs::copy_namespace_owner(handle.git_common(), id)
                .map_err(|error| recovery(error.detail))?;
        let reference = super::occupancy_vcs::copy_base_ref(&namespace, &agent);
        if git::read_pin(handle.backend()?, &reference)?.as_ref() != Some(&base) {
            return Err(recovery(
                "jj copy base provenance is missing or differs; inspect the retained copy",
            ));
        }
        handle.verify_name(&copy)?;
        handle.verify()?;
        Ok::<_, Error>(())
    })()
    .map_err(|error| failure(&error))
}

pub(super) fn history_left_base(
    path: &Path,
    base: &str,
    sealed: &str,
) -> std::result::Result<bool, VcsError> {
    drive(async {
        let ws = JjWorkspaceHandle::admit(path)?;
        let handle = ws.open(true)?;
        let repo = handle.head().await?;
        let base = CommitId::try_from_hex(base).ok_or("invalid base")?;
        let sealed = CommitId::try_from_hex(sealed).ok_or("invalid sealed commit")?;
        let left = !is_ancestor(&repo, &base, &sealed).await?;
        handle.verify_head(repo.op_id(), true).await?;
        Ok::<_, Error>(left)
    })
    .map_err(|error| failure(&error))
}

#[cfg(test)]
fn pinned_base(repo: &ReadonlyRepo, id: &str) -> Option<CommitId> {
    let backend = repo
        .store()
        .backend()
        .downcast_ref::<jj_lib::git_backend::GitBackend>()?;
    let git = backend.git_repo();
    let (namespace, agent) =
        super::occupancy_vcs::copy_namespace_owner(git.common_dir(), id).ok()?;
    git::read_pin(
        backend,
        &super::occupancy_vcs::copy_base_ref(&namespace, &agent),
    )
    .ok()
    .flatten()
}

pub(super) fn forget(
    launch: &Path,
    path: &Path,
    namespace: &str,
) -> std::result::Result<(), VcsError> {
    let id = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| VcsError::mint_unavailable("workspace path has no identity"))?;
    let expected_dir = super::occupancy_vcs::branch_of_copy_dir(id)
        .ok_or_else(|| VcsError::mint_unavailable("unrecognized copy identity; retained"))?;
    let (tree8, agent) = expected_dir
        .strip_prefix("plak/")
        .and_then(|tail| tail.split_once('/'))
        .ok_or_else(|| VcsError::mint_unavailable("invalid copy branch; retained"))?;
    if namespace.get(..8) != Some(tree8) {
        return Err(VcsError::mint_unavailable(
            "copy belongs to another namespace; retained",
        ));
    }
    drive(async {
        let launch_ws = JjWorkspaceHandle::admit(launch)?;
        let copy = JjWorkspaceHandle::admit(path)?;
        if !launch_ws.same_repo(&copy) {
            return Err(recovery("copy no longer belongs to the launch repository"));
        }
        let mutation = launch_ws.mutation().await;
        let handle = launch_ws.open(false)?;
        let child = copy.open(false)?;
        let mut child_ws = child.workspace()?;
        if child.root() != handle.root().join(".plak/workspaces").join(id) {
            return Err(recovery(
                "copy path differs from the launch registration; retained",
            ));
        }
        let child_name = child_ws.workspace_name().to_owned();
        let ws = handle.workspace()?;
        let repo = handle.head().await?;
        let _namespace_guard =
            super::occupancy_vcs::reserve_copy_namespace(handle.git_common(), namespace)
                .map_err(|error| recovery(error.detail))?;
        let base_ref = super::occupancy_vcs::copy_base_ref(namespace, agent);
        let base = git::read_pin(handle.backend()?, &base_ref)?;
        let locked = child_ws.start_working_copy_mutation().await?;
        if child.workspace()?.workspace_name() != &*child_name {
            return Err(recovery("copy name changed before forget; retained"));
        }
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(ws.workspace_name());
        tx.repo_mut().remove_workspace(&child_name).await?;
        tx.repo_mut().rebase_descendants().await?;
        if let Some(base) = base {
            let expression = jj_lib::revset::ResolvedRevsetExpression::commits(vec![base.clone()]);
            let descendants = expression
                .descendants()
                .minus(&expression)
                .evaluate(tx.repo())?;
            if descendants.stream().next().await.transpose()?.is_none() {
                let base = repo.store().get_commit_async(&base).await?;
                if base.description().starts_with("plak base ") {
                    tx.repo_mut().record_abandoned_commit(&base);
                    tx.repo_mut().rebase_descendants().await?;
                }
            }
        }
        child.verify()?;
        let repo = publish_checked(tx, "plak forget workspace", || {
            handle.verify()?;
            child.verify()
        })
        .await?;
        handle.verify_head(repo.op_id(), true).await?;
        handle
            .loader()
            .workspace_store()
            .forget(&[&child_name])
            .map_err(|error| uncertain("forget workspace registration", error.into()))?;
        git::update_pins(
            handle.backend()?,
            &[(base_ref, None)],
            git::PinMode::Replace,
        )
        .map_err(|source| uncertain("remove forgotten workspace base pin", source))?;
        handle.verify_head(repo.op_id(), true).await?;
        child.verify()?;
        drop(locked);
        std::fs::remove_dir_all(child.root())
            .map_err(|error| uncertain("remove forgotten workspace directory", error.into()))?;
        copy.invalidate();
        mutation.settle();
        Ok::<_, Error>(())
    })
    .map_err(|error| failure(&error))
}

#[cfg(test)]
pub(super) fn resolve(path: &Path, commit: &str) -> Option<String> {
    drive(async {
        let ws = JjWorkspaceHandle::admit(path).ok()?;
        let handle = ws.open(true).ok()?;
        let repo = handle.head().await.ok()?;
        let commit = repo
            .store()
            .get_commit_async(&CommitId::try_from_hex(commit)?)
            .await
            .ok()?;
        Some(commit.id().hex())
    })
}

async fn is_ancestor(repo: &ReadonlyRepo, ancestor: &CommitId, child: &CommitId) -> Result<bool> {
    git::check_commit(repo.store(), ancestor)?;
    git::check_commit(repo.store(), child)?;
    let index = repo.index();
    if !index.has_id(ancestor).await? || !index.has_id(child).await? {
        return Err(recovery(
            "JJ ancestry cannot be proved: commit missing from operation index",
        ));
    }
    index
        .is_ancestor(ancestor, child)
        .await
        .map_err(|error| phase("prove ancestry", error.into()))
}

pub(super) fn over(
    path: &Path,
    id: &str,
    candidate: &VcsSnapshot,
) -> std::result::Result<bool, VcsError> {
    drive(async {
        let ws = JjWorkspaceHandle::admit(path)?;
        let copy = JjWorkspaceHandle::admit(&path.join(".plak/workspaces").join(id))?;
        if !ws.same_repo(&copy) {
            return Err(recovery("copy no longer belongs to the launch repository"));
        }
        let handle = ws.open(true)?;
        let copy_handle = copy.open(true)?;
        let copy_ws = copy_handle.workspace()?;
        let repo = handle.head().await?;
        let (namespace, agent) =
            super::occupancy_vcs::copy_namespace_owner(handle.git_common(), id)
                .map_err(|error| error.detail)?;
        let name = WorkspaceNameBuf::from(
            super::occupancy_vcs::copy_names(&namespace[..8], &agent).jj_workspace,
        );
        if copy_ws.workspace_name() != &*name {
            return Err(recovery(
                "copy workspace name differs from its namespace identity",
            ));
        }
        let child = repo.view().get_wc_commit_id(&name).ok_or("copy missing")?;
        let ancestor =
            CommitId::try_from_hex(&candidate.commit).ok_or("invalid candidate identity")?;
        let answer = is_ancestor(&repo, &ancestor, child).await?;
        copy_handle.verify_name(&copy_ws)?;
        copy_handle.verify()?;
        handle.verify_head(repo.op_id(), true).await?;
        Ok::<_, Error>(answer)
    })
    .map_err(|error| failure(&error))
}

pub(super) fn dirty(path: &Path) -> bool {
    drive(status::observe(path, None)).unwrap_or(true)
}

async fn revset_count(
    repo: &ReadonlyRepo,
    left: &CommitId,
    right: &[CommitId],
    excluded_tree: Option<&MergedTree>,
) -> Result<u64> {
    let left = jj_lib::revset::ResolvedRevsetExpression::commits(vec![left.clone()]).ancestors();
    let right = jj_lib::revset::ResolvedRevsetExpression::commits(right.to_vec()).ancestors();
    let selected = left.minus(&right).evaluate(repo)?;
    let mut stream = selected.stream();
    let mut count = 0u64;
    while let Some(id) = stream.next().await {
        let id = id?;
        let commit = repo.store().get_commit_async(&id).await?;
        if !commit.is_empty(repo.index()).await?
            && excluded_tree.is_none_or(|tree| {
                tree.tree_ids_and_labels() != commit.tree().tree_ids_and_labels()
            })
        {
            count = count.saturating_add(1);
        }
    }
    Ok(count)
}
pub(super) fn ahead_behind(child: &Path, parent: &Path, base: Option<&str>) -> Option<(u64, u64)> {
    drive(async {
        let base = CommitId::try_from_hex(base?)?;
        let child = JjWorkspaceHandle::admit(child).ok()?;
        let parent = JjWorkspaceHandle::admit(parent).ok()?;
        if !child.same_repo(&parent) {
            return None;
        }
        let parent_handle = parent.open(true).ok()?;
        let child_handle = child.open(true).ok()?;
        let parent = parent_handle.workspace().ok()?;
        let child = child_handle.workspace().ok()?;
        let repo = parent_handle.head().await.ok()?;
        let child_commit = current(&repo, &child).await.ok()?;
        let parent_commit = current(&repo, &parent).await.ok()?;
        let base_commit = repo.store().get_commit_async(&base).await.ok()?;
        let counts = (
            revset_count(&repo, child_commit.id(), std::slice::from_ref(&base), None)
                .await
                .ok()?,
            revset_count(
                &repo,
                parent_commit.id(),
                base_commit.parent_ids(),
                Some(&base_commit.tree()),
            )
            .await
            .ok()?,
        );
        child_handle.verify().ok()?;
        child_handle.verify_name(&child).ok()?;
        parent_handle.verify_head(repo.op_id(), true).await.ok()?;
        Some(counts)
    })
}

#[cfg(test)]
pub(super) fn pin(
    path: &Path,
    namespace: &str,
    id: &str,
    commit: Option<&str>,
) -> std::result::Result<(), VcsError> {
    pin_transaction(
        path,
        namespace,
        &[(super::occupancy_vcs::candidate_ref(namespace, id), commit)],
        if id.starts_with("failed-") {
            git::PinMode::Create
        } else {
            git::PinMode::Same
        },
    )
}

pub(super) fn pin_references(
    path: &Path,
    namespace: &str,
    refs: &[(String, Option<&str>)],
    create_only: bool,
) -> std::result::Result<(), VcsError> {
    pin_transaction(
        path,
        namespace,
        refs,
        git::PinMode::from_create_only(create_only),
    )
}

fn pin_transaction(
    path: &Path,
    namespace: &str,
    refs: &[(String, Option<&str>)],
    mode: git::PinMode,
) -> std::result::Result<(), VcsError> {
    drive(async {
        let ws = JjWorkspaceHandle::admit(path)?;
        let mutation = ws.mutation().await;
        let handle = ws.open(false)?;
        let copy = handle.workspace()?;
        let _namespace_guard =
            super::occupancy_vcs::reserve_candidate_namespace(handle.git_common(), namespace)
                .map_err(|error| recovery(error.detail))?;
        handle.verify_name(&copy)?;
        let op = handle.sole_head(true).await?;
        handle.verify_head(&op, true).await?;
        git::update_pins(handle.backend()?, refs, mode)?;
        handle.verify_head(&op, true).await?;
        mutation.settle();
        Ok::<_, Error>(())
    })
    .map_err(|error| failure(&error))
}

pub(super) fn seal(
    path: &Path,
    namespace: &str,
    candidate: &str,
    base: &str,
) -> std::result::Result<VcsSnapshot, VcsError> {
    let reference = super::occupancy_vcs::candidate_ref(namespace, candidate);
    let base_reference = super::occupancy_vcs::candidate_base_ref(namespace, candidate);
    let create_only = candidate.starts_with("failed-");
    drive(async {
        let ws = JjWorkspaceHandle::admit(path)?;
        let mutation = ws.mutation().await;
        let handle = ws.open(false)?;
        let mut copy = handle.workspace()?;
        let _namespace_guard =
            super::occupancy_vcs::reserve_candidate_namespace(handle.git_common(), namespace)
                .map_err(|error| recovery(error.detail))?;
        if create_only {
            for name in [&reference, &base_reference] {
                if git::read_pin(handle.backend()?, name)?.is_some() {
                    return Err("create-only provenance pin already exists".into());
                }
            }
        }
        let (repo, commit, published) = snapshot_workspace(&handle, &mut copy).await?;
        let refs = [
            (reference.clone(), Some(commit.id().hex())),
            (base_reference, Some(base.to_owned())),
        ];
        let refs = refs
            .iter()
            .map(|(name, value)| (name.clone(), value.as_deref()))
            .collect::<Vec<_>>();
        git::update_pins(
            handle.backend()?,
            &refs,
            git::PinMode::from_create_only(create_only),
        )
        .map_err(|source| {
            if published {
                uncertain("retain seal provenance after snapshot publication", source)
            } else {
                source
            }
        })?;
        handle.verify_head(repo.op_id(), true).await?;
        mutation.settle();
        Ok::<_, Error>(description(&commit))
    })
    .map_err(|error| {
        let mut error = failure(&error);
        error.detail = safe_detail(format!("{reference}: {}", error.detail));
        error
    })
}

#[cfg(test)]
mod tests;
