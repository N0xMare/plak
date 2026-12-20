//! Recovery reads of recorded round decisions (spec 01 §5.5). Every reader
//! here reads the decision the live driver recorded on the turn's newest
//! round provider; none classifies a response, reads a finish reason or tool
//! call blocks, or reads history to decide what a round asked for.

use super::{DurableOperationKind, OperationId, RuntimeOperationLedger, TurnId, controls};
use crate::runtime::LedgerOperation;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::typed::PhaseKind;
use crate::runtime::operation_record::{ProviderOutcome, RoundDecision, provider_outcome};
use plakous_model::ModelOperationRoot;

/// T's newest round provider operation, P. A compaction's own provider
/// attempt is a compaction record, not a round.
pub(super) fn newest_round(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> Option<&LedgerOperation> {
    ledger
        .operations()
        .into_iter()
        .filter(|record| {
            matches!(record.kind(), DurableOperationKind::Provider {
                root: ModelOperationRoot::Turn(bound), ..
            } if *bound == turn_id)
        })
        .max_by_key(|record| record.operation_id())
}

/// P's recorded outcome in any terminal attempt state.
pub(super) fn newest_decision(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> Option<(&LedgerOperation, ProviderOutcome)> {
    let record = newest_round(ledger, turn_id)?;
    if !matches!(
        record.class(),
        OperationClass::Settled | OperationClass::Unresolved | OperationClass::Folded
    ) {
        return None;
    }
    provider_outcome(record).map(|outcome| (record, outcome))
}

/// P is `Completed` with a `ToolBatch` decision: the round asked the harness
/// for tools, and their exchange was never promoted.
pub(super) fn completed_tool_batch(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
) -> Option<plakous_model::AttemptId> {
    let (record, outcome) = newest_decision(ledger, turn_id)?;
    let DurableOperationKind::Provider { attempt_id, .. } = record.kind() else {
        return None;
    };
    (record.completed() && outcome.decision.tool_batch_budget().is_some()).then_some(*attempt_id)
}

/// The round boundary a dispatched root rests on when P is `Finalized` with
/// `ToolBatch` or `Continue` and nothing after it is open.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum RoundBoundary {
    /// A promoted tool exchange: `ToolRoundCompleted`.
    Tool,
    /// A promoted assistant continuation: the model-round wording.
    Model,
}

/// The finalized-round boundary of the closure table: root `R` dispatched, P
/// finalized with `ToolBatch` or `Continue`, and every other same-turn record
/// finalized, an accepted control, or (after a tool batch) a live process
/// session.
pub(in crate::runtime) fn closing_round_boundary(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
    root: OperationId,
) -> Option<RoundBoundary> {
    let records = ledger.operations();
    if !records.iter().any(|record| {
        record.operation_id() == root.0 && record.class() == OperationClass::Dispatched
    }) {
        return None;
    }
    let (provider, outcome) = newest_decision(ledger, turn_id)?;
    if !provider.is_folded() {
        return None;
    }
    let boundary = match outcome.decision {
        RoundDecision::ToolBatch(_) | RoundDecision::Epoch43ToolBatch => RoundBoundary::Tool,
        RoundDecision::Continue => RoundBoundary::Model,
        _ => return None,
    };
    let closed = records.iter().all(|record| {
        record.operation_id() == root.0
            || record.is_folded()
            || controls::same_turn_control(ledger, record, turn_id)
            || (boundary == RoundBoundary::Tool
                && record.turn() == Some(turn_id)
                && matches!(record.kind(), DurableOperationKind::ProcessSession { .. })
                && matches!(
                    record.class(),
                    OperationClass::Prepared | OperationClass::Dispatched
                ))
    });
    closed.then_some(boundary)
}

/// A retained earlier round, for a note that says so: a same-turn provider
/// `Finalized` with `ToolBatch` or `Continue`.
pub(super) fn retained_round(record: &LedgerOperation) -> bool {
    record.is_folded()
        && provider_outcome(record).is_some_and(|outcome| {
            outcome.decision.tool_batch_budget().is_some()
                || outcome.decision == RoundDecision::Continue
        })
}

/// A decision whose consequence was a later dispatch that never happened.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::runtime) enum UnsentDecision {
    /// Recovery consumed the unclaimed transmission.
    Unclaimed,
    /// A recovered continuation was never applied or sent.
    Continue,
    /// `RetryOutputLimit` or `RetryContentFilter`: the decided retry was not
    /// sent.
    Retry,
    /// `OverflowFold` with no compaction record: compaction did not start.
    Fold,
}

/// The decided-but-unsent rows of the closure table: root R dispatched, P
/// finalized with a retry decision or settled with an overflow-fold
/// decision, and nothing after P except same-turn accepted controls.
pub(in crate::runtime) fn unsent_decision(
    ledger: &RuntimeOperationLedger,
    turn_id: TurnId,
    root: OperationId,
) -> Option<UnsentDecision> {
    let records = ledger.operations();
    if !records.iter().any(|record| {
        record.operation_id() == root.0 && record.class() == OperationClass::Dispatched
    }) {
        return None;
    }
    let provider = newest_round(ledger, turn_id)?;
    let relay = crate::runtime::operation_record::recorded_relay_locator(provider).is_some();
    let finalized = provider.is_folded();
    let completed = provider.completed();
    let decision = provider_outcome(provider).map(|outcome| outcome.decision);
    let unsent = match decision {
        None if relay
            && provider.operation().last_kind()
                == Some(PhaseKind::Settled {
                    not_dispatched: true,
                })
            && provider.relay_unclaimed() =>
        {
            UnsentDecision::Unclaimed
        }
        Some(RoundDecision::Continue) if relay && completed => UnsentDecision::Continue,
        Some(RoundDecision::RetryOutputLimit | RoundDecision::RetryContentFilter)
            if finalized || (relay && completed) =>
        {
            UnsentDecision::Retry
        }
        // The fold decision leaves P Completed until the fold or the turn's
        // terminal commit finalizes it.
        Some(RoundDecision::OverflowFold) => UnsentDecision::Fold,
        _ => return None,
    };
    let closed = records.iter().all(|record| {
        record.operation_id() == root.0
            || controls::same_turn_control(ledger, record, turn_id)
            || (record.operation_id() < provider.operation_id() && record.is_folded())
            || record.operation_id() == provider.operation_id()
    });
    closed.then_some(unsent)
}
