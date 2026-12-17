//! Prepared projections over the complete, credential-free family request.

#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    any(
        feature = "anthropic",
        feature = "openrouter",
        feature = "openai-compat"
    )
))]
pub(crate) mod canonical;
#[cfg(all(
    any(not(target_arch = "wasm32"), feature = "gateway-client"),
    any(feature = "openrouter", feature = "openai-compat")
))]
pub(crate) mod stream;

use plakous_model::{
    CountObservation, Digest, ModelPreparationContext, ModelPreparationError,
    ModelPreparationErrorKind, PreparedCacheUse, PreparedCallError, PreparedCallRecord,
    PreparedModelProjection, PreparedOutputLimit, PreparedTokenProjection, ProtocolId,
    ResolvedModelDescriptor, ValidatedRequestPlan,
};

pub(crate) struct WireProjection {
    pub(crate) family_id: &'static str,
    pub(crate) lowering_revision: &'static str,
    pub(crate) projection_revision: &'static str,
    pub(crate) accounting_revision: &'static str,
    pub(crate) image_maximum: Option<u64>,
}

impl WireProjection {
    #[cfg(all(
        any(not(target_arch = "wasm32"), feature = "gateway-client"),
        any(
            feature = "anthropic",
            feature = "openrouter",
            feature = "openai-compat"
        )
    ))]
    pub(crate) fn record(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        body: &[u8],
        wire_domain: &[u8],
        output: std::num::NonZeroU32,
        cache: PreparedCacheUse,
        missing_measurement: Option<&str>,
        projection_error: fn(PreparedCallError) -> ModelPreparationError,
    ) -> Result<PreparedCallRecord, ModelPreparationError> {
        let digest = Digest::sha256(plakous_model::DigestDomain::Blob, 1, &[wire_domain, body])
            .map_err(|error| {
                ModelPreparationError::rejected(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    error.to_string(),
                )
            })?;
        let output = PreparedOutputLimit::enforced_wire_maximum(
            output,
            "max_tokens",
            digest,
            self.lowering_revision,
        )
        .map_err(projection_error)?;
        self.seal(
            descriptor,
            plan,
            context,
            body,
            digest,
            Some(output),
            cache,
            missing_measurement,
            projection_error,
        )
    }

    pub(crate) fn seal(
        &self,
        descriptor: &ResolvedModelDescriptor,
        plan: &ValidatedRequestPlan,
        context: &ModelPreparationContext,
        body: &[u8],
        digest: Digest,
        output: Option<PreparedOutputLimit>,
        cache: PreparedCacheUse,
        missing_measurement: Option<&str>,
        projection_error: fn(PreparedCallError) -> ModelPreparationError,
    ) -> Result<PreparedCallRecord, ModelPreparationError> {
        let invalid = |message: &str| {
            ModelPreparationError::rejected(
                ModelPreparationErrorKind::InvalidConfiguration,
                message,
            )
        };
        let size = body.len() as u64;
        let measurement = descriptor
            .context_contract()
            .and_then(|c| c.measurements().first());
        let observation = match (measurement, missing_measurement) {
            (Some(m), _) => Some(
                CountObservation::new(m.certificate_id(), m.revision(), size)
                    .map_err(|error| invalid(&error.to_string()))?,
            ),
            (None, Some(message)) => return Err(invalid(message)),
            (None, None) => None,
        };
        let tokens = PreparedTokenProjection::new(digest, size, observation)?.with_wire_analysis(
            body,
            self.image_maximum,
            context,
        )?;
        let projection = PreparedModelProjection::new(
            descriptor,
            plan,
            context,
            ProtocolId::new(self.family_id).map_err(|error| invalid(&error.to_string()))?,
            self.lowering_revision,
            self.projection_revision,
            self.accounting_revision,
            digest,
            size,
            tokens,
            cache,
            output,
        )
        .map_err(projection_error)?;
        PreparedCallRecord::for_prepared(descriptor, plan, projection, context)
    }
}
