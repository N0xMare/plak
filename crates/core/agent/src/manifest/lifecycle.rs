//! Recovery obligations, the runtime lifecycle, and their validation against
//! the operation ledger.

#![allow(
    clippy::wildcard_imports,
    reason = "a split of the manifest module that shares its vocabulary"
)]

use super::*;

/// Closed unresolved-obligation class.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum RecoveryObligationKind {
    /// Command acknowledgement or safe-point handoff.
    Command,
    /// Provider physical attempt.
    ProviderAttempt,
    /// Pending pre-dispatch effect decision.
    EffectDecision,
    /// Tool effect.
    Effect,
    /// Direct-host process lifetime whose original owner cannot be restored.
    ProcessSession,
    /// High-level durable compaction workflow.
    Compaction,
}

/// Closed fail-closed recovery action.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum RecoveryAction {
    /// Obtain exact provider-owned attempt evidence.
    ProviderEvidenceRequired,
    /// Obtain exact executor/external effect evidence.
    EffectEvidenceRequired,
    /// Restore one exact still-pending pre-dispatch effect decision.
    RestoreEffectDecision,
    /// Terminalize only after exact non-dispatch evidence.
    ProvenNotDispatched,
    /// Fold already-proven evidence and commit a terminal checkpoint.
    FinalizationRequired,
}

/// The recovery handler one obligation needs: its kind and its sole action.
///
/// Instance identities are deliberately absent; the obligation binds the
/// signature to its persisted operation.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct RecoveryHandlerSignature {
    pub(super) kind: RecoveryObligationKind,
    pub(super) action: RecoveryAction,
}

impl RecoveryHandlerSignature {
    /// Creates an exact recovery-handler signature.
    #[must_use]
    pub const fn new(kind: RecoveryObligationKind, action: RecoveryAction) -> Self {
        Self { kind, action }
    }

    /// Returns the unresolved obligation class.
    #[must_use]
    pub const fn kind(self) -> RecoveryObligationKind {
        self.kind
    }

    /// Returns the sole permitted recovery action.
    #[must_use]
    pub const fn action(self) -> RecoveryAction {
        self.action
    }
}

/// One recovery-only obligation bound to an exact ledger operation.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct RecoveryObligation {
    pub(super) operation_id: u64,
    pub(super) signature: RecoveryHandlerSignature,
}

impl RecoveryObligation {
    /// Creates one exact obligation scope.
    #[must_use]
    pub const fn new(operation_id: u64, signature: RecoveryHandlerSignature) -> Self {
        Self {
            operation_id,
            signature,
        }
    }

    /// Returns the exact operation identity.
    #[must_use]
    pub const fn operation_id(self) -> u64 {
        self.operation_id
    }

    /// Returns the obligation class.
    #[must_use]
    pub const fn kind(self) -> RecoveryObligationKind {
        self.signature.kind
    }

    /// Returns the sole permitted recovery action.
    #[must_use]
    pub const fn action(self) -> RecoveryAction {
        self.signature.action
    }

    /// Returns the release-static handler semantics for this instance.
    #[must_use]
    pub const fn signature(self) -> RecoveryHandlerSignature {
        self.signature
    }
}

/// Closed working-recovery phase. A recovery-scope row must match it exactly.
#[derive(
    Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub enum WorkingRecoveryPhase {
    /// Reconcile commands/attempts which may have crossed dispatch.
    DispatchEvidence,
    /// Reconcile decision or tool-effect outcome evidence.
    EffectReconciliation,
    /// Restore only an exact pre-dispatch effect decision capability.
    EffectDecision,
    /// Fold already proven outcomes into a terminal checkpoint.
    Finalization,
}

/// Quiescent or recovery-only working lifecycle authority.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum RuntimeLifecycle {
    /// A safe checkpoint may admit ordinary resume/fork/rebind after revalidation.
    Quiescent,
    /// Only exact reconciliation/terminalization of bound obligations is allowed.
    Working {
        /// Exact root plus only the progress legal for that root class.
        root: RuntimeWorkingRoot,
        /// Exact recovery phase; ordinary turn execution is never recreated.
        recovery_phase: WorkingRecoveryPhase,
        /// Complete unresolved recovery scopes.
        obligations: Vec<RecoveryObligation>,
    },
}

impl RuntimeLifecycle {
    /// Returns the checkpoint compatibility kind.
    #[must_use]
    pub const fn checkpoint_kind(&self) -> HeadKind {
        match self {
            Self::Quiescent => HeadKind::Quiescent,
            Self::Working { .. } => HeadKind::Working,
        }
    }

    /// Returns exact working recovery obligations.
    #[must_use]
    pub fn obligations(&self) -> &[RecoveryObligation] {
        match self {
            Self::Quiescent => &[],
            Self::Working { obligations, .. } => obligations,
        }
    }

    /// Returns the exact stable working operation root, when Working.
    #[must_use]
    pub const fn operation_root(&self) -> Option<RuntimeOperationRoot> {
        match self {
            Self::Quiescent => None,
            Self::Working { root, .. } => Some(root.operation_root()),
        }
    }
}

/// At the tool-group boundary, a Dispatched turn may host one compaction
/// `SessionWorkflow` (and its provider attempt) on the live head.
const fn compaction_workflow_may_join_turn(
    working: RuntimeOperationRoot,
    record_kind: &DurableOperationKind,
) -> bool {
    matches!(working, RuntimeOperationRoot::Turn(_))
        && matches!(
            record_kind,
            DurableOperationKind::Compaction { .. }
                | DurableOperationKind::Provider {
                    root: RuntimeOperationRoot::SessionWorkflow(_),
                    ..
                }
        )
}

pub(super) fn validate_lifecycle(
    lifecycle: &RuntimeLifecycle,
    canonical: &RuntimeCanonicalState,
    ledger: &RuntimeOperationLedger,
) -> Result<(), StateError> {
    validate_lifecycle_shape(lifecycle)?;
    if let (
        Some((counter_root, _)),
        RuntimeLifecycle::Working {
            root: RuntimeWorkingRoot::Turn { turn_id, .. },
            ..
        },
    ) = (ledger.retired_counter(), lifecycle)
        && counter_root != *turn_id
    {
        return Err(StateError::InvalidLedger);
    }
    match lifecycle {
        RuntimeLifecycle::Quiescent => {
            if !canonical.working.segments().is_empty() || ledger.unresolved_operation_count() != 0
            {
                return Err(StateError::InvalidLifecycle);
            }
        }
        RuntimeLifecycle::Working {
            root,
            recovery_phase,
            obligations,
        } => {
            if ledger.unresolved_operation_count() != obligations.len() {
                return Err(StateError::InvalidLifecycle);
            }
            for obligation in obligations {
                let record = ledger
                    .operation(obligation.operation_id)
                    .ok_or(StateError::InvalidLifecycle)?;
                let root_mismatch = record.kind().operation_root().is_some_and(|record_root| {
                    record_root != root.operation_root()
                        && !compaction_workflow_may_join_turn(root.operation_root(), record.kind())
                });
                let queued_predispatch_command =
                    record.is_command() && record.class() == OperationClass::Prepared;
                if record.kind().obligation_kind() != obligation.kind()
                    || (root_mismatch && !queued_predispatch_command)
                    || !recovery_phase_matches(*recovery_phase, *obligation)
                    || !recovery_action_matches(record, *obligation)
                {
                    return Err(StateError::InvalidLifecycle);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn validate_lifecycle_shape(lifecycle: &RuntimeLifecycle) -> Result<(), StateError> {
    let RuntimeLifecycle::Working {
        root, obligations, ..
    } = lifecycle
    else {
        return Ok(());
    };
    if matches!(root, RuntimeWorkingRoot::Turn { next_round: 0, .. })
        || obligations.is_empty()
        || obligations.len() > MAX_RUNTIME_RECORDS
    {
        return Err(StateError::InvalidLifecycle);
    }
    let operation_ids = obligations
        .iter()
        .map(|obligation| obligation.operation_id)
        .collect::<BTreeSet<_>>();
    if operation_ids.len() != obligations.len() || operation_ids.contains(&0) {
        return Err(StateError::InvalidLifecycle);
    }
    Ok(())
}

fn recovery_phase_matches(phase: WorkingRecoveryPhase, obligation: RecoveryObligation) -> bool {
    let action = obligation.action();
    matches!(
        (phase, action),
        (
            WorkingRecoveryPhase::DispatchEvidence,
            RecoveryAction::ProviderEvidenceRequired
                | RecoveryAction::ProvenNotDispatched
                | RecoveryAction::FinalizationRequired
        ) | (
            WorkingRecoveryPhase::EffectReconciliation,
            RecoveryAction::EffectEvidenceRequired
                | RecoveryAction::ProviderEvidenceRequired
                | RecoveryAction::ProvenNotDispatched
                | RecoveryAction::FinalizationRequired
        ) | (
            WorkingRecoveryPhase::Finalization,
            RecoveryAction::FinalizationRequired
        ) | (
            WorkingRecoveryPhase::EffectDecision,
            RecoveryAction::RestoreEffectDecision
                | RecoveryAction::ProvenNotDispatched
                | RecoveryAction::FinalizationRequired
        )
    )
}

fn recovery_action_matches(record: &LedgerOperation, obligation: RecoveryObligation) -> bool {
    use OperationClass as C;
    let class = record.class();
    let kind = record.kind();
    match obligation.action() {
        RecoveryAction::RestoreEffectDecision => {
            matches!(kind, DurableOperationKind::EffectDecision { .. })
                && class == C::DecisionRequired
        }
        RecoveryAction::ProviderEvidenceRequired => {
            matches!(
                kind,
                DurableOperationKind::Provider { .. } | DurableOperationKind::Compaction { .. }
            ) && matches!(class, C::Prepared | C::Dispatched | C::Unresolved)
        }
        RecoveryAction::EffectEvidenceRequired => {
            matches!(
                kind,
                DurableOperationKind::Effect { .. } | DurableOperationKind::ProcessSession { .. }
            ) && matches!(
                class,
                C::Prepared | C::Claimed | C::Dispatched | C::Unresolved
            )
        }
        RecoveryAction::ProvenNotDispatched => {
            !matches!(kind, DurableOperationKind::ProcessSession { .. }) && class == C::Prepared
        }
        RecoveryAction::FinalizationRequired => {
            class == C::Settled || (record.is_command() && class == C::Dispatched)
        }
    }
}
