use super::*;
use crate::feed::FeedSeq;
use crate::runtime::operation_record::typed::{
    AttemptEvidence, AttemptFold, AttemptPhase, CallPhase, CallRequest,
};
use crate::session::rows::CommandRow;
use crate::state_fixture::{fixture_with_history, fixture_with_history_and_ledger};
use plakous_model::{
    Actor, CallId, CanonicalHistory, ConversationItem, FinishDetails, FinishReason, Provenance,
};
use uuid::Uuid;

#[tokio::test]
async fn deep_tool_arguments_reopen_at_settlement_and_after_retention() -> TestResult {
    // A tool response needs the full prepared authority, not just a round projection.
    let records = crate::runtime::durable::tests::decision_turn_records().await?;
    let round = records
        .iter()
        .find(|record| record.prepared().is_some())
        .ok_or("prepared round")?;
    let ModelOperationRoot::Turn(turn) = round.projection()?.operation_root() else {
        return Err("expected a turn".into());
    };
    let op = round.operation_id();
    for arrays in [95, 115] {
        let raw = format!(r#"{{"x":{}0{}}}"#, "[".repeat(arrays), "]".repeat(arrays));
        let call =
            ledger_fixtures::tool_call(CallId::try_from(Uuid::from_u128(3))?, "probe", &raw)?;
        assert_eq!(call.arguments().is_some(), arrays == 95);
        let response = ModelResponse::new(
            vec![ConversationItem::new(
                EntryId::try_from(Uuid::from_u128(4))?,
                Actor::Assistant,
                vec![ContentBlock::ToolCall(call)],
                Provenance::ModelOutput,
            )?],
            FinishDetails::new(FinishReason::ToolCalls, None),
            None,
            None,
            round.projection()?.plan(),
        );
        let ledger = RuntimeOperationLedger::new(
            vec![root_command(1, turn)?.with_op(1)?],
            vec![
                ledger_fixtures::dispatched_command(1, turn)?,
                ledger_fixtures::truncated(round, 1).ok_or("prepared phase")?,
            ],
        )?
        .advance(
            op,
            [
                Phase::Dispatched,
                Phase::Attempt(AttemptPhase::Settled {
                    not_dispatched: false,
                    evidence: AttemptEvidence::Round(Box::new(test_support::outcome_record(Ok(
                        &response,
                    ))?)),
                }),
            ],
        )?;
        let prior = fixture_with_history_and_ledger(
            CanonicalHistory::default(),
            0,
            false,
            Some(RuntimeOperationLedger::new(vec![], vec![])?),
            None,
        )?;
        let settled = fixture_with_history_and_ledger(
            CanonicalHistory::default(),
            1,
            true,
            Some(ledger.clone()),
            Some(working_lifecycle(turn, &ledger)?),
        )?;
        let mut rows = session_rows(&settled, FeedSeq::new(2))?;
        apply_operation_rows(
            &mut rows,
            operation_rows(&prior, &settled)?,
            FeedSeq::new(2),
        )?;
        let reopened = DriverState::from_rows(&rows)?;
        assert_eq!(reopened.ledger(), &ledger);

        let terminal = cancelled_terminal(1, turn, checkpoint(3)?)?;
        let closed = reopened
            .ledger()
            .advance(
                op,
                [Phase::Attempt(AttemptPhase::Folded(AttemptFold::Kept))],
            )?
            .advance(
                1,
                [Phase::Command(CommandPhase::Closed(
                    CommandReport::Terminal(Box::new(terminal)),
                ))],
            )?;
        let next = fixture_with_history_and_ledger(
            CanonicalHistory::default(),
            2,
            false,
            Some(closed.clone()),
            None,
        )?;
        rows.session = session_rows(&next, FeedSeq::new(3))?.session;
        apply_operation_rows(
            &mut rows,
            operation_rows(&reopened, &next)?,
            FeedSeq::new(3),
        )?;
        assert!(rows.open_root.is_none());
        assert!(
            rows.commands
                .iter()
                .any(|row| row.record.starts_with(br#"{"RetainedAttempt":"#))
        );
        assert_eq!(DriverState::from_rows(&rows)?.ledger(), &closed);
    }
    Ok(())
}

#[test]
fn process_reopen_bounds_the_encoded_request_not_its_row() -> TestResult {
    const MIB: usize = 1024 * 1024;
    let kind = DurableOperationKind::ProcessSession {
        turn_id: TurnId::try_from(Uuid::from_u128(0x921))?,
        session_id: crate::manifest::ProcessSessionId::new([0x92; 16])?,
        owner_generation: crate::manifest::ProcessSessionOwnerGeneration::new(3)?,
    };
    // Padded base64 grows in four-byte steps after the 14-byte JSON wrapper.
    // The last fitting request is two bytes below 64 MiB.
    for (len, encoded) in [
        (48 * MIB - 12, 67_108_862),
        (48 * MIB - 11, 67_108_866),
        (48 * MIB, 67_108_878),
    ] {
        let process = LedgerOperation::new(Operation::new(
            5,
            &kind,
            Request::Call(CallRequest::Process(vec![0; len])),
            vec![Phase::Call(CallPhase::Prepared)],
        )?);
        let rows = call_rows_at(&process, &[1])?;
        drop(process);
        let body = rows[0].body.as_deref().ok_or("prepared process")?;
        let (_, request) = std::str::from_utf8(body)?
            .split_once(r#","request":"#)
            .ok_or("process request")?;
        assert_eq!(request.len() - 1, encoded);
        let reopened = RuntimeOperationLedger::call_from_rows(&rows);
        if encoded <= 64 * MIB {
            reopened?;
        } else {
            assert_eq!(
                reopened
                    .err()
                    .ok_or("oversize request reopened")?
                    .store_error(),
                Some(crate::SessionStoreError::corrupt())
            );
        }
    }
    Ok(())
}

#[test]
fn effect_reopen_checks_the_embedded_call_id() -> TestResult {
    let turn = TurnId::try_from(Uuid::from_u128(0x911))?;
    let attempt = AttemptId::try_from(Uuid::from_u128(0x912))?;
    let id = CallId::try_from(Uuid::from_u128(0x913))?;
    let call = ledger_fixtures::tool_call(id, "probe", "{}")?;
    let read = ledger_fixtures::read_effect(3, turn, attempt, id, false, false)?;
    let mutation = ledger_fixtures::mutating_effect(4, turn, attempt, call.clone())?;
    let rejected = LedgerOperation::new(Operation::new(
        3,
        read.kind(),
        Request::Call(CallRequest::Undispatched {
            binding: Digest::sha256(DigestDomain::Blob, 1, &[b"rejected"])?,
            call: Box::new(call),
            result_entry: EntryId::try_from(Uuid::from_u128(5))?,
            execution: Box::new(ledger_fixtures::execution(id, "not dispatched", false)?),
        }),
        vec![Phase::Call(CallPhase::Prepared)],
    )?);
    for operation in [read, mutation, rejected] {
        let mut rows = call_rows_at(&operation, &[1])?;
        assert_eq!(RuntimeOperationLedger::call_from_rows(&rows)?, operation);
        let body = rows[0].body.as_mut().ok_or("prepared effect")?;
        let text = std::str::from_utf8(body)?;
        *body = text
            .replacen(
                &format!(r#""call_id":"{id}""#),
                r#""call_id":"00000000-0000-0000-0000-000000000914""#,
                1,
            )
            .into_bytes();
        let error = RuntimeOperationLedger::call_from_rows(&rows)
            .err()
            .ok_or("mismatched call reopened")?;
        assert_eq!(
            error.store_error(),
            Some(crate::SessionStoreError::corrupt())
        );
    }
    Ok(())
}

#[test]
fn residency_reopen_requires_lowercase_image_sha256() -> TestResult {
    let state = fixture_with_history(CanonicalHistory::default(), 1, false)?;
    let mut rows = session_rows(&state, FeedSeq::new(2))?;
    rows.session.next_op = 9;
    let pinned = include_str!("../row_pins/residency_workflow.jsonl").trim_end();
    rows.commands.push(CommandRow {
        command: CommandRow::progress_key(8),
        op: Some(8),
        record: pinned.as_bytes().to_vec(),
    });
    RuntimeOperationLedger::from_rows(&rows)?;
    let valid = "9b".repeat(32);
    for invalid in [valid.to_uppercase(), "9b".repeat(31), "gg".repeat(32)] {
        rows.commands[0].record = pinned.replace(&valid, &invalid).into_bytes();
        let error = RuntimeOperationLedger::from_rows(&rows)
            .err()
            .ok_or("invalid image digest reopened")?;
        assert_eq!(
            error.store_error(),
            Some(crate::SessionStoreError::corrupt())
        );
    }
    Ok(())
}
