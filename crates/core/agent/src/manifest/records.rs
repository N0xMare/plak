//! Ordered in-memory command and operation records. The store owns the
//! allocation high-water mark even when the last call belongs to a closed root.

use std::collections::BTreeSet;
use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use super::{
    DurableCommandRecord, DurableOperationKind, DurableOperationRecord, DurableOperationState,
    DurableOperationTransition, MAX_RUNTIME_RECORDS, StateError, TurnId,
};
use crate::AgentError;
use crate::runtime::operation_record::ResponseProvenance;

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

/// One operation record with the provenance of the response it records,
/// decoded on first read. Ledgers share unchanged entries, so a driver asking
/// every round decodes each record once; a replaced record starts a new entry.
pub(crate) struct LedgerOperation {
    record: DurableOperationRecord,
    response: OnceLock<Result<Option<ResponseProvenance>, AgentError>>,
}

impl LedgerOperation {
    fn new(record: DurableOperationRecord) -> Self {
        Self {
            record,
            response: OnceLock::new(),
        }
    }

    pub(crate) const fn record(&self) -> &DurableOperationRecord {
        &self.record
    }

    /// [`ResponseProvenance::of_record`] for this record.
    pub(crate) fn response_provenance(&self) -> Result<Option<&ResponseProvenance>, AgentError> {
        self.response
            .get_or_init(|| ResponseProvenance::of_record(&self.record))
            .as_ref()
            .map(Option::as_ref)
            .map_err(Clone::clone)
    }
}

impl Deref for LedgerOperation {
    type Target = DurableOperationRecord;

    fn deref(&self) -> &DurableOperationRecord {
        &self.record
    }
}

impl PartialEq for LedgerOperation {
    fn eq(&self, other: &Self) -> bool {
        self.record == other.record
    }
}

impl std::fmt::Debug for LedgerOperation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.record.fmt(f)
    }
}

#[derive(Clone, Debug)]
struct LiveRetirementProof {
    source: RuntimeOperationLedger,
    owned: BTreeSet<TurnId>,
}

pub(crate) enum RetentionAnchor {
    ExistingHighest,
    NewRecord(DurableOperationRecord),
}

impl PartialEq for RuntimeOperationLedger {
    fn eq(&self, other: &Self) -> bool {
        self.next_op == other.next_op
            && self.retired_local_tool_attempts == other.retired_local_tool_attempts
            && self.commands == other.commands
            && self.operations == other.operations
    }
}

impl RuntimeOperationLedger {
    /// Orders the records, rejecting duplicate commands, operations and process lifetimes.
    pub fn new(
        mut commands: Vec<DurableCommandRecord>,
        mut operations: Vec<DurableOperationRecord>,
    ) -> Result<Self, StateError> {
        if commands.len() > MAX_RUNTIME_RECORDS || operations.len() > MAX_RUNTIME_RECORDS {
            return Err(StateError::RecordLimit);
        }
        commands.sort_by_key(DurableCommandRecord::sequence);
        operations.sort_by_key(DurableOperationRecord::operation_id);
        let mut command_ids = BTreeSet::new();
        let mut sessions = BTreeSet::new();
        if commands.iter().any(|c| !command_ids.insert(c.command_id()))
            || commands.windows(2).any(|p| p[0].sequence == p[1].sequence)
            || operations.windows(2).any(|p| p[0].operation_id == p[1].operation_id)
            || operations.iter().any(|record| matches!(record.kind(),
                DurableOperationKind::ProcessSession { session_id, .. } if !sessions.insert(*session_id)))
        {
            return Err(StateError::InvalidLedger);
        }
        let next_op = operations
            .last()
            .map_or(0, DurableOperationRecord::operation_id)
            .checked_add(1)
            .ok_or(StateError::InvalidLedger)?;
        Ok(Self {
            commands: Arc::new(commands.into_iter().map(Arc::new).collect()),
            operations: Arc::new(
                operations
                    .into_iter()
                    .map(|record| Arc::new(LedgerOperation::new(record)))
                    .collect(),
            ),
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
        self.commands.iter().map(Arc::as_ref).collect()
    }

    /// Returns operations in allocation order.
    #[must_use]
    pub fn operations(&self) -> Vec<&DurableOperationRecord> {
        self.operations.iter().map(|entry| entry.record()).collect()
    }

    /// Operations in allocation order, with their decoded response provenance.
    pub(crate) fn operation_entries(&self) -> impl Iterator<Item = &LedgerOperation> {
        self.operations.iter().map(Arc::as_ref)
    }

    pub(crate) fn operation(&self, id: u64) -> Option<&DurableOperationRecord> {
        let index = self
            .operations
            .binary_search_by_key(&id, |r| r.operation_id)
            .ok()?;
        Some(self.operations[index].record())
    }

    /// The transitions each operation gained since `parent`, in operation
    /// order; an operation that gained none is left out.
    pub(crate) fn advanced_since<'a>(
        &'a self,
        parent: &RuntimeOperationLedger,
    ) -> Vec<(&'a DurableOperationRecord, &'a [DurableOperationTransition])> {
        self.operations()
            .into_iter()
            .filter_map(|record| {
                let start = parent
                    .operation(record.operation_id())
                    .map_or(0, |before| before.transitions().len());
                let added = record.transitions().get(start..).unwrap_or_default();
                (!added.is_empty()).then_some((record, added))
            })
            .collect()
    }

    /// The operation an accepted command admitted, while the ledger keeps it.
    pub(crate) fn command_operation(
        &self,
        command: &DurableCommandRecord,
    ) -> Option<&DurableOperationRecord> {
        command
            .op()
            .and_then(|op| self.operation(op))
            .filter(|record| matches!(record.kind(), DurableOperationKind::Command { .. }))
    }

    /// The command that admitted a command operation.
    pub(crate) fn operation_command(
        &self,
        record: &DurableOperationRecord,
    ) -> Option<&DurableCommandRecord> {
        if !matches!(record.kind(), DurableOperationKind::Command { .. }) {
            return None;
        }
        self.commands
            .iter()
            .map(Arc::as_ref)
            .find(|command| command.op() == Some(record.operation_id()))
    }

    pub(crate) fn command_count(&self) -> usize {
        self.commands.len()
    }

    pub(crate) fn operation_count(&self) -> usize {
        self.operations.len()
    }

    pub(super) fn unresolved_operation_count(&self) -> usize {
        self.operations
            .iter()
            .filter(|r| !matches!(r.state(), DurableOperationState::Finalized(_)))
            .count()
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
    pub fn append_operation(&self, record: DurableOperationRecord) -> Result<Self, StateError> {
        if self.operation_count() >= MAX_RUNTIME_RECORDS
            || record.operation_id < self.next_op
            || matches!(&record.kind, DurableOperationKind::ProcessSession { session_id, .. }
                if self.operations.iter().any(|r| matches!(r.kind(),
                    DurableOperationKind::ProcessSession { session_id: prior, .. } if prior == session_id)))
        {
            return Err(StateError::InvalidLedger);
        }
        let mut next = self.clone();
        next.next_op = record
            .operation_id
            .checked_add(1)
            .ok_or(StateError::InvalidLedger)?;
        Arc::make_mut(&mut next.operations).push(Arc::new(LedgerOperation::new(record)));
        Ok(next)
    }

    /// Replaces one operation with a strict extension of its transition history.
    pub fn replace_operation(&self, record: DurableOperationRecord) -> Result<Self, StateError> {
        let index = self
            .operations
            .binary_search_by_key(&record.operation_id, |r| r.operation_id)
            .map_err(|_| StateError::InvalidLedger)?;
        let prior = &self.operations[index];
        if record.kind != prior.kind
            || record.request != prior.request
            || record.transitions.len() <= prior.transitions.len()
            || !record.transitions.starts_with(&prior.transitions)
        {
            return Err(StateError::InvalidLedger);
        }
        let mut next = self.clone();
        Arc::make_mut(&mut next.operations)[index] = Arc::new(LedgerOperation::new(record));
        Ok(next)
    }

    /// Appends one transition to the named operation.
    pub fn transition_operation(
        &self,
        id: u64,
        transition: DurableOperationTransition,
    ) -> Result<Self, StateError> {
        self.transition_operation_many(id, [transition])
    }

    /// Validates a single commit's transitions together.
    pub fn transition_operation_many(
        &self,
        id: u64,
        transitions: impl IntoIterator<Item = DurableOperationTransition>,
    ) -> Result<Self, StateError> {
        let record = self
            .operation(id)
            .ok_or(StateError::InvalidLedger)?
            .append_transitions(transitions)?;
        self.replace_operation(record)
    }

    pub(crate) fn retained(
        &self,
        anchor: RetentionAnchor,
        mut keep_command: impl FnMut(&DurableCommandRecord) -> bool,
        mut keep: impl FnMut(&DurableOperationRecord) -> bool,
    ) -> Result<Self, StateError> {
        let mut retained = self.clone();
        let last_command = self.commands.last().map(|r| r.sequence);
        Arc::make_mut(&mut retained.commands)
            .retain(|r| keep_command(r) || Some(r.sequence) == last_command);
        let highest = self.operations.last().map(|r| r.operation_id);
        let mut records = Vec::new();
        for record in self.operations.iter() {
            if keep(record)
                || matches!(anchor, RetentionAnchor::ExistingHighest)
                    && Some(record.operation_id) == highest
            {
                records.push(Arc::clone(record));
            } else if !matches!(record.state(), DurableOperationState::Finalized(_)) {
                return Err(StateError::InvalidLedger);
            }
        }
        retained.operations = Arc::new(records);
        if let RetentionAnchor::NewRecord(record) = anchor {
            retained = retained.append_operation(record)?;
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

    pub(crate) fn retirement_preserves_owned_roots(&self) -> bool {
        self.retirement_source.as_ref().is_none_or(|proof| {
            proof.owned.iter().all(|turn| {
                let Some(root) = proof.source.operations.iter().find(|record| matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(bound) } if bound == turn)) else { return false; };
                self.operation(root.operation_id()).is_some()
                    && proof.source.operation_command(root.record())
                        .is_some_and(|command| command.turn_id() == Some(*turn) && self.commands.iter().any(|kept| kept.as_ref() == command))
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
            && prior.operations.iter().find(|record| {
                matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(turn) } if *turn == root)
            }).is_some_and(|record| matches!(record.state(), DurableOperationState::Finalized(_)))
    }

    pub(crate) fn with_retired_attempts(
        mut self,
        counter: Option<(TurnId, u64)>,
    ) -> Result<Self, StateError> {
        if let Some((root, attempts)) = counter
            && (attempts == 0 || !self.operations.iter().any(|record| {
                matches!(record.kind(), DurableOperationKind::Command { turn_id: Some(turn) } if *turn == root)
            }))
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
            record.operation_id >= prior.next_op
                || prior.operation(record.operation_id).is_some_and(|old| {
                    old.kind == record.kind
                        && old.request == record.request
                        && record.transitions.starts_with(&old.transitions)
                })
        })
    }
}
