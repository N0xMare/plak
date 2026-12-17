use super::*;
use crate::runtime::ToolExecutionResult;
use crate::runtime::continuation::runtime_component;
use crate::runtime::driver::DurableUndispatchedToolRequest;
use crate::runtime::operation_record::{tool_operation_terminal_state, working_lifecycle};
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
    let request: DurableUndispatchedToolRequest = (
        "proven-not-dispatched-tool-v1".to_owned(),
        binding,
        call.clone(),
        EntryId::try_from(uuid::Uuid::from_u128(903))?,
        execution.clone(),
    );
    let bytes = serde_json::to_vec(&request)?;
    let component = runtime_component(RuntimeComponentKind::Operation, bytes.clone())?;
    let mut record = DurableOperationRecord::new(
        1,
        DurableOperationKind::Effect {
            turn_id,
            attempt_id: AttemptId::try_from(uuid::Uuid::from_u128(901))?,
            call_id: call.call_id(),
            source_index: 0,
        },
        component,
        vec![DurableOperationTransition::new(
            CheckpointId::try_from(uuid::Uuid::from_u128(910))?,
            DurableOperationState::Prepared,
        )],
    )?;
    if proven_not_dispatched {
        record = record.append_transition(DurableOperationTransition::new(
            CheckpointId::try_from(uuid::Uuid::from_u128(911))?,
            tool_operation_terminal_state(&Ok(execution), false, request.3)?,
        ))?;
    }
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
    assert_eq!(retained.request().bytes(), bytes);
    assert_eq!(
        matches!(
            retained.state(),
            DurableOperationState::ProvenNotDispatched(_)
        ),
        proven_not_dispatched
    );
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
