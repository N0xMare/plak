//! Completed paid-fold evidence is not proof that the fold was applied.

use super::{
    AgentError, CheckpointId, DurableOperationKind, DurableOperationState,
    DurableOperationTransition, ModelOperationRoot, OperationId, RuntimeOperationLedger,
    SessionStoreError, TurnId, replay, runtime_manifest_error,
};
use crate::runtime::compaction::residency;
use crate::runtime::operation_record::typed::{CompactionClose, Publication, compaction_close};

/// Open compactions are already outstanding obligations. A committed one only
/// explains why the turn stopped between requests; it must never run again.
pub(super) fn committed_since_round(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
    root: OperationId,
) -> bool {
    let anchor = replay::newest_round(ledger, turn_id)
        .map_or(root.0, crate::DurableOperationRecord::operation_id);
    let records = ledger.operations();
    records.iter().any(|record| {
        let DurableOperationKind::Compaction { workflow_id } = record.kind() else {
            return false;
        };
        let DurableOperationState::Finalized(evidence) = record.state() else {
            return false;
        };
        if record.operation_id() <= anchor {
            return false;
        }
        match compaction_close(evidence.bytes(), *workflow_id) {
            Ok(CompactionClose::Published(Publication::Placeholders(_))) => true,
            Ok(CompactionClose::Published(Publication::Residency(_))) => {
                residency::record::is_publication(record, *workflow_id)
            }
            Ok(CompactionClose::Published(Publication::Summary(publication))) => {
                publication.version == 1
                    && publication.workflow_id == *workflow_id
                    && records.iter().any(|provider| {
                        matches!(provider.kind(), DurableOperationKind::Provider {
                            root: ModelOperationRoot::SessionWorkflow(bound), ..
                        } if bound == workflow_id)
                            && provider.is_folded()
                    })
            }
            _ => false,
        }
    })
}

pub(super) fn finalize_completed_fold(
    ledger: &RuntimeOperationLedger,
    operation: OperationId,
    checkpoint_id: CheckpointId,
) -> Result<Option<RuntimeOperationLedger>, AgentError> {
    let record = ledger
        .operation(operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let DurableOperationState::Completed(evidence) = record.state() else {
        return Ok(None);
    };
    if !matches!(
        record.kind(),
        DurableOperationKind::Compaction { .. }
            | DurableOperationKind::Provider {
                root: ModelOperationRoot::SessionWorkflow(_),
                ..
            }
    ) {
        return Ok(None);
    }
    ledger
        .transition_operation(
            operation.0,
            DurableOperationTransition::new(
                checkpoint_id,
                DurableOperationState::Finalized(evidence.clone()),
            ),
        )
        .map(Some)
        .map_err(runtime_manifest_error)
}

#[cfg(test)]
mod tests;
