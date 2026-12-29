//! Version control on a runner (spec 01 §8.4, spec 03 §14): the runner side
//! of the tree’s VCS calls over this machine’s filesystem.
//!
//! Questions arrive as unkeyed reads (`vcs.read`). Effects (a mint, seal,
//! adopt, unmint, hook, refresh or pin) arrive as `vcs.effect` steps keyed by
//! the tree's stage, so the runner runs each step at most once and a host
//! that loses the link replays it by key.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::workspace::occupancy_vcs::{
    self as vcs, AdoptFailure, AdoptLanding, VcsError, transfer,
};
use plakd_wire_types::vcs::{RefreshPreparation, VcsCall};
use plakous::tools::runner::{RunnerExtension, RunnerVerb, ServeFailure, ServeFuture, hex, unhex};
use serde::Serialize;
use serde_json::Value;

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
            tokio::task::spawn_blocking(move || {
                if let VcsCall::Clone { repository, .. } = &call
                    && let Some(source) = repository.local_path()
                    && !vcs::contained::source(source, &*admits)
                {
                    return answer::<()>(Err(VcsError::mint_failed(format!(
                        "{} could not be cloned: it does not appear to be a git repository \
                         that lies whole in the folders this runner serves",
                        repository.as_str()
                    ))));
                }
                serve(call)
            })
            .await
            .unwrap_or_else(|error| match error.try_into_panic() {
                Ok(panic) => std::panic::resume_unwind(panic),
                Err(_) => answer::<()>(Err(VcsError::mint_unavailable(
                    "the VCS worker was cancelled with its runtime",
                ))),
            })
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
fn serve(call: VcsCall) -> Result<Value, ServeFailure> {
    match call {
        VcsCall::PathExists { path } => answer(vcs::path_exists(&path)),
        VcsCall::JjCopyDirs { launch } => answer(vcs::jj_copy_dirs(&launch)),
        VcsCall::Label { path } => answer::<Option<String>>(Ok(vcs::workspace_label(&path))),
        VcsCall::Dirty { path } => answer::<bool>(Ok(vcs::copy_is_dirty(&path))),
        VcsCall::AheadBehind {
            child,
            parent,
            base,
        } => answer::<Option<(u64, u64)>>(Ok(vcs::ahead_behind(&child, &parent, base.as_deref()))),
        VcsCall::DivergedFromBase {
            path,
            base_change_id,
            base_commit,
        } => answer(vcs::jj_diverged_from_base(
            &path,
            base_change_id.as_deref(),
            &base_commit,
        )),
        VcsCall::CopyIsOverCandidate {
            launch,
            copy_id,
            candidate,
        } => answer(vcs::jj_copy_is_over_candidate(
            &launch, &copy_id, &candidate,
        )),
        VcsCall::HistoryLeftBase { path, base, sealed } => {
            answer(vcs::history_left_base(&path, &base, &sealed))
        }
        VcsCall::CheckReclaimable { path, sealed } => {
            answer(vcs::maintenance::check_reclaimable(&path, sealed.as_ref()))
        }
        VcsCall::PrepareRefresh { request } => answer(vcs::refresh::prepare(&request)),
        VcsCall::Mint { request } => answer(vcs::mint_worktree_from(&request.request())),
        VcsCall::Seal {
            child_path,
            namespace,
            candidate_id,
            base_commit,
        } => answer(vcs::seal_candidate(
            &child_path,
            &namespace,
            &candidate_id,
            &base_commit,
        )),
        VcsCall::Unpin {
            child_path,
            namespace,
            candidate_id,
        } => answer(vcs::unpin_candidate(&child_path, &namespace, &candidate_id)),
        VcsCall::RestoreCopyBase {
            path,
            namespace,
            agent,
            base,
        } => answer(vcs::restore_copy_base(&path, &namespace, &agent, &base)),
        VcsCall::Adopt { request } => answer::<Result<AdoptLanding, AdoptFailure>>(Ok(
            vcs::adopt_candidate(&request.request()),
        )),
        VcsCall::MintHook { cwd, command, env } => {
            answer(vcs::run_mint_hook(&cwd, &command, &env).map_err(VcsError::hook_failed))
        }
        VcsCall::Unmint {
            launch,
            path,
            namespace,
        } => answer(vcs::unmint_copy(&launch, &path, &namespace)),
        VcsCall::ApplyRefresh { plan, recover } => answer(vcs::refresh::apply(&plan, recover)),
        VcsCall::TrimDisposableTarget { path } => {
            answer(vcs::maintenance::trim_disposable_target(&path))
        }
        transfer => serve_transfer(transfer),
    }
}

/// [`serve`] for the calls that carry copies between runners, or a
/// repository to one.
fn serve_transfer(call: VcsCall) -> Result<Value, ServeFailure> {
    match call {
        VcsCall::TransferRoot { .. } => answer::<PathBuf>(Err(VcsError::mint_unavailable(
            "this runner takes no copies from other runners",
        ))),
        VcsCall::SnapshotBase {
            parent_cwd,
            namespace,
            agent,
        } => answer(transfer::snapshot_base(&parent_cwd, &namespace, &agent)),
        VcsCall::BundleCreate {
            repo,
            reference,
            exclude,
        } => answer(transfer::bundle_create(&repo, &reference, &exclude)),
        VcsCall::BundleRead {
            repo,
            id,
            offset,
            len,
        } => answer(transfer::bundle_read(&repo, &id, offset, len).map(|bytes| hex(&bytes))),
        VcsCall::BundleDrop { repo, id } => answer(transfer::bundle_drop(&repo, &id)),
        VcsCall::BundleWrite {
            repo,
            id,
            offset,
            bytes,
        } => match unhex(&bytes).ok() {
            Some(bytes) => answer(transfer::bundle_write(&repo, &id, offset, &bytes)),
            None => Err(ServeFailure::Unsupported),
        },
        VcsCall::BundleApply {
            repo,
            id,
            digest,
            namespace,
            fetch,
            pins,
        } => answer(transfer::bundle_apply(
            &repo, &id, &digest, &namespace, &fetch, &pins,
        )),
        VcsCall::Clone { repository, path } => {
            answer(vcs::clone::clone_repository(&repository, &path))
        }
        VcsCall::RefCommit { repo, reference } => answer(transfer::ref_commit(&repo, &reference)),
        VcsCall::SweepTransfers { repo, max_age_secs } => answer(transfer::sweep(
            &repo,
            std::time::Duration::from_secs(max_age_secs),
        )),
        _ => Err(ServeFailure::Unsupported),
    }
}

#[cfg(test)]
mod tests;
