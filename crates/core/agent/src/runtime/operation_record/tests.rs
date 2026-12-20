use super::*;
use crate::runtime::control::{command_receipt, control_error_from_durable, durable_rejection};
use crate::runtime::ledger_fixtures;
use crate::runtime::operation_record::typed::{
    CommandPhase, CommandReport, Operation, Phase, Request,
};
use crate::runtime::terminal::{
    DurableAgentError, DurableTerminalOutcome, DurableTerminalResultRecord,
    TERMINAL_RESULT_RECORD_VERSION, cancelled_error,
};
use crate::{CheckpointId, CommandId, ControlError, ControlErrorKind, TurnCommand};

mod reopen;

/// Every control error kind and store admission class round-trips through
/// the names command and terminal records already store.
#[test]
fn durable_kind_names_round_trip_unchanged() -> Result<(), Box<dyn std::error::Error>> {
    use ControlErrorKind as K;
    for (kind, name) in [
        (K::Backpressure, "Backpressure"),
        (K::LedgerFull, "LedgerFull"),
        (K::Shutdown, "Shutdown"),
        (K::ForeignTurn, "ForeignTurn"),
        (K::Stale, "Stale"),
        (K::WrongEffectDecision, "WrongEffectDecision"),
        (K::Expired, "Expired"),
        (K::Cancelled, "Cancelled"),
        (K::WrongPhase, "WrongPhase"),
        (K::QueueFull, "QueueFull"),
        (K::InvalidInput, "InvalidInput"),
        (K::IdentityConflict, "IdentityConflict"),
        (K::Internal, "Internal"),
        (K::StoragePressure, "StoragePressure"),
        (K::AdmissionRejected, "AdmissionRejected"),
        (K::OutcomeUnknown, "OutcomeUnknown"),
        (K::Reclaimed, "Reclaimed"),
    ] {
        assert_eq!(serde_json::to_value(kind)?, serde_json::json!(name));
        let rejection = durable_rejection(&ControlError::new(kind, "refused"));
        let bytes = serde_json::to_vec(&rejection)?;
        assert_eq!(
            bytes,
            format!(r#"{{"kind":"{name}","message":"refused"}}"#).into_bytes()
        );
        let decoded = serde_json::from_slice(&bytes)?;
        assert_eq!(control_error_from_durable(&decoded).kind(), kind);
    }
    for (class, name) in [
        (crate::StoreAdmission::Ordinary, "\"Ordinary\""),
        (crate::StoreAdmission::Settlement, "\"Settlement\""),
        (crate::StoreAdmission::Recovery, "\"Recovery\""),
    ] {
        assert_eq!(serde_json::to_string(&class)?, name);
        assert_eq!(serde_json::from_str::<crate::StoreAdmission>(name)?, class);
    }
    Ok(())
}

#[test]
fn retention_keeps_owned_roots_outside_the_settled_command_window()
-> Result<(), Box<dyn std::error::Error>> {
    let owned = TurnId::try_from(uuid::Uuid::from_u128(1))?;
    let latest = TurnId::try_from(uuid::Uuid::from_u128(2))?;
    let mut commands = Vec::new();
    for sequence in 1..=4_096 {
        let accepted = sequence <= 2;
        let command = TurnCommand::Start {
            command_id: CommandId::new(format!("retention:{sequence}"))?,
            input: if accepted { "root" } else { "" }.into(),
        };
        let rejection = ControlError::new(ControlErrorKind::InvalidInput, "empty prompt");
        commands.push(command_receipt(
            &command,
            sequence,
            match sequence {
                1 => Some(owned),
                2 => Some(latest),
                _ => None,
            },
            if accepted {
                DurableActorCommandEffect::Root
            } else {
                DurableActorCommandEffect::Rejected
            },
            (!accepted).then_some(&rejection),
        )?);
    }
    let ledger = RuntimeOperationLedger::new(commands, Vec::new())?;
    let retained = retain_quiescent_ledger(&ledger, &BTreeSet::from([owned]))?;
    assert_eq!(retained.command_count(), COMMAND_RETENTION_WINDOW + 2);
    assert!(
        retained
            .commands()
            .iter()
            .any(|command| command.turn_id() == Some(owned))
    );
    assert!(
        retained
            .commands()
            .iter()
            .any(|command| command.turn_id() == Some(latest))
    );
    let settled = retain_quiescent_ledger(&ledger, &BTreeSet::new())?;
    assert_eq!(settled.command_count(), COMMAND_RETENTION_WINDOW + 1);
    assert!(
        !settled
            .commands()
            .iter()
            .any(|command| command.turn_id() == Some(owned))
    );
    Ok(())
}

pub(super) fn root_command(sequence: u64, turn_id: TurnId) -> TestResult<DurableCommandRecord> {
    let command = TurnCommand::Start {
        command_id: CommandId::new(format!("root:{sequence}"))?,
        input: format!("root:{sequence}").into(),
    };
    command_receipt(
        &command,
        sequence,
        Some(turn_id),
        DurableActorCommandEffect::Root,
        None,
    )
}

pub(super) fn rejected_command(sequence: u64) -> TestResult<DurableCommandRecord> {
    let command = TurnCommand::Start {
        command_id: CommandId::new(format!("rejected:{sequence}"))?,
        input: "".into(),
    };
    command_receipt(
        &command,
        sequence,
        None,
        DurableActorCommandEffect::Rejected,
        Some(&ControlError::new(
            ControlErrorKind::InvalidInput,
            "empty prompt",
        )),
    )
}

fn checkpoint(value: u128) -> TestResult<CheckpointId> {
    Ok(CheckpointId::try_from(uuid::Uuid::from_u128(value))?)
}

/// The cancelled terminal of root operation `operation_id`, published at
/// `checkpoint_id`.
pub(super) fn cancelled_terminal(
    operation_id: u64,
    turn_id: TurnId,
    checkpoint_id: CheckpointId,
) -> TestResult<DurableTerminalResultRecord> {
    let mut usage = crate::TurnUsage::default();
    usage.record_model_operation(None)?;
    Ok(DurableTerminalResultRecord {
        remedy: None,
        abandonment: None,
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: format!("root:{operation_id}"),
        turn_id,
        operation_id: OperationId(operation_id),
        checkpoint_id,
        conversation_identity: plakous_model::CanonicalHistory::default().identity(),
        outcome: DurableTerminalOutcome::Cancelled(DurableAgentError::from_error(
            &cancelled_error(),
        )?),
        usage,
    })
}

/// A finalized root operation of a turn that ran no provider call.
fn settled_root(operation_id: u64, turn_id: TurnId) -> TestResult<LedgerOperation> {
    let terminal = cancelled_terminal(
        operation_id,
        turn_id,
        checkpoint(u128::from(operation_id) << 8)?,
    )?;
    Ok(LedgerOperation::new(Operation::new(
        operation_id,
        &DurableOperationKind::Command {
            turn_id: Some(turn_id),
        },
        Request::Command,
        vec![Phase::Command(CommandPhase::Closed(
            CommandReport::Terminal(Box::new(terminal)),
        ))],
    )?))
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

pub(super) fn candidate(
    prior: &DriverState,
    ledger: RuntimeOperationLedger,
    checkpoint_id: CheckpointId,
) -> Result<(), AgentError> {
    use crate::runtime::checkpoint::candidate::SuccessorFacts;
    use crate::runtime::checkpoint::io::DurabilityCommitTelemetry;
    use crate::runtime::checkpoint::owner::PreparedCheckpoint;
    use crate::{TelemetryContext, TelemetryEmitter};
    use plakous_model::{DriverInstanceId, RunId, SystemClock};
    use std::sync::Arc;

    let id = prior.id().as_uuid();
    let telemetry = DurabilityCommitTelemetry {
        emitter: Arc::new(TelemetryEmitter::disabled()),
        clock: Arc::new(SystemClock),
        context: TelemetryContext::new(
            DriverInstanceId::try_from(id).map_err(|error| AgentError::from_identity(&error))?,
            prior.topology().session_id,
            prior.topology().branch_id,
            RunId::try_from(id).map_err(|error| AgentError::from_identity(&error))?,
        ),
    };
    let mut owner = PreparedCheckpoint::new(Arc::new(prior.clone()), None)?.start();
    futures::executor::block_on(owner.publish(
        SuccessorFacts {
            checkpoint_id,
            lifecycle: prior.lifecycle().clone(),
            history: prior.canonical().history().clone(),
            ledger,
            jobs: prior.jobs().clone(),
            named_state: prior.named_state().clone(),
            context: prior.canonical().context().retained_for_exact_resume(),
            family: prior.provider_state().cloned(),
        },
        &telemetry,
    ))
    .map(|_| ())
}

fn row_round_trip(
    ledger: &RuntimeOperationLedger,
    lifecycle: RuntimeLifecycle,
) -> TestResult<RuntimeOperationLedger> {
    use crate::feed::{FeedSeq, FeedTail};
    use crate::session::rows::{
        Head, OpenRoot, OpenedRows, RootRow, RowDelta, SessionRow, SessionState,
    };
    use crate::session::{BranchRevision, LineOrigin, SessionRevision};
    use crate::state_fixture::fixture_with_history_and_ledger;
    let prior = fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        0,
        false,
        Some(RuntimeOperationLedger::new(vec![], vec![])?),
        None,
    )?;
    let state = fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        1,
        false,
        Some(ledger.clone()),
        Some(lifecycle),
    )?;
    let topology = state.topology();
    let mut opened = OpenedRows {
        session: SessionRow {
            session: topology.session_id,
            state: SessionState::Live,
            durability: state.durability(),
            created_at: plakous_model::Timestamp::new(10, 0)?,
            branch: topology.branch_id,
            line: topology.line,
            line_generation: topology.line_generation,
            origin: LineOrigin::Created,
            head: Head {
                revision: BranchRevision::from_store(topology.branch_revision),
                checkpoint: state.id(),
            },
            topology: SessionRevision::INITIAL,
            feed: FeedTail::from_store(FeedSeq::new(1), FeedSeq::new(2)),
            history_epoch: state.history_epoch(),
            next_op: ledger.next_op(),
            binding: state.binding_bytes()?,
            context: state.context_bytes()?,
        },
        open_root: None,
        history: vec![],
        provider_state: vec![],
        commands: vec![],
        jobs: vec![],
        named_state: vec![],
    };
    for delta in operation_rows(&prior, &state)? {
        match delta {
            RowDelta::Command(row) => opened.commands.push(row),
            RowDelta::AdmitRoot { root, command } => {
                opened.open_root = Some(OpenRoot {
                    root: RootRow {
                        root,
                        command,
                        admitted: FeedSeq::new(2),
                    },
                    calls: vec![],
                    attempts: vec![],
                });
            }
            RowDelta::Call(row) => opened
                .open_root
                .as_mut()
                .ok_or("missing admission")?
                .calls
                .push(row),
            _ => return Err("unexpected operation delta".into()),
        }
    }
    let restored = DriverState::from_rows(&opened)?;
    assert_eq!(operation_rows(&restored, &state)?, []);
    Ok(restored.ledger().clone())
}

#[test]
fn a_queued_turn_preserves_settled_and_folded_effects() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(101))?;
    let queued = TurnId::try_from(uuid::Uuid::from_u128(102))?;
    let attempt = AttemptId::try_from(uuid::Uuid::from_u128(103))?;
    let commands = vec![
        root_command(1, turn)?.with_op(1)?,
        root_command(2, queued)?.with_op(2)?,
    ];
    let mut operations = vec![
        ledger_fixtures::dispatched_command(1, turn)?,
        ledger_fixtures::prepared_command(2, Some(queued))?,
    ];
    for id in [4, 5] {
        operations.push(ledger_fixtures::read_effect(
            id,
            turn,
            attempt,
            crate::CallId::try_from(uuid::Uuid::from_u128(u128::from(id)))?,
            true,
            id == 5,
        )?);
    }
    let ledger = RuntimeOperationLedger::new(commands, operations)?;
    let restored = row_round_trip(&ledger, working_lifecycle(turn, &ledger)?)?;
    assert_eq!(restored, ledger);
    Ok(())
}

#[test]
fn closing_a_turn_writes_its_exact_result_and_usage_only_once() -> TestResult {
    use crate::runtime::terminal::encode_terminal_result_record;
    use crate::session::rows::{RootRow, RowDelta};
    use crate::state_fixture::fixture_with_history_and_ledger;
    let turn = TurnId::try_from(uuid::Uuid::from_u128(111))?;
    let command = root_command(1, turn)?.with_op(1)?;
    let root = ModelOperationRoot::Turn(turn);
    let open = crate::manifest::LiveRoot {
        row: RootRow {
            root,
            command: CommandId::new(command.command_id())?,
            admitted: crate::feed::FeedSeq::new(2),
        },
        attempts: vec![],
    };
    let operation = ledger_fixtures::dispatched_command(1, turn)?;
    let history = plakous_model::CanonicalHistory::default();
    let terminal = cancelled_terminal(1, turn, checkpoint(3)?)?;
    let usage = terminal.usage;
    let result = encode_terminal_result_record(&terminal)?;
    let ledger = RuntimeOperationLedger::new(vec![command], vec![operation])?;
    let prior = fixture_with_history_and_ledger(
        history.clone(),
        1,
        true,
        Some(ledger.clone()),
        Some(working_lifecycle(turn, &ledger)?),
    )?
    .with_open_root(Some(open));
    let finished = ledger.advance(
        1,
        [Phase::Command(CommandPhase::Closed(
            CommandReport::Terminal(Box::new(terminal)),
        ))],
    )?;
    let next = fixture_with_history_and_ledger(history, 2, false, Some(finished), None)?;
    let rows = operation_rows(&prior, &next)?;
    let [
        RowDelta::Command(_),
        RowDelta::CloseRoot {
            root: closed,
            terminal,
            usage: stored,
        },
    ] = rows.as_slice()
    else {
        return Err("expected one command update and one closure".into());
    };
    assert_eq!(*closed, root);
    assert_eq!(terminal, &result);
    assert_eq!(stored, &serde_json::to_vec(&usage)?);
    assert_eq!(operation_rows(&next, &next)?, []);
    Ok(())
}

#[test]
fn retired_attempt_counter_is_root_bound_and_reconstructive() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x29))?;
    let foreign = TurnId::try_from(uuid::Uuid::from_u128(0x2a))?;
    let command = root_command(1, turn)?.with_op(1)?;
    let root = settled_root(1, turn)?;
    let ledger = RuntimeOperationLedger::new(vec![command], vec![root])?;
    assert!(
        ledger
            .clone()
            .with_retired_attempts(Some((turn, 0)))
            .is_err()
    );
    assert!(
        ledger
            .clone()
            .with_retired_attempts(Some((foreign, 1)))
            .is_err()
    );
    let ledger = ledger.with_retired_attempts(Some((turn, 5_100)))?;
    assert_eq!(ledger.retired_attempts(turn), 5_100);
    assert_eq!(ledger.retired_attempts(foreign), 0);
    let ledger = retain_quiescent_ledger(&ledger, &BTreeSet::new())?;
    let restored = row_round_trip(&ledger, RuntimeLifecycle::Quiescent)?;
    assert_eq!(restored, ledger);
    assert_eq!(
        restored.with_retired_attempts(None)?.retired_attempts(turn),
        0
    );
    Ok(())
}

#[test]
fn publication_rejects_unexplained_retired_counter_changes() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x2b))?;
    let operation = ledger_fixtures::dispatched_command(1, turn)?;
    let ledger = RuntimeOperationLedger::new(vec![root_command(1, turn)?], vec![operation])?
        .with_retired_attempts(Some((turn, 7)))?;
    let lifecycle = working_lifecycle(turn, &ledger)?;
    let source = crate::state_fixture::fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        1,
        true,
        Some(ledger),
        Some(lifecycle),
    )?;
    for count in [None, Some(6), Some(7), Some(8)] {
        let ledger = source
            .ledger()
            .clone()
            .with_retired_attempts(count.map(|n| (turn, n)))?;
        let result = candidate(&source, ledger, checkpoint(0x2e)?);
        if count == Some(7) {
            assert!(result.is_ok());
        } else {
            assert_eq!(
                result.err().ok_or("counter change published")?.message(),
                "checkpoint successor changed retired attempts without retirement"
            );
        }
    }
    Ok(())
}

#[test]
fn retention_keeps_counter_root_beyond_the_command_window() -> TestResult {
    let prior = TurnId::try_from(uuid::Uuid::from_u128(0x2f))?;
    let latest = TurnId::try_from(uuid::Uuid::from_u128(0x30))?;
    let mut commands = vec![root_command(1, prior)?];
    for sequence in 2..300 {
        commands.push(rejected_command(sequence)?);
    }
    commands.push(root_command(300, latest)?);
    let ledger = RuntimeOperationLedger::new(
        commands,
        vec![settled_root(1, prior)?, settled_root(2, latest)?],
    )?
    .with_retired_attempts(Some((prior, 17)))?;
    let retained = retain_quiescent_ledger(&ledger, &BTreeSet::new())?;
    assert!(retained.operation(1).is_some());
    assert_eq!(retained.retired_attempts(prior), 17);
    Ok(())
}

#[test]
fn quiescent_publication_cannot_discard_the_preceding_root_counter() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x700))?;
    let ledger =
        RuntimeOperationLedger::new(vec![root_command(1, turn)?], vec![settled_root(1, turn)?])?
            .with_retired_attempts(Some((turn, 7)))?;
    let source = crate::state_fixture::fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        1,
        true,
        Some(ledger),
        Some(RuntimeLifecycle::Quiescent),
    )?;
    let candidate = candidate(
        &source,
        source.ledger().clone().with_retired_attempts(None)?,
        checkpoint(0x701)?,
    );
    assert_eq!(
        candidate
            .err()
            .ok_or("idle counter reset published")?
            .message(),
        "checkpoint successor changed retired attempts without retirement"
    );
    Ok(())
}

#[test]
fn a_working_turn_cannot_inherit_another_roots_retired_counter() -> TestResult {
    let old = TurnId::try_from(uuid::Uuid::from_u128(0x710))?;
    let next = TurnId::try_from(uuid::Uuid::from_u128(0x711))?;
    let command = root_command(2, next)?;
    let record = ledger_fixtures::dispatched_command(2, next)?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, old)?, command],
        vec![settled_root(1, old)?, record],
    )?;
    for counter in [Some((old, 7)), None] {
        let ledger = ledger.clone().with_retired_attempts(counter)?;
        let lifecycle = working_lifecycle(next, &ledger)?;
        let result = crate::state_fixture::fixture_with_history_and_ledger(
            plakous_model::CanonicalHistory::default(),
            3,
            true,
            Some(ledger),
            Some(lifecycle),
        );
        assert_eq!(result.is_ok(), counter.is_none());
    }
    Ok(())
}

#[test]
fn retention_requires_an_actual_strictly_newer_sequence_anchor() -> TestResult {
    use crate::manifest::RetentionAnchor;
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x39))?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?, rejected_command(2)?],
        vec![settled_root(1, turn)?, settled_root(2, turn)?],
    )?;
    let retained = ledger.retained(RetentionAnchor::ExistingHighest, |_| false, |_| false)?;
    assert_eq!(retained.operations()[0].operation_id(), 2);
    assert_eq!(retained.commands()[0].sequence(), 2);
    for id in [1, 2] {
        assert!(
            ledger
                .retained(
                    RetentionAnchor::NewRecord(Box::new(settled_root(id, turn)?)),
                    |_| false,
                    |_| false,
                )
                .is_err()
        );
    }
    let retained = ledger.retained(
        RetentionAnchor::NewRecord(Box::new(settled_root(3, turn)?)),
        |_| false,
        |_| false,
    )?;
    assert_eq!(retained.operations()[0].operation_id(), 3);
    assert!(retained.preserves_high_water_of(&ledger));
    Ok(())
}

#[test]
fn every_publication_refuses_cold_rebuilt_high_water_regression() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x3a))?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?, rejected_command(2)?],
        vec![settled_root(1, turn)?, settled_root(2, turn)?],
    )?;
    let source = crate::state_fixture::fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        1,
        false,
        Some(ledger),
        None,
    )?;
    let manifest = &source;
    for (commands, operations) in [(1, 2), (2, 1), (2, 2)] {
        // Deliberately use the public cold constructor, not retention: the
        // publication boundary must catch regressions from every producer.
        let ledger = RuntimeOperationLedger::new(
            manifest.ledger().commands()[..commands]
                .iter()
                .copied()
                .cloned()
                .collect(),
            manifest.ledger().operations()[..operations]
                .iter()
                .copied()
                .cloned()
                .collect(),
        )?;
        let result = candidate(&source, ledger, checkpoint(0x3b)?);
        if commands == 2 && operations == 2 {
            assert!(result.is_ok(), "equal high-water marks remain publishable");
        } else {
            let error = result.err().ok_or("regressed successor was accepted")?;
            assert_eq!(error.kind(), AgentErrorKind::Internal);
            assert_eq!(
                error.to_string(),
                "checkpoint successor regressed a ledger high-water mark"
            );
        }
    }
    Ok(())
}

#[test]
fn new_root_retention_never_drops_unresolved_operations() -> TestResult {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x40))?;
    let next = TurnId::try_from(uuid::Uuid::from_u128(0x41))?;
    let pending = ledger_fixtures::prepared_attempt(
        2,
        ModelOperationRoot::Turn(turn),
        AttemptId::try_from(uuid::Uuid::from_u128(0x42))?,
    )?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?, root_command(2, next)?],
        vec![settled_root(1, turn)?, pending.clone()],
    )?;
    let retained = retain_quiescent_ledger(&ledger, &BTreeSet::new())?;
    assert_eq!(retained.operations().last().copied(), Some(&pending));
    Ok(())
}

/// Turn A's fold failed after dispatch and the turn was refused; turn B,
/// the last root, was refused before any provider call. Retention of the
/// quiescent ledger past the high-water mark drops turn A's records, but
/// keeps the failed fold the paid-fold guard reads, so the host does not
/// pay for a second fold of the same source.
#[test]
fn retention_keeps_the_failed_fold_the_paid_fold_guard_reads() -> TestResult {
    let turn_a = TurnId::try_from(uuid::Uuid::from_u128(0xa))?;
    let turn_b = TurnId::try_from(uuid::Uuid::from_u128(0xb))?;
    let mut commands = vec![root_command(1, turn_a)?];
    for sequence in 2..=2_100 {
        commands.push(rejected_command(sequence)?);
    }
    commands.push(root_command(2_101, turn_b)?);
    let workflow = crate::SessionWorkflowId::new([0x5e; 32])?;
    // The fold's provider failed and its fold recorded the failure.
    let failed_fold = ledger_fixtures::settled_attempt(
        2,
        ModelOperationRoot::SessionWorkflow(workflow),
        AttemptId::try_from(uuid::Uuid::from_u128(0xf0))?,
        true,
    )?;
    let ledger = RuntimeOperationLedger::new(
        commands,
        vec![
            settled_root(1, turn_a)?,
            failed_fold,
            settled_root(3, turn_b)?,
        ],
    )?;
    assert!(crate::runtime::driver::ledger_paid_fold_failed_since_last_round(&ledger));
    let retained = retain_quiescent_ledger(&ledger, &BTreeSet::new())?;
    let kept = retained
        .operations()
        .iter()
        .map(|record| record.operation_id())
        .collect::<Vec<_>>();
    assert_eq!(kept, vec![2, 3]);
    assert!(crate::runtime::driver::ledger_paid_fold_failed_since_last_round(&retained));
    Ok(())
}

/// N14: a compaction attempt folded as neither applied nor failed, whether
/// abandoned after dispatch or kept after a failure its workflow did not
/// record, leaves a root's paid-fold history exactly as it was: it is not a
/// failure and does not reset the backoff the earlier failure started.
#[test]
fn a_fold_that_neither_applied_nor_failed_leaves_the_paid_fold_history_unchanged() -> TestResult {
    use crate::runtime::driver::{PaidFoldHistory, paid_fold_history};
    use crate::runtime::operation_record::typed::{AttemptFold, AttemptPhase};

    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x14))?;
    let workflow = ModelOperationRoot::SessionWorkflow(crate::SessionWorkflowId::new([0x14; 32])?);
    let attempt = |n: u128| AttemptId::try_from(uuid::Uuid::from_u128(0x1400 + n));
    let failed = ledger_fixtures::settled_attempt(2, workflow, attempt(2)?, true)?;
    let round =
        ledger_fixtures::settled_attempt(4, ModelOperationRoot::Turn(turn), attempt(4)?, true)?;
    let abandoned = ledger_fixtures::unresolved(&ledger_fixtures::dispatched(
        &ledger_fixtures::prepared_attempt(3, workflow, attempt(3)?)?,
    )?)?;
    let abandoned = LedgerOperation::new(
        abandoned
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Abandoned))])?,
    );
    let failure_kept = ledger_fixtures::settled_attempt(3, workflow, attempt(3)?, false)?;
    let failure_kept = LedgerOperation::new(
        failure_kept
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept))])?,
    );
    let history = |operations: Vec<LedgerOperation>| -> TestResult<Option<PaidFoldHistory>> {
        let ledger = RuntimeOperationLedger::new(vec![root_command(1, turn)?], operations)?;
        Ok(paid_fold_history(&ledger, turn))
    };
    let without = history(vec![settled_root(1, turn)?, failed.clone(), round.clone()])?;
    assert_eq!(
        without,
        Some(PaidFoldHistory {
            failures: 1,
            consecutive_failures: 1,
            rounds: 1,
        })
    );
    for neither in [abandoned, failure_kept] {
        assert!(neither.is_folded() && !neither.dispatches().is_empty());
        let with = history(vec![
            settled_root(1, turn)?,
            failed.clone(),
            neither,
            round.clone(),
        ])?;
        assert_eq!(with, without);
    }
    Ok(())
}

/// The rows `open` would read for `state`, before any operation row.
pub(super) fn session_rows(
    state: &DriverState,
    seq: crate::feed::FeedSeq,
) -> TestResult<crate::session::rows::OpenedRows> {
    use crate::feed::{FeedSeq, FeedTail};
    use crate::session::rows::{Head, OpenedRows, SessionRow, SessionState};
    use crate::session::{BranchRevision, LineOrigin, SessionRevision};
    let topology = state.topology();
    Ok(OpenedRows {
        session: SessionRow {
            session: topology.session_id,
            state: SessionState::Live,
            durability: state.durability(),
            created_at: plakous_model::Timestamp::new(10, 0)?,
            branch: topology.branch_id,
            line: topology.line,
            line_generation: topology.line_generation,
            origin: LineOrigin::Created,
            head: Head {
                revision: BranchRevision::from_store(topology.branch_revision),
                checkpoint: state.id(),
            },
            topology: SessionRevision::INITIAL,
            feed: FeedTail::from_store(FeedSeq::new(1), seq),
            history_epoch: state.history_epoch(),
            next_op: state.ledger().next_op(),
            binding: state.binding_bytes()?,
            context: state.context_bytes()?,
        },
        open_root: None,
        history: vec![],
        provider_state: vec![],
        commands: vec![],
        jobs: vec![],
        named_state: vec![],
    })
}

/// Applies one commit's operation rows to `rows` as the store would, at
/// feed sequence `seq`.
pub(super) fn apply_operation_rows(
    rows: &mut crate::session::rows::OpenedRows,
    deltas: Vec<crate::session::rows::RowDelta>,
    seq: crate::feed::FeedSeq,
) -> TestResult {
    use crate::session::rows::{OpenRoot, RootRow, RowDelta};
    for delta in deltas {
        match delta {
            RowDelta::Command(row) => {
                rows.commands.retain(|stored| stored.command != row.command);
                rows.commands.push(row);
            }
            RowDelta::AdmitRoot { root, command } => {
                rows.open_root = Some(OpenRoot {
                    root: RootRow {
                        root,
                        command,
                        admitted: seq,
                    },
                    calls: vec![],
                    attempts: vec![],
                });
            }
            RowDelta::Call(mut row) => {
                row.seq = seq;
                rows.open_root
                    .as_mut()
                    .ok_or("missing admission")?
                    .calls
                    .push(row);
            }
            RowDelta::Attempt(mut row) => {
                row.seq = seq;
                rows.open_root
                    .as_mut()
                    .ok_or("missing admission")?
                    .attempts
                    .push(row);
            }
            RowDelta::CloseRoot { root, .. } => {
                assert_eq!(
                    rows.open_root.take().ok_or("missing admission")?.root.root,
                    root
                );
            }
            _ => return Err("unexpected operation delta".into()),
        }
    }
    // The store reads an open root's rows in this order.
    if let Some(open) = rows.open_root.as_mut() {
        open.calls.sort_by_key(|row| (row.op, row.phase.number()));
        open.attempts
            .sort_by_key(|row| (row.attempt, row.seq, row.phase.number()));
    }
    Ok(())
}

pub(super) fn relay(n: u64) -> Result<typed::Relay, AgentError> {
    typed::Relay::located(
        &ModelJournalLocator {
            deadline_unix_ms: 1_000 + n,
            reference: format!("relay:{n}"),
            decoder: "fixture-decoder".to_owned(),
        },
        TurnBudgets::default(),
        false,
    )
}

/// N5: a relayed round with three retries, reopened from its rows after each
/// commit, lists every transmission the live ledger does, in order.
#[test]
fn a_relayed_round_reopened_after_each_commit_keeps_every_transmission() -> TestResult {
    use crate::feed::FeedSeq;
    use crate::runtime::operation_record::typed::AttemptPhase;
    use crate::state_fixture::fixture_with_history_and_ledger;
    use plakous_model::ModelDispatchRetry;

    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x55_01))?;
    let attempt = AttemptId::try_from(uuid::Uuid::from_u128(0x55_02))?;
    let transmissions = |ledger: &RuntimeOperationLedger| {
        ledger
            .operation(2)
            .and_then(|record| record.operation().as_attempt())
            .map_or_else(Vec::new, |attempt| {
                attempt
                    .transmissions()
                    .map(|(relay, retry)| (relay.clone(), retry))
                    .collect::<Vec<_>>()
            })
    };
    let mut ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?.with_op(1)?],
        vec![
            ledger_fixtures::dispatched_command(1, turn)?,
            ledger_fixtures::prepared_attempt(2, ModelOperationRoot::Turn(turn), attempt)?,
        ],
    )?;
    let mut commits = vec![ledger.clone()];
    ledger = ledger.advance(2, [Phase::Attempt(AttemptPhase::Dispatched(relay(0)?))])?;
    commits.push(ledger.clone());
    for n in 1..=3 {
        ledger = ledger.advance(
            2,
            [Phase::Attempt(AttemptPhase::RelayRetry {
                retry: ModelDispatchRetry::ProvenUnsent,
                relay: relay(n)?,
            })],
        )?;
        commits.push(ledger.clone());
    }

    let history = plakous_model::CanonicalHistory::default();
    let mut prior = fixture_with_history_and_ledger(
        history.clone(),
        0,
        false,
        Some(RuntimeOperationLedger::new(vec![], vec![])?),
        None,
    )?;
    let mut opened = None;
    for (index, live) in commits.iter().enumerate() {
        let number = u128::try_from(index)? + 1;
        let seq = FeedSeq::new(u64::try_from(number)? + 1);
        let state = fixture_with_history_and_ledger(
            history.clone(),
            number,
            true,
            Some(live.clone()),
            Some(working_lifecycle(turn, live)?),
        )?;
        let mut rows = match opened.take() {
            Some(rows) => rows,
            None => session_rows(&state, seq)?,
        };
        let head = session_rows(&state, seq)?.session;
        rows.session = head;
        apply_operation_rows(&mut rows, operation_rows(&prior, &state)?, seq)?;
        let reopened = DriverState::from_rows(&rows)?;
        assert!(
            transmissions(reopened.ledger()) == transmissions(live),
            "commit {number} reopened with other transmissions"
        );
        assert_eq!(
            reopened
                .ledger()
                .operation(2)
                .map(LedgerOperation::phase_kinds),
            live.operation(2).map(LedgerOperation::phase_kinds),
        );
        prior = reopened;
        opened = Some(rows);
    }
    assert_eq!(transmissions(&ledger).len(), 4);
    Ok(())
}

/// Removes the last field of the first object holding more than one.
fn drop_one_field(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) if map.len() > 1 => {
            let last = map.keys().next_back().cloned();
            last.is_some_and(|key| map.remove(&key).is_some())
        }
        serde_json::Value::Object(map) => map.values_mut().any(drop_one_field),
        serde_json::Value::Array(items) => items.iter_mut().any(drop_one_field),
        _ => false,
    }
}

/// Empties the first one-field object nested under another, such as the
/// claim in `{"Claimed":{"digest":...}}`, for bodies with no larger object.
fn drop_only_nested_field(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => map.values_mut().any(|inner| match inner {
            serde_json::Value::Object(fields) if fields.len() == 1 => {
                fields.clear();
                true
            }
            other => drop_only_nested_field(other),
        }),
        serde_json::Value::Array(items) => items.iter_mut().any(drop_only_nested_field),
        _ => false,
    }
}

/// A relayed round retried once, settled with a response and folded.
pub(super) fn relayed_round(
    op: u64,
    root: ModelOperationRoot,
    attempt: AttemptId,
) -> TestResult<Operation> {
    use crate::runtime::operation_record::provider_outcome::test_support::outcome_record;
    use crate::runtime::operation_record::typed::{AttemptEvidence, AttemptFold, AttemptPhase};
    use plakous_model::{Digest, DigestDomain, FinishDetails, FinishReason, ModelResponse};

    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"row-bodies"])?,
    );
    Ok(ledger_fixtures::prepared_attempt(op, root, attempt)?
        .operation()
        .append([
            Phase::Attempt(AttemptPhase::Dispatched(relay(0)?)),
            Phase::Attempt(AttemptPhase::RelayRetry {
                retry: plakous_model::ModelDispatchRetry::Refused,
                relay: relay(1)?,
            }),
            Phase::Attempt(AttemptPhase::Settled {
                not_dispatched: false,
                evidence: AttemptEvidence::Round(Box::new(outcome_record(Ok(&response))?)),
            }),
            Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept)),
        ])?)
}

/// A mutating effect claimed and dispatched whose outcome was reported
/// but not observed.
pub(super) fn uncertain_mutation(
    op: u64,
    turn: TurnId,
    attempt: AttemptId,
) -> TestResult<Operation> {
    use crate::runtime::operation_record::typed::{CallPhase, CallUnobserved};

    let mutating_call = crate::CallId::try_from(uuid::Uuid::from_u128(0x88_04))?;
    Ok(ledger_fixtures::mutating_effect(
        op,
        turn,
        attempt,
        ledger_fixtures::tool_call(mutating_call, "probe", "{}")?,
    )?
    .operation()
    .append([
        Phase::Call(ledger_fixtures::claimed()?),
        Phase::Dispatched,
        Phase::Call(CallPhase::Unresolved(CallUnobserved::reported(
            EntryId::try_from(uuid::Uuid::from_u128(0x88_05))?,
            &Ok(ledger_fixtures::execution(
                mutating_call,
                "uncertain",
                true,
            )?),
        )?)),
    ])?)
}

/// N8: every operation row body decodes and re-encodes to the bytes stored,
/// and a body with one field removed is corrupt: a command, a round, read,
/// mutating and process calls, a workflow, a retained attempt and a
/// decision request.
#[tokio::test]
async fn every_row_body_round_trips_exactly_and_a_missing_field_is_corrupt() -> TestResult {
    use crate::feed::FeedSeq;
    use crate::runtime::operation_record::{call_rows_at, progress_row_of};
    use crate::session::rows::RowDelta;
    use crate::state_fixture::fixture_with_history_and_ledger;

    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x88_01))?;
    let attempt = AttemptId::try_from(uuid::Uuid::from_u128(0x88_02))?;
    let root = ModelOperationRoot::Turn(turn);
    let round = relayed_round(2, root, attempt)?;
    let uncertain = uncertain_mutation(4, turn, attempt)?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?.with_op(1)?],
        vec![
            ledger_fixtures::dispatched_command(1, turn)?,
            LedgerOperation::new(round),
            ledger_fixtures::read_effect(
                3,
                turn,
                attempt,
                crate::CallId::try_from(uuid::Uuid::from_u128(0x88_03))?,
                true,
                true,
            )?,
            LedgerOperation::new(uncertain),
            ledger_fixtures::dispatched(&ledger_fixtures::prepared_process(
                5,
                turn,
                crate::manifest::ProcessSessionId::new([0x88; 16])?,
                crate::manifest::ProcessSessionOwnerGeneration::new(3)?,
            )?)?,
        ],
    )?;
    let history = plakous_model::CanonicalHistory::default();
    let prior = fixture_with_history_and_ledger(
        history.clone(),
        0,
        false,
        Some(RuntimeOperationLedger::new(vec![], vec![])?),
        None,
    )?;
    let state = fixture_with_history_and_ledger(
        history,
        1,
        true,
        Some(ledger.clone()),
        Some(working_lifecycle(turn, &ledger)?),
    )?;
    let seq = FeedSeq::new(2);
    let deltas = operation_rows(&prior, &state)?;
    let mut rows = session_rows(&state, seq)?;
    apply_operation_rows(&mut rows, deltas.clone(), seq)?;
    let reopened = DriverState::from_rows(&rows)?;
    assert_eq!(reopened.ledger(), &ledger);
    let bodies = |deltas: &[RowDelta]| {
        deltas
            .iter()
            .filter_map(|delta| match delta {
                RowDelta::Command(row) => Some(row.record.clone()),
                RowDelta::Call(row) => row.body.clone(),
                RowDelta::Attempt(row) => row.body.clone(),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        bodies(&operation_rows(&prior, &reopened)?),
        bodies(&deltas),
        "a reopened body re-encodes differently"
    );

    // A workflow and a closed root's retained attempt are progress rows.
    let workflow = ledger_fixtures::published_placeholders(
        6,
        crate::SessionWorkflowId::new([0x88; 32])?,
        "row-bodies-workflow",
        CheckpointId::try_from(uuid::Uuid::from_u128(0x88_06))?,
    )?;
    let retained = ledger_fixtures::settled_attempt(
        7,
        ModelOperationRoot::Turn(TurnId::try_from(uuid::Uuid::from_u128(0x88_07))?),
        AttemptId::try_from(uuid::Uuid::from_u128(0x88_08))?,
        true,
    )?;
    for operation in [&workflow, &retained] {
        rows.commands.push(progress_row_of(operation)?);
    }
    rows.session.next_op = 8;
    let reopened = DriverState::from_rows(&rows)?;
    for operation in [&workflow, &retained] {
        let stored = reopened
            .ledger()
            .operation(operation.operation_id())
            .ok_or("a progress row did not reopen")?;
        assert_eq!(stored, operation);
        assert_eq!(
            progress_row_of(stored)?.record,
            progress_row_of(operation)?.record,
            "a reopened progress row re-encodes differently"
        );
    }

    let mut checked = 0;
    for index in 0.. {
        let mut damaged = rows.clone();
        let (calls, attempts) = match damaged.open_root.as_mut() {
            Some(open) => (open.calls.iter_mut(), open.attempts.iter_mut()),
            None => (
                std::slice::IterMut::default(),
                std::slice::IterMut::default(),
            ),
        };
        let mut bodies = damaged
            .commands
            .iter_mut()
            .map(|row| &mut row.record)
            .chain(calls.filter_map(|row| row.body.as_mut()))
            .chain(attempts.filter_map(|row| row.body.as_mut()));
        let Some(body) = bodies.nth(index) else {
            break;
        };
        let mut value: serde_json::Value = serde_json::from_slice(body)?;
        if !drop_one_field(&mut value) && !drop_only_nested_field(&mut value) {
            continue;
        }
        *body = serde_json::to_vec(&value)?;
        let error = DriverState::from_rows(&damaged)
            .err()
            .ok_or_else(|| format!("row body {index} decoded with a field removed"))?;
        assert_eq!(
            error.store_error(),
            Some(crate::SessionStoreError::corrupt()),
            "row body {index}: {error}"
        );
        checked += 1;
    }
    assert!(checked >= 14, "only {checked} bodies had a field to remove");

    // A decision request's rows, read alone.
    let records = crate::runtime::durable::tests::decision_turn_records().await?;
    let decision = records
        .iter()
        .find(|record| record.class() == OperationClass::DecisionRequired)
        .ok_or("a pending effect decision")?;
    let stored = call_rows_at(decision, &[1, 2])?;
    let reopened = RuntimeOperationLedger::call_from_rows(&stored)?;
    assert_eq!(&reopened, decision);
    assert_eq!(call_rows_at(&reopened, &[1, 2])?, stored);
    let mut damaged = stored.clone();
    let body = damaged[0].body.as_mut().ok_or("a prepared decision body")?;
    let mut value: serde_json::Value = serde_json::from_slice(body)?;
    assert!(drop_one_field(&mut value));
    *body = serde_json::to_vec(&value)?;
    assert_eq!(
        RuntimeOperationLedger::call_from_rows(&damaged)
            .err()
            .ok_or("a decision request decoded with a field removed")?
            .store_error(),
        Some(crate::SessionStoreError::corrupt())
    );
    Ok(())
}

/// A stored body is read only as the exact bytes this build writes: a
/// call's prepared row with a trailing space, or with its two keys
/// swapped, is still JSON but corrupt, while the rows as written reopen.
#[test]
fn a_padded_or_reordered_row_body_is_corrupt() -> TestResult {
    use crate::feed::FeedSeq;
    use crate::state_fixture::fixture_with_history_and_ledger;

    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x89_01))?;
    let attempt = AttemptId::try_from(uuid::Uuid::from_u128(0x89_02))?;
    let ledger = RuntimeOperationLedger::new(
        vec![root_command(1, turn)?.with_op(1)?],
        vec![
            ledger_fixtures::dispatched_command(1, turn)?,
            ledger_fixtures::read_effect(
                2,
                turn,
                attempt,
                crate::CallId::try_from(uuid::Uuid::from_u128(0x89_03))?,
                true,
                true,
            )?,
        ],
    )?;
    let history = plakous_model::CanonicalHistory::default();
    let prior = fixture_with_history_and_ledger(
        history.clone(),
        0,
        false,
        Some(RuntimeOperationLedger::new(vec![], vec![])?),
        None,
    )?;
    let state = fixture_with_history_and_ledger(
        history,
        1,
        true,
        Some(ledger.clone()),
        Some(working_lifecycle(turn, &ledger)?),
    )?;
    let seq = FeedSeq::new(2);
    let mut rows = session_rows(&state, seq)?;
    apply_operation_rows(&mut rows, operation_rows(&prior, &state)?, seq)?;
    assert_eq!(DriverState::from_rows(&rows)?.ledger(), &ledger);

    let stored = rows
        .open_root
        .as_ref()
        .and_then(|open| open.calls.first())
        .and_then(|row| row.body.clone())
        .ok_or("a prepared call row")?;
    let mut padded = stored.clone();
    padded.push(b' ');
    let text = std::str::from_utf8(&stored)?;
    let (intent, request) = text
        .strip_prefix(r#"{"intent":"#)
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|fields| fields.split_once(r#","request":"#))
        .ok_or("a prepared call body is its intent then its request")?;
    let swapped = format!(r#"{{"request":{request},"intent":{intent}}}"#).into_bytes();
    for (name, body) in [("padded", padded), ("swapped", swapped)] {
        assert_ne!(body, stored);
        serde_json::from_slice::<serde_json::Value>(&body)?;
        let mut damaged = rows.clone();
        *damaged
            .open_root
            .as_mut()
            .and_then(|open| open.calls.first_mut())
            .and_then(|row| row.body.as_mut())
            .ok_or("a prepared call row")? = body;
        let error = DriverState::from_rows(&damaged)
            .err()
            .ok_or_else(|| format!("the {name} body reopened"))?;
        assert_eq!(
            error.store_error(),
            Some(crate::SessionStoreError::corrupt()),
            "{name}: {error}"
        );
    }
    Ok(())
}
