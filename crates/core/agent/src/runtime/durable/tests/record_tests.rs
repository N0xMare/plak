use super::*;
use crate::runtime::terminal::encode_terminal_result_record;

/// The terminal record a pending one finalizes to.
fn finalized(
    pending: PendingTerminalResultRecord,
    checkpoint_id: CheckpointId,
    conversation_identity: Digest,
) -> TestResult<DurableTerminalResultRecord> {
    let CommandReport::Terminal(record) = finalized_operation_evidence(
        &CommandReport::PendingTerminal(Box::new(pending)),
        checkpoint_id,
        conversation_identity,
    )?
    else {
        return Err("a pending terminal finalizes to a terminal record".into());
    };
    Ok(*record)
}

#[test]
fn command_identity_is_bounded_and_ack_is_stable() -> TestResult {
    let command_id = CommandId::new("queue-item:42")?;
    let turn_id = TurnId::try_from(uuid::Uuid::from_u128(42))?;
    let accepted = CommandAck::accepted(command_id.clone(), 7, Some(turn_id));
    let duplicate = CommandAck::duplicate(command_id.clone(), &accepted);
    assert_eq!(duplicate.command_id(), &command_id);
    assert_eq!(duplicate.sequence(), 7);
    assert_eq!(duplicate.turn_id(), Some(turn_id));
    assert_eq!(duplicate.disposition(), CommandAckDisposition::Duplicate);
    assert!(CommandId::new("contains whitespace").is_err());
    Ok(())
}

#[test]
fn terminal_result_record_is_typed_canonical_and_tamper_closed() -> TestResult {
    let errors = [
        AgentError::from_model(ModelError::new(
            ModelErrorKind::Protocol,
            "sanitized protocol failure",
        )),
        AgentError::from_tool(&ToolRuntimeError::new(
            ToolRuntimeErrorKind::Execution,
            "sanitized tool failure",
        )),
        AgentError::from_store(SessionStoreError::BackendUnavailable),
    ];
    for error in errors {
        let durable = DurableAgentError::from_error(&error)?;
        let bytes = serde_json::to_vec(&durable)?;
        let decoded: DurableAgentError = serde_json::from_slice(&bytes)?;
        assert_eq!(decoded.into_error()?, error);
    }

    let turn_id = TurnId::try_from(uuid::Uuid::from_u128(88_001))?;
    let pending = PendingTerminalResultRecord {
        remedy: None,
        version: TERMINAL_RESULT_RECORD_VERSION,
        command_id: "terminal:typed:1".to_owned(),
        turn_id,
        operation_id: OperationId(91),
        outcome: DurableTerminalOutcome::RecoveryRequired(DurableAgentError::from_error(
            &AgentError::new(AgentErrorKind::OutcomeUnknown, "exact recovery is required"),
        )?),
        usage: TurnUsage::default(),
    };
    let checkpoint_id = CheckpointId::try_from(uuid::Uuid::from_u128(88_002))?;
    let conversation_identity = Digest::sha256(
        DigestDomain::CanonicalHistory,
        1,
        &[b"terminal-conversation"],
    )?;
    let bytes =
        encode_terminal_result_record(&finalized(pending, checkpoint_id, conversation_identity)?)?;
    let record =
        decode_terminal_result_record(&bytes).ok_or("finalized terminal result did not decode")?;
    assert_eq!(record.command_id, "terminal:typed:1");
    assert_eq!(record.turn_id, turn_id);
    assert_eq!(record.operation_id, OperationId(91));
    assert_eq!(record.checkpoint_id, checkpoint_id);
    assert_eq!(record.conversation_identity, conversation_identity);
    assert!(matches!(
        record.outcome,
        DurableTerminalOutcome::RecoveryRequired(_)
    ));
    let mut tampered = bytes;
    let last = tampered.last_mut().ok_or("terminal record was empty")?;
    *last ^= 1;
    assert!(decode_terminal_result_record(&tampered).is_none());
    Ok(())
}

/// A session written by an earlier candidate still reopens.
///
/// 2026-09-18, attempt 5 with a clean control: a session created by the
/// candidate 2 binary could not be reopened by candidate 5. Exit 5,
/// "accepted root command omitted its canonical terminal result record", and
/// candidate 2 reopened the same session immediately afterwards.
///
/// The record was there. `decode_terminal_result_record` re-encodes what it
/// decoded and demands the bytes back byte for byte, and `TurnUsage` had gained
/// `peak_input_tokens`, which decoded from nothing but re-encoded as `null`.
/// The round trip therefore disagreed with the stored bytes, the decoder
/// answered `None`, and the caller read `None` as "omitted". No decode error
/// was ever reported, which is why the optional field looked innocent.
///
/// The rule this pins: an absent field is unknown, never a refusal, and it
/// survives the round trip by staying absent.
#[test]
fn a_terminal_record_without_a_peak_round_trips_byte_for_byte() -> TestResult {
    let turn_id = TurnId::try_from(uuid::Uuid::from_u128(88_101))?;
    let checkpoint_id = CheckpointId::try_from(uuid::Uuid::from_u128(88_102))?;
    let conversation_identity = Digest::sha256(
        DigestDomain::CanonicalHistory,
        1,
        &[b"earlier-candidate-conversation"],
    )?;
    let finalize = |usage: TurnUsage| -> TestResult<Vec<u8>> {
        let pending = PendingTerminalResultRecord {
            remedy: None,
            version: TERMINAL_RESULT_RECORD_VERSION,
            command_id: "terminal:earlier-candidate:1".to_owned(),
            turn_id,
            operation_id: OperationId(7),
            outcome: DurableTerminalOutcome::RecoveryRequired(DurableAgentError::from_error(
                &AgentError::new(AgentErrorKind::OutcomeUnknown, "exact recovery is required"),
            )?),
            usage,
        };
        Ok(encode_terminal_result_record(&finalized(
            pending,
            checkpoint_id,
            conversation_identity,
        )?)?)
    };

    // Exactly the shape an earlier candidate wrote: no peak anywhere.
    let earlier = finalize(TurnUsage::default())?;
    assert!(
        !String::from_utf8_lossy(&earlier).contains("peak_input_tokens"),
        "an unknown peak must not be written at all, or older stores stop matching"
    );
    let decoded = decode_terminal_result_record(&earlier)
        .ok_or("a record written before the peak existed must still decode")?;
    assert_eq!(decoded.usage.peak_input_tokens(), None);
    assert_eq!(decoded.turn_id, turn_id);

    // A record that does know its peak keeps it, and round trips as itself.
    let mut usage = TurnUsage::default();
    usage.record_model_operation(Some(Usage::new(31_500, 40, 0, 0, 0)))?;
    let current = finalize(usage)?;
    assert!(String::from_utf8_lossy(&current).contains("peak_input_tokens"));
    let decoded =
        decode_terminal_result_record(&current).ok_or("a record carrying a peak must decode")?;
    assert_eq!(decoded.usage.peak_input_tokens(), Some(31_500));
    Ok(())
}

/// A store written by an earlier candidate reopens through the real path.
///
/// This pins the attempt 5 blocker: a candidate 2 session
/// could not be reopened by candidate 5 because `TurnUsage` had gained an
/// optional field that re-encoded as `null`. Here the record is built in the
/// exact shape an earlier candidate wrote — no `peak_input_tokens` anywhere —
/// and handed to `terminal_record_for_command`, the function whose refusal the
/// operator actually saw.
#[test]
fn an_earlier_candidates_terminal_record_reopens_and_a_broken_one_says_why() -> TestResult {
    let turn_id = TurnId::try_from(uuid::Uuid::from_u128(88_201))?;
    let checkpoint_id = CheckpointId::try_from(uuid::Uuid::from_u128(88_202))?;
    let binding = Digest::sha256(DigestDomain::ProviderOperation, 4, &[b"earlier-root"])?;
    let command_bytes =
        serde_json::to_vec(&("root:earlier", 1_u64, turn_id, binding, "prompt", false))?;
    let command = DurableCommandRecord::new(
        "root:earlier",
        1,
        Some(turn_id),
        binding,
        crate::runtime::DurableCommandKind::Start,
        command_bytes,
        DurableActorCommandEffect::Root,
        None,
    )?
    .with_op(1)?;
    let terminal_bytes = |usage: TurnUsage| -> TestResult<Vec<u8>> {
        let pending = PendingTerminalResultRecord {
            remedy: None,
            version: TERMINAL_RESULT_RECORD_VERSION,
            command_id: "root:earlier".to_owned(),
            turn_id,
            operation_id: OperationId(1),
            outcome: DurableTerminalOutcome::RecoveryRequired(DurableAgentError::from_error(
                &AgentError::new(AgentErrorKind::OutcomeUnknown, "exact recovery is required"),
            )?),
            usage,
        };
        let conversation_identity = Digest::sha256(
            DigestDomain::CanonicalHistory,
            1,
            &[b"earlier-conversation"],
        )?;
        Ok(encode_terminal_result_record(&finalized(
            pending,
            checkpoint_id,
            conversation_identity,
        )?)?)
    };
    // The stored terminal bytes are read back before the root's terminal is.
    let reopen = |terminal: Vec<u8>| -> TestResult<Result<(), String>> {
        let terminal = match read_terminal_result_record(&terminal) {
            Ok(terminal) => terminal,
            Err(rejection) => {
                return Ok(Err(format!(
                    "accepted root command has {}",
                    rejection.detail()
                )));
            }
        };
        let operation = LedgerOperation::new(Operation::new(
            1,
            &DurableOperationKind::Command {
                turn_id: Some(turn_id),
            },
            Request::Command,
            vec![Phase::Command(CommandPhase::Closed(
                CommandReport::Terminal(Box::new(terminal)),
            ))],
        )?);
        let ledger = RuntimeOperationLedger::new(vec![command.clone()], vec![operation])?;
        Ok(terminal_record_for_command(&ledger, &command)
            .map(|_| ())
            .map_err(|error| error.message().to_owned()))
    };

    // An earlier candidate's shape: the optional field is absent everywhere.
    let earlier = terminal_bytes(TurnUsage::default())?;
    assert!(
        !String::from_utf8_lossy(&earlier).contains("peak_input_tokens"),
        "this fixture must be the earlier shape or it pins nothing"
    );
    assert_eq!(
        reopen(earlier.clone())?,
        Ok(()),
        "a session written by an earlier candidate must reopen"
    );

    // Present but re-encoding differently (the peak out of field order): the
    // refusal names the round trip.
    let explicit_null = String::from_utf8(earlier)?
        .replacen(r#""usage":{"#, r#""usage":{"peak_input_tokens":31500,"#, 1)
        .into_bytes();
    assert!(matches!(
        read_terminal_result_record(&explicit_null),
        Err(TerminalRecordRejection::RoundTrip(_))
    ));
    let message = reopen(explicit_null)?.expect_err("a changed re-encoding must refuse");
    assert!(
        message.contains("re-encodes differently"),
        "the refusal must not call a present record missing: {message}"
    );
    assert!(
        message.contains("peak_input_tokens"),
        "the refusal must name where the bytes diverge: {message}"
    );
    assert!(
        message.contains("first differs at byte"),
        "the refusal must locate the divergence: {message}"
    );

    // Genuinely absent: the older wording, for the case it was always meant for.
    let message = reopen(b"not a terminal record at all".to_vec())?
        .expect_err("bytes that are not a record must refuse");
    assert!(
        message.contains("no canonical terminal result record"),
        "{message}"
    );
    assert!(
        !message.contains("re-encodes differently"),
        "an absent record must not be reported as a round-trip failure: {message}"
    );
    Ok(())
}

#[test]
fn checkpoint_ids_are_run_scoped_deterministic_uuid_v8_values() -> TestResult {
    let run_id = RunId::try_from(uuid::Uuid::from_u128(60))?;
    let first = deterministic_checkpoint_id(run_id, 1)?;
    let repeated = deterministic_checkpoint_id(run_id, 1)?;
    let second = deterministic_checkpoint_id(run_id, 2)?;

    assert_eq!(first, repeated);
    assert_ne!(first, second);
    assert_eq!(first.as_uuid().as_bytes()[6] >> 4, 8);
    assert_eq!(first.as_uuid().as_bytes()[8] >> 6, 2);
    Ok(())
}

#[test]
fn provider_finalization_requires_exact_dispatch_rejection_proof() -> TestResult {
    let prepared_call = Digest::sha256(
        DigestDomain::ProviderOperation,
        plakous_model::PROVIDER_OPERATION_SEMANTIC_REVISION,
        &[b"prepared-call"],
    )?;
    let attempt_id = AttemptId::try_from(uuid::Uuid::from_u128(53))?;
    let proof = plakous_model::ModelDispatchRejection::for_prepared_call(
        plakous_model::ModelDispatchRejectionClass::Admission,
        plakous_model::ModelDispatchRejectionPhase::Revalidation,
        prepared_call,
        attempt_id,
    );
    let terminal_state = |error: &AgentError, expected| -> Result<_, AgentError> {
        let outcome = crate::runtime::operation_record::ProviderOutcome {
            result: crate::runtime::operation_record::ProviderAttemptResult::Failure(
                DurableAgentError::from_error(error)?,
            ),
            usage: None,
            decision: crate::runtime::operation_record::RoundDecision::FailTurn(
                crate::runtime::operation_record::FailTurnShape {
                    failure: DurableAgentError::from_error(error)?,
                    prompt_withheld: false,
                    remedy: None,
                },
            ),
            budgets: crate::runtime::operation_record::TurnBudgets::default(),
            steering: Vec::new(),
        };
        Ok(Some(
            crate::runtime::operation_record::provider_terminal_phase(
                Err(error),
                &outcome,
                true,
                expected,
            )
            .kind(),
        ))
    };
    let exact = AgentError::from_model(
        ModelError::new(ModelErrorKind::ResourceLimit, "admission rejected")
            .with_dispatch_rejection(proof)?,
    );
    assert_eq!(
        terminal_state(&exact, Some((prepared_call, attempt_id)))?,
        Some(PhaseKind::Settled {
            not_dispatched: true
        })
    );

    let foreign_attempt = AttemptId::try_from(uuid::Uuid::from_u128(54))?;
    assert_eq!(
        terminal_state(&exact, Some((prepared_call, foreign_attempt)))?,
        Some(PhaseKind::Unresolved)
    );
    let absent = AgentError::from_model(ModelError::new(
        ModelErrorKind::ResourceLimit,
        "unproven admission rejection",
    ));
    assert_eq!(
        terminal_state(&absent, Some((prepared_call, attempt_id)))?,
        Some(PhaseKind::Settled {
            not_dispatched: false
        })
    );
    Ok(())
}
