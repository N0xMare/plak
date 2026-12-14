//! Version control on a runner (spec 01 §8.4, spec 03 §14): the runner side
//! of the tree's [`VcsOps`] port, answered with the system port over the
//! runner's own filesystem.
//!
//! Questions arrive as unkeyed reads (`vcs.read`). Effects (a mint, seal,
//! adopt, unmint, hook, refresh or pin) arrive as `vcs.effect` steps keyed by
//! the tree's stage, so the runner runs each step at most once and a host
//! that loses the link replays it by key.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::workspace::occupancy_vcs::{AdoptFailure, AdoptLanding, SystemVcs, VcsError, VcsOps};
use plakd_wire_types::vcs::{RefreshPreparation, VcsCall};
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFailure, ServeFuture};
use serde::Serialize;
use serde_json::Value;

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

/// Why a refresh is skipped while its child's copy has a process running.
const JOBS_RUNNING: &str = "child has running background jobs";

impl RunnerExtension for VcsExtension {
    /// A refresh is prepared only in a quiet copy: merging into a copy while
    /// the child's background build or test runs in it could break that run.
    fn quiet_workspace(&self, verb: RunnerVerb, payload: &Value) -> Option<(PathBuf, Value)> {
        if verb != RunnerVerb::VcsRead {
            return None;
        }
        let VcsCall::PrepareRefresh { request } =
            serde_json::from_value::<VcsCall>(payload.clone()).ok()?
        else {
            return None;
        };
        if !(request.child.is_absolute() && (self.admits)(&request.child)) {
            return None;
        }
        let skipped =
            answer::<RefreshPreparation>(Ok(RefreshPreparation::Skipped(JOBS_RUNNING.to_owned())))
                .ok()?;
        Some((request.child, skipped))
    }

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
