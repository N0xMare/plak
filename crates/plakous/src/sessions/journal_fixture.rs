//! Synthetic response journal for the hosted SQL reset proof.

use std::sync::Arc;

use plakous_model::{
    Actor, CancellationToken, ConfiguredLanguageModel, ContentBlock, ConversationItem,
    FinishDetails, FinishReason, LanguageModel, ModelError, ModelJournalLocator,
    ModelJournalRecovery, ModelJournalRecoveryOperation, ModelPreparationContext,
    ModelPreparationError, ModelResponse, PreparedCallRecord, PreparedModelCall, Provenance,
    RuntimeModelAuthorityOperation, StandardIntegrationAuthority, TextBlock, Timestamp, Usage,
    ValidatedRequestPlan,
};

const REFERENCE: &str = "wasm-sql-proof/exact-transmission";

/// Installs the synthetic journal on the offline hosted-store proof model.
///
/// # Errors
/// Returns a configuration error if the proof model is not the exact standard model.
pub fn with_journal_fixture(
    model: ConfiguredLanguageModel,
) -> Result<ConfiguredLanguageModel, plakous_model::ProviderConfigurationError> {
    ConfiguredLanguageModel::new(
        &StandardIntegrationAuthority::release_owned(),
        Arc::new(Journal(model.model())),
        model.configuration().clone(),
        model.initial_authority().clone(),
    )
}

struct Journal(Arc<dyn LanguageModel>);

impl LanguageModel for Journal {
    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Arc::clone(&self.0).revalidate_runtime_authority(checked_at)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        let now = context.prepared_at().seconds();
        let prepared = Arc::clone(&self.0).prepare_call(plan, context)?;
        Ok(
            PreparedModelCall::new(prepared.record().clone(), move |context| {
                Box::pin(async move {
                    let fence = context.dispatch_fence().ok_or_else(ModelError::cancelled)?;
                    if !fence
                        .acknowledge(Some(ModelJournalLocator {
                            deadline_unix_ms: now.saturating_add(60).saturating_mul(1_000),
                            reference: REFERENCE.to_owned(),
                            decoder: String::new(),
                        }))
                        .await
                    {
                        return Err(ModelError::cancelled());
                    }
                    prepared.start(context).await
                })
            })
            .with_deferred_dispatch(true),
        )
    }

    fn recover_round(
        self: Arc<Self>,
        prepared: PreparedCallRecord,
        locator: ModelJournalLocator,
        _cancellation: CancellationToken,
    ) -> ModelJournalRecoveryOperation {
        Box::pin(async move {
            let response = || -> Option<ModelResponse> {
                if locator.reference != REFERENCE {
                    return None;
                }
                let item = ConversationItem::new(
                    "00000000-0000-4000-8000-000000000042".parse().ok()?,
                    Actor::Assistant,
                    vec![ContentBlock::Text(TextBlock::new("first café", None).ok()?)],
                    Provenance::ModelOutput,
                )
                .ok()?;
                Some(ModelResponse::new(
                    vec![item],
                    FinishDetails::new(FinishReason::Stop, None),
                    Some(Usage::new(8, 4, 0, 0, 0)),
                    None,
                    prepared.projection().plan(),
                ))
            };
            response().map_or(ModelJournalRecovery::Unknown, |response| {
                ModelJournalRecovery::Response(Box::new(response), None)
            })
        })
    }
}
