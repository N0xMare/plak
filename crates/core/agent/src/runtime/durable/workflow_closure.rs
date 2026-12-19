//! The session-workflow compaction rows of the closure table (spec 01 §5.5):
//! a Working head whose open obligations all belong to one admitted
//! compaction, with no open root turn, closes at open in one commit that
//! carries the workflow's `WorkflowSettled` fact. No row redispatches.

use std::sync::Arc;
use std::time::Duration;

use plakous_model::{
    Clock, CompiledProviderConfiguration, EntryId, IdGenerator, LanguageModel, ModelOperationRoot,
    ModelResponse,
};

use super::turn_recovery::recovery_telemetry;
use super::{DecodedCompactionWorkflow, DurableCompactionOperations};
use crate::runtime::checkpoint::candidate::SuccessorFacts;
use crate::runtime::checkpoint::owner::CheckpointOwner;
use crate::runtime::compaction::DurableCompactionRequestRecord;
use crate::runtime::compaction::continuation::with_post_compaction_note;
use crate::runtime::compaction::fold::{build_compaction_success_fold, reconstruct_compaction_cut};
use crate::runtime::compaction::{CompactionCompletionError, DurableCompactionIdentity, residency};
use crate::runtime::continuation::runtime_manifest_error;
use crate::runtime::driver::model_cleanup::ambiguous_compaction_error;
use crate::runtime::feed_views::compaction_failure_error;
use crate::runtime::operation_record::typed::{
    AttemptEvidence, AttemptFold, AttemptPhase, CompactionClose, CompactionRequest, Phase,
    WorkflowPhase,
};
use crate::runtime::operation_record::{OperationClass, compaction_success_lifecycle};
use crate::runtime::terminal::DurableAgentError;
use crate::runtime::{OperationId, PostCompactionNote};
use crate::{
    AgentError, AgentErrorKind, DriverState, DurableOperationKind, RuntimeLifecycle,
    RuntimeWorkingRoot,
};

/// The row a workflow head matches, decided from the ledger alone.
pub(in crate::runtime) struct WorkflowClosure {
    identity: DurableCompactionIdentity,
    operations: DurableCompactionOperations,
    row: WorkflowRow,
}

enum WorkflowRow {
    /// The summary was Prepared (settles with `summary_unsent`) or is
    /// uncertain; the closure commit's evidence carries which.
    Abandon,
    /// The recorded summary, applied through the live fold publication.
    ApplySummary(Box<ModelResponse>),
    /// The live workflow recorded its failure evidence and lost its owner
    /// before the failure publication; that publication is replayed.
    PublishRecordedFailure(Box<AgentError>),
}

/// What a closure's publication needs from the opening agent: the Completed
/// row measures and notes the successor exactly as the live publication does.
pub(in crate::runtime) struct WorkflowClosureRuntime<'a> {
    pub(in crate::runtime) model: Arc<dyn LanguageModel>,
    pub(in crate::runtime) configuration: &'a CompiledProviderConfiguration,
    pub(in crate::runtime) clock: &'a dyn Clock,
    pub(in crate::runtime) authority_timeout: Duration,
    /// The opening agent's post-compaction note, applied as live publication
    /// applies it.
    pub(in crate::runtime) post_compaction_note: Option<&'a PostCompactionNote>,
    pub(in crate::runtime) ids: &'a dyn IdGenerator,
}

fn integrity(message: &'static str) -> AgentError {
    AgentError::new(AgentErrorKind::Session, message)
}

/// A paid workflow has exactly one matching pair. An offline fold has no
/// dispatch to recover, and is never mistaken for a paid attempt.
pub(in crate::runtime) fn decode_compaction_operations(
    head: &DriverState,
    identity: DurableCompactionIdentity,
) -> Result<DecodedCompactionWorkflow, AgentError> {
    let root = ModelOperationRoot::SessionWorkflow(identity.workflow_id);
    let mut compaction = None;
    let mut provider = None;
    for record in head.ledger().operations() {
        match record.kind() {
            DurableOperationKind::Compaction { workflow_id }
                if *workflow_id == identity.workflow_id =>
            {
                if compaction.replace(record).is_some() {
                    return Err(integrity(
                        "compaction recovery ledger contains duplicate workflow operations",
                    ));
                }
            }
            DurableOperationKind::Provider {
                root: bound,
                attempt_id,
            } if *bound == root
                && (*attempt_id != identity.attempt_id || provider.replace(record).is_some()) =>
            {
                return Err(integrity(
                    "compaction recovery provider scope is duplicated or contradictory",
                ));
            }
            _ => {}
        }
    }
    let record = compaction.ok_or_else(|| integrity("compaction recovery operation is absent"))?;
    let compaction = OperationId(record.operation_id());
    let workflow_request = record
        .operation()
        .as_workflow()
        .map(|workflow| &workflow.request)
        .filter(|request| request.admits(identity.workflow_id));
    let request = match workflow_request {
        Some(CompactionRequest::Paid(request)) => DurableCompactionRequestRecord::clone(request),
        offline => {
            if provider.is_some() {
                return Err(integrity("offline compaction has a provider attempt"));
            }
            match offline {
                Some(CompactionRequest::Residency(offline)) => {
                    if offline.source_session != identity.source.session_id
                        || offline.source_branch != identity.source.branch_id
                        || offline.source_checkpoint != identity.source.checkpoint_id
                        || DurableCompactionIdentity::new(&offline.operation_id, identity.source)?
                            .workflow_id
                            != identity.workflow_id
                        || !residency::record::is_publication(record, identity.workflow_id)
                    {
                        return Err(integrity("image residency publication records disagree"));
                    }
                }
                Some(CompactionRequest::Placeholders(offline)) => {
                    if !((offline.version == 1 && offline.replaced_results > 0)
                        || (offline.version == 2
                            && offline.replaced_results == 0
                            && offline.replaced_bytes == 0))
                        || offline.workflow_id != identity.workflow_id
                    {
                        return Err(integrity("placeholders request encoding is not canonical"));
                    }
                }
                Some(CompactionRequest::Paid(_)) | None => {
                    return Err(integrity(
                        "compaction recovery request is not reconstructive",
                    ));
                }
            }
            return Ok(DecodedCompactionWorkflow::OfflinePlaceholders {
                compaction,
                resolved: record.is_folded(),
            });
        }
    };
    let provider = provider.ok_or_else(|| integrity("compaction provider operation is absent"))?;
    let prepared = provider
        .prepared()
        .ok_or_else(|| integrity("prepared compaction recovery call is not reconstructive"))?;
    if !matches!(request.version, 2 | 3)
        || request.workflow_id != identity.workflow_id
        || request.source() != identity.source
        || request.request.metadata().root() != root
        || request.request.metadata().attempt_id() != identity.attempt_id
        || prepared.projection().operation_root() != root
        || prepared.projection().attempt_id() != identity.attempt_id
        || prepared.projection().request() != request.request.identity()
        || prepared.projection().model_input() != request.request.model_input_identity()
    {
        return Err(integrity(
            "compaction recovery request, prepared call, and provider root disagree",
        ));
    }
    Ok(DecodedCompactionWorkflow::Paid(Box::new(
        DurableCompactionOperations {
            compaction,
            provider: OperationId(provider.operation_id()),
            request,
            prepared,
        },
    )))
}

pub(in crate::runtime) fn decode_paid_compaction_operations(
    head: &DriverState,
    identity: DurableCompactionIdentity,
) -> Result<DurableCompactionOperations, AgentError> {
    match decode_compaction_operations(head, identity)? {
        DecodedCompactionWorkflow::Paid(operations) => Ok(*operations),
        DecodedCompactionWorkflow::OfflinePlaceholders {
            compaction,
            resolved,
        } => Err(AgentError::new(
            AgentErrorKind::Session,
            format!(
                "offline compaction operation {} has no provider outcome (finalized: {resolved})",
                compaction.0
            ),
        )),
    }
}

/// The workflow row for this head: `None` when the head is not a session
/// workflow's, an error (typed integrity) for workflow debt no row admits.
pub(in crate::runtime) fn workflow_compaction_closure(
    head: &DriverState,
) -> Result<Option<WorkflowClosure>, AgentError> {
    let RuntimeLifecycle::Working {
        root: RuntimeWorkingRoot::SessionWorkflow(workflow_id),
        ..
    } = head.lifecycle()
    else {
        return Ok(None);
    };
    let ledger = head.ledger();
    let request = ledger
        .operations()
        .into_iter()
        .find(|record| {
            matches!(record.kind(), DurableOperationKind::Compaction { workflow_id: candidate }
                if candidate == workflow_id)
        })
        .ok_or_else(|| integrity("an admitted session workflow has no compaction record"))
        .and_then(|record| {
            match record
                .operation()
                .as_workflow()
                .map(|workflow| &workflow.request)
            {
                Some(CompactionRequest::Paid(request)) if request.workflow_id == *workflow_id => {
                    Ok(DurableCompactionRequestRecord::clone(request))
                }
                _ => Err(integrity(
                    "a working session workflow is not a paid compaction",
                )),
            }
        })?;
    if request.turn_fence {
        return Ok(None);
    }
    let identity = DurableCompactionIdentity::new(&request.operation_id, request.source())?;
    if identity.workflow_id != *workflow_id {
        return Err(integrity(
            "a compaction request names another workflow identity",
        ));
    }
    let operations = decode_paid_compaction_operations(head, identity)?;
    if operations.request.version < 3 {
        reconstruct_compaction_cut(head, identity, &operations.request)?;
    }
    let pair = [operations.compaction.0, operations.provider.0];
    if ledger
        .operations()
        .into_iter()
        .any(|record| !pair.contains(&record.operation_id()) && !record.is_folded())
    {
        return Err(integrity("a working session workflow carries foreign debt"));
    }
    let operation = |operation: u64| {
        ledger
            .operation(operation)
            .ok_or_else(|| integrity("a compaction record disappeared"))
    };
    let compaction = operation(operations.compaction.0)?;
    let provider = operation(operations.provider.0)?;
    let open = |record: &crate::runtime::LedgerOperation| {
        matches!(
            record.class(),
            OperationClass::Prepared | OperationClass::Dispatched | OperationClass::Unresolved
        )
    };
    let settled =
        |record: &crate::runtime::LedgerOperation| record.class() == OperationClass::Settled;
    let workflow_settlement = compaction
        .operation()
        .as_workflow()
        .and_then(crate::runtime::operation_record::typed::WorkflowOp::settlement);
    let summary_settlement = provider
        .operation()
        .as_attempt()
        .and_then(|attempt| attempt.settlement());
    let row = match (workflow_settlement, summary_settlement) {
        (Some((_, failure)), Some(_))
            if settled(compaction)
                && settled(provider)
                && head.id() == identity.failure_evidence_checkpoint =>
        {
            let Some(failure) = failure else {
                return Err(integrity(
                    "compaction failure evidence is not reconstructive",
                ));
            };
            WorkflowRow::PublishRecordedFailure(Box::new(compaction_failure_error(failure)?))
        }
        (Some((false, None)), Some((false, summary)))
            if settled(compaction)
                && settled(provider)
                && head.id() == identity.completed_checkpoint =>
        {
            match summary {
                AttemptEvidence::Summary(response) => WorkflowRow::ApplySummary(response.clone()),
                _ => {
                    return Err(integrity("a completed compaction summary does not decode"));
                }
            }
        }
        _ if open(compaction) && open(provider) => WorkflowRow::Abandon,
        _ => {
            return Err(integrity(
                "a working session workflow has a shape no closure row admits",
            ));
        }
    };
    Ok(Some(WorkflowClosure {
        identity,
        operations,
        row,
    }))
}

pub(in crate::runtime) async fn publish_workflow_closure(
    owner: &mut CheckpointOwner,
    closure: WorkflowClosure,
    runtime: WorkflowClosureRuntime<'_>,
) -> Result<(), AgentError> {
    let WorkflowClosure {
        identity,
        operations:
            DurableCompactionOperations {
                compaction,
                provider,
                request,
                prepared,
            },
        row,
    } = closure;
    let source = owner.checkpoint();
    let telemetry = recovery_telemetry(&source)?;
    let failure = match row {
        WorkflowRow::Abandon => None,
        WorkflowRow::PublishRecordedFailure(error) => Some(*error),
        WorkflowRow::ApplySummary(response) => {
            let successor = build_compaction_success_fold(
                &source,
                identity,
                compaction,
                provider,
                &request,
                &prepared,
                &response,
                runtime.model,
                runtime.configuration,
                runtime.clock,
                runtime.authority_timeout,
            )
            .await
            .and_then(|fold| {
                let history = with_post_compaction_note(
                    fold.history,
                    source.canonical().history(),
                    runtime.post_compaction_note,
                    || {
                        EntryId::generate(runtime.clock, runtime.ids)
                            .map_err(|error| AgentError::from_identity(&error))
                    },
                )
                .map_err(CompactionCompletionError::semantic)?;
                Ok(SuccessorFacts {
                    checkpoint_id: identity.success_checkpoint,
                    lifecycle: compaction_success_lifecycle(&fold.ledger)
                        .map_err(CompactionCompletionError::semantic)?,
                    history,
                    ledger: fold.ledger,
                    jobs: source.jobs().clone(),
                    named_state: source.named_state().clone(),
                    context: fold.context,
                    family: None,
                })
            });
            match successor {
                Ok(facts) => {
                    owner.publish(facts, &telemetry).await?;
                    return Ok(());
                }
                // An authority or measurement fault fences this open; the
                // head stays Working and the next open replays the row.
                Err(CompactionCompletionError::RecoveryRequired(error)) => return Err(error),
                // The recorded summary fails the live publication's own
                // checks: it settles `Failed` exactly as it would have live.
                Err(CompactionCompletionError::Semantic(error)) => Some(error),
            }
        }
    };
    if source.canonical().history().identity() != request.source_history {
        return Err(ambiguous_compaction_error(
            "compaction recovery lost its semantic source",
        ));
    }
    let (checkpoint_id, error) = match failure {
        Some(error) => (identity.failure_checkpoint, error),
        None => (
            identity.abandonment_evidence_checkpoint,
            AgentError::new(
                AgentErrorKind::Cancelled,
                "ambiguous compaction was deliberately abandoned by the caller",
            ),
        ),
    };
    let failure = DurableAgentError::from_error(&error)?;
    let abandoned = checkpoint_id == identity.abandonment_evidence_checkpoint;
    let mut ledger = source.ledger().clone();
    for operation in [compaction, provider] {
        let record = ledger
            .operation(operation.0)
            .ok_or_else(|| integrity("a compaction record disappeared"))?;
        let not_dispatched = match record.class() {
            OperationClass::Prepared => Some(true),
            OperationClass::Dispatched | OperationClass::Unresolved => Some(false),
            // A failed fold does not replace the provider's recorded outcome.
            OperationClass::Settled => None,
            _ => return Err(integrity("a compaction record cannot be settled")),
        };
        let phases = if operation == provider {
            // An abandoned summary keeps what it recorded, as a failed one
            // does; only the workflow's close says it was abandoned.
            let fold = if abandoned {
                AttemptFold::Kept
            } else {
                AttemptFold::CompactionFailed
            };
            not_dispatched
                .map(|not_dispatched| AttemptPhase::Settled {
                    not_dispatched,
                    evidence: AttemptEvidence::Failure(failure.clone()),
                })
                .into_iter()
                .chain([AttemptPhase::Folded(fold)])
                .map(Phase::Attempt)
                .collect::<Vec<_>>()
        } else {
            let close = if abandoned {
                CompactionClose::Abandoned
            } else {
                CompactionClose::Failed(failure.clone())
            };
            // A settled workflow keeps its settlement; the close records
            // the failure that replaces it.
            let settle = not_dispatched.map(|not_dispatched| WorkflowPhase::Settled {
                not_dispatched,
                failure: Some(failure.clone()),
            });
            settle
                .into_iter()
                .chain([WorkflowPhase::Closed(close)])
                .map(Phase::Workflow)
                .collect()
        };
        ledger = ledger
            .advance(operation.0, phases)
            .map_err(runtime_manifest_error)?;
    }
    owner
        .publish(
            SuccessorFacts {
                checkpoint_id,
                lifecycle: RuntimeLifecycle::Quiescent,
                history: source.canonical().history().clone(),
                ledger,
                jobs: source.jobs().clone(),
                named_state: source.named_state().clone(),
                context: source.canonical().context().retained_for_exact_resume(),
                family: source.provider_state().cloned(),
            },
            &telemetry,
        )
        .await?;
    Ok(())
}
