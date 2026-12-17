//! Translate a driver advance into only the changed rows. On reopen, rebuild
//! the live records from the open root and the command receipts, never by
//! running a provider, a tool or a command again.

use std::collections::{BTreeMap, BTreeSet};

use super::{is_accepted_root, operation_root};
use crate::session::rows::{Frame, FrameKind, OpenedRows, RootId, RowDelta};
use crate::{
    AgentError, AgentErrorKind, CommandId, DriverState, DurableCommandDisposition,
    DurableCommandRecord, DurableOperationKind as Kind, DurableOperationRecord as Record,
    DurableOperationState as State, DurableOperationTransition as Transition,
    RuntimeOperationLedger, SessionStoreError, TurnUsage,
};
use plakous_model::CheckpointId;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

mod attempts;
mod calls;
mod commands;
#[cfg(test)]
mod tests;

fn corrupt() -> AgentError {
    AgentError::from_store(SessionStoreError::corrupt())
}

fn encode<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, AgentError> {
    serde_json::to_vec(value).map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "operation row could not be encoded",
        )
    })
}

fn decode<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, AgentError> {
    serde_json::from_slice(bytes).map_err(|_| corrupt())
}

fn frame_kind(record: &Record) -> Result<FrameKind, AgentError> {
    match record.kind() {
        Kind::ToolBatchContinuation { .. } => Ok(FrameKind::ToolBatch),
        Kind::ServerPauseContinuation { .. } => Ok(FrameKind::ServerPause),
        _ => Err(corrupt()),
    }
}

fn pending_frame(ledger: &RuntimeOperationLedger) -> Result<Option<&Record>, AgentError> {
    let mut frames = ledger
        .operations()
        .into_iter()
        .filter(|r| matches!(r.state(), State::ContinuationRequired(_)));
    let frame = frames.next();
    if frames.next().is_some() {
        return Err(corrupt());
    }
    Ok(frame)
}

fn admitting_command(
    ledger: &RuntimeOperationLedger,
    root: RootId,
) -> Result<CommandId, AgentError> {
    match root {
        RootId::Turn(turn) => {
            let receipt = ledger
                .commands()
                .into_iter()
                .find(|c| c.turn_id() == Some(turn) && is_accepted_root(c))
                .ok_or_else(corrupt)?;
            CommandId::new(receipt.command_id()).map_err(|_| corrupt())
        }
        RootId::SessionWorkflow(workflow) => {
            let record = ledger.operations().into_iter().find(|r| matches!(r.kind(), Kind::Compaction { workflow_id } if *workflow_id == workflow)).ok_or_else(corrupt)?;
            commands::internal_id(record.operation_id())
        }
    }
}

fn close(
    ledger: &RuntimeOperationLedger,
    root: RootId,
    command: &CommandId,
) -> Result<RowDelta, AgentError> {
    let mut usage = TurnUsage::default();
    let terminal = match root {
        RootId::Turn(turn) => {
            let receipt = ledger
                .commands()
                .into_iter()
                .find(|c| {
                    c.command_id() == command.as_str()
                        && c.turn_id() == Some(turn)
                        && is_accepted_root(c)
                })
                .ok_or_else(corrupt)?;
            let record =
                crate::runtime::continuation::terminal_record_for_command(ledger, receipt)?;
            usage = record.usage;
            crate::runtime::terminal::encode_terminal_result_record(&record)
                .map_err(|_| corrupt())?
        }
        RootId::SessionWorkflow(workflow) => {
            let mut terminal = None;
            for record in ledger.operations() {
                if operation_root(record) != Some(root) {
                    continue;
                }
                let State::Finalized(evidence) = record.state() else {
                    return Err(corrupt());
                };
                match record.kind() {
                    Kind::Compaction { workflow_id } if workflow_id == &workflow => {
                        terminal = Some(evidence.bytes().to_vec());
                    }
                    Kind::Provider { .. }
                        if record
                            .transitions()
                            .iter()
                            .any(|t| matches!(t.state(), State::Dispatched)) =>
                    {
                        let reported = serde_json::from_slice::<plakous_model::ModelResponse>(
                            evidence.bytes(),
                        )
                        .ok()
                        .and_then(|r| r.usage());
                        usage
                            .record_model_operation(reported)
                            .map_err(|_| corrupt())?;
                    }
                    _ => {}
                }
            }
            terminal.ok_or_else(corrupt)?
        }
    };
    Ok(RowDelta::CloseRoot {
        root,
        terminal,
        usage: encode(&usage)?,
    })
}

pub(crate) fn operation_rows(
    prior: &DriverState,
    next: &DriverState,
) -> Result<Vec<RowDelta>, AgentError> {
    let mut rows = Vec::new();
    let before = prior.ledger();
    let ledger = next.ledger();
    let old = prior.open_root().map(|open| open.root.root);
    // A control (e.g. shutdown while idle) has a command receipt, not a
    // turn. Only an accepted root or a session workflow gets a turns row.
    let new = next.lifecycle().operation_root().filter(|root| match root {
        RootId::Turn(turn) => {
            old == Some(*root)
                || ledger.commands().into_iter().any(|c| {
                    c.turn_id() == Some(*turn)
                        && is_accepted_root(c)
                        && ledger.operations().into_iter().any(|r| {
                            matches!(r.kind(), Kind::Command { turn_id: Some(id) } if id == turn)
                                && r.request().bytes() == c.command_component().bytes()
                                && !matches!(r.state(), State::Finalized(_))
                        })
                })
        }
        RootId::SessionWorkflow(_) => true,
    });
    if old.is_none()
        && let Some(root) = new
    {
        rows.push(RowDelta::AdmitRoot {
            root,
            command: admitting_command(ledger, root)?,
        });
    }
    commands::append(&mut rows, before, ledger)?;
    for record in ledger.operations() {
        let start = before
            .operation(record.operation_id())
            .map_or(0, |r| r.transitions().len());
        if start == record.transitions().len() {
            continue;
        }
        match record.kind() {
            Kind::Command { .. }
            | Kind::ToolBatchContinuation { .. }
            | Kind::ServerPauseContinuation { .. } => {}
            Kind::Compaction { .. } => commands::metadata(
                &mut rows,
                record.operation_id(),
                &Stored::Workflow(Box::new(record.clone())),
            )?,
            Kind::Provider { .. } => attempts::append(
                &mut rows,
                old.or(new).ok_or_else(corrupt)?,
                ledger,
                record,
                start,
            )?,
            _ => calls::append(&mut rows, old.or(new).ok_or_else(corrupt)?, record, start)?,
        }
    }
    if old != new
        && let Some(open) = prior.open_root()
    {
        commands::retain_providers(&mut rows, ledger, open)?;
        rows.push(close(ledger, open.root.root, &open.root.command)?);
        if let Some(root) = new {
            rows.push(RowDelta::AdmitRoot {
                root,
                command: admitting_command(ledger, root)?,
            });
        }
    }
    if let Some(root) = new {
        let pending = pending_frame(ledger)?;
        if pending != pending_frame(before)? {
            let frame = pending
                .map(|record| {
                    Ok::<_, AgentError>(Frame {
                        kind: frame_kind(record)?,
                        bytes: encode(record)?,
                    })
                })
                .transpose()?;
            rows.push(RowDelta::SetFrame { root, frame });
        }
    }
    Ok(rows)
}

// Only command receipts enter the command index. Private progress rows bind
// to one operation, never to a whole root or to the in-memory ledger.
#[derive(Serialize, Deserialize)]
enum Stored {
    Command {
        receipt: Box<DurableCommandRecord>,
        operation: Option<(Option<plakous_model::TurnId>, Vec<Transition>)>,
        retired: u64,
    },
    Workflow(Box<Record>),
    PreviousProvider(Box<Record>, Option<CheckpointId>),
    Fold(RootId, CheckpointId),
    Progress(RootId, Vec<(usize, Transition)>),
    Retired,
}

fn repeats_evidence(previous: &Transition, next: &Transition) -> bool {
    matches!(
        (previous.state(), next.state()),
        (State::Completed(a) | State::OutcomeUnknown(a) | State::ProvenNotDispatched(a), State::Finalized(b)) if a == b
    )
}

fn progress(
    rows: &mut Vec<RowDelta>,
    root: RootId,
    record: &Record,
    start: usize,
    extra: Vec<(usize, Transition)>,
) -> Result<(), AgentError> {
    if extra.last().is_some_and(|(index, _)| *index >= start) {
        let stored = match extra.as_slice() {
            [(index, t)] if repeats_evidence(&record.transitions()[index - 1], t) => {
                Stored::Fold(root, t.checkpoint_id())
            }
            _ => Stored::Progress(root, extra),
        };
        commands::metadata(rows, record.operation_id(), &stored)?;
    }
    Ok(())
}

fn restore_progress(record: Record, stored: Option<Stored>) -> Result<Record, AgentError> {
    match stored {
        None => Ok(record),
        Some(Stored::Fold(_, checkpoint)) => {
            let evidence = match record.state() {
                State::Completed(e) | State::OutcomeUnknown(e) | State::ProvenNotDispatched(e) => {
                    e.clone()
                }
                _ => return Err(corrupt()),
            };
            record
                .append_transition(Transition::new(checkpoint, State::Finalized(evidence)))
                .map_err(|_| corrupt())
        }
        Some(Stored::Progress(_, progress)) => {
            let mut transitions = record.transitions().to_vec();
            for (index, transition) in progress {
                if index > transitions.len() {
                    return Err(corrupt());
                }
                transitions.insert(index, transition);
            }
            Record::new(
                record.operation_id(),
                record.kind().clone(),
                record.request().clone(),
                transitions,
            )
            .map_err(|_| corrupt())
        }
        _ => Err(corrupt()),
    }
}

impl RuntimeOperationLedger {
    pub(crate) fn from_rows(rows: &OpenedRows) -> Result<(Self, Vec<CommandId>), AgentError> {
        let mut commands = Vec::new();
        let mut records = Vec::new();
        let mut progress = BTreeMap::new();
        let mut retired = BTreeSet::new();
        let mut counters = Vec::new();
        let root = rows.open_root.as_ref().map(|open| open.root.root);
        for row in &rows.commands {
            let stored: Stored = decode(&row.record)?;
            if let Stored::Command {
                receipt,
                operation,
                retired,
            } = stored
            {
                if CommandId::new(&row.command).is_err()
                    || receipt.command_id() != row.command.as_str()
                    || row.op.is_some() != operation.is_some()
                    || (receipt.disposition() == DurableCommandDisposition::Accepted)
                        != operation.is_some()
                {
                    return Err(corrupt());
                }
                if retired != 0 {
                    if !is_accepted_root(&receipt) {
                        return Err(corrupt());
                    }
                    counters.push((
                        row.op.ok_or_else(corrupt)?,
                        receipt.turn_id().ok_or_else(corrupt)?,
                        retired,
                    ));
                }
                if let Some((turn_id, transitions)) = operation {
                    if is_accepted_root(&receipt) && turn_id != receipt.turn_id() {
                        return Err(corrupt());
                    }
                    let request = crate::runtime::continuation::runtime_component(
                        crate::RuntimeComponentKind::Operation,
                        receipt.command_component().bytes().to_vec(),
                    )?;
                    let operation = Record::new(
                        row.op.ok_or_else(corrupt)?,
                        Kind::Command { turn_id },
                        request,
                        transitions,
                    )
                    .map_err(|_| corrupt())?;
                    // An idle control cannot create turn debt on reopen.
                    if (root.is_some() && operation_root(&operation) == root)
                        || is_accepted_root(&receipt)
                        || matches!(operation.state(), State::Finalized(_))
                    {
                        records.push(operation);
                    }
                }
                commands.push(*receipt);
                continue;
            }
            let op = row.op.ok_or_else(corrupt)?;
            if row.command != crate::session::rows::CommandRow::progress_key(op)
                || op >= rows.session.next_op
            {
                return Err(corrupt());
            }
            match stored {
                Stored::Workflow(record)
                    if record.operation_id() == op
                        && matches!(record.kind(), Kind::Compaction { .. }) =>
                {
                    records.push(*record);
                }
                Stored::PreviousProvider(record, fold) if record.operation_id() == op => {
                    let Kind::Provider { root, .. } = *record.kind() else {
                        return Err(corrupt());
                    };
                    let record = restore_progress(*record, fold.map(|id| Stored::Fold(root, id)))?;
                    if !matches!(record.state(), State::Finalized(_)) {
                        return Err(corrupt());
                    }
                    records.push(record);
                }
                Stored::Progress(owner, _) | Stored::Fold(owner, _) => {
                    if Some(owner) == root && progress.insert(op, stored).is_some() {
                        return Err(corrupt());
                    }
                }
                Stored::Retired => {
                    retired.insert(op);
                }
                _ => return Err(corrupt()),
            }
        }
        if let Some(open) = &rows.open_root {
            if let Some(frame) = &open.frame {
                let record: Record = decode(&frame.bytes)?;
                if frame.kind != frame_kind(&record)?
                    || operation_root(&record) != root
                    || !matches!(record.state(), State::ContinuationRequired(_))
                {
                    return Err(corrupt());
                }
                records.push(record);
            }
            for group in open.calls.chunk_by(|a, b| a.op == b.op) {
                if group[0].root != open.root.root {
                    return Err(corrupt());
                }
                if !retired.contains(&group[0].op) {
                    records.push(restore_progress(
                        Self::call_from_rows(group)?,
                        progress.remove(&group[0].op),
                    )?);
                }
            }
            for group in open.attempts.chunk_by(|a, b| a.attempt == b.attempt) {
                if group[0].root != open.root.root {
                    return Err(corrupt());
                }
                let record = attempts::read(group)?;
                let op = record.operation_id();
                if !retired.contains(&op) {
                    records.push(restore_progress(record, progress.remove(&op))?);
                }
            }
        }
        if !progress.is_empty() {
            return Err(corrupt());
        }
        records.retain(|record| !retired.contains(&record.operation_id()));
        let mut counters = counters
            .into_iter()
            .filter(|(op, _, _)| !retired.contains(op));
        let counter = counters.next().map(|(_, turn, count)| (turn, count));
        if counters.next().is_some() {
            return Err(corrupt());
        }
        // Reopen is read-only. Reclaim capacity now and delete these receipts
        // atomically with the next write, which may itself reuse an expired id.
        commands.sort_by_key(DurableCommandRecord::sequence);
        let outside_window = commands
            .len()
            .saturating_sub(super::COMMAND_RETENTION_WINDOW);
        let expired = commands
            .extract_if(..outside_window, |c| {
                c.disposition() == DurableCommandDisposition::Rejected
            })
            .map(|c| CommandId::new(c.command_id()).map_err(|_| corrupt()))
            .collect::<Result<_, _>>()?;
        let ledger = Self::new(commands, records)
            .and_then(|ledger| ledger.with_next_op(rows.session.next_op))
            .and_then(|ledger| ledger.with_retired_attempts(counter))
            .map_err(|_| corrupt())?;
        if let Some(open) = &rows.open_root
            && admitting_command(&ledger, open.root.root)? != open.root.command
        {
            return Err(corrupt());
        }
        Ok((ledger, expired))
    }
}
