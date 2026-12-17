//! Chat and Messages bind one immutable route to the selected configuration.

use plakous_model::{
    Clock, CompiledProviderConfiguration, LanguageModel, ModelPreparationContext,
    ModelPreparationError, ModelPreparationErrorKind, ModelRequest, PreparedModelCall,
    ProviderBehaviorConfiguration, ResolvedModelDescriptor, RuntimeModelAuthority,
    RuntimeModelAuthorityError, RuntimeModelAuthorityOperation, Timestamp, ValidatedRequestPlan,
};
use std::sync::Arc;

/// A canonical-event model bound to one credential generation.
pub struct Model<R> {
    pub(crate) route: R,
    pub(crate) client: crate::exchange::family::Client,
    pub(crate) configuration: CompiledProviderConfiguration,
    pub(crate) authority: RuntimeModelAuthority,
    pub(crate) clock: Arc<dyn Clock>,
}

impl<R> Model<R> {
    #[must_use]
    pub const fn configuration(&self) -> &CompiledProviderConfiguration {
        &self.configuration
    }

    pub(crate) fn descriptor(&self) -> &ResolvedModelDescriptor {
        self.configuration().effective().descriptor()
    }

    pub(crate) fn validate_preparation(
        &self,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        at: Timestamp,
    ) -> Result<(), ModelPreparationError>
    where
        Self: Route,
    {
        if let Some(message) = Self::GENERATION_CHANGED
            && context.authority().credential_generation() != self.authority.credential_generation()
        {
            return Err(ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                message,
            ));
        }
        let request = plan.request();
        if request.selected_provider_configuration_id() != self.configuration.selected_identity()
            || request.effective_provider_configuration_id()
                != self.configuration.effective_identity()
            || !Self::MATCHES(request, self.configuration.selected().behavior())
        {
            return Err(ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                Self::FOREIGN,
            ));
        }
        self.descriptor().validate_plan_admission(request, plan)?;
        context.authority().validate(self.descriptor(), at)?;
        if !self.authority.same_selected_authority(context.authority()) {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        Ok(())
    }
}

impl<R> std::fmt::Debug for Model<R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Model")
            .field("descriptor", self.descriptor())
            .finish_non_exhaustive()
    }
}

pub(crate) trait Route {
    const MATCHES: fn(&ModelRequest, &ProviderBehaviorConfiguration) -> bool;
    const FOREIGN: &'static str;
    const GENERATION_CHANGED: Option<&'static str> = None;
    #[cfg(not(target_arch = "wasm32"))]
    fn probe_origin(&self) -> Option<crate::transport::Origin> {
        None
    }
    fn prepare_authority(
        &self,
    ) -> impl Future<Output = Result<(), RuntimeModelAuthorityError>> + Send {
        std::future::ready(Ok(()))
    }
    fn revalidate(
        &self,
        at: Timestamp,
    ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError>;
    fn lower(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError>;

    #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
    fn recover_round(
        self: Arc<Self>,
        _: plakous_model::PreparedCallRecord,
        _: plakous_model::ModelJournalLocator,
        _: plakous_model::CancellationToken,
    ) -> plakous_model::ModelJournalRecoveryOperation {
        Box::pin(async { plakous_model::ModelJournalRecovery::Unknown })
    }
}

impl<R: Send + Sync + 'static> LanguageModel for Model<R>
where
    Self: Route,
{
    #[cfg(not(target_arch = "wasm32"))]
    fn reachability_probe(&self) -> Option<plakous_model::ReachabilityProbe> {
        Some(crate::exchange::bind_reachability_probe(
            self.client.clone(),
            self.probe_origin()?,
            self.descriptor().route().clone(),
        ))
    }

    fn revalidate_runtime_authority(
        self: Arc<Self>,
        at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move {
            self.prepare_authority().await?;
            self.revalidate(at)
        })
    }

    #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
    fn recover_round(
        self: Arc<Self>,
        prepared: plakous_model::PreparedCallRecord,
        locator: plakous_model::ModelJournalLocator,
        cancellation: plakous_model::CancellationToken,
    ) -> plakous_model::ModelJournalRecoveryOperation {
        Route::recover_round(self, prepared, locator, cancellation)
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        self.validate_preparation(&plan, &context, context.prepared_at())?;
        self.lower(plan, context)
    }
}
