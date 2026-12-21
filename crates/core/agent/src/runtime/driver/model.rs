//! Model request preparation, final admission and controlled polling.

use crate::runtime::admission::validate_configuration_runtime_authority;
use crate::runtime::compaction::request::compact_runtime_endpoint_error;
use crate::runtime::continuation::previous_response;
use crate::runtime::driver::model_cleanup::{
    ModelCleanupOutcome, agent_model_timeout, join_cancelled_model_start,
    join_cancelled_model_stream,
};
use crate::runtime::driver::{Driver, ModelOperationResult, ModelStartAdmission, RoundRequest};
use crate::runtime::observation::budget::observation_bytes_for_sent_status;
use crate::runtime::observation::model_event_stamps_ttft;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::{AttemptPhase, AttemptRequest, Phase, Relay};
use crate::runtime::request_slots::RequestSlot;
use crate::runtime::terminal::{agent_terminal_status, cancelled_error};
use crate::runtime::{OperationId, PromptCommand};
use crate::{
    AgentError, AgentErrorKind, AgentEventKind, AgentSessionEndpointError, DurableOperationKind,
    EventContext, TelemetryContext, TelemetryObservationKind, TelemetryTerminalStatus,
};
use futures_util::StreamExt;
use plakous_model::{
    AttemptId, CompiledProviderConfiguration, ContextStatus, ContextStatusKind, ConversationView,
    ModelCacheAffinity, ModelCallContext, ModelError, ModelErrorKind, ModelErrorPhase, ModelEvent,
    ModelOperationRoot, ModelPreparationContext, ModelRequest, ModelResponse, PreparedCallRecord,
    PreparedModelCall, ProviderState, RequestMetadata, ResolvedModelDescriptor,
    RuntimeModelAuthority, StableRequestPrefix, Timestamp, ToolChoice, Usage, ValidatedRequestPlan,
};
use plakous_model::{ModelDispatchFence, ModelDispatchRetry, ModelJournalLocator};
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

/// An admission fixes both the closed prefix and this turn's position. Keep
/// the proof only while publications extend the same history allocation.
pub(super) struct TurnHistory {
    tip: plakous_model::CanonicalHistory,
    prefix: Option<plakous_model::ConversationPrefixIdentity>,
    position: Option<plakous_model::TurnPosition>,
}

impl TurnHistory {
    pub(super) fn admitted(history: &plakous_model::CanonicalHistory) -> Self {
        let closed = history.without_last_segment();
        let count = closed.item_count();
        let prefix = (count > 0)
            .then(|| {
                ConversationView::from_shared(closed, plakous_model::WorkingProjection::default())
                    .semantic_prefix_identity(count)
                    .ok()
            })
            .flatten();
        Self {
            tip: history.clone(),
            prefix,
            position: super::turn_position::turn_position(history),
        }
    }

    fn covers(&self, history: &plakous_model::CanonicalHistory) -> bool {
        history.shares_storage_with(&self.tip)
            || history.append_delta_since(&self.tip).is_some_and(|delta| {
                delta.iter().all(|segment| {
                    !matches!(
                        segment.kind(),
                        plakous_model::HistorySegmentKind::RecentIntent
                            | plakous_model::HistorySegmentKind::Compaction
                    )
                })
            })
    }

    pub(super) fn advance(&mut self, history: &plakous_model::CanonicalHistory) -> bool {
        if !self.covers(history) {
            return false;
        }
        self.tip = history.clone();
        true
    }
}

impl Driver {
    fn request_conversation(&self) -> ConversationView {
        self.conversation()
    }

    pub(super) fn with_completed_history_prefix(
        &self,
        plan: &ValidatedRequestPlan,
        mut context: ModelPreparationContext,
    ) -> ModelPreparationContext {
        let manifest = self.authority.checkpoint();
        let input = plan.request().input();
        let prefix = if let Some(saved) = &self.turn_history
            && input.working().segments().is_empty()
            && (input.shares_history_with(&saved.tip) || saved.covers(input.history()))
        {
            saved.prefix
        } else {
            completed_history_prefix(manifest.canonical().history(), manifest.lifecycle(), input)
        };
        if let Some(prefix) = prefix {
            context = context.with_completed_history_prefix(prefix);
        }
        context
    }

    pub(super) fn with_previous_response_metadata(
        &self,
        plan: &ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> ModelPreparationContext {
        let context = self
            .with_completed_history_prefix(plan, context)
            .with_request_anchor(self.request_anchor.clone());
        let manifest = self.authority.checkpoint();
        let context =
            context.with_turn_position(self.history_position(manifest.canonical().history()));
        let Some((metadata, response_id)) =
            previous_response(manifest.ledger(), plan, context.authority())
        else {
            return context;
        };
        context
            .with_previous_response_metadata(metadata)
            .with_previous_response_id(response_id)
    }

    pub(super) fn history_position(
        &self,
        history: &plakous_model::CanonicalHistory,
    ) -> Option<plakous_model::TurnPosition> {
        match &self.turn_history {
            Some(saved) if saved.covers(history) => saved.position,
            _ => super::turn_position::turn_position(history),
        }
    }

    pub(super) fn active_model_preparation_state(
        &self,
    ) -> (Option<ProviderState>, ModelCacheAffinity) {
        let checkpoint = self.authority.checkpoint();
        (
            checkpoint.provider_state().cloned(),
            checkpoint.canonical().context().affinity().clone(),
        )
    }

    /// Names the stable-prefix fields that differ between `request` and the
    /// round that produced `active`, when this driver saw that round.
    ///
    /// This only makes the drift observable: a Responses route keeps
    /// replaying the state when only `tool-choice` differs and drops it to
    /// prepare fresh for any other field. A producer from before this driver
    /// started (a reopened session) is unknown and reports nothing.
    fn artifact_prefix_drift(
        &self,
        active: Option<&ProviderState>,
        request: &ModelRequest,
    ) -> Option<plakous_model::StableRequestPrefixDrift> {
        let (state, producer) = self.artifact_producer_prefix.as_ref()?;
        if active? != state {
            return None;
        }
        let drift = request.stable_prefix().drift_from(producer);
        (!drift.is_empty()).then_some(drift)
    }

    pub(super) fn validate_provider_state_source(
        &self,
        plan: &ValidatedRequestPlan,
        response: &ModelResponse,
    ) -> Result<(), AgentError> {
        if response.provider_state().is_some()
            && (response.plan_digest() != plan.digest()
                || self.request_conversation().identity() != plan.request().input().identity())
        {
            return Err(AgentError::new(
                AgentErrorKind::Model,
                "provider state does not match the current request",
            ));
        }
        Ok(())
    }

    /// Prepares one turn round, optionally with tool selection withdrawn.
    ///
    /// `tools_disabled` is the operation-budget wrap-up round: the exact live
    /// prefix, tools and all, with [`ToolChoice::None`] so the model can only
    /// answer. Every wire family expresses that natively (`tool_choice: "none"`
    /// on Messages, the Responses dialect and Chat Completions), and a request
    /// that cannot carry it fails validation rather than silently keeping tools.
    pub(super) fn model_request(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        tools_disabled: bool,
    ) -> Result<ModelRequest, AgentError> {
        let prefix = if tools_disabled {
            tool_free_prefix(&self.stable_request_prefix)?
        } else {
            self.stable_request_prefix.clone()
        };
        ModelRequest::from_parts(
            prefix,
            self.request_conversation(),
            RequestMetadata::for_turn(self.run_id, command.turn_id, attempt_id, self.clock.now()),
        )
        .map_err(|error| {
            self.project_model_error(
                ModelError::new(
                    ModelErrorKind::InvalidRequest,
                    format!("canonical model request is invalid: {error}"),
                ),
                ModelErrorPhase::Preparation,
            )
        })
    }

    pub(super) async fn run_model(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        request: RoundRequest,
    ) -> ModelOperationResult {
        self.request_slot = match self
            .take_request_slot(command.cancellation.clone(), None)
            .await
        {
            Ok(slot) => slot,
            Err(error) => {
                return ModelOperationResult {
                    result: Err(error),
                    usage: None,
                    operation_id: None,
                    plan: None,
                    request_estimate_tokens: None,
                    request_wire_input: None,
                    request_context_status: None,
                    wire_output_limit: None,
                };
            }
        };
        let started = crate::executor::now();
        let parked_before = (
            self.credential_wait_elapsed,
            self.placement_wait_elapsed,
            self.dispatch_parked_elapsed,
        );
        let parking = plakous_model::ModelDispatchParking::new();
        let operation_deadline = started + self.config.model_operation_timeout;
        let context = self
            .telemetry_context
            .with_turn(command.turn_id)
            .with_attempt(attempt_id);
        self.emit_telemetry(context, &TelemetryObservationKind::ModelStarted);
        let idle_gap = self.note_provider_request();
        let mut usage = None;
        let mut output_deltas = 0;
        let mut operation_id = None;
        let mut validated_plan = None;
        let mut request_estimate_tokens = None;
        let mut request_wire_input = None;
        let mut request_context_status = None;
        let mut prepared_wire_output_limit = None;
        let mut result = Box::pin(self.run_model_operation(
            command,
            attempt_id,
            request,
            started,
            operation_deadline,
            &parking,
            &mut usage,
            &mut operation_id,
            &mut validated_plan,
            &mut request_estimate_tokens,
            &mut request_wire_input,
            &mut request_context_status,
            &mut prepared_wire_output_limit,
            &mut output_deltas,
        ))
        .await
        .map(|response| self.land_tool_calls(command, attempt_id, response));
        self.request_slot.take();
        self.dispatch_parked_elapsed = self
            .dispatch_parked_elapsed
            .saturating_add(parking.parked());
        if let Err(error) = &mut result {
            error.fill_missing_wire_output_limit(prepared_wire_output_limit);
        }
        if let Ok(response) = &result {
            usage = response.usage().or(usage);
        }
        let model_elapsed = started
            .elapsed()
            .saturating_sub(self.parked_since(parked_before));
        let served_by = result
            .as_ref()
            .ok()
            .and_then(|response| response.metadata().served_by());
        let measurement = self.model_measurement(
            request_context_status.as_deref(),
            command.shared.take_first_attempt(),
            idle_gap,
        );
        if let Some(tokens) = measurement.prepared_input_tokens {
            command.shared.record_prepared_input(tokens);
        }
        self.emit_telemetry(
            context,
            &TelemetryObservationKind::ModelFinished {
                elapsed: model_elapsed,
                status: self.observe_model_terminal(context, &result),
                usage,
                served_by,
                output_deltas,
                measurement,
            },
        );
        command.shared.record_model_telemetry(model_elapsed);
        ModelOperationResult {
            result,
            usage,
            operation_id,
            plan: validated_plan,
            request_estimate_tokens,
            request_wire_input,
            request_context_status,
            wire_output_limit: prepared_wire_output_limit,
        }
    }

    fn observe_model_terminal(
        &self,
        context: TelemetryContext,
        result: &Result<ModelResponse, AgentError>,
    ) -> TelemetryTerminalStatus {
        let status = agent_terminal_status(result, self.shutdown.is_cancelled());
        if status == TelemetryTerminalStatus::Failed
            && let Some(error) = result.as_ref().err().and_then(AgentError::model_error)
        {
            self.telemetry.observe_model_failure(context, error);
        }
        status
    }

    /// Credential, placement and dispatch parking since `before`, which no
    /// model operation's budget or active duration counts.
    fn parked_since(
        &self,
        (credential, placement, dispatch): (Duration, Duration, Duration),
    ) -> Duration {
        self.credential_wait_elapsed
            .saturating_sub(credential)
            .saturating_add(self.placement_wait_elapsed.saturating_sub(placement))
            .saturating_add(self.dispatch_parked_elapsed.saturating_sub(dispatch))
    }

    /// A placement hold releases any slot. Reacquire it and check placement
    /// again, reporting only queue time not already charged to the hold.
    pub(super) async fn resume_request_slot(
        &mut self,
        cancellation: &plakous_model::CancellationToken,
    ) -> Result<Duration, AgentError> {
        let mut queued = Duration::ZERO;
        loop {
            self.wait_for_placement(cancellation.clone()).await?;
            if self.request_slots.is_some() && self.request_slot.is_none() {
                let started = crate::executor::now();
                let held = self.placement_wait_elapsed;
                self.request_slot = self.take_request_slot(cancellation.clone(), None).await?;
                queued += started
                    .elapsed()
                    .saturating_sub(self.placement_wait_elapsed.saturating_sub(held));
            }
            if !self.placement_unavailable() {
                return Ok(queued);
            }
        }
    }

    /// Takes a slot in the host's shared request budget, if it set one,
    /// before any deadline of this request starts, once a held placement
    /// has released. A full budget publishes one `ModelRequestQueued` and
    /// waits in arrival order; cancellation and shutdown end
    /// the wait without taking a slot.
    pub(super) async fn take_request_slot(
        &mut self,
        cancellation: plakous_model::CancellationToken,
        deadline: Option<crate::executor::Instant>,
    ) -> Result<Option<RequestSlot>, AgentError> {
        if deadline.is_none() {
            self.wait_for_placement(cancellation.clone()).await?;
        }
        let Some(slots) = self.request_slots.clone() else {
            return Ok(None);
        };
        if let Some(slot) = slots.try_take() {
            return Ok(Some(slot));
        }
        let active = self.active_root.clone();
        if let Some(command) = &active {
            command.shared.events.observe(
                EventContext::turn(command.turn_id),
                AgentEventKind::ModelRequestQueued {
                    slots: slots.label().to_owned(),
                },
            );
        }
        let interruption = self.authority.reader();
        let expiry = async {
            if let Some(at) = deadline {
                crate::executor::sleep_until(at).await;
            } else {
                std::future::pending::<()>().await;
            }
        };
        tokio::pin!(expiry);
        let take = slots.take();
        tokio::pin!(take);
        loop {
            tokio::select! {
                biased;
                () = &mut expiry => return Err(self.model_timeout_error()),
                slot = &mut take => return Ok(Some(slot)),
                () = cancellation.cancelled() => return Err(cancelled_error()),
                () = self.shutdown.cancelled() => return Err(cancelled_error()),
                () = crate::executor::sleep(Duration::from_millis(100)), if active.is_none() => {
                    if interruption.cooperative_wait_interrupted() {
                        return Err(cancelled_error());
                    }
                }
                control = self.control_receiver.recv() => {
                    let Some(control) = control else {
                        return Err(cancelled_error());
                    };
                    Box::pin(self.handle_control(active.as_ref(), control)).await;
                }
            }
        }
    }

    async fn run_model_operation(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        request: RoundRequest,
        started: crate::executor::Instant,
        operation_deadline: crate::executor::Instant,
        parking: &plakous_model::ModelDispatchParking,
        observed_usage: &mut Option<Usage>,
        operation_id: &mut Option<OperationId>,
        validated_plan: &mut Option<ValidatedRequestPlan>,
        request_estimate_tokens: &mut Option<u64>,
        request_wire_input: &mut Option<plakous_model::ContextWireInput>,
        request_context_status: &mut Option<Box<ContextStatus>>,
        prepared_wire_output_limit: &mut Option<NonZeroU32>,
        output_deltas: &mut u64,
    ) -> Result<ModelResponse, AgentError> {
        let trigger_percent = self.read_compaction_trigger_percent().await;
        let wait_elapsed_before = self.credential_wait_elapsed;
        let held_before = self.placement_wait_elapsed;
        let base_deadline = operation_deadline;
        let mut operation_deadline;
        let mut slot_wait_elapsed = Duration::ZERO;
        let descriptor = self.provider_configuration.effective().descriptor().clone();
        let (plan, prepared, prepared_at) = match request {
            RoundRequest::Fresh(request) => {
                Box::pin(self.prepare_round(
                    command,
                    attempt_id,
                    &descriptor,
                    *request,
                    base_deadline,
                ))
                .await?
            }
            RoundRequest::Admitted(admitted)
                if !self
                    .admitted_round_authorized(&descriptor, &admitted, base_deadline)
                    .await? =>
            {
                // The runtime authority changed since the admission (a
                // refreshed credential, another account or an expired
                // window): the round prepares afresh under the current one.
                let request = self.model_request(command, attempt_id, false)?;
                Box::pin(
                    self.prepare_round(
                        command,
                        attempt_id,
                        &descriptor,
                        request,
                        base_deadline
                            + self
                                .credential_wait_elapsed
                                .saturating_sub(wait_elapsed_before),
                    ),
                )
                .await?
            }
            RoundRequest::Admitted(admitted) => {
                command.shared.events.observe(
                    EventContext::attempt(command.turn_id, attempt_id)
                        .with_feed_seq(self.authority.head_feed_seq()),
                    AgentEventKind::ModelStarted,
                );
                if let Some(fields) = self.artifact_prefix_drift(
                    admitted.provider_state.as_ref(),
                    admitted.plan.request(),
                ) {
                    self.emit_telemetry(
                        self.telemetry_context
                            .with_turn(command.turn_id)
                            .with_attempt(attempt_id),
                        &TelemetryObservationKind::ModelArtifactPrefixDrift { fields },
                    );
                }
                let prepared = admitted
                    .prepared
                    .into_inner()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                (admitted.plan, prepared, admitted.prepared_at)
            }
        };
        *validated_plan = Some(plan.clone());
        *prepared_wire_output_limit = prepared
            .record()
            .projection()
            .output_limit()
            .map(plakous_model::PreparedOutputLimit::tokens);
        let sent_status = prepared
            .record()
            .context_status(&descriptor, &plan, prepared_at)
            .map(|status| {
                self.with_compaction_schedule(
                    status.with_input_parts(
                        prepared
                            .record()
                            .projection()
                            .token_projection()
                            .input_parts(),
                    ),
                    trigger_percent,
                )
            });
        self.request_anchor = prepared
            .record()
            .projection()
            .token_projection()
            .request_anchor()
            .cloned()
            .or_else(|| self.request_anchor.clone());
        *request_wire_input = prepared
            .record()
            .projection()
            .token_projection()
            .wire_input()
            .cloned();
        *request_estimate_tokens = sent_status
            .as_ref()
            .ok()
            .and_then(ContextStatus::occupancy_estimate_tokens);
        *request_context_status = sent_status.as_ref().ok().cloned().map(Box::new);
        command.shared.events.observe(
            EventContext::attempt(command.turn_id, attempt_id),
            AgentEventKind::RequestPrepared {
                input_parts: sent_status
                    .as_ref()
                    .ok()
                    .and_then(ContextStatus::input_parts),
                occupied_tokens: sent_status
                    .as_ref()
                    .ok()
                    .and_then(ContextStatus::occupancy_tokens),
                prepared_input_upper_bound: sent_status.as_ref().ok().and_then(|status| {
                    status.local_input_upper_bound().or_else(|| {
                        status
                            .measurement()
                            .map(|measurement| measurement.bound().upper_bound())
                    })
                }),
                tool_names: plan
                    .request()
                    .tools()
                    .iter()
                    .map(|tool| tool.definition().name().clone())
                    .collect(),
            },
        );
        self.observation_budget = match sent_status {
            Ok(status) => match status.kind() {
                ContextStatusKind::Fits { headroom } => {
                    crate::runtime::observation::budget::ObservationBudget::new(
                        observation_bytes_for_sent_status(
                            *headroom,
                            status.uses_unanchored_estimate(),
                        ),
                        self.config.observation_budget_cap_bytes,
                    )
                }
                _ => crate::runtime::observation::budget::ObservationBudget::new(0, None),
            },
            Err(_) => crate::runtime::observation::budget::ObservationBudget::new(0, None),
        };
        let prepared_record = prepared.record().clone();
        let root = ModelOperationRoot::Turn(command.turn_id);
        let request = AttemptRequest::Prepared(Box::new(prepared_record.clone())).bounded(root);
        let prepared_operation = self
            .prepare_operation(
                command.turn_id,
                DurableOperationKind::Provider { root, attempt_id },
                request,
                None,
            )
            .await?;
        *operation_id = Some(prepared_operation);
        let (fence, mut dispatch_intent) = if prepared.deferred_dispatch() {
            let (sender, receiver) = tokio::sync::mpsc::channel(1);
            let fence = ModelDispatchFence::new(move |locator, retry| {
                let sender = sender.clone();
                Box::pin(async move {
                    let (ack, admitted) = tokio::sync::oneshot::channel();
                    sender
                        .send(DispatchIntent {
                            locator,
                            retry,
                            ack,
                        })
                        .await
                        .is_ok()
                        && admitted.await.is_ok()
                })
            });
            (Some(fence), Some(receiver))
        } else {
            (None, None)
        };
        let mut marked = false;
        let (start, authority) = loop {
            slot_wait_elapsed += self.resume_request_slot(&command.cancellation).await?;
            operation_deadline = base_deadline
                + self
                    .credential_wait_elapsed
                    .saturating_sub(wait_elapsed_before)
                + self.placement_wait_elapsed.saturating_sub(held_before)
                + slot_wait_elapsed;
            if crate::executor::now() >= operation_deadline {
                return Err(self.model_timeout_error());
            }
            if self.placement_unavailable() {
                continue;
            }
            if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                return Err(cancelled_error());
            }
            let dispatch_checked_at = self.clock.now();
            let (dispatch_authority, dispatch_checked_at) = match self
                .check_round_authority(
                    Arc::clone(&self.model),
                    dispatch_checked_at,
                    operation_deadline,
                )
                .await?
            {
                Ok(authority) => authority,
                Err(plakous_model::RuntimeModelAuthorityError::AwaitingCredential) => {
                    self.wait_for_credential(Arc::clone(&self.model), command.cancellation.clone())
                        .await?;
                    continue;
                }
                Err(error) => return Err(self.authority_error(error)),
            };
            if self.placement_unavailable() {
                continue;
            }
            if crate::executor::now() >= operation_deadline {
                return Err(self.model_timeout_error());
            }
            self.revalidate_first_dispatch(
                &self.provider_configuration,
                &prepared_record,
                &plan,
                &dispatch_authority,
                dispatch_checked_at,
            )?;
            if self.placement_unavailable() {
                continue;
            }
            if !marked {
                command
                    .shared
                    .transition(crate::state::TurnTransition::BeginModelStreaming)?;
                if fence.is_none() {
                    self.transition_operation(
                        command.turn_id,
                        prepared_operation,
                        Phase::Dispatched,
                    )
                    .await?;
                }
                marked = true;
            }
            if self.placement_unavailable() {
                continue;
            }
            self.start_authority().admit().await?;
            if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                return Err(cancelled_error());
            }
            if crate::executor::now() >= operation_deadline {
                return Err(self.model_timeout_error());
            }
            dispatch_authority
                .validate(&descriptor, self.clock.now())
                .map_err(|error| self.authority_error(error))?;
            if self.placement_unavailable() {
                continue;
            }
            let mut context = ModelCallContext::new(attempt_id, command.cancellation.clone(), None)
                .with_ordinary_round()
                .with_dispatch_timeout(self.config.model_operation_timeout)
                .with_dispatch_parking(parking.clone());
            if let Some(fence) = fence {
                context = context.with_dispatch_fence(fence);
            }
            let mut start = prepared.start(context);
            let mut task_context = std::task::Context::from_waker(std::task::Waker::noop());
            if dispatch_intent.is_none() {
                command.shared.events.observe(
                    EventContext::attempt(command.turn_id, attempt_id),
                    AgentEventKind::ModelDispatchStarted,
                );
            }
            let admission = match start.as_mut().poll(&mut task_context) {
                std::task::Poll::Pending => ModelStartAdmission::Pending(start),
                std::task::Poll::Ready(result) => ModelStartAdmission::Ready(result),
            };
            break (admission, dispatch_authority);
        };
        let digest = plan.digest();
        // Time the dispatch parked before sending moves the start bound.
        let start_timeout = |deadline| {
            let mut unparked = Some(crate::executor::sleep_until(deadline));
            parking.expiry(move |parked| match unparked.take() {
                Some(sleep) if parked.is_zero() => sleep,
                _ => crate::executor::sleep_until(deadline + parked),
            })
        };
        let operation_timeout = start_timeout(operation_deadline);
        tokio::pin!(operation_timeout);
        let first_park = parking.expiry(|parked| async move {
            if parked.is_zero() {
                std::future::pending::<()>().await;
            }
        });
        tokio::pin!(first_park);
        let mut queued_published = false;
        let mut stream = match start {
            ModelStartAdmission::Ready(result) => {
                if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                    command.cancellation.cancel();
                    let acknowledgement = match result {
                        Ok(mut stream) => {
                            join_cancelled_model_stream(
                                &mut stream,
                                self.config.model_cleanup_timeout,
                            )
                            .await
                        }
                        Err(error) => ModelCleanupOutcome::Joined(Some(error)),
                    };
                    return Err(self.project_cancelled_model_error(acknowledgement));
                }
                result
                    .map_err(|error| self.project_model_error(error, ModelErrorPhase::Operation))?
            }
            ModelStartAdmission::Pending(mut start) => loop {
                tokio::select! {
                    () = &mut operation_timeout => {
                        command.cancellation.cancel();
                        return Err(self.project_timed_out_model_error(join_cancelled_model_start(start, self.config.model_cleanup_timeout).await));
                    }
                    () = command.cancellation.cancelled() => {
                        return Err(self.project_cancelled_model_error(join_cancelled_model_start(start, self.config.model_cleanup_timeout).await));
                    }
                    () = self.shutdown.cancelled() => {
                        command.cancellation.cancel();
                        return Err(self.project_cancelled_model_error(join_cancelled_model_start(start, self.config.model_cleanup_timeout).await));
                    }
                    intent = next_dispatch_intent(&mut dispatch_intent) => {
                        let waited = self.admit_relay_dispatch(command, attempt_id, prepared_operation, intent, &authority, operation_deadline + parking.parked()).await?;
                        if !waited.is_zero() {
                            operation_deadline += waited;
                            operation_timeout.set(start_timeout(operation_deadline));
                        }
                    }
                    () = &mut first_park, if !queued_published => {
                        queued_published = true;
                        command.shared.events.observe(
                            EventContext::turn(command.turn_id),
                            AgentEventKind::ModelRequestQueued { slots: String::new() },
                        );
                    }
                    control = self.control_receiver.recv() => {
                        let Some(control) = control else {
                            command.cancellation.cancel();
                            return Err(self.project_cancelled_model_error(join_cancelled_model_start(start, self.config.model_cleanup_timeout).await));
                        };
                        Box::pin(self.handle_control(Some(command), control)).await;
                    }
                    result = &mut start => {
                        if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                            command.cancellation.cancel();
                            let acknowledgement = match result {
                                Ok(mut stream) => join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await,
                                Err(error) => ModelCleanupOutcome::Joined(Some(error)),
                            };
                            return Err(self.project_cancelled_model_error(acknowledgement));
                        }
                        break result.map_err(|error| {
                            self.project_model_error(error, ModelErrorPhase::Operation)
                        })?;
                    }
                }
            },
        };
        let mut completed = None;
        let mut ttft_stamped = false;
        loop {
            let next = tokio::select! {
                () = command.cancellation.cancelled() => {
                    return Err(self.project_cancelled_model_error(join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await));
                }
                () = self.shutdown.cancelled() => {
                    command.cancellation.cancel();
                    return Err(self.project_cancelled_model_error(join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await));
                }
                intent = next_dispatch_intent(&mut dispatch_intent) => {
                    operation_deadline += self.admit_relay_dispatch(command, attempt_id, prepared_operation, intent, &authority, operation_deadline + parking.parked()).await?;
                    continue;
                }
                // A stream whose head is still pending can park too.
                () = &mut first_park, if !queued_published => {
                    queued_published = true;
                    command.shared.events.observe(
                        EventContext::turn(command.turn_id),
                        AgentEventKind::ModelRequestQueued { slots: String::new() },
                    );
                    continue;
                }
                control = self.control_receiver.recv() => {
                    let Some(control) = control else {
                        command.cancellation.cancel();
                        return Err(self.project_cancelled_model_error(join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout).await));
                    };
                    Box::pin(self.handle_control(Some(command), control)).await;
                    continue;
                }
                event = stream.next() => event,
            };
            if command.cancellation.is_cancelled() || self.shutdown.is_cancelled() {
                command.cancellation.cancel();
                let acknowledgement = match next {
                    Some(Err(error)) => ModelCleanupOutcome::Joined(Some(error)),
                    Some(Ok(_)) => {
                        join_cancelled_model_stream(&mut stream, self.config.model_cleanup_timeout)
                            .await
                    }
                    None => ModelCleanupOutcome::Joined(None),
                };
                return Err(self.project_cancelled_model_error(acknowledgement));
            }
            let Some(item) = next else {
                break;
            };
            let event =
                item.map_err(|error| self.project_model_error(error, ModelErrorPhase::Stream))?;
            if completed.is_some() {
                return Err(self.model_failure(
                    ModelErrorKind::InvalidEvent,
                    "model operation produced an event after its terminal response",
                    ModelErrorPhase::Terminal,
                ));
            }
            if !ttft_stamped && model_event_stamps_ttft(&event) {
                ttft_stamped = true;
                self.emit_telemetry(
                    self.telemetry_context
                        .with_turn(command.turn_id)
                        .with_attempt(attempt_id),
                    &TelemetryObservationKind::ModelFirstEvent {
                        elapsed: started.elapsed(),
                    },
                );
            }
            if let ModelEvent::StreamActivity(activity) = &event {
                self.emit_telemetry(
                    self.telemetry_context
                        .with_turn(command.turn_id)
                        .with_attempt(attempt_id),
                    &TelemetryObservationKind::ModelStreamActivity {
                        activity: *activity,
                    },
                );
                continue;
            }
            if let Some(kind) = prompt_cache_diagnosis_kind(&event) {
                self.emit_telemetry(
                    self.telemetry_context
                        .with_turn(command.turn_id)
                        .with_attempt(attempt_id),
                    &kind,
                );
                continue;
            }
            let context = EventContext::attempt(command.turn_id, attempt_id);
            if matches!(
                &event,
                ModelEvent::TextDelta(_)
                    | ModelEvent::ReasoningDelta(_)
                    | ModelEvent::ToolInputDelta(_)
            ) {
                *output_deltas = output_deltas.saturating_add(1);
                let _ = command
                    .shared
                    .events
                    .publish(context, AgentEventKind::model(event));
                continue;
            }
            if let ModelEvent::Usage(update) = &event {
                *observed_usage = Some(update.usage());
            }
            if let ModelEvent::Retry(retry) = &event {
                self.telemetry.observe_model_retry(
                    self.telemetry_context
                        .with_turn(command.turn_id)
                        .with_attempt(attempt_id),
                    retry,
                );
            }
            // A replay reports its own usage; the discarded request's partial
            // count must not survive into the turn's total.
            if let ModelEvent::Retry(retry) = &event
                && retry.output_discarded()
            {
                *observed_usage = None;
                *output_deltas = 0;
            }
            if let ModelEvent::ResponseCompleted(response) = &event {
                if response.plan_digest() != digest {
                    return Err(self.model_failure(
                        ModelErrorKind::InvalidEvent,
                        "terminal model response belongs to another prepared plan",
                        ModelErrorPhase::Terminal,
                    ));
                }
                response
                    .validate_for_commit()
                    .map_err(|error| self.project_model_error(error, ModelErrorPhase::Terminal))?;
                *observed_usage = response.usage().or(*observed_usage);
                completed = Some(response.clone());
            }
            command
                .shared
                .events
                .observe(context, AgentEventKind::model(event));
        }
        completed.ok_or_else(|| {
            self.model_failure(
                ModelErrorKind::IncompleteResponse,
                "model stream ended without a terminal response",
                ModelErrorPhase::Terminal,
            )
        })
    }

    async fn admit_relay_dispatch(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        operation: OperationId,
        intent: Option<DispatchIntent>,
        authority: &RuntimeModelAuthority,
        deadline: crate::executor::Instant,
    ) -> Result<Duration, AgentError> {
        let Some(DispatchIntent {
            locator,
            retry,
            ack,
        }) = intent
        else {
            return Ok(Duration::ZERO);
        };
        let held_before = self.placement_wait_elapsed;
        let validate = |driver: &Self, queued: Duration| {
            if command.cancellation.is_cancelled()
                || driver.shutdown.is_cancelled()
                || ack.is_closed()
            {
                return Err(cancelled_error());
            }
            let waited = driver.placement_wait_elapsed.saturating_sub(held_before) + queued;
            if crate::executor::now() >= deadline + waited {
                return Err(driver.model_timeout_error());
            }
            authority
                .validate(
                    driver.provider_configuration.effective().descriptor(),
                    driver.clock.now(),
                )
                .map_err(|error| driver.authority_error(error))?;
            Ok(waited)
        };
        let mut queued = self.resume_request_slot(&command.cancellation).await?;
        let waited = validate(self, queued)?;
        // An inadmissible locator records the dispatch without one.
        let locator = locator.and_then(|locator| {
            Relay::located(
                &locator,
                self.turn_budgets,
                self.turn_budgets.over_round_cap(command.max_model_rounds),
            )
            .ok()
        });
        let previous = self.operation_class(operation)?;
        let retry = match previous {
            OperationClass::Dispatched => {
                let Some(retry) = retry else {
                    return Err(cancelled_error());
                };
                Some(retry)
            }
            _ => None,
        };
        if locator.is_none()
            && retry.is_some()
            && self
                .authority
                .checkpoint()
                .ledger()
                .operation(operation.0)
                .is_some_and(|record| {
                    !record
                        .dispatches()
                        .iter()
                        .any(|dispatch| !matches!(dispatch.relay, None | Some(Relay::Direct)))
                })
        {
            let _ = ack.send(());
            return Ok(waited);
        }
        let relay = match (locator, retry) {
            (None, Some(_)) => Relay::Unlocated,
            (locator, _) => locator.unwrap_or(Relay::Direct),
        };
        let phase = match retry {
            Some(retry) => AttemptPhase::RelayRetry { retry, relay },
            None => AttemptPhase::Dispatched(relay),
        };
        self.transition_operation(command.turn_id, operation, Phase::Attempt(phase))
            .await?;
        queued += self.resume_request_slot(&command.cancellation).await?;
        let waited = validate(self, queued)?;
        if retry.is_none() {
            command.shared.events.observe(
                EventContext::attempt(command.turn_id, attempt_id),
                AgentEventKind::ModelDispatchStarted,
            );
        }
        let _ = ack.send(());
        Ok(waited)
    }

    /// Validates and prepares a round request under the current provider state and
    /// cache affinity.
    async fn prepare_round(
        &mut self,
        command: &PromptCommand,
        attempt_id: AttemptId,
        descriptor: &ResolvedModelDescriptor,
        request: ModelRequest,
        deadline: crate::executor::Instant,
    ) -> Result<(ValidatedRequestPlan, PreparedModelCall, Timestamp), AgentError> {
        let plan = self.validate_round_request(descriptor, request)?;
        command.shared.events.observe(
            EventContext::attempt(command.turn_id, attempt_id)
                .with_feed_seq(self.authority.head_feed_seq()),
            AgentEventKind::ModelStarted,
        );
        let prepared_at = self.clock.now();
        let (provider_state, cache_affinity) = self.active_model_preparation_state();
        if let Some(fields) = self.artifact_prefix_drift(provider_state.as_ref(), plan.request()) {
            self.emit_telemetry(
                self.telemetry_context
                    .with_turn(command.turn_id)
                    .with_attempt(attempt_id),
                &TelemetryObservationKind::ModelArtifactPrefixDrift { fields },
            );
        }
        let (prepared, prepared_at) = self
            .prepare_round_call(
                descriptor,
                &plan,
                prepared_at,
                provider_state,
                cache_affinity,
                deadline,
            )
            .await?;
        Ok((plan, prepared, prepared_at))
    }

    /// The strict plan of a round request, admitted by its context
    /// requirement. A round and a tool exchange's admission of the next round
    /// both validate here.
    pub(super) fn validate_round_request(
        &self,
        descriptor: &ResolvedModelDescriptor,
        request: ModelRequest,
    ) -> Result<ValidatedRequestPlan, AgentError> {
        let plan = descriptor
            .validate_request(request)
            .map_err(ModelError::from)
            .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))?;
        Ok(plan)
    }

    /// Prepares a validated round plan under freshly revalidated runtime
    /// authority, with the provider state and cache affinity the round reads.
    /// A round and a tool exchange's admission of the next round both prepare
    /// here.
    pub(super) async fn prepare_round_call(
        &mut self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        prepared_at: Timestamp,
        provider_state: Option<ProviderState>,
        cache_affinity: ModelCacheAffinity,
        deadline: crate::executor::Instant,
    ) -> Result<(PreparedModelCall, Timestamp), AgentError> {
        let (authority, prepared_at) = self
            .round_request_authority(Arc::clone(&self.model), prepared_at, deadline)
            .await?;
        validate_configuration_runtime_authority(
            &self.provider_configuration,
            descriptor,
            &authority,
            prepared_at,
        )
        .map_err(ModelError::from)
        .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))?;
        let mut preparation_context = ModelPreparationContext::new(authority, prepared_at)
            .with_cache_affinity(cache_affinity);
        preparation_context = self.with_previous_response_metadata(plan, preparation_context);
        if let Some(state) = provider_state {
            preparation_context = preparation_context.with_provider_state(state);
        }
        Arc::clone(&self.model)
            .prepare_call(plan.clone(), preparation_context)
            .map(|prepared| (prepared, prepared_at))
            .map_err(ModelError::from)
            .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))
    }

    pub(super) fn revalidate_first_dispatch(
        &self,
        configuration: &CompiledProviderConfiguration,
        record: &PreparedCallRecord,
        plan: &ValidatedRequestPlan,
        authority: &RuntimeModelAuthority,
        checked_at: Timestamp,
    ) -> Result<(), AgentError> {
        let descriptor = configuration.effective().descriptor();
        validate_configuration_runtime_authority(configuration, descriptor, authority, checked_at)
            .and_then(|_| record.revalidate_first_dispatch(descriptor, plan, authority, checked_at))
            .map_err(ModelError::from)
            .map_err(|error| self.project_model_error(error, ModelErrorPhase::Preparation))
    }

    pub(super) fn project_model_error(
        &self,
        mut error: ModelError,
        phase: ModelErrorPhase,
    ) -> AgentError {
        error.ensure_context(&self.model_error_target, phase);
        let error = AgentError::from_model(error);
        if self.compaction_in_flight {
            error
        } else {
            self.with_last_compaction_diagnostic(error)
        }
    }

    pub(super) fn with_last_compaction_diagnostic(&self, error: AgentError) -> AgentError {
        if error.model_kind() == Some(ModelErrorKind::ContextLimit)
            && let Some(diagnostic) = &self.last_compaction_diagnostic
            && !error.message().ends_with(diagnostic)
        {
            error.with_runtime_diagnostic(diagnostic)
        } else {
            error
        }
    }

    pub(super) fn compact_preparation_endpoint_error(
        &self,
        error: ModelError,
    ) -> AgentSessionEndpointError {
        compact_runtime_endpoint_error(
            &self.project_model_error(error, ModelErrorPhase::Preparation),
        )
    }

    fn project_cancelled_model_error(&self, outcome: ModelCleanupOutcome) -> AgentError {
        match outcome {
            ModelCleanupOutcome::Joined(error) => {
                let mut error = error.unwrap_or_else(ModelError::cancelled);
                error.ensure_context(&self.model_error_target, ModelErrorPhase::Cleanup);
                AgentError::from_cancelled_model(error)
            }
            ModelCleanupOutcome::Unjoined(mut error) => {
                error.ensure_context(&self.model_error_target, ModelErrorPhase::Cleanup);
                AgentError::from_outcome_unknown_model(error)
            }
        }
    }

    fn project_timed_out_model_error(&self, outcome: ModelCleanupOutcome) -> AgentError {
        match outcome {
            ModelCleanupOutcome::Unjoined(mut error) => {
                error.ensure_context(&self.model_error_target, ModelErrorPhase::Cleanup);
                AgentError::from_outcome_unknown_model(error)
            }
            ModelCleanupOutcome::Joined(Some(error))
                if !matches!(
                    error.kind(),
                    ModelErrorKind::Cancelled | ModelErrorKind::Timeout
                ) =>
            {
                self.project_model_error(error, ModelErrorPhase::Cleanup)
            }
            ModelCleanupOutcome::Joined(_) => self.model_timeout_error(),
        }
    }

    pub(super) fn model_timeout_error(&self) -> AgentError {
        agent_model_timeout(
            &self.model_error_target,
            "model operation exceeded its configured deadline",
        )
    }

    pub(super) fn model_failure(
        &self,
        kind: ModelErrorKind,
        message: &'static str,
        phase: ModelErrorPhase,
    ) -> AgentError {
        self.project_model_error(ModelError::new(kind, message), phase)
    }
}

struct DispatchIntent {
    locator: Option<ModelJournalLocator>,
    retry: Option<ModelDispatchRetry>,
    ack: tokio::sync::oneshot::Sender<()>,
}

async fn next_dispatch_intent(
    receiver: &mut Option<tokio::sync::mpsc::Receiver<DispatchIntent>>,
) -> Option<DispatchIntent> {
    let Some(receiving) = receiver.as_mut() else {
        return std::future::pending().await;
    };
    let intent = receiving.recv().await;
    if intent.is_none() {
        *receiver = None;
    }
    intent
}

/// The live prefix with tool selection withdrawn and nothing else changed.
///
/// Tools stay declared so the prompt prefix, and its cache affinity, are the
/// ones the turn has been using; only the selection policy changes.
fn tool_free_prefix(source: &StableRequestPrefix) -> Result<StableRequestPrefix, AgentError> {
    if source.tool_choice() == &ToolChoice::None {
        return Ok(source.clone());
    }
    source
        .with_request_controls(
            source.selected_provider_configuration_id(),
            source.effective_provider_configuration_id(),
            ToolChoice::None,
            source.limits().clone(),
            source.native().clone(),
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "operation-budget wrap-up request prefix is invalid",
            )
        })
}

/// Maps a cache-miss diagnosis to telemetry. Other events are not observations.
fn prompt_cache_diagnosis_kind(event: &ModelEvent) -> Option<TelemetryObservationKind> {
    let ModelEvent::PromptCacheDiagnosis(diagnosis) = event else {
        return None;
    };
    Some(TelemetryObservationKind::PromptCacheDiagnosis {
        reason: diagnosis.reason,
        missed_input_tokens: diagnosis.missed_input_tokens,
    })
}

/// Root-intent segments and lifecycle authority identify closed history even
/// when the final item is a cancelled tool result or a steering user message.
pub(in crate::runtime) fn completed_history_prefix(
    history: &plakous_model::CanonicalHistory,
    lifecycle: &crate::RuntimeLifecycle,
    input: &ConversationView,
) -> Option<plakous_model::ConversationPrefixIdentity> {
    let segments = history.segments();
    let closed_segments = match lifecycle {
        crate::RuntimeLifecycle::Quiescent
        | crate::RuntimeLifecycle::Working {
            root: crate::RuntimeWorkingRoot::SessionWorkflow(_),
            ..
        } => segments.len(),
        crate::RuntimeLifecycle::Working { .. } => segments
            .iter()
            .enumerate()
            .filter_map(|(index, segment)| {
                (segment.kind() == plakous_model::HistorySegmentKind::RecentIntent).then_some(index)
            })
            .last()
            .unwrap_or(0),
    };
    // Context planning can elide bodies and select older groups. Derive the
    // boundary from their retained entry identities, then bind the proof
    // to the exact final request projection, including those transformations.
    let closed_entries = segments
        .iter()
        .take(closed_segments)
        .flat_map(|segment| {
            segment
                .items()
                .iter()
                .map(plakous_model::ConversationItem::id)
        })
        .collect::<std::collections::BTreeSet<_>>();
    let closed_items = input
        .items()
        .iter()
        .take_while(|item| {
            closed_entries.contains(&item.id())
                || item
                    .blocks()
                    .iter()
                    .all(|block| matches!(block, plakous_model::ContentBlock::Compaction(_)))
        })
        .count();
    (closed_items > 0)
        .then(|| input.semantic_prefix_identity(closed_items).ok())
        .flatten()
}

#[cfg(test)]
mod prompt_cache_diagnosis_tests {
    use super::prompt_cache_diagnosis_kind;
    use crate::TelemetryObservationKind;
    use plakous_model::{ModelEvent, PromptCacheDiagnosis, PromptCacheMissReason};

    #[test]
    fn diagnosis_is_content_free_telemetry() {
        let event = ModelEvent::PromptCacheDiagnosis(PromptCacheDiagnosis {
            reason: PromptCacheMissReason::Other,
            missed_input_tokens: Some(587),
        });
        assert!(matches!(
            prompt_cache_diagnosis_kind(&event),
            Some(TelemetryObservationKind::PromptCacheDiagnosis {
                reason: PromptCacheMissReason::Other,
                missed_input_tokens: Some(587),
            })
        ));
        let omitted = ModelEvent::PromptCacheDiagnosis(PromptCacheDiagnosis {
            reason: PromptCacheMissReason::MessagesChanged,
            missed_input_tokens: None,
        });
        assert!(matches!(
            prompt_cache_diagnosis_kind(&omitted),
            Some(TelemetryObservationKind::PromptCacheDiagnosis {
                reason: PromptCacheMissReason::MessagesChanged,
                missed_input_tokens: None,
            })
        ));
        let rendered = format!("{event:?}");
        assert!(!rendered.contains("msg_"));
        assert!(
            prompt_cache_diagnosis_kind(&ModelEvent::StreamActivity(
                plakous_model::ModelStreamActivity::default()
            ))
            .is_none()
        );
    }
}

#[cfg(test)]
mod completed_history_tests {
    use super::completed_history_prefix;
    use crate::{RuntimeLifecycle, RuntimeWorkingRoot, WorkingRecoveryPhase};
    use plakous_model::{
        Actor, CanonicalHistory, ContentBlock, ConversationItem, ConversationView, EntryId,
        HistorySegment, HistorySegmentKind, Provenance, TextBlock, TurnId, WorkingProjection,
    };

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn item(
        id: u128,
        actor: Actor,
        text: &str,
    ) -> Result<ConversationItem, Box<dyn std::error::Error>> {
        Ok(ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(id))?,
            actor,
            vec![ContentBlock::Text(TextBlock::new(text, None)?)],
            if actor == Actor::User {
                Provenance::UserInput
            } else {
                Provenance::ModelOutput
            },
        )?)
    }

    #[test]
    fn steering_and_assistant_continuations_do_not_close_the_active_root() -> TestResult {
        let history = CanonicalHistory::new(vec![
            HistorySegment::new(
                HistorySegmentKind::RecentIntent,
                vec![item(1, Actor::User, "old")?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![item(2, Actor::Assistant, "done")?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::RecentIntent,
                vec![item(3, Actor::User, "active")?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::Conversation,
                vec![item(4, Actor::Assistant, "continuing")?],
            )?,
            HistorySegment::new(
                HistorySegmentKind::Steering,
                vec![item(5, Actor::User, "steer")?],
            )?,
        ])?;
        let input = ConversationView::from_shared(history.clone(), WorkingProjection::default());
        let mut saved =
            super::TurnHistory::admitted(&history.without_last_segment().without_last_segment());
        assert!(saved.advance(&history));
        assert_eq!(saved.prefix, Some(input.semantic_prefix_identity(2)?));
        assert_eq!(
            saved.position,
            super::super::turn_position::turn_position(&history)
        );
        let working = RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::Turn {
                turn_id: TurnId::try_from(uuid::Uuid::from_u128(6))?,
                next_round: 2,
            },
            recovery_phase: WorkingRecoveryPhase::DispatchEvidence,
            obligations: Vec::new(),
        };
        assert_eq!(
            completed_history_prefix(&history, &working, &input),
            Some(input.semantic_prefix_identity(2)?),
        );
        // The same tail is closed only after terminal checkpoint publication.
        assert_eq!(
            completed_history_prefix(&history, &RuntimeLifecycle::Quiescent, &input),
            Some(input.semantic_prefix_identity(5)?),
        );
        // Elision changes content while retaining its entry identity. Bind the
        // proof to the exact selected projection, not the old canonical bytes.
        let selected = ConversationView::from_items(vec![
            item(2, Actor::Assistant, "elided older body")?,
            item(4, Actor::Assistant, "continuing")?,
            item(5, Actor::User, "steer")?,
        ])?;
        assert!(!saved.covers(selected.history()));
        assert_eq!(
            completed_history_prefix(&history, &working, &selected),
            Some(selected.semantic_prefix_identity(1)?),
        );
        Ok(())
    }
}
