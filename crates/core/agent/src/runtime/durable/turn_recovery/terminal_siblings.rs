//! Exact sibling settlement under an already-recorded root terminal.

use super::{
    AgentError, DriverState, DurableOperationKind, OperationId, RecoveryAction, RecoveryObligation,
    RecoveryObligationKind, RuntimeLifecycle, RuntimeOperationLedger, SessionStoreError,
    close_as_unobserved,
};
use crate::runtime::LedgerOperation;
use crate::runtime::operation_record::OperationClass;

/// Whether a sibling under a recorded root terminal is uncertain work its
/// obligation lets the terminal close as unobserved.
pub(super) fn is_uncertain(record: &LedgerOperation, obligation: &RecoveryObligation) -> bool {
    let expected = match record.kind() {
        DurableOperationKind::Provider { .. } => (
            RecoveryObligationKind::ProviderAttempt,
            RecoveryAction::ProviderEvidenceRequired,
        ),
        DurableOperationKind::Effect { .. } => (
            RecoveryObligationKind::Effect,
            RecoveryAction::EffectEvidenceRequired,
        ),
        DurableOperationKind::ProcessSession { .. } => (
            RecoveryObligationKind::ProcessSession,
            RecoveryAction::EffectEvidenceRequired,
        ),
        _ => return false,
    };
    (obligation.kind(), obligation.action()) == expected
        && matches!(
            record.class(),
            OperationClass::Dispatched | OperationClass::Claimed | OperationClass::Unresolved
        )
}

pub(super) fn settle_uncertain(
    source: &DriverState,
    ledger: &RuntimeOperationLedger,
    operation: OperationId,
) -> Result<Option<RuntimeOperationLedger>, AgentError> {
    let RuntimeLifecycle::Working { obligations, .. } = source.lifecycle() else {
        return Ok(None);
    };
    let obligation = obligations
        .iter()
        .find(|item| item.operation_id() == operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    let record = ledger
        .operation(operation.0)
        .ok_or_else(|| AgentError::from_store(SessionStoreError::corrupt()))?;
    if !is_uncertain(record, obligation) {
        return Ok(None);
    }
    close_as_unobserved(ledger, operation, true).map(Some)
}
