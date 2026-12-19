//! Terminalizing a compaction that did not commit.

use crate::runtime::compaction::fold::compact_diagnostic;
use crate::runtime::compaction::live::LiveCompaction;
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::Driver;
use crate::runtime::driver::model_cleanup::agent_model_timeout;
use crate::runtime::operation_record::typed::{
    AttemptEvidence, AttemptFold, AttemptPhase, AttemptUnobserved, CompactionClose, Phase,
    WorkflowPhase, WorkflowUnobserved,
};
use crate::runtime::operation_record::{OperationClass, working_lifecycle};
use crate::runtime::terminal::DurableAgentError;
use crate::{AgentCompactSessionOutcome, AgentError, AgentErrorKind, RuntimeLifecycle};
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
            let result = self
                .transition_compaction_operations(
                    identity,
                    compaction,
                    provider,
                    identity.failure_evidence_checkpoint,
                    [
                        Phase::Workflow(WorkflowPhase::Unresolved(WorkflowUnobserved::Reported(
                            failure.clone(),
                        ))),
                        Phase::Attempt(AttemptPhase::Unresolved(AttemptUnobserved::Reported(
                            AttemptEvidence::Failure(failure),
                        ))),
                    ],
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
        let states = [
            self.operation_class(compaction)?,
            self.operation_class(provider)?,
        ];
        if !states.iter().all(|class| *class == OperationClass::Settled) {
            // A prepared pair or a rejection bound to this exact dispatch
            // proves no send. Any other definite failure may have been billed.
            let unsent = states == [OperationClass::Prepared, OperationClass::Prepared]
                || (response.is_none()
                    && error.model_dispatch_rejection().is_some_and(|proof| {
                        proof.matches(live.prepared_record.identity(), identity.attempt_id)
                    }));
            self.transition_compaction_operations(
                identity,
                compaction,
                provider,
                identity.failure_evidence_checkpoint,
                [
                    Phase::Workflow(WorkflowPhase::Settled {
                        not_dispatched: unsent,
                        failure: Some(failure.clone()),
                    }),
                    Phase::Attempt(AttemptPhase::Settled {
                        not_dispatched: unsent,
                        evidence: AttemptEvidence::Failure(failure.clone()),
                    }),
                ],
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
        // Preserve the actual provider outcome even if its response failed
        // the fold: its fold keeps it and says the compaction failed.
        if self.operation_class(provider)? != OperationClass::Settled {
            return Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "compaction provider failure lacks definite terminal evidence",
            ));
        }
        let ledger = manifest
            .ledger()
            .advance(
                compaction.0,
                [Phase::Workflow(WorkflowPhase::Closed(
                    CompactionClose::Failed(failure),
                ))],
            )
            .and_then(|ledger| {
                ledger.advance(
                    provider.0,
                    [Phase::Attempt(AttemptPhase::Folded(
                        AttemptFold::CompactionFailed,
                    ))],
                )
            })
            .map_err(runtime_manifest_error)?;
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
