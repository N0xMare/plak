//! The live driver and an opening driver publish the same row deltas.

use crate::feed::{FeedHeadKind, FeedSeq};
use crate::internal::rows::{
    AttemptPhase, CommandRow, Commit, Head, ProviderStateRow, ProviderStateWrite, RootRow,
    RowDelta, SegmentRow,
};
use crate::manifest::{
    JobLedger, LiveRoot, NamedState, RuntimeCompactionStrategy, RuntimeContextState,
    RuntimeContextTransitionKind,
};
use crate::runtime::LedgerOperation;
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::operation_record::OperationClass;
use crate::runtime::operation_record::operation_rows;
use crate::{
    AgentError, AgentErrorKind, CheckpointId, DriverState, HeadKind, RuntimeCanonicalState,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeTopology,
};
use plakous_model::{
    CanonicalHistory, HistorySegment, ModelOperationRoot, ProviderState, WorkingProjection,
};
use std::collections::BTreeSet;
use std::sync::Arc;

pub(in crate::runtime) struct SuccessorFacts {
    pub(in crate::runtime) checkpoint_id: CheckpointId,
    pub(in crate::runtime) lifecycle: RuntimeLifecycle,
    pub(in crate::runtime) history: CanonicalHistory,
    pub(in crate::runtime) ledger: RuntimeOperationLedger,
    pub(in crate::runtime) jobs: JobLedger,
    pub(in crate::runtime) named_state: NamedState,
    pub(in crate::runtime) context: RuntimeContextState,
    pub(in crate::runtime) family: Option<ProviderState>,
}

pub(in crate::runtime) fn segments(
    history: &CanonicalHistory,
    root: Option<ModelOperationRoot>,
) -> Vec<SegmentRow> {
    segment_rows(history.segments().iter().cloned(), 0, root)
}

fn segment_rows(
    segments: impl Iterator<Item = HistorySegment>,
    mut ordinal: u64,
    root: Option<ModelOperationRoot>,
) -> Vec<SegmentRow> {
    segments
        .map(|segment| {
            let first = ordinal;
            ordinal += segment.items().len() as u64;
            SegmentRow {
                ordinal: first,
                segment,
                root,
            }
        })
        .collect()
}

fn history_rows(prior: &DriverState, facts: &SuccessorFacts, rows: &mut Vec<RowDelta>) -> u64 {
    let history = prior.canonical().history();
    let epoch = prior.history_epoch();
    let root = prior
        .lifecycle()
        .operation_root()
        .or_else(|| facts.lifecycle.operation_root());
    let compacted = facts.context.transition().is_some_and(|change| {
        change.kind() == RuntimeContextTransitionKind::SuccessfulCompaction
            && Some(change) != prior.canonical().context().transition()
            && facts.context.compaction_provenance().is_some_and(|pass| {
                matches!(
                    pass.strategy(),
                    RuntimeCompactionStrategy::NativeResponsesTriggerV1
                        | RuntimeCompactionStrategy::SemanticSummaryPrefixV1
                )
            })
    });
    if !compacted {
        if let Some(added) = facts.history.append_delta_since(history) {
            if !added.is_empty() {
                rows.push(RowDelta::AppendItems(segment_rows(
                    added.into_iter(),
                    history.item_count() as u64,
                    root,
                )));
            }
            return epoch;
        }
        // Masking and clipping preserve entry ordinals. A changed segment
        // boundary would make later exact reads join unrelated revisions.
        let old = history.segments();
        let new = facts.history.segments();
        if new.len() >= old.len()
            && old.iter().zip(new.iter()).all(|(a, b)| {
                a.items()
                    .iter()
                    .map(plakous_model::ConversationItem::id)
                    .eq(b.items().iter().map(plakous_model::ConversationItem::id))
            })
        {
            let mut items = segments(&facts.history, root);
            let appended = items.split_off(old.len());
            let changed: Vec<_> = items
                .into_iter()
                .zip(old.iter())
                .filter_map(|(row, previous)| {
                    (row.segment.identity() != previous.identity()).then_some(row)
                })
                .collect();
            if !changed.is_empty() {
                rows.push(RowDelta::RewriteItems(changed));
            }
            if !appended.is_empty() {
                rows.push(RowDelta::AppendItems(appended));
            }
            return epoch;
        }
    }
    rows.push(RowDelta::OpenEpoch {
        epoch: epoch + 1,
        items: segments(&facts.history, root),
    });
    epoch + 1
}

pub(in crate::runtime) fn successor_candidate(
    prior: &DriverState,
    facts: SuccessorFacts,
    expected: Head,
    operator_evidence: bool,
) -> Result<(Arc<DriverState>, Commit), AgentError> {
    let mut rows = Vec::new();
    let epoch = history_rows(prior, &facts, &mut rows);
    let ledger = validate_successor_ledger(prior, facts.ledger, &facts.lifecycle)?;
    require_one_phase_per_commit(prior.ledger(), &ledger, operator_evidence)?;
    let topology = prior.topology();
    let branch_revision = topology.branch_revision.checked_add(1).ok_or_else(|| {
        AgentError::new(
            AgentErrorKind::Session,
            "branch revision space was exhausted",
        )
    })?;
    let canonical = RuntimeCanonicalState::new(
        prior.canonical().stable_prefix().clone(),
        facts.history,
        WorkingProjection::default(),
        facts.context,
    )
    .map_err(runtime_manifest_error)?;
    let family = facts.family.filter(|_| epoch == prior.history_epoch());
    let state = DriverState::new(
        prior.provenance().clone(),
        RuntimeTopology {
            checkpoint_id: facts.checkpoint_id,
            parent_checkpoint_id: Some(prior.id()),
            branch_revision,
            ..topology
        },
        facts.lifecycle,
        prior.harness_plan_component().clone(),
        prior.provider_configuration().clone(),
        canonical,
        prior.binding().clone(),
        prior.tools().clone(),
        ledger,
        family,
        facts.jobs,
        facts.named_state,
        prior.durability(),
    )
    .map_err(runtime_manifest_error)?
    .with_history_epoch(epoch);
    if state.provider_state() != prior.provider_state() {
        if prior.provider_state().is_some() {
            rows.push(RowDelta::ProviderState(ProviderStateWrite::ClearAll));
        }
        if let Some(value) = state.provider_state() {
            rows.push(RowDelta::ProviderState(ProviderStateWrite::Put(
                ProviderStateRow {
                    kind: value.kind().as_str().to_owned(),
                    version: value.version(),
                    epoch,
                    covered: state.canonical().history().item_count() as u64,
                    state: value.bytes().to_vec(),
                },
            )));
        }
    }
    rows.extend(state.auxiliary_rows(Some(prior))?);
    // The context includes the exact parent used to resume publication.
    rows.push(RowDelta::Context(state.context_bytes()?));
    rows.extend(operation_rows(prior, &state)?);
    let (root, unretained) = advance_root(prior.live_root().cloned(), &rows, state.ledger());
    let state = Arc::new(state.with_open_root(root));
    let facts = crate::feed::facts::commit_facts(prior, &state)?;
    // A reopen rebuilds no closed root's calls, and its attempts only from
    // the progress rows its close wrote, so the live ledger drops the rest.
    let next = if unretained.is_empty() {
        state
    } else {
        Arc::new(
            DriverState::clone(&state)
                .without_operations(&unretained)
                .map_err(runtime_manifest_error)?,
        )
    };
    let commit = Commit {
        session: topology.session_id,
        expected,
        id: next.id(),
        head_kind: match next.kind() {
            HeadKind::Working => FeedHeadKind::Working,
            HeadKind::Quiescent => FeedHeadKind::Quiescent,
        },
        next_op: next.ledger().next_op(),
        rows,
        facts,
    };
    Ok((next, commit))
}

/// The open root after `rows` apply, and the calls of a root they close in
/// `ledger` with its attempts that got no progress row.
fn advance_root(
    mut root: Option<LiveRoot>,
    rows: &[RowDelta],
    ledger: &RuntimeOperationLedger,
) -> (Option<LiveRoot>, BTreeSet<u64>) {
    let mut closed = BTreeSet::new();
    let mut retained = BTreeSet::new();
    for delta in rows {
        match delta {
            RowDelta::AdmitRoot { root: id, command } => {
                root = Some(LiveRoot {
                    row: RootRow {
                        root: *id,
                        command: command.clone(),
                        admitted: FeedSeq::ZERO,
                    },
                    attempts: Vec::new(),
                });
            }
            RowDelta::CloseRoot { root: id, .. } => {
                closed.extend(root.take().into_iter().flat_map(|open| open.attempts));
                closed.extend(
                    ledger
                        .operations()
                        .into_iter()
                        .filter(|record| {
                            record.operation().as_call().is_some() && record.root() == Some(*id)
                        })
                        .map(LedgerOperation::operation_id),
                );
            }
            RowDelta::Command(row) => {
                retained.extend(
                    row.op
                        .filter(|op| row.command == CommandRow::progress_key(*op)),
                );
            }
            RowDelta::Attempt(row) => {
                if let (Some(active), AttemptPhase::Prepared { op, .. }) =
                    (root.as_mut(), &row.phase)
                {
                    active.attempts.push(*op);
                }
            }
            _ => {}
        }
    }
    closed.retain(|op| !retained.contains(op));
    (root, closed)
}

/// An operation gains one phase per commit, except the pairs that may land
/// together (`Operation::commits_together`). This keeps a mutating call's
/// dispatch durable in its own commit before its executor starts.
fn require_one_phase_per_commit(
    prior: &RuntimeOperationLedger,
    ledger: &RuntimeOperationLedger,
    operator_evidence: bool,
) -> Result<(), AgentError> {
    for (operation, start) in ledger.advanced_since(prior) {
        if !operation
            .operation()
            .commits_together(start, operator_evidence)
        {
            return Err(AgentError::new(
                AgentErrorKind::Internal,
                "checkpoint successor commits an operation's phases together",
            ));
        }
    }
    Ok(())
}
fn validate_successor_ledger(
    prior: &DriverState,
    ledger: RuntimeOperationLedger,
    lifecycle: &RuntimeLifecycle,
) -> Result<RuntimeOperationLedger, AgentError> {
    if !ledger.preserves_high_water_of(prior.ledger()) {
        return Err(AgentError::new(
            AgentErrorKind::Internal,
            "checkpoint successor regressed a ledger high-water mark",
        ));
    }
    if let Some(source) = ledger.retirement_source() {
        let RuntimeLifecycle::Working {
            root: crate::RuntimeWorkingRoot::Turn { turn_id, .. },
            ..
        } = lifecycle
        else {
            return Err(AgentError::new(
                AgentErrorKind::Internal,
                "live retirement lacks its working root",
            ));
        };
        if !ledger.retirement_preserves_owned_roots()
            || !source.is_retained_successor_of(prior.ledger())
            || !counter_successor_ok(prior.ledger(), source, lifecycle)
            || prior
                .ledger()
                .operations()
                .iter()
                .any(|record| source.operation(record.operation_id()).is_none())
        {
            return Err(AgentError::new(
                AgentErrorKind::Internal,
                "retirement source disagrees with its parent",
            ));
        }
        crate::runtime::operation_record::validate_live_retirement(source, &ledger, *turn_id)?;
    } else if !counter_successor_ok(prior.ledger(), &ledger, lifecycle) {
        return Err(AgentError::new(
            AgentErrorKind::Internal,
            "checkpoint successor changed retired attempts without retirement",
        ));
    } else if matches!(lifecycle, RuntimeLifecycle::Working { .. })
        && matches!(prior.lifecycle(), RuntimeLifecycle::Working { .. })
        && prior
            .ledger()
            .operations()
            .iter()
            .any(|record| ledger.operation(record.operation_id()).is_none())
    {
        return Err(AgentError::new(
            AgentErrorKind::Internal,
            "working ledger removal lacks its staged retirement evidence",
        ));
    }
    Ok(ledger.without_retirement_source())
}

fn counter_successor_ok(
    prior: &RuntimeOperationLedger,
    ledger: &RuntimeOperationLedger,
    lifecycle: &RuntimeLifecycle,
) -> bool {
    if !ledger.preserves_retired_counter_of(prior) {
        return false;
    }
    if ledger.retired_counter() == prior.retired_counter() {
        return true;
    }
    let Some((old_root, _)) = prior.retired_counter() else {
        return false;
    };
    let RuntimeLifecycle::Working {
        root: crate::RuntimeWorkingRoot::Turn { turn_id, .. },
        ..
    } = lifecycle
    else {
        return false;
    };
    if *turn_id == old_root {
        return false;
    }
    let Some(command) = ledger.commands().into_iter().find(|command| {
        command.turn_id() == Some(*turn_id)
            && crate::runtime::operation_record::is_accepted_root(command)
    }) else {
        return false;
    };
    let Some(root) = ledger.command_operation(command).filter(|record| matches!(record.kind(), crate::DurableOperationKind::Command { turn_id: Some(turn) } if *turn == *turn_id)) else { return false; };
    match (prior.operation(root.operation_id()), root.class()) {
        (None, OperationClass::Prepared | OperationClass::Dispatched) => true,
        (Some(before), OperationClass::Dispatched) => before.class() == OperationClass::Prepared,
        _ => false,
    }
}

#[cfg(test)]
mod tests;
