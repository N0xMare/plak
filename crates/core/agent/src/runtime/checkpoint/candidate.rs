//! The live driver and an opening driver publish the same row deltas.

use crate::feed::{FeedHeadKind, FeedSeq};
use crate::internal::rows::{
    AttemptPhase, Commit, Head, OpenRoot, ProviderStateRow, ProviderStateWrite, RootRow, RowDelta,
    SegmentRow,
};
use crate::manifest::{
    JobLedger, NamedState, RuntimeCompactionStrategy, RuntimeContextState,
    RuntimeContextTransitionKind,
};
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::operation_record::operation_rows;
use crate::{
    AgentError, AgentErrorKind, CheckpointId, DriverState, HeadKind, RuntimeCanonicalState,
    RuntimeLifecycle, RuntimeOperationLedger, RuntimeTopology,
};
use plakous_model::{
    CanonicalHistory, HistorySegment, ModelOperationRoot, ProviderState, WorkingProjection,
};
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
) -> Result<(Arc<DriverState>, Commit), AgentError> {
    let mut rows = Vec::new();
    let epoch = history_rows(prior, &facts, &mut rows);
    let ledger = validate_successor_ledger(prior, facts.ledger, &facts.lifecycle)?;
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
        prior.interpreter_observation().cloned(),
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
    let root = advance_root(prior.open_root().cloned(), &rows);
    let next = Arc::new(state.with_open_root(root));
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
        facts: crate::feed::facts::commit_facts(prior, &next)?,
    };
    Ok((next, commit))
}

fn advance_root(mut root: Option<OpenRoot>, rows: &[RowDelta]) -> Option<OpenRoot> {
    for delta in rows {
        match delta {
            RowDelta::AdmitRoot { root: id, command } => {
                root = Some(OpenRoot {
                    root: RootRow {
                        root: *id,
                        command: command.clone(),
                        admitted: FeedSeq::ZERO,
                    },
                    frame: None,
                    calls: Vec::new(),
                    attempts: Vec::new(),
                });
            }
            RowDelta::CloseRoot { .. } => root = None,
            _ => {
                if let Some(active) = root.as_mut() {
                    match delta {
                        RowDelta::SetFrame { frame, .. } => active.frame.clone_from(frame),
                        RowDelta::Call(row) => active.calls.push(row.clone()),
                        RowDelta::Attempt(row) => {
                            if row.phase == AttemptPhase::Bound {
                                active.attempts.retain(|old| {
                                    old.attempt != row.attempt || old.phase != AttemptPhase::Bound
                                });
                            }
                            active.attempts.push(row.clone());
                        }
                        _ => {}
                    }
                }
            }
        }
    }
    root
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
    let Some(root) = ledger.operations().into_iter().find(|record| matches!(record.kind(), crate::DurableOperationKind::Command { turn_id: Some(turn) } if *turn == *turn_id)) else { return false; };
    root.request().bytes() == command.command_component().bytes()
        && match (prior.operation(root.operation_id()), root.state()) {
            (
                None,
                crate::DurableOperationState::Prepared | crate::DurableOperationState::Dispatched,
            ) => true,
            (Some(before), crate::DurableOperationState::Dispatched) => {
                matches!(before.state(), crate::DurableOperationState::Prepared)
            }
            _ => false,
        }
}
