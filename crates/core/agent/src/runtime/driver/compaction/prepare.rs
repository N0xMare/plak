//! Selecting and preparing the one paid compaction request of a pass.

use super::{
    CompactionAttempt, CompactionDetail, CompactionPhase, MeasuredSource, PreparedCompaction,
};
use crate::runtime::OperationId;
use crate::runtime::admission::validate_configuration_runtime_authority;
use crate::runtime::compaction::fold::compact_diagnostic;
use crate::runtime::compaction::instruction::CompactionInstruction;
use crate::runtime::compaction::record::compaction_operation_component;
use crate::runtime::compaction::request::{
    compact_runtime_endpoint_error, compact_runtime_endpoint_rejected, compaction_recency_ceiling,
    harness_compaction_input, harness_compaction_prefix, native_compaction_dispatch_prefix,
};
use crate::runtime::compaction::{
    DurableCompactionIdentity, DurableCompactionRequestRecord, ExactCompactionRuntime,
};
use crate::runtime::context::pending_user_segment;
use crate::runtime::continuation::{runtime_component, runtime_manifest_error};
use crate::runtime::driver::Driver;
use crate::runtime::driver::operations::transition_admission;
use crate::runtime::operation_record::working_lifecycle_for_root;
use crate::{
    AgentCompactSessionOutcome, AgentError, AgentErrorKind, AgentSessionEndpointError,
    CheckpointId, DurableOperationKind, DurableOperationRecord, DurableOperationState,
    DurableOperationTransition, RuntimeComponentKind, StoreAdmission,
};
use plakous_model::{
    ContextHistoryPlan, ModelCacheAffinity, ModelError, ModelErrorKind, ModelErrorPhase,
    ModelOperationRoot, ModelPreparationContext, ModelPreparationError, ModelRequest,
    PreparedCallRecord, ProviderCallRecoveryLocator, ProviderCallRecoveryLocatorStage,
    RequestMetadata, SemanticCompactionCut, ValidatedRequestPlan, ValidationMode,
};
use std::sync::Arc;

impl Driver {
    /// Selects the paid request for this pass: the native facet over the whole
    /// source, or a semantic summary of the sealed cut.
    pub(super) async fn select_compaction_request(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
        committed_detail: &mut CompactionDetail,
    ) -> Result<CompactionPhase, AgentSessionEndpointError> {
        let identity = attempt.identity;
        let prefix = measured.checkpoint.manifest().canonical().stable_prefix();
        let (prefix, input, cut_identity) = if measured.native {
            let prefix = native_compaction_dispatch_prefix(prefix)
                .map_err(|error| compact_runtime_endpoint_error(&error))?;
            (
                prefix,
                measured.projection.clone(),
                measured.projection.identity(),
            )
        } else {
            let Some(cut) = self
                .harness_compaction_cut(attempt, runtime, measured)
                .await?
            else {
                return self
                    .compaction_source_placeholders(attempt, runtime, measured, committed_detail)
                    .await
                    .map(CompactionPhase::Done);
            };
            let prefix = harness_compaction_prefix(
                prefix,
                runtime.provider_configuration.selected_identity(),
                runtime.provider_configuration.effective_identity(),
            )
            .map_err(|error| compact_runtime_endpoint_error(&error))?;
            let instruction =
                CompactionInstruction::for_ledger(measured.checkpoint.manifest().ledger());
            let input =
                harness_compaction_input(&cut, identity.workflow_id, instruction, !measured.fits)
                    .map_err(|error| compact_runtime_endpoint_error(&error))?;
            (prefix, input, cut.identity())
        };
        let request = ModelRequest::from_parts(
            prefix,
            input,
            RequestMetadata::for_session_workflow(
                self.run_id,
                identity.workflow_id,
                identity.attempt_id,
                runtime.clock.now(),
            ),
        )
        .map_err(compact_runtime_endpoint_rejected)?;
        self.prepare_compaction_dispatch(
            attempt,
            runtime,
            measured,
            request,
            cut_identity,
            committed_detail,
        )
        .await
    }

    /// A missing cut or an oversized retained tail leaves only the free rung.
    async fn harness_compaction_cut(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
    ) -> Result<Option<SemanticCompactionCut>, AgentSessionEndpointError> {
        let identity = attempt.identity;
        let plan = ContextHistoryPlan::for_semantic_compaction(
            &measured.projection,
            compaction_recency_ceiling(&runtime.provider_configuration),
        )
        .map_err(compact_runtime_endpoint_rejected)?;
        let cut = match SemanticCompactionCut::seal(&measured.projection, &plan) {
            Ok(cut) => cut,
            Err(plakous_model::SemanticCompactionCutError::NoEligibleSelectedPrefix) => {
                return Ok(None);
            }
            Err(error) => return Err(compact_runtime_endpoint_rejected(error)),
        };
        // A source that fits always has a tail that fits. When it does not,
        // a retained tail that cannot fit on its own means no summary can
        // make a fitting successor, so paying for one is waste: the free
        // rung runs instead, exactly as when nothing older is foldable.
        // At the idle fence the successor must also hold the pending
        // prompt, so a pending prompt that does not fit beside the source
        // runs the gate with that prompt after the tail.
        let pending_segment = if measured.scheduled_pending_qualified {
            attempt
                .request
                .pending_user_input
                .as_ref()
                .map(|input| pending_user_segment(&measured.checkpoint, input))
                .transpose()?
        } else {
            None
        };
        if (!measured.fits || pending_segment.is_some())
            && self
                .retained_tail_cannot_fit(
                    runtime,
                    measured.checkpoint.manifest().canonical().stable_prefix(),
                    &cut,
                    pending_segment,
                    identity,
                    measured.cache_affinity.clone(),
                )
                .await
        {
            return Ok(None);
        }
        Ok(Some(cut))
    }

    /// The free placeholder rung over this pass's measured source.
    pub(super) async fn compaction_source_placeholders(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        Box::pin(self.clip_oversized_result(
            attempt.active,
            attempt.origin,
            runtime,
            attempt.identity,
            &attempt.request.operation_id,
            measured.harness_plan,
            &mut committed_detail.no_eligible_detail,
        ))
        .await
    }

    /// Validates, authorizes and prepares the selected request. Preparation
    /// creates the workflow's sole dispatch capability; nothing is persisted yet.
    async fn prepare_compaction_dispatch(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
        compaction_request: ModelRequest,
        cut_identity: plakous_model::Digest,
        committed_detail: &mut CompactionDetail,
    ) -> Result<CompactionPhase, AgentSessionEndpointError> {
        let descriptor = runtime
            .provider_configuration
            .effective()
            .descriptor()
            .clone();
        let validated = descriptor
            .validate_request(compaction_request.clone(), ValidationMode::Strict)
            .map_err(ModelError::from)
            .map_err(|error| self.compact_preparation_endpoint_error(error))?;
        let preparation = self
            .compaction_preparation_context(
                runtime,
                &descriptor,
                &validated,
                measured.cache_affinity.clone(),
                measured.native,
            )
            .await?;
        let prepared = match Arc::clone(&runtime.model).prepare_call(validated.clone(), preparation)
        {
            Ok(prepared) => prepared,
            Err(error) => {
                return Ok(CompactionPhase::Done(
                    self.compaction_preparation_unavailable(
                        attempt,
                        runtime,
                        measured,
                        error,
                        committed_detail,
                    )
                    .await?,
                ));
            }
        };
        Ok(CompactionPhase::Next(Box::new(PreparedCompaction {
            request: compaction_request,
            cut_identity,
            validated,
            prepared,
        })))
    }

    async fn compaction_preparation_context(
        &mut self,
        runtime: &ExactCompactionRuntime,
        descriptor: &plakous_model::ResolvedModelDescriptor,
        validated: &ValidatedRequestPlan,
        cache_affinity: ModelCacheAffinity,
        native: bool,
    ) -> Result<ModelPreparationContext, AgentSessionEndpointError> {
        descriptor
            .preflight_context_admission_requirement(
                validated.request().context_admission_requirement(),
            )
            .map_err(ModelPreparationError::from)
            .map_err(ModelError::from)
            .map_err(|error| self.compact_preparation_endpoint_error(error))?;
        let prepared_at = runtime.clock.now();
        let (authority, prepared_at) = self
            .request_authority(Arc::clone(&runtime.model), prepared_at)
            .await
            .map_err(|error| compact_runtime_endpoint_error(&error))?;
        validate_configuration_runtime_authority(
            &runtime.provider_configuration,
            descriptor,
            &authority,
            prepared_at,
        )
        .map_err(ModelError::from)
        .map_err(|error| self.compact_preparation_endpoint_error(error))?;
        // Paid dispatch shares the branch's cache affinity with ordinary turns.
        let preparation = ModelPreparationContext::new(authority, prepared_at)
            .with_required_input_bound()
            .with_request_anchor(self.request_anchor.clone())
            .with_cache_affinity(cache_affinity);
        let mut preparation = self.with_completed_history_prefix(validated, preparation);
        if native {
            let (artifact, _) = self
                .active_model_preparation_state()
                .map_err(|error| compact_runtime_endpoint_error(&error))?;
            if let Some(artifact) = artifact {
                preparation = preparation.with_active_family_artifact(artifact);
            }
        }
        Ok(preparation)
    }

    async fn compaction_preparation_unavailable(
        &mut self,
        attempt: &CompactionAttempt<'_>,
        runtime: &ExactCompactionRuntime,
        measured: &MeasuredSource,
        error: ModelPreparationError,
        committed_detail: &mut CompactionDetail,
    ) -> Result<AgentCompactSessionOutcome, AgentSessionEndpointError> {
        let error = self.project_model_error(ModelError::from(error), ModelErrorPhase::Preparation);
        let rung = if measured.native {
            "native facet"
        } else {
            "harness summary"
        };
        let preparation_refusal =
            format!("{rung} preparation failed: {}", compact_diagnostic(&error));
        committed_detail.diagnostic = Some(preparation_refusal.clone());
        self.compaction_source_placeholders(attempt, runtime, measured, committed_detail)
            .await
            .and_then(|outcome| match outcome {
                // Placeholders could not act either; report the original
                // preparation failure rather than inventing a range
                // outcome for a rung that never got to run.
                AgentCompactSessionOutcome::NoEligibleRange => {
                    committed_detail.exhausted = true;
                    let guidance = if error.model_kind() != Some(ModelErrorKind::ContextLimit) {
                        ""
                    } else if attempt.origin.is_turn_fence() {
                        "; summary request exceeds capacity; no summary was dispatched and the source is unchanged; start a new session or fork with a handoff"
                    } else {
                        "; compaction cannot proceed within capacity; no summary was dispatched and the source is unchanged; when the session runs out of headroom, start a new session or fork with a handoff"
                    };
                    let offline_detail = committed_detail.no_eligible_detail
                        .unwrap_or("no qualifying offline successor");
                    let reason = format!("{preparation_refusal}; {offline_detail}{guidance}");
                    committed_detail.diagnostic = Some(reason.clone());
                    Err(compact_runtime_endpoint_rejected(reason))
                }
                outcome => Ok(outcome),
            })
    }

    pub(super) async fn prepare_compaction_operations(
        &mut self,
        identity: DurableCompactionIdentity,
        request_record: &DurableCompactionRequestRecord,
        prepared_record: &PreparedCallRecord,
    ) -> Result<(OperationId, OperationId), AgentError> {
        let compaction_operation = self.take_operation_id()?;
        let provider_operation = self.take_operation_id()?;
        let compaction_request = compaction_operation_component(request_record)?;
        let provider_request = compaction_operation_component(prepared_record)?;
        let mut ledger = self.authority.checkpoint().manifest().ledger().clone();
        for record in [
            DurableOperationRecord::new(
                compaction_operation.0,
                DurableOperationKind::Compaction {
                    workflow_id: identity.workflow_id,
                },
                compaction_request,
                vec![DurableOperationTransition::new(
                    identity.prepared_checkpoint,
                    DurableOperationState::Prepared,
                )],
            ),
            DurableOperationRecord::new(
                provider_operation.0,
                DurableOperationKind::Provider {
                    root: ModelOperationRoot::SessionWorkflow(identity.workflow_id),
                    attempt_id: identity.attempt_id,
                },
                provider_request,
                vec![DurableOperationTransition::new(
                    identity.prepared_checkpoint,
                    DurableOperationState::Prepared,
                )],
            ),
        ] {
            ledger = ledger
                .append_operation(record.map_err(runtime_manifest_error)?)
                .map_err(runtime_manifest_error)?;
        }
        let lifecycle = working_lifecycle_for_root(
            ModelOperationRoot::SessionWorkflow(identity.workflow_id),
            &ledger,
        )?;
        self.publish_ledger(
            StoreAdmission::Ordinary,
            identity.prepared_checkpoint,
            lifecycle,
            ledger,
        )
        .await?;
        Ok((compaction_operation, provider_operation))
    }

    pub(super) async fn persist_compaction_locator(
        &mut self,
        identity: DurableCompactionIdentity,
        provider_operation: OperationId,
        checkpoint_id: CheckpointId,
        locator: &ProviderCallRecoveryLocator,
        expected_stage: ProviderCallRecoveryLocatorStage,
    ) -> Result<(), AgentError> {
        if locator.availability_stage() != expected_stage
            || locator.operation_root() != ModelOperationRoot::SessionWorkflow(identity.workflow_id)
        {
            return Err(AgentError::new(
                AgentErrorKind::Model,
                "provider recovery locator belongs to another compaction stage or root",
            ));
        }
        let (admission, ledger) = {
            let authority = self.authority.checkpoint();
            let manifest = authority.manifest();
            let provider = manifest
                .ledger()
                .operation(provider_operation.0)
                .ok_or_else(|| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "compaction provider operation disappeared",
                    )
                })?;
            let prepared: PreparedCallRecord = serde_json::from_slice(provider.request().bytes())
                .map_err(|_| {
                AgentError::new(
                    AgentErrorKind::Session,
                    "prepared compaction provider call is not reconstructive",
                )
            })?;
            prepared
                .recovery_request_with_locator(locator.clone())
                .map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Model,
                        "provider recovery locator does not match the prepared compaction call",
                    )
                })?;
            let evidence = runtime_component(
                RuntimeComponentKind::Operation,
                serde_json::to_vec(locator).map_err(|_| {
                    AgentError::new(
                        AgentErrorKind::Internal,
                        "provider recovery locator could not be encoded",
                    )
                })?,
            )?;
            let target = DurableOperationState::LocatorBound(evidence);
            (
                transition_admission(provider.state(), &target),
                manifest
                    .ledger()
                    .transition_operation(
                        provider_operation.0,
                        DurableOperationTransition::new(checkpoint_id, target),
                    )
                    .map_err(runtime_manifest_error)?,
            )
        };
        let lifecycle = working_lifecycle_for_root(
            ModelOperationRoot::SessionWorkflow(identity.workflow_id),
            &ledger,
        )?;
        self.publish_ledger(admission, checkpoint_id, lifecycle, ledger)
            .await?;
        Ok(())
    }
}
