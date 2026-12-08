//! Version control on a runner (spec 01 §8.4, spec 03 §14): the runner side
//! of the tree's [`VcsOps`] port, answered with the system port over the
//! runner's own filesystem.
//!
//! Questions arrive as unkeyed reads (`vcs.read`). Effects (a mint, seal,
//! adopt, unmint, hook, refresh or pin) arrive as `vcs.effect` steps keyed by
//! the tree's stage, so the runner runs each step at most once and a host
//! that loses the link replays it by key.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::workspace::occupancy_vcs::{
    AdoptFailure, AdoptLanding, OwnedAdopt, OwnedMint, RefreshPlan, RefreshRequest, SystemVcs,
    VcsError, VcsOps, VcsSnapshot,
};
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFailure, ServeFuture};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One question or effect, as the link carries it.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum VcsCall {
    PathExists {
        path: PathBuf,
    },
    JjCopyDirs {
        launch: PathBuf,
    },
    Label {
        path: PathBuf,
    },
    Dirty {
        path: PathBuf,
    },
    AheadBehind {
        child: PathBuf,
        parent: PathBuf,
        base: Option<String>,
    },
    DivergedFromBase {
        path: PathBuf,
        base_change_id: Option<String>,
        base_commit: String,
    },
    CopyIsOverCandidate {
        launch: PathBuf,
        copy_id: String,
        candidate: VcsSnapshot,
    },
    HistoryLeftBase {
        path: PathBuf,
        base: String,
        sealed: String,
    },
    CheckReclaimable {
        path: PathBuf,
        sealed: Option<VcsSnapshot>,
    },
    PrepareRefresh {
        request: RefreshRequest,
    },
    Mint {
        request: OwnedMint,
    },
    Seal {
        child_path: PathBuf,
        namespace: String,
        candidate_id: String,
        base_commit: String,
    },
    Unpin {
        child_path: PathBuf,
        namespace: String,
        candidate_id: String,
    },
    RestoreCopyBase {
        path: PathBuf,
        namespace: String,
        agent: String,
        base: String,
    },
    Adopt {
        request: Box<OwnedAdopt>,
    },
    MintHook {
        cwd: PathBuf,
        command: String,
        env: BTreeMap<String, String>,
    },
    Unmint {
        launch: PathBuf,
        path: PathBuf,
        namespace: String,
    },
    ApplyRefresh {
        plan: RefreshPlan,
        recover: bool,
    },
    TrimDisposableTarget {
        path: PathBuf,
    },
    TransferRoot {
        runner_id: String,
        tree_id: String,
    },
    SweepTransfers {
        repo: PathBuf,
        max_age_secs: u64,
    },
    SnapshotBase {
        parent_cwd: PathBuf,
        namespace: String,
        agent: String,
    },
    BundleCreate {
        repo: PathBuf,
        reference: String,
        exclude: Vec<String>,
    },
    BundleRead {
        repo: PathBuf,
        id: String,
        offset: u64,
        len: u64,
    },
    BundleDrop {
        repo: PathBuf,
        id: String,
    },
    BundleWrite {
        repo: PathBuf,
        id: String,
        offset: u64,
        /// The chunk, lowercase hex.
        bytes: String,
    },
    BundleApply {
        repo: PathBuf,
        id: String,
        digest: String,
        namespace: String,
        fetch: Vec<(String, String)>,
        pins: Vec<(String, String)>,
    },
    RefCommit {
        repo: PathBuf,
        reference: String,
    },
}

impl VcsCall {
    /// Every workspace path the call touches, which the runner must admit.
    fn paths(&self) -> Vec<&Path> {
        match self {
            Self::PathExists { path }
            | Self::Label { path }
            | Self::Dirty { path }
            | Self::DivergedFromBase { path, .. }
            | Self::HistoryLeftBase { path, .. }
            | Self::CheckReclaimable { path, .. }
            | Self::RestoreCopyBase { path, .. }
            | Self::TrimDisposableTarget { path } => vec![path],
            Self::TransferRoot { .. } => Vec::new(),
            Self::SnapshotBase { parent_cwd, .. } => vec![parent_cwd],
            Self::BundleCreate { repo, .. }
            | Self::BundleRead { repo, .. }
            | Self::BundleDrop { repo, .. }
            | Self::BundleWrite { repo, .. }
            | Self::BundleApply { repo, .. }
            | Self::RefCommit { repo, .. }
            | Self::SweepTransfers { repo, .. } => vec![repo],
            Self::JjCopyDirs { launch } | Self::CopyIsOverCandidate { launch, .. } => {
                vec![launch]
            }
            Self::AheadBehind { child, parent, .. } => vec![child, parent],
            Self::PrepareRefresh { request } => vec![&request.parent, &request.child],
            Self::ApplyRefresh { plan, .. } => vec![&plan.request.parent, &plan.request.child],
            Self::Mint { request } => {
                let request = request.request();
                vec![request.launch, request.parent_cwd]
            }
            Self::Seal { child_path, .. } | Self::Unpin { child_path, .. } => vec![child_path],
            Self::Adopt { request } => {
                let request = request.request();
                vec![request.target_path, request.child_path]
            }
            Self::MintHook { cwd, .. } => vec![cwd],
            Self::Unmint { launch, path, .. } => vec![launch, path],
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(text.get(index..index + 2)?, 16).ok())
        .collect()
}

/// Which workspace paths the runner side answers about.
pub type VcsPathAdmission = dyn Fn(&Path) -> bool + Send + Sync;

/// The runner side: answers `vcs.read` and `vcs.effect` with the system
/// port over this machine's filesystem, for paths `admits` accepts. A call
/// naming any other path is refused unavailable, with no effect. Copies
/// that cross from another runner are minted from each tree's mirror under
/// `copies_root`; without one, this runner takes none.
#[must_use]
pub fn vcs_runner_extension(
    admits: Arc<VcsPathAdmission>,
    copies_root: Option<PathBuf>,
) -> Arc<dyn RunnerExtension> {
    Arc::new(VcsExtension {
        admits,
        copies_root,
    })
}

struct VcsExtension {
    admits: Arc<VcsPathAdmission>,
    copies_root: Option<PathBuf>,
}

impl RunnerExtension for VcsExtension {
    fn reclamation_path(&self, verb: RunnerVerb, payload: &Value) -> Option<PathBuf> {
        if !matches!(verb, RunnerVerb::VcsRead | RunnerVerb::VcsEffect) {
            return None;
        }
        match serde_json::from_value::<VcsCall>(payload.clone()).ok()? {
            VcsCall::CheckReclaimable { path, .. }
            | VcsCall::Unmint { path, .. }
            | VcsCall::TrimDisposableTarget { path } => Some(path),
            _ => None,
        }
    }
    fn serve(&self, verb: RunnerVerb, payload: Value) -> ServeFuture {
        if !matches!(verb, RunnerVerb::VcsRead | RunnerVerb::VcsEffect) {
            return Box::pin(std::future::ready(Err(ServeFailure::Unsupported)));
        }
        let admits = Arc::clone(&self.admits);
        let copies_root = self.copies_root.clone();
        Box::pin(async move {
            let Ok(call) = serde_json::from_value::<VcsCall>(payload) else {
                return Err(ServeFailure::Unsupported);
            };
            // A question asked as an effect, or an effect asked as a
            // question, is not a call this side answers.
            if call.is_effect() != (verb == RunnerVerb::VcsEffect) {
                return Err(ServeFailure::Unsupported);
            }
            // Only an absolute path without `..` reaches the admission, so
            // a prefix check cannot be walked out of.
            let plain = |path: &Path| {
                path.is_absolute()
                    && !path
                        .components()
                        .any(|part| matches!(part, std::path::Component::ParentDir))
            };
            if !call
                .paths()
                .into_iter()
                .all(|path| plain(path) && admits(path))
            {
                return answer::<()>(Err(VcsError::mint_unavailable(
                    "the runner does not serve this workspace",
                )));
            }
            if let VcsCall::TransferRoot { runner_id, tree_id } = &call {
                return answer(transfer_root(copies_root.as_deref(), runner_id, tree_id));
            }
            serve(call).await
        })
    }
}

impl VcsCall {
    const fn is_effect(&self) -> bool {
        matches!(
            self,
            Self::Mint { .. }
                | Self::Seal { .. }
                | Self::Unpin { .. }
                | Self::RestoreCopyBase { .. }
                | Self::Adopt { .. }
                | Self::MintHook { .. }
                | Self::Unmint { .. }
                | Self::ApplyRefresh { .. }
                | Self::TrimDisposableTarget { .. }
                | Self::SnapshotBase { .. }
                | Self::BundleCreate { .. }
                | Self::BundleDrop { .. }
                | Self::BundleWrite { .. }
                | Self::BundleApply { .. }
                | Self::SweepTransfers { .. }
        )
    }
}

fn answer<T: Serialize>(result: Result<T, VcsError>) -> Result<Value, ServeFailure> {
    serde_json::to_value(result).map_err(|_| ServeFailure::Unsupported)
}

/// The mirror of tree `tree_id` under `copies_root`, keyed by the runner
/// that keeps it, so runners sharing a copies root keep apart mirrors.
fn transfer_root(
    copies_root: Option<&Path>,
    runner_id: &str,
    tree_id: &str,
) -> Result<PathBuf, VcsError> {
    let copies_root = copies_root.ok_or_else(|| {
        VcsError::mint_unavailable("this runner takes no copies from other runners")
    })?;
    let plain = |id: &str| {
        !id.is_empty()
            && id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    };
    if !plain(runner_id) || !plain(tree_id) {
        return Err(VcsError::mint_unavailable("invalid runner or tree id"));
    }
    Ok(copies_root.join(runner_id).join(tree_id))
}

/// Runs one admitted call through the system port.
async fn serve(call: VcsCall) -> Result<Value, ServeFailure> {
    let vcs = SystemVcs;
    match call {
        VcsCall::PathExists { path } => answer(vcs.path_exists(&path).await),
        VcsCall::JjCopyDirs { launch } => answer(vcs.jj_copy_dirs(&launch).await),
        VcsCall::Label { path } => answer::<Option<String>>(Ok(vcs.label(&path).await)),
        VcsCall::Dirty { path } => answer::<bool>(Ok(vcs.dirty(&path).await)),
        VcsCall::AheadBehind {
            child,
            parent,
            base,
        } => answer::<Option<(u64, u64)>>(Ok(vcs
            .ahead_behind(&child, &parent, base.as_deref())
            .await)),
        VcsCall::DivergedFromBase {
            path,
            base_change_id,
            base_commit,
        } => answer(
            vcs.diverged_from_base(&path, base_change_id.as_deref(), &base_commit)
                .await,
        ),
        VcsCall::CopyIsOverCandidate {
            launch,
            copy_id,
            candidate,
        } => answer(
            vcs.copy_is_over_candidate(&launch, &copy_id, &candidate)
                .await,
        ),
        VcsCall::HistoryLeftBase { path, base, sealed } => {
            answer(vcs.history_left_base(&path, &base, &sealed).await)
        }
        VcsCall::CheckReclaimable { path, sealed } => {
            answer(vcs.check_reclaimable(&path, sealed.as_ref()).await)
        }
        VcsCall::PrepareRefresh { request } => answer(vcs.prepare_refresh(&request).await),
        VcsCall::Mint { request } => answer(vcs.mint_from(&request.request()).await),
        VcsCall::Seal {
            child_path,
            namespace,
            candidate_id,
            base_commit,
        } => answer(
            vcs.seal(&child_path, &namespace, &candidate_id, &base_commit)
                .await,
        ),
        VcsCall::Unpin {
            child_path,
            namespace,
            candidate_id,
        } => answer(vcs.unpin(&child_path, &namespace, &candidate_id).await),
        VcsCall::RestoreCopyBase {
            path,
            namespace,
            agent,
            base,
        } => answer(
            vcs.restore_copy_base(&path, &namespace, &agent, &base)
                .await,
        ),
        VcsCall::Adopt { request } => {
            answer::<Result<AdoptLanding, AdoptFailure>>(Ok(vcs.adopt(&request.request()).await))
        }
        VcsCall::MintHook { cwd, command, env } => {
            answer(vcs.run_mint_hook(&cwd, &command, &env).await)
        }
        VcsCall::Unmint {
            launch,
            path,
            namespace,
        } => answer(vcs.unmint(&launch, &path, &namespace).await),
        VcsCall::ApplyRefresh { plan, recover } => answer(vcs.apply_refresh(&plan, recover).await),
        VcsCall::TrimDisposableTarget { path } => answer(vcs.trim_disposable_target(&path).await),
        transfer => serve_transfer(transfer).await,
    }
}

/// [`serve`] for the calls that carry copies between runners.
async fn serve_transfer(call: VcsCall) -> Result<Value, ServeFailure> {
    let vcs = SystemVcs;
    match call {
        VcsCall::TransferRoot { .. } => answer::<PathBuf>(Err(VcsError::mint_unavailable(
            "this runner takes no copies from other runners",
        ))),
        VcsCall::SnapshotBase {
            parent_cwd,
            namespace,
            agent,
        } => answer(vcs.snapshot_base(&parent_cwd, &namespace, &agent).await),
        VcsCall::BundleCreate {
            repo,
            reference,
            exclude,
        } => answer(vcs.bundle_create(&repo, &reference, &exclude).await),
        VcsCall::BundleRead {
            repo,
            id,
            offset,
            len,
        } => answer(
            vcs.bundle_read(&repo, &id, offset, len)
                .await
                .map(|bytes| hex(&bytes)),
        ),
        VcsCall::BundleDrop { repo, id } => answer(vcs.bundle_drop(&repo, &id).await),
        VcsCall::BundleWrite {
            repo,
            id,
            offset,
            bytes,
        } => match unhex(&bytes) {
            Some(bytes) => answer(vcs.bundle_write(&repo, &id, offset, &bytes).await),
            None => Err(ServeFailure::Unsupported),
        },
        VcsCall::BundleApply {
            repo,
            id,
            digest,
            namespace,
            fetch,
            pins,
        } => answer(
            vcs.bundle_apply(&repo, &id, &digest, &namespace, &fetch, &pins)
                .await,
        ),
        VcsCall::RefCommit { repo, reference } => answer(vcs.ref_commit(&repo, &reference).await),
        VcsCall::SweepTransfers { repo, max_age_secs } => {
            answer(vcs.sweep_transfers(&repo, max_age_secs).await)
        }
        _ => Err(ServeFailure::Unsupported),
    }
}

#[cfg(test)]
mod tests;
