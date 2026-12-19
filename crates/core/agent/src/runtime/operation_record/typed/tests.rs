//! The phase grammar: which phase sequences an operation may hold.

use super::fixtures as fx;
use super::*;
use crate::manifest::{PROCESS_SESSION_ID_BYTES, ProcessSessionId, ProcessSessionOwnerGeneration};
use crate::runtime::operation_record::reader::OperationClass;
use crate::{DurableOperationKind, RuntimeOperationLedger};
use plakous_model::{AttemptId, CallId};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn id<T>(value: u128) -> TestResult<T>
where
    T: TryFrom<Uuid>,
    T::Error: std::error::Error + 'static,
{
    Ok(T::try_from(Uuid::from_u128(value))?)
}

fn failure(message: &str) -> TestResult<DurableAgentError> {
    Ok(DurableAgentError::from_error(&AgentError::new(
        AgentErrorKind::Model,
        message,
    ))?)
}

/// Abandoning an unfinished model request is the only way one closes
/// unproven: the fold follows the recorded unknown outcome, never the
/// dispatch directly.
#[test]
fn an_unknown_outcome_folds_only_after_it_is_recorded() -> TestResult {
    let dispatched = fx::dispatched(&fx::prepared_attempt(
        7,
        ModelOperationRoot::Turn(id(20)?),
        id(21)?,
    )?)?;
    let unknown = dispatched
        .operation()
        .append([Phase::Attempt(AttemptPhase::Unresolved(
            AttemptUnobserved::Abandoned,
        ))])?;
    assert!(
        unknown
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Abandoned))])
            .is_ok(),
        "an abandoned attempt closes after its unknown outcome"
    );
    assert_eq!(
        dispatched
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Abandoned))])
            .err(),
        Some(StateError::InvalidLedger),
        "what is unknown has to be recorded before it is closed"
    );
    Ok(())
}

#[test]
fn operation_updates_preserve_order_and_refuse_rewritten_phases() -> TestResult {
    let prepared = |op: u64| fx::prepared_command(op, Some(id(10_000 + u128::from(op))?));
    let operations = (1..=7).map(prepared).collect::<TestResult<Vec<_>>>()?;
    let base = RuntimeOperationLedger::new(Vec::new(), operations)?;
    let appended = base
        .append_operation(prepared(8)?)?
        .append_operation(prepared(9)?)?;
    let updated = appended.advance(2, [Phase::Dispatched])?;
    assert_eq!(
        appended.operation(2).ok_or("operation")?.class(),
        OperationClass::Prepared
    );
    let updated = updated.advance(8, [Phase::Dispatched])?;

    assert_eq!(updated.next_op(), 10);
    assert_eq!(
        updated
            .operations()
            .into_iter()
            .map(LedgerOperation::operation_id)
            .collect::<Vec<_>>(),
        (1..=9).collect::<Vec<_>>()
    );

    let rewritten = appended
        .operation(2)
        .ok_or("operation")?
        .operation()
        .append([Phase::Command(CommandPhase::Settled {
            not_dispatched: true,
            report: CommandReport::NotApplied(NotApplied::TurnEnded),
        })])?;
    assert_eq!(
        updated.replace_operation(LedgerOperation::new(rewritten)),
        Err(StateError::InvalidLedger)
    );
    let unresolved = |ledger: &RuntimeOperationLedger| {
        ledger
            .operations()
            .into_iter()
            .filter(|operation| !operation.is_folded())
            .count()
    };
    assert_eq!(unresolved(&updated), 9);
    let updated = updated.advance(
        2,
        [Phase::Command(CommandPhase::Settled {
            not_dispatched: false,
            report: CommandReport::SteeringApplied,
        })],
    )?;
    let updated = updated.advance(
        2,
        [Phase::Command(CommandPhase::Closed(
            CommandReport::SteeringApplied,
        ))],
    )?;
    assert_eq!(unresolved(&updated), 8);
    Ok(())
}

#[test]
fn process_session_identity_kind_and_closed_lifetime_round_trip() -> TestResult {
    assert_eq!(
        ProcessSessionId::new([0; PROCESS_SESSION_ID_BYTES]),
        Err(StateError::InvalidLedger)
    );
    assert_eq!(
        ProcessSessionOwnerGeneration::new(0),
        Err(StateError::InvalidLedger)
    );
    let turn_id = id(89_001)?;
    let session_id = ProcessSessionId::new([0x89; PROCESS_SESSION_ID_BYTES])?;
    let owner_generation = ProcessSessionOwnerGeneration::new(7)?;
    let joined = CallPhase::settled(
        CallReport::ProcessJoined {
            turn: turn_id,
            session: [0x89; PROCESS_SESSION_ID_BYTES],
            generation: 7,
        },
        false,
    );
    let prepared = fx::prepared_process(89, turn_id, session_id, owner_generation)?;
    let record = prepared.operation().append([
        Phase::Dispatched,
        Phase::Call(joined.clone()),
        Phase::Call(CallPhase::Folded(Fold::Kept)),
    ])?;
    let encoded = serde_json::to_vec(&record)?;
    let decoded: Operation = serde_json::from_slice(&encoded)?;
    decoded.check()?;
    assert_eq!(serde_json::to_vec(&decoded)?, encoded);

    let other = fx::prepared_process(90, turn_id, session_id, owner_generation)?;
    for phase in [
        joined,
        fx::claimed()?,
        CallPhase::Unresolved(CallUnobserved::Reported {
            result_entry: id(89_011)?,
            result: Err(failure("unobserved")?),
        }),
    ] {
        assert_eq!(
            other.operation().append([Phase::Call(phase)]).err(),
            Some(StateError::InvalidLedger)
        );
    }

    let duplicate = fx::prepared_process(
        90,
        turn_id,
        session_id,
        ProcessSessionOwnerGeneration::new(8)?,
    )?;
    let ledger = RuntimeOperationLedger::new(Vec::new(), vec![LedgerOperation::new(record)])?;
    assert_eq!(
        ledger.append_operation(duplicate),
        Err(StateError::InvalidLedger)
    );
    Ok(())
}

#[test]
fn only_commands_may_be_recorded_closed_in_one_phase() -> TestResult {
    let report = CommandReport::Control(DurableActorCommandEffect::CancelRequested);
    let closed = |turn: TurnId| {
        Operation::new(
            90,
            &DurableOperationKind::Command {
                turn_id: Some(turn),
            },
            Request::Command,
            vec![Phase::Command(CommandPhase::Closed(report.clone()))],
        )
    };
    assert_eq!(closed(id(90)?)?.class(), OperationClass::Folded);
    let command = fx::prepared_command(91, Some(id(91)?))?
        .operation()
        .append([Phase::Command(CommandPhase::Closed(report.clone()))])?;
    assert_eq!(command.class(), OperationClass::Folded);
    let root = ModelOperationRoot::Turn(id(92)?);
    let attempt: AttemptId = id(93)?;
    assert_eq!(
        Operation::new(
            92,
            &DurableOperationKind::Provider {
                root,
                attempt_id: attempt,
            },
            Request::Attempt(AttemptRequest::Projection(Box::new(fx::round_projection(
                root, attempt,
            )?))),
            vec![Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept))],
        )
        .err(),
        Some(StateError::InvalidLedger)
    );
    let call: CallId = id(95)?;
    let effect = fx::read_effect(93, id(93)?, id(94)?, call, false, false)?;
    assert_eq!(
        effect
            .operation()
            .append([Phase::Call(CallPhase::Folded(Fold::Kept))])
            .err(),
        Some(StateError::InvalidLedger)
    );
    Ok(())
}

#[test]
fn a_provider_outcome_unknown_may_later_be_proven_not_dispatched() -> TestResult {
    let root = ModelOperationRoot::Turn(id(96_001)?);
    let attempt = fx::dispatched(&fx::prepared_attempt(96, root, id(96_002)?)?)?;
    let unknown = attempt
        .operation()
        .append([Phase::Attempt(AttemptPhase::Unresolved(
            AttemptUnobserved::Abandoned,
        ))])?;
    assert!(
        unknown
            .append([Phase::Attempt(AttemptPhase::Settled {
                not_dispatched: true,
                evidence: AttemptEvidence::RelayUnclaimed,
            })])
            .is_ok()
    );
    Ok(())
}

#[tokio::test]
async fn effect_decision_pause_is_exact_pre_dispatch_and_closed() -> TestResult {
    let records = crate::runtime::durable::tests::decision_turn_records().await?;
    let record = records
        .iter()
        .find(|record| record.class() == OperationClass::DecisionRequired)
        .ok_or("a pending effect decision")?;
    assert!(matches!(
        record.operation().as_call().map(|call| &call.request),
        Some(CallRequest::Decision(_))
    ));
    assert_eq!(
        record.phase_kinds(),
        [PhaseKind::Prepared, PhaseKind::DecisionRequired]
    );
    let effect = fx::read_effect(2, id(70_001)?, id(70_002)?, id(70_003)?, false, false)?;
    assert_eq!(
        effect
            .operation()
            .append([Phase::Call(CallPhase::DecisionRequired)])
            .err(),
        Some(StateError::InvalidLedger)
    );
    assert_eq!(
        record.operation().append([Phase::Dispatched]).err(),
        Some(StateError::InvalidLedger)
    );
    let completed = record.operation().append([Phase::Call(CallPhase::settled(
        CallReport::NotStarted,
        true,
    ))])?;
    assert_eq!(
        completed.phase_kinds().last(),
        Some(&PhaseKind::Settled {
            not_dispatched: true
        })
    );
    Ok(())
}

/// A decision call is never dispatched, before or after it asks: the effect
/// it decides is dispatched by its own operation. A stored decision row that
/// says otherwise does not decode.
#[tokio::test]
async fn a_decision_call_is_never_dispatched() -> TestResult {
    let records = crate::runtime::durable::tests::decision_turn_records().await?;
    let record = records
        .iter()
        .find(|record| record.class() == OperationClass::DecisionRequired)
        .ok_or("a pending effect decision")?;
    let mut prepared = record
        .operation()
        .as_call()
        .ok_or("a decision call")?
        .clone();
    prepared.phases.truncate(1);
    let prepared = Operation::Call(prepared);
    prepared.check()?;
    assert_eq!(
        prepared.append([Phase::Dispatched]).err(),
        Some(StateError::InvalidLedger)
    );
    let mut dispatched = record
        .operation()
        .as_call()
        .ok_or("a decision call")?
        .clone();
    dispatched.phases = vec![CallPhase::Prepared, CallPhase::Dispatched];
    let rows = crate::runtime::operation_record::call_rows_at(
        &LedgerOperation::new(Operation::Call(dispatched)),
        &[1, 2],
    )?;
    assert_eq!(rows.len(), 2);
    let refused = RuntimeOperationLedger::call_from_rows(&rows)
        .err()
        .ok_or("a dispatched decision row decoded")?;
    assert_eq!(
        refused.store_error(),
        Some(crate::SessionStoreError::corrupt())
    );
    Ok(())
}

/// A claim binds the intent bytes its effect prepared: the digest of any
/// other bytes is refused, and only a mutating effect is claimed.
#[test]
fn a_claim_binds_the_prepared_intent() -> TestResult {
    let (turn, attempt) = (id(71_001)?, id(71_002)?);
    let effect = fx::mutating_effect(3, turn, attempt, fx::tool_call(id(71_003)?, "write", "{}")?)?;
    assert!(
        effect
            .operation()
            .append([Phase::Call(fx::claimed()?)])
            .is_ok()
    );
    let other = CallPhase::Claimed {
        digest: claim_digest(b"another intent")?,
    };
    assert_eq!(
        effect.operation().append([Phase::Call(other)]).err(),
        Some(StateError::InvalidLedger)
    );
    let read = fx::read_effect(4, turn, attempt, id(71_004)?, false, false)?;
    assert_eq!(
        read.operation().append([Phase::Call(fx::claimed()?)]).err(),
        Some(StateError::InvalidLedger)
    );
    Ok(())
}

/// A call request is held to the operation request bound, as its
/// component was before the typed rows: an encoding of exactly 64 MiB is
/// accepted and one byte more is refused.
#[test]
fn a_call_request_is_accepted_up_to_the_operation_request_bound() -> TestResult {
    use crate::runtime::driver::DurableEffectIntentEnvelope;

    const BOUND: usize = crate::manifest::MAX_RUNTIME_OPERATION_COMPONENT_BYTES;
    // Raw arguments that are not JSON encode one byte per character, and
    // three intent bytes encode as four base64 characters.
    let request = |intent: usize, arguments: usize| -> TestResult<CallRequest> {
        let call = fx::tool_call(id(72_001)?, "probe", &"a".repeat(arguments))?;
        Ok(CallRequest::Mutating(Box::new(
            DurableEffectIntentEnvelope::fixture_with_intent(call, vec![0; intent])?,
        )))
    };
    let empty = serde_json::to_vec(&request(0, 1)?)?.len();
    let quads = (BOUND - empty) / 4;
    let arguments = 1 + (BOUND - empty) % 4;
    let at_bound = request(quads * 3, arguments)?;
    assert_eq!(serde_json::to_vec(&at_bound)?.len(), BOUND);
    assert!(at_bound.bounded().is_ok());
    let over = request(quads * 3, arguments + 1)?;
    let refused = over
        .bounded()
        .err()
        .ok_or("a request over the bound was accepted")?;
    assert_eq!(refused.kind(), AgentErrorKind::Internal);
    assert!(
        refused.message().contains("byte bound"),
        "{}",
        refused.message()
    );
    Ok(())
}

/// A provider server pause stored by an earlier build no longer decodes: its
/// operation kind and its restorable state are both gone.
#[test]
fn a_stored_server_pause_does_not_decode() -> TestResult {
    let turn = serde_json::to_value(id::<TurnId>(0x611)?)?;
    let attempt = serde_json::to_value(id::<AttemptId>(0x612)?)?;
    let kind = serde_json::json!({
        "ServerPauseContinuation": { "turn_id": turn, "attempt_id": attempt }
    })
    .to_string();
    assert!(serde_json::from_str::<DurableOperationKind>(&kind).is_err());
    assert!(serde_json::from_str::<CallPhase>(r#"{"ContinuationRequired":null}"#).is_err());
    assert!(serde_json::from_str::<CallPhase>(r#""ContinuationRequired""#).is_err());
    // A pause this build keeps still decodes.
    let decision = serde_json::to_string(&CallPhase::DecisionRequired)?;
    assert!(serde_json::from_str::<CallPhase>(&decision).is_ok());
    Ok(())
}

/// A completed round and the fold that keeps it both read the round's
/// outcome record.
#[test]
fn completed_and_its_finalization_require_the_outcome_record() -> TestResult {
    use crate::runtime::operation_record::provider_outcome::provider_outcome;
    use plakous_model::{DigestDomain, FinishDetails, FinishReason};

    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"completed-outcome"])?,
    );
    let outcome = ProviderOutcome {
        result: crate::runtime::operation_record::provider_outcome::ProviderAttemptResult::Response(
            response,
        ),
        usage: None,
        decision: super::super::RoundDecision::Terminal,
        budgets: TurnBudgets::default(),
        steering: Vec::new(),
    };
    let completed = fx::prepared_attempt(7, ModelOperationRoot::Turn(id(73_001)?), id(73_002)?)?
        .operation()
        .append([
            Phase::Dispatched,
            Phase::Attempt(AttemptPhase::Settled {
                not_dispatched: false,
                evidence: AttemptEvidence::Round(Box::new(outcome.clone())),
            }),
        ])?;
    let kept = completed.append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept))])?;
    for operation in [completed, kept] {
        let record = LedgerOperation::new(operation);
        assert_eq!(provider_outcome(&record), Some(outcome.clone()));
        assert_eq!(
            record.operation().as_attempt().and_then(AttemptOp::outcome),
            Some(&outcome)
        );
    }
    Ok(())
}

/// What the crash harness reads through the inspection accessors: each
/// phase's state name, a round's settled decision and response, and a
/// root's completed terminal, which a closed cancellation and an unclosed
/// command are not.
#[test]
fn inspection_names_each_state_and_reads_only_settled_evidence() -> TestResult {
    use crate::runtime::operation_record::provider_outcome::test_support::outcome_record;
    use crate::runtime::terminal::{
        DurableTerminalOutcome, DurableTerminalResultRecord, TERMINAL_RESULT_RECORD_VERSION,
    };
    use plakous_model::{DigestDomain, FinishDetails, FinishReason};

    let turn: TurnId = id(74_001)?;
    let checkpoint_id: crate::CheckpointId = id(74_003)?;
    let response = ModelResponse::new(
        Vec::new(),
        FinishDetails::new(FinishReason::Stop, None),
        None,
        None,
        Digest::sha256(DigestDomain::RequestPlan, 1, &[b"inspection"])?,
    );
    let prepared = fx::prepared_attempt(2, ModelOperationRoot::Turn(turn), id(74_002)?)?;
    let dispatched = fx::dispatched(&prepared)?;
    let unknown = LedgerOperation::new(dispatched.operation().append([Phase::Attempt(
        AttemptPhase::Unresolved(AttemptUnobserved::Abandoned),
    )])?);
    let settled = LedgerOperation::new(dispatched.operation().append([Phase::Attempt(
        AttemptPhase::Settled {
            not_dispatched: false,
            evidence: AttemptEvidence::Round(Box::new(outcome_record(Ok(&response))?)),
        },
    )])?);
    let kept = LedgerOperation::new(
        settled
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept))])?,
    );
    let abandoned = LedgerOperation::new(
        unknown
            .operation()
            .append([Phase::Attempt(AttemptPhase::Folded(AttemptFold::Abandoned))])?,
    );
    for (record, state, decision) in [
        (&prepared, "prepared", None),
        (&dispatched, "dispatched", None),
        (&unknown, "unresolved", None),
        (&settled, "settled", Some("Terminal")),
        (&kept, "folded", Some("Terminal")),
        (&abandoned, "folded", None),
    ] {
        assert_eq!(record.newest_phase_name(), state);
        assert_eq!(record.settled_round_decision(), decision, "{state}");
        assert_eq!(
            record.settled_response().is_some(),
            decision.is_some(),
            "{state}"
        );
    }
    assert_eq!(settled.newest_evidence_decision(), Some(Some("Terminal")));
    assert_eq!(kept.newest_evidence_decision(), None);

    let terminal = |outcome| DurableTerminalResultRecord {
        remedy: None,
        abandonment: None,
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: "root:inspection".to_owned(),
        turn_id: turn,
        operation_id: crate::runtime::OperationId(1),
        checkpoint_id,
        conversation_identity: plakous_model::CanonicalHistory::default().identity(),
        outcome,
        usage: crate::TurnUsage::default(),
    };
    let closed = |record: DurableTerminalResultRecord| -> TestResult<LedgerOperation> {
        Ok(LedgerOperation::new(
            fx::dispatched_command(1, turn)?
                .operation()
                .append([Phase::Command(CommandPhase::Closed(
                    CommandReport::Terminal(Box::new(record)),
                ))])?,
        ))
    };
    let completed = closed(terminal(DurableTerminalOutcome::Completed(
        response.clone(),
    )))?;
    assert_eq!(completed.newest_phase_name(), "folded");
    assert_eq!(
        completed.completed_terminal(),
        Some(("root:inspection", 1, turn, &response))
    );
    let cancelled = closed(terminal(DurableTerminalOutcome::Cancelled(
        DurableAgentError::from_error(&crate::runtime::terminal::cancelled_error())?,
    )))?;
    assert_eq!(cancelled.completed_terminal(), None);
    assert_eq!(fx::dispatched_command(1, turn)?.completed_terminal(), None);
    Ok(())
}
