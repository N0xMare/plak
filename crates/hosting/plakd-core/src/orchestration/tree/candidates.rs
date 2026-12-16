//! Hosted candidates (spec 03 §14.4): a forked child's attempt is sealed
//! into a pinned candidate when it ends, and an ancestor may land it on its
//! own checkout. Each runner effect is a `vcs_stage`; these are the row
//! transitions around it.

use plakd_wire_types::vcs::{
    AdoptFailure, AdoptLanding, AdoptRequest, OwnedAdopt, VcsCall, VcsError, VcsSnapshot,
};
use serde_json::{Value, json};

use super::intents::{VcsStageIntent, VcsStageKind};
use super::{
    AttemptFailure, AttemptId, AttemptStatus, CandidateId, CandidateKind, CandidateRecord,
    NodeStatus, OperationRecord, ProductAgentTree, TopologyError, TopologyErrorCode as Code,
    WorkspaceStatus,
};

/// What a recorded seal answer left behind.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SealSettled {
    /// The candidate recorded, if the copy diverged from its base.
    pub candidate: Option<CandidateId>,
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

fn encode_call(call: &VcsCall) -> Result<Value, TopologyError> {
    serde_json::to_value(call).map_err(|_| {
        TopologyError::new(Code::OperationRecoveryRequired, "vcs call is not encodable")
    })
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

    fn mark_sealed(&mut self, agent_id: &str, attempt_id: &AttemptId) {
        let id = sealed_id(attempt_id);
        let canonical = json!({ "attempt_id": attempt_id }).to_string();
        self.operations.insert(
            id.clone(),
            OperationRecord {
                operation_id: id,
                caller_agent_id: agent_id.to_owned(),
                tool_name: VCS_SEALED.to_owned(),
                request_digest: plakous::model::sha256_hex(&[canonical.as_bytes()]),
                canonical_request: canonical,
                fold: None,
                terminal_code: None,
                terminal_response: None,
            },
        );
    }

    /// Opens the seal of `agent_id`'s copy: the node goes `sealing` and
    /// the seal stage is returned for the caller to record.
    pub(crate) fn hosted_begin_seal(
        &mut self,
        agent_id: &str,
        runner: &str,
        reclaim: bool,
    ) -> Result<Option<VcsStageIntent>, TopologyError> {
        let Some(row) = self.own_copy(agent_id).cloned() else {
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
        self.mark_sealed(agent_id, &attempt_id);
        match sealed {
            Ok(snapshot) if base.base_content.as_ref() == Some(&snapshot.content) => {
                settled.unpin = Some(candidate_id);
            }
            Ok(snapshot) => {
                self.candidates.insert(
                    candidate_id.clone(),
                    CandidateRecord {
                        reverted_at: None,
                        reverted_by: None,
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
                        adopted_evidence: Vec::new(),
                    },
                );
                if let Some(attempt) = self.attempts.get_mut(&attempt_id) {
                    attempt.candidate_id = Some(candidate_id.clone());
                }
                settled.candidate = Some(candidate_id);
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
            let push = matches!(node.status, NodeStatus::Completed | NodeStatus::Failed);
            self.bump();
            if push {
                self.push_hosted_result(agent_id);
            }
        } else {
            self.bump();
        }
        settled
    }

    /// The latest unadopted work candidate `agent_id` sealed.
    fn latest_unadopted(&self, agent_id: &str) -> Option<&CandidateRecord> {
        self.candidates
            .values()
            .filter(|candidate| {
                candidate.kind == CandidateKind::Work
                    && candidate.producing_agent_id == agent_id
                    && candidate.adopted_by.is_none()
            })
            .max_by_key(|candidate| {
                self.attempts
                    .get(&candidate.producing_attempt_id)
                    .map(|attempt| attempt.started_at)
            })
    }

    /// Admits `apply_agent_changes(adopt)`: the latest unadopted candidate
    /// `agent_id` sealed lands in the caller's checkout. Its copy goes
    /// `adopting` and its adopt stage, with a probe that the caller's
    /// checkout exists, is returned with the receipt.
    pub(crate) fn hosted_begin_adopt(
        &mut self,
        caller: &str,
        agent_id: &str,
        runner: &str,
    ) -> Result<(Value, VcsStageIntent), TopologyError> {
        if !self.grant(caller)?.may_adopt {
            return Err(TopologyError::new(
                Code::NotAuthorized,
                "caller may not adopt candidates",
            ));
        }
        let Some(candidate) = self.latest_unadopted(agent_id).cloned() else {
            let node = self.node(agent_id)?;
            return Err(if node.workspace_id != Self::copy_workspace_id(agent_id) {
                TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the agent shares your checkout; its changes are already there",
                )
            } else if self.attempt_sealed(agent_id) {
                TopologyError::new(
                    Code::AdoptNotApplicable,
                    "the agent's sealed work was already adopted",
                )
            } else {
                TopologyError::new(
                    Code::NotSealed,
                    "the agent's fork is not sealed yet; wait for it to finish",
                )
            });
        };
        if !self.is_strict_ancestor(caller, &candidate.producing_agent_id) {
            return Err(TopologyError::new(
                Code::NotAuthorized,
                "the candidate is not from the caller's subtree",
            ));
        }
        if candidate.adopted_by.is_some() {
            return Err(TopologyError::new(
                Code::AdoptNotApplicable,
                "the candidate was already adopted",
            ));
        }
        let row = self
            .workspaces
            .get(&candidate.workspace_id)
            .ok_or_else(|| TopologyError::new(Code::CandidateUnknown, "candidate copy is unknown"))?
            .clone();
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
        let snapshot = VcsSnapshot {
            history_left_base: false,
            commit: candidate.commit.clone(),
            content: candidate.content.clone(),
            change_id: candidate.change_id.clone(),
        };
        let namespace = self.vcs_namespace();
        let adopt = OwnedAdopt::of(&AdoptRequest {
            resolution_refusal: None,
            revert: None,
            accept_conflicts: false,
            conflict_pin: None,
            resolver_paths: &[],
            resolved_source: None,
            target_path: &target_path,
            child_path: &child_path,
            base_commit: &candidate.base_commit,
            base_change_id: candidate.base_change_id.as_deref(),
            candidate: &snapshot,
            expected_target: None,
            namespace: &namespace,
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
        if let Some(row) = self.workspaces.get_mut(&row.workspace_id) {
            row.status = WorkspaceStatus::Adopting;
            row.adopter_agent_id = Some(caller.to_owned());
        }
        self.operations.remove(&adopt_fault_id(&row.workspace_id));
        self.bump();
        let reply = json!({
            "candidate_id": candidate.candidate_id,
            "workspace_id": row.workspace_id,
            "status": "adopting",
        });
        Ok((reply, intent))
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
        let resume = intent.resume.unwrap_or(WorkspaceStatus::Active);
        let restore = |tree: &mut Self, status: WorkspaceStatus| {
            if let Some(row) = tree.workspaces.get_mut(&workspace_id) {
                row.status = status;
                row.adopter_agent_id = None;
            }
        };
        let outcome = match landed {
            Ok(landing) => {
                let candidate = self.candidates.get_mut(&candidate_id);
                let (commit, content, change_id) = candidate.as_ref().map_or_else(
                    || (None, None, None),
                    |row| {
                        (
                            Some(row.commit.clone()),
                            Some(row.content.clone()),
                            row.change_id.clone(),
                        )
                    },
                );
                if let Some(record) = candidate {
                    record.adopted_by = Some(intent.agent_id.clone());
                    record.target_before = Some(landing.target_before.clone());
                    record.merged_at = Some(landing.target_after.clone());
                    record.adopted_evidence.clone_from(&intent.evidence);
                }
                let reclaimed = resume == WorkspaceStatus::CleanRemoved;
                restore(
                    self,
                    if reclaimed {
                        WorkspaceStatus::CleanRemoved
                    } else {
                        WorkspaceStatus::Adopted
                    },
                );
                // The copy's next seal diverges from what was just adopted,
                // not from its mint base, or a second adopt would re-apply it.
                if !reclaimed && let Some(row) = self.workspaces.get_mut(&workspace_id) {
                    if let Some(base) = &landing.child_base {
                        row.base_commit = Some(base.commit.clone());
                        row.base_content = Some(base.content.clone());
                        row.base_change_id.clone_from(&base.change_id);
                    } else if commit.is_some() {
                        row.base_commit = commit;
                        row.base_content = content;
                        row.base_change_id = change_id;
                    }
                }
                let (files, files_truncated) = landing.receipt_files();
                json!({
                    "purpose": "adopt", "candidate_id": candidate_id, "outcome": "adopted",
                    "target_before": landing.target_before, "target_after": landing.target_after,
                    "files_changed": landing.files_changed, "files": files,
                    "files_truncated": files_truncated,
                })
            }
            Err(AdoptFailure::RecoveryRequired(reason)) => {
                // The landing's effect on the adopter's checkout is unknown:
                // the copy stays `adopting` until the operator resolves it.
                return self.adopt_fault(intent, &reason);
            }
            Err(failure) => {
                restore(self, resume);
                let (code, message, paths) = match failure {
                    AdoptFailure::Conflict { paths, .. } => {
                        let listed: Vec<String> = paths
                            .iter()
                            .map(|conflict| format!("{} ({})", conflict.path, conflict.kind))
                            .collect();
                        (
                            Code::MergeConflict,
                            format!(
                                "{} path(s) conflict with your checkout: {}; nothing was applied and the child copy is kept",
                                paths.len(),
                                listed.join(", ")
                            ),
                            paths,
                        )
                    }
                    AdoptFailure::TargetChanged(current) => (
                        Code::TargetChanged,
                        format!("the target moved: current is {current}; nothing was applied"),
                        Vec::new(),
                    ),
                    AdoptFailure::NotApplicable(reason) => {
                        (Code::AdoptNotApplicable, reason, Vec::new())
                    }
                    AdoptFailure::Unavailable(reason) | AdoptFailure::RecoveryRequired(reason) => (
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
                OperationRecord {
                    operation_id: id,
                    caller_agent_id: intent.agent_id.clone(),
                    tool_name: VCS_ADOPT_FAULT.to_owned(),
                    request_digest: plakous::model::sha256_hex(&[canonical.as_bytes()]),
                    canonical_request: canonical,
                    fold: None,
                    terminal_code: None,
                    terminal_response: None,
                },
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
        let mut current = self
            .nodes
            .get(agent)
            .and_then(|node| node.parent_agent_id.clone());
        while let Some(id) = current {
            if id == ancestor {
                return true;
            }
            current = self
                .nodes
                .get(&id)
                .and_then(|node| node.parent_agent_id.clone());
        }
        false
    }
}
