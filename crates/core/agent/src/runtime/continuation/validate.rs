use super::{
    Actor, AgentError, CompiledProviderConfiguration, Digest, DriverState, DurableOperationKind,
    DurableOperationState, ModelRequest, OperationId, Provenance, RuntimeModelAuthority,
    RuntimeOperationLedger, SessionStoreError, ValidatedRequestPlan, ValidationMode,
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
    let prepared = record.prepared().ok_or_else(corrupt)?;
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
        let prepared = record.prepared()?;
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
