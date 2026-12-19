use super::{
    Actor, AgentError, AttemptId, CompiledProviderConfiguration, ContinuationBindingReference,
    ContinuationRoot, Digest, DriverState, DurableCommandDisposition, DurableOperationKind,
    DurableOperationState, ModelOperationRoot, ModelRequest, ModelResponse, OperationId,
    PreparedCallRecord, Provenance, ProviderOutcome, ReconstructiveComponent, RoundDecision,
    RuntimeLifecycle, RuntimeModelAuthority, RuntimeOperationLedger, RuntimeWorkingRoot,
    SessionStoreError, ValidatedRequestPlan, ValidationMode, WorkingProjection,
};
use crate::DurableOperationRecord;
use crate::runtime::operation_record::ResponseProvenance;

/// Rebuilds the plan a continuation frame's provider response was validated
/// under, from the prepared call that dispatched it.
///
/// A plan digest binds the freshness-sensitive descriptor binding, and a
/// re-resolution or a fresh reopen observes the descriptor afresh: neither the
/// checkpoint's configuration (kept from creation) nor a running driver's can
/// recompute it. The frame is bound instead to the provider operation's
/// recorded prepared call: its plan digest and request must be the recorded
/// ones, and the record's authority evidence must carry the plan's descriptor
/// binding. `configuration` (the checkpoint's, or the driver's) is checked only
/// through what does not age: the selected and effective identities, which
/// carry the semantic descriptor binding, the account and credential
/// authority, and the descriptor's semantic axes and capability decisions.
pub(in crate::runtime) fn restore_frame_plan(
    configuration: &CompiledProviderConfiguration,
    manifest: &DriverState,
    provider_operation: OperationId,
    provider_request: &ModelRequest,
    provider_plan_digest: Digest,
) -> Result<ValidatedRequestPlan, AgentError> {
    let corrupt = || AgentError::from_store(SessionStoreError::corrupt());
    let record = manifest
        .ledger()
        .operation(provider_operation.0)
        .ok_or_else(corrupt)?;
    if !matches!(record.kind(), DurableOperationKind::Provider { .. }) {
        return Err(corrupt());
    }
    let prepared: PreparedCallRecord =
        serde_json::from_slice(record.request().bytes()).map_err(|_| corrupt())?;
    let projection = prepared.projection();
    let evidence = prepared.authority_evidence();
    let stable = configuration.effective().authority();
    if projection.plan() != provider_plan_digest
        || projection.selected_provider_configuration_id() != configuration.selected_identity()
        || projection.effective_provider_configuration_id() != configuration.effective_identity()
        || evidence.account_binding() != stable.account_binding()
        || evidence.credential_authority_binding() != stable.credential_authority_binding()
    {
        return Err(corrupt());
    }
    let plan = prepared
        .restore_plan(
            configuration.effective().descriptor(),
            provider_request.clone(),
            ValidationMode::Strict,
        )
        .map_err(|_| corrupt())?;
    if plan.digest() != provider_plan_digest || plan.request() != provider_request {
        return Err(corrupt());
    }
    Ok(plan)
}

pub(super) fn validate_hosted_frame(
    manifest: &DriverState,
    root: &ContinuationRoot,
    provider_request: &ModelRequest,
    provider_plan_digest: Digest,
    provider_response: &ModelResponse,
    attempt_id: AttemptId,
    provider_operation: OperationId,
    decision: &RoundDecision,
    working: &WorkingProjection,
    model_admission_reference: &ContinuationBindingReference,
    policy_reference: &ContinuationBindingReference,
) -> Result<bool, AgentError> {
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::Turn { turn_id, .. },
        ..
    } = manifest.lifecycle()
    else {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    };
    if root.turn_id != *turn_id
        || provider_response.provider_state().is_none()
        || provider_response.plan_digest() != provider_plan_digest
        || working != &WorkingProjection::default()
        || *model_admission_reference
            != ContinuationBindingReference::from(manifest.binding().admission().reference())
        || *policy_reference != ContinuationBindingReference::from(manifest.tools().policy())
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let command = manifest
        .ledger()
        .commands()
        .into_iter()
        .find(|record| record.command_id() == root.command_id)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let root_operation = manifest
        .ledger()
        .operation(root.operation_id.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if command.turn_id() != Some(*turn_id)
        || command.binding() != root.binding
        || command.disposition() != DurableCommandDisposition::Accepted
        || !matches!(root_operation.kind(), DurableOperationKind::Command { turn_id: Some(id) } if id == turn_id)
        || !matches!(root_operation.state(), DurableOperationState::Dispatched)
        || root_operation.request().bytes() != command.command_component().bytes()
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let plan = restore_frame_plan(
        manifest.provider_configuration(),
        manifest,
        provider_operation,
        provider_request,
        provider_plan_digest,
    )?;
    if provider_response.validate_for_commit().is_err() {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let provider = manifest
        .ledger()
        .operation(provider_operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if !matches!(provider.kind(), DurableOperationKind::Provider { root: ModelOperationRoot::Turn(id), attempt_id: candidate } if id == turn_id && *candidate == attempt_id)
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    // A record that does not decode is typed integrity, never "no frame".
    let records_frame = |evidence: &ReconstructiveComponent| -> Result<bool, AgentError> {
        Ok(ProviderOutcome::decode(evidence)?.is_some_and(|outcome| {
            outcome.response() == Some(provider_response) && outcome.decision == *decision
        }))
    };
    let mut completed_frame = false;
    for transition in provider.transitions() {
        if let DurableOperationState::Completed(evidence) = transition.state() {
            completed_frame |= records_frame(evidence)?;
        }
    }
    let promoted = match provider.state() {
        DurableOperationState::Completed(evidence) if records_frame(evidence)? => false,
        DurableOperationState::Finalized(_) if completed_frame => true,
        _ => return Err(AgentError::from_store(SessionStoreError::corrupt())),
    };
    if promoted {
        let projection = manifest.canonical().projection();
        let committed = projection.items();
        let start = plan.request().input().items().len();
        let end = start
            .checked_add(provider_response.output().len())
            .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
        if end > committed.len()
            || committed
                .iter()
                .take(start)
                .ne(plan.request().input().items().iter())
            || committed
                .iter()
                .skip(start)
                .take(provider_response.output().len())
                .ne(provider_response.output())
            || manifest.provider_state() != provider_response.provider_state()
        {
            return Err(AgentError::from_store(SessionStoreError::corrupt()));
        }
    }
    Ok(promoted)
}

#[cfg(test)]
pub(in crate::runtime) fn previous_response_metadata(
    ledger: &RuntimeOperationLedger,
    plan: &ValidatedRequestPlan,
    authority: &RuntimeModelAuthority,
) -> Option<plakous_model::ModelResponseMetadata> {
    previous_response(ledger, plan, authority)
        .ok()
        .flatten()
        .map(|(metadata, _)| metadata)
}

/// The runtime-proven provider response whose output is the newest assistant
/// item of `plan`: its metadata and its provider response id.
///
/// # Errors
///
/// A provider record whose outcome does not decode is typed integrity.
pub(in crate::runtime) fn previous_response(
    ledger: &RuntimeOperationLedger,
    plan: &ValidatedRequestPlan,
    authority: &RuntimeModelAuthority,
) -> Result<Option<(plakous_model::ModelResponseMetadata, Option<String>)>, AgentError> {
    let mut responses = Vec::new();
    for operation in ledger.operation_entries() {
        if !matches!(
            operation.state(),
            DurableOperationState::Completed(_) | DurableOperationState::Finalized(_)
        ) {
            continue;
        }
        if let Some(response) = operation.response_provenance()? {
            responses.push((operation.record(), response));
        }
    }
    Ok(proven_previous_response(&responses, plan, authority))
}

/// [`previous_response`] over the responses committed provider records hold.
fn proven_previous_response(
    responses: &[(&DurableOperationRecord, &ResponseProvenance)],
    plan: &ValidatedRequestPlan,
    authority: &RuntimeModelAuthority,
) -> Option<(plakous_model::ModelResponseMetadata, Option<String>)> {
    if plan.binding_digest() != authority.descriptor_binding() {
        return None;
    }
    let latest = plan
        .request()
        .input()
        .items()
        .into_iter()
        .filter(|item| item.actor() == Actor::Assistant)
        .last()?;
    if latest.provenance() != Provenance::ModelOutput {
        return None;
    }
    let mut matched = None;
    for (record, response) in responses {
        if !response.output_ids.contains(&latest.id()) {
            continue;
        }
        // Two operations claiming the same canonical identity are not provenance.
        if matched.is_some() {
            return None;
        }
        let prepared: PreparedCallRecord = serde_json::from_slice(record.request().bytes()).ok()?;
        let source = prepared.authority_evidence();
        // The sealed effective configuration binds the stable descriptor semantics.
        // Comparing historical freshness timestamps would lose attribution on reopen;
        // the current plan still requires its exact fresh descriptor above.
        if response.plan_digest != prepared.projection().plan()
            || source.account_binding() != authority.account_binding()
            || source.credential_authority_binding() != authority.credential_authority_binding()
            || prepared.projection().selected_provider_configuration_id()
                != plan.request().selected_provider_configuration_id()
            || prepared.projection().effective_provider_configuration_id()
                != plan.request().effective_provider_configuration_id()
        {
            return None;
        }
        matched = Some((response.metadata.clone(), response.response_id.clone()));
    }
    matched
}
