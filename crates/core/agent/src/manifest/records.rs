//! Ordered in-memory command receipts and typed operations. The store owns
//! the allocation high-water mark even when the last call belongs to a
//! closed root.

use std::collections::BTreeSet;
use std::sync::Arc;

use super::{DurableCommandRecord, DurableOperationKind, MAX_RUNTIME_RECORDS, StateError, TurnId};
use crate::runtime::LedgerOperation;

/// The driver's live records in command sequence and operation id order.
#[derive(Clone, Debug)]
pub struct RuntimeOperationLedger {
    commands: Arc<Vec<Arc<DurableCommandRecord>>>,
    operations: Arc<Vec<Arc<LedgerOperation>>>,
    next_op: u64,
    retired_local_tool_attempts: Option<(TurnId, u64)>,
    // Staged retirement evidence is checked and discarded before publication.
    retirement_source: Option<Box<LiveRetirementProof>>,
}

#[derive(Clone, Debug)]
struct LiveRetirementProof {
    source: RuntimeOperationLedger,
    owned: BTreeSet<TurnId>,
}

pub(crate) enum RetentionAnchor {
    ExistingHighest,
    NewRecord(Box<LedgerOperation>),
}

#[derive(Default)]
pub(crate) struct LedgerDelta<'a> {
    pub(crate) advanced: Vec<(&'a LedgerOperation, usize)>,
    pub(crate) removed: Vec<&'a LedgerOperation>,
}

impl PartialEq for RuntimeOperationLedger {
    fn eq(&self, other: &Self) -> bool {
        self.next_op == other.next_op
            && self.retired_local_tool_attempts == other.retired_local_tool_attempts
            && self.commands == other.commands
            && self.operations == other.operations
    }
}

fn process_session(operation: &LedgerOperation) -> Option<crate::manifest::ProcessSessionId> {
    match operation.kind() {
        DurableOperationKind::ProcessSession { session_id, .. } => Some(*session_id),
        _ => None,
    }
}

impl RuntimeOperationLedger {
    /// Orders the records, rejecting duplicate commands, operations and process lifetimes.
    pub(crate) fn new(
        mut commands: Vec<DurableCommandRecord>,
        mut operations: Vec<LedgerOperation>,
    ) -> Result<Self, StateError> {
        if commands.len() > MAX_RUNTIME_RECORDS || operations.len() > MAX_RUNTIME_RECORDS {
            return Err(StateError::RecordLimit);
        }
        commands.sort_by_key(DurableCommandRecord::sequence);
        operations.sort_by_key(LedgerOperation::operation_id);
        let mut command_ids = BTreeSet::new();
        let mut sessions = BTreeSet::new();
        if commands.iter().any(|c| !command_ids.insert(c.command_id()))
            || commands.windows(2).any(|p| p[0].sequence == p[1].sequence)
            || operations
                .windows(2)
                .any(|p| p[0].operation_id() == p[1].operation_id())
            || operations
                .iter()
                .filter_map(process_session)
                .any(|session| !sessions.insert(session))
        {
            return Err(StateError::InvalidLedger);
        }
        let next_op = operations
            .last()
            .map_or(0, LedgerOperation::operation_id)
            .checked_add(1)
            .ok_or(StateError::InvalidLedger)?;
        Ok(Self {
            commands: Arc::new(commands.into_iter().map(Arc::new).collect()),
            operations: Arc::new(operations.into_iter().map(Arc::new).collect()),
            next_op,
            retired_local_tool_attempts: None,
            retirement_source: None,
        })
    }

    /// Returns the next unallocated operation id.
    #[must_use]
    pub const fn next_op(&self) -> u64 {
        self.next_op
    }

    pub(crate) fn with_next_op(mut self, next: u64) -> Result<Self, StateError> {
        if next < self.next_op {
            return Err(StateError::InvalidLedger);
        }
        self.next_op = next;
        Ok(self)
    }

    /// Returns command records in admission order.
    #[must_use]
    pub fn commands(&self) -> Vec<&DurableCommandRecord> {
        self.iter_commands().collect()
    }

    /// Returns operations in allocation order.
    #[must_use]
    pub fn operations(&self) -> Vec<&LedgerOperation> {
        self.iter_operations().collect()
    }

    pub(crate) fn iter_commands(
        &self,
    ) -> impl DoubleEndedIterator<Item = &DurableCommandRecord> + ExactSizeIterator {
        self.commands.iter().map(Arc::as_ref)
    }

    pub(crate) fn iter_operations(
        &self,
    ) -> impl DoubleEndedIterator<Item = &LedgerOperation> + ExactSizeIterator {
        self.operations.iter().map(Arc::as_ref)
    }

    pub(crate) fn operation(&self, id: u64) -> Option<&LedgerOperation> {
        let index = self
            .operations
            .binary_search_by_key(&id, |r| r.operation_id())
            .ok()?;
        Some(&self.operations[index])
    }

    /// Merge allocation order once for validation, storage and feed publication.
    pub(crate) fn delta_since<'a>(&'a self, parent: &'a Self) -> LedgerDelta<'a> {
        let mut delta = LedgerDelta::default();
        if Arc::ptr_eq(&self.operations, &parent.operations) {
            return delta;
        }
        let mut before = parent.iter_operations().peekable();
        for record in self.iter_operations() {
            let id = record.operation_id();
            while let Some(old) = before.next_if(|old| old.operation_id() < id) {
                delta.removed.push(old);
            }
            let start = before
                .next_if(|old| old.operation_id() == id)
                .map_or(0, LedgerOperation::phase_count);
            if record.phase_count() > start {
                delta.advanced.push((record, start));
            }
        }
        delta.removed.extend(before);
        delta
    }

    /// The operation an accepted command admitted, while the ledger keeps it.
    pub(crate) fn command_operation(
        &self,
        command: &DurableCommandRecord,
    ) -> Option<&LedgerOperation> {
        command
            .op()
            .and_then(|op| self.operation(op))
            .filter(|operation| operation.is_command())
    }

    /// The command that admitted a command operation.
    pub(crate) fn operation_command(
        &self,
        operation: &LedgerOperation,
    ) -> Option<&DurableCommandRecord> {
        if !operation.is_command() {
            return None;
        }
        self.commands
            .iter()
            .map(Arc::as_ref)
            .find(|command| command.op() == Some(operation.operation_id()))
    }

    pub(crate) fn command_count(&self) -> usize {
        self.commands.len()
    }

    pub(crate) fn operation_count(&self) -> usize {
        self.operations.len()
    }

    pub(super) fn unresolved_operation_count(&self) -> usize {
        self.operations.iter().filter(|r| !r.is_folded()).count()
    }

    /// Appends one command in admission order.
    pub fn append_command(&self, record: DurableCommandRecord) -> Result<Self, StateError> {
        if self.command_count() >= MAX_RUNTIME_RECORDS
            || self
                .commands
                .last()
                .is_some_and(|last| last.sequence >= record.sequence)
            || self
                .commands
                .iter()
                .any(|c| c.command_id == record.command_id)
        {
            return Err(StateError::InvalidLedger);
        }
        let mut next = self.clone();
        Arc::make_mut(&mut next.commands).push(Arc::new(record));
        Ok(next)
    }

    /// Appends a newly allocated operation.
    pub(crate) fn append_operation(&self, operation: LedgerOperation) -> Result<Self, StateError> {
        self.clone().push_operation(operation)
    }

    pub(crate) fn push_operation(mut self, operation: LedgerOperation) -> Result<Self, StateError> {
        if self.operation_count() >= MAX_RUNTIME_RECORDS
            || operation.operation_id() < self.next_op
            || process_session(&operation).is_some_and(|session| {
                self.operations
                    .iter()
                    .any(|prior| process_session(prior) == Some(session))
            })
        {
            return Err(StateError::InvalidLedger);
        }
        self.next_op = operation
            .operation_id()
            .checked_add(1)
            .ok_or(StateError::InvalidLedger)?;
        Arc::make_mut(&mut self.operations).push(Arc::new(operation));
        Ok(self)
    }

    /// Replaces one operation with a strict extension of its phases.
    pub(crate) fn replace_operation(
        mut self,
        operation: LedgerOperation,
    ) -> Result<Self, StateError> {
        let index = self
            .operations
            .binary_search_by_key(&operation.operation_id(), |r| r.operation_id())
            .map_err(|_| StateError::InvalidLedger)?;
        let prior = &self.operations[index];
        if operation.kind() != prior.kind() || operation.phase_count() <= prior.phase_count() {
            return Err(StateError::InvalidLedger);
        }
        Arc::make_mut(&mut self.operations)[index] = Arc::new(operation);
        Ok(self)
    }

    /// Replaces one operation's newest phase, which the commit being built
    /// added, with `operation`'s.
    pub(crate) fn rewrite_newest_phase(
        &self,
        operation: LedgerOperation,
    ) -> Result<Self, StateError> {
        let index = self
            .operations
            .binary_search_by_key(&operation.operation_id(), |r| r.operation_id())
            .map_err(|_| StateError::InvalidLedger)?;
        let prior = &self.operations[index];
        if operation.kind() != prior.kind() || operation.phase_count() != prior.phase_count() {
            return Err(StateError::InvalidLedger);
        }
        let mut next = self.clone();
        Arc::make_mut(&mut next.operations)[index] = Arc::new(operation);
        Ok(next)
    }

    /// Without the folded operations `ops`; the commands and the next
    /// operation id stay.
    pub(crate) fn without_operations(&self, ops: &BTreeSet<u64>) -> Result<Self, StateError> {
        if ops.iter().any(|op| {
            self.operation(*op)
                .is_some_and(|record| !record.is_folded())
        }) {
            return Err(StateError::InvalidLedger);
        }
        let mut next = self.clone();
        Arc::make_mut(&mut next.operations).retain(|record| !ops.contains(&record.operation_id()));
        Ok(next)
    }

    pub(crate) fn retained(
        &self,
        anchor: RetentionAnchor,
        mut keep_command: impl FnMut(&DurableCommandRecord) -> bool,
        mut keep: impl FnMut(&LedgerOperation) -> bool,
    ) -> Result<Self, StateError> {
        let mut retained = self.clone();
        let last_command = self.commands.last().map(|r| r.sequence);
        Arc::make_mut(&mut retained.commands)
            .retain(|r| keep_command(r) || Some(r.sequence) == last_command);
        let highest = self.operations.last().map(|r| r.operation_id());
        let mut records = Vec::new();
        for record in self.operations.iter() {
            if keep(record)
                || matches!(anchor, RetentionAnchor::ExistingHighest)
                    && Some(record.operation_id()) == highest
            {
                records.push(Arc::clone(record));
            } else if !record.is_folded() {
                return Err(StateError::InvalidLedger);
            }
        }
        retained.operations = Arc::new(records);
        if let RetentionAnchor::NewRecord(record) = anchor {
            retained = retained.append_operation(*record)?;
        }
        retained.with_retired_attempts(self.retired_counter())
    }

    pub(crate) fn retired_attempts(&self, turn_id: TurnId) -> u64 {
        self.retired_local_tool_attempts
            .filter(|(root, _)| *root == turn_id)
            .map_or(0, |(_, n)| n)
    }

    pub(crate) const fn retired_counter(&self) -> Option<(TurnId, u64)> {
        self.retired_local_tool_attempts
    }

    pub(crate) fn retirement_source(&self) -> Option<&Self> {
        self.retirement_source.as_ref().map(|proof| &proof.source)
    }

    pub(crate) fn with_retirement_source(
        mut self,
        source: &Self,
        owned: &BTreeSet<TurnId>,
    ) -> Self {
        let mut proof = source.retirement_source.clone().unwrap_or_else(|| {
            Box::new(LiveRetirementProof {
                source: source.clone(),
                owned: BTreeSet::new(),
            })
        });
        proof.owned.extend(owned);
        self.retirement_source = Some(proof);
        self
    }

    fn root_command(&self, turn: TurnId) -> Option<&LedgerOperation> {
        self.operations
            .iter()
            .map(Arc::as_ref)
            .find(|record| matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) } if *bound == turn))
    }

    pub(crate) fn retirement_preserves_owned_roots(&self) -> bool {
        self.retirement_source.as_ref().is_none_or(|proof| {
            proof.owned.iter().all(|turn| {
                let Some(root) = proof.source.root_command(*turn) else {
                    return false;
                };
                self.operation(root.operation_id()).is_some()
                    && proof.source.operation_command(root).is_some_and(|command| {
                        command.turn_id() == Some(*turn)
                            && self.commands.iter().any(|kept| kept.as_ref() == command)
                    })
            })
        })
    }

    pub(crate) fn without_retirement_source(mut self) -> Self {
        self.retirement_source = None;
        self
    }

    pub(crate) fn preserves_retired_counter_of(&self, prior: &Self) -> bool {
        if self.retired_counter() == prior.retired_counter() {
            return true;
        }
        let Some((root, _)) = prior.retired_counter() else {
            return false;
        };
        self.retired_counter().is_none()
            && prior
                .root_command(root)
                .is_some_and(LedgerOperation::is_folded)
    }

    pub(crate) fn with_retired_attempts(
        mut self,
        counter: Option<(TurnId, u64)>,
    ) -> Result<Self, StateError> {
        if let Some((root, attempts)) = counter
            && (attempts == 0 || self.root_command(root).is_none())
        {
            return Err(StateError::InvalidLedger);
        }
        self.retired_local_tool_attempts = counter;
        Ok(self)
    }

    pub(crate) fn preserves_high_water_of(&self, prior: &Self) -> bool {
        self.next_op >= prior.next_op
            && self.commands.last().map(|r| r.sequence) >= prior.commands.last().map(|r| r.sequence)
    }

    pub(crate) fn is_retained_successor_of(&self, prior: &Self) -> bool {
        self.commands.iter().all(|record| {
            prior
                .commands
                .last()
                .is_none_or(|last| record.sequence > last.sequence)
                || prior
                    .commands
                    .binary_search_by_key(&record.sequence, |r| r.sequence)
                    .is_ok_and(|index| prior.commands[index] == *record)
        }) && self.operations.iter().all(|record| {
            record.operation_id() >= prior.next_op
                || prior
                    .operation(record.operation_id())
                    .is_some_and(|old| record.extends(old))
        })
    }
}
