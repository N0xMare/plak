//! Settling a dispatched compaction: its response or its failure.

use super::{COMMITTED_PRESSURE_FOLD_CAP, CompactionAttempt, CompactionDetail, MeasuredSource};
use crate::runtime::compaction::live::LiveCompaction;
use crate::runtime::compaction::record::compaction_operation_component;
use crate::runtime::compaction::{
    CompactionCompletionError, DurableCompactionIdentity, ExactCompactionRuntime,
};
use crate::runtime::driver::Driver;
use crate::runtime::durable::DurableSessionAddress;
use crate::runtime::observation::committed_compaction_summary;
use crate::{
    AgentCompactSessionOutcome, AgentError, AgentErrorKind, AgentSessionEndpointError,
    DurableOperationState,
};
use plakous_model::ModelResponse;

impl Driver {
    pub(super) async fn settle_compaction(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        measured: &MeasuredSource,
        live: &mut LiveCompaction,
        result: Result<ModelResponse, AgentError>,
        native_protected_history: bool,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let identity = live.identity;
        let (compaction, provider) = live.operations;
        let recovery = |driver: &Self| AgentCompactSessionOutcome::RecoveryRequired {
            checkpoint: driver.authority.checkpoint().id(),
            diagnostic: None,
        };
        let (error, response) = match &result {
            Err(error) => (error.clone(), None),
            Ok(response) => {
                // Losing completion evidence after payment never authorizes replay.
                let Ok(completed) = compaction_operation_component(response) else {
                    return Ok(recovery(self));
                };
                if self
                    .transition_compaction_operations(
                        identity,
                        compaction,
                        provider,
                        identity.completed_checkpoint,
                        DurableOperationState::Completed(completed),
                    )
                    .await
                    .is_err()
                {
                    return Ok(recovery(self));
                }
                match self.publish_compaction_success(live, response).await {
                    Ok((target, occupancy_after)) => {
                        if live.origin.pressure_forced() {
                            self.pressure_folds_committed += 1;
                        }
                        if live.origin.is_turn_fence() {
                            self.turn_budgets.pressure_fold_spent =
                                self.pressure_folds_committed >= COMMITTED_PRESSURE_FOLD_CAP;
                        }
                        return Ok(AgentCompactSessionOutcome::Compacted {
                            workflow_id: identity.workflow_id,
                            source: identity.source.checkpoint_id,
                            target,
                            summary: committed_compaction_summary(&self.authority).map(|summary| {
                                summary.with_occupancy(measured.occupancy_before, occupancy_after)
                            }),
                            feed_seq: self.authority.feed_seq_at(target),
                        });
                    }
                    Err(
                        CompactionCompletionError::RecoveryRequired(error)
                        | CompactionCompletionError::Semantic(error),
                    ) => (error, Some(response)),
                }
            }
        };
        let failed = self
            .terminalize_compaction_failure(live, &error, response)
            .await
            .unwrap_or_else(|_| recovery(self));
        if live.origin.is_turn_fence() {
            let billed = response.is_some()
                || self
                    .authority
                    .checkpoint()
                    .manifest()
                    .ledger()
                    .operation(provider.0)
                    .is_some_and(|record| {
                        super::possibly_billed(record)
                            && !record.transitions().iter().any(|transition| {
                                matches!(
                                    transition.state(),
                                    DurableOperationState::ProvenNotDispatched(_)
                                )
                            })
                    });
            self.turn_budgets.paid_fold_spent |= billed;
            if !billed {
                self.turn_budgets.pressure_fold_spent = false;
            }
        }
        if !matches!(failed, AgentCompactSessionOutcome::Failed { .. })
            || error.kind() == AgentErrorKind::Cancelled
        {
            return Ok(failed);
        }
        self.placeholders_after_failed_fold(
            attempt,
            &live.runtime,
            measured,
            native_protected_history,
            failed,
            committed_detail,
        )
        .await
    }

    /// The free rung after a definite paid-fold failure, as a
    /// new workflow on the current head; `failed` stands when it cannot act.
    async fn placeholders_after_failed_fold(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
        native_protected_history: bool,
        failed: AgentCompactSessionOutcome,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let head = self.authority.checkpoint();
        let topology = head.manifest().topology();
        let current = DurableSessionAddress::new(
            topology.session_id,
            topology.branch_id,
            topology.checkpoint_id,
        );
        let fallback_operation = format!("{}:placeholders", attempt.request.operation_id);
        let Ok(fallback) = DurableCompactionIdentity::new(&fallback_operation, current) else {
            return Ok(failed);
        };
        match Box::pin(self.replace_protected_tool_results(
            attempt.active,
            attempt.origin,
            runtime,
            fallback,
            &fallback_operation,
            measured.harness_plan,
            measured.before,
            measured.occupancy_before,
            native_protected_history,
            &mut committed_detail.no_eligible_detail,
        ))
        .await
        {
            Ok(placeholders @ AgentCompactSessionOutcome::Compacted { .. }) => {
                if let AgentCompactSessionOutcome::Failed { diagnostic, .. } = &failed {
                    committed_detail.diagnostic.clone_from(diagnostic);
                }
                Ok(placeholders)
            }
            Ok(AgentCompactSessionOutcome::NoEligibleRange) => {
                committed_detail.exhausted = true;
                Ok(failed)
            }
            _ => Ok(failed),
        }
    }
}
