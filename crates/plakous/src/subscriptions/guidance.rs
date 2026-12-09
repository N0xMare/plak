use std::sync::Arc;

use plakous_model::{
    LanguageModel, ModelCallRecoveryOperation, ModelCallRecoveryRequest, ModelOperationRoot,
    ModelOperationScope, ModelPreparationContext, ModelPreparationError, PreparedModelCall,
    RuntimeModelAuthorityOperation, Timestamp, ValidatedRequestPlan,
};

#[cfg(test)]
mod tests;

struct GuidedModel {
    inner: Arc<dyn LanguageModel>,
    instruction: String,
}

pub(super) fn with_content_filter_guidance(
    inner: Arc<dyn LanguageModel>,
    override_text: Option<&str>,
) -> Arc<dyn LanguageModel> {
    Arc::new(GuidedModel {
        inner,
        instruction: crate::prompt_impl::content_filter::render(override_text),
    })
}

impl LanguageModel for GuidedModel {
    fn reference_compaction_trigger(&self) -> Option<u64> {
        self.inner.reference_compaction_trigger()
    }

    fn reachability_probe(&self) -> Option<plakous_model::ReachabilityProbe> {
        self.inner.reachability_probe()
    }

    fn content_filter_retry_instruction(&self) -> Option<String> {
        Some(self.instruction.clone())
    }

    fn begin_operation_root(
        self: Arc<Self>,
        root: ModelOperationRoot,
    ) -> Result<Box<dyn ModelOperationScope>, ModelPreparationError> {
        Arc::clone(&self.inner).begin_operation_root(root)
    }

    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Arc::clone(&self.inner).revalidate_runtime_authority(checked_at)
    }

    fn wait_for_runtime_authority(
        self: Arc<Self>,
    ) -> plakous_model::RuntimeModelAuthorityWaitOperation {
        Arc::clone(&self.inner).wait_for_runtime_authority()
    }

    fn recover_call(
        self: Arc<Self>,
        request: ModelCallRecoveryRequest,
    ) -> ModelCallRecoveryOperation {
        Arc::clone(&self.inner).recover_call(request)
    }

    fn recover_round(
        self: Arc<Self>,
        prepared: plakous_model::PreparedCallRecord,
        locator: plakous_model::ModelJournalLocator,
        cancellation: plakous_model::CancellationToken,
    ) -> plakous_model::ModelJournalRecoveryOperation {
        Arc::clone(&self.inner).recover_round(prepared, locator, cancellation)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        Arc::clone(&self.inner).prepare_call(plan, context)
    }
}
