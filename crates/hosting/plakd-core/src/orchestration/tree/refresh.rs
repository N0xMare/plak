//! Hosted live-fork catch-up before a followup (spec 03 §6.7, §14.4): a
//! followup to an idle child in its own Git copy first merges the parent's
//! current state into that copy. The refresh is one `vcs_stage` the
//! followup parks on: its probe prepares the merge, the plan it returns is
//! recorded as the stage's effect before the copy is written, and the
//! followup is sent once the stage settles, its report riding the child's
//! Start and the parent's receipt.

use plakd_wire_types::topology::ConflictPath;
use plakd_wire_types::vcs::{
    RefreshApplied, RefreshPlan, RefreshPreparation, RefreshRequest, VcsCall, VcsError,
    VcsErrorKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::intents::{VcsStageIntent, VcsStageKind, encode_call};
use super::{ProductAgentTree, TopologyError, TopologyErrorCode as Code, bounded_text};
use crate::orchestration::protocol::MessageAgentRequest;

/// The longest refresh line a child's Start carries.
pub const MAX_START_LINE_BYTES: usize = 1024;
/// Conflicting paths a report names.
const MAX_REPORTED_PATHS: usize = 16;

/// The outcome of a live-fork catch-up.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefreshStatus {
    /// The copy now includes its parent's current state.
    Refreshed,
    /// A state or backend restriction left the old base unchanged.
    Skipped,
    /// The parent's state conflicts with the child's; nothing was applied.
    Conflict,
    /// The copy now includes its parent's current state, with conflict
    /// markers in text the child must resolve.
    Merged,
}

/// What the parent's receipt and the child's Start both report.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct RefreshReport {
    /// Whether the copy was refreshed, skipped or conflicted.
    pub status: RefreshStatus,
    /// The new base after a refresh.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// Conflicting paths and kinds, at most sixteen.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<ConflictPath>,
    /// Every conflicting path, counted.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub paths_total: u32,
    /// Whether the report names fewer paths than conflicted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub paths_truncated: bool,
    /// Why the copy was not refreshed, bounded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if takes a reference"
)]
fn is_zero(value: &u32) -> bool {
    *value == 0
}

impl RefreshReport {
    fn skipped(reason: &str) -> Self {
        Self {
            status: RefreshStatus::Skipped,
            base: None,
            paths: Vec::new(),
            paths_total: 0,
            paths_truncated: false,
            reason: Some(bounded_text(reason, 240)),
        }
    }

    fn conflict(paths: Vec<ConflictPath>) -> Self {
        Self {
            status: RefreshStatus::Conflict,
            base: None,
            paths_total: u32::try_from(paths.len()).unwrap_or(u32::MAX),
            paths_truncated: paths.len() > MAX_REPORTED_PATHS,
            paths: paths.into_iter().take(MAX_REPORTED_PATHS).collect(),
            reason: None,
        }
    }

    /// The line the child's Start carries after the parent's message.
    #[must_use]
    pub fn start_line(&self) -> String {
        let line = match self.status {
            RefreshStatus::Refreshed => format!(
                "Your workspace was refreshed onto the parent's current state (base {}).",
                self.base
                    .as_deref()
                    .unwrap_or_default()
                    .chars()
                    .take(12)
                    .collect::<String>()
            ),
            RefreshStatus::Skipped => format!(
                "Your workspace was not refreshed: {}; your base is unchanged.",
                self.reason.as_deref().unwrap_or("refresh was skipped")
            ),
            RefreshStatus::Conflict => format!(
                "Your workspace was not refreshed: merging the parent's current state conflicts \
                 in {} path(s): {}; your base is unchanged.",
                self.paths_total,
                self.listed(768)
            ),
            RefreshStatus::Merged => format!(
                "Your workspace was refreshed onto the parent's current state, but it conflicts \
                 with your work in {} path(s): {}. Each conflict holds markers: the lines \
                 between <<<<<<< and ======= are the parent's, those between ======= and \
                 >>>>>>> are yours. Resolve every one, keeping what both sides need, before you \
                 finish; work that still holds markers is not adopted.",
                self.paths_total,
                self.listed(384)
            ),
        };
        bounded_text(&line, MAX_START_LINE_BYTES)
    }

    fn listed(&self, bytes: usize) -> String {
        let paths = self
            .paths
            .iter()
            .map(|path| format!("{} ({})", path.path, path.kind));
        bounded_text(&paths.collect::<Vec<_>>().join(", "), bytes)
    }
}

/// What a settled refresh lets its followup do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RefreshSettled {
    /// Send the followup, with the report when there is one; an unchanged
    /// parent reports nothing.
    Send(Option<RefreshReport>),
    /// The copy's state is neither the planned original nor the merge: the
    /// followup is refused and the copy kept for inspection.
    Fault(String),
}

impl ProductAgentTree {
    /// The refresh stage `caller`'s re-task `request` parks on, or `None`
    /// when it is sent at once: opted out with
    /// `refresh=false`, or to a child without its own live fork. An
    /// explicit `refresh=true` to such a child is refused. Every refusal
    /// the send itself would make is made here first, with room kept for
    /// the report line in the child's mailbox.
    pub(crate) fn hosted_refresh_stage(
        &self,
        caller: &str,
        request: &MessageAgentRequest,
        runner: &str,
        prompt_since: u64,
    ) -> Result<Option<VcsStageIntent>, TopologyError> {
        if request.refresh == Some(false) {
            return Ok(None);
        }
        let agent = request.agent_id.as_str();
        let row = self
            .own_copy(agent)
            .filter(|row| row.input_candidate_id.is_none() && row.base_commit.is_some());
        let Some(row) = row else {
            return if request.refresh == Some(true) {
                Err(TopologyError::new(
                    Code::SchemaMismatch,
                    "refresh requires a fork from the parent's live state, not a shared checkout",
                ))
            } else {
                Ok(None)
            };
        };
        if !self.hosted_retasks(caller, agent) {
            return Ok(None);
        }
        self.hosted_admit_send(
            caller,
            request,
            request
                .message
                .len()
                .saturating_add(2 + MAX_START_LINE_BYTES),
            prompt_since,
        )?;
        let node = self.node(agent)?;
        let (parent_root, _) = self.node_dirs(caller)?;
        let prepare = RefreshRequest {
            parent: parent_root,
            child: row.path.clone(),
            base: row.base_commit.clone().unwrap_or_default(),
            branch: node.branch.clone().unwrap_or_default(),
            namespace: self.vcs_namespace(),
            agent: agent.to_owned(),
            conflicts: true,
        };
        // The effect is the plan the probe returns, recorded before it runs.
        let mut intent = VcsStageIntent::new(VcsStageKind::Refresh, agent, runner, Value::Null);
        intent.attempt_id.clone_from(&node.attempt_id);
        intent.workspace_id = Some(row.workspace_id.clone());
        intent.probe = Some(encode_call(&VcsCall::PrepareRefresh { request: prepare })?);
        intent.mail = Some(super::intents::HeldMessage {
            agent_id: request.agent_id.clone(),
            message: request.message.clone(),
        });
        Ok(Some(intent))
    }

    /// Records a refresh whose preparation settled it: nothing to apply.
    pub(crate) fn hosted_finish_prepare(
        prepared: Result<RefreshPreparation, VcsError>,
    ) -> RefreshSettled {
        RefreshSettled::Send(match prepared {
            Ok(RefreshPreparation::Unchanged) => None,
            Ok(RefreshPreparation::Skipped(reason)) => Some(RefreshReport::skipped(&reason)),
            Ok(RefreshPreparation::Conflict(paths)) => Some(RefreshReport::conflict(paths)),
            // A plan becomes the stage's effect; it never settles a stage.
            Ok(RefreshPreparation::Ready(_)) => Some(RefreshReport::skipped(
                "refresh preparation was interrupted",
            )),
            Err(error) => Some(RefreshReport::skipped(&error.detail)),
        })
    }

    /// Records the application of `plan` to its copy: a refreshed copy's
    /// base moves to the parent's state.
    pub(crate) fn hosted_finish_apply(
        &mut self,
        workspace_id: &str,
        plan: &RefreshPlan,
        applied: Result<RefreshApplied, VcsError>,
    ) -> RefreshSettled {
        match applied {
            Ok(RefreshApplied::Refreshed) => {
                if let Some(row) = self.workspaces.get_mut(workspace_id) {
                    row.base_commit = Some(plan.parent.clone());
                    row.base_content = Some(plan.parent_content.clone());
                    row.base_change_id = None;
                    row.generation = row.generation.saturating_add(1);
                    for path in &plan.conflicts {
                        if !row.conflict_paths.contains(path) {
                            row.conflict_paths.push(path.clone());
                        }
                    }
                }
                self.bump();
                let mut report = RefreshReport::conflict(plan.conflicts.clone());
                report.status = if plan.conflicts.is_empty() {
                    RefreshStatus::Refreshed
                } else {
                    RefreshStatus::Merged
                };
                report.base = Some(plan.parent.clone());
                RefreshSettled::Send(Some(report))
            }
            Ok(RefreshApplied::Abandoned(reason)) => {
                RefreshSettled::Send(Some(RefreshReport::skipped(&reason)))
            }
            Err(error) if error.kind == VcsErrorKind::RecoveryRequired => {
                self.retain_copy(workspace_id, &error.detail);
                RefreshSettled::Fault(error.detail)
            }
            Err(error) => RefreshSettled::Send(Some(RefreshReport::skipped(&error.detail))),
        }
    }
}
