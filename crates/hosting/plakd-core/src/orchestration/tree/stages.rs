//! VCS stages on a runner (spec 03 §14.4): every effect the hosted tree asks
//! its runner to run is recorded as a `vcs_stage` intent in the same
//! revision as the status transition it serves. Its steps are keyed
//! `<operation_id>/<step>`, so the runner runs each at most once and a tree
//! that lost the answer resends the key. A stage is removed in the revision
//! that records its answer.

use super::intents::{VcsStageIntent, VcsStageKind};
use super::{ProductAgentTree, TopologyError};

/// What an unfinished step settles as once its answer cannot be learned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StageOutcome {
    /// Run it again under the next step key.
    Rerun,
    /// Not provable either way: fault to `recovery_required`.
    Fault,
}

/// How a stage whose step outcome is unknown settles: reproducible stages
/// rerun, ambiguous ones fault (spec 03 §16).
pub(crate) fn stage_outcome(intent: &VcsStageIntent) -> StageOutcome {
    match intent.class {
        super::intents::VcsStageClass::Reproducible => StageOutcome::Rerun,
        super::intents::VcsStageClass::Ambiguous => StageOutcome::Fault,
    }
}

impl ProductAgentTree {
    /// The full tree digest that owns this tree's runner pins and copies.
    #[must_use]
    pub fn vcs_namespace(&self) -> String {
        plakous::model::sha256_hex(&[self.tree_id.as_bytes()])
    }

    /// Records `intent` as a new stage and returns its operation id. The
    /// caller arms its step timer in the same transaction.
    pub(crate) fn record_vcs_stage(
        &mut self,
        intent: &VcsStageIntent,
    ) -> Result<String, TopologyError> {
        let kind = serde_json::to_string(&intent.stage).unwrap_or_default();
        let mut salt = 0_u32;
        let id = loop {
            let revision = self.revision.to_string();
            let salt_text = salt.to_string();
            let digest = plakous::model::sha256_hex(&[
                self.tree_id.as_bytes(),
                kind.as_bytes(),
                intent.agent_id.as_bytes(),
                intent.workspace_id.as_deref().unwrap_or("").as_bytes(),
                intent
                    .candidate_id
                    .as_ref()
                    .map_or("", |id| id.as_str())
                    .as_bytes(),
                revision.as_bytes(),
                salt_text.as_bytes(),
            ]);
            let id = format!("plak:vcs_stage:{}", &digest[..32]);
            if !self.operations.contains_key(&id) {
                break id;
            }
            salt += 1;
        };
        self.operations
            .insert(id.clone(), intent.to_operation(&id)?);
        self.bump();
        Ok(id)
    }

    /// The open stage `id`, if it is one.
    #[must_use]
    pub fn vcs_stage(&self, id: &str) -> Option<VcsStageIntent> {
        self.operations
            .get(id)
            .and_then(|row| VcsStageIntent::from_operation(row).ok().flatten())
    }

    /// Every open stage, by operation id.
    #[must_use]
    pub fn vcs_stages(&self) -> Vec<(String, VcsStageIntent)> {
        self.operations
            .values()
            .filter_map(|row| {
                VcsStageIntent::from_operation(row)
                    .ok()
                    .flatten()
                    .map(|intent| (row.operation_id.clone(), intent))
            })
            .collect()
    }

    /// Whether an open stage matches `matches`.
    pub(crate) fn vcs_stage_open(&self, matches: impl Fn(&VcsStageIntent) -> bool) -> bool {
        self.vcs_stages().iter().any(|(_, intent)| matches(intent))
    }

    /// Replaces stage `id` with `intent`.
    pub(crate) fn put_vcs_stage(
        &mut self,
        id: &str,
        intent: &VcsStageIntent,
    ) -> Result<(), TopologyError> {
        self.operations
            .insert(id.to_owned(), intent.to_operation(id)?);
        self.bump();
        Ok(())
    }

    /// Removes stage `id` once its answer is recorded.
    pub(crate) fn remove_vcs_stage(&mut self, id: &str) {
        if self.operations.remove(id).is_some() {
            self.bump();
        }
    }

    /// Whether an open stage touches `workspace_id`, including an adopt
    /// landing on the checkout of an adopter that works in it.
    pub(crate) fn workspace_stage_open(&self, workspace_id: &str) -> bool {
        self.vcs_stage_open(|intent| {
            intent.workspace_id.as_deref() == Some(workspace_id)
                || (intent.stage == VcsStageKind::Adopt
                    && self
                        .nodes
                        .get(&intent.agent_id)
                        .is_some_and(|node| node.workspace_id == workspace_id))
        })
    }

    /// Whether `agent_id` waits on its mint.
    pub(crate) fn mint_open(&self, agent_id: &str) -> bool {
        self.vcs_stage_open(|intent| {
            intent.stage == VcsStageKind::Mint && intent.agent_id == agent_id
        })
    }
}
