use super::{
    AgentError, AwaitEffectDecisionV1, AwaitServerPauseV1, AwaitToolBatchV2, ContinuationToolSlot,
    Digest, Driver, ModelRequest, OperationId, PendingEffectDecision, PromptCommand,
    RestoredHostedFrame, SessionStoreError, ToolAuditIdentity, ToolBatchResult, ToolInvocation,
    ToolProjectionReceiptV2, TurnResult, ValidatedRequestPlan, history_segment_kind,
    provider_artifact_transition, publish_observation_clip,
};
use crate::runtime::driver::tools::{ToolBatchInput, ToolBatchProgress};

impl Driver {
    /// The plan a restored frame's provider response was validated under,
    /// checked against this driver's configuration through its stable
    /// identities only: a re-resolved or freshly reopened driver observes the
    /// descriptor afresh.
    pub(super) fn restore_frame_plan(
        &self,
        provider_operation: OperationId,
        provider_request: &ModelRequest,
        provider_plan_digest: Digest,
    ) -> Result<ValidatedRequestPlan, AgentError> {
        crate::runtime::continuation::restore_frame_plan(
            &self.provider_configuration,
            &self.authority.checkpoint(),
            provider_operation,
            provider_request,
            provider_plan_digest,
        )
    }

    pub(super) async fn resume_restored_turn(
        &mut self,
        command: &PromptCommand,
        frame: AwaitEffectDecisionV1,
        invocation: ToolInvocation,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        pending: PendingEffectDecision,
    ) -> Result<TurnResult, AgentError> {
        let provider_plan = self.restore_frame_plan(
            frame.provider_operation,
            &frame.provider_request,
            frame.provider_plan_digest,
        )?;
        self.validate_provider_state_source(&provider_plan, &frame.provider_response)?;
        let observation_budget_before_batch = self.observation_budget;
        let execution = Box::pin(self.resume_restored_batch(
            command,
            &frame,
            invocation,
            projection_receipt,
            pending,
            &provider_plan,
        ))
        .await;
        let execution = match execution {
            Ok(execution) => execution,
            Err(error) => {
                self.observation_budget = observation_budget_before_batch;
                let calls = frame
                    .slots
                    .iter()
                    .map(|slot| slot.call().clone())
                    .collect::<Vec<_>>();
                let result_entry_ids = frame
                    .slots
                    .iter()
                    .map(ContinuationToolSlot::result_entry_id)
                    .collect::<Vec<_>>();
                return Err(Box::pin(self.close_interrupted_tool_batch(
                    command,
                    frame.attempt_id,
                    &calls,
                    &result_entry_ids,
                    frame.provider_operation,
                    &frame.provider_response,
                    Some(&frame.slots),
                    error,
                ))
                .await);
            }
        };
        let mut batch = frame.provider_response.output().to_vec();
        batch.extend(execution.items);
        let mut operations = execution.operations;
        operations.push(frame.provider_operation);
        let promoted = self
            .promote_tool_exchange_then_maybe_compact(
                command,
                frame.attempt_id,
                batch,
                operations,
                provider_artifact_transition(&frame.provider_response),
            )
            .await;
        self.finalize_continuation_on_refusal(
            command.turn_id,
            frame.hosted_continuation_operation,
            promoted,
        )
        .await?;
        let _ = self.apply_steering(command).await?;
        command.shared.begin_preparing()?;
        let tool_calls = usize::try_from(frame.tool_calls)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?
            .saturating_add(execution.dispatched);
        self.run_turn_from_state(
            command,
            false,
            tool_calls,
            frame.hosted_continuation_operation,
        )
        .await
    }

    pub(super) async fn resume_hosted_server_pause(
        &mut self,
        command: &PromptCommand,
        restored: RestoredHostedFrame<AwaitServerPauseV1>,
    ) -> Result<TurnResult, AgentError> {
        self.check_dispatch_allowed(command)?;
        let continuation_operation = restored.continuation_operation;
        let promoted = restored.promoted;
        let frame = restored.frame;
        let plan = self.restore_frame_plan(
            frame.provider_operation,
            &frame.provider_request,
            frame.provider_plan_digest,
        )?;
        if !promoted {
            self.validate_provider_state_source(&plan, &frame.provider_response)?;
            self.promote_completed_operations_with_history(
                command.turn_id,
                Some(history_segment_kind(frame.provider_response.output())),
                frame.provider_response.output().iter().cloned(),
                [frame.provider_operation],
                provider_artifact_transition(&frame.provider_response),
            )
            .await?;
        }
        let _ = self.apply_steering(command).await?;
        command
            .shared
            .transition(crate::state::TurnTransition::ContinueAfterModel)?;
        let tool_calls = usize::try_from(frame.tool_calls)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
        self.run_turn_from_state(command, false, tool_calls, Some(continuation_operation))
            .await
    }

    pub(super) async fn resume_hosted_tool_batch(
        &mut self,
        command: &PromptCommand,
        restored: RestoredHostedFrame<AwaitToolBatchV2>,
    ) -> Result<TurnResult, AgentError> {
        self.check_dispatch_allowed(command)?;
        let continuation_operation = restored.continuation_operation;
        let promoted = restored.promoted;
        let recovered_dispatched = restored.recovered_dispatched;
        self.observation_budget = restored.remaining_observation_budget;
        // A durable session canonicalizes its tool results in
        // `reconcile_hosted_tool_slots`, not at the driver's own call sites, so
        // this is the only place an ordinary durable round's clips can be
        // announced. Until 2026-09-18 they were computed there and discarded,
        // and the note never reached an operator on the path the product runs.
        //
        // This announces whenever the evidence is canonicalized, which on a
        // genuine reopen repeats a note the operator already saw. Telling the
        // two apart needs the frame to record that it has announced, and
        // repeating a true note is better than never showing it, so the repeat
        // stands until the frame can say otherwise.
        for clipped in &restored.observation_clips {
            publish_observation_clip(
                &command.shared,
                command.turn_id,
                restored.frame.attempt_id,
                clipped.call_id,
                &clipped.name,
                Some(clipped.clip),
            );
        }
        let frame = restored.frame;
        let plan = self.restore_frame_plan(
            frame.provider_operation,
            &frame.provider_request,
            frame.provider_plan_digest,
        )?;
        if !promoted {
            self.validate_provider_state_source(&plan, &frame.provider_response)?;
        }
        let calls = frame
            .slots
            .iter()
            .map(|slot| slot.call().clone())
            .collect::<Vec<_>>();
        let result_entry_ids = frame
            .slots
            .iter()
            .map(ContinuationToolSlot::result_entry_id)
            .collect::<Vec<_>>();
        if promoted {
            let _ = self.apply_steering(command).await?;
            command.shared.begin_preparing()?;
            let tool_calls = usize::try_from(frame.tool_calls)
                .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?
                .saturating_add(recovered_dispatched);
            return self
                .run_turn_from_state(command, false, tool_calls, Some(continuation_operation))
                .await;
        }
        let items = frame
            .slots
            .iter()
            .map(|slot| match slot {
                ContinuationToolSlot::Completed { item, .. } => Some(item.clone()),
                ContinuationToolSlot::PendingDecision { .. }
                | ContinuationToolSlot::NotAdmitted { .. } => None,
            })
            .collect::<Vec<_>>();
        let operations = frame
            .slots
            .iter()
            .filter_map(|slot| match slot {
                ContinuationToolSlot::Completed { operation_id, .. } => Some(*operation_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        // The settled prefix is the completed slots; the live loop resumes
        // after it and never dispatches a completed call again. A completed
        // slot after an unsettled one would run twice, so it is corrupt.
        let completed =
            |slot: &ContinuationToolSlot| matches!(slot, ContinuationToolSlot::Completed { .. });
        let prefix = frame
            .slots
            .iter()
            .take_while(|slot| completed(slot))
            .count();
        if frame.slots[prefix..].iter().any(completed) {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        }
        let observation_budget_before_batch = self.observation_budget;
        let execution = Box::pin(
            self.continue_tool_batch(
                ToolBatchInput {
                    command,
                    attempt_id: frame.attempt_id,
                    calls: &calls,
                    result_entry_ids: &result_entry_ids,
                    tool_calls: usize::try_from(frame.tool_calls)
                        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?,
                    provider_operation: frame.provider_operation,
                    provider_plan: &plan,
                    provider_response: &frame.provider_response,
                },
                ToolBatchProgress::settled(items, operations, recovered_dispatched),
                prefix,
            ),
        )
        .await;
        let execution = match execution {
            Ok(execution) => execution,
            Err(error) => {
                self.observation_budget = observation_budget_before_batch;
                return Err(Box::pin(self.close_interrupted_tool_batch(
                    command,
                    frame.attempt_id,
                    &calls,
                    &result_entry_ids,
                    frame.provider_operation,
                    &frame.provider_response,
                    Some(&frame.slots),
                    error,
                ))
                .await);
            }
        };
        let mut batch = frame.provider_response.output().to_vec();
        batch.extend(execution.items);
        let mut operations = execution.operations;
        operations.push(frame.provider_operation);
        let promoted = self
            .promote_tool_exchange_then_maybe_compact(
                command,
                frame.attempt_id,
                batch,
                operations,
                provider_artifact_transition(&frame.provider_response),
            )
            .await;
        self.finalize_continuation_on_refusal(
            command.turn_id,
            Some(continuation_operation),
            promoted,
        )
        .await?;
        let _ = self.apply_steering(command).await?;
        command.shared.begin_preparing()?;
        let tool_calls = usize::try_from(frame.tool_calls)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?
            .saturating_add(execution.dispatched);
        self.run_turn_from_state(command, false, tool_calls, Some(continuation_operation))
            .await
    }

    pub(super) async fn resume_restored_batch(
        &mut self,
        command: &PromptCommand,
        frame: &AwaitEffectDecisionV1,
        invocation: ToolInvocation,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        pending: PendingEffectDecision,
        provider_plan: &ValidatedRequestPlan,
    ) -> Result<ToolBatchResult, AgentError> {
        self.check_dispatch_allowed(command)?;
        let pending_index = usize::try_from(frame.pending_index)
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
        let calls = frame
            .slots
            .iter()
            .map(|slot| slot.call().clone())
            .collect::<Vec<_>>();
        let result_entry_ids = frame
            .slots
            .iter()
            .map(ContinuationToolSlot::result_entry_id)
            .collect::<Vec<_>>();
        let items = frame
            .slots
            .iter()
            .map(|slot| match slot {
                ContinuationToolSlot::Completed { item, .. } => Some(item.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let operations = frame
            .slots
            .iter()
            .take(pending_index)
            .filter_map(|slot| match slot {
                ContinuationToolSlot::Completed { operation_id, .. } => Some(*operation_id),
                _ => None,
            })
            .collect::<Vec<_>>();
        let pending_call = &calls[pending_index];
        let authorization =
            Box::pin(self.drive_restored_effect_decision(command, pending_call, pending, frame))
                .await?;
        let batch = ToolBatchInput {
            command,
            attempt_id: frame.attempt_id,
            calls: &calls,
            result_entry_ids: &result_entry_ids,
            tool_calls: usize::try_from(frame.tool_calls)
                .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?,
            provider_operation: frame.provider_operation,
            provider_plan,
            provider_response: &frame.provider_response,
        };
        let mut progress = ToolBatchProgress::settled(items, operations, 0);
        let audit_identity = ToolAuditIdentity::from_invocation(&invocation);
        Box::pin(self.settle_effect_decision(
            batch,
            &mut progress,
            pending_index,
            pending_call.clone(),
            invocation,
            projection_receipt,
            authorization,
            audit_identity,
        ))
        .await?;
        Box::pin(self.continue_tool_batch(batch, progress, pending_index + 1)).await
    }
}
