use super::{
    AgentError, AgentErrorKind, AwaitEffectDecisionV1, ContinuationBindingReference,
    ContinuationToolSlot, DriverState, DurableCommandDisposition, DurableOperationKind,
    ModelOperationRoot, RecoveryAction, RoundDecision, RuntimeContinuation, RuntimeLifecycle,
    RuntimeWorkingRoot, SessionStoreError, WorkingProjection, WorkingRecoveryPhase,
    provider_outcome, restore_frame_plan,
};
use crate::runtime::operation_record::OperationClass;

/// The pending effect decision a working checkpoint pauses at, checked
/// against its decision record, its slots and the checkpoint's bindings.
pub(in crate::runtime) fn decode_restored_continuation(
    manifest: &DriverState,
) -> Result<AwaitEffectDecisionV1, AgentError> {
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::Turn { turn_id, .. },
        recovery_phase: WorkingRecoveryPhase::EffectDecision,
        obligations,
    } = manifest.lifecycle()
    else {
        return Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "checkpoint is not an effect-decision continuation barrier",
        ));
    };
    let decision_obligations = obligations
        .iter()
        .filter(|obligation| obligation.action() == RecoveryAction::RestoreEffectDecision)
        .collect::<Vec<_>>();
    if decision_obligations.len() != 1 {
        return Err(AgentError::new(
            AgentErrorKind::OutcomeUnknown,
            "checkpoint has missing or mixed effect-decision continuation authority",
        ));
    }
    let decision_record = manifest
        .ledger()
        .operation(decision_obligations[0].operation_id())
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if decision_record.class() != OperationClass::DecisionRequired {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    decision_frame(manifest, turn_id, decision_record).cloned()
}

/// The decision's frame exists from preparation, before publication grants
/// authority to restore it as a pending decision.
pub(in crate::runtime) fn decision_frame<'a>(
    manifest: &DriverState,
    turn_id: &super::TurnId,
    decision_record: &'a crate::runtime::LedgerOperation,
) -> Result<&'a AwaitEffectDecisionV1, AgentError> {
    let RuntimeContinuation::AwaitEffectDecisionV1(frame) = decision_record
        .decision_continuation()
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let pending_index = usize::try_from(frame.pending_index)
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    if frame.root.turn_id != *turn_id
        || frame.decision.turn_id() != *turn_id
        || frame.decision.attempt_id() != frame.attempt_id
        || frame.decision.binding_digest()
            != match frame.slots.get(pending_index) {
                Some(ContinuationToolSlot::PendingDecision { binding_digest, .. }) => {
                    *binding_digest
                }
                _ => return Err(AgentError::from_store(SessionStoreError::corrupt())),
            }
        || frame.decision_operation.0 != decision_record.operation_id()
        || !matches!(
            decision_record.kind(),
            DurableOperationKind::EffectDecision {
                turn_id: decision_turn,
                attempt_id,
                call_id,
            } if *decision_turn == *turn_id
                && *attempt_id == frame.attempt_id
                && *call_id == frame.decision.call_id()
        )
        || frame.working != WorkingProjection::default()
        || frame.model_admission_reference
            != ContinuationBindingReference::from(manifest.binding().admission().reference())
        || frame.policy_reference != ContinuationBindingReference::from(manifest.tools().policy())
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let root_command = manifest
        .ledger()
        .commands()
        .into_iter()
        .find(|record| record.command_id() == frame.root.command_id)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let root_operation = manifest
        .ledger()
        .operation(frame.root.operation_id.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if root_command.turn_id() != Some(*turn_id)
        || root_command.binding() != frame.root.binding
        || root_command.disposition() != DurableCommandDisposition::Accepted
        || !matches!(
            root_operation.kind(),
            DurableOperationKind::Command {
                turn_id: Some(operation_turn)
            } if *operation_turn == *turn_id
        )
        // A resolved decision still supplies observations after its root
        // delivered RecoveryRequired. It cannot authorize a restore.
        || !(root_operation.class() == OperationClass::Dispatched
            || (decision_record.is_folded() && root_operation.is_folded()))
        || root_command.op() != Some(root_operation.operation_id())
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    restore_frame_plan(
        manifest.provider_configuration(),
        manifest,
        frame.provider_operation,
        &frame.provider_request(manifest)?,
        frame.provider_plan_digest,
    )?;
    let provider_record = manifest
        .ledger()
        .operation(frame.provider_operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if !matches!(
        provider_record.kind(),
        DurableOperationKind::Provider {
            root: ModelOperationRoot::Turn(provider_turn),
            attempt_id,
        } if *provider_turn == *turn_id && *attempt_id == frame.attempt_id
    ) || !provider_record.completed()
        || !provider_outcome(provider_record).is_some_and(|outcome| {
            outcome.response().is_some_and(|response| {
                response.plan_digest() == frame.provider_plan_digest
                    && response.validate_for_commit().is_ok()
            }) && outcome.decision == RoundDecision::ToolBatch
        })
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    // The frame no longer copies the response, so its slots must be exactly
    // the calls the attempt's response holds, in order.
    let response = frame.provider_response(manifest)?;
    let calls = crate::runtime::operation_record::collect_local_calls(
        &response,
        &manifest.canonical().projection(),
    )
    .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    if calls
        .into_iter()
        .ne(frame.slots.iter().map(ContinuationToolSlot::call))
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    for (index, slot) in frame.slots.iter().enumerate() {
        match slot {
            ContinuationToolSlot::Completed {
                call, operation_id, ..
            } if index < pending_index => {
                let operation = manifest
                    .ledger()
                    .operation(operation_id.0)
                    .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
                if !matches!(
                    operation.kind(),
                    DurableOperationKind::Effect {
                        turn_id: operation_turn,
                        attempt_id,
                        call_id,
                        source_index,
                    } if *operation_turn == *turn_id
                        && *attempt_id == frame.attempt_id
                        && *call_id == call.call_id()
                        && usize::try_from(*source_index).ok() == Some(index)
                ) || operation.class() != OperationClass::Settled
                {
                    return Err(AgentError::from_store(SessionStoreError::corrupt()));
                }
            }
            ContinuationToolSlot::PendingDecision { call, .. } if index == pending_index => {
                if call.call_id() != frame.decision.call_id() {
                    return Err(AgentError::from_store(SessionStoreError::corrupt()));
                }
            }
            ContinuationToolSlot::NotAdmitted { .. } if index > pending_index => {}
            _ => return Err(AgentError::from_store(SessionStoreError::corrupt())),
        }
    }
    Ok(frame)
}
