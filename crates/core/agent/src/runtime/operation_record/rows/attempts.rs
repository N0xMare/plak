//! Each paid operation owns one dispatch fence and one usage-bearing
//! settlement. Each binding carries the current journal progress,
//! including any relay retries, without granting a second dispatch fence.

use super::{AgentError, Kind, Record, RootId, State, Transition, corrupt, decode, encode};
use crate::runtime::compaction::record::compaction_checkpoint_id;
use crate::runtime::operation_record::ProviderOutcome;
use crate::session::rows::{
    AttemptOutcome, AttemptPhase, AttemptPhaseRow, AttemptPurpose, RowDelta,
};
use crate::{ReconstructiveComponent, RuntimeOperationLedger};
use plakous_model::{
    CheckpointId, ContentBlock, ConversationItem, ModelResponse, ModelResponseMetadata,
    PreparedCallRecord, PreparedRoundRecord,
};

fn projection(record: &Record) -> Result<PreparedRoundRecord, AgentError> {
    let prepared: PreparedCallRecord = decode(record.request().bytes())?;
    let round = prepared.round_record();
    if !matches!(record.kind(), Kind::Provider { root, attempt_id }
        if *root == round.operation_root() && *attempt_id == round.attempt_id())
    {
        return Err(corrupt());
    }
    Ok(round)
}

fn purpose(root: RootId, provider: RootId) -> Result<AttemptPurpose, AgentError> {
    match (root, provider) {
        (RootId::Turn(_), RootId::SessionWorkflow(_)) => Ok(AttemptPurpose::InTurnCompaction),
        _ if root != provider => Err(corrupt()),
        (RootId::Turn(_), _) => Ok(AttemptPurpose::Round),
        (RootId::SessionWorkflow(_), _) => Ok(AttemptPurpose::WorkflowCompaction),
    }
}

// Approval and hosted frames restore the exact plan. Response attribution
// also needs the prepared authority, absent from the seven-field projection.
fn needs_authority(response: &ModelResponse) -> bool {
    response.provider_state().is_some()
        || response.response_id().is_some()
        || *response.metadata() != ModelResponseMetadata::empty()
        || response
            .output()
            .iter()
            .flat_map(ConversationItem::blocks)
            .any(|block| matches!(block, ContentBlock::ToolCall(_)))
}

fn settlement(
    provider: RootId,
    state: &State,
    fold: Option<CheckpointId>,
) -> Result<(AttemptPhase, bool), AgentError> {
    let (State::Completed(evidence)
    | State::ProvenNotDispatched(evidence)
    | State::OutcomeUnknown(evidence)) = state
    else {
        return Err(corrupt());
    };
    let (completed, usage, authority) = match (provider, fold) {
        (RootId::Turn(_), None) => {
            ProviderOutcome::decode(evidence)?.map_or((false, None, false), |outcome| {
                (
                    outcome.response().is_some(),
                    outcome.usage,
                    outcome.response().is_some_and(needs_authority),
                )
            })
        }
        (RootId::SessionWorkflow(workflow), Some(checkpoint)) => {
            let response = serde_json::from_slice::<ModelResponse>(evidence.bytes()).ok();
            let usage = response.as_ref().and_then(ModelResponse::usage);
            // A retained summary is not a published epoch. Both a workflow
            // abandonment and an interrupted in-turn fold close elsewhere.
            if checkpoint != compaction_checkpoint_id(workflow, b"success")?
                && (response.is_some()
                    || checkpoint != compaction_checkpoint_id(workflow, b"failed")?)
            {
                return Ok((
                    AttemptPhase::Settled {
                        outcome: AttemptOutcome::CompactionNotApplied,
                        usage: usage.as_ref().map(encode).transpose()?,
                    },
                    false,
                ));
            }
            (response.is_some(), usage, false)
        }
        _ => return Err(corrupt()),
    };
    let outcome = match state {
        State::ProvenNotDispatched(_) => AttemptOutcome::NotDispatched,
        State::OutcomeUnknown(_) => AttemptOutcome::OutcomeUnknown,
        _ if completed => AttemptOutcome::Completed,
        _ => AttemptOutcome::Failed,
    };
    Ok((
        AttemptPhase::Settled {
            outcome,
            usage: usage.as_ref().map(encode).transpose()?,
        },
        authority,
    ))
}

pub(super) fn append(
    rows: &mut Vec<RowDelta>,
    root: RootId,
    ledger: &RuntimeOperationLedger,
    record: &Record,
    start: usize,
) -> Result<(), AgentError> {
    let Kind::Provider {
        root: provider,
        attempt_id,
    } = *record.kind()
    else {
        return Err(corrupt());
    };
    let op = record.operation_id();
    let mut settled = false;
    let mut dispatched = false;
    let mut relay = false;
    let mut progress = Vec::new();
    for (index, transition) in record.transitions().iter().enumerate() {
        if settled {
            progress.push((index, transition.clone()));
            continue;
        }
        let state = transition.state();
        let mut full = false;
        let phase = match state {
            State::Prepared if index == 0 => {
                if start != 0 {
                    continue;
                }
                let purpose = purpose(root, provider)?;
                let round = if purpose == AttemptPurpose::Round {
                    let count = ledger.operations().into_iter().take_while(|r| r.operation_id() <= op)
                        .filter(|r| matches!(r.kind(), Kind::Provider { root, .. } if *root == provider)).count();
                    Some(u32::try_from(count).map_err(|_| corrupt())?)
                } else {
                    None
                };
                rows.push(RowDelta::Attempt(AttemptPhaseRow {
                    attempt: attempt_id,
                    root,
                    phase: AttemptPhase::Prepared { op, purpose, round },
                    body: Some(encode(&(
                        projection(record)?,
                        matches!(provider, RootId::SessionWorkflow(_)).then_some(record.request()),
                        transition,
                    ))?),
                }));
                continue;
            }
            State::Dispatched if !dispatched => {
                dispatched = true;
                // The adapter needs a full prepared call to reattach a journal.
                relay = transition.relay_transmission().is_some();
                full = relay && matches!(provider, RootId::Turn(_));
                AttemptPhase::Dispatched
            }
            State::Dispatched | State::LocatorBound(_) => AttemptPhase::Bound,
            _ if matches!(provider, RootId::SessionWorkflow(_)) => {
                // Keep provisional evidence reopenable without spending the
                // only settlement before the epoch is applied or abandoned.
                let tail = &record.transitions()[index..];
                let Some((fold, evidence)) = tail
                    .split_last()
                    .filter(|(t, _)| matches!(t.state(), State::Finalized(_)))
                else {
                    progress.push((index, transition.clone()));
                    continue;
                };
                let state = evidence.last().ok_or_else(corrupt)?.state();
                let checkpoint = fold.checkpoint_id();
                rows.push(RowDelta::Attempt(AttemptPhaseRow {
                    attempt: attempt_id,
                    root,
                    phase: settlement(provider, state, Some(checkpoint))?.0,
                    body: Some(encode(&(checkpoint, evidence))?),
                }));
                progress.push((record.transitions().len() - 1, fold.clone()));
                break;
            }
            _ => {
                settled = true;
                if index < start {
                    continue;
                }
                let (phase, authority) = settlement(provider, state, None)?;
                full = authority && !relay;
                phase
            }
        };
        if index < start {
            continue;
        }
        let body = if phase == AttemptPhase::Bound {
            if record.transitions()[index + 1..]
                .iter()
                .any(|t| matches!(t.state(), State::LocatorBound(_)) || t.relay_retry().is_some())
            {
                continue;
            }
            let retry_locator = !relay && transition.relay_transmission().is_some();
            encode(&(
                &record.transitions()[1..=index],
                retry_locator.then_some(record.request()),
            ))?
        } else {
            encode(&(transition, full.then_some(record.request())))?
        };
        rows.push(RowDelta::Attempt(AttemptPhaseRow {
            attempt: attempt_id,
            root,
            phase,
            body: Some(body),
        }));
    }
    super::progress(rows, root, record, start, progress)
}

pub(super) fn read(rows: &[AttemptPhaseRow]) -> Result<Record, AgentError> {
    let (first, rest) = rows.split_first().ok_or_else(corrupt)?;
    let AttemptPhase::Prepared {
        op,
        purpose: stored,
        round,
    } = first.phase
    else {
        return Err(corrupt());
    };
    let (projection_row, mut request, prepared): (
        PreparedRoundRecord,
        Option<ReconstructiveComponent>,
        Transition,
    ) = decode(first.body.as_deref().ok_or_else(corrupt)?)?;
    let provider = projection_row.operation_root();
    if projection_row.attempt_id() != first.attempt
        || stored != purpose(first.root, provider)?
        || round.is_some() != (stored == AttemptPurpose::Round)
        || round == Some(0)
    {
        return Err(corrupt());
    }
    let mut transitions = vec![prepared];
    let mut last = 1;
    for row in rest {
        if row.attempt != first.attempt || row.root != first.root || row.phase.number() <= last {
            return Err(corrupt());
        }
        last = row.phase.number();
        let bytes = row.body.as_deref().ok_or_else(corrupt)?;
        if row.phase == AttemptPhase::Bound {
            let (bound, full): (Vec<Transition>, Option<ReconstructiveComponent>) = decode(bytes)?;
            request = request.or(full);
            if bound
                .iter()
                .any(|t| !matches!(t.state(), State::Dispatched | State::LocatorBound(_)))
            {
                return Err(corrupt());
            }
            let dispatch = bound
                .iter()
                .find(|t| matches!(t.state(), State::Dispatched));
            if let Some(dispatch) = dispatch {
                if bound.len() < 2 || transitions.get(1) != Some(dispatch) {
                    return Err(corrupt());
                }
                transitions.truncate(1);
                transitions.extend(bound);
            } else if bound.len() == 1 && matches!(bound[0].state(), State::LocatorBound(_)) {
                transitions.insert(1, bound[0].clone());
            } else {
                return Err(corrupt());
            }
            continue;
        }
        if matches!(provider, RootId::SessionWorkflow(_))
            && matches!(row.phase, AttemptPhase::Settled { .. })
        {
            let (checkpoint, evidence): (CheckpointId, Vec<Transition>) = decode(bytes)?;
            let state = evidence.last().ok_or_else(corrupt)?.state();
            if !matches!(evidence.as_slice(), [_] | [_, _])
                || evidence.len() == 2 && !matches!(evidence[0].state(), State::OutcomeUnknown(_))
                || row.phase != settlement(provider, state, Some(checkpoint))?.0
            {
                return Err(corrupt());
            }
            transitions.extend(evidence);
            continue;
        }
        let (transition, full): (Transition, Option<ReconstructiveComponent>) = decode(bytes)?;
        request = request.or(full);
        let (expected, authority) = if matches!(transition.state(), State::Dispatched) {
            (
                AttemptPhase::Dispatched,
                transition.relay_transmission().is_some(),
            )
        } else {
            settlement(provider, transition.state(), None)?
        };
        if row.phase != expected || (authority && request.is_none()) {
            return Err(corrupt());
        }
        transitions.push(transition);
    }
    let kind = Kind::Provider {
        root: provider,
        attempt_id: first.attempt,
    };
    let request = match request {
        Some(request) => {
            if decode::<PreparedCallRecord>(request.bytes())?.round_record() != projection_row {
                return Err(corrupt());
            }
            request
        }
        None => crate::runtime::continuation::runtime_component(
            crate::RuntimeComponentKind::Operation,
            encode(&projection_row)?,
        )?,
    };
    Record::new(op, kind, request, transitions).map_err(|_| corrupt())
}
