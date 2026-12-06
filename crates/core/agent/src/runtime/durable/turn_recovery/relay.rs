use std::sync::Arc;
use std::time::Duration;

use plakous_model::{
    CancellationToken, Clock, LanguageModel, ModelErrorKind, ModelJournalRecovery,
    PreparedCallRecord, WorkingProjection,
};

use super::{AbandonedRoot, DecisionBarrier, RootClosure, replay};
use crate::runtime::checkpoint::identity::deterministic_checkpoint_id;
use crate::runtime::checkpoint::io::{StorePhase, store_call};
use crate::runtime::continuation::{runtime_component, runtime_manifest_error};
use crate::runtime::durable::RecoveryPublicationOwner;
use crate::runtime::durable::workflow_closure::WorkflowClosureBranch;
use crate::runtime::operation_record::{
    FailTurnShape, ProviderAttemptResult, ProviderOutcome, RoundDecision, recorded_relay_locator,
    working_lifecycle,
};
use crate::runtime::round_classification::{
    HostedRoundDisposition, RoundClassificationError, RoundClassificationInput, classify_round,
    output_limit_retry_eligible, round_failure_action,
};
use crate::runtime::terminal::DurableAgentError;
use crate::runtime::{
    AbandonedTurnClaim, DurableActorCommandEffect, DurableCommandEnvelope, OperationId,
};
use crate::{
    AgentError, BranchHead, CheckpointObjectBundle, DurableOperationKind, DurableOperationState,
    DurableOperationTransition, RuntimeCheckpoint, RuntimeComponentKind, SessionStoreError,
};

pub(super) const UNCLAIMED: &[u8] = br#"["plakous-agent/relay-consumed-unclaimed-v1",null]"#;

pub(in crate::runtime) async fn recover_relay_round(
    branch: WorkflowClosureBranch<'_>,
    closure: &RootClosure,
    model: Arc<dyn LanguageModel>,
    clock: &dyn Clock,
    barrier: DecisionBarrier,
    interrupt: &CancellationToken,
) -> Result<Option<(Arc<RuntimeCheckpoint>, CheckpointObjectBundle, BranchHead)>, AgentError> {
    let mut owner = RecoveryPublicationOwner {
        store: branch.store,
        store_timeout: branch.store_timeout,
        lease: branch.lease,
        head: branch.head,
        checkpoint: branch.checkpoint,
        bundle: branch.bundle,
    };
    let RootClosure::Abandon {
        fold,
        claim: AbandonedTurnClaim::ModelRequest,
    } = closure
    else {
        return Ok(None);
    };
    if !matches!(fold.root, AbandonedRoot::Dispatched) {
        return Ok(None);
    }
    let checkpoint = Arc::clone(&owner.checkpoint);
    let manifest = checkpoint.manifest();
    let ledger = manifest.ledger();
    let Some(record) = replay::newest_round(ledger, fold.turn_id)
        .filter(|record| matches!(record.state(), DurableOperationState::Dispatched))
    else {
        return Ok(None);
    };
    let Some((locator, mut budgets, over_budget)) = recorded_relay_locator(record)? else {
        return Ok(None);
    };
    let now = clock.now();
    let now_ms = now
        .seconds()
        .saturating_mul(1000)
        .saturating_add(u64::from(now.nanoseconds() / 1_000_000));
    let remaining = Duration::from_millis(locator.deadline_unix_ms.saturating_sub(now_ms));
    if remaining.is_zero()
        || remaining > Duration::from_secs(20 * 60)
        || matches!(
            barrier,
            DecisionBarrier::Close(crate::runtime::AbandonmentCause::Interrupted)
        )
        || interrupt.is_cancelled()
    {
        return Ok(None);
    }
    let mut steering = Vec::new();
    for command in ledger.operations() {
        if !super::controls::same_turn_control(ledger, command, fold.turn_id) {
            continue;
        }
        let Ok(envelope) =
            serde_json::from_slice::<DurableCommandEnvelope>(command.request().bytes())
        else {
            continue;
        };
        match envelope.effect {
            DurableActorCommandEffect::CancelRequested | DurableActorCommandEffect::Shutdown => {
                return Ok(None);
            }
            DurableActorCommandEffect::SteerQueued { .. }
                if !matches!(command.state(), DurableOperationState::Finalized(_)) =>
            {
                steering.push(OperationId(command.operation_id()));
            }
            _ => {}
        }
    }
    let prepared: PreparedCallRecord = serde_json::from_slice(record.request().bytes())
        .map_err(|_| AgentError::from_store(SessionStoreError::corrupt()))?;
    let projection = prepared.projection().clone();
    if !matches!(record.kind(), DurableOperationKind::Provider { root, attempt_id }
        if *root == projection.operation_root() && *attempt_id == projection.attempt_id())
    {
        return Err(AgentError::from_store(SessionStoreError::corrupt()));
    }
    let content_retry = model.content_filter_retry_instruction().is_some();
    let cancellation = CancellationToken::new();
    let deadline = crate::executor::sleep(remaining);
    tokio::pin!(deadline);
    let mut recovery = model.recover_round(prepared, locator, cancellation.clone());
    // Keep the same branch fence during the attachment. Renew instead of
    // waiting through the original owner's stale lease deadline.
    let interval = Duration::from_secs(owner.lease.lease_seconds().get()) / 3;
    let recovered = loop {
        let renewal = store_call(
            StorePhase::Renew,
            owner.store_timeout,
            owner.store.renew(owner.lease.clone()),
        );
        let lease = tokio::select! {
            biased;
            () = interrupt.cancelled() => break ModelJournalRecovery::Unknown,
            () = &mut deadline => break ModelJournalRecovery::Unknown,
            result = renewal => match result {
                Ok(lease) => lease,
                Err(_) => break ModelJournalRecovery::Unknown,
            },
        };
        *owner.lease = lease;
        let ready = tokio::select! {
            biased;
            () = interrupt.cancelled() => ModelJournalRecovery::Unknown,
            () = &mut deadline => ModelJournalRecovery::Unknown,
            () = crate::executor::sleep(interval) => continue,
            result = &mut recovery => result,
        };
        break ready;
    };
    cancellation.cancel();
    drop(recovery);
    let failure_decision = |error: &AgentError, terminal: DurableAgentError| match error
        .model_kind()
    {
        Some(ModelErrorKind::OutputLimit)
            if output_limit_retry_eligible(
                error.model_kind(),
                budgets.output_limit_retry_taken,
                over_budget,
            ) =>
        {
            RoundDecision::RetryOutputLimit
        }
        Some(ModelErrorKind::ContentFilteredIncomplete)
            if content_retry && !budgets.content_filter_retry_spent =>
        {
            RoundDecision::RetryContentFilter
        }
        Some(ModelErrorKind::ContextLimit) if !budgets.overflow_recovery_taken && !over_budget => {
            RoundDecision::OverflowFold
        }
        _ => RoundDecision::FailTurn(FailTurnShape {
            failure: terminal,
            prompt_withheld: false,
            remedy: None,
        }),
    };
    let state = match recovered {
        ModelJournalRecovery::Unknown => return Ok(None),
        ModelJournalRecovery::Unclaimed => {
            if record
                .transitions()
                .iter()
                .filter(|transition| {
                    matches!(transition.state(), DurableOperationState::Dispatched)
                })
                .any(|transition| {
                    transition.relay_transmission().is_none()
                        || transition.relay_retry().is_some_and(|retry| {
                            retry != plakous_model::ModelDispatchRetry::ProvenUnsent
                        })
                })
            {
                return Ok(None);
            }
            DurableOperationState::ProvenNotDispatched(runtime_component(
                RuntimeComponentKind::Operation,
                UNCLAIMED.to_vec(),
            )?)
        }
        ModelJournalRecovery::Response(response, usage) => {
            let usage = response.usage().or(usage);
            if response.plan_digest() != projection.plan()
                || response.validate_for_commit().is_err()
                || response
                    .validate_output_format(manifest.canonical().stable_prefix().output().format())
                    .is_err()
            {
                return Ok(None);
            }
            let history = plakous_model::ConversationView::from_shared(
                manifest.canonical().history().clone(),
                WorkingProjection::default(),
            );
            let classification = classify_round(RoundClassificationInput {
                response: &response,
                history: &history,
                over_budget,
                wire_output_limit: projection
                    .output_limit()
                    .map(plakous_model::PreparedOutputLimit::tokens),
            });
            let (decision, result) = match classification {
                Ok(HostedRoundDisposition::CustomerToolsRequested(_)) => (
                    RoundDecision::ToolBatch,
                    ProviderAttemptResult::Response(*response),
                ),
                Ok(HostedRoundDisposition::Terminal) if steering.is_empty() => (
                    RoundDecision::Terminal,
                    ProviderAttemptResult::Response(*response),
                ),
                Ok(
                    HostedRoundDisposition::ServerPaused
                    | HostedRoundDisposition::AssistantContinuation
                    | HostedRoundDisposition::Terminal,
                ) => (
                    RoundDecision::Continue,
                    ProviderAttemptResult::Response(*response),
                ),
                Err(error) => {
                    let retryable = round_failure_action(&error).retry_output_limit;
                    let error = match error {
                        RoundClassificationError::InvalidCalls(error)
                        | RoundClassificationError::IncompleteOutput(error)
                        | RoundClassificationError::NonRetryableOutput(error)
                        | RoundClassificationError::InvalidDisposition(error) => {
                            AgentError::from_model(error)
                        }
                        RoundClassificationError::RoundLimit => AgentError::new(
                            crate::AgentErrorKind::RoundLimit,
                            "logical turn exceeded its model-operation limit",
                        ),
                    };
                    let failure = DurableAgentError::from_error(&error)?;
                    let decision = if retryable
                        && output_limit_retry_eligible(
                            error.model_kind(),
                            budgets.output_limit_retry_taken,
                            over_budget,
                        ) {
                        budgets.output_limit_retry_taken = true;
                        RoundDecision::RetryOutputLimit
                    } else {
                        RoundDecision::FailTurn(FailTurnShape {
                            failure: failure.clone(),
                            prompt_withheld: false,
                            remedy: None,
                        })
                    };
                    (decision, ProviderAttemptResult::Failure(failure))
                }
            };
            DurableOperationState::Completed(
                ProviderOutcome {
                    result,
                    usage,
                    decision,
                    budgets,
                    steering,
                }
                .component()?,
            )
        }
        ModelJournalRecovery::Failure(mut error, usage) => {
            if let Some(limit) = projection.output_limit() {
                error.fill_missing_wire_output_limit(limit.tokens());
            }
            let error = AgentError::from_model(*error);
            if error.kind() == crate::AgentErrorKind::OutcomeUnknown {
                return Ok(None);
            }
            let failure = DurableAgentError::from_error(&error)?;
            let decision = failure_decision(&error, failure.clone());
            match decision {
                RoundDecision::RetryOutputLimit => budgets.output_limit_retry_taken = true,
                RoundDecision::RetryContentFilter => {
                    budgets.content_filter_retry_spent = true;
                    budgets.model_rounds = budgets.model_rounds.saturating_sub(1);
                }
                RoundDecision::OverflowFold => budgets.overflow_recovery_taken = true,
                _ => {}
            }
            DurableOperationState::Completed(
                ProviderOutcome {
                    result: ProviderAttemptResult::Failure(failure),
                    usage,
                    decision,
                    budgets,
                    steering,
                }
                .component()?,
            )
        }
    };
    let checkpoint_id = deterministic_checkpoint_id(owner.lease.owner(), 1)?;
    let ledger = ledger
        .transition_operation(
            record.operation_id(),
            DurableOperationTransition::new(checkpoint_id, state),
        )
        .map_err(runtime_manifest_error)?;
    let lifecycle = working_lifecycle(fold.turn_id, &ledger)?;
    owner
        .publish(
            checkpoint_id,
            lifecycle,
            manifest.canonical().history().clone(),
            ledger,
            manifest.canonical().context().retained_for_exact_resume(),
            manifest.family_artifact().cloned(),
        )
        .await?;
    Ok(Some((owner.checkpoint, owner.bundle, owner.head)))
}
