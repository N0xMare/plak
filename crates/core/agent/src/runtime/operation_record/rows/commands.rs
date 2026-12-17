//! Admission receipts and their associated progress. The receipt and the
//! operation share a row so a control cannot be mistaken for a root just
//! because both commands name the same turn.

use super::{
    AgentError, BTreeMap, BTreeSet, CommandId, DurableCommandDisposition, DurableCommandRecord,
    Kind, Record, RootId, RowDelta, RuntimeOperationLedger, State, Stored, corrupt, encode,
    is_accepted_root,
};
use crate::session::rows::{AttemptPhase, CommandRow, OpenRoot};

pub(super) fn internal_id(op: u64) -> Result<CommandId, AgentError> {
    CommandId::new(format!("plakous:operation:{op}")).map_err(|_| corrupt())
}

pub(super) fn metadata(
    rows: &mut Vec<RowDelta>,
    op: u64,
    record: &Stored,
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

// Command inputs exclude caller ids. Pair equal inputs in allocation order,
// newest first, because retention can discard old finalized control operations.
fn associations(ledger: &RuntimeOperationLedger) -> BTreeMap<u64, &Record> {
    let mut requests = BTreeMap::<_, Vec<_>>::new();
    for record in ledger.operations() {
        if matches!(record.kind(), Kind::Command { .. }) {
            requests
                .entry(record.request().bytes())
                .or_default()
                .push(record);
        }
    }
    ledger
        .commands()
        .into_iter()
        .rev()
        .filter_map(|command| {
            if command.disposition() == DurableCommandDisposition::Rejected {
                return None;
            }
            let matches = requests.get_mut(command.command_component().bytes())?;
            let index = if is_accepted_root(command) {
                matches.iter().rposition(|r| {
                    super::operation_root(r) == command.turn_id().map(RootId::Turn)
                })?
            } else {
                matches.len().checked_sub(1)?
            };
            Some((command.sequence(), matches.remove(index)))
        })
        .collect()
}

pub(super) fn append(
    rows: &mut Vec<RowDelta>,
    before: &RuntimeOperationLedger,
    ledger: &RuntimeOperationLedger,
) -> Result<(), AgentError> {
    let last = before.commands().last().map_or(0, |c| c.sequence());
    // Retire the exact receipt, including a rejection with no operation.
    // Otherwise a new use of the id conflicts with the old admission on disk.
    let commands = ledger.commands();
    for command in before.commands() {
        if commands
            .binary_search_by_key(&command.sequence(), |c| c.sequence())
            .is_err()
        {
            rows.push(RowDelta::ForgetCommand(
                CommandId::new(command.command_id()).map_err(|_| corrupt())?,
            ));
        }
    }
    let associated = associations(ledger);
    for command in commands {
        let operation = associated.get(&command.sequence()).copied();
        let retired = counter(ledger, command);
        if command.sequence() <= last
            && counter(before, command) == retired
            && operation
                .is_none_or(|record| before.operation(record.operation_id()) == Some(record))
        {
            continue;
        }
        if operation.is_none() && command.disposition() == DurableCommandDisposition::Accepted {
            return Err(corrupt());
        }
        rows.push(RowDelta::Command(CommandRow {
            command: command.command_id().to_owned(),
            op: operation.map(Record::operation_id),
            record: encode(&Stored::Command {
                receipt: Box::new(command.clone()),
                operation: operation.map(|record| {
                    (
                        super::super::operation_turn_id(record),
                        record.transitions().to_vec(),
                    )
                }),
                retired,
            })?,
        }));
    }
    // An in-memory retirement does not erase immutable phase rows. Mark
    // which ones were counted so reopen cannot count their dispatch twice.
    for record in before.operations() {
        let op = record.operation_id();
        if ledger.operation(op).is_none() {
            metadata(rows, op, &Stored::Retired)?;
        }
    }
    Ok(())
}

// Once the root closes its attempts are no longer returned by open(). Keep
// the newest provider (even a failure resets the prior paid-fold guard), the
// last usable response for attribution, and paid workflow evidence.
pub(super) fn retain_providers(
    rows: &mut Vec<RowDelta>,
    ledger: &RuntimeOperationLedger,
    open: &OpenRoot,
) -> Result<(), AgentError> {
    let attempts: BTreeSet<_> = open
        .attempts
        .iter()
        .filter_map(|row| match row.phase {
            AttemptPhase::Prepared { op, .. } => Some(op),
            _ => None,
        })
        .collect();
    let mut kept_latest = false;
    let mut kept_response = false;
    for op in attempts.into_iter().rev() {
        let Some(record) = ledger.operation(op) else {
            continue;
        };
        if !matches!(record.state(), State::Finalized(_)) {
            return Err(corrupt());
        }
        let Kind::Provider { root, .. } = record.kind() else {
            return Err(corrupt());
        };
        let response = !kept_response && super::super::completed_provider_response(record);
        if kept_latest && !response && matches!(root, RootId::Turn(_)) {
            continue;
        }
        kept_latest = true;
        kept_response |= response;
        rows.retain(|row| !matches!(row, RowDelta::Command(command) if command.op == Some(op)));
        // Store a large response only once when finalization reuses it.
        let (previous, fold) = match record.transitions() {
            [before @ .., last, finalized] if super::repeats_evidence(last, finalized) => {
                let previous = Record::new(
                    op,
                    record.kind().clone(),
                    record.request().clone(),
                    record.transitions()[..=before.len()].to_vec(),
                )
                .map_err(|_| corrupt())?;
                (previous, Some(finalized.checkpoint_id()))
            }
            _ => (record.clone(), None),
        };
        metadata(
            rows,
            op,
            &Stored::PreviousProvider(Box::new(previous), fold),
        )?;
    }
    Ok(())
}
