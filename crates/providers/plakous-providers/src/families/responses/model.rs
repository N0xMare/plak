//! Preparation shared by the concrete provider models. Route admission and
//! lowering stay with the provider that owns the exact target.

use crate::families::responses::api_key;
use plakous_model::{
    CompiledProviderConfiguration, ModelPreparationError, ModelPreparationErrorKind, ModelRequest,
    ProviderBehaviorConfiguration, ResolvedModelDescriptor, ValidatedRequestPlan,
};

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

#[cfg(any(
    feature = "openrouter",
    feature = "xai-native-auth",
    feature = "openai-native-auth"
))]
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
