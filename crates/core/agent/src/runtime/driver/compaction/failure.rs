//! Terminalizing a compaction that did not commit.

use crate::runtime::compaction::fold::compact_diagnostic;
use crate::runtime::compaction::live::LiveCompaction;
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::Driver;
use crate::runtime::driver::model_cleanup::agent_model_timeout;
use crate::runtime::operation_record::typed::{WorkflowUnobserved, settled_workflow_component};
use crate::runtime::operation_record::working_lifecycle;
use crate::runtime::terminal::DurableAgentError;
use crate::{
    AgentCompactSessionOutcome, AgentError, AgentErrorKind, DurableOperationState,
    DurableOperationTransition, RuntimeLifecycle,
};
use plakous_model::ModelResponse;

impl Driver {
    /// Any failure to close both records leaves the current head for recovery.
    pub(super) async fn terminalize_compaction_failure(
        &mut self,
        live: &mut LiveCompaction,
        error: &AgentError,
        response: Option<&ModelResponse>,
    ) -> Result<AgentCompactSessionOutcome, AgentError> {
        let identity = live.identity;
        let (compaction, provider) = live.operations;
        let failure = DurableAgentError::from_error(error)?;
        if error.kind() == AgentErrorKind::OutcomeUnknown {
            let evidence = WorkflowUnobserved::Reported(failure).to_component()?;
            let result = self
                .transition_compaction_operations(
                    identity,
                    compaction,
                    provider,
                    identity.failure_evidence_checkpoint,
                    DurableOperationState::OutcomeUnknown(evidence),
                )
                .await;
            return Ok(AgentCompactSessionOutcome::RecoveryRequired {
                checkpoint: result.map_or_else(
                    |_| self.authority.checkpoint().id(),
                    |()| identity.failure_evidence_checkpoint,
                ),
                diagnostic: Some(compact_diagnostic(error)),
            });
        }
        let evidence = settled_workflow_component(&Err(failure))?;
        let states = [
            self.operation_state(compaction)?,
            self.operation_state(provider)?,
        ];
        if !states.iter().all(|s| {
            matches!(
                s,
                DurableOperationState::Completed(_) | DurableOperationState::ProvenNotDispatched(_)
            )
        }) {
            // A prepared pair or a rejection bound to this exact dispatch
            // proves no send. Any other definite failure may have been billed.
            let unsent = matches!(
                states,
                [
                    DurableOperationState::Prepared,
                    DurableOperationState::Prepared
                ]
            ) || (response.is_none()
                && error.model_dispatch_rejection().is_some_and(|proof| {
                    proof.matches(live.prepared_record.identity(), identity.attempt_id)
                }));
            let state = if unsent {
                DurableOperationState::ProvenNotDispatched(evidence.clone())
            } else {
                DurableOperationState::Completed(evidence.clone())
            };
            self.transition_compaction_operations(
                identity,
                compaction,
                provider,
                identity.failure_evidence_checkpoint,
                state,
            )
            .await?;
        }
        let manifest = self.authority.checkpoint();
        let topology = manifest.topology();
        let source = identity.source;
        if (topology.session_id, topology.branch_id) != (source.session_id, source.branch_id)
            || manifest.canonical().history().identity() != live.record.source_history
        {
            return Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "compaction failure publication lost its exact semantic source",
            ));
        }
        // Preserve the actual provider outcome even if its response failed the fold.
        let (DurableOperationState::Completed(provider_evidence)
        | DurableOperationState::ProvenNotDispatched(provider_evidence)) =
            self.operation_state(provider)?
        else {
            return Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "compaction provider failure lacks definite terminal evidence",
            ));
        };
        let mut ledger = manifest.ledger().clone();
        for (id, terminal) in [(compaction, evidence), (provider, provider_evidence)] {
            ledger = ledger
                .transition_operation(
                    id.0,
                    DurableOperationTransition::new(
                        identity.failure_checkpoint,
                        DurableOperationState::Finalized(terminal),
                    ),
                )
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = match live.turn_id() {
            Some(turn) if live.origin.is_turn_fence() => working_lifecycle(turn, &ledger)?,
            _ => RuntimeLifecycle::Quiescent,
        };
        self.publish_ledger(identity.failure_checkpoint, lifecycle, ledger)
            .await?;
        Ok(AgentCompactSessionOutcome::Failed {
            checkpoint: identity.failure_checkpoint,
            diagnostic: Some(compact_diagnostic(error)),
            usage: response.and_then(ModelResponse::usage),
        })
    }

    pub(super) fn abandoned_compaction_timeout(&self) -> AgentError {
        agent_model_timeout(
            &self.model_error_target,
            "compaction was abandoned when its deadline elapsed after dispatch; it was not \
             applied and may have been billed",
        )
    }
}
