//! Typed operations for unit tests outside the runtime: each one a writer
//! of this build could store, built through the same phase grammar.

use super::{
    AttemptEvidence, AttemptFold, AttemptPhase, AttemptRequest, CallPhase, CallRequest,
    CommandPhase, CompactionRequest, LedgerOperation, Operation, Phase, Request,
};
use crate::runtime::compaction::DurablePlaceholderRequestRecord;
use crate::{DurableOperationKind, SessionWorkflowId, StateError};
use plakous_model::{
    AttemptId, BranchId, CheckpointId, Digest, DigestDomain, ModelOperationRoot,
    PreparedRoundRecord, ProtocolId, RouteId, SessionId, TurnId,
};

type FixtureResult<T> = Result<T, Box<dyn std::error::Error>>;

fn digest(domain: DigestDomain, label: &[u8]) -> FixtureResult<Digest> {
    Ok(Digest::sha256(domain, 1, &[label])?)
}

fn build(
    op: u64,
    kind: &DurableOperationKind,
    request: Request,
    phases: Vec<Phase>,
) -> Result<LedgerOperation, StateError> {
    Operation::new(op, kind, request, phases).map(LedgerOperation::new)
}

/// The round projection a provider attempt of `root` is prepared with.
pub(crate) fn round_projection(
    root: ModelOperationRoot,
    attempt: AttemptId,
) -> FixtureResult<PreparedRoundRecord> {
    Ok(PreparedRoundRecord::new(
        root,
        attempt,
        digest(DigestDomain::RequestPlan, b"fixture-plan")?,
        digest(DigestDomain::ModelBinding, b"fixture-binding")?,
        ProtocolId::new("fixture.protocol")?,
        RouteId::new("fixture-route")?,
        None,
    )?)
}

/// A provider attempt holding only its prepared phase.
pub(crate) fn prepared_attempt(
    op: u64,
    root: ModelOperationRoot,
    attempt: AttemptId,
) -> FixtureResult<LedgerOperation> {
    let request = AttemptRequest::Projection(Box::new(round_projection(root, attempt)?));
    Ok(build(
        op,
        &DurableOperationKind::Provider {
            root,
            attempt_id: attempt,
        },
        Request::Attempt(request),
        vec![Phase::Attempt(AttemptPhase::Prepared)],
    )?)
}

/// A provider attempt dispatched and settled without a response, folded
/// when `folded`. A round consumed its relay journal unclaimed; a
/// compaction attempt failed.
pub(crate) fn settled_attempt(
    op: u64,
    root: ModelOperationRoot,
    attempt: AttemptId,
    folded: bool,
) -> FixtureResult<LedgerOperation> {
    let evidence = match root {
        ModelOperationRoot::Turn(_) => AttemptEvidence::RelayUnclaimed,
        ModelOperationRoot::SessionWorkflow(_) => {
            AttemptEvidence::Failure(crate::runtime::terminal::DurableAgentError::from_error(
                &crate::AgentError::new(crate::AgentErrorKind::Model, "fixture provider failure"),
            )?)
        }
    };
    let prepared = prepared_attempt(op, root, attempt)?;
    let mut phases = vec![
        Phase::Dispatched,
        Phase::Attempt(AttemptPhase::Settled {
            not_dispatched: false,
            evidence,
        }),
    ];
    if folded {
        phases.push(Phase::Attempt(AttemptPhase::Folded(match root {
            ModelOperationRoot::Turn(_) => AttemptFold::Kept,
            ModelOperationRoot::SessionWorkflow(_) => AttemptFold::CompactionFailed,
        })));
    }
    Ok(LedgerOperation::new(prepared.operation().append(phases)?))
}

/// A command operation holding only its prepared phase.
pub(crate) fn prepared_command(op: u64, turn: Option<TurnId>) -> FixtureResult<LedgerOperation> {
    Ok(build(
        op,
        &DurableOperationKind::Command { turn_id: turn },
        Request::Command,
        vec![Phase::Command(CommandPhase::Prepared)],
    )?)
}

/// A process session's lifetime operation holding only its prepared phase.
pub(crate) fn prepared_process(
    op: u64,
    turn: TurnId,
    session: crate::manifest::ProcessSessionId,
    owner_generation: crate::manifest::ProcessSessionOwnerGeneration,
) -> FixtureResult<LedgerOperation> {
    Ok(build(
        op,
        &DurableOperationKind::ProcessSession {
            turn_id: turn,
            session_id: session,
            owner_generation,
        },
        Request::Call(CallRequest::Process(b"fixture-process-binding".to_vec())),
        vec![Phase::Call(CallPhase::Prepared)],
    )?)
}

/// A placeholder compaction request of `workflow`.
pub(in crate::runtime) fn placeholder_request(
    workflow: SessionWorkflowId,
) -> FixtureResult<DurablePlaceholderRequestRecord> {
    placeholder_request_for(
        workflow,
        "fixture-placeholders",
        CheckpointId::try_from(uuid::Uuid::from_u128(3))?,
    )
}

/// A placeholder compaction request of `workflow` the endpoint operation
/// `operation_id` made over `source_checkpoint`.
fn placeholder_request_for(
    workflow: SessionWorkflowId,
    operation_id: &str,
    source_checkpoint: CheckpointId,
) -> FixtureResult<DurablePlaceholderRequestRecord> {
    Ok(DurablePlaceholderRequestRecord {
        version: 2,
        workflow_id: workflow,
        turn_fence: false,
        operation_id: operation_id.to_owned(),
        source_session: SessionId::try_from(uuid::Uuid::from_u128(1))?,
        source_branch: BranchId::try_from(uuid::Uuid::from_u128(2))?,
        source_checkpoint,
        source_history: digest(DigestDomain::Blob, b"fixture-history")?,
        source_projection: digest(DigestDomain::Blob, b"fixture-projection")?,
        source_harness_plan: digest(DigestDomain::Blob, b"fixture-plan")?,
        selected_start: 0,
        selected_end: 1,
        replaced_results: 1,
        replaced_bytes: 1,
        before_measurement: digest(DigestDomain::Blob, b"fixture-measurement")?,
        before_status: digest(DigestDomain::Blob, b"fixture-status")?,
        before_input_tokens: 1,
        target_affinity_entropy: [7; 32],
    })
}

/// A compaction workflow holding only its prepared phase.
pub(crate) fn prepared_workflow(
    op: u64,
    workflow: SessionWorkflowId,
) -> FixtureResult<LedgerOperation> {
    Ok(build(
        op,
        &DurableOperationKind::Compaction {
            workflow_id: workflow,
        },
        Request::Workflow(CompactionRequest::Placeholders(Box::new(
            placeholder_request(workflow)?,
        ))),
        vec![Phase::Workflow(super::WorkflowPhase::Prepared)],
    )?)
}

/// A local tool call of `call` named `name`.
pub(crate) fn tool_call(
    call: plakous_model::CallId,
    name: &str,
    arguments: &str,
) -> FixtureResult<plakous_model::ToolCallBlock> {
    Ok(plakous_model::ToolCallBlock::new(
        call,
        plakous_model::ToolName::new(name)?,
        plakous_model::ToolExecutionOwner::Local,
        plakous_model::ToolCallState::Requested,
        plakous_model::ToolCorrelation::default(),
        arguments,
    )?)
}

/// What a tool's executor returned for `call`: one text part.
pub(in crate::runtime) fn execution(
    call: plakous_model::CallId,
    text: &str,
    dispatched: bool,
) -> FixtureResult<crate::runtime::ToolExecutionResult> {
    let result = plakous_model::ToolResultBlock::new(
        call,
        plakous_model::ToolExecutionOwner::Local,
        plakous_model::ToolResultKind::Success,
        vec![plakous_model::ToolResultPart::Text(
            plakous_model::TextBlock::new(text, None)?,
        )],
        plakous_model::ToolCorrelation::default(),
    )?;
    Ok(crate::runtime::ToolExecutionResult::new(result, dispatched))
}

/// A read-only `read_file` effect of `call` that was dispatched and
/// completed, folded when `folded`; prepared only when `settled` is false.
pub(crate) fn read_effect(
    op: u64,
    turn: TurnId,
    attempt: AttemptId,
    call: plakous_model::CallId,
    settled: bool,
    folded: bool,
) -> FixtureResult<LedgerOperation> {
    let block = tool_call(call, "read_file", r#"{"path":"src/lib.rs"}"#)?;
    read_effect_of(op, turn, attempt, block, settled, folded)
}

/// [`read_effect`] of the call `block`.
pub(crate) fn read_effect_of(
    op: u64,
    turn: TurnId,
    attempt: AttemptId,
    block: plakous_model::ToolCallBlock,
    settled: bool,
    folded: bool,
) -> FixtureResult<LedgerOperation> {
    let call = block.call_id();
    let mut phases = vec![Phase::Call(CallPhase::Prepared)];
    if settled {
        let entry =
            plakous_model::EntryId::try_from(uuid::Uuid::from_u128(u128::from(op) + 0x5_0000))?;
        phases.push(Phase::Dispatched);
        phases.push(Phase::Call(CallPhase::settled(
            super::CallReport::effect(entry, &Ok(execution(call, "raw tool outcome", true)?))?,
            false,
        )));
        if folded {
            phases.push(Phase::Call(CallPhase::Folded(super::Fold::Kept)));
        }
    }
    Ok(build(
        op,
        &DurableOperationKind::Effect {
            turn_id: turn,
            attempt_id: attempt,
            call_id: call,
            source_index: 0,
        },
        Request::Call(CallRequest::Read {
            binding: digest(DigestDomain::Blob, b"fixture-tool-binding")?,
            call: Box::new(block),
        }),
        phases,
    )?)
}

/// A root turn's command operation that was dispatched and is still open.
pub(crate) fn dispatched_command(op: u64, turn: TurnId) -> FixtureResult<LedgerOperation> {
    Ok(build(
        op,
        &DurableOperationKind::Command {
            turn_id: Some(turn),
        },
        Request::Command,
        vec![Phase::Command(CommandPhase::Prepared), Phase::Dispatched],
    )?)
}

/// An offline placeholder compaction of `workflow`, decided and published
/// in one commit with no dispatch.
pub(crate) fn published_placeholders(
    op: u64,
    workflow: SessionWorkflowId,
    operation_id: &str,
    source_checkpoint: CheckpointId,
) -> FixtureResult<LedgerOperation> {
    let digest = digest(DigestDomain::Blob, b"fixture-publication")?;
    let publication = crate::runtime::compaction::DurablePlaceholderEvidence {
        version: 2,
        workflow_id: workflow,
        source_checkpoint,
        operation: digest,
        successor_history: digest,
        notice_segment: digest,
        replaced_results: 1,
        replaced_bytes: 1,
        after_measurement: digest,
        after_status: digest,
        after_input_tokens: 1,
    };
    Ok(build(
        op,
        &DurableOperationKind::Compaction {
            workflow_id: workflow,
        },
        Request::Workflow(CompactionRequest::Placeholders(Box::new(
            placeholder_request_for(workflow, operation_id, source_checkpoint)?,
        ))),
        vec![Phase::Workflow(super::WorkflowPhase::Closed(
            super::CompactionClose::Published(super::Publication::Placeholders(publication)),
        ))],
    )?)
}

/// `operation` as it stood with only its first `phases` phases; `None`
/// before its first.
pub(crate) fn truncated(operation: &LedgerOperation, phases: usize) -> Option<LedgerOperation> {
    let mut operation = operation.operation().clone();
    match &mut operation {
        Operation::Command(command) => command.phases.truncate(phases),
        Operation::Call(call) => call.phases.truncate(phases),
        Operation::Attempt(attempt) => attempt.phases.truncate(phases),
        Operation::Workflow(workflow) => workflow.phases.truncate(phases),
    }
    (phases > 0).then(|| LedgerOperation::new(operation))
}

/// A mutating effect of `block` holding only its prepared phase.
pub(in crate::runtime) fn mutating_effect(
    op: u64,
    turn: TurnId,
    attempt: AttemptId,
    block: plakous_model::ToolCallBlock,
) -> FixtureResult<LedgerOperation> {
    let call = block.call_id();
    Ok(build(
        op,
        &DurableOperationKind::Effect {
            turn_id: turn,
            attempt_id: attempt,
            call_id: call,
            source_index: 0,
        },
        Request::Call(CallRequest::Mutating(Box::new(
            crate::runtime::driver::DurableEffectIntentEnvelope::fixture(block)?,
        ))),
        vec![Phase::Call(CallPhase::Prepared)],
    )?)
}

/// The claim phase a fixture mutating effect records.
pub(in crate::runtime) fn claimed() -> FixtureResult<CallPhase> {
    Ok(CallPhase::Claimed {
        digest: super::claim_digest(
            crate::runtime::driver::DurableEffectIntentEnvelope::FIXTURE_INTENT,
        )?,
    })
}

/// `operation` with the dispatch fence crossed.
pub(crate) fn dispatched(operation: &LedgerOperation) -> FixtureResult<LedgerOperation> {
    Ok(LedgerOperation::new(
        operation.operation().append([Phase::Dispatched])?,
    ))
}

/// `operation` closed as abandoned with its outcome unobserved.
pub(crate) fn unresolved(operation: &LedgerOperation) -> FixtureResult<LedgerOperation> {
    let phase = match operation.operation() {
        Operation::Call(_) => Phase::Call(CallPhase::Unresolved(super::CallUnobserved::Abandoned)),
        Operation::Attempt(_) => Phase::Attempt(AttemptPhase::Unresolved(
            super::AttemptUnobserved::Abandoned,
        )),
        Operation::Workflow(_) => Phase::Workflow(super::WorkflowPhase::Unresolved(
            super::WorkflowUnobserved::Abandoned,
        )),
        Operation::Command(_) => return Err("a command has no unobserved outcome".into()),
    };
    Ok(LedgerOperation::new(operation.operation().append([phase])?))
}
