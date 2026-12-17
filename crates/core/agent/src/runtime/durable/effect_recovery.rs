//! Operator effect evidence for one durable obligation.

use crate::manifest::require_recoverable;
use crate::runtime::ToolExecutionResult;
use crate::runtime::checkpoint::candidate::SuccessorFacts;
use crate::runtime::checkpoint::identity::history_segment_kind;
use crate::runtime::checkpoint::io::{StoreCallError, StorePhase, store_call};
use crate::runtime::checkpoint::owner::{CheckpointOwner, DurableBranchFacts};
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::execution::canonicalize_tool_execution;
use crate::runtime::driver::{DurableEffectIntentEnvelope, DurableUndispatchedToolRequest};
use crate::runtime::durable::branch::validate_session_operation_id;
use crate::runtime::durable::turn_recovery::recovery_telemetry;
use crate::runtime::durable::{
    DurableEffectEvidenceIdentity, DurableEffectEvidenceRecoveryOutcome,
    DurableEffectEvidenceRecoveryRequest, DurableSessionAddress, DurableSessionRuntime,
    EffectEvidencePreparation,
};
use crate::runtime::operation_record::{
    completed_tool_outcome_component, operation_kind_turn_id, working_lifecycle,
};
use crate::runtime::terminal::finalized_operation_evidence;
use crate::session::row_store::{RowTarget, RowsAt, RowsRead};
use crate::session::rows::SessionState;
use crate::{
    AgentError, AgentErrorKind, CheckpointId, DriverState, DurableOperationKind,
    DurableOperationRecord, DurableOperationState, DurableOperationTransition, RecoveryAction,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot, SessionStoreError,
    StoreAdmission,
};
use plakous_model::{
    Digest, DigestDomain, EntryId, HistorySegment, ToolCallBlock, ToolResultBlock, ToolResultKind,
};
use plakous_tools::{
    FrozenToolRegistryDescriptor, TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION,
    TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION, ToolExecutorId, ToolOutcome, ToolOutcomeKind,
};
use std::sync::Arc;

impl DurableSessionRuntime {
    /// Finalizes one exact Working effect from caller-supplied terminal evidence.
    ///
    /// The driver validates the original claim/dispatch evidence and executor
    /// identity, then completes that same effect without executing the tool.
    /// Identical evidence returns the first committed target. Conflicting
    /// evidence leaves the caller turn `RecoveryRequired` and never mints a
    /// replacement effect identity.
    #[doc(hidden)]
    pub async fn recover_effect_evidence(
        &self,
        request: DurableEffectEvidenceRecoveryRequest,
    ) -> Result<DurableEffectEvidenceRecoveryOutcome, AgentError> {
        let identity = DurableEffectEvidenceIdentity::new(&request)?;
        let source = identity.source;
        let target = DurableSessionAddress::new(
            source.session_id,
            source.branch_id,
            identity.evidence_checkpoint,
        );
        let rows = store_call(
            StorePhase::LoadBranch,
            self.store_timeouts.operation,
            self.store.open(source.session_id),
        )
        .await
        .map_err(StoreCallError::into_agent)?;
        if rows.session.session != source.session_id
            || rows.session.durability != self.durability
            || rows.session.state != SessionState::Live
        {
            return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
        }
        if rows.session.head.checkpoint != source.checkpoint_id {
            // The derived target binds the exact source, including the branch
            // and operation. A retry can read it even after the root closed.
            let retained = store_call(
                StorePhase::LoadBranch,
                self.store_timeouts.operation,
                self.store.rows_at(RowsRead {
                    session: source.session_id,
                    at: identity.evidence_checkpoint,
                    target: RowTarget::Call(identity.recovery_operation),
                }),
            )
            .await;
            match retained {
                Ok(RowsAt::Call(phases)) => {
                    let record = RuntimeOperationLedger::call_from_rows(&phases)?;
                    validate_retained_effect(&record, identity, &request)?;
                }
                Ok(RowsAt::Terminal(_)) => {
                    return Err(AgentError::from_store(SessionStoreError::corrupt()));
                }
                Err(StoreCallError::Store(SessionStoreError::NotFound)) => {
                    return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
                }
                Err(error) => return Err(error.into_agent()),
            }
            return Ok(DurableEffectEvidenceRecoveryOutcome::Finalized { source, target });
        }
        if rows.session.branch != source.branch_id {
            return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
        }
        let checkpoint = Arc::new(DriverState::from_rows(&rows)?);
        require_recoverable(&checkpoint).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Session,
                "effect-evidence recovery scope is not recoverable by this build",
            )
        })?;
        match prepare_effect_evidence_publication(&checkpoint, identity, &request)? {
            EffectEvidencePreparation::NotRequired => {
                Ok(DurableEffectEvidenceRecoveryOutcome::NotRequired(source))
            }
            EffectEvidencePreparation::Conflict => Ok(
                DurableEffectEvidenceRecoveryOutcome::RecoveryRequired(source),
            ),
            EffectEvidencePreparation::Publish {
                history,
                ledger,
                lifecycle,
            } => {
                let branch = DurableBranchFacts::new(
                    Arc::clone(&self.store),
                    rows.session.head,
                    self.store_timeouts,
                );
                let mut owner = CheckpointOwner::for_recovery(Arc::clone(&checkpoint), branch);
                owner
                    .publish(
                        SuccessorFacts {
                            checkpoint_id: identity.evidence_checkpoint,
                            lifecycle,
                            history,
                            ledger,
                            jobs: checkpoint.jobs().clone(),
                            named_state: checkpoint.named_state().clone(),
                            context: checkpoint.canonical().context().retained_for_exact_resume(),
                            family: checkpoint.provider_state().cloned(),
                        },
                        &recovery_telemetry(&checkpoint)?,
                        StoreAdmission::Recovery,
                    )
                    .await?;
                Ok(DurableEffectEvidenceRecoveryOutcome::Finalized { source, target })
            }
        }
    }
}

impl DurableEffectEvidenceRecoveryRequest {
    /// Binds one retry-stable operation to an exact Working effect obligation.
    ///
    /// # Errors
    ///
    /// Returns invalid input when the operation identity is not bounded and canonical.
    pub fn new(
        operation_id: impl Into<String>,
        source: DurableSessionAddress,
        recovery_operation: u64,
        claim_digest: Option<Digest>,
        dispatched: bool,
        executor: ToolExecutorId,
        outcome: ToolOutcome,
    ) -> Result<Self, AgentError> {
        let operation_id = operation_id.into();
        validate_session_operation_id(&operation_id)?;
        if recovery_operation == 0 {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "effect recovery operation identity is missing",
            ));
        }
        if matches!(outcome.kind(), ToolOutcomeKind::OutcomeUnknown) {
            return Err(AgentError::new(
                AgentErrorKind::InvalidInput,
                "effect recovery requires a canonical terminal tool outcome",
            ));
        }
        Ok(Self {
            operation_id,
            source,
            recovery_operation,
            claim_digest,
            dispatched,
            executor,
            outcome,
        })
    }

    /// Returns the retry-stable caller operation identity.
    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.operation_id
    }

    /// Returns the exact unchanged `RecoveryRequired` source.
    #[must_use]
    pub const fn source(&self) -> DurableSessionAddress {
        self.source
    }
}

impl DurableEffectEvidenceIdentity {
    pub(in crate::runtime) fn new(
        request: &DurableEffectEvidenceRecoveryRequest,
    ) -> Result<Self, AgentError> {
        let source = request.source();
        let workflow = Digest::sha256(
            DigestDomain::EffectReconciliation,
            1,
            &[
                b"plakous-agent/effect-evidence-recovery-workflow-v1",
                request.operation_id().as_bytes(),
                source.session_id.as_uuid().as_bytes(),
                source.branch_id.as_uuid().as_bytes(),
                source.checkpoint_id.as_uuid().as_bytes(),
                &request.recovery_operation.to_be_bytes(),
            ],
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Identity,
                "effect-evidence recovery identity failed",
            )
        })?;
        Ok(Self {
            source,
            recovery_operation: request.recovery_operation,
            workflow,
            evidence_checkpoint: effect_evidence_checkpoint_id(workflow, b"finalized-effect")?,
        })
    }
}

fn effect_evidence_checkpoint_id(
    workflow: Digest,
    role: &[u8],
) -> Result<CheckpointId, AgentError> {
    let digest = Digest::sha256(
        DigestDomain::EffectReconciliation,
        1,
        &[
            b"plakous-agent/effect-evidence-recovery-derived-id-v1",
            workflow.bytes(),
            role,
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Identity,
            "effect-evidence recovery identity failed",
        )
    })?;
    derived_uuid_checkpoint(digest)
}

fn effect_evidence_entry_id(workflow: Digest) -> Result<EntryId, AgentError> {
    let digest = Digest::sha256(
        DigestDomain::EffectReconciliation,
        1,
        &[
            b"plakous-agent/effect-evidence-recovery-entry-v1",
            workflow.bytes(),
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Identity,
            "effect-evidence recovery identity failed",
        )
    })?;
    let bytes = crate::derived_id::bytes(digest);
    EntryId::try_from(uuid::Uuid::from_bytes(bytes))
        .map_err(|error| AgentError::from_identity(&error))
}

fn derived_uuid_checkpoint(digest: Digest) -> Result<CheckpointId, AgentError> {
    let bytes = crate::derived_id::bytes(digest);
    CheckpointId::try_from(uuid::Uuid::from_bytes(bytes))
        .map_err(|error| AgentError::from_identity(&error))
}

fn prepare_effect_evidence_publication(
    checkpoint: &DriverState,
    identity: DurableEffectEvidenceIdentity,
    request: &DurableEffectEvidenceRecoveryRequest,
) -> Result<EffectEvidencePreparation, AgentError> {
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::Turn { turn_id, .. },
        ..
    } = checkpoint.lifecycle()
    else {
        return Ok(EffectEvidencePreparation::NotRequired);
    };
    let Some(record) = checkpoint.ledger().operation(identity.recovery_operation) else {
        return Ok(EffectEvidencePreparation::Conflict);
    };
    if !matches!(record.kind(), DurableOperationKind::Effect { .. }) {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    if operation_kind_turn_id(record.kind()) != Some(*turn_id) {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    match record.state() {
        DurableOperationState::Prepared
        | DurableOperationState::Claimed(_)
        | DurableOperationState::Dispatched
        | DurableOperationState::OutcomeUnknown(_) => {}
        _ => return Ok(EffectEvidencePreparation::Conflict),
    }
    if !effect_obligation_is_evidence_required(checkpoint.lifecycle(), identity.recovery_operation)
    {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    if !effect_evidence_matches_ledger(record, request.claim_digest, request.dispatched) {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    let decoded = decode_effect_call(record)?;
    if matches!(decoded, EffectRequest::Undispatched(_)) {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    let call = decoded.call();
    if !effect_executor_matches(checkpoint, call, &request.executor)? {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    if matches!(request.outcome.kind(), ToolOutcomeKind::Success) && !request.dispatched {
        return Ok(EffectEvidencePreparation::Conflict);
    }
    let result_entry_id = effect_evidence_entry_id(identity.workflow)?;
    let execution = terminal_tool_execution(call, request)?;
    let completed = completed_tool_outcome_component(&Ok(execution.clone()), result_entry_id)?;
    let item = canonicalize_tool_execution(
        result_entry_id,
        execution,
        &mut crate::runtime::observation::budget::ObservationBudget::default(),
    )?;
    let kind = history_segment_kind(std::slice::from_ref(&item));
    let history = checkpoint
        .canonical()
        .history()
        .append(HistorySegment::new(kind, vec![item]).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "canonical history rejected recovered tool evidence",
            )
        })?)
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "canonical history rejected recovered tool evidence",
            )
        })?;
    let mut ledger = checkpoint.ledger().clone();
    let checkpoint_id = identity.evidence_checkpoint;
    if matches!(
        record.state(),
        DurableOperationState::Prepared | DurableOperationState::Claimed(_)
    ) && request.dispatched
    {
        ledger = ledger
            .transition_operation(
                identity.recovery_operation,
                DurableOperationTransition::new(checkpoint_id, DurableOperationState::Dispatched),
            )
            .map_err(runtime_manifest_error)?;
    }
    let terminal = if request.dispatched {
        DurableOperationState::Completed(completed.clone())
    } else {
        DurableOperationState::ProvenNotDispatched(completed.clone())
    };
    ledger = ledger
        .transition_operation(
            identity.recovery_operation,
            DurableOperationTransition::new(checkpoint_id, terminal),
        )
        .map_err(runtime_manifest_error)?;
    let finalized = finalized_operation_evidence(&completed, checkpoint_id, history.identity())?;
    ledger = ledger
        .transition_operation(
            identity.recovery_operation,
            DurableOperationTransition::new(
                checkpoint_id,
                DurableOperationState::Finalized(finalized),
            ),
        )
        .map_err(runtime_manifest_error)?;
    let lifecycle = working_lifecycle(*turn_id, &ledger)?;
    Ok(EffectEvidencePreparation::Publish {
        history,
        ledger,
        lifecycle,
    })
}

fn effect_obligation_is_evidence_required(lifecycle: &RuntimeLifecycle, operation_id: u64) -> bool {
    let RuntimeLifecycle::Working { obligations, .. } = lifecycle else {
        return false;
    };
    obligations.iter().any(|obligation| {
        obligation.operation_id() == operation_id
            && obligation.action() == RecoveryAction::EffectEvidenceRequired
    })
}

fn recorded_claim(record: &DurableOperationRecord) -> Option<Digest> {
    record.transitions().iter().rev().find_map(|transition| {
        if let DurableOperationState::Claimed(evidence) = transition.state() {
            Some(evidence.integrity())
        } else {
            None
        }
    })
}

fn effect_evidence_matches_ledger(
    record: &DurableOperationRecord,
    claim_digest: Option<Digest>,
    dispatched: bool,
) -> bool {
    let prior_claim = recorded_claim(record);
    match record.state() {
        DurableOperationState::Prepared => claim_digest.is_none() && prior_claim.is_none(),
        DurableOperationState::Claimed(evidence) => Some(evidence.integrity()) == claim_digest,
        DurableOperationState::Dispatched | DurableOperationState::OutcomeUnknown(_) => {
            dispatched && prior_claim == claim_digest
        }
        _ => false,
    }
}

pub(in crate::runtime) enum EffectRequest {
    Read(ToolCallBlock),
    Mutating(ToolCallBlock),
    Undispatched(ToolCallBlock),
}

impl EffectRequest {
    pub(in crate::runtime) fn call(&self) -> &ToolCallBlock {
        match self {
            Self::Read(call) | Self::Mutating(call) | Self::Undispatched(call) => call,
        }
    }

    pub(in crate::runtime) fn into_call(self) -> ToolCallBlock {
        match self {
            Self::Read(call) | Self::Mutating(call) | Self::Undispatched(call) => call,
        }
    }
}

pub(in crate::runtime) fn decode_effect_call(
    record: &DurableOperationRecord,
) -> Result<EffectRequest, AgentError> {
    if let Ok(envelope) =
        serde_json::from_slice::<DurableEffectIntentEnvelope>(record.request().bytes())
    {
        return Ok(EffectRequest::Mutating(envelope.call));
    }
    serde_json::from_slice::<(Digest, ToolCallBlock)>(record.request().bytes())
        .map(|(_, call)| EffectRequest::Read(call))
        .or_else(|_| {
            serde_json::from_slice::<DurableUndispatchedToolRequest>(record.request().bytes())
                .and_then(|(tag, _, call, _, _)| {
                    if tag == "proven-not-dispatched-tool-v1" {
                        Ok(EffectRequest::Undispatched(call))
                    } else {
                        Err(serde::de::Error::custom(
                            "unsupported undispatched request tag",
                        ))
                    }
                })
        })
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Session,
                "effect operation request could not be reconstructed",
            )
        })
}

fn effect_executor_matches(
    manifest: &DriverState,
    call: &ToolCallBlock,
    executor: &ToolExecutorId,
) -> Result<bool, AgentError> {
    let component = manifest.tools().registry();
    let descriptor = match component.codec_revision() {
        TOOL_REGISTRY_DESCRIPTOR_CODEC_REVISION => {
            FrozenToolRegistryDescriptor::decode_v1(component.bytes())
        }
        TOOL_REGISTRY_DESCRIPTOR_V2_CODEC_REVISION => {
            FrozenToolRegistryDescriptor::decode_v2(component.bytes())
        }
        _ => {
            return Err(AgentError::new(
                AgentErrorKind::Session,
                "durable tool registry codec is unsupported",
            ));
        }
    }
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Session,
            "durable tool registry is unsupported or corrupt",
        )
    })?;
    Ok(descriptor
        .executor_id_for_name(call.canonical_name())
        .as_ref()
        == Some(executor))
}

fn terminal_tool_execution(
    call: &ToolCallBlock,
    request: &DurableEffectEvidenceRecoveryRequest,
) -> Result<ToolExecutionResult, AgentError> {
    let kind = match request.outcome.kind() {
        ToolOutcomeKind::Success => ToolResultKind::Success,
        _ => ToolResultKind::Failure,
    };
    let result = ToolResultBlock::new(
        call.call_id(),
        call.owner().clone(),
        kind,
        request.outcome.parts().to_vec(),
        call.correlation().clone(),
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::InvalidInput,
            "canonical tool outcome could not be reconstructed",
        )
    })?;
    Ok(ToolExecutionResult::new(result, request.dispatched)
        .with_presentation_subject(request.outcome.presentation_subject().map(str::to_owned)))
}

fn validate_retained_effect(
    record: &DurableOperationRecord,
    identity: DurableEffectEvidenceIdentity,
    request: &DurableEffectEvidenceRecoveryRequest,
) -> Result<(), AgentError> {
    if !matches!(record.kind(), DurableOperationKind::Effect { .. })
        || record.operation_id() != identity.recovery_operation
        || record
            .transitions()
            .last()
            .is_none_or(|last| last.checkpoint_id() != identity.evidence_checkpoint)
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    // The settlement is immutable. Folding it into history is separate
    // progress metadata, not a sixth call phase.
    let (DurableOperationState::Completed(evidence)
    | DurableOperationState::ProvenNotDispatched(evidence)) = record.state()
    else {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    };
    let decoded = decode_effect_call(record)?;
    if matches!(decoded, EffectRequest::Undispatched(_))
        || recorded_claim(record) != request.claim_digest
    {
        return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
    }
    let expected = terminal_tool_execution(decoded.call(), request)?;
    let (tag, entry, execution): (String, EntryId, ToolExecutionResult) =
        serde_json::from_slice(evidence.bytes())
            .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    if entry != effect_evidence_entry_id(identity.workflow)? {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    if !retained_evidence_matches(&tag, &execution, &expected) {
        return Err(AgentError::from_store(SessionStoreError::IdentityConflict));
    }
    Ok(())
}

/// The tag a completed tool outcome is retained under.
const COMPLETED_TOOL_OUTCOME_TAG: &str = "completed-tool-outcome-v1";

/// Whether the evidence a prior commit retained is the outcome now presented.
///
/// The tag is checked with the two fields because a decodable tuple under a
/// different tag is not this record; treating it as one would let unrelated
/// retained bytes stand in for a tool outcome. The host-only presentation
/// subject is deliberately not compared: recovery copies it onto the
/// reconstructed execution when the request carries one, but a subject that
/// differs, or that an older commit omitted, is not an evidence conflict.
fn retained_evidence_matches(
    tag: &str,
    retained: &ToolExecutionResult,
    expected: &ToolExecutionResult,
) -> bool {
    tag == COMPLETED_TOOL_OUTCOME_TAG
        && retained.result == expected.result
        && retained.dispatched == expected.dispatched
}

#[cfg(test)]
mod tests;
