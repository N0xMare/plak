use super::{
    AgentError, AgentErrorKind, Arc, CommitPlan, ConversationItem, Digest, Driver, DriverState,
    EffectDecisionResolution, HistorySegment, HistorySegmentKind, ModelResponse, OperationId,
    Phase, ProviderOutcome, TurnId, expected_provider_dispatch, history_segment_kind,
    provider_terminal_phase, runtime_manifest_error, working_lifecycle,
};
use crate::runtime::operation_record::typed::{CallPhase, CallReport, PhaseKind};
use crate::runtime::operation_record::{OperationClass, fold_phase};

impl Driver {
    pub(in crate::runtime::driver) async fn transition_operation(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
        phase: Phase,
    ) -> Result<Arc<DriverState>, AgentError> {
        let checkpoint_id = self.checkpoint_id()?;
        self.commit_transitions(turn_id, checkpoint_id, vec![(operation_id, phase)])
            .await
    }

    /// Transitions several operations atomically.
    pub(in crate::runtime::driver) async fn transition_operations(
        &mut self,
        turn_id: TurnId,
        transitions: Vec<(OperationId, Phase)>,
    ) -> Result<Arc<DriverState>, AgentError> {
        if transitions.is_empty() {
            return Ok(self.authority.checkpoint());
        }
        let checkpoint_id = self.checkpoint_id()?;
        self.commit_transitions(turn_id, checkpoint_id, transitions)
            .await
    }

    async fn commit_transitions(
        &mut self,
        turn_id: TurnId,
        checkpoint_id: crate::CheckpointId,
        transitions: Vec<(OperationId, Phase)>,
    ) -> Result<Arc<DriverState>, AgentError> {
        let mut ledger = self.authority.checkpoint().ledger().clone();
        let mut terminals = Vec::new();
        for (id, phase) in transitions {
            // A queued root starts accounting at dispatch, not at admission
            // while its predecessor may still be running.
            if phase.kind() == PhaseKind::Dispatched
                && self
                    .active_root
                    .as_ref()
                    .is_some_and(|root| root.turn_id == turn_id && root.operation_id == id)
                && ledger
                    .retired_counter()
                    .is_some_and(|(root, _)| root != turn_id)
            {
                ledger = ledger
                    .with_retired_attempts(None)
                    .map_err(runtime_manifest_error)?;
            }
            terminals.extend(self.runner_terminal_call(id, &phase));
            ledger = ledger
                .advance_staged(id.0, [phase])
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = working_lifecycle(turn_id, &ledger)?;
        let published = self
            .publish_ledger(checkpoint_id, lifecycle, ledger)
            .await?;
        for (call, attempt) in terminals {
            self.tools
                .environment()
                .driver_operation_settled(call, attempt);
        }
        Ok(published)
    }

    fn runner_terminal_call(
        &self,
        id: OperationId,
        phase: &Phase,
    ) -> Option<(plakous_model::CallId, plakous_model::AttemptId)> {
        if !matches!(
            phase.kind(),
            PhaseKind::Settled {
                not_dispatched: false
            } | PhaseKind::Unresolved
                | PhaseKind::Folded
        ) {
            return None;
        }
        let checkpoint = self.authority.checkpoint();
        let record = checkpoint.ledger().operation(id.0)?;
        match record.kind() {
            crate::DurableOperationKind::Effect {
                call_id,
                attempt_id,
                ..
            } => Some((*call_id, *attempt_id)),
            _ => None,
        }
    }

    pub(in crate::runtime::driver) async fn finalize_operation(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
    ) -> Result<Arc<DriverState>, AgentError> {
        match self.operation_class(operation_id)? {
            OperationClass::Settled => {
                let checkpoint_id = self.checkpoint_id()?;
                let (history, ledger, context, family) = {
                    let manifest = self.authority.checkpoint();
                    let history = manifest.canonical().history().clone();
                    let record = manifest.ledger().operation(operation_id.0).ok_or_else(|| {
                        AgentError::new(
                            AgentErrorKind::Internal,
                            "operation state referenced an unknown identity",
                        )
                    })?;
                    let fold = fold_phase(record, checkpoint_id, history.identity(), None)?;
                    let ledger = manifest
                        .ledger()
                        .advance(operation_id.0, [fold])
                        .map_err(runtime_manifest_error)?;
                    (
                        history,
                        ledger,
                        manifest.canonical().context().retained_for_exact_resume(),
                        manifest.provider_state().cloned(),
                    )
                };
                let lifecycle = working_lifecycle(turn_id, &ledger)?;
                self.publish_turn_terminal(
                    checkpoint_id,
                    lifecycle,
                    history,
                    ledger,
                    context,
                    family,
                    &[],
                )
                .await
            }
            OperationClass::Claimed
            | OperationClass::DecisionRequired
            | OperationClass::Unresolved => Err(AgentError::new(
                AgentErrorKind::OutcomeUnknown,
                "operation outcome requires exact certified recovery",
            )),
            OperationClass::Prepared | OperationClass::Dispatched | OperationClass::Folded => {
                Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation cannot be finalized from its current state",
                ))
            }
        }
    }

    pub(in crate::runtime::driver) async fn append_history<I>(
        &mut self,
        turn_id: TurnId,
        kind: Option<HistorySegmentKind>,
        items: I,
    ) -> Result<Arc<DriverState>, AgentError>
    where
        I: IntoIterator<Item = ConversationItem>,
    {
        Box::pin(self.append_history_with_notices(turn_id, kind, items, false)).await
    }

    pub(in crate::runtime::driver) async fn append_history_with_notices<I>(
        &mut self,
        turn_id: TurnId,
        kind: Option<HistorySegmentKind>,
        items: I,
        deliver_notices: bool,
    ) -> Result<Arc<DriverState>, AgentError>
    where
        I: IntoIterator<Item = ConversationItem>,
    {
        let items = items.into_iter().collect::<Vec<_>>();
        let notices = if deliver_notices {
            self.process_notices()?
        } else {
            None
        };
        if items.is_empty() && notices.is_none() {
            return Ok(self.authority.checkpoint());
        }
        let segment = if items.is_empty() {
            None
        } else {
            Some(
                HistorySegment::new(kind.unwrap_or_else(|| history_segment_kind(&items)), items)
                    .map_err(|_| {
                        AgentError::new(
                            AgentErrorKind::Internal,
                            "canonical history rejected an atomic semantic group",
                        )
                    })?,
            )
        };
        let checkpoint_id = self.checkpoint_id()?;
        let mut consumed = Vec::new();
        let (history, ledger, context, family) = {
            let manifest = self.authority.checkpoint();
            let mut history = manifest.canonical().history().clone();
            if let Some((notice, numbers)) = notices {
                history = history
                    .append(notice)
                    .map_err(|_| super::notices::notice_history_error())?;
                consumed = numbers;
            }
            if let Some(segment) = segment {
                history = history
                    .append(segment)
                    .map_err(|_| super::notices::notice_history_error())?;
            }
            (
                history,
                manifest.ledger().clone(),
                manifest.canonical().context().retained_for_exact_resume(),
                manifest.provider_state().cloned(),
            )
        };
        let lifecycle = working_lifecycle(turn_id, &ledger)?;
        let checkpoint = self
            .publish_checkpoint_consuming_jobs(
                checkpoint_id,
                lifecycle,
                history,
                ledger,
                context,
                family,
                &consumed,
            )
            .await?;
        let point = if kind == Some(HistorySegmentKind::RecentIntent) {
            if self
                .active_root
                .as_ref()
                .is_some_and(|root| root.instruction)
            {
                crate::JobNoticeDelivery::IdleWake
            } else {
                crate::JobNoticeDelivery::Admission
            }
        } else {
            crate::JobNoticeDelivery::Boundary
        };
        self.observe_notice_delivery(turn_id, point, consumed.len());
        Ok(checkpoint)
    }

    pub(in crate::runtime::driver) fn operation_class(
        &self,
        operation_id: OperationId,
    ) -> Result<OperationClass, AgentError> {
        self.authority
            .checkpoint()
            .ledger()
            .operation(operation_id.0)
            .map(crate::runtime::LedgerOperation::class)
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "operation state referenced an unknown identity",
                )
            })
    }

    pub(in crate::runtime::driver) fn certify_mutating_effect_recovery(
        &self,
    ) -> Result<(), AgentError> {
        self.authority.require_durability()
    }

    /// The decision commit of a round's provider attempt: the operation's
    /// terminal state carrying its outcome record.
    pub(in crate::runtime::driver) async fn finish_provider_operation(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
        attempt: Result<&ModelResponse, &AgentError>,
        outcome: &ProviderOutcome,
    ) -> Result<(), AgentError> {
        let mut plan = self.commit_plan()?;
        self.stage_provider_outcome(&mut plan, operation_id, attempt, outcome)?;
        self.publish_commit_plan(turn_id, plan).await?;
        Ok(())
    }

    /// Adds a round's decision to `plan`: the provider operation's terminal
    /// state carrying `outcome`. The provider itself is finalized only when
    /// the caller also commits the decision's consequence in `plan`.
    pub(in crate::runtime::driver) fn stage_provider_outcome(
        &self,
        plan: &mut CommitPlan,
        operation_id: OperationId,
        attempt: Result<&ModelResponse, &AgentError>,
        outcome: &ProviderOutcome,
    ) -> Result<(), AgentError> {
        let authority = self.authority.checkpoint();
        let record = authority
            .ledger()
            .operation(operation_id.0)
            .ok_or_else(|| {
                AgentError::new(
                    AgentErrorKind::Internal,
                    "operation finalization referenced an unknown identity",
                )
            })?;
        let terminal = provider_terminal_phase(
            attempt,
            outcome,
            record.class() == OperationClass::Dispatched,
            expected_provider_dispatch(record),
        );
        plan.transitions.push((operation_id, terminal));
        Ok(())
    }

    pub(in crate::runtime::driver) async fn finish_effect_decision_operation(
        &mut self,
        turn_id: TurnId,
        operation_id: OperationId,
        binding: Digest,
        resolution: EffectDecisionResolution,
        decision_recorded: bool,
    ) -> Result<(), AgentError> {
        let report = CallReport::Decision {
            binding,
            resolution,
        };
        let mut plan = self.commit_plan()?;
        plan.transitions.push((
            operation_id,
            Phase::Call(CallPhase::settled(report, !decision_recorded)),
        ));
        plan.finalize.insert(operation_id);
        self.publish_commit_plan(turn_id, plan).await?;
        Ok(())
    }

    pub(in crate::runtime::driver) fn observe_notice_delivery(
        &self,
        turn_id: TurnId,
        point: crate::JobNoticeDelivery,
        count: usize,
    ) {
        if count != 0 {
            self.emit_telemetry(
                self.telemetry_context.with_turn(turn_id),
                &crate::TelemetryObservationKind::JobNoticesDelivered {
                    point,
                    count: u32::try_from(count).unwrap_or(u32::MAX),
                },
            );
        }
    }
}
