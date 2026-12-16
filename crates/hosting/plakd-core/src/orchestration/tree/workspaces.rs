//! Hosted workspace rows (spec 03 §14.4): a forked child's copy is minted
//! on its parent's runner before its line exists, discarded on its owner's
//! request, and reclaimed once idle for the epoch's frozen
//! `workspace_idle_seconds`. Each runner effect is a `vcs_stage`; these are
//! the row transitions around it.

use std::path::{Path, PathBuf};

use plakd_wire_types::vcs::{MintRequest, MintedCopy, OwnedMint, VcsCall, VcsError, VcsSnapshot};

use super::intents::{VcsStageIntent, VcsStageKind};
use super::{
    AttemptFailure, AttemptStatus, CandidateId, DiscardWorkspaceOutput, NodeStatus, NodeWorkspace,
    ProductAgentTree, TopologyError, TopologyErrorCode as Code, WorkspaceMode, WorkspaceRecord,
    WorkspaceStatus,
};

/// The operation kind that marks a copy retained against reclamation.
pub(crate) const VCS_RETAINED: &str = "vcs_retained";

/// The operation kind, and its one row, that marks a deleted session's
/// tree as removing what it holds on its runner.
const VCS_TEARDOWN: &str = "vcs_teardown";
const TEARDOWN_ID: &str = "plak:vcs_teardown";

/// What a recorded mint answer did to its node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MintSettled {
    /// The copy is the node's workspace; its line can be created.
    Created,
    /// The mint failed and the child settled failed.
    Failed,
    /// The node closed while minting: its copy must be removed.
    Orphaned,
    /// The node is gone; nothing to record.
    Ignored,
}

fn encode_call(call: &VcsCall) -> Result<serde_json::Value, TopologyError> {
    serde_json::to_value(call).map_err(|_| {
        TopologyError::new(Code::OperationRecoveryRequired, "vcs call is not encodable")
    })
}

impl ProductAgentTree {
    /// The workspace row id of `agent_id`'s own copy.
    #[must_use]
    pub fn copy_workspace_id(agent_id: &str) -> String {
        format!("ws-{agent_id}")
    }

    /// The checkout every copy is minted under and every adopt lands back
    /// onto: the root's registered workspace root.
    pub(crate) fn launch_root(&self) -> PathBuf {
        self.nodes
            .get(&self.root_agent_id)
            .and_then(|root| root.placement.workspace.as_ref())
            .map_or_else(
                || self.launch_checkout.clone(),
                |workspace| workspace.root.clone(),
            )
    }

    /// A node's checkout root and working directory.
    pub(crate) fn node_dirs(&self, agent_id: &str) -> Result<(PathBuf, PathBuf), TopologyError> {
        let node = self.node(agent_id)?;
        Ok(match &node.placement.workspace {
            Some(workspace) => (workspace.root.clone(), workspace.cwd.clone()),
            None => (node.path.clone(), node.path.clone()),
        })
    }

    /// The node's own minted copy, if it has one.
    pub(crate) fn own_copy(&self, agent_id: &str) -> Option<&WorkspaceRecord> {
        let node = self.nodes.get(agent_id)?;
        let id = Self::copy_workspace_id(agent_id);
        (node.workspace_id == id)
            .then(|| self.workspaces.get(&id))
            .flatten()
            .filter(|row| row.mode == WorkspaceMode::Fork)
    }

    /// Whether `agent_id` works in a fork of its own, minted or minting.
    pub(crate) fn hosted_forked(&self, agent_id: &str) -> bool {
        self.own_copy(agent_id).is_some()
            || self.vcs_stage_open(|intent| {
                intent.stage == VcsStageKind::Mint && intent.agent_id == agent_id
            })
    }

    /// The mint stage of a freshly reserved forked child: its copy of the
    /// parent's current state, minted under the launch checkout.
    pub(crate) fn hosted_mint_stage(
        &self,
        agent_id: &str,
        runner: &str,
    ) -> Result<VcsStageIntent, TopologyError> {
        let node = self.node(agent_id)?;
        let parent = node
            .parent_agent_id
            .as_deref()
            .ok_or_else(|| TopologyError::new(Code::GrantDenied, "the root is not minted"))?;
        let (_, parent_cwd) = self.node_dirs(parent)?;
        let launch = self.launch_root();
        let namespace = self.vcs_namespace();
        let request = OwnedMint::of(&MintRequest {
            launch: &launch,
            agent_id,
            namespace: &namespace,
            parent_cwd: &parent_cwd,
            mode: WorkspaceMode::Fork,
            base: None,
        });
        let mut intent = VcsStageIntent::new(
            VcsStageKind::Mint,
            agent_id,
            runner,
            encode_call(&VcsCall::Mint { request })?,
        );
        intent.attempt_id.clone_from(&node.attempt_id);
        intent.workspace_id = Some(Self::copy_workspace_id(agent_id));
        Ok(intent)
    }

    /// Records a mint's answer: the copy becomes the child's workspace, or
    /// the child settles failed with `mint_unavailable` or `mint_failed`.
    pub(crate) fn hosted_finish_mint(
        &mut self,
        agent_id: &str,
        minted: Result<MintedCopy, VcsError>,
        now: u64,
    ) -> MintSettled {
        let Some(node) = self.nodes.get(agent_id) else {
            return MintSettled::Ignored;
        };
        let closed = node.status == NodeStatus::Closed;
        let parent = node.parent_agent_id.clone().unwrap_or_default();
        match minted {
            Ok(copy) => {
                let (parent_root, parent_cwd) = self
                    .node_dirs(&parent)
                    .unwrap_or_else(|_| (self.launch_root(), self.launch_root()));
                let relative = parent_cwd
                    .strip_prefix(&parent_root)
                    .unwrap_or(Path::new(""))
                    .to_owned();
                // Joining an empty path would add a trailing separator.
                let cwd = if relative.as_os_str().is_empty() {
                    copy.path.clone()
                } else {
                    copy.path.join(relative)
                };
                let id = Self::copy_workspace_id(agent_id);
                self.workspaces.insert(
                    id.clone(),
                    WorkspaceRecord {
                        resolves: None,
                        conflict_base: None,
                        conflict_target: None,
                        conflict_paths: Vec::new(),
                        input_candidate_id: None,
                        workspace_id: id.clone(),
                        owner_agent_id: parent,
                        path: copy.path.clone(),
                        mode: WorkspaceMode::Fork,
                        status: if closed {
                            WorkspaceStatus::Discarding
                        } else {
                            WorkspaceStatus::Active
                        },
                        base_commit: Some(copy.base.commit),
                        base_content: Some(copy.base.content),
                        base_change_id: copy.base.change_id,
                        generation: 1,
                        adopter_agent_id: None,
                    },
                );
                if let Some(node) = self.nodes.get_mut(agent_id) {
                    node.workspace_id = id;
                    node.path.clone_from(&cwd);
                    node.branch = copy.branch;
                    node.placement.workspace = Some(NodeWorkspace {
                        root: copy.path,
                        cwd,
                    });
                }
                self.bump();
                if closed {
                    MintSettled::Orphaned
                } else {
                    MintSettled::Created
                }
            }
            Err(error) => {
                if closed {
                    return MintSettled::Ignored;
                }
                let kind = if error.kind == plakd_wire_types::vcs::VcsErrorKind::MintFailed {
                    "mint_failed"
                } else {
                    "mint_unavailable"
                };
                self.fail_attempt(
                    agent_id,
                    AttemptFailure {
                        kind: kind.to_owned(),
                        message: format!("the child's workspace could not be minted: {error}"),
                    },
                    now,
                );
                MintSettled::Failed
            }
        }
    }

    /// Settles `agent_id`'s current attempt failed with `failure` and tells
    /// its parent.
    pub(crate) fn fail_attempt(&mut self, agent_id: &str, failure: AttemptFailure, now: u64) {
        let Some(node) = self.nodes.get_mut(agent_id) else {
            return;
        };
        node.status = NodeStatus::Failed;
        node.active_turn = false;
        if let Some(attempt) = node
            .attempt_id
            .as_ref()
            .and_then(|id| self.attempts.get_mut(id))
        {
            attempt.status = AttemptStatus::Failed;
            attempt.failure = Some(failure);
            attempt.ended_at.get_or_insert(now);
        }
        self.hosted_withdraw_starts(agent_id);
        self.bump();
        self.push_hosted_result(agent_id);
    }

    /// Admits `apply_agent_changes(discard)`: the fork of `agent_id`, the
    /// caller's own idle child copy, goes `discarding`, and its unmint
    /// stage is returned with the receipt. A copy already discarded answers
    /// its receipt again.
    pub(crate) fn hosted_begin_discard(
        &mut self,
        caller: &str,
        agent_id: &str,
        runner: &str,
    ) -> Result<(DiscardWorkspaceOutput, Option<VcsStageIntent>), TopologyError> {
        let not_owned = || {
            TopologyError::new(
                Code::WorkspaceNotOwned,
                "workspace is not a copy this caller owns",
            )
        };
        let row = self
            .workspaces
            .get(&Self::copy_workspace_id(agent_id))
            .filter(|row| row.owner_agent_id == caller)
            .ok_or_else(not_owned)?
            .clone();
        if row.mode != WorkspaceMode::Fork {
            return Err(TopologyError::new(
                Code::DiscardNotApplicable,
                "only a forked copy can be discarded",
            ));
        }
        let unadopted = self.unadopted_candidates(&row.workspace_id);
        let output = |status| DiscardWorkspaceOutput {
            workspace_id: row.workspace_id.clone(),
            status,
            discarded_candidates: unadopted.clone(),
        };
        if self.workspace_stage_open(&row.workspace_id) {
            if row.status == WorkspaceStatus::Discarding {
                return Ok((output(WorkspaceStatus::Discarding), None));
            }
            return Err(TopologyError::new(
                Code::LiveWork,
                "the copy has a workspace effect in flight; retry once it settles",
            ));
        }
        if row.status == WorkspaceStatus::Discarded {
            return Ok((output(WorkspaceStatus::Discarded), None));
        }
        if self.nodes.values().any(|node| {
            node.workspace_id == row.workspace_id
                && (node.active_turn
                    || matches!(
                        node.status,
                        NodeStatus::Pending
                            | NodeStatus::Running
                            | NodeStatus::Paused
                            | NodeStatus::Sealing
                    ))
        }) {
            return Err(TopologyError::new(
                Code::LiveWork,
                "the copy's agent is still working; wait for it or close it first",
            ));
        }
        let mut intent = self.unmint_stage(&row.workspace_id, runner)?;
        intent.stage = VcsStageKind::Unmint;
        if let Some(row) = self.workspaces.get_mut(&row.workspace_id) {
            row.status = WorkspaceStatus::Discarding;
            row.adopter_agent_id = None;
        }
        self.bump();
        Ok((output(WorkspaceStatus::Discarding), Some(intent)))
    }

    /// The node a copy's stages serve: the child it was minted for.
    fn copy_occupant(&self, row: &WorkspaceRecord) -> String {
        row.workspace_id
            .strip_prefix("ws-")
            .filter(|agent| self.nodes.contains_key(*agent))
            .map_or_else(|| row.owner_agent_id.clone(), str::to_owned)
    }

    /// Unadopted work candidates sealed from `workspace_id`.
    pub(crate) fn unadopted_candidates(&self, workspace_id: &str) -> Vec<CandidateId> {
        self.candidates
            .values()
            .filter(|candidate| {
                candidate.workspace_id == workspace_id && candidate.adopted_by.is_none()
            })
            .map(|candidate| candidate.candidate_id.clone())
            .collect()
    }

    /// The removal stage of copy `workspace_id`.
    pub(crate) fn unmint_stage(
        &self,
        workspace_id: &str,
        runner: &str,
    ) -> Result<VcsStageIntent, TopologyError> {
        let row = self.workspaces.get(workspace_id).ok_or_else(|| {
            TopologyError::new(Code::OperationRecoveryRequired, "copy row is missing")
        })?;
        let mut intent = VcsStageIntent::new(
            VcsStageKind::Unmint,
            &self.copy_occupant(row),
            runner,
            encode_call(&VcsCall::Unmint {
                launch: self.launch_root(),
                path: row.path.clone(),
                namespace: self.vcs_namespace(),
            })?,
        );
        intent.workspace_id = Some(workspace_id.to_owned());
        Ok(intent)
    }

    /// The stage that drops candidate `candidate`'s pin from the launch
    /// checkout, which every copy's pins live in.
    pub(crate) fn unpin_stage(
        &self,
        candidate: &CandidateId,
        workspace_id: &str,
        agent_id: &str,
        runner: &str,
    ) -> Result<VcsStageIntent, TopologyError> {
        let mut intent = VcsStageIntent::new(
            VcsStageKind::Unpin,
            agent_id,
            runner,
            encode_call(&VcsCall::Unpin {
                child_path: self.launch_root(),
                namespace: self.vcs_namespace(),
                candidate_id: candidate.to_string(),
            })?,
        );
        intent.candidate_id = Some(candidate.clone());
        intent.workspace_id = Some(workspace_id.to_owned());
        Ok(intent)
    }

    /// Records a discard's unmint answer. A removed copy is `discarded`,
    /// and the unpin stages of its relinquished candidates are returned. A
    /// failed removal leaves the row `discarding`; a later discard retries.
    /// A deleted session's tree tries each copy once.
    pub(crate) fn hosted_finish_unmint(
        &mut self,
        workspace_id: &str,
        removed: Result<(), VcsError>,
        runner: &str,
    ) -> Result<Vec<VcsStageIntent>, TopologyError> {
        if removed.is_err() && self.teardown_since().is_none() {
            return Ok(Vec::new());
        }
        if let Some(row) = self.workspaces.get_mut(workspace_id) {
            row.status = WorkspaceStatus::Discarded;
            self.bump();
        }
        self.unadopted_candidates(workspace_id)
            .into_iter()
            .map(|candidate| {
                let producer = self
                    .candidates
                    .get(&candidate)
                    .map(|row| row.producing_agent_id.clone())
                    .unwrap_or_default();
                self.unpin_stage(&candidate, workspace_id, &producer, runner)
            })
            .collect()
    }

    /// Records a relinquished candidate's unpin: its record goes too. A
    /// deleted session's tree drops every candidate it unpinned.
    pub(crate) fn hosted_finish_unpin(&mut self, intent: &VcsStageIntent) {
        if let Some(candidate) = &intent.candidate_id
            && self.candidates.get(candidate).is_some_and(|row| {
                self.teardown_since().is_some()
                    || (row.adopted_by.is_none()
                        && self
                            .workspaces
                            .get(&row.workspace_id)
                            .is_some_and(|row| row.status == WorkspaceStatus::Discarded))
            })
        {
            self.candidates.remove(candidate);
            self.bump();
        }
    }

    /// When `workspace_id` may be reclaimed: an active fork copy whose
    /// agents have all ended and have no effect in flight, idle since its
    /// last attempt ended or candidate was sealed. `None` when it is not
    /// eligible, or the epoch keeps copies (`workspace_idle_seconds = 0`).
    #[must_use]
    pub fn reclaim_due(&self, workspace_id: &str) -> Option<u64> {
        let row = self.workspaces.get(workspace_id)?;
        if row.mode != WorkspaceMode::Fork
            || !matches!(
                row.status,
                WorkspaceStatus::Active | WorkspaceStatus::Adopted
            )
            || self.workspace_stage_open(workspace_id)
            || self.operations.contains_key(&retained_id(workspace_id))
        {
            return None;
        }
        let occupants: Vec<_> = self
            .nodes
            .values()
            .filter(|node| node.workspace_id == workspace_id)
            .collect();
        let owner = occupants.first()?.agent_id.clone();
        if occupants.iter().any(|node| {
            node.active_turn || !node.status.settles_a_wait() || self.mint_open(&node.agent_id)
        }) || self.commands.values().any(|command| {
            command.unresolved()
                && occupants
                    .iter()
                    .any(|node| node.agent_id == command.recipient)
        }) {
            return None;
        }
        let idle = u64::from(self.caller_epoch(&owner).ok()?.workspace_idle_seconds);
        if idle == 0 {
            return None;
        }
        let last = occupants
            .iter()
            .flat_map(|node| {
                self.attempts
                    .values()
                    .filter(|attempt| attempt.agent_id == node.agent_id)
                    .map(|attempt| attempt.ended_at.unwrap_or(attempt.started_at))
            })
            .chain(
                self.candidates
                    .values()
                    .filter(|candidate| candidate.workspace_id == workspace_id)
                    .map(|candidate| candidate.sealed_at),
            )
            .max()
            .unwrap_or(0);
        Some(last.saturating_add(idle.saturating_mul(1000)))
    }

    /// Every copy that may be reclaimed, with when.
    #[must_use]
    pub fn reclaimable(&self) -> Vec<(String, u64)> {
        self.workspaces
            .keys()
            .filter_map(|id| self.reclaim_due(id).map(|due| (id.clone(), due)))
            .collect()
    }

    /// The reclamation stage of an idle copy: a coverage probe against its
    /// last seal, then its removal.
    pub(crate) fn hosted_reclaim_stage(
        &self,
        workspace_id: &str,
        runner: &str,
    ) -> Result<VcsStageIntent, TopologyError> {
        let row = self.workspaces.get(workspace_id).ok_or_else(|| {
            TopologyError::new(Code::OperationRecoveryRequired, "copy row is missing")
        })?;
        let sealed = self
            .candidates
            .values()
            .filter(|candidate| candidate.workspace_id == workspace_id)
            .max_by_key(|candidate| candidate.sealed_at)
            .map(|candidate| VcsSnapshot {
                history_left_base: false,
                commit: candidate.commit.clone(),
                content: candidate.content.clone(),
                change_id: candidate.change_id.clone(),
            })
            .or_else(|| {
                Some(VcsSnapshot {
                    history_left_base: false,
                    commit: row.base_commit.clone()?,
                    content: row.base_content.clone()?,
                    change_id: row.base_change_id.clone(),
                })
            });
        let mut intent = self.unmint_stage(workspace_id, runner)?;
        intent.stage = VcsStageKind::Reclaim;
        intent.probe = Some(encode_call(&VcsCall::CheckReclaimable {
            path: row.path.clone(),
            sealed,
        })?);
        Ok(intent)
    }

    /// Records a reclamation's removal: `clean_removed`, or retained.
    pub(crate) fn hosted_finish_reclaim(
        &mut self,
        workspace_id: &str,
        removed: Result<(), VcsError>,
    ) {
        match removed {
            Ok(()) => {
                if let Some(row) = self.workspaces.get_mut(workspace_id) {
                    row.status = WorkspaceStatus::CleanRemoved;
                    self.bump();
                }
            }
            Err(error) => self.retain_copy(workspace_id, &error.detail),
        }
    }

    /// When this tree's deleted session began removing its runner copies
    /// and pins, if it did.
    #[must_use]
    pub fn teardown_since(&self) -> Option<i64> {
        let row = self.operations.get(TEARDOWN_ID)?;
        serde_json::from_str::<serde_json::Value>(&row.canonical_request).ok()?["since"].as_i64()
    }

    /// Marks this tree's session deleted at `now`, once, and returns when
    /// it was.
    pub(crate) fn begin_teardown(&mut self, now: i64) -> i64 {
        if let Some(since) = self.teardown_since() {
            return since;
        }
        let canonical = serde_json::json!({ "since": now }).to_string();
        self.operations.insert(
            TEARDOWN_ID.to_owned(),
            super::OperationRecord {
                operation_id: TEARDOWN_ID.to_owned(),
                caller_agent_id: self.root_agent_id.clone(),
                tool_name: VCS_TEARDOWN.to_owned(),
                request_digest: plakous::model::sha256_hex(&[canonical.as_bytes()]),
                canonical_request: canonical,
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.bump();
        now
    }

    /// The stages that remove what a deleted session's tree still holds on
    /// its runner: each copy not yet removed with nothing in flight on it,
    /// and the pin of each candidate whose copy is gone. Each copy and pin
    /// is tried once, so a runner that refuses them still lets the tree go.
    pub(crate) fn hosted_teardown_stages(
        &mut self,
        runner: &str,
    ) -> Result<Vec<VcsStageIntent>, TopologyError> {
        let copies: Vec<String> = self
            .workspaces
            .values()
            .filter(|row| {
                row.mode == WorkspaceMode::Fork
                    && matches!(
                        row.status,
                        WorkspaceStatus::Active
                            | WorkspaceStatus::Adopted
                            | WorkspaceStatus::Adopting
                            | WorkspaceStatus::Discarding
                    )
                    && !self.workspace_stage_open(&row.workspace_id)
            })
            .map(|row| row.workspace_id.clone())
            .collect();
        let mut stages = Vec::new();
        for id in copies {
            stages.push(self.unmint_stage(&id, runner)?);
            if let Some(row) = self.workspaces.get_mut(&id) {
                row.status = WorkspaceStatus::Discarding;
                row.adopter_agent_id = None;
            }
        }
        let pins: Vec<_> = self
            .candidates
            .values()
            .filter(|candidate| {
                self.workspaces
                    .get(&candidate.workspace_id)
                    .is_none_or(|row| {
                        matches!(
                            row.status,
                            WorkspaceStatus::Discarded | WorkspaceStatus::CleanRemoved
                        )
                    })
                    && !self.vcs_stage_open(|intent| {
                        intent.stage == VcsStageKind::Unpin
                            && intent.candidate_id.as_ref() == Some(&candidate.candidate_id)
                    })
            })
            .map(|candidate| {
                (
                    candidate.candidate_id.clone(),
                    candidate.workspace_id.clone(),
                    candidate.producing_agent_id.clone(),
                )
            })
            .collect();
        for (candidate, workspace, producer) in pins {
            stages.push(self.unpin_stage(&candidate, &workspace, &producer, runner)?);
        }
        if !stages.is_empty() {
            self.bump();
        }
        Ok(stages)
    }

    /// Keeps a copy whose coverage could not be proved; it is not
    /// reclaimed again, and its owner may still discard it.
    pub(crate) fn retain_copy(&mut self, workspace_id: &str, reason: &str) {
        let id = retained_id(workspace_id);
        let canonical =
            serde_json::json!({ "workspace_id": workspace_id, "reason": reason }).to_string();
        let caller = self
            .workspaces
            .get(workspace_id)
            .map(|row| row.owner_agent_id.clone())
            .unwrap_or_else(|| self.root_agent_id.clone());
        self.operations.insert(
            id.clone(),
            super::OperationRecord {
                operation_id: id,
                caller_agent_id: caller,
                tool_name: VCS_RETAINED.to_owned(),
                request_digest: plakous::model::sha256_hex(&[canonical.as_bytes()]),
                canonical_request: canonical,
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
        self.bump();
    }
}

fn retained_id(workspace_id: &str) -> String {
    format!("plak:vcs_retained:{workspace_id}")
}
