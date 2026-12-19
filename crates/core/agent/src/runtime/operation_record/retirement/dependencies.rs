//! Exact reference closure of the retained live-turn frontier.

use super::{
    AgentError, BTreeSet, DurableOperationKind, DurableOperationRecord, ModelOperationRoot,
    RuntimeOperationLedger, TurnId, corrupt, workflow,
};
use crate::runtime::continuation::{ContinuationToolSlot, RuntimeContinuation};
use crate::runtime::operation_record::provider_outcome;

pub(super) fn close_dependencies(
    ledger: &RuntimeOperationLedger,
    pins: &mut BTreeSet<u64>,
    turn: TurnId,
) -> Result<(), AgentError> {
    let records = ledger.operations();
    loop {
        let before = pins.len();
        for record in &records {
            if pins.contains(&record.operation_id()) {
                for dependency in record_dependencies(record, turn)? {
                    if ledger.operation(dependency).is_none() {
                        return Err(corrupt());
                    }
                    pins.insert(dependency);
                }
            }
        }
        let workflows = records
            .iter()
            .filter(|record| pins.contains(&record.operation_id()))
            .filter_map(|record| workflow(record))
            .collect::<BTreeSet<_>>();
        pins.extend(
            records
                .iter()
                .filter(|record| workflow(record).is_some_and(|id| workflows.contains(&id)))
                .map(|record| record.operation_id()),
        );
        if pins.len() == before {
            return Ok(());
        }
    }
}

pub(super) fn record_dependencies(
    record: &DurableOperationRecord,
    turn: TurnId,
) -> Result<BTreeSet<u64>, AgentError> {
    let mut pins = BTreeSet::new();
    // Earlier roots' steering can already be pruned at quiescence. Only the
    // live root's steering participates in frame and recovery reconstruction.
    if matches!(record.kind(), DurableOperationKind::Provider {
        root: ModelOperationRoot::Turn(root), .. } if *root == turn)
        && let Some(outcome) = provider_outcome(record)?
    {
        pins.extend(outcome.steering.iter().map(|operation| operation.0));
    }
    if !matches!(record.kind(), DurableOperationKind::EffectDecision { .. }) {
        return Ok(pins);
    }
    let RuntimeContinuation::AwaitEffectDecisionV1(frame) =
        super::super::typed::runtime_continuation(record.request().bytes()).ok_or_else(corrupt)?;
    pins.extend([
        frame.root.operation_id.0,
        frame.provider_operation.0,
        frame.decision_operation.0,
    ]);
    pins.extend(frame.steering.iter().map(|steer| steer.operation_id.0));
    pins.extend(frame.slots.iter().filter_map(|slot| match slot {
        ContinuationToolSlot::Completed { operation_id, .. } => Some(operation_id.0),
        _ => None,
    }));
    Ok(pins)
}
