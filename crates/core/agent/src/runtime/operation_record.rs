//! Immutable operation evidence, lifecycle folding and tool bindings.

use crate::runtime::continuation::runtime_component;
use crate::runtime::terminal::DurableAgentError;
use crate::runtime::{
    DurableActorCommandEffect, OperationId, ToolExecutionResult, TurnRecoveryOperationId,
};
use crate::{
    AgentError, AgentErrorKind, DriverState, DurableCommandDisposition, DurableCommandRecord,
    DurableOperationKind, DurableOperationRecord, DurableOperationState, ReconstructiveComponent,
    RecoveryAction, RecoveryHandlerSignature, RecoveryObligation, RecoveryObligationKind,
    RuntimeComponentKind, RuntimeLifecycle, RuntimeOperationLedger, RuntimeWorkingRoot,
    WorkingRecoveryPhase,
};
use plakous_model::{
    AttemptId, ContentBlock, ConversationView, Digest, DigestDomain, EntryId, ModelError,
    ModelErrorKind, ModelOperationRoot, ModelResponse, ToolCallBlock, ToolCallState,
    ToolExecutionOwner, TurnId,
};
use plakous_tools::ToolInvocation;
use std::collections::BTreeSet;

mod headroom;
mod provider_outcome;
mod reader;
mod rows;
pub(in crate::runtime) mod typed;
pub(super) use headroom::{
    BATCH_HEADROOM_REFUSAL, TOOL_REQUEST_RECORD_RESERVATION, has_operation_headroom,
};
pub(crate) use reader::{OperationClass, OperationFold};
pub(crate) use rows::operation_rows;
#[cfg(test)]
pub(crate) use typed::placeholder_request_fixture;
mod retirement;

pub(in crate::runtime) fn relay_locator_component(
    locator: &plakous_model::ModelJournalLocator,
    budgets: TurnBudgets,
    over_budget: bool,
) -> Result<ReconstructiveComponent, AgentError> {
    if locator.deadline_unix_ms == 0
        || locator.reference.is_empty()
        || locator.reference.len() > plakous_model::MAX_JOURNAL_REFERENCE_BYTES
        || locator.decoder.is_empty()
        || locator.decoder.len() > plakous_model::MAX_JOURNAL_DECODER_BYTES
    {
        return Err(AgentError::new(
            AgentErrorKind::Internal,
            "invalid response journal locator",
        ));
    }
    let bytes = serde_json::to_vec(&(locator, budgets, over_budget)).map_err(|_| {
        AgentError::new(AgentErrorKind::Internal, "invalid response journal locator")
    })?;
    runtime_component(RuntimeComponentKind::Operation, bytes)
}

pub(in crate::runtime) fn recorded_relay_locator(
    record: &DurableOperationRecord,
) -> Result<Option<(plakous_model::ModelJournalLocator, TurnBudgets, bool)>, AgentError> {
    let Some(component) = record
        .dispatches()
        .last()
        .and_then(|dispatch| dispatch.transmission)
    else {
        return Ok(None);
    };
    let typed::Relay::Located {
        locator,
        budgets,
        over_budget,
    } = typed::relay(Some(component))?
    else {
        return Ok(None);
    };
    Ok(Some((*locator, budgets, over_budget)))
}
pub(crate) use provider_outcome::ResponseProvenance;
#[cfg(test)]
pub(in crate::runtime) use provider_outcome::test_support;
pub(in crate::runtime) use provider_outcome::{
    DecidedRemedy, FailTurnShape, ProviderAttemptResult, ProviderOutcome, RoundDecision,
    TurnBudgets, provider_outcome, recorded_provider_response,
};
pub(super) use retirement::{
    has_retirement_boundary, retire_live_ledger, validate_live_retirement,
};

impl TurnRecoveryOperationId {
    /// Returns the durable operation sequence within its session runtime.
    #[must_use]
    pub const fn sequence(self) -> u64 {
        self.0
    }
}

impl From<OperationId> for TurnRecoveryOperationId {
    fn from(value: OperationId) -> Self {
        Self(value.0)
    }
}

#[cfg(test)]
pub(super) fn operation_binding_component(
    binding: Digest,
) -> Result<ReconstructiveComponent, AgentError> {
    runtime_component(
        RuntimeComponentKind::Operation,
        [
            b"plakous-agent/operation-binding-v1".as_slice(),
            binding.bytes(),
        ]
        .concat(),
    )
}

pub(super) fn operation_result_component<T: serde::Serialize>(
    result: &Result<T, AgentError>,
) -> Result<ReconstructiveComponent, AgentError> {
    let bytes = match result {
        Ok(value) => serde_json::to_vec(&("completed", value)).map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "operation outcome could not be canonicalized",
            )
        })?,
        Err(error) => {
            return typed::settled_workflow_component(&Err(DurableAgentError::from_error(error)?));
        }
    };
    runtime_component(RuntimeComponentKind::Operation, bytes)
}

/// The terminal state of a round's provider operation carrying `outcome`.
pub(super) fn provider_terminal_state(
    attempt: Result<&ModelResponse, &AgentError>,
    outcome: &ProviderOutcome,
    dispatched: bool,
    expected_provider_dispatch: Option<(Digest, AttemptId)>,
) -> Result<DurableOperationState, AgentError> {
    let evidence = typed::AttemptEvidence::Round(Box::new(outcome.clone())).to_component()?;
    Ok(if !dispatched {
        DurableOperationState::ProvenNotDispatched(evidence)
    } else if let Some((prepared_call, attempt_id)) = expected_provider_dispatch
        && attempt.is_err_and(|error| {
            error
                .model_error()
                .and_then(ModelError::dispatch_rejection)
                .is_some_and(|proof| proof.matches(prepared_call, attempt_id))
        })
    {
        DurableOperationState::ProvenNotDispatched(evidence)
    } else if expected_provider_dispatch.is_some()
        && attempt.is_err_and(|error| {
            error
                .model_error()
                .and_then(ModelError::dispatch_rejection)
                .is_some()
        })
    {
        // A rejection claim bound to another call/attempt is not evidence for
        // this durable operation and cannot be downgraded to an ordinary
        // terminal provider failure.
        DurableOperationState::OutcomeUnknown(evidence)
    } else if attempt.is_err_and(|error| error.kind() == AgentErrorKind::OutcomeUnknown) {
        DurableOperationState::OutcomeUnknown(evidence)
    } else {
        DurableOperationState::Completed(evidence)
    })
}

#[cfg(test)]
pub(super) fn completed_tool_outcome_component(
    result: &Result<ToolExecutionResult, AgentError>,
    result_entry_id: EntryId,
) -> Result<ReconstructiveComponent, AgentError> {
    typed::CallReport::effect(result_entry_id, result)?.to_component()
}

pub(super) fn tool_operation_terminal_state(
    result: &Result<ToolExecutionResult, AgentError>,
    dispatched: bool,
    result_entry_id: EntryId,
) -> Result<DurableOperationState, AgentError> {
    let evidence = typed::CallReport::effect(result_entry_id, result)?.to_component()?;
    Ok(if !dispatched {
        DurableOperationState::ProvenNotDispatched(evidence)
    } else if result
        .as_ref()
        .is_err_and(|error| error.kind() == AgentErrorKind::OutcomeUnknown)
    {
        DurableOperationState::OutcomeUnknown(evidence)
    } else {
        DurableOperationState::Completed(evidence)
    })
}

pub(super) fn working_lifecycle(
    turn_id: TurnId,
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    working_lifecycle_for_root(ModelOperationRoot::Turn(turn_id), ledger)
}

pub(super) fn compaction_success_lifecycle(
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    let turn_id =
        ledger
            .operations()
            .into_iter()
            .find_map(|record| match (record.kind(), record.state()) {
                (
                    DurableOperationKind::Command {
                        turn_id: Some(turn_id),
                    },
                    DurableOperationState::Prepared | DurableOperationState::Dispatched,
                ) => Some(*turn_id),
                _ => None,
            });
    match turn_id {
        Some(turn_id) => working_lifecycle(turn_id, ledger),
        None => Ok(RuntimeLifecycle::Quiescent),
    }
}

/// Prefer the turn root when a Dispatched Command shares the ledger with a
/// compaction `SessionWorkflow` (tool-group boundary). Idle compact remains
/// `SessionWorkflow`-only.
fn coalesce_working_roots(
    current: ModelOperationRoot,
    incoming: ModelOperationRoot,
) -> Result<ModelOperationRoot, AgentError> {
    if current == incoming {
        return Ok(current);
    }
    match (current, incoming) {
        (ModelOperationRoot::Turn(turn_id), ModelOperationRoot::SessionWorkflow(_))
        | (ModelOperationRoot::SessionWorkflow(_), ModelOperationRoot::Turn(turn_id)) => {
            Ok(ModelOperationRoot::Turn(turn_id))
        }
        _ => Err(AgentError::new(
            AgentErrorKind::Internal,
            "durable working set mixes logical operation roots",
        )),
    }
}

/// The operation families the lifecycle tells apart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Family {
    Command,
    Provider,
    Compaction,
    Effect,
    Process,
    Decision,
    Frame,
}

impl Family {
    const fn obligation_kind(self) -> RecoveryObligationKind {
        match self {
            Self::Command => RecoveryObligationKind::Command,
            Self::Provider => RecoveryObligationKind::ProviderAttempt,
            Self::Compaction => RecoveryObligationKind::Compaction,
            Self::Effect => RecoveryObligationKind::Effect,
            Self::Process => RecoveryObligationKind::ProcessSession,
            Self::Decision => RecoveryObligationKind::EffectDecision,
            Self::Frame => RecoveryObligationKind::HostedContinuation,
        }
    }
}

/// All the working lifecycle reads of one operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct LifecycleView {
    op: u64,
    root: Option<ModelOperationRoot>,
    class: OperationClass,
    family: Family,
    /// The turn a command operation's kind names.
    command_turn: Option<TurnId>,
}

impl LifecycleView {
    fn of_record(record: &DurableOperationRecord) -> Result<Self, AgentError> {
        let family = match record.kind() {
            DurableOperationKind::Command { .. } => Family::Command,
            DurableOperationKind::Provider { .. } => Family::Provider,
            DurableOperationKind::Compaction { .. } => Family::Compaction,
            DurableOperationKind::Effect { .. } => Family::Effect,
            DurableOperationKind::ProcessSession { .. } => Family::Process,
            DurableOperationKind::EffectDecision { .. } => Family::Decision,
            DurableOperationKind::ServerPauseContinuation { .. } => Family::Frame,
            DurableOperationKind::Commit { .. } => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation kind retained an impossible durable state",
                ));
            }
        };
        Ok(Self {
            op: record.operation_id(),
            root: record.root(),
            class: record.class(),
            family,
            command_turn: match record.kind() {
                DurableOperationKind::Command { turn_id } => *turn_id,
                _ => None,
            },
        })
    }

    /// The same view read from the typed operation.
    #[cfg(any(test, feature = "test-hooks"))]
    fn of_operation(operation: &typed::Operation) -> Option<Self> {
        let (root, family, command_turn) = match operation {
            typed::Operation::Command(command) => (
                command.turn.map(ModelOperationRoot::Turn),
                Family::Command,
                command.turn,
            ),
            typed::Operation::Attempt(attempt) => (Some(attempt.root), Family::Provider, None),
            typed::Operation::Workflow(workflow) => (
                Some(ModelOperationRoot::SessionWorkflow(workflow.workflow)),
                Family::Compaction,
                None,
            ),
            typed::Operation::Frame(frame) => (
                Some(ModelOperationRoot::Turn(frame.turn)),
                Family::Frame,
                None,
            ),
            typed::Operation::Call(call) => {
                let family = match call.phases.first()? {
                    typed::CallPhase::Prepared { intent, .. } => match intent {
                        typed::CallIntent::Effect { .. } => Family::Effect,
                        typed::CallIntent::Decision { .. } => Family::Decision,
                        typed::CallIntent::Process { .. } => Family::Process,
                    },
                    _ => return None,
                };
                (Some(ModelOperationRoot::Turn(call.turn)), family, None)
            }
        };
        Some(Self {
            op: operation.op(),
            root,
            class: operation.class(),
            family,
            command_turn,
        })
    }
}

pub(crate) fn working_lifecycle_for_root(
    default_root: ModelOperationRoot,
    ledger: &RuntimeOperationLedger,
) -> Result<RuntimeLifecycle, AgentError> {
    let views = ledger
        .operations()
        .into_iter()
        .map(LifecycleView::of_record)
        .collect::<Result<Vec<_>, _>>()?;
    #[cfg(any(test, feature = "test-hooks"))]
    for (record, view) in ledger.operations().into_iter().zip(&views) {
        o2::check(record, view);
    }
    lifecycle_from_views(default_root, ledger, &views)
}

fn lifecycle_from_views(
    default_root: ModelOperationRoot,
    ledger: &RuntimeOperationLedger,
    views: &[LifecycleView],
) -> Result<RuntimeLifecycle, AgentError> {
    let mut active_root = None;
    for view in views
        .iter()
        .filter(|view| view.class != OperationClass::Folded)
    {
        if view.family == Family::Command && view.class == OperationClass::Prepared {
            continue;
        }
        let Some(record_root) = view.root else {
            continue;
        };
        active_root = Some(match active_root {
            Some(existing) => coalesce_working_roots(existing, record_root)?,
            None => record_root,
        });
    }
    // When the dispatched turn has just finished, a queued root becomes
    // the next open turn. A prepared control is never a turn admission.
    // A predecessor's retired attempts stay bound until the next dispatch
    // clears that counter, so defer the handoff in that case.
    let operation_root = active_root
        .or_else(|| {
            ledger
                .retired_counter()
                .map(|(turn, _)| ModelOperationRoot::Turn(turn))
        })
        .or_else(|| {
            // Match the driver's queue: follow-ups first, FIFO within each
            // class. Once admitted, the store cannot swap an unfinished root.
            views
                .iter()
                .filter_map(|view| {
                    let turn = view.command_turn?;
                    if view.class != OperationClass::Prepared {
                        return None;
                    }
                    let command = ledger.operation_command(ledger.operation(view.op)?)?;
                    if command.turn_id() != Some(turn) || !is_accepted_root(command) {
                        return None;
                    }
                    let envelope = command.envelope()?;
                    let follow_up =
                        super::feed_views::command_frame(&mut envelope.canonical_input.as_slice())?
                            == b"follow-up";
                    Some((follow_up, ModelOperationRoot::Turn(turn)))
                })
                .min_by_key(|(follow_up, _)| !follow_up)
                .map(|(_, root)| root)
        })
        .unwrap_or(default_root);
    let mut obligations = Vec::new();
    let mut phase = WorkingRecoveryPhase::Finalization;
    for view in views {
        use OperationClass as C;
        let (kind, action) = match (view.family, view.class) {
            (_, C::Folded) => continue,
            (Family::Provider, C::Prepared | C::Dispatched | C::Unresolved) => (
                RecoveryObligationKind::ProviderAttempt,
                RecoveryAction::ProviderEvidenceRequired,
            ),
            (Family::Compaction, C::Prepared | C::Dispatched | C::Unresolved) => (
                RecoveryObligationKind::Compaction,
                RecoveryAction::ProviderEvidenceRequired,
            ),
            (Family::Effect, C::Prepared | C::Claimed | C::Dispatched | C::Unresolved) => (
                RecoveryObligationKind::Effect,
                RecoveryAction::EffectEvidenceRequired,
            ),
            (Family::Process, C::Prepared | C::Dispatched) => (
                RecoveryObligationKind::ProcessSession,
                RecoveryAction::EffectEvidenceRequired,
            ),
            (Family::Command, C::Prepared) => (
                RecoveryObligationKind::Command,
                RecoveryAction::ProvenNotDispatched,
            ),
            (Family::Command, C::Dispatched) => (
                RecoveryObligationKind::Command,
                RecoveryAction::FinalizationRequired,
            ),
            (Family::Decision, C::DecisionRequired) => (
                RecoveryObligationKind::EffectDecision,
                RecoveryAction::RestoreEffectDecision,
            ),
            (Family::Frame, C::ContinuationRequired) => (
                RecoveryObligationKind::HostedContinuation,
                RecoveryAction::RestoreServerPause,
            ),
            (Family::Decision, C::Prepared) => (
                RecoveryObligationKind::EffectDecision,
                RecoveryAction::ProvenNotDispatched,
            ),
            (family, C::Settled) => (
                family.obligation_kind(),
                RecoveryAction::FinalizationRequired,
            ),
            (_, C::Unresolved) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation state has no certified recovery action",
                ));
            }
            (_, C::Claimed) => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "non-effect operation retained a tool dispatch claim",
                ));
            }
            _ => {
                return Err(AgentError::new(
                    AgentErrorKind::Internal,
                    "operation kind retained an impossible durable state",
                ));
            }
        };
        phase = match action {
            RecoveryAction::RestoreEffectDecision
                if phase != WorkingRecoveryPhase::EffectReconciliation =>
            {
                WorkingRecoveryPhase::EffectDecision
            }
            RecoveryAction::RestoreServerPause => {
                if phase == WorkingRecoveryPhase::Finalization {
                    WorkingRecoveryPhase::HostedContinuation
                } else {
                    phase
                }
            }
            RecoveryAction::EffectEvidenceRequired => WorkingRecoveryPhase::EffectReconciliation,
            RecoveryAction::ProviderEvidenceRequired | RecoveryAction::ProvenNotDispatched
                if !matches!(
                    phase,
                    WorkingRecoveryPhase::EffectReconciliation
                        | WorkingRecoveryPhase::EffectDecision
                ) =>
            {
                WorkingRecoveryPhase::DispatchEvidence
            }
            RecoveryAction::RestoreEffectDecision
            | RecoveryAction::ProviderEvidenceRequired
            | RecoveryAction::ProvenNotDispatched
            | RecoveryAction::FinalizationRequired => phase,
        };
        let signature = RecoveryHandlerSignature::new(kind, action);
        obligations.push(RecoveryObligation::new(view.op, signature));
    }
    if obligations.is_empty() {
        Ok(RuntimeLifecycle::Quiescent)
    } else {
        let root = match operation_root {
            ModelOperationRoot::Turn(turn_id) => RuntimeWorkingRoot::Turn {
                turn_id,
                next_round: 1,
            },
            ModelOperationRoot::SessionWorkflow(workflow_id) => {
                RuntimeWorkingRoot::SessionWorkflow(workflow_id)
            }
        };
        Ok(RuntimeLifecycle::Working {
            root,
            recovery_phase: phase,
            obligations,
        })
    }
}

fn command_operation_turn_id(record: &DurableOperationRecord) -> Option<TurnId> {
    if !matches!(record.kind(), DurableOperationKind::Command { .. }) {
        return None;
    }
    serde_json::from_slice::<(String, u64, TurnId, Digest, String, bool)>(record.request().bytes())
        .ok()
        .map(|decoded| decoded.2)
}

/// Records a quiescent ledger holds before a checkpoint drops finalized
/// evidence. Below this, keeping everything is cheaper than rebuilding.
pub(super) const LEDGER_RETENTION_HIGH_WATER: usize = 2_048;

/// Commands kept for idempotent retry, oldest first to go.
const COMMAND_RETENTION_WINDOW: usize = 256;

/// Whether the ledger has grown enough to drop finalized evidence.
pub(super) fn ledger_needs_retention(ledger: &RuntimeOperationLedger) -> bool {
    ledger
        .command_count()
        .saturating_add(ledger.operation_count())
        >= LEDGER_RETENTION_HIGH_WATER
}

/// Drops the finalized evidence of earlier turns from a quiescent ledger.
///
/// Kept: every operation that is not `Finalized`; the last
/// [`COMMAND_RETENTION_WINDOW`] commands (the idempotency window), commands
/// for still-owned or unsettled roots and, for
/// each accepted root among them, its root operation, which is what a reopen
/// rebuilds that turn's result from; the last accepted root turn and
/// everything after its root operation; the latest completed provider
/// response, which carries the
/// previous-response metadata of the next request; the newest finalized
/// provider record, which the paid-fold guard reads (a failed fold before a
/// refused turn would otherwise be dropped and paid for again); and every
/// composition group any kept record belongs to, since a group is only valid
/// whole. The newest finalized harness fold carrying a completed response and
/// its provider record also stay, so response-free errors, ordinary rounds and
/// reopen do not erase the next summary instruction.
pub(super) fn retain_quiescent_ledger(
    ledger: &RuntimeOperationLedger,
    owned_turns: &BTreeSet<TurnId>,
) -> Result<RuntimeOperationLedger, AgentError> {
    retain_quiescent_ledger_with_anchor(
        ledger,
        owned_turns,
        crate::manifest::RetentionAnchor::ExistingHighest,
    )
}

pub(super) fn retain_quiescent_ledger_with_anchor(
    ledger: &RuntimeOperationLedger,
    owned_turns: &BTreeSet<TurnId>,
    anchor: crate::manifest::RetentionAnchor,
) -> Result<RuntimeOperationLedger, AgentError> {
    let commands = ledger.commands();
    let window_start = commands.len().saturating_sub(COMMAND_RETENTION_WINDOW);
    let last_root = commands
        .iter()
        .rposition(|command| is_accepted_root(command));
    let operations = ledger.operations();
    let last_turn = last_root.and_then(|index| commands[index].turn_id());
    let last_turn_start = operations
        .iter()
        .find(|record| last_turn.is_some() && command_kind_turn_id(record) == last_turn)
        .map_or(u64::MAX, |record| record.operation_id());
    let mut unsettled_turns = operations
        .iter()
        .filter_map(|record| {
            if record.is_folded() {
                return None;
            }
            match record.kind() {
                DurableOperationKind::Command { turn_id } => *turn_id,
                _ => None,
            }
        })
        .collect::<BTreeSet<_>>();
    unsettled_turns.extend(owned_turns.iter().copied());
    let first_sequence = commands
        .get(window_start)
        .map_or(u64::MAX, |command| command.sequence());
    let kept_roots = commands
        .iter()
        .filter(|command| {
            command.sequence() >= first_sequence
                || command
                    .turn_id()
                    .is_some_and(|turn_id| unsettled_turns.contains(&turn_id))
        })
        .filter(|command| is_accepted_root(command))
        .filter_map(|command| command.turn_id())
        .chain(ledger.retired_counter().map(|(root, _)| root))
        .collect::<BTreeSet<_>>();
    // Keep the whole group of an existing anchor. New-root admission supplies
    // its pending operation instead, atomically replacing that sequence anchor.
    let last_operation = matches!(&anchor, crate::manifest::RetentionAnchor::ExistingHighest)
        .then(|| operations.last().map(|record| record.operation_id()))
        .flatten();
    let latest_response = operations
        .iter()
        .rev()
        .find(|record| completed_provider_response(record))
        .map(|record| record.operation_id());
    let latest_provider = operations
        .iter()
        .rev()
        .find(|record| {
            record.is_folded() && matches!(record.kind(), DurableOperationKind::Provider { .. })
        })
        .map(|record| record.operation_id());
    let latest_harness = crate::runtime::compaction::instruction::latest_harness_fold(ledger)
        .map(|(compaction, provider, _)| [compaction.operation_id(), provider.operation_id()]);
    let base = |record: &DurableOperationRecord| {
        !record.is_folded()
            || Some(record.operation_id()) == last_operation
            || record.operation_id() >= last_turn_start
            || Some(record.operation_id()) == latest_response
            || Some(record.operation_id()) == latest_provider
            || latest_harness.is_some_and(|pair| pair.contains(&record.operation_id()))
            || command_kind_turn_id(record).is_some_and(|turn_id| kept_roots.contains(&turn_id))
    };
    ledger
        .retained(
            anchor,
            |command| {
                command.sequence() >= first_sequence
                    || command
                        .turn_id()
                        .is_some_and(|turn_id| unsettled_turns.contains(&turn_id))
                    || last_root
                        .is_some_and(|index| command.sequence() == commands[index].sequence())
            },
            base,
        )
        .map_err(|_| {
            AgentError::new(
                AgentErrorKind::Internal,
                "operation ledger retention produced an invalid ledger",
            )
        })
}

fn command_kind_turn_id(record: &DurableOperationRecord) -> Option<TurnId> {
    match record.kind() {
        DurableOperationKind::Command { turn_id } => *turn_id,
        _ => None,
    }
}

fn completed_provider_response(record: &DurableOperationRecord) -> bool {
    matches!(
        record.state(),
        DurableOperationState::Completed(_) | DurableOperationState::Finalized(_)
    ) && recorded_provider_response(record)
        // A corrupt record is retained for recovery to refuse, never pruned.
        .map_or(true, |response| {
            response.is_some_and(|response| !response.output().is_empty())
        })
}

/// Whether a command admitted a root turn.
pub(in crate::runtime) fn is_accepted_root(command: &DurableCommandRecord) -> bool {
    command.disposition() == DurableCommandDisposition::Accepted
        && matches!(command.effect(), Some(DurableActorCommandEffect::Root))
}

/// Whether an operation is the accepted steer queued for `turn_id`.
pub(in crate::runtime) fn pending_steering(
    checkpoint: &DriverState,
    record: &DurableOperationRecord,
    turn_id: TurnId,
) -> bool {
    record.turn() == Some(turn_id)
        && checkpoint
            .ledger()
            .operation_command(record)
            .is_some_and(|command| {
                command.turn_id() == Some(turn_id)
                    && command.disposition() == DurableCommandDisposition::Accepted
                    && matches!(
                        command.effect(),
                        Some(DurableActorCommandEffect::SteerQueued { .. })
                    )
            })
}

/// Whether a prepared command operation is a root queued behind `active_turn`.
pub(in crate::runtime) fn queued_root(
    checkpoint: &DriverState,
    record: &DurableOperationRecord,
    active_turn: TurnId,
) -> bool {
    let DurableOperationKind::Command {
        turn_id: Some(turn_id),
    } = record.kind()
    else {
        return false;
    };
    *turn_id != active_turn
        && record.class() == OperationClass::Prepared
        && checkpoint
            .ledger()
            .operation_command(record)
            .is_some_and(|command| command.turn_id() == Some(*turn_id) && is_accepted_root(command))
}

pub(super) fn effect_operation_intent_digest(
    checkpoint: &DriverState,
    operation_id: OperationId,
) -> Result<Digest, AgentError> {
    let record = checkpoint
        .ledger()
        .operation(operation_id.0)
        .ok_or_else(|| {
            AgentError::new(
                AgentErrorKind::Internal,
                "effect claim referenced an unknown operation",
            )
        })?;
    match typed::effect_request(record.request().bytes()) {
        Ok(typed::CallRequest::Mutating(envelope)) => Ok(envelope.intent_digest),
        _ => Err(AgentError::new(
            AgentErrorKind::Session,
            "durable effect intent could not be reconstructed",
        )),
    }
}

pub(super) fn tool_operation_binding(
    turn_id: TurnId,
    attempt_id: AttemptId,
    source_index: usize,
    call: &ToolCallBlock,
) -> Result<Digest, AgentError> {
    let call_bytes = serde_json::to_vec(call).map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "tool operation input could not be canonicalized",
        )
    })?;
    Digest::sha256(
        DigestDomain::ProviderOperation,
        2,
        &[
            b"tool",
            turn_id.as_uuid().as_bytes(),
            attempt_id.as_uuid().as_bytes(),
            &source_index.to_be_bytes(),
            &call_bytes,
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "tool operation identity could not be constructed",
        )
    })
}

pub(super) fn canonical_tool_operation_binding(
    source_index: usize,
    invocation: &ToolInvocation,
) -> Result<Digest, AgentError> {
    let identity = invocation.identity();
    let canonical = serde_json::to_vec(&(
        identity.tool_id().as_str(),
        identity.name(),
        identity.semantic_version(),
        identity.definition_digest(),
        identity.executor_id().as_str(),
        invocation.call_id(),
        invocation.correlation(),
        invocation.arguments().digest(),
    ))
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "canonical tool operation input could not be encoded",
        )
    })?;
    Digest::sha256(
        DigestDomain::ProviderOperation,
        3,
        &[
            b"canonical-tool",
            invocation.turn_id().as_uuid().as_bytes(),
            invocation.attempt_id().as_uuid().as_bytes(),
            &source_index.to_be_bytes(),
            &canonical,
        ],
    )
    .map_err(|_| {
        AgentError::new(
            AgentErrorKind::Internal,
            "canonical tool operation identity could not be constructed",
        )
    })
}

pub(super) fn collect_local_calls<'a>(
    response: &'a ModelResponse,
    history: &ConversationView,
) -> Result<Vec<&'a ToolCallBlock>, ModelError> {
    let mut calls = Vec::new();
    let mut identities = BTreeSet::new();
    for item in history.items() {
        for block in item.blocks() {
            if let ContentBlock::ToolCall(call) = block {
                identities.insert(call.call_id());
            }
        }
    }
    for item in response.output() {
        for block in item.blocks() {
            let ContentBlock::ToolCall(call) = block else {
                continue;
            };
            if !identities.insert(call.call_id()) {
                return Err(ModelError::new(
                    ModelErrorKind::InvalidEvent,
                    "model response contains a duplicate tool-call identity",
                ));
            }
            match call.owner() {
                ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. }
                    if matches!(
                        call.state(),
                        ToolCallState::Requested | ToolCallState::Pending
                    ) =>
                {
                    calls.push(call);
                }
                ToolExecutionOwner::Local | ToolExecutionOwner::Mcp { .. } => {
                    return Err(ModelError::new(
                        ModelErrorKind::InvalidEvent,
                        "model requested local dispatch with a terminal tool-call state",
                    ));
                }
                ToolExecutionOwner::ProviderHosted { .. } => {}
                _ => {
                    return Err(ModelError::new(
                        ModelErrorKind::InvalidEvent,
                        "model response contains an unsupported tool execution owner",
                    ));
                }
            }
        }
    }
    Ok(calls)
}

#[cfg(test)]
mod tests;

/// Record round-trip check: every record decodes into a typed operation that gives the
/// lifecycle the same view and encodes back to the identical record.
#[cfg(any(test, feature = "test-hooks"))]
pub(crate) mod o2 {
    use super::{DurableOperationRecord, LifecycleView, typed};
    use std::collections::BTreeMap;
    use std::sync::{Mutex, PoisonError};

    /// Records already checked, by operation. Records are insert-only, so an
    /// equal record needs no second check; checking each reopen again makes
    /// long sessions quadratic. The memo is cleared once it holds `LIMIT`
    /// records, which only costs checks again.
    static CHECKED: Mutex<(usize, BTreeMap<u64, Vec<DurableOperationRecord>>)> =
        Mutex::new((0, BTreeMap::new()));
    const LIMIT: usize = 16_384;

    #[cfg(test)]
    thread_local! {
        static HAND_BUILT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// While the returned guard lives, this thread's lifecycle reads accept
    /// records the typed model refuses. Only hand-built fixtures whose bytes
    /// no writer emits take it.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn admit_hand_built_records() -> HandBuilt {
        HAND_BUILT.set(true);
        HandBuilt(())
    }

    #[cfg(test)]
    pub(crate) struct HandBuilt(());

    #[cfg(test)]
    impl Drop for HandBuilt {
        fn drop(&mut self) {
            HAND_BUILT.set(false);
        }
    }

    fn refusal_admitted() -> bool {
        #[cfg(test)]
        return HAND_BUILT.get();
        #[cfg(not(test))]
        false
    }

    pub(super) fn check(record: &DurableOperationRecord, view: &LifecycleView) {
        {
            let checked = CHECKED.lock().unwrap_or_else(PoisonError::into_inner);
            if checked
                .1
                .get(&record.operation_id())
                .is_some_and(|seen| seen.contains(record))
            {
                return;
            }
        }
        let operation = match typed::Operation::from_record(record) {
            Ok(operation) => operation,
            Err(error) => {
                assert!(
                    refusal_admitted(),
                    "the typed model refuses operation {}: {}",
                    record.operation_id(),
                    error.message()
                );
                return;
            }
        };
        assert_eq!(
            LifecycleView::of_operation(&operation).as_ref(),
            Some(view),
            "typed operation {} disagrees with its record",
            record.operation_id()
        );
        assert_eq!(
            operation.to_record(record).ok().as_ref(),
            Some(record),
            "typed operation {} does not encode back to its record",
            record.operation_id()
        );
        let mut checked = CHECKED.lock().unwrap_or_else(PoisonError::into_inner);
        if checked.0 >= LIMIT {
            *checked = (0, BTreeMap::new());
        }
        checked.0 += 1;
        checked
            .1
            .entry(record.operation_id())
            .or_default()
            .push(record.clone());
    }
}
