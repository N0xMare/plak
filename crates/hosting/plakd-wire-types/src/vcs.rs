//! The runner VCS protocol (spec 01 §8.4, spec 03 §14): the calls a tree
//! sends a runner as `vcs.read` and `vcs.effect` payloads, and the DTOs they
//! carry and answer with. One definition serves the runner that answers and
//! the hosted tree that asks, so both speak the same bytes.
//!
//! Nothing here runs a VCS. A call names a repository operation; the
//! runner's system port does the work and answers `Result<T, VcsError>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::topology::{ConflictPath, WorkspaceMode};

/// One `snapshot(path)` result. For git `content` is the written
/// tree id and `commit` is the `commit-tree` commit; for JJ `content` hashes
/// the merged tree IDs and conflict labels with explicit framing.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct VcsSnapshot {
    /// Seal observation: the recorded mint base is no longer an ancestor.
    pub history_left_base: bool,
    /// The commit the snapshot is pinned to.
    pub commit: String,
    /// What the snapshot's content hashes to: a git tree id, or a digest of
    /// the JJ tree identity.
    pub content: String,
    /// The jj change the snapshot sits on; `None` on git.
    pub change_id: Option<String>,
}

impl VcsSnapshot {
    /// The `expected_target` token: `<commit>:<content>`.
    pub fn token(&self) -> String {
        format!("{}:{}", self.commit, self.content)
    }

    /// Accepts the full token, the commit alone, or the content alone so a
    /// model can quote whichever id it was handed.
    pub fn matches_expectation(&self, expected: &str) -> bool {
        let expected = expected.trim();
        !expected.is_empty()
            && (expected == self.token() || expected == self.commit || expected == self.content)
    }
}

/// One freshly minted copy: where it is, what it is on, and
/// the base a later seal and adopt three-way against.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MintedCopy {
    /// The copy's own directory.
    pub path: PathBuf,
    /// The branch a `fork` copy took; `None` for a detached `snapshot` copy.
    pub branch: Option<String>,
    /// The snapshot the copy was minted from.
    pub base: VcsSnapshot,
}

/// A pinned textual merge which has not changed the target checkout.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ConflictCandidate {
    /// Conflicted merge result, materialized as markers in a resolver.
    pub snapshot: VcsSnapshot,
    /// Exact target snapshot used as the merge's base.
    pub base: VcsSnapshot,
}

/// Identity reserved by the tree for a conflict result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ConflictPin {
    /// Candidate id, including its reserved conflict ordinal.
    pub id: String,
    /// Stable wrapper label.
    pub label: String,
}

/// A resolution also accepts this source candidate and advances its copy.
#[derive(Clone, Copy)]
pub struct ResolvedSource<'a> {
    /// Original work candidate's identity.
    pub candidate_id: &'a str,
    /// Retained copy's producer, absent after reclamation.
    pub agent_id: Option<&'a str>,
    /// Original work, never the conflict markers or resolver snapshot.
    pub commit: &'a str,
}

/// Why an adopt did not land. Never a success status.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum AdoptFailure {
    /// The backend cannot apply this adoption mode; nothing was applied.
    NotApplicable(String),
    /// Repository publication or checkout needs explicit reconciliation.
    RecoveryRequired(String),
    /// Three-way merge conflicted; the child copy is retained untouched.
    Conflict {
        /// All conflicted paths and their kinds.
        paths: Vec<ConflictPath>,
        /// Present only for an ordinary, entirely textual conflict.
        candidate: Option<Box<ConflictCandidate>>,
    },
    /// The target moved under the adopt; nothing was applied. Carries the
    /// current target token.
    TargetChanged(String),
    /// The VCS could not be driven at all.
    Unavailable(String),
}

/// What a landed adopt changed in the caller's own copy.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AdoptLanding {
    /// The target's token before the landing.
    pub target_before: String,
    /// The target's token after it.
    pub target_after: String,
    /// How many files the landing touched.
    pub files_changed: u32,
    /// Every path the landing touched, in diff order. The receipt keeps at
    /// most [`ADOPT_RECEIPT_FILE_LIMIT`] of them.
    pub files: Vec<ChangedPath>,
    /// A replacement child base if a backend changes the child's tree while
    /// adopting. The Git and JJ backends leave the tree unchanged and
    /// return `None`, so the adopted candidate is the next baseline.
    pub child_base: Option<VcsSnapshot>,
}

/// How many changed paths an adopt receipt names. `files_changed` stays the
/// full count.
pub const ADOPT_RECEIPT_FILE_LIMIT: usize = 64;

/// Added, modified, deleted, renamed, or a type change.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ChangeKind {
    /// The path was added.
    Added,
    /// The path's contents changed.
    Modified,
    /// The path was removed.
    Deleted,
    /// The path was renamed. `from` names the old path.
    Renamed,
    /// The path changed type.
    TypeChanged,
}

/// One path a landing changed.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ChangedPath {
    /// What happened to the path.
    pub status: ChangeKind,
    /// The path after the change.
    pub path: String,
    /// The previous path of a rename.
    pub from: Option<String>,
}

impl ChangeKind {
    fn letter(self) -> char {
        match self {
            Self::Added => 'A',
            Self::Modified => 'M',
            Self::Deleted => 'D',
            Self::Renamed => 'R',
            Self::TypeChanged => 'T',
        }
    }
}

impl ChangedPath {
    /// `"M src/lib.rs"` or `"R old.rs -> new.rs"`.
    #[must_use]
    pub fn receipt_line(&self) -> String {
        if self.status == ChangeKind::Renamed {
            let from = self.from.as_deref().unwrap_or("");
            return format!("R {from} -> {}", self.path);
        }
        format!("{} {}", self.status.letter(), self.path)
    }
}

impl AdoptLanding {
    /// Receipt file lines, cut at [`ADOPT_RECEIPT_FILE_LIMIT`].
    #[must_use]
    pub fn receipt_files(&self) -> (Vec<String>, bool) {
        let truncated = self.files.len() > ADOPT_RECEIPT_FILE_LIMIT;
        let files = self
            .files
            .iter()
            .take(ADOPT_RECEIPT_FILE_LIMIT)
            .map(ChangedPath::receipt_line)
            .collect();
        (files, truncated)
    }
}

/// Why a VCS operation did not run. Deliberately not a
/// topology error: this module knows nothing about the tree, and the tree
/// maps each kind onto its own wire code.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum VcsErrorKind {
    /// Work is preserved but repository or checkout state needs explicit recovery.
    RecoveryRequired,
    /// No git or jj identity, or the tool could not be driven at all.
    MintUnavailable,
    /// The copy could not be minted.
    MintFailed,
    /// The candidate could not be pinned or its divergence could not be read.
    SealFailed,
    /// The `on_mint` hook failed or timed out.
    HookFailed,
}

/// Coverage evidence governing whether disposable cache trimming is safe.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum ReclamationRefusal {
    /// Static content cannot be covered by normal sealing.
    StaticCoverage,
    /// The working copy changed after its acknowledged seal.
    ChangedAfterSeal,
}

/// A refusal from the VCS, typed so the caller can name it on its own wire
/// without the workspace module knowing that wire.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct VcsError {
    /// What kind of refusal it is.
    pub kind: VcsErrorKind,
    /// The bounded operator-facing detail.
    pub detail: String,
    /// Typed coverage refusal, absent for operational or unclassified failures.
    pub reclamation_refusal: Option<ReclamationRefusal>,
}

impl VcsError {
    /// A refusal of `kind` with `detail`.
    #[must_use]
    pub fn new(kind: VcsErrorKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            reclamation_refusal: None,
        }
    }

    /// Creates a coverage refusal without classifying operational errors as static.
    #[must_use]
    pub fn reclamation_refused(class: ReclamationRefusal, detail: impl Into<String>) -> Self {
        Self {
            reclamation_refusal: Some(class),
            ..Self::mint_unavailable(detail)
        }
    }

    /// No `git` or `jj` identity to mint from.
    #[must_use]
    pub fn mint_unavailable(detail: impl Into<String>) -> Self {
        Self::new(VcsErrorKind::MintUnavailable, detail)
    }

    /// The VCS was there but refused the mint.
    #[must_use]
    pub fn mint_failed(detail: impl Into<String>) -> Self {
        Self::new(VcsErrorKind::MintFailed, detail)
    }

    /// The seal could not be written or pinned.
    #[must_use]
    pub fn seal_failed(detail: impl Into<String>) -> Self {
        Self::new(VcsErrorKind::SealFailed, detail)
    }

    /// A template's `on_mint` hook exited non-zero or timed out.
    #[must_use]
    pub fn hook_failed(detail: impl Into<String>) -> Self {
        Self::new(VcsErrorKind::HookFailed, detail)
    }
}

impl std::fmt::Display for VcsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.detail)
    }
}
/// Identity and immutable inputs for one copy mint.
pub struct MintRequest<'a> {
    /// Checkout owning all copies.
    pub launch: &'a Path,
    /// Logical owner of the new copy.
    pub agent_id: &'a str,
    /// Full tree digest owning its pins.
    pub namespace: &'a str,
    /// Caller state to copy when no candidate is supplied.
    pub parent_cwd: &'a Path,
    /// Fork or detached snapshot.
    pub mode: WorkspaceMode,
    /// An explicit candidate input, otherwise the caller's live state.
    pub base: Option<&'a VcsSnapshot>,
}

/// One three-way landing and the identity of its retained provenance.
#[derive(Clone, Copy)]
pub struct AdoptRequest<'a> {
    /// A spent resolution may be inspected for markers, but must never apply.
    pub resolution_refusal: Option<&'a str>,
    /// Reverse the pinned adoption rather than landing the candidate.
    pub revert: Option<&'a RevertRange>,
    /// Explicit permission to land marker-bearing work.
    pub accept_conflicts: bool,
    /// Reserved id for a new textual conflict, absent on resolution retries.
    pub conflict_pin: Option<&'a ConflictPin>,
    /// Paths whose markers a resolver must remove unless explicitly accepted.
    pub resolver_paths: &'a [String],
    /// Original candidate accepted by a conflict resolution.
    pub resolved_source: Option<ResolvedSource<'a>>,
    /// Checkout receiving the patch.
    pub target_path: &'a Path,
    /// Copy that produced the candidate.
    pub child_path: &'a Path,
    /// Immutable merge base.
    pub base_commit: &'a str,
    /// JJ lineage at that base.
    pub base_change_id: Option<&'a str>,
    /// Immutable candidate snapshot.
    pub candidate: &'a VcsSnapshot,
    /// Optional target concurrency fence.
    pub expected_target: Option<&'a str>,
    /// Full tree digest owning the provenance refs.
    pub namespace: &'a str,
    /// Candidate whose landing is recorded.
    pub candidate_id: &'a str,
    /// Base pin to advance for a retained producing copy; absent after reclamation.
    pub source_agent_id: Option<&'a str>,
}

/// Immutable adoption provenance and conditional copy-base restorations.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RevertRange {
    /// Pinned target snapshot before adoption.
    pub before: String,
    /// Pinned exact result of adoption, used as the reverse merge base.
    pub after: String,
    /// Producing agent and original base, only for copies still at the adopted base.
    pub restore_bases: Vec<(String, String)>,
}

/// [`MintRequest`] owned, so its work can move to a blocking worker or
/// across a runner link.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnedMint {
    launch: PathBuf,
    agent_id: String,
    namespace: String,
    parent_cwd: PathBuf,
    mode: WorkspaceMode,
    base: Option<VcsSnapshot>,
}

impl OwnedMint {
    /// `request`, owned.
    #[must_use]
    pub fn of(request: &MintRequest<'_>) -> Self {
        Self {
            launch: request.launch.to_owned(),
            agent_id: request.agent_id.to_owned(),
            namespace: request.namespace.to_owned(),
            parent_cwd: request.parent_cwd.to_owned(),
            mode: request.mode,
            base: request.base.cloned(),
        }
    }

    /// The request again, borrowed.
    #[must_use]
    pub fn request(&self) -> MintRequest<'_> {
        MintRequest {
            launch: &self.launch,
            agent_id: &self.agent_id,
            namespace: &self.namespace,
            parent_cwd: &self.parent_cwd,
            mode: self.mode,
            base: self.base.as_ref(),
        }
    }
}

/// [`AdoptRequest`] owned, so its work can move to a blocking worker or
/// across a runner link.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OwnedAdopt {
    resolution_refusal: Option<String>,
    revert: Option<RevertRange>,
    accept_conflicts: bool,
    conflict_pin: Option<ConflictPin>,
    resolver_paths: Vec<String>,
    resolved_source: Option<(String, Option<String>, String)>,
    target_path: PathBuf,
    child_path: PathBuf,
    base_commit: String,
    base_change_id: Option<String>,
    candidate: VcsSnapshot,
    expected_target: Option<String>,
    namespace: String,
    candidate_id: String,
    source_agent_id: Option<String>,
}

impl OwnedAdopt {
    /// `request`, owned.
    #[must_use]
    pub fn of(request: &AdoptRequest<'_>) -> Self {
        Self {
            resolution_refusal: request.resolution_refusal.map(str::to_owned),
            revert: request.revert.cloned(),
            accept_conflicts: request.accept_conflicts,
            conflict_pin: request.conflict_pin.cloned(),
            resolver_paths: request.resolver_paths.to_vec(),
            resolved_source: request.resolved_source.as_ref().map(|source| {
                (
                    source.candidate_id.to_owned(),
                    source.agent_id.map(str::to_owned),
                    source.commit.to_owned(),
                )
            }),
            target_path: request.target_path.to_owned(),
            child_path: request.child_path.to_owned(),
            base_commit: request.base_commit.to_owned(),
            base_change_id: request.base_change_id.map(str::to_owned),
            candidate: request.candidate.clone(),
            expected_target: request.expected_target.map(str::to_owned),
            namespace: request.namespace.to_owned(),
            candidate_id: request.candidate_id.to_owned(),
            source_agent_id: request.source_agent_id.map(str::to_owned),
        }
    }

    /// The request again, borrowed.
    #[must_use]
    pub fn request(&self) -> AdoptRequest<'_> {
        AdoptRequest {
            resolution_refusal: self.resolution_refusal.as_deref(),
            revert: self.revert.as_ref(),
            accept_conflicts: self.accept_conflicts,
            conflict_pin: self.conflict_pin.as_ref(),
            resolver_paths: &self.resolver_paths,
            resolved_source: self.resolved_source.as_ref().map(
                |(candidate_id, agent_id, commit)| ResolvedSource {
                    candidate_id,
                    agent_id: agent_id.as_deref(),
                    commit,
                },
            ),
            target_path: &self.target_path,
            child_path: &self.child_path,
            base_commit: &self.base_commit,
            base_change_id: self.base_change_id.as_deref(),
            candidate: &self.candidate,
            expected_target: self.expected_target.as_deref(),
            namespace: &self.namespace,
            candidate_id: &self.candidate_id,
            source_agent_id: self.source_agent_id.as_deref(),
        }
    }
}

/// One idle live fork and its immutable current base.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefreshRequest {
    /// Actual parent's live checkout.
    pub parent: PathBuf,
    /// Child checkout receiving the catch-up.
    pub child: PathBuf,
    /// Recorded child merge base.
    pub base: String,
    /// Tree-owned attached branch, without `refs/heads/`.
    pub branch: String,
    /// Full tree digest owning the base pin.
    pub namespace: String,
    /// Producer whose base pin is advanced.
    pub agent: String,
}

/// Object-only preparation; only `Ready` requires a durable apply intent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RefreshPreparation {
    /// Parent has no new tree content at this base.
    Unchanged,
    /// The copy is temporarily ineligible or its backend lacks refresh.
    Skipped(String),
    /// The whole-worktree merge conflicts; nothing changed.
    Conflict(Vec<ConflictPath>),
    /// Exact inputs and results which must be published before application.
    Ready(Box<RefreshPlan>),
}

/// Exact content and branch identities across the refresh's apply boundary.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefreshPlan {
    /// Paths, ownership and original base.
    pub request: RefreshRequest,
    /// Parent snapshot to become the new base.
    pub parent: String,
    /// Parent tree identity for the workspace row.
    pub parent_content: String,
    /// Exact child snapshot before application.
    pub child: String,
    /// Exact child snapshot before application.
    pub child_content: String,
    /// Exact whole-worktree result.
    pub merged_content: String,
    /// Attached branch's old commit.
    pub head_old: String,
    /// Parent-tree checkpoint, parented by old HEAD and the parent snapshot.
    pub merge_commit: String,
}

/// Settled application, including a proven no-write abandonment.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RefreshApplied {
    /// Branch, index and base pin now agree with the plan.
    Refreshed,
    /// The original child content survived; the old base remains authoritative.
    Abandoned(String),
}

/// A bundle a source runner created, by the id it reads it under.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BundleFacts {
    /// The bundle's id within its repository's bundle directory.
    pub id: String,
    /// The SHA-256 of its bytes, lowercase hex.
    pub digest: String,
    /// How many bytes it holds.
    pub len: u64,
}

/// One question or effect, as the link carries it: a `vcs.read` payload
/// for a question and a `vcs.effect` payload for an effect.
#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum VcsCall {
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
    #[must_use]
    pub fn paths(&self) -> Vec<&Path> {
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

    /// Whether the call is an effect, sent keyed as `vcs.effect`, rather
    /// than a question sent unkeyed as `vcs.read`.
    #[must_use]
    pub const fn is_effect(&self) -> bool {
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

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
