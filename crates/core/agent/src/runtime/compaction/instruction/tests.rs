use super::*;
use crate::runtime::compaction::{
    DurableCompactionPublicationEvidence, DurableCompactionRequestRecord,
};
use crate::runtime::operation_record::typed::{
    AttemptFold, AttemptPhase, AttemptRequest, CompactionClose, Operation, Phase, Publication,
    Request, WorkflowPhase,
};
use crate::runtime::terminal::DurableAgentError;
use crate::{AgentError, AgentErrorKind, SessionWorkflowId};
use plakous_model::{
    AttemptId, CanonicalHistory, Digest, DigestDomain, FinishDetails, ModelRequest, ModelResponse,
    RequestMetadata, RunId, Timestamp,
};
use uuid::Uuid;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn request(workflow_id: SessionWorkflowId) -> TestResult<DurableCompactionRequestRecord> {
    let checkpoint =
        crate::state_fixture::fixture_with_history(CanonicalHistory::new(Vec::new())?, 10, false)?;
    let topology = checkpoint.topology();
    let digest = Digest::sha256(DigestDomain::RequestPlan, 1, &[b"instruction-selection"])?;
    Ok(DurableCompactionRequestRecord {
        version: 2,
        workflow_id,
        turn_fence: false,
        operation_id: "instruction-selection".to_owned(),
        source_session: topology.session_id,
        source_branch: topology.branch_id,
        source_checkpoint: checkpoint.id(),
        source_history: checkpoint.canonical().history().identity(),
        cut: digest,
        request: ModelRequest::from_parts(
            checkpoint.canonical().stable_prefix().clone(),
            checkpoint.canonical().projection(),
            RequestMetadata::for_session_workflow(
                RunId::try_from(Uuid::from_u128(11))?,
                workflow_id,
                AttemptId::try_from(Uuid::from_u128(12))?,
                Timestamp::new(1, 0)?,
            ),
        )?,
        provider_configuration: checkpoint.provider_configuration().clone(),
        source_harness_plan: digest,
        before_measurement: digest,
        before_status: digest,
        before_input_tokens: 1,
        target_affinity_entropy: [0; 32],
    })
}

pub(in crate::runtime) fn retirement_fold_pair(
    id: u64,
    successful: bool,
) -> TestResult<Vec<LedgerOperation>> {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&id.to_be_bytes());
    let workflow = SessionWorkflowId::new(bytes)?;
    let attempt = AttemptId::try_from(Uuid::from_u128(u128::from(id) + 0x40000))?;
    let failure =
        DurableAgentError::from_error(&AgentError::new(AgentErrorKind::Model, "failed paid fold"))?;
    let outcome = if successful {
        Ok(FinishReason::Length)
    } else {
        Err(failure.clone())
    };
    let (compaction, provider) = harness_fold(id, workflow, attempt, outcome)?;
    let close = if successful {
        CompactionClose::Published(Publication::Summary(publication(workflow)?))
    } else {
        CompactionClose::Failed(failure)
    };
    let fold = if successful {
        AttemptFold::CompactionApplied
    } else {
        AttemptFold::CompactionFailed
    };
    Ok(vec![
        LedgerOperation::new(
            compaction
                .operation()
                .append([Phase::Workflow(WorkflowPhase::Closed(close))])?,
        ),
        LedgerOperation::new(
            provider
                .operation()
                .append([Phase::Attempt(AttemptPhase::Folded(fold))])?,
        ),
    ])
}

/// The publication a successful harness fold of `workflow` records.
fn publication(workflow: SessionWorkflowId) -> TestResult<DurableCompactionPublicationEvidence> {
    let digest = Digest::sha256(DigestDomain::Blob, 1, &[b"publication"])?;
    Ok(DurableCompactionPublicationEvidence {
        version: 1,
        workflow_id: workflow,
        source_checkpoint: request(workflow)?.source_checkpoint,
        cut: digest,
        operation: digest,
        successor_history: digest,
        after_measurement: digest,
        after_status: digest,
        after_input_tokens: 1,
    })
}

/// A paid harness fold's workflow `id` and provider attempt `id + 1`, both
/// settled with a summary that finished for `outcome`, or with its failure,
/// and neither closed.
fn harness_fold(
    id: u64,
    workflow: SessionWorkflowId,
    attempt: AttemptId,
    outcome: Result<FinishReason, DurableAgentError>,
) -> TestResult<(LedgerOperation, LedgerOperation)> {
    let request = request(workflow)?;
    let result = outcome.map(|finish| {
        Box::new(ModelResponse::new(
            Vec::new(),
            FinishDetails::new(finish, None),
            None,
            None,
            request.cut,
        ))
    });
    let evidence = match &result {
        Ok(response) => AttemptEvidence::Summary(response.clone()),
        Err(failure) => AttemptEvidence::Failure(failure.clone()),
    };
    let root = ModelOperationRoot::SessionWorkflow(workflow);
    let compaction = Operation::new(
        id,
        &DurableOperationKind::Compaction {
            workflow_id: workflow,
        },
        Request::Workflow(CompactionRequest::Paid(Box::new(request))),
        vec![
            Phase::Workflow(WorkflowPhase::Prepared),
            Phase::Dispatched,
            Phase::Workflow(WorkflowPhase::Settled {
                not_dispatched: false,
                failure: result.err(),
            }),
        ],
    )?;
    let provider = Operation::new(
        id + 1,
        &DurableOperationKind::Provider {
            root,
            attempt_id: attempt,
        },
        Request::Attempt(AttemptRequest::Projection(Box::new(
            crate::runtime::ledger_fixtures::round_projection(root, attempt)?,
        ))),
        vec![
            Phase::Attempt(AttemptPhase::Prepared),
            Phase::Dispatched,
            Phase::Attempt(AttemptPhase::Settled {
                not_dispatched: false,
                evidence,
            }),
        ],
    )?;
    Ok((
        LedgerOperation::new(compaction),
        LedgerOperation::new(provider),
    ))
}

#[test]
fn latest_harness_fold_requires_finalized_compaction_record() -> TestResult {
    let workflow = SessionWorkflowId::try_from([1; 32])?;
    let attempt = AttemptId::try_from(Uuid::from_u128(12))?;
    let (compaction, provider) = harness_fold(1, workflow, attempt, Ok(FinishReason::Length))?;
    let provider = LedgerOperation::new(provider.operation().append([Phase::Attempt(
        AttemptPhase::Folded(AttemptFold::CompactionApplied),
    )])?);
    let ledger = RuntimeOperationLedger::new(Vec::new(), vec![compaction, provider])?;
    assert!(latest_harness_fold(&ledger).is_none());
    let ledger = ledger.advance(
        1,
        [Phase::Workflow(WorkflowPhase::Closed(
            CompactionClose::Published(Publication::Summary(publication(workflow)?)),
        ))],
    )?;
    let (compaction, provider, finish) =
        latest_harness_fold(&ledger).ok_or("finalized pair missing")?;
    assert_eq!(
        (compaction.operation_id(), provider.operation_id(), finish),
        (1, 2, FinishReason::Length)
    );
    Ok(())
}

#[test]
fn tight_instruction_pin() {
    let text = CompactionInstruction::Tight.text();
    assert_eq!(text.len(), 2057);
    assert_eq!(
        plakous_model::sha256_hex(&[text.as_bytes()]),
        "4a2a372567a48ec74ed0c4a272023d179117ada0e8d5e7f0727c813ba38f9b6b"
    );
}
