//! Hosted candidates (spec 03 §14.4): a forked child's attempt is sealed
//! into a pinned candidate when it ends, and an ancestor may land it on its
//! own checkout. Each runner effect is a `vcs_stage`; these are the row
//! transitions around it.

use plakd_wire_types::vcs::{
    AdoptFailure, AdoptLanding, AdoptRequest, OwnedAdopt, VcsCall, VcsError, VcsSnapshot,
};
use plakd_wire_types::views::ResultState;
use serde_json::{Value, json};

use super::intents::{VcsStageIntent, VcsStageKind, encode_call};
use super::{
    AttemptFailure, AttemptId, AttemptStatus, CandidateId, CandidateKind, CandidateRecord,
    NodeStatus, OperationRecord, ProductAgentTree, TopologyError, TopologyErrorCode as Code,
    WorkspaceStatus,
};

/// What a recorded seal answer left behind.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SealSettled {
    /// The pin of an empty seal, to drop.
    pub unpin: Option<CandidateId>,
    /// The seal served a reclamation, which runs again now.
    pub reclaim: bool,
}

/// The operation kind that records an attempt's copy as sealed, whether
/// the seal left a candidate, nothing or a failure, so it is never sealed
/// twice.
const VCS_SEALED: &str = "vcs_sealed";

fn sealed_id(attempt_id: &AttemptId) -> String {
    format!("plak:vcs_sealed:{attempt_id}")
}

/// The operation kind that keeps a faulted adopt's copy status for its
/// adopter's retry.
const VCS_ADOPT_FAULT: &str = "vcs_adopt_fault";

fn adopt_fault_id(workspace_id: &str) -> String {
    format!("plak:vcs_adopt_fault:{workspace_id}")
}

/// The operation kind that keeps the candidate whose adopt was refused for a
/// conflict. It only says what happened: nothing decides by it.
const VCS_ADOPT_CONFLICT: &str = "vcs_adopt_conflict";

fn adopt_conflict_id(workspace_id: &str) -> String {
    format!("plak:vcs_adopt_conflict:{workspace_id}")
}

impl CandidateRecord {
    pub(super) fn snapshot(&self) -> VcsSnapshot {
        VcsSnapshot {
            history_left_base: false,
            commit: self.commit.clone(),
            content: self.content.clone(),
            change_id: self.change_id.clone(),
        }
    }
}

impl ProductAgentTree {
    /// Whether `agent_id`'s attempt just ended in its own copy and has not
    /// been sealed: the seal holds the node `sealing` and its result mail.
    /// A node already `sealing` with no seal open waits on an adopt landing
    /// in its copy.
    #[must_use]
    pub fn seal_needed(&self, agent_id: &str) -> bool {
        let Some(node) = self.nodes.get(agent_id) else {
            return false;
        };
        matches!(
            node.status,
            NodeStatus::Completed | NodeStatus::Failed | NodeStatus::Sealing
        ) && self.own_copy(agent_id).is_some_and(|row| {
            matches!(
                row.status,
                WorkspaceStatus::Active | WorkspaceStatus::Adopted
            ) && row.base_commit.is_some()
        }) && !self.attempt_sealed(agent_id)
            && !self.vcs_stage_open(|intent| {
                intent.agent_id == agent_id
                    && matches!(intent.stage, VcsStageKind::Seal | VcsStageKind::Reclaim)
            })
    }

    /// Whether `agent_id`'s current attempt was sealed.
    #[must_use]
    pub fn attempt_sealed(&self, agent_id: &str) -> bool {
        self.attempt(agent_id).is_some_and(|attempt| {
            self.operations
                .contains_key(&sealed_id(&attempt.attempt_id))
        })
    }

    /// What became of the candidate of `agent_id`'s current attempt.
    pub(crate) fn result_state(&self, agent_id: &str) -> Option<ResultState> {
        let id = self.attempt(agent_id)?.candidate_id.as_ref()?;
        // Discarding a copy drops the record of its unadopted candidates.
        let Some(candidate) = self.candidates.get(id) else {
            return Some(ResultState::Discarded);
        };
        let copy = &candidate.workspace_id;
        let status = self.workspaces.get(copy).map(|row| row.status);
        // A host that does not know the record leaves an old one behind, so it
        // names its candidate and comes last.
        let refused = self.operations.get(&adopt_conflict_id(copy));
        Some(if candidate.adopted_by.is_some() {
            ResultState::Applied
        } else if matches!(
            status,
            Some(WorkspaceStatus::Discarding | WorkspaceStatus::Discarded)
        ) {
            ResultState::Discarded
        } else if refused.is_some_and(|row| row.canonical_request == id.as_str()) {
            ResultState::Conflicts
        } else {
            ResultState::Waiting
        })
    }

    /// Forgets that an adopt from copy `workspace_id` met a conflict.
    pub(super) fn forget_conflict(&mut self, workspace_id: &str) {
        self.operations.remove(&adopt_conflict_id(workspace_id));
    }

    /// Opens the seal of `agent_id`'s copy: the node goes `sealing` and
    /// the seal stage is returned for the caller to record.
    pub(crate) fn hosted_begin_seal(
        &mut self,
        agent_id: &str,
        runner: &str,
        reclaim: bool,
    ) -> Result<Option<VcsStageIntent>, TopologyError> {
        let Some(row) = self.own_copy(agent_id) else {
            return Ok(None);
        };
        let Some(base_commit) = row.base_commit.clone() else {
            return Ok(None);
        };
        let Some(attempt_id) = self.nodes.get(agent_id).and_then(|n| n.attempt_id.clone()) else {
            return Ok(None);
        };
        let candidate_id = CandidateId::for_attempt(&attempt_id);
        if self
            .candidates
            .get(&candidate_id)
            .is_some_and(|candidate| candidate.adopted_by.is_some())
        {
            return Ok(None);
        }
        // An adopt still landing in the copy is not sealed half-applied: the
        // node holds `sealing` and seals once the adopt settles.
        if self.workspace_stage_open(&row.workspace_id) {
            if !reclaim && let Some(node) = self.nodes.get_mut(agent_id) {
                node.status = NodeStatus::Sealing;
                self.bump();
            }
            return Ok(None);
        }
        let mut intent = VcsStageIntent::new(
            VcsStageKind::Seal,
            agent_id,
            runner,
            encode_call(&VcsCall::Seal {
                child_path: row.path.clone(),
                namespace: self.vcs_namespace(),
                candidate_id: candidate_id.to_string(),
                base_commit,
            })?,
        );
        intent.attempt_id = Some(attempt_id);
        intent.candidate_id = Some(candidate_id);
        intent.workspace_id = Some(row.workspace_id.clone());
        intent.reclaim = reclaim;
        if !reclaim && let Some(node) = self.nodes.get_mut(agent_id) {
            node.status = NodeStatus::Sealing;
        }
        self.bump();
        Ok(Some(intent))
    }

    /// Records a seal's answer: a candidate when the copy diverged from its
    /// base, nothing (and its pin dropped) when it did not, and the node
    /// back to the status its attempt ended with, telling its parent.
    pub(crate) fn hosted_finish_seal(
        &mut self,
        intent: &VcsStageIntent,
        sealed: Result<VcsSnapshot, VcsError>,
        now: u64,
    ) -> SealSettled {
        let agent_id = intent.agent_id.as_str();
        let mut settled = SealSettled {
            reclaim: intent.reclaim,
            ..SealSettled::default()
        };
        let (Some(candidate_id), Some(workspace_id), Some(attempt_id)) = (
            intent.candidate_id.clone(),
            intent.workspace_id.clone(),
            intent.attempt_id.clone(),
        ) else {
            return settled;
        };
        let Some(base) = self.workspaces.get(&workspace_id).cloned() else {
            return settled;
        };
        self.put_hosted_operation(OperationRecord::intent(
            sealed_id(&attempt_id),
            agent_id,
            VCS_SEALED,
            json!({ "attempt_id": attempt_id }).to_string(),
        ));
        match sealed {
            Ok(snapshot) if base.base_content.as_ref() == Some(&snapshot.content) => {
                settled.unpin = Some(candidate_id);
            }
            Ok(snapshot) => {
                self.candidates.insert(
                    candidate_id.clone(),
                    CandidateRecord {
                        kind: CandidateKind::Work,
                        source_candidate_id: None,
                        conflict_target: None,
                        conflict_paths: Vec::new(),
                        resolves: None,
                        adopted_via: None,
                        candidate_id: candidate_id.clone(),
                        workspace_id,
                        producing_agent_id: agent_id.to_owned(),
                        producing_attempt_id: attempt_id.clone(),
                        base_commit: base.base_commit.unwrap_or_default(),
                        base_content: base.base_content.unwrap_or_default(),
                        base_change_id: base.base_change_id,
                        commit: snapshot.commit,
                        content: snapshot.content,
                        change_id: snapshot.change_id,
                        sealed_at: now,
                        adopted_by: None,
                        merged_at: None,
                        target_before: None,
                    },
                );
                if let Some(attempt) = self.attempts.get_mut(&attempt_id) {
                    attempt.candidate_id = Some(candidate_id);
                }
            }
            Err(error) => {
                settled.reclaim = false;
                if let Some(attempt) = self.attempts.get_mut(&attempt_id) {
                    attempt.failure.get_or_insert(AttemptFailure {
                        kind: "seal_failed".to_owned(),
                        message: format!(
                            "the child's copy could not be sealed; its work stays in the copy: {error}"
                        ),
                    });
                }
            }
        }
        if let Some(node) = self
            .nodes
            .get_mut(agent_id)
            .filter(|node| node.status == NodeStatus::Sealing)
        {
            let ended = self.attempts.get(&attempt_id).map(|attempt| attempt.status);
            node.status = match ended {
                Some(AttemptStatus::Completed) => NodeStatus::Completed,
                Some(AttemptStatus::Cancelled) => NodeStatus::Interrupted,
                Some(AttemptStatus::Closed) => NodeStatus::Closed,
                Some(AttemptStatus::RecoveryRequired) => NodeStatus::RecoveryRequired,
                _ => NodeStatus::Failed,
            };
            if matches!(node.status, NodeStatus::Completed | NodeStatus::Failed) {
                self.push_hosted_result(agent_id);
            }
        }
        settled
    }

    /// The unadopted work candidate of `agent_id`'s latest sealed attempt.
    /// A seal that left none, because the copy matched its base or the seal
    /// failed, leaves nothing to adopt: an older candidate may hold work the
    /// child has since undone.
    fn latest_unadopted(&self, agent_id: &str) -> Option<&CandidateRecord> {
        let sealed = self
            .attempts
            .values()
            .filter(|attempt| {
                attempt.agent_id == agent_id
                    && (attempt.candidate_id.is_some()
                        || self
                            .operations
                            .contains_key(&sealed_id(&attempt.attempt_id)))
            })
            .max_by_key(|attempt| attempt.started_at)?;
        self.candidates
            .get(sealed.candidate_id.as_ref()?)
            .filter(|candidate| {
                candidate.kind == CandidateKind::Work && candidate.adopted_by.is_none()
            })
    }

    /// Admits `apply_agent_changes(adopt)`: the candidate of `agent_id`'s
    /// latest sealed attempt lands in the caller's checkout. Its copy goes
    /// `adopting` and its adopt stage, with a probe that the caller's
    /// checkout exists, is returned for dispatch.
    pub(crate) fn hosted_begin_adopt(
        &mut self,
        caller: &str,
        agent_id: &str,
        expected_target: Option<&str>,
        runner: &str,
    ) -> Result<VcsStageIntent, TopologyError> {
        if !self.grant(caller)?.may_adopt {
            return Err(TopologyError::new(
                Code::NotAuthorized,
                "caller may not adopt candidates",
            ));
        }
        let Some(candidate) = self.latest_unadopted(agent_id) else {
            let node = self.node(agent_id)?;
            return Err(if node.workspace_id != Self::copy_workspace_id(agent_id) {
                TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the agent shares your checkout; its changes are already there",
                )
            } else if !self.attempt_sealed(agent_id) {
                TopologyError::new(
                    Code::NotSealed,
                    "the agent's fork is not sealed yet; wait for it to finish",
                )
            } else if self
                .attempt(agent_id)
                .is_some_and(|attempt| attempt.candidate_id.is_some())
            {
                TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the agent's sealed work was already adopted",
                )
            } else {
                TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the agent's latest attempt left no work to adopt: its copy matched its \
                     base or could not be sealed; no older work is applied",
                )
            });
        };
        if !self.is_strict_ancestor(caller, &candidate.producing_agent_id) {
            return Err(TopologyError::new(
                Code::NotAuthorized,
                "the candidate is not from the caller's subtree",
            ));
        }
        let row = self
            .workspaces
            .get(&candidate.workspace_id)
            .ok_or_else(|| {
                TopologyError::new(Code::CandidateUnknown, "candidate copy is unknown")
            })?;
        // The status the copy returns to once this adopt settles.
        let resume = match row.status {
            WorkspaceStatus::Active | WorkspaceStatus::Adopted | WorkspaceStatus::CleanRemoved => {
                row.status
            }
            // A faulted adopt left the copy `adopting` with nothing in
            // flight; its adopter, having inspected its checkout, retries.
            WorkspaceStatus::Adopting
                if row.adopter_agent_id.as_deref() == Some(caller)
                    && !self.workspace_stage_open(&row.workspace_id) =>
            {
                self.adopt_fault_resume(&row.workspace_id)
            }
            WorkspaceStatus::Adopting => {
                return Err(TopologyError::new(
                    Code::LiveWork,
                    "a candidate from this copy is already being adopted",
                ));
            }
            WorkspaceStatus::Discarding | WorkspaceStatus::Discarded => {
                return Err(TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the candidate's copy was discarded",
                ));
            }
        };
        if self.vcs_stage_open(|intent| {
            intent.stage == VcsStageKind::Adopt && intent.agent_id == caller
        }) || self.workspace_stage_open(&row.workspace_id)
        {
            return Err(TopologyError::new(
                Code::LiveWork,
                "another workspace effect is in flight; retry once it settles",
            ));
        }
        let (target_path, _) = self.node_dirs(caller)?;
        let retained = resume != WorkspaceStatus::CleanRemoved;
        let child_path = if retained {
            row.path.clone()
        } else {
            self.launch_root()
        };
        let snapshot = candidate.snapshot();
        let namespace = self.vcs_namespace();
        let resolver_paths: Vec<String> = row
            .conflict_paths
            .iter()
            .map(|path| path.path.clone())
            .collect();
        let adopt = OwnedAdopt::of(&AdoptRequest {
            target_path: &target_path,
            child_path: &child_path,
            base_commit: &candidate.base_commit,
            base_change_id: candidate.base_change_id.as_deref(),
            candidate: &snapshot,
            expected_target,
            namespace: &namespace,
            resolver_paths: &resolver_paths,
            candidate_id: candidate.candidate_id.as_str(),
            source_agent_id: retained.then_some(candidate.producing_agent_id.as_str()),
        });
        let mut intent = VcsStageIntent::new(
            VcsStageKind::Adopt,
            caller,
            runner,
            encode_call(&VcsCall::Adopt {
                request: Box::new(adopt),
            })?,
        );
        intent.candidate_id = Some(candidate.candidate_id.clone());
        intent.workspace_id = Some(row.workspace_id.clone());
        intent.resume = Some(resume);
        intent.probe = Some(encode_call(&VcsCall::PathExists { path: target_path })?);
        let workspace_id = row.workspace_id.clone();
        if let Some(row) = self.workspaces.get_mut(&workspace_id) {
            row.status = WorkspaceStatus::Adopting;
            row.adopter_agent_id = Some(caller.to_owned());
        }
        self.operations.remove(&adopt_fault_id(&workspace_id));
        self.forget_conflict(&workspace_id);
        self.bump();
        Ok(intent)
    }

    /// Records an adopt's answer and returns the outcome the adopter is
    /// told. A landing advances the copy's base to the adopted candidate; a
    /// refusal, including a merge conflict, leaves the adopter's checkout
    /// and the child copy as they were.
    pub(crate) fn hosted_finish_adopt(
        &mut self,
        intent: &VcsStageIntent,
        landed: Result<AdoptLanding, AdoptFailure>,
    ) -> Value {
        let candidate_id = intent
            .candidate_id
            .clone()
            .unwrap_or_else(|| CandidateId::from_persisted(String::new()));
        let workspace_id = intent.workspace_id.clone().unwrap_or_default();
        let mut status = intent.resume.unwrap_or(WorkspaceStatus::Active);
        let outcome = match landed {
            Ok(landing) => {
                let (files, files_truncated) = landing.receipt_files();
                let mut candidate = self.candidates.get_mut(&candidate_id);
                if let Some(record) = &mut candidate {
                    record.adopted_by = Some(intent.agent_id.clone());
                    record.target_before = Some(landing.target_before.clone());
                    record.merged_at = Some(landing.target_after.clone());
                }
                // The copy's next seal diverges from what was just adopted,
                // not from its mint base, or a second adopt would re-apply it.
                if status != WorkspaceStatus::CleanRemoved {
                    status = WorkspaceStatus::Adopted;
                    if let Some(row) = self.workspaces.get_mut(&workspace_id)
                        && let Some(base) = landing
                            .child_base
                            .or_else(|| candidate.map(|record| record.snapshot()))
                    {
                        row.base_commit = Some(base.commit);
                        row.base_content = Some(base.content);
                        row.base_change_id = base.change_id;
                    }
                }
                // The landing passed the marker check on these paths.
                if let Some(row) = self.workspaces.get_mut(&workspace_id) {
                    row.conflict_paths.clear();
                }
                json!({
                    "purpose": "adopt", "candidate_id": candidate_id, "outcome": "adopted",
                    "target_before": landing.target_before, "target_after": landing.target_after,
                    "files_changed": landing.files_changed, "files": files,
                    "files_truncated": files_truncated,
                })
            }
            Err(failure) => {
                let (code, message, paths) = match failure {
                    // An unknown effect must leave the copy `adopting`.
                    AdoptFailure::RecoveryRequired(reason) => {
                        return self.adopt_fault(intent, &reason);
                    }
                    AdoptFailure::Conflict { paths, .. } => {
                        let id = adopt_conflict_id(&workspace_id);
                        self.operations.insert(
                            id.clone(),
                            OperationRecord::intent(
                                id,
                                &intent.agent_id,
                                VCS_ADOPT_CONFLICT,
                                candidate_id.to_string(),
                            ),
                        );
                        let listed: Vec<String> = paths
                            .iter()
                            .map(|conflict| format!("{} ({})", conflict.path, conflict.kind))
                            .collect();
                        let message = if paths.iter().all(|path| path.kind == "unresolved markers")
                        {
                            format!(
                                "the child's work still holds conflict markers in {}; nothing was applied: message the child to resolve them",
                                listed.join(", ")
                            )
                        } else {
                            format!(
                                "{} path(s) conflict with your checkout: {}; nothing was applied and the child copy is kept",
                                paths.len(),
                                listed.join(", ")
                            )
                        };
                        (Code::MergeConflict, message, paths)
                    }
                    AdoptFailure::TargetChanged(current) => (
                        Code::TargetChanged,
                        format!("the target moved: current is {current}; nothing was applied"),
                        Vec::new(),
                    ),
                    AdoptFailure::NotApplicable(reason) => {
                        (Code::AdoptNotApplicable, reason, Vec::new())
                    }
                    AdoptFailure::Unavailable(reason) => (
                        Code::MintUnavailable,
                        format!("the candidate could not be landed: {reason}"),
                        Vec::new(),
                    ),
                };
                json!({
                    "purpose": "adopt", "candidate_id": candidate_id, "outcome": "refused",
                    "error": { "code": code, "message": message }, "conflicts": paths,
                })
            }
        };
        if let Some(row) = self.workspaces.get_mut(&workspace_id) {
            row.status = status;
            row.adopter_agent_id = None;
        }
        self.bump();
        outcome
    }

    /// An adopt whose outcome cannot be learned: its copy stays `adopting`
    /// with its adopter named, as `recovery_required`, and the adopter is
    /// told. The status the copy had before is kept for the adopter's retry.
    pub(crate) fn adopt_fault(&mut self, intent: &VcsStageIntent, reason: &str) -> Value {
        if let Some(workspace_id) = &intent.workspace_id {
            let id = adopt_fault_id(workspace_id);
            let canonical =
                json!({ "workspace_id": workspace_id, "resume": intent.resume }).to_string();
            self.operations.insert(
                id.clone(),
                OperationRecord::intent(id, &intent.agent_id, VCS_ADOPT_FAULT, canonical),
            );
        }
        self.bump();
        json!({
            "purpose": "adopt", "candidate_id": intent.candidate_id, "outcome": "recovery_required",
            "error": { "code": Code::WorkspaceRecoveryRequired, "message": format!(
                "the adoption's effect on your checkout is unknown; inspect it before adopting again: {reason}"
            ) },
        })
    }

    /// The status a faulted adopt's copy had before it: as recorded at the
    /// fault, else `adopted` when one of its candidates landed, else
    /// `active`.
    fn adopt_fault_resume(&self, workspace_id: &str) -> WorkspaceStatus {
        self.operations
            .get(&adopt_fault_id(workspace_id))
            .and_then(|row| serde_json::from_str::<Value>(&row.canonical_request).ok())
            .and_then(|request| serde_json::from_value(request["resume"].clone()).ok())
            .unwrap_or_else(|| {
                if self.candidates.values().any(|candidate| {
                    candidate.workspace_id == workspace_id && candidate.adopted_by.is_some()
                }) {
                    WorkspaceStatus::Adopted
                } else {
                    WorkspaceStatus::Active
                }
            })
    }

    fn is_strict_ancestor(&self, ancestor: &str, agent: &str) -> bool {
        let mut current = self.nodes.get(agent);
        while let Some(parent) = current.and_then(|node| node.parent_agent_id.as_deref()) {
            if parent == ancestor {
                return true;
            }
            current = self.nodes.get(parent);
        }
        false
    }
}
