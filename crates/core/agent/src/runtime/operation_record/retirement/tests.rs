use super::*;
use crate::runtime::ledger_fixtures;
use crate::runtime::operation_record::typed::{
    self, AttemptEvidence, AttemptFold, AttemptPhase, CallPhase, CallReport, CommandPhase,
    CommandReport, Fold, NotApplied, Operation, Phase, Request,
};
use crate::runtime::operation_record::{
    ProviderAttemptResult, ProviderOutcome, RoundDecision, TurnBudgets,
};
use crate::runtime::terminal::DurableAgentError;
use plakous_model::{
    AttemptId, CallId, CheckpointId, Digest, DigestDomain, FinishDetails, FinishReason,
    ModelResponse, Usage,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[path = "precas_tests.rs"]
mod precas;

fn checkpoint(value: u64) -> TestResult<CheckpointId> {
    Ok(CheckpointId::try_from(uuid::Uuid::from_u128(
        u128::from(value) + 0x10000,
    ))?)
}

pub(in crate::runtime) fn retirement_fixture(
    leaves: u64,
    decision: RoundDecision,
) -> TestResult<(RuntimeOperationLedger, TurnId)> {
    let turn = TurnId::try_from(uuid::Uuid::from_u128(0x99))?;
    let command = super::super::tests::root_command(1, turn)?.with_op(1)?;
    let mut records = vec![ledger_fixtures::dispatched_command(1, turn)?];
    for id in 2..=leaves + 1 {
        records.push(leaf(id, turn, true)?);
    }
    records.push(retirement_round(leaves + 2, turn, decision)?);
    Ok((RuntimeOperationLedger::new(vec![command], records)?, turn))
}

fn leaf(id: u64, turn: TurnId, finalized: bool) -> TestResult<LedgerOperation> {
    ledger_fixtures::read_effect(
        id,
        turn,
        AttemptId::try_from(uuid::Uuid::from_u128(0x100))?,
        CallId::try_from(uuid::Uuid::from_u128(u128::from(id) + 0x10000))?,
        true,
        finalized,
    )
}

/// A command operation closed with `report` in the commit that decided it.
fn closed_command(
    id: u64,
    turn: Option<TurnId>,
    report: CommandReport,
) -> TestResult<LedgerOperation> {
    Ok(LedgerOperation::new(Operation::new(
        id,
        &DurableOperationKind::Command { turn_id: turn },
        Request::Command,
        vec![Phase::Command(CommandPhase::Closed(report))],
    )?))
}

/// A process session of `turn` whose join settled, folded when `folded`.
fn process(id: u64, turn: TurnId, folded: bool) -> TestResult<LedgerOperation> {
    let mut identity = [0; crate::manifest::PROCESS_SESSION_ID_BYTES];
    identity[..8].copy_from_slice(&id.to_be_bytes());
    let prepared = ledger_fixtures::prepared_process(
        id,
        turn,
        crate::manifest::ProcessSessionId::new(identity)?,
        crate::manifest::ProcessSessionOwnerGeneration::new(1)?,
    )?;
    let mut phases = vec![
        Phase::Dispatched,
        Phase::Call(CallPhase::settled(
            CallReport::ProcessJoined {
                turn,
                session: identity,
                generation: 1,
            },
            false,
        )),
    ];
    if folded {
        phases.push(Phase::Call(CallPhase::Folded(Fold::Kept)));
    }
    Ok(LedgerOperation::new(prepared.operation().append(phases)?))
}

/// A folded round of `turn` that recorded `outcome`.
fn round_with(id: u64, turn: TurnId, outcome: ProviderOutcome) -> TestResult<LedgerOperation> {
    let attempt = AttemptId::try_from(uuid::Uuid::from_u128(u128::from(id) + 0x20000))?;
    let prepared = ledger_fixtures::prepared_attempt(id, ModelOperationRoot::Turn(turn), attempt)?;
    Ok(LedgerOperation::new(prepared.operation().append([
        Phase::Dispatched,
        Phase::Attempt(AttemptPhase::Settled {
            not_dispatched: false,
            evidence: AttemptEvidence::Round(Box::new(outcome)),
        }),
        Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept)),
    ])?))
}

pub(in crate::runtime) fn retirement_round(
    id: u64,
    turn: TurnId,
    decision: RoundDecision,
) -> TestResult<LedgerOperation> {
    let plan = Digest::sha256(DigestDomain::RequestPlan, 1, &[b"retirement fixture"])?;
    let result = if matches!(
        decision,
        RoundDecision::RetryOutputLimit | RoundDecision::OverflowFold
    ) {
        ProviderAttemptResult::Failure(DurableAgentError::from_error(&AgentError::new(
            AgentErrorKind::Model,
            "refused round",
        ))?)
    } else {
        ProviderAttemptResult::Response(ModelResponse::new(
            Vec::new(),
            FinishDetails::new(FinishReason::Stop, None),
            Some(Usage::new(5, 1, 0, 0, 0)),
            None,
            plan,
        ))
    };
    round_with(
        id,
        turn,
        ProviderOutcome {
            result,
            usage: Some(Usage::new(5, 1, 0, 0, 0)),
            decision,
            budgets: TurnBudgets::default(),
            steering: Vec::new(),
        },
    )
}

#[test]
fn retirement_is_p_anchored_counts_dispatches_and_preserves_completed_raw_bytes() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| {
            if record.operation_id() == 2 {
                leaf(2, turn, false)
            } else {
                Ok(record.clone())
            }
        })
        .collect::<TestResult<Vec<_>>>()?;
    let ledger =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    let ledger = ledger
        .append_operation(leaf(103, turn, true)?)?
        .append_operation(leaf(104, turn, false)?)?;
    let retained = retire_at(&ledger, turn, &BTreeSet::new(), 16)?;
    assert!(retained.operation_count() <= 12);
    assert_eq!(retained.operation(1), ledger.operation(1));
    for id in [2, 102, 103, 104] {
        assert_eq!(retained.operation(id), ledger.operation(id));
    }
    assert_eq!(
        retained.retired_attempts(turn),
        u64::try_from(ledger.operation_count() - retained.operation_count())?
    );
    assert!(retained.retired_attempts(turn) > 0);
    validate_live_retirement(&ledger, &retained, turn)?;
    for count in [
        0,
        retained.retired_attempts(turn) - 1,
        retained.retired_attempts(turn) + 1,
    ] {
        let changed = retained
            .clone()
            .with_retired_attempts((count != 0).then_some((turn, count)))?;
        assert!(validate_live_retirement(&ledger, &changed, turn).is_err());
    }
    Ok(())
}

#[test]
fn retirement_needs_p_obeys_hysteresis_and_overflow_is_atomic() -> TestResult {
    let (ledger, turn) = retirement_fixture(10, RoundDecision::Continue)?;
    assert_eq!(retire_at(&ledger, turn, &BTreeSet::new(), 16)?, ledger);
    let no_provider = RuntimeOperationLedger::new(
        ledger.commands().into_iter().cloned().collect(),
        ledger
            .operations()
            .into_iter()
            .filter(|record| record.operation_id() != 12)
            .cloned()
            .collect(),
    )?;
    assert_eq!(
        retire_at(&no_provider, turn, &BTreeSet::new(), 8)?,
        no_provider
    );
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let overflow = ledger.with_retired_attempts(Some((turn, u64::MAX)))?;
    assert!(retire_at(&overflow, turn, &BTreeSet::new(), 16).is_err());
    assert_eq!(overflow.retired_attempts(turn), u64::MAX);
    assert_eq!(overflow.operation_count(), 102);
    Ok(())
}

#[test]
fn retirement_emergency_reclaims_one_record_without_waiting_for_a_full_sweep() -> TestResult {
    for (leaves, expected_removed) in [(21, 0), (22, 1)] {
        let (ledger, turn) = retirement_fixture(leaves, RoundDecision::Continue)?;
        let records = ledger
            .operations()
            .into_iter()
            .map(|record| {
                if matches!(record.kind(), DurableOperationKind::Effect { .. }) {
                    leaf(record.operation_id(), turn, record.operation_id() == 2)
                } else {
                    Ok(record.clone())
                }
            })
            .collect::<TestResult<Vec<_>>>()?;
        let source =
            RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
        let retained = retire_at(&source, turn, &BTreeSet::new(), 16)?;
        assert_eq!(
            source.operation_count() - retained.operation_count(),
            expected_removed
        );
        assert_eq!(
            retained.retired_attempts(turn),
            u64::try_from(expected_removed)?
        );
        for id in 3..=leaves + 1 {
            assert_eq!(retained.operation(id), source.operation(id));
        }
    }
    Ok(())
}

#[test]
fn staged_finalizations_contribute_once_and_proof_is_not_persisted() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let mut records = ledger.operations().into_iter().cloned().collect::<Vec<_>>();
    records[1] = leaf(2, turn, false)?;
    let prior =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    let staged = prior.advance(2, [Phase::Call(CallPhase::Folded(Fold::Kept))])?;
    let retained = retire_at(&staged, turn, &BTreeSet::new(), 16)?;
    assert!(retained.operation(2).is_none());
    assert_eq!(
        retained
            .retirement_source()
            .and_then(|source| source.operation(2))
            .map(LedgerOperation::is_folded),
        Some(true)
    );
    assert_eq!(
        retained.retired_attempts(turn),
        u64::try_from(staged.operation_count() - retained.operation_count())?
    );
    assert!(
        retained
            .without_retirement_source()
            .retirement_source()
            .is_none()
    );
    Ok(())
}

#[test]
fn retirement_bounds_1024_rounds_with_a_successful_fold_every_round() -> TestResult {
    use crate::runtime::compaction::instruction::{CompactionInstruction, retirement_fold_pair};
    let (ledger, turn) = retirement_fixture(0, RoundDecision::Continue)?;
    let mut ledger = RuntimeOperationLedger::new(
        ledger.commands().into_iter().cloned().collect(),
        vec![ledger.operation(1).ok_or("root")?.clone()],
    )?;
    let mut next = 2;
    for round in 0..1_024 {
        for _ in 0..2 {
            ledger = ledger.append_operation(leaf(next, turn, true)?)?;
            next += 1;
        }
        ledger = ledger.append_operation(retirement_round(next, turn, RoundDecision::Continue)?)?;
        next += 1;
        for record in retirement_fold_pair(next, true)? {
            ledger = ledger.append_operation(record)?;
        }
        next += 2;
        let before = CompactionInstruction::for_ledger(&ledger);
        ledger =
            retire_at(&ledger, turn, &BTreeSet::new(), HIGH_WATER)?.without_retirement_source();
        assert_eq!(
            matches!(before, CompactionInstruction::Tight),
            matches!(
                CompactionInstruction::for_ledger(&ledger),
                CompactionInstruction::Tight
            )
        );
        assert!(
            ledger.operation_count() < HIGH_WATER + 5,
            "round {round}: {}",
            ledger.operation_count()
        );
        assert_eq!(ledger.operations().iter().filter(|record| matches!(record.kind(), DurableOperationKind::Provider { root: ModelOperationRoot::Turn(root), .. } if *root == turn)).count(), round + 1);
    }
    assert!(ledger.retired_attempts(turn) > 0);
    assert_eq!(
        ledger.retired_attempts(turn)
            + u64::try_from(
                ledger
                    .operations()
                    .iter()
                    .filter(|record| matches!(record.kind(), DurableOperationKind::Effect { .. }))
                    .count()
            )?,
        2_048
    );
    // The wrap-up and two refunded requests do not spend another model round.
    for decision in [
        RoundDecision::RetryOutputLimit,
        RoundDecision::OverflowFold,
        RoundDecision::Continue,
    ] {
        ledger = ledger.append_operation(retirement_round(next, turn, decision)?)?;
        next += 1;
    }
    ledger = retire_at(&ledger, turn, &BTreeSet::new(), HIGH_WATER)?;
    assert!(ledger.operation_count() < HIGH_WATER + 8);
    // The irreducible provider/root/fold anchor envelope, excluding closed debt.
    let rounds = ledger
        .operations()
        .iter()
        .filter(|record| {
            matches!(
                record.kind(),
                DurableOperationKind::Provider {
                    root: ModelOperationRoot::Turn(_),
                    ..
                }
            )
        })
        .count();
    assert_eq!(rounds, 1_027);
    assert!(rounds + 1 + 2 <= 1_297);
    Ok(())
}

#[test]
fn retirement_keeps_n_spanning_process_sessions_even_above_the_target() -> TestResult {
    let (ledger, turn) = retirement_fixture(128, RoundDecision::Continue)?;
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| {
            if !matches!(record.kind(), DurableOperationKind::Effect { .. }) {
                return Ok(record.clone());
            }
            process(record.operation_id(), turn, true)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let source =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    let retained = retire_at(&source, turn, &BTreeSet::new(), 16)?;
    assert_eq!(retained, source);
    assert_eq!(
        retained
            .operations()
            .iter()
            .filter(|record| matches!(record.kind(), DurableOperationKind::ProcessSession { .. }))
            .count(),
        128
    );
    assert_eq!(retained.retired_attempts(turn), 0);
    Ok(())
}

/// A pinned decision whose continuation names an operation the ledger no
/// longer holds is refused, not silently retired around.
#[tokio::test]
async fn retirement_does_not_hide_an_obsolete_malformed_continuation() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let mut continuation = crate::runtime::durable::tests::decision_turn_records()
        .await?
        .iter()
        .find_map(|record| record.decision_continuation().cloned())
        .ok_or("a decision continuation")?;
    let crate::runtime::continuation::RuntimeContinuation::AwaitEffectDecisionV1(frame) =
        &mut continuation;
    frame.provider_operation = crate::runtime::OperationId(9_999);
    let decision = LedgerOperation::new(Operation::new(
        2,
        &DurableOperationKind::EffectDecision {
            turn_id: turn,
            attempt_id: AttemptId::try_from(uuid::Uuid::from_u128(0x111))?,
            call_id: CallId::try_from(uuid::Uuid::from_u128(0x112))?,
        },
        Request::Call(typed::CallRequest::Decision(Box::new(continuation))),
        vec![
            Phase::Call(CallPhase::Prepared),
            Phase::Call(CallPhase::settled(CallReport::NotStarted, true)),
            Phase::Call(CallPhase::Folded(Fold::Kept)),
        ],
    )?);
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| {
            if record.operation_id() == 2 {
                decision.clone()
            } else {
                record.clone()
            }
        })
        .collect::<Vec<_>>();
    let ledger =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    assert!(retire_at(&ledger, turn, &BTreeSet::new(), 16).is_err());
    assert_eq!(ledger.operation_count(), 102);
    Ok(())
}

#[test]
fn retirement_pins_prior_response_failure_fence_and_every_live_round() -> TestResult {
    use plakous_model::{Actor, ContentBlock, ConversationItem, EntryId, Provenance, TextBlock};
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let foreign = TurnId::try_from(uuid::Uuid::from_u128(0x888))?;
    let response = ModelResponse::new(
        vec![ConversationItem::new(
            EntryId::try_from(uuid::Uuid::from_u128(0x889))?,
            Actor::Assistant,
            vec![ContentBlock::Text(TextBlock::new(
                "previous response",
                None,
            )?)],
            Provenance::ModelOutput,
        )?],
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"previous"])?,
    );
    let evidence = ProviderOutcome {
        result: ProviderAttemptResult::Response(response),
        usage: None,
        decision: RoundDecision::Continue,
        budgets: TurnBudgets::default(),
        steering: Vec::new(),
    };
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| match record.operation_id() {
            2 => round_with(2, foreign, evidence.clone()),
            3 => retirement_round(3, turn, RoundDecision::Continue),
            4 => retirement_round(4, foreign, RoundDecision::RetryOutputLimit),
            102 => {
                let Operation::Attempt(mut attempt) = record.operation().clone() else {
                    return Err("round 102".into());
                };
                attempt.phases.truncate(2);
                Ok(LedgerOperation::new(Operation::Attempt(attempt)))
            }
            _ => Ok(record.clone()),
        })
        .collect::<TestResult<Vec<_>>>()?;
    let source =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    let retained = retire_at(&source, turn, &BTreeSet::new(), 16)?;
    assert!(retained.operation_count() < source.operation_count());
    for id in [1, 2, 3, 4, 102] {
        assert_eq!(retained.operation(id), source.operation(id), "anchor {id}");
    }
    Ok(())
}

#[test]
fn retirement_pins_three_failed_pairs_latest_success_and_distinct_harness_pair() -> TestResult {
    use crate::runtime::compaction::instruction::retirement_fold_pair;
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let mut records = ledger
        .operations()
        .into_iter()
        .filter(|record| !(2..=13).contains(&record.operation_id()))
        .cloned()
        .collect::<Vec<_>>();
    for (id, successful) in [(2, true), (6, true), (8, false), (10, false), (12, false)] {
        for record in retirement_fold_pair(id, successful)? {
            let mut operation = record.operation().clone();
            if id == 6
                && let Operation::Workflow(workflow) = &mut operation
            {
                let typed::CompactionRequest::Paid(request) = &mut workflow.request else {
                    return Err("paid request".into());
                };
                request.version = 3;
            }
            records.push(LedgerOperation::new(operation));
        }
    }
    records.sort_by_key(LedgerOperation::operation_id);
    let source =
        RuntimeOperationLedger::new(ledger.commands().into_iter().cloned().collect(), records)?;
    let retained = retire_at(&source, turn, &BTreeSet::new(), 16)?;
    assert!(retained.operation_count() < source.operation_count());
    for id in [2, 3, 6, 7, 8, 9, 10, 11, 12, 13] {
        assert_eq!(
            retained.operation(id),
            source.operation(id),
            "fold anchor {id}"
        );
    }
    Ok(())
}

#[test]
fn retirement_keeps_receipt_controls_and_owned_roots_outside_the_window() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let owned = TurnId::try_from(uuid::Uuid::from_u128(0x900))?;
    let receipt = super::super::tests::root_command(2, owned)?.with_op(2)?;
    let mut commands = vec![ledger.commands()[0].clone(), receipt.clone()];
    for sequence in 3..=260 {
        commands.push(super::super::tests::rejected_command(sequence)?);
    }
    let latest = TurnId::try_from(uuid::Uuid::from_u128(0x905))?;
    commands[3] = super::super::tests::root_command(4, latest)?.with_op(4)?;
    commands[2] = steering_receipt(3, turn)?.with_op(3)?;
    commands[259] = steering_receipt(260, turn)?.with_op(20)?;
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| {
            let (kind, command) = match record.operation_id() {
                2 => (
                    DurableOperationKind::Command {
                        turn_id: Some(owned),
                    },
                    &receipt,
                ),
                4 => (
                    DurableOperationKind::Command {
                        turn_id: Some(latest),
                    },
                    &commands[3],
                ),
                20 => (
                    DurableOperationKind::Command {
                        turn_id: Some(turn),
                    },
                    &commands[259],
                ),
                3 => (
                    DurableOperationKind::Command {
                        turn_id: Some(turn),
                    },
                    &commands[2],
                ),
                _ => return Ok(record.clone()),
            };
            let DurableOperationKind::Command { turn_id } = kind else {
                return Err("command kind".into());
            };
            let report = if is_accepted_root(command) {
                CommandReport::NotApplied(NotApplied::ClosedByTerminal)
            } else {
                CommandReport::SteeringApplied
            };
            closed_command(record.operation_id(), turn_id, report)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let source = RuntimeOperationLedger::new(commands, records)?;
    let retained = retire_at(&source, turn, &BTreeSet::from([turn, owned]), 16)?;
    for id in [1, 2, 4, 20] {
        assert_eq!(
            retained.operation(id),
            source.operation(id),
            "owned/receipt anchor {id}"
        );
    }
    assert!(
        retained.operation(3).is_none(),
        "expired control is independent closed debt"
    );
    assert!(
        retained
            .commands()
            .iter()
            .any(|command| command.turn_id() == Some(owned))
    );
    assert_eq!(retained.command_count(), COMMAND_RETENTION_WINDOW + 3);
    assert!(retained.retirement_preserves_owned_roots());
    let lost_owner = retained.retained(
        RetentionAnchor::ExistingHighest,
        |_| true,
        |record| record.operation_id() != 2,
    )?;
    assert!(!lost_owner.retirement_preserves_owned_roots());
    assert_owned_publication_refusal(source, lost_owner, turn)
}

fn assert_owned_publication_refusal(
    source: RuntimeOperationLedger,
    lost_owner: RuntimeOperationLedger,
    turn: TurnId,
) -> TestResult {
    let lifecycle = crate::runtime::operation_record::working_lifecycle(turn, &source)?;
    let prior = crate::state_fixture::fixture_with_history_and_ledger(
        plakous_model::CanonicalHistory::default(),
        3,
        true,
        Some(source),
        Some(lifecycle),
    )?;
    let candidate = super::super::tests::candidate(&prior, lost_owner, checkpoint(0x901)?);
    assert_eq!(
        candidate.err().ok_or("lost owner published")?.message(),
        "retirement source disagrees with its parent"
    );
    Ok(())
}

fn steering_receipt(sequence: u64, turn_id: TurnId) -> TestResult<crate::DurableCommandRecord> {
    let command = crate::TurnCommand::Steer {
        command_id: crate::CommandId::new(format!("steering:{sequence}"))?,
        turn_id,
        input: format!("note:{sequence}").into(),
    };
    crate::runtime::control::command_receipt(
        &command,
        sequence,
        Some(turn_id),
        crate::runtime::DurableActorCommandEffect::SteerQueued { position: 1 },
        None,
    )
}

#[test]
fn retirement_keeps_steering_references_and_their_receipts_beyond_the_window() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let control = steering_receipt(2, turn)?.with_op(2)?;
    let mut commands = vec![ledger.commands()[0].clone(), control.clone()];
    for sequence in 3..=260 {
        commands.push(super::super::tests::rejected_command(sequence)?);
    }
    let records = ledger
        .operations()
        .into_iter()
        .map(|record| {
            if record.operation_id() == 2 {
                return closed_command(2, Some(turn), CommandReport::SteeringApplied);
            }
            if record.operation_id() != 102 {
                return Ok(record.clone());
            }
            let mut outcome = crate::runtime::operation_record::provider_outcome(record)
                .ok_or("round outcome")?;
            outcome.steering.push(crate::runtime::OperationId(2));
            round_with(102, turn, outcome)
        })
        .collect::<TestResult<Vec<_>>>()?;
    let source = RuntimeOperationLedger::new(commands, records)?;
    let retained = retire_at(&source, turn, &BTreeSet::from([turn]), 16)?;
    assert!(retained.retired_attempts(turn) > 0);
    assert_eq!(retained.operation(2), source.operation(2));
    assert!(retained.commands().contains(&&control));
    assert_eq!(retained.command_count(), COMMAND_RETENTION_WINDOW + 2);
    Ok(())
}

#[test]
fn a_nested_process_join_is_not_a_retirement_boundary() -> TestResult {
    let (ledger, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let process = process(103, turn, false)?;
    let prior = ledger.append_operation(process)?;
    let joined = prior.advance(103, [Phase::Call(CallPhase::Folded(Fold::Kept))])?;
    assert!(!has_retirement_boundary(&prior, &joined));
    let next = joined.append_operation(leaf(104, turn, true)?)?;
    assert!(has_retirement_boundary(&joined, &next));
    assert!(!has_retirement_boundary(&next, &next));
    Ok(())
}

/// N15: a live retirement marks the open root's dropped calls `Retired`;
/// reopen skips them and reads the retired-attempt counter the commit
/// wrote, without counting the markers again.
#[test]
fn an_open_roots_retired_calls_are_skipped_on_reopen_and_not_counted_again() -> TestResult {
    use super::super::tests::{apply_operation_rows, session_rows};
    use super::super::{operation_rows, working_lifecycle};
    use crate::DriverState;
    use crate::feed::FeedSeq;
    use crate::session::rows::{CallPhase as CallRowPhase, RowDelta};
    use crate::state_fixture::fixture_with_history_and_ledger;

    let (live, turn) = retirement_fixture(100, RoundDecision::Continue)?;
    let retired = retire_at(&live, turn, &BTreeSet::new(), 16)?.without_retirement_source();
    let dropped = live
        .operations()
        .into_iter()
        .map(LedgerOperation::operation_id)
        .filter(|op| retired.operation(*op).is_none())
        .collect::<Vec<_>>();
    assert!(!dropped.is_empty() && retired.retired_attempts(turn) > 0);
    let history = plakous_model::CanonicalHistory::default();
    let state = |number: u128, ledger: &RuntimeOperationLedger| {
        fixture_with_history_and_ledger(
            history.clone(),
            number,
            true,
            Some(ledger.clone()),
            Some(working_lifecycle(turn, ledger)?),
        )
    };
    let empty = fixture_with_history_and_ledger(
        history.clone(),
        0,
        false,
        Some(RuntimeOperationLedger::new(vec![], vec![])?),
        None,
    )?;
    let first = state(1, &live)?;
    let mut rows = session_rows(&first, FeedSeq::new(2))?;
    apply_operation_rows(&mut rows, operation_rows(&empty, &first)?, FeedSeq::new(2))?;
    let opened = DriverState::from_rows(&rows)?;
    assert_eq!(opened.ledger().operations(), live.operations());

    let second = state(2, &retired)?;
    let deltas = operation_rows(&opened, &second)?;
    let markers = deltas
        .iter()
        .filter_map(|delta| match delta {
            RowDelta::Call(row) if row.phase == CallRowPhase::Retired => Some(row.op),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        markers, dropped,
        "every dropped call is marked, nothing else"
    );
    rows.session = session_rows(&second, FeedSeq::new(3))?.session;
    apply_operation_rows(&mut rows, deltas, FeedSeq::new(3))?;
    for _ in 0..2 {
        let reopened = DriverState::from_rows(&rows)?;
        for op in &dropped {
            assert!(
                reopened.ledger().operation(*op).is_none(),
                "retired @{op} read as live"
            );
        }
        assert_eq!(reopened.ledger().operations(), retired.operations());
        assert_eq!(
            reopened.ledger().retired_attempts(turn),
            retired.retired_attempts(turn)
        );
    }
    Ok(())
}
