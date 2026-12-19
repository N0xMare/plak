//! The frozen bytes of each operation row body this epoch stores, one file
//! per row kind under `row_pins/`, one body per line.
//!
//! A difference is a stored-format change: bump the runtime epoch, never
//! re-pin silently. To pin a reviewed change, run the test with
//! `PLAK_REPIN_LEDGER_ROWS=1`, which rewrites the files from the fixtures.

use super::tests::{cancelled_terminal, relayed_round, root_command, uncertain_mutation};
use super::typed::{
    AttemptEvidence, AttemptFold, AttemptPhase, AttemptUnobserved, CallPhase, CallReport,
    CommandOp, CommandPhase, CommandReport, CompactionClose, CompactionRequest, Fold, Operation,
    Phase, Publication, Request, WorkflowPhase,
};
use super::{
    LedgerOperation, RuntimeOperationLedger, attempt_rows_of, call_rows_at, close_bodies_of,
    command_row, progress_row_of,
};
use crate::runtime::compaction::instruction::retirement_fold_pair;
use crate::runtime::control::command_receipt;
use crate::runtime::ledger_fixtures;
use crate::{
    CheckpointId, CommandId, ControlError, ControlErrorKind, SessionWorkflowId, TurnCommand,
};
use plakous_model::{AttemptId, ModelOperationRoot, TurnId};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn id<T>(value: u128) -> TestResult<T>
where
    T: TryFrom<uuid::Uuid>,
    T::Error: std::error::Error + 'static,
{
    Ok(T::try_from(uuid::Uuid::from_u128(value))?)
}

/// Compares `bodies` with the pinned file `row_pins/{kind}.jsonl`.
fn check(kind: &str, pinned: &str, bodies: impl IntoIterator<Item = Vec<u8>>) -> TestResult {
    let mut actual = String::new();
    for body in bodies {
        actual.push_str(std::str::from_utf8(&body)?);
        actual.push('\n');
    }
    if std::env::var_os("PLAK_REPIN_LEDGER_ROWS").is_some() {
        let path = format!(
            "{}/src/runtime/operation_record/row_pins/{kind}.jsonl",
            env!("CARGO_MANIFEST_DIR")
        );
        std::fs::write(path, &actual)?;
        return Ok(());
    }
    assert!(
        actual == pinned,
        "the stored {kind} row bytes changed: bump the runtime epoch and pin the new \
         bytes in row_pins/{kind}.jsonl. Now:\n{actual}"
    );
    Ok(())
}

fn call_bodies(operation: &LedgerOperation) -> TestResult<Vec<Vec<u8>>> {
    let seqs = (1..=operation.phase_count() as u64).collect::<Vec<_>>();
    Ok(call_rows_at(operation, &seqs)?
        .into_iter()
        .filter_map(|row| row.body)
        .collect())
}

/// An accepted root whose command closed with its terminal, and a rejected
/// command with no operation.
#[test]
fn the_command_row_bytes_are_frozen() -> TestResult {
    let turn = id::<TurnId>(0x0901)?;
    let receipt = root_command(1, turn)?.with_op(1)?;
    let closed = CommandOp {
        op: 1,
        turn: Some(turn),
        phases: vec![
            CommandPhase::Prepared,
            CommandPhase::Dispatched,
            CommandPhase::Closed(CommandReport::Terminal(Box::new(cancelled_terminal(
                1,
                turn,
                id::<CheckpointId>(0x0902)?,
            )?))),
        ],
    };
    Operation::Command(closed.clone()).check()?;
    let rejected = command_receipt(
        &TurnCommand::Start {
            command_id: CommandId::new("pin:rejected")?,
            input: "".into(),
        },
        2,
        None,
        crate::runtime::DurableActorCommandEffect::Rejected,
        Some(&ControlError::new(
            ControlErrorKind::InvalidInput,
            "empty prompt",
        )),
    )?;
    check(
        "command",
        include_str!("row_pins/command.jsonl"),
        [
            command_row(&receipt, Some(closed))?.record,
            command_row(&rejected, None)?.record,
        ],
    )
}

/// A read effect that ran and was folded, and a mutating effect claimed,
/// dispatched and left with an unobserved outcome.
#[test]
fn the_effect_call_row_bytes_are_frozen() -> TestResult {
    let (turn, attempt) = (id::<TurnId>(0x0911)?, id::<AttemptId>(0x0912)?);
    let read = ledger_fixtures::read_effect(3, turn, attempt, id(0x0913)?, true, true)?;
    let mutating = LedgerOperation::new(uncertain_mutation(4, turn, attempt)?);
    let mut bodies = call_bodies(&read)?;
    bodies.extend(call_bodies(&mutating)?);
    check(
        "effect_call",
        include_str!("row_pins/effect_call.jsonl"),
        bodies,
    )
}

/// A process session's lifetime, joined and folded.
#[test]
fn the_process_call_row_bytes_are_frozen() -> TestResult {
    let turn = id::<TurnId>(0x0921)?;
    let prepared = ledger_fixtures::prepared_process(
        5,
        turn,
        crate::manifest::ProcessSessionId::new([0x92; 16])?,
        crate::manifest::ProcessSessionOwnerGeneration::new(3)?,
    )?;
    let joined = LedgerOperation::new(prepared.operation().append([
        Phase::Dispatched,
        Phase::Call(CallPhase::settled(
            CallReport::ProcessJoined {
                turn,
                session: [0x92; 16],
                generation: 3,
            },
            false,
        )),
        Phase::Call(CallPhase::Folded(Fold::Kept)),
    ])?);
    check(
        "process_call",
        include_str!("row_pins/process_call.jsonl"),
        call_bodies(&joined)?,
    )
}

/// A relayed round retried once, settled with a response and folded.
#[test]
fn the_attempt_row_bytes_are_frozen() -> TestResult {
    let turn = id::<TurnId>(0x0931)?;
    let round = LedgerOperation::new(relayed_round(
        2,
        ModelOperationRoot::Turn(turn),
        id(0x0932)?,
    )?);
    let ledger = RuntimeOperationLedger::new(Vec::new(), vec![round.clone()])?;
    check(
        "attempt",
        include_str!("row_pins/attempt.jsonl"),
        attempt_rows_of(&ledger, &round)?
            .into_iter()
            .filter_map(|row| row.body),
    )
}

/// A placeholder compaction decided and published in one commit.
#[test]
fn the_workflow_row_bytes_are_frozen() -> TestResult {
    let workflow = ledger_fixtures::published_placeholders(
        6,
        SessionWorkflowId::new([0x94; 32])?,
        "pin:workflow",
        id(0x0941)?,
    )?;
    check(
        "workflow",
        include_str!("row_pins/workflow.jsonl"),
        [progress_row_of(&workflow)?.record],
    )
}

/// A closed root's attempt that settled with its relay journal unclaimed.
#[test]
fn the_retained_attempt_row_bytes_are_frozen() -> TestResult {
    let attempt = ledger_fixtures::settled_attempt(
        7,
        ModelOperationRoot::Turn(id(0x0951)?),
        id(0x0952)?,
        true,
    )?;
    check(
        "retained_attempt",
        include_str!("row_pins/retained_attempt.jsonl"),
        [progress_row_of(&attempt)?.record],
    )
}

/// A decision call that asked, then settled without starting its effect.
#[tokio::test]
async fn the_decision_call_row_bytes_are_frozen() -> TestResult {
    let records = crate::runtime::durable::tests::decision_turn_records().await?;
    let asked = records
        .iter()
        .find(|record| record.class() == super::OperationClass::DecisionRequired)
        .ok_or("a pending effect decision")?;
    let settled = LedgerOperation::new(asked.operation().append([Phase::Call(
        CallPhase::settled(CallReport::NotStarted, true),
    )])?);
    check(
        "decision_call",
        include_str!("row_pins/decision_call.jsonl"),
        call_bodies(&settled)?,
    )
}

/// What a root close writes for its terminal and usage: a turn's terminal
/// record and usage, then a paid compaction workflow's close and the usage
/// of its summary.
#[test]
fn the_close_root_row_bytes_are_frozen() -> TestResult {
    let turn = id::<TurnId>(0x0961)?;
    let receipt = root_command(1, turn)?.with_op(1)?;
    let closed = LedgerOperation::new(
        ledger_fixtures::dispatched_command(1, turn)?
            .operation()
            .append([Phase::Command(CommandPhase::Closed(
                CommandReport::Terminal(Box::new(cancelled_terminal(
                    1,
                    turn,
                    id::<CheckpointId>(0x0962)?,
                )?)),
            ))])?,
    );
    let command = CommandId::new(receipt.command_id())?;
    let ledger = RuntimeOperationLedger::new(vec![receipt], vec![closed])?;
    let (turn_terminal, turn_usage) =
        close_bodies_of(&ledger, ModelOperationRoot::Turn(turn), &command)?;

    let paid = retirement_fold_pair(0x0971, true)?;
    let workflow = paid
        .first()
        .and_then(|record| record.operation().as_workflow())
        .ok_or("a paid workflow")?
        .clone();
    let command = CommandId::new(format!("plakous:operation:{}", workflow.op))?;
    let ledger = RuntimeOperationLedger::new(Vec::new(), paid)?;
    let (workflow_terminal, workflow_usage) = close_bodies_of(
        &ledger,
        ModelOperationRoot::SessionWorkflow(workflow.workflow),
        &command,
    )?;
    check(
        "close_root",
        include_str!("row_pins/close_root.jsonl"),
        [turn_terminal, turn_usage, workflow_terminal, workflow_usage],
    )
}

/// A turn's completed terminal: the entry ids of its two output items and
/// every other part of the response, whose items the history holds.
#[test]
fn the_completed_terminal_row_bytes_are_frozen() -> TestResult {
    use crate::runtime::terminal::{CompletedResponse, DurableTerminalOutcome};
    use plakous_model::{
        Actor, ContentBlock, ConversationItem, Digest, DigestDomain, EntryId, FinishDetails,
        FinishReason, ModelResponse, Provenance, TextBlock, Usage,
    };
    let turn = id::<TurnId>(0x09a1)?;
    let receipt = root_command(1, turn)?.with_op(1)?;
    let output = [0x09a3, 0x09a4]
        .into_iter()
        .map(|entry| {
            Ok(ConversationItem::new(
                id::<EntryId>(entry)?,
                Actor::Assistant,
                vec![ContentBlock::Text(TextBlock::new("answer", None)?)],
                Provenance::ModelOutput,
            )?)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let response = ModelResponse::new(
        output,
        FinishDetails::new(FinishReason::Stop, None),
        Some(Usage::new(3, 5, 2, 1, 0)),
        Some("response:pin".to_owned()),
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"completed"])?,
    );
    let mut terminal = cancelled_terminal(1, turn, id::<CheckpointId>(0x09a2)?)?;
    terminal.outcome = DurableTerminalOutcome::Completed(CompletedResponse::of(&response));
    let closed = LedgerOperation::new(
        ledger_fixtures::dispatched_command(1, turn)?
            .operation()
            .append([Phase::Command(CommandPhase::Closed(
                CommandReport::Terminal(Box::new(terminal)),
            ))])?,
    );
    let command = CommandId::new(receipt.command_id())?;
    let ledger = RuntimeOperationLedger::new(vec![receipt], vec![closed])?;
    let (terminal, usage) = close_bodies_of(&ledger, ModelOperationRoot::Turn(turn), &command)?;
    check(
        "completed_terminal",
        include_str!("row_pins/completed_terminal.jsonl"),
        [terminal, usage],
    )
}

/// A round abandoned with its outcome unobserved and folded, and a round
/// left unresolved with its relay journal reported unclaimed.
#[test]
fn the_unresolved_attempt_row_bytes_are_frozen() -> TestResult {
    let root = ModelOperationRoot::Turn(id::<TurnId>(0x0991)?);
    let abandoned = ledger_fixtures::unresolved(&ledger_fixtures::dispatched(
        &ledger_fixtures::prepared_attempt(2, root, id(0x0992)?)?,
    )?)?;
    let abandoned = LedgerOperation::new(
        abandoned
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Abandoned))])?,
    );
    let reported =
        ledger_fixtures::dispatched(&ledger_fixtures::prepared_attempt(3, root, id(0x0993)?)?)?;
    let reported = LedgerOperation::new(reported.operation().append([Phase::Attempt(
        AttemptPhase::Unresolved(AttemptUnobserved::Reported(AttemptEvidence::RelayUnclaimed)),
    )])?);
    let ledger =
        RuntimeOperationLedger::new(Vec::new(), vec![abandoned.clone(), reported.clone()])?;
    let mut bodies = Vec::new();
    for attempt in [&abandoned, &reported] {
        bodies.extend(
            attempt_rows_of(&ledger, attempt)?
                .into_iter()
                .filter_map(|row| row.body),
        );
    }
    check(
        "unresolved_attempt",
        include_str!("row_pins/unresolved_attempt.jsonl"),
        bodies,
    )
}

/// An open root's retirement of a folded round and a folded read effect.
/// Its `Retired` attempt and call rows carry no body, so what it stores is
/// the root's `commands` row with the retired counter.
#[test]
fn the_retirement_row_bytes_are_frozen() -> TestResult {
    use crate::manifest::LiveRoot;
    use crate::session::rows::{
        AttemptPhase as AttemptRow, CallPhase as CallRow, RootRow, RowDelta,
    };
    use crate::state_fixture::fixture_with_history_and_ledger;

    let turn = id::<TurnId>(0x09a1)?;
    let attempt = id::<AttemptId>(0x09a2)?;
    let receipt = root_command(1, turn)?.with_op(1)?;
    let command = CommandId::new(receipt.command_id())?;
    let before = RuntimeOperationLedger::new(
        vec![receipt],
        vec![
            ledger_fixtures::dispatched_command(1, turn)?,
            ledger_fixtures::settled_attempt(2, ModelOperationRoot::Turn(turn), attempt, true)?,
            ledger_fixtures::read_effect(3, turn, attempt, id(0x09a3)?, true, true)?,
        ],
    )?;
    let after = before
        .without_operations(&[2, 3].into())?
        .with_retired_attempts(Some((turn, 1)))?;
    let history = plakous_model::CanonicalHistory::default();
    let prior = fixture_with_history_and_ledger(
        history.clone(),
        1,
        true,
        Some(before.clone()),
        Some(super::working_lifecycle(turn, &before)?),
    )?
    .with_open_root(Some(LiveRoot {
        row: RootRow {
            root: ModelOperationRoot::Turn(turn),
            command,
            admitted: crate::feed::FeedSeq::new(2),
        },
        attempts: vec![2],
    }));
    let next = fixture_with_history_and_ledger(
        history,
        2,
        true,
        Some(after.clone()),
        Some(super::working_lifecycle(turn, &after)?),
    )?;
    let rows = super::operation_rows(&prior, &next)?;
    let [
        RowDelta::Command(counted),
        RowDelta::Attempt(retired_attempt),
        RowDelta::Call(retired_call),
    ] = rows.as_slice()
    else {
        return Err("expected the counted command and two retired rows".into());
    };
    assert_eq!(
        (&retired_attempt.phase, &retired_attempt.body),
        (&AttemptRow::Retired, &None)
    );
    assert_eq!(
        (retired_call.op, retired_call.phase, &retired_call.body),
        (3, CallRow::Retired, &None)
    );
    check(
        "retirement",
        include_str!("row_pins/retirement.jsonl"),
        [counted.record.clone()],
    )
}

/// A paid compaction workflow published from its summary, and its
/// summary-bearing attempt folded as applied.
#[test]
fn the_paid_workflow_row_bytes_are_frozen() -> TestResult {
    let paid = retirement_fold_pair(0x0981, true)?;
    let ledger = RuntimeOperationLedger::new(Vec::new(), paid.clone())?;
    let [workflow, attempt] = paid.as_slice() else {
        return Err("a paid workflow and its attempt".into());
    };
    let mut bodies = vec![progress_row_of(workflow)?.record];
    bodies.extend(
        attempt_rows_of(&ledger, attempt)?
            .into_iter()
            .filter_map(|row| row.body),
    );
    check(
        "paid_workflow",
        include_str!("row_pins/paid_workflow.jsonl"),
        bodies,
    )
}

/// An image residency workflow decided and published in one commit.
#[test]
fn the_residency_workflow_row_bytes_are_frozen() -> TestResult {
    use crate::runtime::compaction::DurableCompactionIdentity;
    use crate::runtime::compaction::residency::record::{
        ResidencyEvidence, ResidencyRequest, is_publication,
    };
    use crate::runtime::compaction::residency::{
        ImageSelection, ImageSelectionKind, ImageTotals, POLICY_REVISION, ResidencyPlan,
        ResidencyTrigger,
    };
    use crate::runtime::durable::DurableSessionAddress;
    use plakous_model::{Digest, DigestDomain};

    let digest = |label: &[u8]| Digest::sha256(DigestDomain::Blob, 1, &[label]);
    let checkpoint = id::<CheckpointId>(0x09b3)?;
    let source = DurableSessionAddress::new(id(0x09b1)?, id(0x09b2)?, checkpoint);
    let operation_id = "pin:residency";
    let workflow = DurableCompactionIdentity::new(operation_id, source)?.workflow_id;
    let before = ImageTotals {
        count: 2,
        encoded_bytes: 200,
        unknown_bytes: 0,
    };
    let after = ImageTotals {
        count: 1,
        encoded_bytes: 100,
        unknown_bytes: 0,
    };
    let plan = ResidencyPlan {
        policy_revision: POLICY_REVISION,
        trigger: ResidencyTrigger::ImageBudget,
        max_images: 1,
        max_encoded_bytes: 1_000,
        incoming: ImageTotals::ZERO,
        before,
        after,
        selection: vec![ImageSelection {
            segment: 0,
            item: 0,
            block: 0,
            part: None,
            kind: ImageSelectionKind::UserImage,
            call_id: None,
            raw_bytes: Some(75),
            sha256: Some(plakous_model::hex_lower(&[0x9b; 32])),
            encoded_bytes: Some(100),
        }],
    };
    let evidence = ResidencyEvidence {
        version: 3,
        workflow_id: workflow,
        source_checkpoint: checkpoint,
        operation: digest(b"pin-residency-operation")?,
        selection: plan.identity()?,
        successor_history: digest(b"pin-residency-successor")?,
        notice_segment: digest(b"pin-residency-notice")?,
        replaced_images: 1,
        before,
        after,
        after_measurement: Digest::sha256(
            DigestDomain::TokenMeasurement,
            1,
            &[b"pin-residency-after-measurement"],
        )?,
        after_status: Digest::sha256(
            DigestDomain::ContextAdmission,
            1,
            &[b"pin-residency-after-status"],
        )?,
        after_input_tokens: 10,
    };
    let request = ResidencyRequest {
        version: 3,
        workflow_id: workflow,
        operation_id: operation_id.to_owned(),
        source_session: source.session_id,
        source_branch: source.branch_id,
        source_checkpoint: checkpoint,
        source_history: digest(b"pin-residency-history")?,
        source_projection: digest(b"pin-residency-projection")?,
        source_harness_plan: digest(b"pin-residency-plan")?,
        admission: false,
        plan,
        before_measurement: Digest::sha256(
            DigestDomain::TokenMeasurement,
            1,
            &[b"pin-residency-before-measurement"],
        )?,
        before_status: Digest::sha256(
            DigestDomain::ContextAdmission,
            1,
            &[b"pin-residency-before-status"],
        )?,
        before_input_tokens: 20,
    };
    let residency = LedgerOperation::new(Operation::new(
        8,
        &crate::DurableOperationKind::Compaction {
            workflow_id: workflow,
        },
        Request::Workflow(CompactionRequest::Residency(Box::new(request))),
        vec![Phase::Workflow(WorkflowPhase::Closed(
            CompactionClose::Published(Publication::Residency(Box::new(evidence))),
        ))],
    )?);
    assert!(is_publication(&residency, workflow));
    check(
        "residency_workflow",
        include_str!("row_pins/residency_workflow.jsonl"),
        [progress_row_of(&residency)?.record],
    )
}
