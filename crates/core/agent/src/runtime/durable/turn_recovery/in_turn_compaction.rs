//! Completed paid-fold evidence is not proof that the fold was applied.

use super::{
    AgentError, DurableOperationKind, ModelOperationRoot, OperationId, RuntimeOperationLedger,
    SessionStoreError, TurnId, replay, runtime_manifest_error,
};
use crate::runtime::compaction::residency;
use crate::runtime::operation_record::kept_fold;
use crate::runtime::operation_record::typed::{CompactionClose, Publication};

/// Open compactions are already outstanding obligations. A committed one only
/// explains why the turn stopped between requests; it must never run again.
pub(super) fn committed_since_round(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
    root: OperationId,
) -> bool {
    let anchor = replay::newest_round(ledger, turn_id)
        .map_or(root.0, crate::runtime::LedgerOperation::operation_id);
    let records = ledger.operations();
    records.iter().any(|record| {
        let DurableOperationKind::Compaction { workflow_id } = record.kind() else {
            return false;
        };
        if !record.is_folded() || record.operation_id() <= anchor {
            return false;
        }
        let close = record
            .operation()
            .as_workflow()
            .and_then(|workflow| workflow.close());
        match close {
            Some(CompactionClose::Published(publication)) if !publication.admits(*workflow_id) => {
                false
            }
            Some(CompactionClose::Published(Publication::Placeholders(_))) => true,
            Some(CompactionClose::Published(Publication::Residency(_))) => {
                residency::record::is_publication(record, *workflow_id)
            }
            Some(CompactionClose::Published(Publication::Summary(publication))) => {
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
) -> Result<Option<RuntimeOperationLedger>, AgentError> {
    let record = ledger
        .operation(operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if !record.completed() {
        return Ok(None);
    }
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
        .advance(operation.0, [kept_fold(record)?])
        .map(Some)
        .map_err(runtime_manifest_error)
}

#[cfg(test)]
mod tests;
