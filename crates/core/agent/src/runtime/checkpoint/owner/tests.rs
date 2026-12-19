use super::*;
use crate::runtime::operation_record::typed::{CallPhase, CallRequest, Operation, Phase, Request};
use crate::runtime::operation_record::{tool_operation_terminal_phase, working_lifecycle};
use crate::runtime::{LedgerOperation, ToolExecutionResult};
use crate::state_fixture::fixture_with_history_and_ledger;
use crate::*;
use plakous_model::{
    AttemptId, CallId, CanonicalHistory, DigestDomain, EntryId, ToolCallBlock, ToolCallState,
    ToolCorrelation, ToolExecutionOwner, ToolResultBlock, ToolResultKind,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn abandoned_undispatched_call_is_named(proven_not_dispatched: bool) -> TestResult {
    let turn_id = TurnId::try_from(uuid::Uuid::from_u128(900))?;
    let call = ToolCallBlock::new(
        CallId::try_from(uuid::Uuid::from_u128(902))?,
        ToolName::new("loopback_effect")?,
        ToolExecutionOwner::Local,
        ToolCallState::Requested,
        ToolCorrelation::default(),
        "{}",
    )?;
    let result = ToolResultBlock::new(
        call.call_id(),
        ToolExecutionOwner::Local,
        ToolResultKind::Failure,
        plakous_tools::ToolOutcome::failure_text("superseded by steering")?
            .parts()
            .to_vec(),
        call.correlation().clone(),
    )?;
    let execution = ToolExecutionResult::new(result, false);
    let binding = Digest::sha256(DigestDomain::ProviderOperation, 1, &[b"undispatched"])?;
    let entry = EntryId::try_from(uuid::Uuid::from_u128(903))?;
    let request = CallRequest::Undispatched {
        binding,
        call: Box::new(call.clone()),
        result_entry: entry,
        execution: Box::new(execution.clone()),
    };
    let bytes = serde_json::to_vec(&request)?;
    let mut phases = vec![Phase::Call(CallPhase::Prepared)];
    if proven_not_dispatched {
        phases.push(tool_operation_terminal_phase(&Ok(execution), false, entry)?);
    }
    let record = LedgerOperation::new(Operation::new(
        1,
        &DurableOperationKind::Effect {
            turn_id,
            attempt_id: AttemptId::try_from(uuid::Uuid::from_u128(901))?,
            call_id: call.call_id(),
            source_index: 0,
        },
        Request::Call(request),
        phases,
    )?);
    let ledger = RuntimeOperationLedger::new(Vec::new(), vec![record])?;
    let lifecycle = working_lifecycle(turn_id, &ledger)?;
    let checkpoint = fixture_with_history_and_ledger(
        CanonicalHistory::default(),
        1,
        true,
        Some(ledger),
        Some(lifecycle),
    )?;
    assert_eq!(
        uncommitted_tool_calls(&checkpoint, turn_id).map_err(|error| error.to_string())?,
        vec![(call.call_id(), call.exposed_name().clone())]
    );
    let retained = checkpoint.ledger().operation(1).ok_or("effect")?;
    assert_eq!(
        serde_json::to_vec(&retained.operation().as_call().ok_or("call")?.request)?,
        bytes
    );
    assert_eq!(retained.proven_not_dispatched(), proven_not_dispatched);
    Ok(())
}

#[test]
fn abandoned_prepared_undispatched_call_is_named_without_dispatch() -> TestResult {
    abandoned_undispatched_call_is_named(false)
}

#[test]
fn abandoned_proven_not_dispatched_call_is_named_without_dispatch() -> TestResult {
    abandoned_undispatched_call_is_named(true)
}
