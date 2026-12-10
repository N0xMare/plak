//! The [`VcsOps`] port and the production [`SystemVcs`] implementation.

use std::collections::BTreeSet;
use std::future::Future;
use std::pin::Pin;

use super::{
    AdoptFailure, AdoptLanding, AdoptRequest, BTreeMap, MintRequest, MintedCopy, OwnedAdopt,
    OwnedMint, Path, SessionVcs, VcsError, VcsErrorKind, VcsSnapshot, adopt_candidate,
    ahead_behind, copy_is_dirty, detect_vcs, jj_copy_is_over_candidate, jj_diverged_from_base,
    maintenance, mint_worktree_from, run_mint_hook, seal_candidate, unmint_copy, unpin_candidate,
    workspace_label,
};

/// One [`VcsOps`] answer, still being computed.
pub type VcsFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

fn ready<'a, T: Send + 'a>(value: T) -> VcsFuture<'a, T> {
    Box::pin(std::future::ready(value))
}

/// The VCS port the tree drives. Every method is a repository operation or
/// a filesystem question about a copy or a checkout, answered where the
/// workspace lives, and every answer is awaited: the tree never calls one
/// under its mutex or inside a writer, and never holds the mutex across a
/// seal, an adopt, a hook, or an unmint.
///
/// A question whose answer gates a destructive step or an adoption is
/// fallible, and an `Err` is never an "absent" answer: a port that cannot
/// reach the workspace answers `Err`, and the caller fails closed.
pub trait VcsOps: Send + Sync {
    /// Pins the parent's state as a base snapshot to carry to a copy on
    /// another runner.
    fn snapshot_base<'a>(
        &'a self,
        parent_cwd: &'a Path,
        namespace: &'a str,
        agent: &'a str,
    ) -> VcsFuture<'a, Result<VcsSnapshot, VcsError>> {
        let _ = (parent_cwd, namespace, agent);
        ready(Err(transfer_unavailable()))
    }

    /// Bundles `reference` of `repo` without what `exclude` names.
    fn bundle_create<'a>(
        &'a self,
        repo: &'a Path,
        reference: &'a str,
        exclude: &'a [String],
    ) -> VcsFuture<'a, Result<super::BundleFacts, VcsError>> {
        let _ = (repo, reference, exclude);
        ready(Err(transfer_unavailable()))
    }

    /// Up to `len` bytes of bundle `id` from `offset`.
    fn bundle_read<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        offset: u64,
        len: u64,
    ) -> VcsFuture<'a, Result<Vec<u8>, VcsError>> {
        let _ = (repo, id, offset, len);
        ready(Err(transfer_unavailable()))
    }

    /// Removes bundle `id`.
    fn bundle_drop<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let _ = (repo, id);
        ready(Err(transfer_unavailable()))
    }

    /// Writes one chunk of upload `id` into `repo` at `offset`.
    fn bundle_write<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        offset: u64,
        bytes: &'a [u8],
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let _ = (repo, id, offset, bytes);
        ready(Err(transfer_unavailable()))
    }

    /// Applies upload `id` to `repo` once it hashes to `digest`: the
    /// `fetch` refs from the bundle, then the `pins` under `namespace`.
    fn bundle_apply<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        digest: &'a str,
        namespace: &'a str,
        fetch: &'a [(String, String)],
        pins: &'a [(String, String)],
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let _ = (repo, id, digest, namespace, fetch, pins);
        ready(Err(transfer_unavailable()))
    }

    /// The commit `reference` names in `repo`, if any. An explicit
    /// `^{tree}` suffix asks for the commit's Git tree instead.
    fn ref_commit<'a>(
        &'a self,
        repo: &'a Path,
        reference: &'a str,
    ) -> VcsFuture<'a, Result<Option<String>, VcsError>> {
        let _ = (repo, reference);
        ready(Err(transfer_unavailable()))
    }

    /// Removes the transfer files under `repo` older than `max_age_secs`
    /// that no carry finished; how many it removed. A port that carries no
    /// copies has none.
    fn sweep_transfers<'a>(
        &'a self,
        repo: &'a Path,
        max_age_secs: u64,
    ) -> VcsFuture<'a, Result<u32, VcsError>> {
        let _ = (repo, max_age_secs);
        ready(Ok(0))
    }

    /// Computes a clean live-fork catch-up using object writes only.
    fn prepare_refresh<'a>(
        &'a self,
        _request: &'a super::RefreshRequest,
    ) -> VcsFuture<'a, Result<super::RefreshPreparation, VcsError>> {
        ready(Ok(super::RefreshPreparation::Skipped(
            "refresh is unavailable for this backend".into(),
        )))
    }

    /// Applies or reconciles the exact previously published refresh plan.
    fn apply_refresh<'a>(
        &'a self,
        _plan: &'a super::RefreshPlan,
        _recover: bool,
    ) -> VcsFuture<'a, Result<super::RefreshApplied, VcsError>> {
        ready(Err(VcsError::mint_unavailable(
            "refresh recovery is unavailable for this backend",
        )))
    }
    /// Proves normal sealing covers every non-disposable byte before reclaim.
    /// An optional seal additionally fences changes since preparation.
    fn check_reclaimable<'a>(
        &'a self,
        path: &'a Path,
        sealed: Option<&'a VcsSnapshot>,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let _ = (path, sealed);
        ready(Err(VcsError::mint_unavailable(
            "workspace coverage cannot be established",
        )))
    }
    /// Trims only a proven ignored, untracked root build cache in a stopped copy.
    /// Callers own a reclamation intent and must stop all occupant jobs first.
    fn trim_disposable_target<'a>(
        &'a self,
        path: &'a Path,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        let _ = path;
        ready(Ok(false))
    }
    /// Whether `path` names an existing filesystem object, following links.
    /// `Err` when the workspace cannot be asked.
    fn path_exists<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, Result<bool, VcsError>>;
    /// The names of the existing entries of `<launch>/.plak/workspaces/`, the
    /// JJ copy root, including a copy a crashed mint left without a row.
    /// `Err` when the workspace cannot be asked.
    fn jj_copy_dirs<'a>(
        &'a self,
        launch: &'a Path,
    ) -> VcsFuture<'a, Result<BTreeSet<String>, VcsError>>;
    /// Mints `agent_id`'s copy of `parent_cwd` under `launch`, over `base`
    /// when one is named and over the parent's own state otherwise.
    fn mint_from<'a>(
        &'a self,
        request: &'a MintRequest<'_>,
    ) -> VcsFuture<'a, Result<MintedCopy, VcsError>>;
    /// Whether the sealed JJ history has left its recorded mint base.
    fn history_left_base<'a>(
        &'a self,
        _path: &'a Path,
        _base: &'a str,
        _sealed: &'a str,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        ready(Ok(false))
    }

    /// Seals what the copy changed as `candidate_id`, pinned while its record is retained.
    fn seal<'a>(
        &'a self,
        child_path: &'a Path,
        namespace: &'a str,
        candidate_id: &'a str,
        base_commit: &'a str,
    ) -> VcsFuture<'a, Result<VcsSnapshot, VcsError>>;
    /// Drops the candidate's pin.
    fn unpin<'a>(
        &'a self,
        child_path: &'a Path,
        namespace: &'a str,
        candidate_id: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>>;
    /// Mirrors the committed workspace base during interrupted-adopt recovery.
    fn restore_copy_base<'a>(
        &'a self,
        path: &'a Path,
        namespace: &'a str,
        agent: &'a str,
        base: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>>;
    /// Lands `candidate` three-way onto `target_path`, refusing when the
    /// target moved past `expected_target` or the merge conflicts.
    fn adopt<'a>(
        &'a self,
        request: &'a AdoptRequest<'_>,
    ) -> VcsFuture<'a, Result<AdoptLanding, AdoptFailure>>;
    /// Runs a template's `on_mint` hook in `cwd`; `Err` is `HookFailed`
    /// with the bounded output excerpt as its detail.
    fn run_mint_hook<'a>(
        &'a self,
        cwd: &'a Path,
        command: &'a str,
        env: &'a BTreeMap<String, String>,
    ) -> VcsFuture<'a, Result<(), VcsError>>;
    /// Removes the copy at `path` and whatever the mint registered for it.
    fn unmint<'a>(
        &'a self,
        launch: &'a Path,
        path: &'a Path,
        namespace: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>>;
    /// Whether the copy has uncommitted changes, for presentation only.
    fn dirty<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, bool>;
    /// How far `child` has moved from `parent`, when both are readable; for
    /// presentation only.
    fn ahead_behind<'a>(
        &'a self,
        child: &'a Path,
        parent: &'a Path,
        base: Option<&'a str>,
    ) -> VcsFuture<'a, Option<(u64, u64)>>;
    /// The copy's branch or revision, for presentation only.
    fn label<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, Option<String>>;
    /// jj only: whether `path`'s chain carries anything beyond its base.
    fn diverged_from_base<'a>(
        &'a self,
        path: &'a Path,
        base_change_id: Option<&'a str>,
        base_commit: &'a str,
    ) -> VcsFuture<'a, Result<bool, VcsError>>;
    /// jj only: whether `copy_id`'s copy was minted over `candidate`.
    fn copy_is_over_candidate<'a>(
        &'a self,
        launch: &'a Path,
        copy_id: &'a str,
        candidate: &'a VcsSnapshot,
    ) -> VcsFuture<'a, Result<bool, VcsError>>;
}

fn transfer_unavailable() -> VcsError {
    VcsError::mint_unavailable("this port does not carry copies between runners")
}

/// The Git CLI / JJ CLI / shell hook implementation of [`VcsOps`]: the only one that ships.
///
/// Its repository work blocks, so each answer runs on Tokio's blocking pool
/// when a runtime is current. A started job runs to completion even if the
/// reply future is dropped.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemVcs;

/// Runs `work` on a blocking worker of the current runtime, or here when
/// there is none. A worker lost with its runtime answers `lost`; a panic in
/// `work` resumes in the poller.
fn blocking<'a, T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
    lost: impl FnOnce() -> T + Send + 'a,
) -> VcsFuture<'a, T> {
    Box::pin(async move {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return work();
        };
        match runtime.spawn_blocking(work).await {
            Ok(value) => value,
            Err(error) => match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_) => lost(),
            },
        }
    })
}

/// A presence question the filesystem could not answer.
fn presence_unknown(path: &Path, error: &std::io::Error) -> VcsError {
    VcsError::mint_unavailable(format!(
        "{} could not be inspected ({})",
        path.display(),
        error.kind()
    ))
}

fn lost_worker() -> VcsError {
    VcsError::mint_unavailable("the VCS worker was cancelled with its runtime")
}

/// The blocking implementations [`VcsOps`] runs on a blocking worker, one
/// per port method and under its name.
#[allow(
    clippy::unused_self,
    reason = "method form keeps the port's names for the in-crate repository tests"
)]
impl SystemVcs {
    pub(in crate::workspace) fn prepare_refresh(
        self,
        request: &super::RefreshRequest,
    ) -> Result<super::RefreshPreparation, VcsError> {
        super::refresh::prepare(request)
    }

    pub(in crate::workspace) fn apply_refresh(
        self,
        plan: &super::RefreshPlan,
        recover: bool,
    ) -> Result<super::RefreshApplied, VcsError> {
        super::refresh::apply(plan, recover)
    }

    pub(in crate::workspace) fn restore_copy_base(
        self,
        path: &Path,
        namespace: &str,
        agent: &str,
        base: &str,
    ) -> Result<(), VcsError> {
        let refs = [(super::copy_base_ref(namespace, agent), Some(base))];
        match SessionVcs::of_copy(path)? {
            SessionVcs::Git => super::pins::update(path, namespace, &refs, false),
            SessionVcs::Jj => super::jj::pin_references(path, namespace, &refs, false),
        }
    }

    pub(in crate::workspace) fn trim_disposable_target(
        self,
        path: &Path,
    ) -> Result<bool, VcsError> {
        maintenance::trim_disposable_target(path)
    }

    pub(in crate::workspace) fn check_reclaimable(
        self,
        path: &Path,
        sealed: Option<&VcsSnapshot>,
    ) -> Result<(), VcsError> {
        maintenance::check_reclaimable(path, sealed)
    }

    /// Whether `path` exists. A path that cannot be inspected (permission,
    /// I/O) is an error, never "absent".
    pub(in crate::workspace) fn path_exists(self, path: &Path) -> Result<bool, VcsError> {
        path.try_exists()
            .map_err(|error| presence_unknown(path, &error))
    }

    /// The directory names under the JJ copy root. A root that does not exist
    /// lists nothing; one that cannot be read, or an entry that cannot be
    /// inspected, is an error rather than an empty or shorter listing.
    pub(in crate::workspace) fn jj_copy_dirs(
        self,
        launch: &Path,
    ) -> Result<BTreeSet<String>, VcsError> {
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

    pub(in crate::workspace) fn mint_from(
        self,
        request: &MintRequest<'_>,
    ) -> Result<MintedCopy, VcsError> {
        mint_worktree_from(request)
    }

    pub(in crate::workspace) fn history_left_base(
        self,
        path: &Path,
        base: &str,
        sealed: &str,
    ) -> Result<bool, VcsError> {
        match detect_vcs(path)? {
            SessionVcs::Jj => super::jj::history_left_base(path, base, sealed),
            SessionVcs::Git => Ok(false),
        }
    }

    pub(in crate::workspace) fn seal(
        self,
        child_path: &Path,
        namespace: &str,
        candidate_id: &str,
        base_commit: &str,
    ) -> Result<VcsSnapshot, VcsError> {
        seal_candidate(child_path, namespace, candidate_id, base_commit)
    }

    pub(in crate::workspace) fn unpin(
        self,
        child_path: &Path,
        namespace: &str,
        candidate_id: &str,
    ) -> Result<(), VcsError> {
        unpin_candidate(child_path, namespace, candidate_id)
    }

    pub(in crate::workspace) fn adopt(
        self,
        request: &AdoptRequest<'_>,
    ) -> Result<AdoptLanding, AdoptFailure> {
        adopt_candidate(request)
    }

    pub(in crate::workspace) fn run_mint_hook(
        self,
        cwd: &Path,
        command: &str,
        env: &BTreeMap<String, String>,
    ) -> Result<(), VcsError> {
        run_mint_hook(cwd, command, env).map_err(VcsError::hook_failed)
    }

    pub(in crate::workspace) fn unmint(
        self,
        launch: &Path,
        path: &Path,
        namespace: &str,
    ) -> Result<(), VcsError> {
        unmint_copy(launch, path, namespace)
    }

    pub(in crate::workspace) fn dirty(self, path: &Path) -> bool {
        copy_is_dirty(path)
    }

    pub(in crate::workspace) fn ahead_behind(
        self,
        child: &Path,
        parent: &Path,
        base: Option<&str>,
    ) -> Option<(u64, u64)> {
        ahead_behind(child, parent, base)
    }

    pub(in crate::workspace) fn label(self, path: &Path) -> Option<String> {
        workspace_label(path)
    }

    pub(in crate::workspace) fn diverged_from_base(
        self,
        path: &Path,
        base_change_id: Option<&str>,
        base_commit: &str,
    ) -> Result<bool, VcsError> {
        jj_diverged_from_base(path, base_change_id, base_commit)
    }

    pub(in crate::workspace) fn copy_is_over_candidate(
        self,
        launch: &Path,
        copy_id: &str,
        candidate: &VcsSnapshot,
    ) -> Result<bool, VcsError> {
        jj_copy_is_over_candidate(launch, copy_id, candidate)
    }
}

impl VcsOps for SystemVcs {
    fn snapshot_base<'a>(
        &'a self,
        parent_cwd: &'a Path,
        namespace: &'a str,
        agent: &'a str,
    ) -> VcsFuture<'a, Result<VcsSnapshot, VcsError>> {
        let (cwd, namespace, agent) = (
            parent_cwd.to_owned(),
            namespace.to_owned(),
            agent.to_owned(),
        );
        blocking(
            move || super::transfer::snapshot_base(&cwd, &namespace, &agent),
            || Err(lost_worker()),
        )
    }

    fn bundle_create<'a>(
        &'a self,
        repo: &'a Path,
        reference: &'a str,
        exclude: &'a [String],
    ) -> VcsFuture<'a, Result<super::BundleFacts, VcsError>> {
        let (repo, reference, exclude) = (repo.to_owned(), reference.to_owned(), exclude.to_vec());
        blocking(
            move || super::transfer::bundle_create(&repo, &reference, &exclude),
            || Err(lost_worker()),
        )
    }

    fn bundle_read<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        offset: u64,
        len: u64,
    ) -> VcsFuture<'a, Result<Vec<u8>, VcsError>> {
        let (repo, id) = (repo.to_owned(), id.to_owned());
        blocking(
            move || super::transfer::bundle_read(&repo, &id, offset, len),
            || Err(lost_worker()),
        )
    }

    fn bundle_drop<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (repo, id) = (repo.to_owned(), id.to_owned());
        blocking(
            move || super::transfer::bundle_drop(&repo, &id),
            || Err(lost_worker()),
        )
    }

    fn bundle_write<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        offset: u64,
        bytes: &'a [u8],
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (repo, id, bytes) = (repo.to_owned(), id.to_owned(), bytes.to_vec());
        blocking(
            move || super::transfer::bundle_write(&repo, &id, offset, &bytes),
            || Err(lost_worker()),
        )
    }

    fn bundle_apply<'a>(
        &'a self,
        repo: &'a Path,
        id: &'a str,
        digest: &'a str,
        namespace: &'a str,
        fetch: &'a [(String, String)],
        pins: &'a [(String, String)],
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (repo, id, digest, namespace, fetch, pins) = (
            repo.to_owned(),
            id.to_owned(),
            digest.to_owned(),
            namespace.to_owned(),
            fetch.to_vec(),
            pins.to_vec(),
        );
        blocking(
            move || super::transfer::bundle_apply(&repo, &id, &digest, &namespace, &fetch, &pins),
            || Err(lost_worker()),
        )
    }

    fn ref_commit<'a>(
        &'a self,
        repo: &'a Path,
        reference: &'a str,
    ) -> VcsFuture<'a, Result<Option<String>, VcsError>> {
        let (repo, reference) = (repo.to_owned(), reference.to_owned());
        blocking(
            move || super::transfer::ref_commit(&repo, &reference),
            || Err(lost_worker()),
        )
    }

    fn sweep_transfers<'a>(
        &'a self,
        repo: &'a Path,
        max_age_secs: u64,
    ) -> VcsFuture<'a, Result<u32, VcsError>> {
        let repo = repo.to_owned();
        blocking(
            move || super::transfer::sweep(&repo, std::time::Duration::from_secs(max_age_secs)),
            || Err(lost_worker()),
        )
    }

    fn prepare_refresh<'a>(
        &'a self,
        request: &'a super::RefreshRequest,
    ) -> VcsFuture<'a, Result<super::RefreshPreparation, VcsError>> {
        let request = request.clone();
        blocking(
            move || Self.prepare_refresh(&request),
            || Err(lost_worker()),
        )
    }

    fn apply_refresh<'a>(
        &'a self,
        plan: &'a super::RefreshPlan,
        recover: bool,
    ) -> VcsFuture<'a, Result<super::RefreshApplied, VcsError>> {
        let plan = plan.clone();
        blocking(
            move || Self.apply_refresh(&plan, recover),
            || Err(lost_worker()),
        )
    }

    fn restore_copy_base<'a>(
        &'a self,
        path: &'a Path,
        namespace: &'a str,
        agent: &'a str,
        base: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (path, namespace, agent, base) = (
            path.to_owned(),
            namespace.to_owned(),
            agent.to_owned(),
            base.to_owned(),
        );
        blocking(
            move || Self.restore_copy_base(&path, &namespace, &agent, &base),
            || Err(lost_worker()),
        )
    }

    fn trim_disposable_target<'a>(
        &'a self,
        path: &'a Path,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        let path = path.to_owned();
        blocking(
            move || Self.trim_disposable_target(&path),
            || Err(lost_worker()),
        )
    }

    fn check_reclaimable<'a>(
        &'a self,
        path: &'a Path,
        sealed: Option<&'a VcsSnapshot>,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (path, sealed) = (path.to_owned(), sealed.cloned());
        blocking(
            move || Self.check_reclaimable(&path, sealed.as_ref()),
            || Err(lost_worker()),
        )
    }

    fn path_exists<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, Result<bool, VcsError>> {
        let path = path.to_owned();
        blocking(move || Self.path_exists(&path), || Err(lost_worker()))
    }

    fn jj_copy_dirs<'a>(
        &'a self,
        launch: &'a Path,
    ) -> VcsFuture<'a, Result<BTreeSet<String>, VcsError>> {
        let launch = launch.to_owned();
        blocking(move || Self.jj_copy_dirs(&launch), || Err(lost_worker()))
    }

    fn mint_from<'a>(
        &'a self,
        request: &'a MintRequest<'_>,
    ) -> VcsFuture<'a, Result<MintedCopy, VcsError>> {
        let request = OwnedMint::of(request);
        blocking(
            move || Self.mint_from(&request.request()),
            || Err(lost_worker()),
        )
    }

    fn history_left_base<'a>(
        &'a self,
        path: &'a Path,
        base: &'a str,
        sealed: &'a str,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        let (path, base, sealed) = (path.to_owned(), base.to_owned(), sealed.to_owned());
        blocking(
            move || Self.history_left_base(&path, &base, &sealed),
            || Err(lost_worker()),
        )
    }

    fn seal<'a>(
        &'a self,
        child_path: &'a Path,
        namespace: &'a str,
        candidate_id: &'a str,
        base_commit: &'a str,
    ) -> VcsFuture<'a, Result<VcsSnapshot, VcsError>> {
        let (path, namespace, candidate, base) = (
            child_path.to_owned(),
            namespace.to_owned(),
            candidate_id.to_owned(),
            base_commit.to_owned(),
        );
        blocking(
            move || Self.seal(&path, &namespace, &candidate, &base),
            || Err(lost_worker()),
        )
    }

    fn unpin<'a>(
        &'a self,
        child_path: &'a Path,
        namespace: &'a str,
        candidate_id: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (path, namespace, candidate) = (
            child_path.to_owned(),
            namespace.to_owned(),
            candidate_id.to_owned(),
        );
        blocking(
            move || Self.unpin(&path, &namespace, &candidate),
            || Err(lost_worker()),
        )
    }

    fn adopt<'a>(
        &'a self,
        request: &'a AdoptRequest<'_>,
    ) -> VcsFuture<'a, Result<AdoptLanding, AdoptFailure>> {
        let request = OwnedAdopt::of(request);
        blocking(
            move || Self.adopt(&request.request()),
            || Err(AdoptFailure::Unavailable(lost_worker().detail)),
        )
    }

    fn run_mint_hook<'a>(
        &'a self,
        cwd: &'a Path,
        command: &'a str,
        env: &'a BTreeMap<String, String>,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (cwd, command, env) = (cwd.to_owned(), command.to_owned(), env.clone());
        blocking(
            move || Self.run_mint_hook(&cwd, &command, &env),
            || {
                Err(VcsError::new(
                    VcsErrorKind::HookFailed,
                    lost_worker().detail,
                ))
            },
        )
    }

    fn unmint<'a>(
        &'a self,
        launch: &'a Path,
        path: &'a Path,
        namespace: &'a str,
    ) -> VcsFuture<'a, Result<(), VcsError>> {
        let (launch, path, namespace) = (launch.to_owned(), path.to_owned(), namespace.to_owned());
        blocking(
            move || Self.unmint(&launch, &path, &namespace),
            || Err(lost_worker()),
        )
    }

    fn dirty<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, bool> {
        let path = path.to_owned();
        blocking(move || Self.dirty(&path), || true)
    }

    fn ahead_behind<'a>(
        &'a self,
        child: &'a Path,
        parent: &'a Path,
        base: Option<&'a str>,
    ) -> VcsFuture<'a, Option<(u64, u64)>> {
        let (child, parent, base) = (child.to_owned(), parent.to_owned(), base.map(str::to_owned));
        blocking(
            move || Self.ahead_behind(&child, &parent, base.as_deref()),
            || None,
        )
    }

    fn label<'a>(&'a self, path: &'a Path) -> VcsFuture<'a, Option<String>> {
        let path = path.to_owned();
        blocking(move || Self.label(&path), || None)
    }

    fn diverged_from_base<'a>(
        &'a self,
        path: &'a Path,
        base_change_id: Option<&'a str>,
        base_commit: &'a str,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        let (path, change, commit) = (
            path.to_owned(),
            base_change_id.map(str::to_owned),
            base_commit.to_owned(),
        );
        blocking(
            move || Self.diverged_from_base(&path, change.as_deref(), &commit),
            || Err(lost_worker()),
        )
    }

    fn copy_is_over_candidate<'a>(
        &'a self,
        launch: &'a Path,
        copy_id: &'a str,
        candidate: &'a VcsSnapshot,
    ) -> VcsFuture<'a, Result<bool, VcsError>> {
        let (launch, copy_id, candidate) =
            (launch.to_owned(), copy_id.to_owned(), candidate.clone());
        blocking(
            move || Self.copy_is_over_candidate(&launch, &copy_id, &candidate),
            || Err(lost_worker()),
        )
    }
}
