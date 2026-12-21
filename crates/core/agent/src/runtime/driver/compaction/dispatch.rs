//! Dispatching a prepared compaction and consuming its stream.

use super::{CompactionAttempt, CompactionDetail, MeasuredSource, PreparedCompaction};
use crate::runtime::OperationId;
use crate::runtime::admission::validate_configuration_runtime_authority;
use crate::runtime::compaction::live::{CompactionStreamError, LiveCompaction};
use crate::runtime::compaction::request::compact_runtime_endpoint_error;
use crate::runtime::compaction::{
    DurableCompactionIdentity, DurableCompactionRequestRecord, ExactCompactionRuntime,
};
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::model_cleanup::{
    abandoned_compaction_error, ambiguous_compaction_error, join_cancelled_model_start,
    join_cancelled_model_stream,
};
use crate::runtime::driver::{Driver, ModelStartAdmission};
use crate::runtime::operation_record::typed::Phase;
use crate::runtime::operation_record::working_lifecycle_for_root;
use crate::runtime::terminal::cancelled_error;
use crate::{
    AgentCompactSessionOutcome, AgentError, AgentErrorKind, AgentSessionEndpointError,
    CheckpointId, TelemetryObservationKind,
};
use futures_util::StreamExt;
use plakous_model::{
    ModelError, ModelErrorKind, ModelErrorPhase, ModelEvent, ModelOperationRoot, ModelResponse,
};
use std::sync::Arc;

impl Driver {
    /// Persists the prepared request, dispatches it once, and settles the
    /// outcome: publish on success, terminalize on failure.
    pub(super) async fn dispatch_compaction(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: ExactCompactionRuntime,
        measured: &MeasuredSource,
        prepared: PreparedCompaction,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let identity = attempt.identity;
        let source = identity.source;
        let record = DurableCompactionRequestRecord {
            version: if measured.native { 3 } else { 2 },
            workflow_id: identity.workflow_id,
            turn_fence: attempt.origin.is_turn_fence(),
            operation_id: attempt.request.operation_id.clone(),
            source_session: source.session_id,
            source_branch: source.branch_id,
            source_checkpoint: source.checkpoint_id,
            source_history: measured.projection.history().identity(),
            cut: prepared.cut_identity,
            request: prepared.request,
            provider_configuration: runtime.provider_configuration.as_ref().clone(),
            source_harness_plan: measured.harness_plan,
            before_measurement: measured.before.measurement_identity(),
            before_status: measured.before.status_identity(),
            before_input_tokens: measured.before.input_tokens(),
            target_affinity_entropy: [0; 32],
        };
        let (compaction_operation, provider_operation) = self
            .prepare_compaction_operations(identity, &record, prepared.prepared.record())
            .await
            .map_err(|error| compact_runtime_endpoint_error(&error))?;
        let mut live = LiveCompaction::prepared(
            attempt.origin,
            attempt.active.cloned(),
            identity,
            (compaction_operation, provider_operation),
            record,
            prepared.prepared,
            prepared.validated,
            runtime,
        );
        if attempt.origin.pressure_forced() {
            self.turn_budgets.pressure_fold_spent = true;
        }
        committed_detail.idle_gap = self.note_provider_request();
        let result = Box::pin(self.run_compaction_call(&mut live)).await;
        self.settle_compaction(attempt, measured, &mut live, result, committed_detail)
            .await
    }

    async fn run_compaction_call(
        &mut self,
        live: &mut LiveCompaction,
    ) -> Result<ModelResponse, AgentError> {
        let parking = plakous_model::ModelDispatchParking::new();
        let result = Box::pin(self.run_compaction_call_inner(live, &parking)).await;
        self.request_slot.take();
        self.dispatch_parked_elapsed = self
            .dispatch_parked_elapsed
            .saturating_add(parking.parked());
        result
    }

    async fn run_compaction_call_inner(
        &mut self,
        live: &mut LiveCompaction,
        parking: &plakous_model::ModelDispatchParking,
    ) -> Result<ModelResponse, AgentError> {
        self.request_slot = self
            .take_request_slot(live.cancellation.clone(), None)
            .await?;
        let wait_elapsed_before = self.credential_wait_elapsed;
        let held_before = self.placement_wait_elapsed;
        let (base_deadline, context) = live.begin_call()?;
        let context = context.with_dispatch_parking(parking.clone());
        let mut deadline_at;
        let mut slot_wait_elapsed = std::time::Duration::ZERO;
        let identity = live.identity;
        let (compaction_operation, provider_operation) = live.operations;
        let cancellation = live.cancellation.clone();
        let prepared_record = live.prepared_record.clone();
        let plan = live.plan.clone();
        let model = Arc::clone(&live.runtime.model);
        let provider_configuration = Arc::clone(&live.runtime.provider_configuration);
        let descriptor = provider_configuration.effective().descriptor().clone();
        let mut marked = false;
        let start = loop {
            slot_wait_elapsed += self.resume_request_slot(&cancellation).await?;
            deadline_at = base_deadline
                + self
                    .credential_wait_elapsed
                    .saturating_sub(wait_elapsed_before)
                + self.placement_wait_elapsed.saturating_sub(held_before)
                + slot_wait_elapsed;
            if self.placement_unavailable() {
                continue;
            }
            if self.shutdown.is_cancelled() || cancellation.is_cancelled() {
                return Err(cancelled_error());
            }
            if crate::executor::now() >= deadline_at {
                return Err(self.model_timeout_error());
            }
            let (dispatch_authority, dispatch_checked_at) = match self
                .check_compaction_authority(Arc::clone(&model), self.clock.now(), deadline_at)
                .await?
            {
                Ok(authority) => authority,
                Err(plakous_model::RuntimeModelAuthorityError::AwaitingCredential) => {
                    self.wait_for_credential(Arc::clone(&model), cancellation.clone())
                        .await?;
                    continue;
                }
                Err(error) => return Err(self.authority_error(error)),
            };
            if crate::executor::now() >= deadline_at {
                return Err(self.model_timeout_error());
            }
            validate_configuration_runtime_authority(
                &provider_configuration,
                &descriptor,
                &dispatch_authority,
                dispatch_checked_at,
            )
            .map_err(ModelError::from)
            .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))?;
            prepared_record
                .revalidate_first_dispatch(
                    &descriptor,
                    &plan,
                    &dispatch_authority,
                    dispatch_checked_at,
                )
                .map_err(ModelError::from)
                .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))?;
            if self.placement_unavailable() {
                continue;
            }
            if !marked {
                self.transition_compaction_operations(
                    identity,
                    compaction_operation,
                    provider_operation,
                    identity.dispatched_checkpoint,
                    [Phase::Dispatched, Phase::Dispatched],
                )
                .await?;
                marked = true;
            }
            if self.placement_unavailable() {
                continue;
            }
            self.start_authority().admit().await?;
            if self.shutdown.is_cancelled() || cancellation.is_cancelled() {
                return Err(cancelled_error());
            }
            if crate::executor::now() >= deadline_at {
                return Err(self.model_timeout_error());
            }
            dispatch_authority
                .validate(&descriptor, self.clock.now())
                .map_err(|error| self.authority_error(error))?;
            if self.placement_unavailable() {
                continue;
            }
            let mut start = live.take_prepared()?.start(context);
            let mut task_context = std::task::Context::from_waker(std::task::Waker::noop());
            break match start.as_mut().poll(&mut task_context) {
                std::task::Poll::Pending => ModelStartAdmission::Pending(start),
                std::task::Poll::Ready(result) => ModelStartAdmission::Ready(result),
            };
        };
        // Time the dispatch parked before sending moves the start bound.
        let mut unparked = Some(crate::executor::sleep_until(deadline_at));
        let mut timeout = Box::pin(parking.expiry(|parked| match unparked.take() {
            Some(sleep) if parked.is_zero() => sleep,
            _ => crate::executor::sleep_until(deadline_at + parked),
        }));
        let mut stream = match start {
            ModelStartAdmission::Ready(result) => result.map_err(AgentError::from_model)?,
            ModelStartAdmission::Pending(mut start) => loop {
                tokio::select! {
                    () = cancellation.cancelled() => {
                        let cleanup = join_cancelled_model_start(start, self.config.model_cleanup_timeout).await;
                        return Err(cleanup.compaction_failure(abandoned_compaction_error(AgentErrorKind::Cancelled, "compaction was abandoned after dispatch because the turn was cancelled; it was not applied and may have been billed")));
                    }
                    () = self.shutdown.cancelled() => {
                        cancellation.cancel();
                        let cleanup = join_cancelled_model_start(start, self.config.model_cleanup_timeout).await;
                        return Err(cleanup.compaction_failure(ambiguous_compaction_error("runtime stopped after compaction dispatch")));
                    }
                    () = &mut timeout => {
                        cancellation.cancel();
                        let cleanup = join_cancelled_model_start(start, self.config.model_cleanup_timeout).await;
                        return Err(cleanup.compaction_failure(self.abandoned_compaction_timeout()));
                    }
                    control = self.control_receiver.recv() => {
                        let Some(control) = control else {
                            cancellation.cancel();
                            let cleanup = join_cancelled_model_start(start, self.config.model_cleanup_timeout).await;
                            return Err(cleanup.compaction_failure(abandoned_compaction_error(AgentErrorKind::Cancelled, "compaction was abandoned after dispatch because the runtime control closed; it was not applied and may have been billed")));
                        };
                        Box::pin(self.handle_control(live.active(), control)).await;
                    }
                    result = &mut start => break result.map_err(AgentError::from_model)?,
                }
            },
        };
        loop {
            let next = tokio::select! {
                () = cancellation.cancelled() => {
                    let cleanup = join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await;
                    return Err(cleanup.compaction_failure(abandoned_compaction_error(AgentErrorKind::Cancelled, "compaction was abandoned after dispatch because the turn was cancelled; it was not applied and may have been billed")));
                }
                () = self.shutdown.cancelled() => {
                    cancellation.cancel();
                    let cleanup = join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await;
                    return Err(cleanup.compaction_failure(ambiguous_compaction_error("runtime stopped after compaction dispatch")));
                }
                control = self.control_receiver.recv() => {
                    let Some(control) = control else {
                        cancellation.cancel();
                        let cleanup = join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await;
                        return Err(cleanup.compaction_failure(abandoned_compaction_error(AgentErrorKind::Cancelled, "compaction was abandoned after dispatch because the runtime control closed; it was not applied and may have been billed")));
                    };
                    Box::pin(self.handle_control(live.active(), control)).await;
                    continue;
                }
                item = stream.next() => item,
            };
            let Some(item) = next else { break };
            let event = item.map_err(AgentError::from_model)?;
            if let ModelEvent::PromptCacheDiagnosis(diagnosis) = &event {
                self.emit_telemetry(
                    self.telemetry_context_for_turn(live.turn_id())
                        .with_attempt(live.identity.attempt_id),
                    &TelemetryObservationKind::PromptCacheDiagnosis {
                        reason: diagnosis.reason,
                        missed_input_tokens: diagnosis.missed_input_tokens,
                    },
                );
            }
            live.observe_event(event).map_err(|error| match error {
                CompactionStreamError::ContradictoryTerminal => ambiguous_compaction_error(
                    "compaction provider contradicted an observed terminal response",
                ),
                CompactionStreamError::ForeignPlan => self.model_failure(
                    ModelErrorKind::InvalidEvent,
                    "compaction response belongs to another prepared plan",
                    ModelErrorPhase::Terminal,
                ),
                CompactionStreamError::InvalidTerminal(error) => {
                    self.project_model_error(error, ModelErrorPhase::Terminal)
                }
            })?;
        }
        live.finish_stream()
    }

    pub(super) async fn transition_compaction_operations(
        &mut self,
        identity: DurableCompactionIdentity,
        compaction_operation: OperationId,
        provider_operation: OperationId,
        checkpoint_id: CheckpointId,
        phases: [Phase; 2],
    ) -> Result<(), AgentError> {
        let mut ledger = self.authority.checkpoint().ledger().clone();
        for (operation, phase) in [compaction_operation, provider_operation]
            .into_iter()
            .zip(phases)
        {
            ledger = ledger
                .advance_staged(operation.0, [phase])
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = working_lifecycle_for_root(
            ModelOperationRoot::SessionWorkflow(identity.workflow_id),
            &ledger,
        )?;
        self.publish_ledger(checkpoint_id, lifecycle, ledger)
            .await?;
        Ok(())
    }
}
