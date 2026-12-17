//! Preparation shared by the concrete provider models. Route admission and
//! lowering stay with the provider that owns the exact target.

use super::ResponsesHttpService;
use crate::families::responses::api_key;
use plakous_model::{
    Clock, CompiledProviderConfiguration, LanguageModel, ModelPreparationContext,
    ModelPreparationError, ModelPreparationErrorKind, ModelRequest, PreparedModelCall,
    ProviderBehaviorConfiguration, ResolvedModelDescriptor, RuntimeModelAuthority,
    RuntimeModelAuthorityError, RuntimeModelAuthorityOperation, Timestamp, ValidatedRequestPlan,
};
use std::{sync::Arc, time::Duration};

/// A stateless Responses model. Its route owns the exact credential source
/// used by both side requests and the per-generation authorization hooks.
pub struct ApiModel<R> {
    pub(crate) execution: Arc<R>,
    pub(crate) descriptor: ResolvedModelDescriptor,
    pub(crate) configuration: CompiledProviderConfiguration,
    pub(crate) service: Arc<ResponsesHttpService>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) capacity: usize,
    pub(crate) timeout: Duration,
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) probe: plakous_model::ReachabilityProbe,
}

impl<R> ApiModel<R> {
    #[must_use]
    pub const fn configuration(&self) -> &CompiledProviderConfiguration {
        &self.configuration
    }
}

pub(crate) trait ApiRoute {
    const DIALECT: api_key::Dialect;
    fn revalidate(
        &self,
        at: Timestamp,
    ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError>;
    fn admit(
        &self,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
    ) -> Result<(), ModelPreparationError>;
}

impl<R: Send + Sync + 'static> LanguageModel for ApiModel<R>
where
    Self: ApiRoute,
{
    #[cfg(not(target_arch = "wasm32"))]
    fn reachability_probe(&self) -> Option<plakous_model::ReachabilityProbe> {
        Some(self.probe.clone())
    }

    fn revalidate_runtime_authority(
        self: Arc<Self>,
        checked_at: Timestamp,
    ) -> RuntimeModelAuthorityOperation {
        Box::pin(async move { self.revalidate(checked_at) })
    }

    #[cfg(all(
        feature = "gateway-client",
        any(feature = "openai", not(target_arch = "wasm32"))
    ))]
    fn recover_round(
        self: Arc<Self>,
        prepared: plakous_model::PreparedCallRecord,
        locator: plakous_model::ModelJournalLocator,
        cancellation: plakous_model::CancellationToken,
    ) -> plakous_model::ModelJournalRecoveryOperation {
        Box::pin(async move {
            if !Self::DIALECT.journal {
                return plakous_model::ModelJournalRecovery::Unknown;
            }
            Box::pin(super::recover_responses_round(
                &self.service.client,
                &self.service.policy.data,
                &self.descriptor,
                &super::CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
                prepared,
                locator,
                cancellation,
            ))
            .await
        })
    }

    fn prepare_call(
        self: Arc<Self>,
        plan: ValidatedRequestPlan,
        context: ModelPreparationContext,
    ) -> Result<PreparedModelCall, ModelPreparationError> {
        self.admit(&plan, &context)?;
        let prepared = api_key::prepare(
            &Self::DIALECT,
            &self.descriptor,
            plan,
            &context,
            Arc::clone(&self.service),
            Arc::clone(&self.clock),
            self.capacity,
            self.timeout,
            cache_use(
                context.active_family_artifact(),
                context
                    .cache_affinity()
                    .filter(|_| Self::DIALECT.gateway_managed),
            ),
        )?;
        #[cfg(all(
            feature = "gateway-client",
            any(feature = "openai", not(target_arch = "wasm32"))
        ))]
        let prepared = prepared
            .with_deferred_dispatch(Self::DIALECT.journal && self.service.client.journals_relay());
        Ok(prepared)
    }
}

pub(crate) fn admit_configuration(
    descriptor: &ResolvedModelDescriptor,
    configuration: &CompiledProviderConfiguration,
    plan: &ValidatedRequestPlan,
    matches: fn(&ModelRequest, &ProviderBehaviorConfiguration) -> bool,
    foreign: &str,
    mismatch: &str,
) -> Result<(), ModelPreparationError> {
    let invalid = |message: &str| {
        ModelPreparationError::rejected(ModelPreparationErrorKind::InvalidConfiguration, message)
    };
    if !api_key::configuration_matches(plan, configuration) {
        return Err(invalid(foreign));
    }
    if !matches(plan.request(), configuration.selected().behavior()) {
        return Err(invalid(mismatch));
    }
    descriptor.validate_plan_admission(plan.request(), plan)?;
    Ok(())
}

pub(crate) fn cache_use(
    artifact: Option<&plakous_model::ActiveFamilyArtifact>,
    affinity: Option<&plakous_model::ModelCacheAffinity>,
) -> plakous_model::PreparedCacheUse {
    use plakous_model::PreparedCacheUse;
    match (
        artifact,
        affinity.map(plakous_model::ModelCacheAffinity::identity),
    ) {
        (Some(artifact), Some(affinity)) => {
            PreparedCacheUse::ActiveFamilyArtifactAndRuntimeAffinity {
                artifact: artifact.integrity(),
                affinity,
            }
        }
        (Some(artifact), None) => PreparedCacheUse::ActiveFamilyArtifact {
            artifact: artifact.integrity(),
        },
        (None, Some(affinity)) => PreparedCacheUse::RuntimeAffinity { affinity },
        (None, None) => PreparedCacheUse::None,
    }
}
