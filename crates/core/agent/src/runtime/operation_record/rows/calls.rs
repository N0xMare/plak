//! A call's immutable phases. Folding a settlement into history is separate
//! from the settlement, so a later fold never rewrites the terminal row.

use super::{AgentError, Kind, Record, RootId, State, Transition, corrupt, decode, encode};
use crate::runtime::driver::DurableEffectIntentEnvelope;
use crate::session::rows::{CallIntent, CallKind, CallOutcome, CallPhase, CallPhaseRow, RowDelta};
use crate::{ReconstructiveComponent, RuntimeOperationLedger};
use plakous_model::{AttemptId, CallId};

fn intent(record: &Record) -> Result<CallIntent, AgentError> {
    let (attempt, call, source_index, kind, mutating, parent) = match *record.kind() {
        Kind::Effect {
            attempt_id,
            call_id,
            source_index,
            ..
        } => {
            let mutating =
                serde_json::from_slice::<DurableEffectIntentEnvelope>(record.request().bytes())
                    .is_ok();
            (
                attempt_id,
                call_id,
                Some(source_index),
                CallKind::Effect,
                mutating,
                None,
            )
        }
        Kind::EffectDecision { attempt_id, .. } => {
            // The decision and the subsequently admitted effect are distinct
            // operations. Only the effect owns the provider's unique call key.
            let call = CallId::try_from(uuid::Uuid::from_bytes(crate::derived_id::bytes(
                record.request_identity(),
            )))
            .map_err(|_| corrupt())?;
            (attempt_id, call, None, CallKind::Effect, true, None)
        }
        Kind::CompositionEvaluation {
            attempt_id,
            call_id,
            source_index,
            ..
        } => (
            attempt_id,
            call_id,
            Some(source_index),
            CallKind::CompositionEvaluation,
            true,
            None,
        ),
        Kind::CompositionContinuation {
            attempt_id,
            call_id,
            source_index,
            evaluation_operation_id,
            ..
        } => (
            attempt_id,
            call_id,
            Some(source_index),
            CallKind::CompositionContinuation,
            true,
            Some(evaluation_operation_id),
        ),
        Kind::CompositionChild {
            attempt_id,
            call_id,
            evaluation_operation_id,
            ..
        } => (
            attempt_id,
            call_id,
            None,
            CallKind::CompositionChild,
            true,
            Some(evaluation_operation_id),
        ),
        Kind::ProcessSession {
            session_id,
            turn_id,
            ..
        } => {
            // A process lifetime is not a model call. Namespace its identity
            // by the owning turn and the runtime-minted session id.
            let attempt = AttemptId::try_from(turn_id.as_uuid()).map_err(|_| corrupt())?;
            let call = CallId::try_from(uuid::Uuid::from_bytes(session_id.as_bytes()))
                .map_err(|_| corrupt())?;
            (attempt, call, None, CallKind::ProcessSession, true, None)
        }
        _ => return Err(corrupt()),
    };
    Ok(CallIntent {
        attempt,
        call,
        source_index,
        kind,
        mutating,
        parent,
    })
}

fn phase(record: &Record, state: &State) -> Result<Option<CallPhase>, AgentError> {
    Ok(Some(match state {
        State::Prepared => CallPhase::Prepared(intent(record)?),
        State::DecisionRequired(_) => CallPhase::DecisionRequired,
        State::Claimed(_) => CallPhase::Claimed,
        State::Dispatched => CallPhase::Dispatched,
        State::Completed(evidence) => {
            let failed = evidence.bytes().starts_with(br#"["failed"#)
                || evidence
                    .bytes()
                    .starts_with(br#"["plakous-local-composition-child-failure"#)
                || (evidence
                    .bytes()
                    .starts_with(br#"["completed-tool-outcome-v1"#)
                    && serde_json::from_slice::<(
                        &str,
                        plakous_model::EntryId,
                        crate::runtime::ToolExecutionResult,
                    )>(evidence.bytes())
                    .is_ok_and(|(_, _, execution)| {
                        execution.result.kind() == plakous_model::ToolResultKind::Failure
                    }));
            CallPhase::Settled(if failed {
                CallOutcome::Failed
            } else {
                CallOutcome::Completed
            })
        }
        State::ProvenNotDispatched(_) => CallPhase::Settled(CallOutcome::NotRun),
        State::OutcomeUnknown(_) => CallPhase::Settled(CallOutcome::OutcomeUnknown),
        State::LocatorBound(_) | State::Finalized(_) => return Ok(None),
        State::ContinuationRequired(_) => return Err(corrupt()),
    }))
}

pub(super) fn append(
    rows: &mut Vec<RowDelta>,
    root: RootId,
    record: &Record,
    start: usize,
) -> Result<(), AgentError> {
    let transitions = record.transitions();
    let mut progress = Vec::new();
    let mut unknown = None;
    for (index, transition) in transitions.iter().enumerate() {
        // An unresolved effect can still receive operator evidence. Reserve
        // the one immutable settlement for that evidence or for abandonment.
        // The eventual row carries both transitions for exact as-of retries.
        let mut published = index;
        if matches!(transition.state(), State::OutcomeUnknown(_)) {
            match transitions.get(index + 1).map(Transition::state) {
                Some(State::Finalized(_)) => published = index + 1,
                Some(State::Completed(_) | State::ProvenNotDispatched(_)) => {
                    unknown = Some(transition);
                    continue;
                }
                None => {
                    progress.push((index, transition.clone()));
                    continue;
                }
                _ => return Err(corrupt()),
            }
        }
        let Some(phase) = phase(record, transition.state())? else {
            progress.push((index, transition.clone()));
            continue;
        };
        if published < start {
            continue;
        }
        // A process has no legal standalone Unknown state. Its abandonment
        // and close are one atomic settlement, including on historical reads.
        let process_close = matches!(record.kind(), Kind::ProcessSession { .. })
            && phase == CallPhase::Settled(CallOutcome::OutcomeUnknown);
        let body = if index == 0 {
            encode(&(record.kind(), record.request(), transition))?
        } else if process_close {
            encode(&(transition, &transitions[published]))?
        } else if matches!(phase, CallPhase::Settled(_)) {
            encode(&(unknown, transition))?
        } else {
            encode(transition)?
        };
        rows.push(RowDelta::Call(CallPhaseRow {
            op: record.operation_id(),
            root,
            phase,
            body: Some(body),
        }));
        if process_close {
            break;
        }
    }
    if unknown.is_some() && !matches!(record.state(), State::Finalized(_)) {
        // Replace the prior pending marker even if folding will happen in
        // another commit. The settlement now owns the unknown transition.
        return super::commands::metadata(
            rows,
            record.operation_id(),
            &super::Stored::Progress(root, progress),
        );
    }
    super::progress(rows, root, record, start, progress)
}

impl RuntimeOperationLedger {
    /// Reconstructs the exact call phases present at a historical checkpoint.
    ///
    /// # Errors
    /// Returns a store integrity error for missing or inconsistent phases.
    pub fn call_from_rows(rows: &[CallPhaseRow]) -> Result<Record, AgentError> {
        let (first, rest) = rows.split_first().ok_or_else(corrupt)?;
        let (kind, request, prepared): (Kind, ReconstructiveComponent, Transition) =
            decode(first.body.as_deref().ok_or_else(corrupt)?)?;
        let mut transitions = vec![prepared];
        let mut indices = vec![0];
        for row in rest {
            let bytes = row.body.as_deref().ok_or_else(corrupt)?;
            if matches!(kind, Kind::ProcessSession { .. })
                && row.phase == CallPhase::Settled(CallOutcome::OutcomeUnknown)
            {
                let (terminal, close): (Transition, Transition) = decode(bytes)?;
                indices.push(transitions.len());
                transitions.extend([terminal, close]);
                continue;
            }
            let transition = if matches!(row.phase, CallPhase::Settled(_)) {
                let (unknown, terminal): (Option<Transition>, Transition) = decode(bytes)?;
                if let Some(unknown) = unknown {
                    if !matches!(unknown.state(), State::OutcomeUnknown(_)) {
                        return Err(corrupt());
                    }
                    transitions.push(unknown);
                }
                terminal
            } else {
                decode(bytes)?
            };
            indices.push(transitions.len());
            transitions.push(transition);
        }
        let record = Record::new(first.op, kind, request, transitions).map_err(|_| corrupt())?;
        let mut last = 0;
        for (row, index) in rows.iter().zip(indices) {
            if row.op != first.op
                || super::operation_root(&record) != Some(row.root)
                || row.phase.number() <= last
                || phase(&record, record.transitions()[index].state())? != Some(row.phase)
            {
                return Err(corrupt());
            }
            last = row.phase.number();
        }
        Ok(record)
    }
}
