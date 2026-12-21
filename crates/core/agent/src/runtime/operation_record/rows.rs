//! Translate a driver advance into the row changes it makes: the call and
//! attempt phase rows its operations gained, the `commands` rows it rewrote,
//! the open root's `turns` row and the progress rows retention forgets. On
//! reopen, rebuild the ledger from those rows, never by running a provider,
//! a tool or a command again.
//!
//! A call or attempt row's body is one typed phase; a `commands` row's is a
//! receipt with the operation it admitted, a compaction workflow, or an
//! attempt a closed root retains. Every body is read back only when it
//! re-encodes to the exact bytes stored, so a lossy or defaulted field is
//! corrupt.

use std::collections::BTreeSet;

use super::is_accepted_root;
use super::typed::{
    AttemptEvidence, AttemptOp, AttemptPhase, AttemptRequest, CallIntent, CallOp, CallPhase,
    CallReport, CommandOp, LedgerOperation, Operation, WorkflowOp,
};
use crate::manifest::decode_exact;
use crate::session::rows::{
    AttemptOutcome, AttemptPhase as AttemptRowPhase, AttemptPhaseRow, AttemptPurpose,
    CallIntent as CallRowIntent, CallKind, CallOutcome as CallRowOutcome,
    CallPhase as CallRowPhase, CallPhaseRow, CommandRow, OpenedRows, RootId, RowDelta,
};
use crate::{
    AgentError, AgentErrorKind, CommandId, DriverState, DurableCommandDisposition,
    DurableCommandRecord, RuntimeOperationLedger, SessionStoreError, TurnUsage,
};
use plakous_model::{
    ContentBlock, ConversationItem, ModelResponse, ModelResponseMetadata, PreparedCallRecord,
    PreparedRoundRecord,
};
use serde::{Deserialize, Serialize};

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

fn decode<T: serde::de::DeserializeOwned + Serialize>(bytes: &[u8]) -> Result<T, AgentError> {
    decode_exact(bytes).ok_or_else(corrupt)
}

/// One `commands` row's record.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
enum CommandRecord {
    /// A receipt, the operation it admitted while the ledger keeps it, and
    /// the root's retired-attempt counter.
    Command {
        receipt: Box<DurableCommandRecord>,
        operation: Option<Box<CommandOp>>,
        retired_attempts: u64,
    },
    /// A compaction workflow, keyed by its operation.
    Workflow(Box<WorkflowOp>),
    /// A closed root's attempt that a later turn reads, keyed by its
    /// operation.
    RetainedAttempt(Box<AttemptOp>),
}

/// A call's prepared row: its identity and request.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedCall {
    intent: CallIntent,
    request: super::typed::CallRequest,
}

/// An attempt row: its phase, the round projection on the prepared row, and
/// the full prepared call on the first row that needs it.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AttemptRow {
    phase: AttemptPhase,
    projection: Option<Box<PreparedRoundRecord>>,
    prepared: Option<Box<PreparedCallRecord>>,
}

fn internal_id(op: u64) -> Result<CommandId, AgentError> {
    CommandId::new(format!("plakous:operation:{op}")).map_err(|_| corrupt())
}

fn admitting_command(
    ledger: &RuntimeOperationLedger,
    root: RootId,
) -> Result<CommandId, AgentError> {
    match root {
        RootId::Turn(turn) => {
            let receipt = ledger
                .iter_commands()
                .find(|c| c.turn_id() == Some(turn) && is_accepted_root(c))
                .ok_or_else(corrupt)?;
            CommandId::new(receipt.command_id()).map_err(|_| corrupt())
        }
        RootId::SessionWorkflow(workflow) => {
            let record = ledger
                .iter_operations()
                .find(|r| {
                    r.operation()
                        .as_workflow()
                        .is_some_and(|w| w.workflow == workflow)
                })
                .ok_or_else(corrupt)?;
            internal_id(record.operation_id())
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
                .iter_commands()
                .find(|c| {
                    c.command_id() == command.as_str()
                        && c.turn_id() == Some(turn)
                        && is_accepted_root(c)
                })
                .ok_or_else(corrupt)?;
            let record =
                crate::runtime::continuation::terminal_record_for_command(ledger, receipt)?;
            usage = record.usage;
            super::typed::encode_terminal_result_record(&record).map_err(|_| corrupt())?
        }
        RootId::SessionWorkflow(workflow) => {
            let mut terminal = None;
            for record in ledger.iter_operations() {
                if record.root() != Some(root) {
                    continue;
                }
                if !record.is_folded() {
                    return Err(corrupt());
                }
                match record.operation() {
                    Operation::Workflow(op) if op.workflow == workflow => {
                        terminal = Some(encode(op.close().ok_or_else(corrupt)?)?);
                    }
                    Operation::Attempt(attempt) if attempt.dispatched() => {
                        let reported = match attempt.evidence() {
                            Some(AttemptEvidence::Summary(response)) => response.usage(),
                            _ => None,
                        };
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

#[cfg(test)]
pub(crate) fn operation_rows(
    prior: &DriverState,
    next: &DriverState,
) -> Result<Vec<RowDelta>, AgentError> {
    operation_delta_rows(prior, next, &next.ledger().delta_since(prior.ledger()))
}
pub(crate) fn operation_delta_rows(
    prior: &DriverState,
    next: &DriverState,
    delta: &crate::manifest::LedgerDelta<'_>,
) -> Result<Vec<RowDelta>, AgentError> {
    let mut rows = Vec::new();
    let before = prior.ledger();
    let ledger = next.ledger();
    let old = prior.live_root().map(|open| open.row.root);
    // A control has a command receipt, not a turn. Only an accepted root or
    // a session workflow gets a turns row.
    let new = next.lifecycle().operation_root().filter(|root| match root {
        RootId::Turn(turn) => {
            old == Some(*root)
                || ledger.iter_commands().any(|c| {
                    c.turn_id() == Some(*turn)
                        && is_accepted_root(c)
                        && ledger.command_operation(c).is_some_and(|r| {
                            r.operation()
                                .as_command()
                                .is_some_and(|command| command.turn == Some(*turn))
                                && !r.is_folded()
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
    command_rows(&mut rows, before, ledger, delta)?;
    for &(record, start) in &delta.advanced {
        match record.operation() {
            Operation::Command(_) => {}
            Operation::Workflow(workflow) => progress_row(
                &mut rows,
                workflow.op,
                &CommandRecord::Workflow(Box::new(workflow.clone())),
            )?,
            Operation::Attempt(attempt) => attempt_rows(
                &mut rows,
                old.or(new).ok_or_else(corrupt)?,
                ledger,
                attempt,
                start,
            )?,
            Operation::Call(call) => {
                call_rows(&mut rows, old.or(new).ok_or_else(corrupt)?, call, start)?;
            }
        }
    }
    // An in-memory retirement does not erase immutable phase rows. Mark the
    // open root's so reopen cannot count their dispatch twice, and delete
    // the progress rows retention released: outside the open root, the
    // ledger holds only workflows and the attempts a close retained.
    let open_attempts = prior.live_root().map_or_else(BTreeSet::new, |open| {
        open.attempts.iter().copied().collect::<BTreeSet<_>>()
    });
    for record in &delta.removed {
        match record.operation() {
            Operation::Command(_) => {}
            Operation::Call(call) => {
                if let Some(root) = old
                    && root == RootId::Turn(call.turn)
                {
                    rows.push(RowDelta::Call(CallPhaseRow {
                        op: call.op,
                        root,
                        phase: CallRowPhase::Retired,
                        body: None,
                        seq: crate::feed::FeedSeq::ZERO,
                    }));
                }
            }
            Operation::Attempt(attempt) => match old {
                Some(root) if open_attempts.contains(&attempt.op) => {
                    rows.push(RowDelta::Attempt(AttemptPhaseRow {
                        attempt: attempt.attempt,
                        root,
                        phase: AttemptRowPhase::Retired,
                        body: None,
                        seq: crate::feed::FeedSeq::ZERO,
                    }));
                }
                _ => rows.push(RowDelta::ForgetOperation(attempt.op)),
            },
            Operation::Workflow(workflow) => rows.push(RowDelta::ForgetOperation(workflow.op)),
        }
    }
    if old != new
        && let Some(open) = prior.live_root()
    {
        retain_attempts(&mut rows, ledger, &open.attempts)?;
        rows.push(close(ledger, open.row.root, &open.row.command)?);
        if let Some(root) = new {
            rows.push(RowDelta::AdmitRoot {
                root,
                command: admitting_command(ledger, root)?,
            });
        }
    }
    Ok(rows)
}

fn progress_row(
    rows: &mut Vec<RowDelta>,
    op: u64,
    record: &CommandRecord,
) -> Result<(), AgentError> {
    rows.push(RowDelta::Command(CommandRow {
        command: CommandRow::progress_key(op),
        op: Some(op),
        record: encode(record)?,
    }));
    Ok(())
}

fn counter(ledger: &RuntimeOperationLedger, command: &DurableCommandRecord) -> u64 {
    ledger
        .retired_counter()
        .filter(|(turn, _)| Some(*turn) == command.turn_id() && is_accepted_root(command))
        .map_or(0, |(_, count)| count)
}

fn command_rows(
    rows: &mut Vec<RowDelta>,
    before: &RuntimeOperationLedger,
    ledger: &RuntimeOperationLedger,
    delta: &crate::manifest::LedgerDelta<'_>,
) -> Result<(), AgentError> {
    let last = before
        .iter_commands()
        .next_back()
        .map_or(0, DurableCommandRecord::sequence);
    // Retire the exact receipt, including a rejection with no operation.
    // Otherwise a new use of the id conflicts with the old admission on disk.
    let mut commands = ledger.iter_commands().peekable();
    for command in before.iter_commands() {
        while commands
            .next_if(|c| c.sequence() < command.sequence())
            .is_some()
        {}
        if commands
            .next_if(|c| c.sequence() == command.sequence())
            .is_none()
        {
            rows.push(RowDelta::ForgetCommand(
                CommandId::new(command.command_id()).map_err(|_| corrupt())?,
            ));
        }
    }
    let changed = delta
        .advanced
        .iter()
        .map(|(op, _)| *op)
        .chain(delta.removed.iter().copied())
        .filter(|op| op.is_command())
        .map(LedgerOperation::operation_id)
        .collect::<std::collections::HashSet<_>>();
    for command in ledger.iter_commands() {
        // Retention may drop a finalized operation whose receipt it keeps.
        let retired = counter(ledger, command);
        if command.sequence() <= last
            && counter(before, command) == retired
            && !command.op().is_some_and(|id| changed.contains(&id))
        {
            continue;
        }
        let operation = ledger.command_operation(command);
        if command.sequence() > last
            && operation.is_none()
            && command.disposition() == DurableCommandDisposition::Accepted
        {
            return Err(corrupt());
        }
        let operation = operation
            .and_then(|record| record.operation().as_command())
            .cloned()
            .map(Box::new);
        rows.push(RowDelta::Command(CommandRow {
            command: command.command_id().to_owned(),
            op: command.op(),
            record: encode(&CommandRecord::Command {
                receipt: Box::new(command.clone()),
                operation,
                retired_attempts: retired,
            })?,
        }));
    }
    Ok(())
}

// Once the root closes its attempts are no longer returned by open(). Keep
// the newest provider (even a failure resets the prior paid-fold guard), the
// last usable response for attribution, and paid workflow evidence.
fn retain_attempts(
    rows: &mut Vec<RowDelta>,
    ledger: &RuntimeOperationLedger,
    attempts: &[u64],
) -> Result<(), AgentError> {
    let attempts: BTreeSet<_> = attempts.iter().copied().collect();
    let mut kept_latest = false;
    let mut kept_response = false;
    for op in attempts.into_iter().rev() {
        let Some(record) = ledger.operation(op) else {
            continue;
        };
        if !record.is_folded() {
            return Err(corrupt());
        }
        let Some(attempt) = record.operation().as_attempt() else {
            return Err(corrupt());
        };
        let response = !kept_response && super::completed_provider_response(record);
        if kept_latest && !response && matches!(attempt.root, RootId::Turn(_)) {
            continue;
        }
        kept_latest = true;
        kept_response |= response;
        progress_row(
            rows,
            op,
            &CommandRecord::RetainedAttempt(Box::new(attempt.clone())),
        )?;
    }
    Ok(())
}

/// The `commands` row of `receipt` and the operation it admitted, for tests
/// that store a shape no writer of this build produces.
#[cfg(test)]
pub(in crate::runtime) fn command_row(
    receipt: &DurableCommandRecord,
    operation: Option<CommandOp>,
) -> Result<CommandRow, AgentError> {
    Ok(CommandRow {
        command: receipt.command_id().to_owned(),
        op: receipt.op(),
        record: encode(&CommandRecord::Command {
            receipt: Box::new(receipt.clone()),
            operation: operation.map(Box::new),
            retired_attempts: 0,
        })?,
    })
}

/// The `@{op}` progress row of a workflow or of an attempt a closed root
/// retained, for tests that pin or damage one.
#[cfg(test)]
pub(in crate::runtime) fn progress_row_of(
    operation: &LedgerOperation,
) -> Result<CommandRow, AgentError> {
    let record = match operation.operation() {
        Operation::Workflow(workflow) => CommandRecord::Workflow(Box::new(workflow.clone())),
        Operation::Attempt(attempt) => CommandRecord::RetainedAttempt(Box::new(attempt.clone())),
        _ => return Err(corrupt()),
    };
    let mut rows = Vec::new();
    progress_row(&mut rows, operation.operation_id(), &record)?;
    match rows.pop() {
        Some(RowDelta::Command(row)) => Ok(row),
        _ => Err(corrupt()),
    }
}

/// The terminal and usage bodies the close of `root`, admitted by
/// `command`, writes over `ledger`, for tests that pin them.
#[cfg(test)]
pub(in crate::runtime) fn close_bodies_of(
    ledger: &RuntimeOperationLedger,
    root: RootId,
    command: &CommandId,
) -> Result<(Vec<u8>, Vec<u8>), AgentError> {
    match close(ledger, root, command)? {
        RowDelta::CloseRoot {
            terminal, usage, ..
        } => Ok((terminal, usage)),
        _ => Err(corrupt()),
    }
}

/// An attempt's phase rows as an open root of `ledger` writes them.
#[cfg(test)]
pub(in crate::runtime) fn attempt_rows_of(
    ledger: &RuntimeOperationLedger,
    operation: &LedgerOperation,
) -> Result<Vec<AttemptPhaseRow>, AgentError> {
    let attempt = operation.operation().as_attempt().ok_or_else(corrupt)?;
    let mut rows = Vec::new();
    attempt_rows(&mut rows, attempt.root, ledger, attempt, 0)?;
    rows.into_iter()
        .map(|row| match row {
            RowDelta::Attempt(row) => Ok(row),
            _ => Err(corrupt()),
        })
        .collect()
}

fn call_intent_row(intent: &CallIntent) -> CallRowIntent {
    match *intent {
        CallIntent::Effect {
            attempt,
            call,
            source_index,
            mutating,
        } => CallRowIntent {
            attempt: Some(attempt),
            call: Some(call),
            source_index: Some(source_index),
            kind: CallKind::Effect,
            mutating,
        },
        CallIntent::Decision { attempt, call } => CallRowIntent {
            attempt: Some(attempt),
            call: Some(call),
            source_index: None,
            kind: CallKind::Decision,
            mutating: true,
        },
        CallIntent::Process { .. } => CallRowIntent {
            attempt: None,
            call: None,
            source_index: None,
            kind: CallKind::ProcessSession,
            mutating: true,
        },
    }
}

fn call_row_phase(intent: &CallIntent, phase: &CallPhase) -> CallRowPhase {
    match phase {
        CallPhase::Prepared => CallRowPhase::Prepared(call_intent_row(intent)),
        CallPhase::DecisionRequired => CallRowPhase::DecisionRequired,
        CallPhase::Claimed { .. } => CallRowPhase::Claimed,
        CallPhase::Dispatched => CallRowPhase::Dispatched,
        CallPhase::Unresolved(_) => CallRowPhase::Unresolved,
        CallPhase::Settled {
            not_dispatched: true,
            ..
        } => CallRowPhase::Settled(CallRowOutcome::NotRun),
        CallPhase::Settled {
            report: CallReport::Effect { result: Err(_), .. },
            ..
        } => CallRowPhase::Settled(CallRowOutcome::Failed),
        CallPhase::Settled { .. } => CallRowPhase::Settled(CallRowOutcome::Completed),
        CallPhase::Folded(_) => CallRowPhase::Folded,
    }
}

fn call_rows(
    rows: &mut Vec<RowDelta>,
    root: RootId,
    call: &CallOp,
    start: usize,
) -> Result<(), AgentError> {
    for phase in &call.phases[start..] {
        let body = match phase {
            CallPhase::Prepared => encode(&PreparedCall {
                intent: call.intent,
                request: call.request.clone(),
            })?,
            phase => encode(phase)?,
        };
        rows.push(RowDelta::Call(CallPhaseRow {
            op: call.op,
            root,
            phase: call_row_phase(&call.intent, phase),
            body: Some(body),
            seq: crate::feed::FeedSeq::ZERO,
        }));
    }
    Ok(())
}

fn purpose(root: RootId, provider: RootId) -> Result<AttemptPurpose, AgentError> {
    match (root, provider) {
        (RootId::Turn(_), RootId::SessionWorkflow(_)) => Ok(AttemptPurpose::InTurnCompaction),
        _ if root != provider => Err(corrupt()),
        (RootId::Turn(_), _) => Ok(AttemptPurpose::Round),
        (RootId::SessionWorkflow(_), _) => Ok(AttemptPurpose::WorkflowCompaction),
    }
}

// A response that calls tools may pause for an effect decision, which restores
// the exact plan. Response attribution also needs the prepared authority,
// absent from the seven-field projection.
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

/// Whether a round's evidence needs the full prepared call to be read.
fn evidence_needs_authority(evidence: &AttemptEvidence) -> bool {
    matches!(evidence, AttemptEvidence::Round(outcome)
        if outcome.response().is_some_and(needs_authority))
}

/// The first phase whose row carries the full prepared call: a compaction
/// attempt's prepared row; a relayed round's dispatch, since the adapter
/// needs the full call to reattach a journal; a direct round's first relay
/// retry; and otherwise the outcome a response's attribution reads.
fn carries_prepared(attempt: &AttemptOp) -> Option<usize> {
    if matches!(attempt.root, RootId::SessionWorkflow(_)) {
        return Some(0);
    }
    let mut relayed = false;
    for (index, phase) in attempt.phases.iter().enumerate() {
        match phase {
            AttemptPhase::Dispatched(relay) => {
                relayed = !matches!(relay, super::typed::Relay::Direct);
                if relayed {
                    return Some(index);
                }
            }
            AttemptPhase::RelayRetry { relay, .. }
                if !relayed && !matches!(relay, super::typed::Relay::Direct) =>
            {
                return Some(index);
            }
            AttemptPhase::Settled { evidence, .. }
            | AttemptPhase::Unresolved(super::typed::AttemptUnobserved::Reported(evidence))
                if !relayed && evidence_needs_authority(evidence) =>
            {
                return Some(index);
            }
            _ => {}
        }
    }
    None
}

fn attempt_row_phase(
    attempt: &AttemptOp,
    index: usize,
    round: Option<u32>,
    purpose: AttemptPurpose,
) -> Result<AttemptRowPhase, AgentError> {
    Ok(match &attempt.phases[index] {
        AttemptPhase::Prepared => AttemptRowPhase::Prepared {
            op: attempt.op,
            purpose,
            round,
        },
        AttemptPhase::Dispatched(_) => AttemptRowPhase::Dispatched,
        AttemptPhase::RelayRetry { .. } => AttemptRowPhase::Bound,
        AttemptPhase::Unresolved(_) => AttemptRowPhase::Unresolved,
        AttemptPhase::Settled {
            not_dispatched,
            evidence,
        } => {
            let (outcome, usage) = match evidence {
                AttemptEvidence::Round(outcome) => (
                    if outcome.response().is_some() {
                        AttemptOutcome::Completed
                    } else {
                        AttemptOutcome::Failed
                    },
                    outcome.usage,
                ),
                AttemptEvidence::Summary(response) => (AttemptOutcome::Completed, response.usage()),
                AttemptEvidence::Failure(_) | AttemptEvidence::RelayUnclaimed => {
                    (AttemptOutcome::Failed, None)
                }
            };
            AttemptRowPhase::Settled {
                outcome: if *not_dispatched {
                    AttemptOutcome::NotDispatched
                } else {
                    outcome
                },
                usage: usage.as_ref().map(encode).transpose()?,
            }
        }
        AttemptPhase::Folded(_) => AttemptRowPhase::Folded,
    })
}

fn attempt_rows(
    rows: &mut Vec<RowDelta>,
    root: RootId,
    ledger: &RuntimeOperationLedger,
    attempt: &AttemptOp,
    start: usize,
) -> Result<(), AgentError> {
    let purpose = purpose(root, attempt.root)?;
    let round = if purpose == AttemptPurpose::Round {
        let count = ledger
            .iter_operations()
            .take_while(|r| r.operation_id() <= attempt.op)
            .filter(|r| {
                r.operation()
                    .as_attempt()
                    .is_some_and(|other| other.root == attempt.root)
            })
            .count();
        Some(u32::try_from(count).map_err(|_| corrupt())?)
    } else {
        None
    };
    let carries = carries_prepared(attempt);
    for index in start..attempt.phases.len() {
        let body = AttemptRow {
            phase: attempt.phases[index].clone(),
            projection: (index == 0).then(|| Box::new(attempt.projection())),
            prepared: if carries == Some(index) {
                attempt.prepared().cloned().map(Box::new)
            } else {
                None
            },
        };
        rows.push(RowDelta::Attempt(AttemptPhaseRow {
            attempt: attempt.attempt,
            root,
            phase: attempt_row_phase(attempt, index, round, purpose)?,
            body: Some(encode(&body)?),
            seq: crate::feed::FeedSeq::ZERO,
        }));
    }
    Ok(())
}

fn read_attempt(rows: &[AttemptPhaseRow]) -> Result<LedgerOperation, AgentError> {
    let (first, _) = rows.split_first().ok_or_else(corrupt)?;
    let AttemptRowPhase::Prepared {
        op,
        purpose: stored,
        round,
    } = first.phase
    else {
        return Err(corrupt());
    };
    let mut phases = Vec::with_capacity(rows.len());
    let mut projection = None;
    let mut prepared: Option<Box<PreparedCallRecord>> = None;
    for (index, row) in rows.iter().enumerate() {
        if row.attempt != first.attempt || row.root != first.root {
            return Err(corrupt());
        }
        let body: AttemptRow = decode(row.body.as_deref().ok_or_else(corrupt)?)?;
        if (index == 0) != body.projection.is_some() {
            return Err(corrupt());
        }
        projection = projection.or(body.projection);
        if body.prepared.is_some() {
            if prepared.is_some() {
                return Err(corrupt());
            }
            prepared = body.prepared;
        }
        if let AttemptPhase::Settled { evidence, .. }
        | AttemptPhase::Unresolved(super::typed::AttemptUnobserved::Reported(evidence)) =
            &body.phase
            && evidence_needs_authority(evidence)
            && prepared.is_none()
        {
            return Err(corrupt());
        }
        phases.push(body.phase);
    }
    let projection = projection.ok_or_else(corrupt)?;
    let provider = projection.operation_root();
    if projection.attempt_id() != first.attempt
        || stored != purpose(first.root, provider)?
        || round.is_some() != (stored == AttemptPurpose::Round)
        || round == Some(0)
    {
        return Err(corrupt());
    }
    let request = match prepared {
        Some(prepared) if prepared.round_record() == *projection => {
            AttemptRequest::Prepared(prepared)
        }
        Some(_) => return Err(corrupt()),
        None => AttemptRequest::Projection(projection),
    };
    request.check_bound(provider).map_err(|_| corrupt())?;
    let attempt = AttemptOp {
        op,
        attempt: first.attempt,
        root: provider,
        request,
        phases,
    };
    // Every row's summary columns are the ones this attempt writes.
    for (index, row) in rows.iter().enumerate() {
        if attempt_row_phase(&attempt, index, round, stored)? != row.phase {
            return Err(corrupt());
        }
    }
    let operation = Operation::Attempt(attempt);
    operation.check().map_err(|_| corrupt())?;
    Ok(LedgerOperation::new(operation))
}

impl RuntimeOperationLedger {
    /// Reconstructs the exact call phases present at a historical checkpoint.
    ///
    /// # Errors
    /// Returns a store integrity error for missing or inconsistent phases.
    pub(crate) fn call_from_rows(rows: &[CallPhaseRow]) -> Result<LedgerOperation, AgentError> {
        // A retirement marker is not a phase: the call is what it recorded.
        let rows = match rows.split_last() {
            Some((last, kept)) if last.phase == CallRowPhase::Retired => kept,
            _ => rows,
        };
        let (first, rest) = rows.split_first().ok_or_else(corrupt)?;
        let CallRowPhase::Prepared(_) = first.phase else {
            return Err(corrupt());
        };
        let RootId::Turn(turn) = first.root else {
            return Err(corrupt());
        };
        let body = first.body.as_deref().ok_or_else(corrupt)?;
        let PreparedCall { intent, request } = decode(body)?;
        // The exact row wraps the request, so a small row proves the request fits.
        if body.len() > crate::manifest::MAX_RUNTIME_OPERATION_COMPONENT_BYTES {
            request.check_bound().map_err(|_| corrupt())?;
        }
        let mut phases = vec![CallPhase::Prepared];
        for row in rest {
            if row.op != first.op || row.root != first.root {
                return Err(corrupt());
            }
            let phase: CallPhase = decode(row.body.as_deref().ok_or_else(corrupt)?)?;
            if matches!(phase, CallPhase::Prepared) {
                return Err(corrupt());
            }
            phases.push(phase);
        }
        for (row, phase) in rows.iter().zip(&phases) {
            if call_row_phase(&intent, phase) != row.phase {
                return Err(corrupt());
            }
        }
        let operation = Operation::Call(CallOp {
            op: first.op,
            turn,
            intent,
            request,
            phases,
        });
        operation.check().map_err(|_| corrupt())?;
        Ok(LedgerOperation::new(operation))
    }

    pub(crate) fn from_rows(rows: &OpenedRows) -> Result<(Self, Vec<CommandId>), AgentError> {
        let mut commands = Vec::new();
        let mut records = Vec::new();
        let mut counters = Vec::new();
        let root = rows.open_root.as_ref().map(|open| open.root.root);
        for row in &rows.commands {
            match decode::<CommandRecord>(&row.record)? {
                CommandRecord::Command {
                    receipt,
                    operation,
                    retired_attempts,
                } => {
                    let accepted = receipt.disposition() == DurableCommandDisposition::Accepted;
                    if CommandId::new(&row.command).is_err()
                        || receipt.command_id() != row.command.as_str()
                        || row.op.is_some() != accepted
                        || operation.as_ref().is_some_and(|op| Some(op.op) != row.op)
                    {
                        return Err(corrupt());
                    }
                    let receipt = match row.op {
                        Some(op) => receipt.with_op(op).map_err(|_| corrupt())?,
                        None => *receipt,
                    };
                    if let Some(operation) = operation {
                        if is_accepted_root(&receipt) && operation.turn != receipt.turn_id() {
                            return Err(corrupt());
                        }
                        if retired_attempts != 0 {
                            if !is_accepted_root(&receipt) {
                                return Err(corrupt());
                            }
                            counters
                                .push((receipt.turn_id().ok_or_else(corrupt)?, retired_attempts));
                        }
                        let operation = Operation::Command(*operation);
                        operation.check().map_err(|_| corrupt())?;
                        let operation = LedgerOperation::new(operation);
                        // An idle control cannot create turn debt on reopen:
                        // only the open root's work, an admitted root and
                        // folded history come back. The receipt stays. A
                        // cancel of a turn the driver no longer knows stores
                        // a rejected receipt, which has no operation. A
                        // cancel of a finished turn the driver still has
                        // registered stores an accepted control and settles
                        // it in the next commit, so a reopen between the two
                        // reads that control unsettled under a closed root
                        // and drops it here.
                        if (root.is_some() && operation.root() == root)
                            || is_accepted_root(&receipt)
                            || operation.is_folded()
                        {
                            records.push(operation);
                        }
                    }
                    commands.push(receipt);
                }
                CommandRecord::Workflow(workflow) => {
                    progress_op(row, workflow.op, rows.session.next_op)?;
                    workflow.request.check_bound().map_err(|_| corrupt())?;
                    let operation = Operation::Workflow(*workflow);
                    operation.check().map_err(|_| corrupt())?;
                    records.push(LedgerOperation::new(operation));
                }
                CommandRecord::RetainedAttempt(attempt) => {
                    progress_op(row, attempt.op, rows.session.next_op)?;
                    attempt
                        .request
                        .check_bound(attempt.root)
                        .map_err(|_| corrupt())?;
                    let operation = Operation::Attempt(*attempt);
                    operation.check().map_err(|_| corrupt())?;
                    let operation = LedgerOperation::new(operation);
                    if !operation.is_folded() {
                        return Err(corrupt());
                    }
                    records.push(operation);
                }
            }
        }
        if let Some(open) = &rows.open_root {
            for group in open.calls.chunk_by(|a, b| a.op == b.op) {
                if group.iter().any(|row| row.root != open.root.root) {
                    return Err(corrupt());
                }
                if group
                    .last()
                    .is_some_and(|row| row.phase == CallRowPhase::Retired)
                {
                    continue;
                }
                records.push(Self::call_from_rows(group)?);
            }
            for group in open.attempts.chunk_by(|a, b| a.attempt == b.attempt) {
                if group.iter().any(|row| row.root != open.root.root) {
                    return Err(corrupt());
                }
                if group
                    .last()
                    .is_some_and(|row| row.phase == AttemptRowPhase::Retired)
                {
                    continue;
                }
                records.push(read_attempt(group)?);
            }
        }
        let mut counters = counters.into_iter();
        let counter = counters.next();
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

/// A progress row is keyed by its operation, which this session allocated.
fn progress_op(row: &CommandRow, op: u64, next_op: u64) -> Result<(), AgentError> {
    if row.op != Some(op) || row.command != CommandRow::progress_key(op) || op >= next_op {
        return Err(corrupt());
    }
    Ok(())
}

/// A call's phase rows as its commits wrote them: phase `index` in the commit
/// with feed sequence `seqs[index]`.
#[cfg(test)]
pub(in crate::runtime) fn call_rows_at(
    operation: &LedgerOperation,
    seqs: &[u64],
) -> Result<Vec<CallPhaseRow>, AgentError> {
    let call = operation.operation().as_call().ok_or_else(corrupt)?;
    let mut rows = Vec::new();
    call_rows(&mut rows, RootId::Turn(call.turn), call, 0)?;
    rows.into_iter()
        .zip(seqs)
        .map(|(row, seq)| match row {
            RowDelta::Call(row) => Ok(CallPhaseRow {
                seq: crate::feed::FeedSeq::new(*seq),
                ..row
            }),
            _ => Err(corrupt()),
        })
        .collect()
}
