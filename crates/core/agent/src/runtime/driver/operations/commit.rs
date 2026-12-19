use super::{
    AgentError, AgentErrorKind, Arc, ArtifactTransition, BTreeSet, CommitPlan, Driver, DriverState,
    TurnId, runtime_manifest_error, settled_turn_operations, working_lifecycle,
};
use crate::runtime::operation_record::{OperationClass, fold_phase};

impl Driver {
    /// A plan for the next atomic successor of the current authority.
    pub(in crate::runtime::driver) fn commit_plan(&mut self) -> Result<CommitPlan, AgentError> {
        Ok(CommitPlan {
            checkpoint_id: self.checkpoint_id()?,
            transitions: Vec::new(),
            appended: Vec::new(),
            finalize: BTreeSet::new(),
            finalize_turn: false,
            withhold_prompt: false,
            segments: Vec::new(),
            artifact: ArtifactTransition::Preserve,
            notices: Vec::new(),
        })
    }

    /// Publishes `plan` as one checkpoint CAS: its ledger edits, its history,
    /// the artifact transition and the finalization of every operation it
    /// names, bound to the committed history (spec 01 §3.5).
    pub(in crate::runtime::driver) async fn publish_commit_plan(
        &mut self,
        turn_id: TurnId,
        plan: CommitPlan,
    ) -> Result<Arc<DriverState>, AgentError> {
        let CommitPlan {
            checkpoint_id,
            transitions,
            appended,
            finalize,
            finalize_turn,
            withhold_prompt,
            segments,
            artifact: artifact_transition,
            notices,
        } = plan;
        let mut required = finalize;
        let edits_ledger = !transitions.is_empty() || !appended.is_empty();
        let (history, mut ledger, context, prior_family) = {
            let manifest = self.authority.checkpoint();
            let rejected = || {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "canonical history rejected an atomic semantic group",
                )
            };
            let mut history = if withhold_prompt {
                manifest.canonical().history().without_last_segment()
            } else {
                manifest.canonical().history().clone()
            };
            for segment in segments {
                history = history.append(segment).map_err(|_| rejected())?;
            }
            let mut ledger = manifest.ledger().clone();
            for (operation_id, phase) in transitions {
                ledger = ledger
                    .advance(operation_id.0, [phase])
                    .map_err(runtime_manifest_error)?;
            }
            (
                history,
                ledger,
                manifest.canonical().context().retained_for_exact_resume(),
                manifest.provider_state().cloned(),
            )
        };
        if finalize_turn {
            required.extend(settled_turn_operations(&ledger, turn_id)?);
        }
        let abandonment = self
            .known_turn(turn_id)
            .and_then(|shared| shared.abandonment_report());
        if (required.is_empty() && !edits_ledger)
            || required.iter().any(|operation_id| {
                !ledger.operations().into_iter().any(|record| {
                    record.operation_id() == operation_id.0
                        && record.turn() == Some(turn_id)
                        && record.class() == OperationClass::Settled
                })
            })
        {
            return Err(AgentError::new(
                AgentErrorKind::Internal,
                "canonical promotion lacks a proven completed operation",
            ));
        }
        let family = match artifact_transition {
            ArtifactTransition::Preserve => prior_family,
            ArtifactTransition::Clear => None,
            ArtifactTransition::Replace(state) => Some(state),
        };
        let finalizing = !required.is_empty();
        for operation_id in required {
            let record = ledger.operation(operation_id.0).ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "finalized operation lost its proven terminal evidence",
                )
            })?;
            let fold = fold_phase(
                record,
                checkpoint_id,
                history.identity(),
                abandonment.clone(),
            )?;
            ledger = ledger
                .advance(operation_id.0, [fold])
                .map_err(runtime_manifest_error)?;
        }
        // Make the closed debt reclaimable before a continuation's append can
        // hit capacity.
        if finalizing && !finalize_turn {
            let owned = self
                .active_root
                .iter()
                .chain(self.roots.iter())
                .map(|root| root.turn_id)
                .collect();
            ledger =
                crate::runtime::operation_record::retire_live_ledger(&ledger, turn_id, &owned)?;
        }
        for operation in appended {
            ledger = ledger
                .append_new(operation)
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = working_lifecycle(turn_id, &ledger)?;
        self.publish_turn_terminal(
            checkpoint_id,
            lifecycle,
            history,
            ledger,
            context,
            family,
            &notices,
        )
        .await
    }
}
