//! Tool admission and bounded batch execution.

mod interrupted;

use crate::runtime::ArtifactTransition;
use crate::runtime::continuation::{ContinuationToolSlot, ToolBatchContinuation};
use crate::runtime::control::effect_intent_bytes;
use crate::runtime::driver::execution::{
    canonicalize_observed_tool_execution, execute_indexed_tool, publish_observation_clip,
};
use crate::runtime::driver::{
    AdmittedToolCall, AdmittedToolExecution, AuthorizationOutcome, Driver,
    DurableEffectIntentEnvelope, IndexedToolAuthority, IndexedToolFuture, IndexedToolRequest,
    ToolAdmission, ToolBatchResult,
};
use crate::runtime::observation::{
    bounded_rejection_detail, normalized_tool_failure, rejected_tool_call_observation,
    tool_result_observation_with_subject,
};
use crate::runtime::operation_record::{
    canonical_tool_operation_binding, tool_operation_binding, tool_operation_terminal_state,
};
use crate::runtime::terminal::{DurableAgentError, cancelled_error};
use crate::runtime::{
    OperationId, PreparedToolInvocation, PromptCommand, ToolExecutionResult, ToolPresentation,
};
use crate::tool_runtime::{AuthorizedToolInvocation, EffectDispatchIntent, PendingEffectDecision};
use crate::{
    AgentError, AgentErrorKind, AgentEventKind, DurableOperationKind, DurableOperationState,
    EventContext, SessionStoreError, ToolAuditIdentity, ToolCallAttemptIdentity,
    ToolCallerLineageView,
};
use futures_util::StreamExt;

pub(super) struct AdmissionPresentation {
    pub presentation: ToolPresentation,
    pub want_value: bool,
}
use futures_util::stream::FuturesUnordered;
use plakous_model::{
    AttemptId, ConversationItem, EntryId, HistorySegmentKind, ModelResponse, TextBlock,
    ToolCallBlock, ToolConcurrency, ToolEffect, ToolName, ToolResourceKey, ToolResultBlock,
    ToolResultKind, ToolResultPart, TurnId, ValidatedRequestPlan,
};
use plakous_tools::{
    ToolInvocation, ToolInvocationRequest, ToolOwnerClass, ToolProjectionReceiptV2,
    ToolRuntimeError, ToolRuntimeErrorKind,
};
use std::collections::BTreeSet;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
impl Driver {
    fn undispatched_tool_result(
        &mut self,
        call: &ToolCallBlock,
        result_entry_id: EntryId,
        interruption: &AgentError,
    ) -> Result<ConversationItem, AgentError> {
        let error = if interruption.kind() == AgentErrorKind::Cancelled {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Cancelled,
                "tool was not dispatched because the turn was cancelled",
            )
        } else {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                format!(
                    "tool was not dispatched because the turn failed ({:?})",
                    interruption.kind()
                ),
            )
        };
        canonicalize_observed_tool_execution(
            result_entry_id,
            ToolExecutionResult::new(normalized_tool_failure(call, &error)?, false),
            &mut self.observation_budget,
        )
        .map(|(item, _)| item)
    }

    fn failed_tool_result(
        &mut self,
        call: &ToolCallBlock,
        result_entry_id: EntryId,
        failure: &AgentError,
    ) -> Result<ConversationItem, AgentError> {
        let kind = if failure.kind() == AgentErrorKind::Cancelled {
            ToolRuntimeErrorKind::Cancelled
        } else {
            ToolRuntimeErrorKind::Execution
        };
        let error = ToolRuntimeError::new(kind, failure.message());
        canonicalize_observed_tool_execution(
            result_entry_id,
            ToolExecutionResult::new(normalized_tool_failure(call, &error)?, true),
            &mut self.observation_budget,
        )
        .map(|(item, _)| item)
    }

    pub(super) async fn execute_tool_batch(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        calls: Vec<ToolCallBlock>,
        result_entry_ids: Vec<EntryId>,
        tool_calls: usize,
        provider_operation: OperationId,
        provider_plan: &ValidatedRequestPlan,
        provider_response: &ModelResponse,
    ) -> Result<ToolBatchResult, AgentError> {
        self.check_dispatch_allowed(command)?;
        let batch = ToolBatchInput {
            command,
            attempt_id,
            calls: &calls,
            result_entry_ids: &result_entry_ids,
            tool_calls,
            provider_operation,
            provider_plan,
            provider_response,
        };
        let progress = ToolBatchProgress::settled(vec![None; calls.len()], Vec::new(), 0);
        Box::pin(self.continue_tool_batch(batch, progress, 0)).await
    }

    /// Admits and runs `batch.calls[start..]` in source order, after the
    /// calls `progress` already settled. A fresh batch starts at 0; a batch
    /// restored from its continuation frame starts after its settled prefix
    /// and never dispatches a settled call again.
    pub(in crate::runtime::driver) async fn continue_tool_batch(
        &mut self,
        batch: ToolBatchInput<'_>,
        mut progress: ToolBatchProgress,
        start: usize,
    ) -> Result<ToolBatchResult, AgentError> {
        let ToolBatchInput {
            command,
            attempt_id,
            calls,
            result_entry_ids,
            ..
        } = batch;
        let mut headroom_refused = false;
        for (index, call) in calls.iter().cloned().enumerate().skip(start) {
            if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                command.cancellation.cancel();
                return Err(cancelled_error());
            }
            self.reserved_top_level_operations = progress
                .read_only
                .len()
                .saturating_mul(crate::runtime::operation_record::TOOL_REQUEST_RECORD_RESERVATION)
                .saturating_add(
                    (progress.pending_reads.len() + progress.pending_mutations.len())
                        .saturating_mul(
                            crate::runtime::operation_record::TOOL_REQUEST_RECORD_RESERVATION + 1,
                        ),
                );
            let charged = self
                .authority
                .checkpoint()
                .ledger()
                .operation_count()
                .saturating_add(self.reserved_top_level_operations);
            if headroom_refused
                || !crate::runtime::operation_record::has_operation_headroom(charged, 0)
            {
                headroom_refused = true;
                let error = ToolRuntimeError::new(
                    ToolRuntimeErrorKind::ResourceLimit,
                    crate::runtime::operation_record::BATCH_HEADROOM_REFUSAL,
                );
                let (item, clip) = canonicalize_observed_tool_execution(
                    result_entry_ids[index],
                    ToolExecutionResult::new(normalized_tool_failure(&call, &error)?, false),
                    &mut self.observation_budget,
                )?;
                publish_observation_clip(
                    &command.shared,
                    command.turn_id,
                    attempt_id,
                    call.call_id(),
                    call.exposed_name(),
                    clip,
                );
                progress.items[index] = Some(item);
                continue;
            }
            let source_index = u32::try_from(index).map_err(|_| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "tool source index exceeded the durable manifest bound",
                )
            })?;
            match Box::pin(self.admit_tool(command, attempt_id, &call)).await? {
                ToolAdmission::RejectedBeforeValidation {
                    execution,
                    attempt,
                    reason,
                    detail,
                } => {
                    Box::pin(self.flush_mutating_group(batch, &mut progress)).await?;
                    self.prepare_pending_reads(batch, &mut progress).await?;
                    let result_entry_id = result_entry_ids[index];
                    let operation_id = self
                        .prepare_rejected_tool_operation(
                            command.turn_id,
                            attempt_id,
                            source_index,
                            &call,
                            result_entry_id,
                            &execution,
                        )
                        .await?;
                    let (item, clip) = canonicalize_observed_tool_execution(
                        result_entry_id,
                        execution,
                        &mut self.observation_budget,
                    )?;

                    publish_observation_clip(
                        &command.shared,
                        command.turn_id,
                        attempt_id,
                        call.call_id(),
                        call.exposed_name(),
                        clip,
                    );
                    let _ = command.shared.events.publish(
                        EventContext::call(command.turn_id, attempt_id, call.call_id()),
                        AgentEventKind::ToolPreparationRejected {
                            attempt,
                            lineage: ToolCallerLineageView::from_lineage(
                                call.correlation().caller_lineage(),
                            ),
                            reason,
                            detail: Some(Arc::from(bounded_rejection_detail(&detail))),
                            // A rejected call never starts, so nothing else in
                            // the stream says what it sent.
                            observation: Some(rejected_tool_call_observation(&call)),
                        },
                    );
                    progress.items[index] = Some(item);
                    progress.operations.push(operation_id);
                }
                ToolAdmission::RejectedAfterValidation { execution } => {
                    Box::pin(self.flush_mutating_group(batch, &mut progress)).await?;
                    self.prepare_pending_reads(batch, &mut progress).await?;
                    let result_entry_id = result_entry_ids[index];
                    let operation_id = self
                        .prepare_rejected_tool_operation(
                            command.turn_id,
                            attempt_id,
                            source_index,
                            &call,
                            result_entry_id,
                            &execution,
                        )
                        .await?;
                    let (item, clip) = canonicalize_observed_tool_execution(
                        result_entry_id,
                        execution,
                        &mut self.observation_budget,
                    )?;

                    publish_observation_clip(
                        &command.shared,
                        command.turn_id,
                        attempt_id,
                        call.call_id(),
                        call.exposed_name(),
                        clip,
                    );
                    progress.items[index] = Some(item);
                    progress.operations.push(operation_id);
                }
                ToolAdmission::Admitted {
                    execution,
                    audit_identity,
                } => {
                    Box::pin(self.dispatch_admitted_tool(
                        batch,
                        &mut progress,
                        index,
                        source_index,
                        call,
                        execution,
                        audit_identity,
                    ))
                    .await?;
                }
                ToolAdmission::DecisionRequired {
                    invocation,
                    projection_receipt,
                    pending,
                    audit_identity,
                } => {
                    Box::pin(self.flush_mutating_group(batch, &mut progress)).await?;
                    self.prepare_pending_reads(batch, &mut progress).await?;
                    if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
                        self.settle_superseded_tool(
                            batch,
                            &mut progress,
                            index,
                            source_index,
                            &call,
                        )
                        .await?;
                        continue;
                    }
                    Box::pin(self.dispatch_decision_required_tool(
                        batch,
                        &mut progress,
                        index,
                        call,
                        invocation,
                        projection_receipt,
                        pending,
                        audit_identity,
                    ))
                    .await?;
                }
            }
        }
        Box::pin(self.flush_mutating_group(batch, &mut progress)).await?;
        self.prepare_pending_reads(batch, &mut progress).await?;
        if !progress.read_only.is_empty() {
            progress.dispatched = progress.dispatched.saturating_add(
                Box::pin(self.execute_read_only_group(
                    command,
                    attempt_id,
                    progress.read_only,
                    &mut progress.items,
                ))
                .await?,
            );
        }
        self.reserved_top_level_operations = 0;
        let items = progress
            .items
            .into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "tool batch completed without every source-ordered result",
                )
            })?;
        Ok(ToolBatchResult {
            items,
            dispatched: progress.dispatched,
            operations: progress.operations,
        })
    }

    async fn prepare_pending_reads(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
    ) -> Result<(), AgentError> {
        if progress.pending_reads.is_empty() {
            return Ok(());
        }
        let requests = progress
            .pending_reads
            .iter()
            .map(|pending| {
                let AdmittedToolExecution::ReadOnly { invocation, .. } = pending.execution.as_ref()
                else {
                    return Err(AgentError::new(
                        AgentErrorKind::Internal,
                        "mutating tool entered read preparation",
                    ));
                };
                let binding = canonical_tool_operation_binding(pending.index, invocation)?;
                let input = serde_json::to_vec(&(binding, &pending.call)).map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "tool operation input could not be captured",
                    )
                })?;
                Ok((
                    DurableOperationKind::Effect {
                        turn_id: batch.command.turn_id,
                        attempt_id: batch.attempt_id,
                        call_id: pending.call.call_id(),
                        source_index: pending.source_index,
                    },
                    binding,
                    input,
                ))
            })
            .collect::<Result<Vec<_>, AgentError>>()?;
        let operations = self
            .prepare_effect_operations(batch.command.turn_id, requests)
            .await?;
        for (pending, operation_id) in progress.pending_reads.drain(..).zip(operations) {
            progress.read_only.push(AdmittedToolCall {
                operation_id,
                index: pending.index,
                result_entry_id: batch.result_entry_ids[pending.index],
                call: pending.call,
                audit_identity: pending.audit_identity,
                execution: *pending.execution,
            });
            progress.operations.push(operation_id);
        }
        Ok(())
    }

    /// Executes or joins one admitted call in source order.
    async fn dispatch_admitted_tool(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
        index: usize,
        source_index: u32,
        call: ToolCallBlock,
        execution: Box<AdmittedToolExecution>,
        audit_identity: ToolAuditIdentity,
    ) -> Result<(), AgentError> {
        let ToolBatchInput {
            command,
            attempt_id,
            result_entry_ids,
            ..
        } = batch;
        let kind = DurableOperationKind::Effect {
            turn_id: command.turn_id,
            attempt_id,
            call_id: call.call_id(),
            source_index,
        };
        match *execution {
            execution @ AdmittedToolExecution::ReadOnly { .. } => {
                Box::pin(self.flush_mutating_group(batch, progress)).await?;
                progress.pending_reads.push(PendingReadOnly {
                    index,
                    source_index,
                    call,
                    audit_identity,
                    execution: Box::new(execution),
                });
            }
            AdmittedToolExecution::Mutating {
                invocation,
                projection_receipt,
                authorized,
                intent,
            } => {
                self.prepare_pending_reads(batch, progress).await?;
                if !self.tools.environment().is_remote()
                    && let Some(ToolConcurrency::ResourceExclusive(keys)) = self
                        .tools
                        .dispatch_concurrency(&invocation)
                        .map_err(|error| AgentError::from_tool(&error))?
                    && (1..=16).contains(&keys.len())
                {
                    if progress.pending_mutations.first().is_some_and(|pending| {
                        std::mem::discriminant(pending.invocation.identity().owner())
                            != std::mem::discriminant(invocation.identity().owner())
                    }) || keys.iter().any(|key| {
                        progress.mutation_keys.iter().any(|pending| {
                            crate::tool_runtime::resource_keys_conflict(key, pending)
                        })
                    }) {
                        Box::pin(self.flush_mutating_group(batch, progress)).await?;
                    }
                    progress.mutation_keys.extend(keys);
                    progress.pending_mutations.push(PendingMutation {
                        index,
                        source_index,
                        call,
                        audit_identity,
                        invocation,
                        projection_receipt,
                        authorized,
                        intent,
                    });
                    return Ok(());
                }
                Box::pin(self.flush_mutating_group(batch, progress)).await?;
                if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
                    return self
                        .settle_superseded_tool(batch, progress, index, source_index, &call)
                        .await;
                }
                self.certify_mutating_effect_recovery()?;
                let recoverable_input = serde_json::to_vec(&DurableEffectIntentEnvelope {
                    intent_digest: intent.digest(),
                    call: call.clone(),
                    intent: effect_intent_bytes(&intent)?,
                })
                .map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "mutating effect intent could not be captured",
                    )
                })?;
                let operation_id = self
                    .prepare_operation(
                        command.turn_id,
                        kind,
                        intent.digest(),
                        Some(recoverable_input),
                        None,
                    )
                    .await?;
                let claimed = self
                    .claim_mutating_effect(command.turn_id, operation_id, *intent, *authorized)
                    .await?;
                let result_entry_id = result_entry_ids[index];
                let execution = Box::pin(self.execute_mutating_effect(
                    command,
                    attempt_id,
                    operation_id,
                    *invocation,
                    projection_receipt,
                    claimed,
                    &call,
                    &audit_identity,
                    result_entry_id,
                ))
                .await?;
                progress.dispatched = progress
                    .dispatched
                    .saturating_add(usize::from(execution.dispatched));
                progress.items[index] = Some(execution.item);
                progress.operations.push(operation_id);
            }
        }
        Ok(())
    }

    async fn settle_superseded_tool(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
        index: usize,
        source_index: u32,
        call: &ToolCallBlock,
    ) -> Result<(), AgentError> {
        let entry = batch.result_entry_ids[index];
        let result = self.superseded_tool_execution(call)?;
        let id = self
            .prepare_rejected_tool_operation(
                batch.command.turn_id,
                batch.attempt_id,
                source_index,
                call,
                entry,
                &result,
            )
            .await?;
        progress.operations.push(id);
        progress.items[index] = Some(
            canonicalize_observed_tool_execution(entry, result, &mut self.observation_budget)?.0,
        );
        Ok(())
    }

    async fn flush_mutating_group(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
    ) -> Result<(), AgentError> {
        if progress.pending_mutations.is_empty() {
            return Ok(());
        }
        let command = batch.command;
        let attempt_id = batch.attempt_id;
        progress.mutation_keys.clear();
        let mutations = std::mem::take(&mut progress.pending_mutations);
        if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
            for pending in mutations {
                self.settle_superseded_tool(
                    batch,
                    progress,
                    pending.index,
                    pending.source_index,
                    &pending.call,
                )
                .await?;
            }
            return Ok(());
        }
        self.certify_mutating_effect_recovery()?;
        let requests = mutations
            .iter()
            .map(|pending| {
                let recoverable_input = serde_json::to_vec(&DurableEffectIntentEnvelope {
                    intent_digest: pending.intent.digest(),
                    call: pending.call.clone(),
                    intent: effect_intent_bytes(&pending.intent)?,
                })
                .map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "mutating effect intent could not be captured",
                    )
                })?;
                Ok((
                    DurableOperationKind::Effect {
                        turn_id: command.turn_id,
                        attempt_id,
                        call_id: pending.call.call_id(),
                        source_index: pending.source_index,
                    },
                    pending.intent.digest(),
                    recoverable_input,
                ))
            })
            .collect::<Result<Vec<_>, AgentError>>()?;
        let operations = self
            .prepare_effect_operations(command.turn_id, requests)
            .await?;
        // Publish the whole first fence before minting any capability. The
        // executors still wait for the separate group dispatch fence.
        let claims = self
            .persist_effect_claims(
                command.turn_id,
                operations
                    .iter()
                    .copied()
                    .zip(mutations.iter().map(|pending| pending.intent.as_ref())),
            )
            .await?;
        let executions = FuturesUnordered::<IndexedToolFuture>::new();
        let mut dispatch = Vec::with_capacity(operations.len());
        for ((pending, operation_id), claim) in mutations.into_iter().zip(operations).zip(claims) {
            let entry = batch.result_entry_ids[pending.index];
            let claimed = self.mint_claimed_effect(*pending.authorized, *pending.intent, claim)?;
            progress.operations.push(operation_id);
            dispatch.push((operation_id, DurableOperationState::Dispatched));
            executions.push(self.indexed_tool_future(
                command,
                attempt_id,
                operation_id,
                pending.index,
                pending.call,
                entry,
                pending.audit_identity,
                *pending.invocation,
                pending.projection_receipt,
                IndexedToolAuthority::Claimed(Box::new(claimed)),
            ));
        }
        self.transition_operations(command.turn_id, dispatch)
            .await?;
        let dispatched = Box::pin(self.drain_tool_group(
            command,
            attempt_id,
            executions,
            &mut progress.items,
            true,
        ))
        .await?;
        progress.dispatched = progress.dispatched.saturating_add(dispatched);
        Ok(())
    }

    /// Pauses one call at its effect decision, then executes or rejects it.
    async fn dispatch_decision_required_tool(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
        index: usize,
        call: ToolCallBlock,
        invocation: Box<ToolInvocation>,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        pending: Box<PendingEffectDecision>,
        audit_identity: ToolAuditIdentity,
    ) -> Result<(), AgentError> {
        let ToolBatchInput {
            command,
            attempt_id,
            calls,
            result_entry_ids,
            tool_calls,
            provider_operation,
            provider_plan,
            provider_response,
            ..
        } = batch;
        if !progress.read_only.is_empty() {
            progress.dispatched = progress.dispatched.saturating_add(
                Box::pin(self.execute_read_only_group(
                    command,
                    attempt_id,
                    std::mem::take(&mut progress.read_only),
                    &mut progress.items,
                ))
                .await?,
            );
        }
        let continuation = ToolBatchContinuation {
            tool_calls: tool_calls.saturating_add(progress.dispatched),
            provider_operation,
            provider_plan,
            provider_response,
            calls,
            result_entry_ids,
            items: &progress.items,
            operations: &progress.operations,
            source_index: index,
        };
        let authorization = Box::pin(self.await_effect_decision(
            command,
            attempt_id,
            &call,
            *pending,
            &continuation,
        ))
        .await?;
        Box::pin(self.settle_effect_decision(
            batch,
            progress,
            index,
            call,
            *invocation,
            projection_receipt,
            authorization,
            audit_identity,
        ))
        .await
    }

    /// Settles one call's answered effect decision into `progress`: a
    /// rejection, a superseded approval after a steer, or the authorized
    /// call, run now when it mutates and with the next read group otherwise.
    pub(in crate::runtime::driver) async fn settle_effect_decision(
        &mut self,
        batch: ToolBatchInput<'_>,
        progress: &mut ToolBatchProgress,
        index: usize,
        call: ToolCallBlock,
        invocation: ToolInvocation,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        authorization: AuthorizationOutcome,
        audit_identity: ToolAuditIdentity,
    ) -> Result<(), AgentError> {
        let ToolBatchInput {
            command,
            attempt_id,
            result_entry_ids,
            ..
        } = batch;
        let source_index = u32::try_from(index).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "tool source index exceeded the durable manifest bound",
            )
        })?;
        let authorization = if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer
            && matches!(authorization, AuthorizationOutcome::Authorized(_))
        {
            AuthorizationOutcome::Rejected(self.superseded_tool_execution(&call)?.result)
        } else {
            authorization
        };
        match authorization {
            AuthorizationOutcome::Rejected(result) => {
                let execution = ToolExecutionResult::new(result, false);
                let operation_id = self
                    .prepare_rejected_tool_operation(
                        command.turn_id,
                        attempt_id,
                        source_index,
                        &call,
                        result_entry_ids[index],
                        &execution,
                    )
                    .await?;
                let (item, clip) = canonicalize_observed_tool_execution(
                    result_entry_ids[index],
                    execution,
                    &mut self.observation_budget,
                )?;

                publish_observation_clip(
                    &command.shared,
                    command.turn_id,
                    attempt_id,
                    call.call_id(),
                    call.exposed_name(),
                    clip,
                );

                progress.items[index] = Some(item);
                progress.operations.push(operation_id);
            }
            AuthorizationOutcome::Authorized(authorized) => {
                let _ = command.shared.events.publish(
                    EventContext::call(command.turn_id, attempt_id, call.call_id()),
                    AgentEventKind::ToolAuthorized {
                        identity: audit_identity.clone(),
                        lineage: ToolCallerLineageView::from_lineage(
                            call.correlation().caller_lineage(),
                        ),
                    },
                );
                let execution =
                    self.admitted_tool_execution(invocation, projection_receipt, *authorized)?;
                let kind = DurableOperationKind::Effect {
                    turn_id: command.turn_id,
                    attempt_id,
                    call_id: call.call_id(),
                    source_index,
                };
                match execution {
                    AdmittedToolExecution::ReadOnly {
                        invocation,
                        projection_receipt,
                        authorized,
                        effect,
                    } => {
                        let effect_binding = canonical_tool_operation_binding(index, &invocation)?;
                        let input = serde_json::to_vec(&(effect_binding, &call)).map_err(|_| {
                            AgentError::new(
                                AgentErrorKind::Internal,
                                "tool operation input could not be captured",
                            )
                        })?;
                        let operation_id = self
                            .prepare_operation(
                                command.turn_id,
                                kind,
                                effect_binding,
                                Some(input),
                                None,
                            )
                            .await?;
                        progress.read_only.push(AdmittedToolCall {
                            operation_id,
                            index,
                            call,
                            result_entry_id: result_entry_ids[index],
                            audit_identity,
                            execution: AdmittedToolExecution::ReadOnly {
                                invocation,
                                projection_receipt,
                                authorized,
                                effect,
                            },
                        });
                        progress.operations.push(operation_id);
                    }
                    AdmittedToolExecution::Mutating {
                        invocation,
                        projection_receipt,
                        authorized,
                        intent,
                    } => {
                        self.certify_mutating_effect_recovery()?;
                        let input = serde_json::to_vec(&DurableEffectIntentEnvelope {
                            intent_digest: intent.digest(),
                            call: call.clone(),
                            intent: effect_intent_bytes(&intent)?,
                        })
                        .map_err(|_| {
                            AgentError::new(
                                AgentErrorKind::Internal,
                                "mutating effect intent could not be captured",
                            )
                        })?;
                        let operation_id = self
                            .prepare_operation(
                                command.turn_id,
                                kind,
                                intent.digest(),
                                Some(input),
                                None,
                            )
                            .await?;
                        let claimed = self
                            .claim_mutating_effect(
                                command.turn_id,
                                operation_id,
                                *intent,
                                *authorized,
                            )
                            .await?;
                        let execution = Box::pin(self.execute_mutating_effect(
                            command,
                            attempt_id,
                            operation_id,
                            *invocation,
                            projection_receipt,
                            claimed,
                            &call,
                            &audit_identity,
                            result_entry_ids[index],
                        ))
                        .await?;
                        progress.dispatched = progress
                            .dispatched
                            .saturating_add(usize::from(execution.dispatched));
                        progress.items[index] = Some(execution.item);
                        progress.operations.push(operation_id);
                    }
                }
            }
            AuthorizationOutcome::Pending(_) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "resolved decision remained pending",
                ));
            }
        }
        Ok(())
    }

    pub(super) async fn prepare_rejected_tool_operation(
        &mut self,
        turn_id: TurnId,
        attempt_id: AttemptId,
        source_index: u32,
        call: &ToolCallBlock,
        result_entry_id: EntryId,
        execution: &ToolExecutionResult,
    ) -> Result<OperationId, AgentError> {
        let binding = tool_operation_binding(
            turn_id,
            attempt_id,
            usize::try_from(source_index).map_err(|_| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "tool source index could not be reconstructed",
                )
            })?,
            call,
        )?;
        let request: super::DurableUndispatchedToolRequest = (
            "proven-not-dispatched-tool-v1".to_owned(),
            binding,
            call.clone(),
            result_entry_id,
            execution.clone(),
        );
        let input = serde_json::to_vec(&request).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "rejected tool outcome could not be captured",
            )
        })?;
        let operation_id = self
            .prepare_operation(
                turn_id,
                DurableOperationKind::Effect {
                    turn_id,
                    attempt_id,
                    call_id: call.call_id(),
                    source_index,
                },
                binding,
                Some(input),
                None,
            )
            .await?;
        self.transition_operation(
            turn_id,
            operation_id,
            tool_operation_terminal_state(&Ok(execution.clone()), false, result_entry_id)?,
        )
        .await?;
        Ok(operation_id)
    }

    /// Records the canonical name of every runtime-owned call in a provider
    /// response as it lands, before anything records or classifies it, and
    /// stamps the frozen registry's owner of that name onto the call. This is
    /// the one point a provider-emitted call becomes canonical; its results
    /// take the same owner from the invoked registration or from the call.
    pub(super) fn land_tool_calls(
        &self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        response: ModelResponse,
    ) -> ModelResponse {
        response.with_canonical_tool_calls(|call| {
            let name = self.canonical_tool_name(command, attempt_id, &self.tool_presentation, call);
            let server = match self.tools.owner(&name) {
                Some(ToolOwnerClass::Mcp(server)) => Some(server.canonical().clone()),
                Some(ToolOwnerClass::PlakLocal) | None => None,
            };
            (name, server)
        })
    }

    /// Resolves one call's canonical name through `presentation`, preparing it
    /// with the request admission builds when its exposure needs arguments.
    pub(super) fn canonical_tool_name(
        &self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        presentation: &ToolPresentation,
        call: &ToolCallBlock,
    ) -> ToolName {
        presentation.canonical_name(call, |presentation| {
            let arguments = presentation.registry_arguments(call)?;
            presentation.prepare(
                ToolInvocationRequest::new(
                    self.run_id,
                    command.turn_id,
                    attempt_id,
                    call.call_id(),
                    call.exposed_name().clone(),
                    call.correlation().clone(),
                    Arc::<str>::from(arguments),
                ),
                self.tools.environment(),
            )
        })
    }

    pub(super) async fn admit_tool(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        call: &ToolCallBlock,
    ) -> Result<ToolAdmission, AgentError> {
        if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
            return Ok(ToolAdmission::RejectedAfterValidation {
                execution: self.superseded_tool_execution(call)?,
            });
        }
        self.admit_tool_with_presentation(
            command,
            attempt_id,
            call,
            AdmissionPresentation {
                presentation: self.tool_presentation.clone(),
                want_value: false,
            },
        )
        .await
    }

    /// Admits one call, publishing its authorization with caller lineage.
    pub(super) async fn admit_tool_with_presentation(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        call: &ToolCallBlock,
        AdmissionPresentation {
            presentation,
            want_value,
        }: AdmissionPresentation,
    ) -> Result<ToolAdmission, AgentError> {
        let prepared = match presentation.registry_arguments(call).and_then(|arguments| {
            let request = ToolInvocationRequest::new(
                self.run_id,
                command.turn_id,
                attempt_id,
                call.call_id(),
                call.exposed_name().clone(),
                call.correlation().clone(),
                Arc::<str>::from(arguments),
            );
            presentation.prepare(request, self.tools.environment())
        }) {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(ToolAdmission::RejectedBeforeValidation {
                    execution: ToolExecutionResult::new(
                        normalized_tool_failure(call, &error)?,
                        false,
                    ),
                    attempt: ToolCallAttemptIdentity::new(
                        call.exposed_name().clone(),
                        Some(presentation.digest()),
                    ),
                    reason: error.kind(),
                    detail: error.to_string(),
                });
            }
        };
        let PreparedToolInvocation {
            invocation,
            projection_receipt,
        } = prepared;
        // Telemetry measures a few canonical capabilities from their typed
        // values; the value never reaches a consumer that did not ask for it.
        let measured = self.telemetry.is_enabled()
            && crate::telemetry::measures_capability(invocation.identity().name().as_str());
        let invocation = invocation.with_want_value(want_value || measured);
        let audit_identity = ToolAuditIdentity::from_invocation(&invocation);
        let authorization =
            Box::pin(self.authorize_tool(command, call, invocation.clone())).await?;
        let authorized = match authorization {
            AuthorizationOutcome::Authorized(authorized) => authorized,
            AuthorizationOutcome::Pending(pending) => {
                return Ok(ToolAdmission::DecisionRequired {
                    invocation: Box::new(invocation),
                    projection_receipt,
                    pending,
                    audit_identity,
                });
            }
            AuthorizationOutcome::Rejected(result) => {
                return Ok(ToolAdmission::RejectedAfterValidation {
                    execution: ToolExecutionResult::new(result, false),
                });
            }
        };
        if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
            return Ok(ToolAdmission::RejectedAfterValidation {
                execution: self.superseded_tool_execution(call)?,
            });
        }
        let _ = command.shared.events.publish(
            EventContext::call(command.turn_id, attempt_id, call.call_id()),
            AgentEventKind::ToolAuthorized {
                identity: audit_identity.clone(),
                lineage: ToolCallerLineageView::from_lineage(call.correlation().caller_lineage()),
            },
        );
        let execution =
            self.admitted_tool_execution(invocation, projection_receipt, *authorized)?;
        Ok(ToolAdmission::Admitted {
            execution: Box::new(execution),
            audit_identity,
        })
    }

    pub(super) fn admitted_tool_execution(
        &self,
        invocation: ToolInvocation,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        authorized: AuthorizedToolInvocation,
    ) -> Result<AdmittedToolExecution, AgentError> {
        let effect = self
            .tools
            .definitions()
            .iter()
            .find(|definition| definition.name() == invocation.identity().name())
            .map(plakous_model::ToolDefinition::effect)
            .ok_or_else(|| {
                let message = if self.tools.definitions().is_empty() {
                    "authorized tool registry is empty"
                } else {
                    "authorized tool identity is absent from the registry"
                };
                AgentError::new(AgentErrorKind::Internal, message)
            })?;
        Ok(match effect {
            ToolEffect::ReadOnly => AdmittedToolExecution::ReadOnly {
                invocation: Box::new(invocation),
                projection_receipt,
                authorized: Box::new(authorized),
                effect,
            },
            ToolEffect::Mutating => {
                let intent = self
                    .tools
                    .effect_dispatch_intent(&authorized)
                    .map_err(|error| AgentError::from_tool(&error))?;
                AdmittedToolExecution::Mutating {
                    invocation: Box::new(invocation),
                    projection_receipt,
                    authorized: Box::new(authorized),
                    intent: Box::new(intent),
                }
            }
            _ => {
                return Err(AgentError::new(
                    AgentErrorKind::InvalidInput,
                    "authorized tool uses an unsupported effect class",
                ));
            }
        })
    }

    pub(super) async fn execute_read_only_group(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        calls: Vec<AdmittedToolCall>,
        items: &mut [Option<ConversationItem>],
    ) -> Result<usize, AgentError> {
        let executions = FuturesUnordered::<IndexedToolFuture>::new();
        if *self.tool_preempt.borrow() == plakous_tools::ToolPreempt::Steer {
            for call in calls {
                let execution = self.superseded_tool_execution(&call.call)?;
                let terminal = tool_operation_terminal_state(
                    &Ok(execution.clone()),
                    false,
                    call.result_entry_id,
                )?;
                self.transition_operation(command.turn_id, call.operation_id, terminal)
                    .await?;
                let (item, _) = canonicalize_observed_tool_execution(
                    call.result_entry_id,
                    execution,
                    &mut self.observation_budget,
                )?;
                items[call.index] = Some(item);
            }
            return Ok(0);
        }
        // One commit dispatches the whole group, so an ordinary refusal leaves
        // every call `Prepared` rather than some dispatched and never run.
        self.transition_operations(
            command.turn_id,
            calls
                .iter()
                .map(|call| (call.operation_id, DurableOperationState::Dispatched))
                .collect(),
        )
        .await?;
        for call in calls {
            let AdmittedToolExecution::ReadOnly {
                invocation,
                projection_receipt,
                authorized,
                effect: _,
            } = call.execution
            else {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "mutating tool entered the read-only execution group",
                ));
            };
            executions.push(self.indexed_tool_future(
                command,
                attempt_id,
                call.operation_id,
                call.index,
                call.call,
                call.result_entry_id,
                call.audit_identity,
                *invocation,
                projection_receipt,
                IndexedToolAuthority::ReadOnly(authorized),
            ));
        }
        self.drain_tool_group(command, attempt_id, executions, items, false)
            .await
    }

    fn indexed_tool_future(
        &self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        operation_id: OperationId,
        index: usize,
        call: ToolCallBlock,
        result_entry_id: EntryId,
        audit_identity: ToolAuditIdentity,
        invocation: ToolInvocation,
        projection_receipt: Option<ToolProjectionReceiptV2>,
        authorization: IndexedToolAuthority,
    ) -> IndexedToolFuture {
        let lineage = ToolCallerLineageView::from_lineage(call.correlation().caller_lineage());
        let telemetry_context = self
            .telemetry_context
            .with_turn(command.turn_id)
            .with_attempt(attempt_id)
            .with_call(call.call_id());
        let (preempt, preempt_guard) = self.preempt_for_dispatch();
        Box::pin(execute_indexed_tool(IndexedToolRequest {
            authority: self.start_authority(),
            operation_id,
            tools: self.tools.clone(),
            tool_presentation: self.tool_presentation.clone(),
            invocation,
            projection_receipt,
            authorization,
            audit_identity,
            lineage,
            index,
            call,
            result_entry_id,
            cancellation: command.cancellation.clone(),
            shutdown: self.shutdown.clone(),
            preempt,
            preempt_guard,
            clock: Arc::clone(&self.clock),
            progress_capacity: self.config.tool_progress_capacity,
            events: command.shared.events.clone(),
            turn_id: command.turn_id,
            attempt_id,
            telemetry: Arc::clone(&self.telemetry),
            telemetry_context,
            turn_shared: Arc::clone(&command.shared),
            dispatch_witness: Arc::new(AtomicBool::new(false)),
            process_session_update: Arc::new(Mutex::new(None)),
            access_salt: self.access_salt,
        }))
    }

    async fn drain_tool_group(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        mut executions: FuturesUnordered<IndexedToolFuture>,
        items: &mut [Option<ConversationItem>],
        mutating: bool,
    ) -> Result<usize, AgentError> {
        let mut controls_open = true;
        let mut boundary_error = None;
        let mut completed = (0..items.len()).map(|_| None).collect::<Vec<_>>();
        let mut dispatched = 0_usize;

        let mut job_changes = self.job_sessions.job_terminal_changes();
        job_changes.mark_changed();
        while !executions.is_empty() {
            tokio::select! {
                biased;
                () = command.cancellation.cancelled(), if boundary_error.is_none() => {
                    command.cancellation.cancel();
                    boundary_error = Some(cancelled_error());
                }
                () = self.shutdown.cancelled(), if !mutating && boundary_error.is_none() => {
                    command.cancellation.cancel();
                    boundary_error = Some(cancelled_error());
                }
                control = self.control_receiver.recv(), if controls_open => {
                    if let Some(control) = control {
                        Box::pin(self.handle_control(Some(command), control)).await;
                    } else {
                        controls_open = false;
                        command.cancellation.cancel();
                        if boundary_error.is_none() {
                            boundary_error = Some(cancelled_error());
                        }
                    }
                }
                execution = executions.next() => {
                    let Some(execution) = execution else {
                        continue;
                    };
                    if execution.dispatched {
                        dispatched = dispatched.saturating_add(1);
                    }
                    if !mutating && execution.result.is_ok() {
                        let _ = command.shared.events.publish(
                            EventContext::call(
                                command.turn_id,
                                attempt_id,
                                execution.call.call_id(),
                            ),
                            AgentEventKind::ToolCompleted {
                                identity: execution.audit_identity.clone(),
                                lineage: execution.lineage.clone(),
                                observation: execution
                                    .result
                                    .as_ref()
                                    .ok()
                                    .map(|result| {
                                        tool_result_observation_with_subject(
                                            &result.result,
                                            result.presentation_subject.as_deref(),
                                        )
                                    }),
                            },
                        );
                    }
                    let index = execution.index;
                    completed[index] = Some(execution);
                }
                _ = job_changes.changed() => self.preempt_for_job_terminals(),
            }
        }
        if boundary_error.is_none()
            && (command.cancellation.is_cancelled() || self.shutdown.is_cancelled())
        {
            command.cancellation.cancel();
            boundary_error = Some(cancelled_error());
        }
        let completed = completed.into_iter().flatten().collect::<Vec<_>>();
        if !mutating {
            for execution in &completed {
                if let Some(update) = execution.process_session_update.clone() {
                    self.apply_process_session_update(command.turn_id, update)
                        .await?;
                }
            }
        }
        let transitions = completed
            .iter()
            .map(|execution| {
                if execution.uncertainty.is_some() {
                    let evidence =
                        crate::runtime::operation_record::completed_tool_outcome_component(
                            &execution.result,
                            execution.result_entry_id,
                        )?;
                    return Ok((
                        execution.operation_id,
                        DurableOperationState::OutcomeUnknown(evidence),
                    ));
                }
                tool_operation_terminal_state(
                    &execution.result,
                    execution.dispatched,
                    execution.result_entry_id,
                )
                .map(|state| (execution.operation_id, state))
            })
            .collect::<Result<Vec<_>, _>>()?;
        self.transition_operations(command.turn_id, transitions)
            .await?;
        let mut indexed_errors = (0..items.len()).map(|_| None).collect::<Vec<_>>();
        let mut uncertainty = None;
        for execution in completed {
            let index = execution.index;
            if mutating && let Some(update) = execution.process_session_update {
                self.apply_process_session_update(command.turn_id, update)
                    .await?;
            }
            if let Some(error) = execution.uncertainty {
                uncertainty.get_or_insert(error);
                continue;
            }
            match execution.result {
                Err(error) => indexed_errors[index] = Some(error),
                Ok(result) => {
                    let observation = mutating.then(|| {
                        tool_result_observation_with_subject(
                            &result.result,
                            result.presentation_subject.as_deref(),
                        )
                    });
                    match canonicalize_observed_tool_execution(
                        execution.result_entry_id,
                        result,
                        &mut self.observation_budget,
                    ) {
                        Ok((item, clip)) => {
                            publish_observation_clip(
                                &command.shared,
                                command.turn_id,
                                attempt_id,
                                execution.call.call_id(),
                                execution.call.exposed_name(),
                                clip,
                            );
                            if let Some(observation) = observation {
                                let _ = command.shared.events.publish(
                                    EventContext::call(
                                        command.turn_id,
                                        attempt_id,
                                        execution.call.call_id(),
                                    ),
                                    AgentEventKind::ToolCompleted {
                                        identity: execution.audit_identity,
                                        lineage: execution.lineage,
                                        observation: Some(observation),
                                    },
                                );
                            }
                            items[index] = Some(item);
                        }
                        Err(error) => indexed_errors[index] = Some(error),
                    }
                }
            }
        }
        let error = uncertainty
            .or_else(|| indexed_errors.into_iter().flatten().next())
            .or(boundary_error);
        if error.is_some() {
            command.cancellation.cancel();
        }
        error.map_or(Ok(dispatched), Err)
    }
}

impl Driver {
    pub(super) fn superseded_tool_execution(
        &self,
        call: &ToolCallBlock,
    ) -> Result<ToolExecutionResult, AgentError> {
        let context = self
            .active_root
            .as_ref()
            .map_or(self.telemetry_context, |root| {
                self.telemetry_context.with_turn(root.turn_id)
            })
            .with_call(call.call_id());
        self.emit_telemetry(
            context,
            &crate::TelemetryObservationKind::JobPreempted {
                kind: crate::JobPreemption::Superseded,
            },
        );
        superseded_tool_execution(call)
    }
}
pub(super) fn superseded_tool_execution(
    call: &ToolCallBlock,
) -> Result<ToolExecutionResult, AgentError> {
    let internal = || {
        AgentError::new(
            AgentErrorKind::Internal,
            "superseded result could not be constructed",
        )
    };
    let text = TextBlock::new("not run: superseded by your message".to_owned(), None)
        .map_err(|_| internal())?;
    let result = ToolResultBlock::new(
        call.call_id(),
        call.owner().clone(),
        ToolResultKind::Failure,
        vec![ToolResultPart::Text(text)],
        call.correlation().clone(),
    )
    .map_err(|_| internal())?;
    Ok(ToolExecutionResult::new(result, false))
}

/// Batch-level inputs shared by every source-ordered call in one tool batch.
#[derive(Clone, Copy)]
pub(in crate::runtime::driver) struct ToolBatchInput<'a> {
    pub(in crate::runtime::driver) command: &'a PromptCommand,
    pub(in crate::runtime::driver) attempt_id: AttemptId,
    pub(in crate::runtime::driver) calls: &'a [ToolCallBlock],
    pub(in crate::runtime::driver) result_entry_ids: &'a [EntryId],
    /// Tool calls the turn dispatched before this batch.
    pub(in crate::runtime::driver) tool_calls: usize,
    pub(in crate::runtime::driver) provider_operation: OperationId,
    pub(in crate::runtime::driver) provider_plan: &'a ValidatedRequestPlan,
    pub(in crate::runtime::driver) provider_response: &'a ModelResponse,
}

/// Source-ordered results, the pending read-only group and dispatch counts.
pub(in crate::runtime::driver) struct ToolBatchProgress {
    items: Vec<Option<ConversationItem>>,
    pending_reads: Vec<PendingReadOnly>,
    read_only: Vec<AdmittedToolCall>,
    pending_mutations: Vec<PendingMutation>,
    mutation_keys: BTreeSet<ToolResourceKey>,
    dispatched: usize,
    operations: Vec<OperationId>,
}

impl ToolBatchProgress {
    /// Progress whose settled calls hold their results in `items`, with
    /// their operations and the calls already dispatched in this batch.
    pub(in crate::runtime::driver) fn settled(
        items: Vec<Option<ConversationItem>>,
        operations: Vec<OperationId>,
        dispatched: usize,
    ) -> Self {
        Self {
            items,
            pending_reads: Vec::new(),
            read_only: Vec::new(),
            pending_mutations: Vec::new(),
            mutation_keys: BTreeSet::new(),
            dispatched,
            operations,
        }
    }
}

struct PendingMutation {
    index: usize,
    source_index: u32,
    call: ToolCallBlock,
    audit_identity: ToolAuditIdentity,
    invocation: Box<ToolInvocation>,
    projection_receipt: Option<ToolProjectionReceiptV2>,
    authorized: Box<AuthorizedToolInvocation>,
    intent: Box<EffectDispatchIntent>,
}

struct PendingReadOnly {
    index: usize,
    source_index: u32,
    call: ToolCallBlock,
    audit_identity: ToolAuditIdentity,
    execution: Box<AdmittedToolExecution>,
}
