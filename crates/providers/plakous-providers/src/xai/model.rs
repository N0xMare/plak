//! Route-scoped xAI model and provisional Grok profile identity.

use std::collections::BTreeMap;

#[cfg(feature = "xai-native-auth")]
use plakous_model::{
    Capability, CapabilityConstraints, FactProvenance, FactSource, FeatureSupport, Support,
};
use plakous_model::{
    CapabilitySet, IdentityError, ModelAdapterProfileId, ModelFamilyId, ModelId, ProtocolId,
    ResolvedModelDescriptor, RouteId, Timestamp,
};
use thiserror::Error;

use crate::xai::{XaiDialect, XaiGrokSubscriptionRoute, XaiRouteKind};

/// A route-independent xAI model identity and family classification.
///
/// Constructing a model never changes or selects a route. The caller must bind
/// it to an explicit [`XaiGrokSubscriptionRoute`] when resolving a descriptor.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XaiModel {
    remote_id: ModelId,
    family: Option<ModelFamilyId>,
}

impl XaiModel {
    /// Creates a model from an exact remote ID and optional family.
    #[must_use]
    pub const fn new(remote_id: ModelId, family: Option<ModelFamilyId>) -> Self {
        Self { remote_id, family }
    }

    /// Returns the exact model ID sent to xAI.
    #[must_use]
    pub const fn remote_id(&self) -> &ModelId {
        &self.remote_id
    }

    /// Returns the optional conservative family classification.
    #[must_use]
    pub const fn family(&self) -> Option<&ModelFamilyId> {
        self.family.as_ref()
    }
}

/// A provisional Grok coding-profile marker.
///
/// Profile instructions and tool exposure policy are deliberately deferred.
/// This marker therefore has no mutable content or exposure map that could
/// drift without changing its immutable identity, and makes no harness-quality
/// capability claim.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GrokCodingProfile {
    /// An unsupported marker used only to prove fail-closed profile admission.
    #[default]
    Provisional,
    /// Exact reviewed `SuperGrok` compatibility profile.
    PinnedCompatibility,
}

impl GrokCodingProfile {
    /// Creates the content-free provisional profile marker.
    #[must_use]
    pub const fn provisional() -> Self {
        Self::Provisional
    }

    /// Creates the immutable reviewed `SuperGrok` compatibility profile marker.
    #[must_use]
    pub const fn pinned_compatibility() -> Self {
        Self::PinnedCompatibility
    }

    /// Returns the immutable profile ID.
    ///
    /// # Errors
    ///
    /// Returns an identity error only if the built-in ID violates canonical rules.
    pub fn profile_id(self) -> Result<ModelAdapterProfileId, IdentityError> {
        match self {
            Self::Provisional => ModelAdapterProfileId::new("xai.grok-coding.profile-deferred-v1"),
            Self::PinnedCompatibility => {
                ModelAdapterProfileId::new("xai.grok.compat.2026-07-31.r1")
            }
        }
    }
}

/// An exact routable route/model/profile binding and its neutral descriptor.
#[derive(Clone, Debug)]
pub struct XaiResolvedModel {
    route: XaiGrokSubscriptionRoute,
    model: XaiModel,
    descriptor: ResolvedModelDescriptor,
}

impl XaiResolvedModel {
    /// Resolves a model/profile against one already configured routable route.
    ///
    /// The resulting neutral descriptor uses the route's dynamic identity,
    /// which binds origin, account, access mode, and credential authority.
    /// Only route-specific positive evidence enters the live descriptor. Codec
    /// fixtures never promote a routable capability.
    ///
    /// # Errors
    ///
    /// Returns [`XaiModelError::NonRoutableSubscription`] for the blocked
    /// subscription selection, or an identity error for invalid built-in IDs.
    pub fn new(
        route: XaiGrokSubscriptionRoute,
        model: XaiModel,
        profile: GrokCodingProfile,
        observed_at: Timestamp,
    ) -> Result<Self, XaiModelError> {
        let Some(identity) = route.identity() else {
            return Err(XaiModelError::NonRoutableSubscription);
        };
        validate_live_admission(&route, &model, profile, observed_at)?;
        let descriptor = ResolvedModelDescriptor::new(
            &plakous_model::StandardIntegrationAuthority::release_owned(),
            ProtocolId::new(route.dialect().protocol_id())?,
            RouteId::new(identity.kind().route_id())?,
            model.remote_id.clone(),
            Some(model.remote_id.clone()),
            model.family.clone(),
            profile.profile_id()?,
            route_capabilities(&route, &model, profile),
        );
        #[cfg(feature = "xai-native-auth")]
        let descriptor = {
            let admission = route
                .native_catalog_admission()
                .ok_or(XaiModelError::UnadmittedSubscriptionModel)?;
            let row = admission
                .entry(model.remote_id())
                .ok_or(XaiModelError::UnadmittedSubscriptionModel)?;
            match crate::xai::context::build_context_contract(
                model.remote_id().as_str(),
                u64::from(row.diagnostics().reported_context_length().get()),
                identity.account_binding(),
                identity.credential_authority_binding(),
                admission.observed_at(),
                admission.expires_at(),
                admission
                    .receipt_identity(identity)
                    .map_err(|_| XaiModelError::UnadmittedSubscriptionModel)?,
            )
            .map_err(|_| XaiModelError::UnadmittedSubscriptionModel)?
            {
                Some(contract) => descriptor.with_context_contract(contract),
                None => descriptor,
            }
            .with_same_served_models(
                crate::xai::native_auth::grok_enrollment(model.remote_id().as_str())
                    .map_or_default(|row| row.same_served_models)
                    .iter()
                    .map(|served| ModelId::new(*served))
                    .collect::<Result<Vec<_>, _>>()?,
            )
        };
        Ok(Self {
            route,
            model,
            descriptor,
        })
    }

    /// Returns the exact selected and credential-bearing route.
    #[must_use]
    pub const fn route(&self) -> &XaiGrokSubscriptionRoute {
        &self.route
    }

    /// Returns the exact remote model identity.
    #[must_use]
    pub const fn model(&self) -> &XaiModel {
        &self.model
    }

    /// Returns the immutable neutral descriptor used to validate every request plan.
    #[must_use]
    pub const fn descriptor(&self) -> &ResolvedModelDescriptor {
        &self.descriptor
    }

    /// Binds a renewed receipt's route to this admitted target. The fresh
    /// resolution of the same model must keep the route identity and the
    /// semantic descriptor; the admitted descriptor is kept, so plans and the
    /// compiled configuration stay bound. Returns `None` on any change.
    #[cfg(feature = "xai-native-auth")]
    pub(in crate::xai) fn renewed(&self, route: XaiGrokSubscriptionRoute) -> Option<Self> {
        let observed_at = route.native_catalog_admission()?.observed_at();
        let fresh = Self::new(
            route,
            self.model.clone(),
            GrokCodingProfile::pinned_compatibility(),
            observed_at,
        )
        .ok()?;
        let same_semantics = fresh.descriptor.semantic_binding_digest().ok()?
            == self.descriptor.semantic_binding_digest().ok()?;
        (same_semantics
            && fresh.route.identity() == self.route.identity()
            && fresh.route.dialect() == self.route.dialect())
        .then(|| Self {
            route: fresh.route,
            model: self.model.clone(),
            descriptor: self.descriptor.clone(),
        })
    }
}

fn route_capabilities(
    route: &XaiGrokSubscriptionRoute,
    model: &XaiModel,
    profile: GrokCodingProfile,
) -> CapabilitySet {
    #[cfg(feature = "xai-native-auth")]
    let mut features = BTreeMap::new();
    #[cfg(not(feature = "xai-native-auth"))]
    let features = {
        let _ = (route, model, profile);
        BTreeMap::new()
    };
    #[cfg(feature = "xai-native-auth")]
    if profile == GrokCodingProfile::PinnedCompatibility
        && let Some(admission) = route.native_catalog_admission()
        && let Ok(profile_id) = profile.profile_id()
        && admission.admits(model.remote_id(), &profile_id)
        && crate::xai::native_auth::is_subscription_coding_model_id(model.remote_id().as_str())
    {
        let supports_reasoning = crate::xai::native_auth::subscription_model_supports_reasoning(
            model.remote_id().as_str(),
        );
        let evidence_note = format!(
            "{}; exact reviewed model {}; application-local function tools only; fixed profile {}; pinned OpenCode source {}; {} {}; non-normative mutable documentation locators: function calling {}, model page {}; adapter {}; authenticated exact-ID catalog receipt; user image input; no aliases, hosted tools, other media, structured output, continuation, or catalog-derived context authority; reasoning={}",
            crate::xai::responses_dialect::SUPERGROK_FEATURE_REVISION,
            model.remote_id().as_str(),
            crate::xai::native_auth::XAI_GROK_COMPATIBILITY_PROFILE,
            crate::xai::native_auth::XAI_OPENCODE_SOURCE_REVISION,
            if model.remote_id().as_str() == crate::xai::native_auth::XAI_GROK_47_CODING_MODEL
                || model.remote_id().as_str()
                    == crate::xai::native_auth::XAI_GROK_47_FAST_CODING_MODEL
            {
                "reviewed model enrollment source"
            } else {
                "pinned Grok Build source"
            },
            crate::xai::native_auth::model_catalog_source_revision(model.remote_id().as_str()),
            crate::xai::native_auth::XAI_FUNCTION_CALLING_DOCUMENTATION_LOCATOR,
            crate::xai::native_auth::XAI_GROK_BUILD_MODEL_DOCUMENTATION_LOCATOR,
            crate::xai::XAI_RESPONSES_ADAPTER_REVISION,
            if supports_reasoning {
                "route-evidenced model-specific effort table"
            } else {
                "not-route-supported"
            },
        );
        let provenance = FactProvenance::new(
            FactSource::RouteEvidence,
            admission.observed_at(),
            Some(admission.expires_at()),
        );
        features.insert(
            Capability::Streaming,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(None, Some(evidence_note.clone())),
                provenance,
            ),
        );
        features.insert(
            Capability::Tools,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(None, Some(evidence_note.clone())),
                provenance,
            ),
        );
        features.insert(
            Capability::ImageInput,
            FeatureSupport::new(
                Support::Native,
                CapabilityConstraints::new(None, Some(evidence_note.clone())),
                provenance,
            ),
        );
        if supports_reasoning {
            features.insert(
                Capability::Reasoning,
                FeatureSupport::new(
                    Support::Native,
                    CapabilityConstraints::new(None, Some(evidence_note)),
                    provenance,
                ),
            );
        }
    }
    CapabilitySet::new(features, BTreeMap::new())
}

#[cfg_attr(
    not(feature = "xai-native-auth"),
    allow(
        clippy::unnecessary_wraps,
        reason = "the feature-independent caller preserves the native-auth validation result"
    )
)]
fn validate_live_admission(
    route: &XaiGrokSubscriptionRoute,
    model: &XaiModel,
    profile: GrokCodingProfile,
    observed_at: Timestamp,
) -> Result<(), XaiModelError> {
    #[cfg(feature = "xai-native-auth")]
    {
        let admission = route.native_catalog_admission();
        if admission.is_some() || profile == GrokCodingProfile::PinnedCompatibility {
            let Some(admission) = admission else {
                return Err(XaiModelError::UnadmittedSubscriptionModel);
            };
            if profile != GrokCodingProfile::PinnedCompatibility {
                return Err(XaiModelError::UnadmittedSubscriptionModel);
            }
            let profile_id = profile.profile_id()?;
            if !admission.admits(model.remote_id(), &profile_id)
                || model
                    .family()
                    .is_some_and(|family| family.as_str() != "responses-family")
                || observed_at < admission.observed_at()
                || observed_at >= admission.expires_at()
            {
                return Err(XaiModelError::UnadmittedSubscriptionModel);
            }
        }
    }
    #[cfg(not(feature = "xai-native-auth"))]
    let _ = (route, model, profile, observed_at);
    Ok(())
}

/// A route/model/profile resolution failure.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum XaiModelError {
    /// The selected subscription route has no configured OAuth credential source.
    #[error("xai.grok_subscription remains non-routable")]
    NonRoutableSubscription,
    /// A native subscription model lacked the exact fresh catalog/evidence tuple.
    #[error("the xAI subscription model is not admitted by fresh exact evidence")]
    UnadmittedSubscriptionModel,
    /// A canonical route, protocol, model, or profile identity was invalid.
    #[error(transparent)]
    Identity(#[from] IdentityError),
}

/// Returns whether a route kind and dialect form a public built-in pair.
#[must_use]
pub const fn dialect_matches_route(route: XaiRouteKind, dialect: XaiDialect) -> bool {
    matches!(
        (route, dialect),
        (
            XaiRouteKind::PlatformApiKey,
            XaiDialect::PlatformResponses2026_08
        ) | (
            XaiRouteKind::GrokSubscription,
            XaiDialect::GrokSubscriptionResponses2026_07
        )
    )
}

#[cfg(feature = "xai-native-auth")]
mod shared_host_model {
    use std::fmt;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::exchange::attempt::LedgerPolicy;
    use crate::exchange::time::Instant;
    use crate::families::responses::{
        CanonicalIdSources, ResponsesSemanticRevisions, ResponsesStorageMode, ResponsesStreamLimits,
    };
    use crate::families::responses::{
        PreparedResponsesModelExecution, ResponsesArtifactReplayBridge,
        ResponsesAttemptDialectData, ResponsesAttemptService, ResponsesAttemptTarget,
        ResponsesAuthSlots, ResponsesAuthorizationAdapter, ResponsesCanonicalDialectData,
        ResponsesProviderErrorPolicy, ResponsesRequestAuthority, ResponsesStoragePolicy,
        canonical_local_tools, is_unprojected_string_custom_tool_definition,
        prepare_responses_attempt, start_prepared_responses_model_call,
    };
    use futures_util::lock::Mutex as AsyncMutex;
    #[cfg(test)]
    use plakous_model::{
        CapacityCertificate, ContextContract, ContextEvidenceSource, CountCertificateKind,
        CountObservation, DigestDomain, EvidenceFreshness, MeasurementCertificate, SafeLimit,
    };
    use plakous_model::{
        CapacityRule, Clock, Digest, LanguageModel, ModelPreparationContext, ModelPreparationError,
        ModelPreparationErrorKind, PreparedCacheUse, PreparedCallRecord, PreparedModelCall,
        PreparedModelProjection, PreparedOutputLimit, PreparedTokenProjection, ProtocolId,
        ReasoningPolicy, ResolvedModelDescriptor, RuntimeModelAuthority,
        RuntimeModelAuthorityError, RuntimeModelAuthorityOperation, Timestamp,
        ValidatedRequestPlan,
    };
    use thiserror::Error;

    use crate::xai::native_auth::{
        SuperGrokDispatchGuard, SuperGrokResponsesExecution, revalidate_supergrok_responses,
        supergrok_credential_rejected, supergrok_responses_preflight,
    };
    use crate::xai::{
        SUPERGROK_RESPONSES_DIALECT, XaiResolvedModel,
        responses_dialect::SUPERGROK_RESPONSES_DIALECT_REVISION,
    };

    const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(120);
    const DEFAULT_EVENT_CHANNEL_CAPACITY: usize = 64;
    const PREFLIGHT_REVISION: u32 = 1;
    const FINAL_AUTHORIZATION_REVISION: u32 = 1;
    const RESPONSES_FAMILY: &str = "responses-family";
    const GROK_PROJECTION_REVISION: &str = crate::xai::context::GROK_CONTEXT_PROJECTION_REVISION;
    const GROK_ACCOUNTING_REVISION: &str = crate::xai::context::GROK_CONTEXT_ACCOUNTING_REVISION;
    #[cfg(test)]
    const TEST_MEASUREMENT_CERTIFICATE_ID: &str = "xai-test-complete-wire-byte-bound";
    #[cfg(test)]
    const TEST_MEASUREMENT_CERTIFICATE_REVISION: &str = "fixture-v1";

    #[cfg(test)]
    impl XaiResolvedModel {
        pub(in crate::xai) fn with_test_context_contract(
            mut self,
            observed_at: Timestamp,
        ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
            let expires_at = Timestamp::new(observed_at.seconds().saturating_add(3_600), 0)?;
            let freshness = EvidenceFreshness::new(observed_at, Some(expires_at))?;
            let corpus = Digest::sha256(
                DigestDomain::Blob,
                1,
                &[b"xai-test-complete-wire-byte-bound-corpus-v1"],
            )?;
            let capacity = CapacityCertificate::new(
                &plakous_model::StandardIntegrationAuthority::release_owned(),
                "xai-test-capacity",
                "fixture-v1",
                ContextEvidenceSource::ReleaseCertificate,
                CapacityRule::SharedWindow {
                    total: SafeLimit::Exact(10_000_000),
                },
                None,
                freshness,
            )?;
            let measurement = MeasurementCertificate::standard(
                &plakous_model::StandardIntegrationAuthority::release_owned(),
                TEST_MEASUREMENT_CERTIFICATE_ID,
                TEST_MEASUREMENT_CERTIFICATE_REVISION,
                "complete-wire-byte-upper-bound",
                "fixture-v1",
                ContextEvidenceSource::ReleaseCertificate,
                CountCertificateKind::ReleaseVerifiedUpperBound { corpus },
                None,
                freshness,
            )?;
            self.descriptor = self
                .descriptor
                .clone()
                .with_context_contract(ContextContract::new(
                    ProtocolId::new(RESPONSES_FAMILY)?,
                    GROK_ACCOUNTING_REVISION,
                    GROK_PROJECTION_REVISION,
                    "xai-test-output-reservation-v1",
                    capacity,
                    vec![measurement],
                )?);
            Ok(self)
        }
    }

    /// Immutable logical-operation and shared stream bounds for SuperGrok.
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct StandardXaiHttpConfig {
        operation_timeout: Duration,
        event_channel_capacity: usize,
        responses_limits: ResponsesStreamLimits,
    }

    impl Default for StandardXaiHttpConfig {
        fn default() -> Self {
            Self {
                operation_timeout: DEFAULT_OPERATION_TIMEOUT,
                event_channel_capacity: DEFAULT_EVENT_CHANNEL_CAPACITY,
                responses_limits: ResponsesStreamLimits::default(),
            }
        }
    }

    impl StandardXaiHttpConfig {
        /// Creates explicit nonzero operation, delivery, and decoder bounds.
        pub fn new(
            operation_timeout: Duration,
            event_channel_capacity: usize,
            responses_limits: ResponsesStreamLimits,
        ) -> Result<Self, XaiLanguageModelConfigError> {
            if operation_timeout.is_zero() || event_channel_capacity == 0 {
                return Err(XaiLanguageModelConfigError::InvalidPolicy);
            }
            Ok(Self {
                operation_timeout,
                event_channel_capacity,
                responses_limits,
            })
        }

        /// Returns the dispatch timeout: it bounds preflight, retry waits and
        /// each exchange up to its response head, never a streaming body.
        #[must_use]
        pub const fn operation_timeout(self) -> Duration {
            self.operation_timeout
        }

        /// Returns the bounded observation capacity.
        #[must_use]
        pub const fn event_channel_capacity(self) -> usize {
            self.event_channel_capacity
        }

        /// Returns the shared decoder limits.
        #[must_use]
        pub const fn responses_limits(self) -> ResponsesStreamLimits {
            self.responses_limits
        }
    }

    /// Failure to construct a shared-host SuperGrok model.
    #[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
    #[non_exhaustive]
    pub enum XaiLanguageModelConfigError {
        /// The route is not an admitted native SuperGrok subscription route.
        #[error("xAI shared-host execution requires an admitted SuperGrok route")]
        UnsupportedRoute,
        /// A duration or queue bound was zero.
        #[error("xAI shared-host policy bounds must be nonzero")]
        InvalidPolicy,
        /// Shared Responses construction facts were inconsistent.
        #[error("xAI shared Responses construction failed")]
        SharedBinding,
    }

    /// Native SuperGrok model backed exclusively by the shared Responses host.
    ///
    /// The admitted descriptor is immutable. The credential receipt behind it
    /// is renewed before dispatch when the shared store refreshed the grant.
    pub struct XaiLanguageModel {
        target: Mutex<Arc<SuperGrokDispatchTarget>>,
        renewal: AsyncMutex<()>,
        renewal_floor: crate::xai::XaiRenewalFloor,
        admitted_from: Timestamp,
        admitted_until: Timestamp,
        client: crate::exchange::family::Client,
        config: StandardXaiHttpConfig,
        attempt_data: ResponsesAttemptDialectData,
        descriptor: ResolvedModelDescriptor,
        clock: Arc<dyn Clock>,
        #[cfg(test)]
        request_gate: Option<Arc<dyn crate::auth::subscription_limit::SubscriptionRequestGate>>,
    }

    /// One exact credential receipt bound to the shared Responses host. A
    /// renewal replaces the whole target; a prepared call keeps its own.
    struct SuperGrokDispatchTarget {
        resolved: XaiResolvedModel,
        #[cfg_attr(
            target_arch = "wasm32",
            allow(dead_code, reason = "hosted side requests stay native")
        )]
        execution: Arc<SuperGrokResponsesExecution>,
        service: Arc<ResponsesAttemptService<SuperGrokResponsesExecution, SuperGrokDispatchGuard>>,
    }

    type DispatchService =
        Arc<ResponsesAttemptService<SuperGrokResponsesExecution, SuperGrokDispatchGuard>>;

    fn supergrok_authorization() -> Result<
        ResponsesAuthorizationAdapter<SuperGrokResponsesExecution, SuperGrokDispatchGuard>,
        XaiLanguageModelConfigError,
    > {
        Ok(ResponsesAuthorizationAdapter::new(
            PREFLIGHT_REVISION,
            FINAL_AUTHORIZATION_REVISION,
            supergrok_responses_preflight,
            revalidate_supergrok_responses,
        )
        .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?
        .with_credential_rejected(supergrok_credential_rejected)
        .with_transport_failed(SuperGrokDispatchGuard::transport_failed))
    }

    fn dispatch_service(
        client: &crate::exchange::family::Client,
        attempt_data: &ResponsesAttemptDialectData,
        execution: &Arc<SuperGrokResponsesExecution>,
    ) -> Result<DispatchService, XaiLanguageModelConfigError> {
        Ok(Arc::new(
            ResponsesAttemptService::new(
                client.clone(),
                Arc::clone(execution),
                attempt_data.clone(),
                supergrok_authorization()?,
            )
            .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?,
        ))
    }

    impl XaiLanguageModel {
        /// Binds one exact native subscription target to the shared family host.
        pub fn new(
            resolved: XaiResolvedModel,
            client: crate::exchange::family::Client,
        ) -> Result<Self, XaiLanguageModelConfigError> {
            Self::with_config(resolved, client, StandardXaiHttpConfig::default())
        }

        /// Binds one exact target with explicit transport/decoder bounds.
        pub fn with_config(
            resolved: XaiResolvedModel,
            client: crate::exchange::family::Client,
            config: StandardXaiHttpConfig,
        ) -> Result<Self, XaiLanguageModelConfigError> {
            let execution = SuperGrokResponsesExecution::new(resolved.clone(), client.clone())
                .ok_or(XaiLanguageModelConfigError::UnsupportedRoute)?;
            Self::with_execution(resolved, client, config, execution)
        }

        fn with_execution(
            resolved: XaiResolvedModel,
            client: crate::exchange::family::Client,
            config: StandardXaiHttpConfig,
            execution: SuperGrokResponsesExecution,
        ) -> Result<Self, XaiLanguageModelConfigError> {
            let route = resolved.route();
            if !route.is_routable()
                || route.responses_path() != Some(crate::xai::SUPERGROK_RESPONSES_PATH)
                || config.operation_timeout.is_zero()
                || config.event_channel_capacity == 0
            {
                return Err(XaiLanguageModelConfigError::UnsupportedRoute);
            }
            // The descriptor's context evidence is valid only inside the
            // admitting catalog's window; renewal never carries a target out
            // of it.
            let admission = route
                .native_catalog_admission()
                .ok_or(XaiLanguageModelConfigError::UnsupportedRoute)?;
            let (admitted_from, admitted_until) = (admission.observed_at(), admission.expires_at());
            let descriptor = resolved.descriptor().clone();
            let replay = SUPERGROK_RESPONSES_DIALECT
                .replay_projection(
                    descriptor.protocol().clone(),
                    descriptor.model_family().cloned(),
                    descriptor.requested_model().clone(),
                    route
                        .identity()
                        .ok_or(XaiLanguageModelConfigError::UnsupportedRoute)?
                        .account_binding(),
                )
                .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?;
            let authorization = supergrok_authorization()?;
            let response_limits = crate::families::responses::ResponsesResponseLimits::default();
            let target = ResponsesAttemptTarget::from_admitted_target(
                &descriptor,
                route
                    .identity()
                    .ok_or(XaiLanguageModelConfigError::UnsupportedRoute)?
                    .account_binding(),
                supergrok_semantic_revisions()?,
            )
            .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?;
            let attempt_data = ResponsesAttemptDialectData::new(
                SUPERGROK_RESPONSES_DIALECT_REVISION,
                target,
                &client,
                &authorization,
                LedgerPolicy::RESPONSES_FAMILY,
                ResponsesAuthSlots::Primary,
                SUPERGROK_RESPONSES_DIALECT.request_policy(),
                SUPERGROK_RESPONSES_DIALECT.stream_data(descriptor.requested_model()),
                config.responses_limits,
                replay,
                ResponsesStorageMode::Stateless,
                ResponsesProviderErrorPolicy::Grok,
                response_limits,
                None,
                false,
            )
            .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?;
            let execution = Arc::new(execution);
            let service = dispatch_service(&client, &attempt_data, &execution)?;
            Ok(Self {
                target: Mutex::new(Arc::new(SuperGrokDispatchTarget {
                    resolved,
                    execution,
                    service,
                })),
                renewal: AsyncMutex::new(()),
                renewal_floor: crate::xai::XaiRenewalFloor::default(),
                admitted_from,
                admitted_until,
                client,
                config,
                attempt_data,
                descriptor,
                clock: Arc::new(plakous_model::SystemClock),
                #[cfg(test)]
                request_gate: None,
            })
        }

        #[cfg(test)]
        pub(in crate::xai) fn renewal_floor_for_test(&self) -> Option<Timestamp> {
            self.renewal_floor.earliest()
        }

        #[cfg(test)]
        pub(in crate::xai) fn with_subscription_request_gate(
            self,
            gate: Arc<dyn crate::auth::subscription_limit::SubscriptionRequestGate>,
        ) -> Result<Self, XaiLanguageModelConfigError> {
            let resolved = self
                .current_target()
                .map_err(|_| XaiLanguageModelConfigError::SharedBinding)?
                .resolved
                .clone();
            let mut execution =
                SuperGrokResponsesExecution::new(resolved.clone(), self.client.clone())
                    .ok_or(XaiLanguageModelConfigError::UnsupportedRoute)?;
            execution.set_request_gate(Arc::clone(&gate));
            let mut model = Self::with_execution(resolved, self.client, self.config, execution)?;
            model.request_gate = Some(gate);
            Ok(model)
        }

        /// Returns the immutable admitted descriptor.
        #[must_use]
        pub const fn descriptor(&self) -> &ResolvedModelDescriptor {
            &self.descriptor
        }

        /// The session's hosted web and X search side-request executor on
        /// this exact route, login, model and client, at the lowest effort
        /// the model's ladder admits.
        #[cfg(not(target_arch = "wasm32"))]
        #[must_use]
        pub fn retrieval(self: &Arc<Self>) -> crate::xai::XaiRetrieval {
            let effort = crate::families::responses::lowest_responses_effort(
                crate::xai::subscription_model_reasoning_effort_options(
                    self.descriptor.requested_model().as_str(),
                ),
            );
            crate::xai::XaiRetrieval::supergrok(Arc::clone(self), effort)
        }

        /// The session's image generation on the same login and client.
        #[cfg(not(target_arch = "wasm32"))]
        pub fn images(self: &Arc<Self>) -> crate::xai::XaiImages {
            crate::xai::XaiImages::supergrok(Arc::clone(self))
        }

        #[cfg(not(target_arch = "wasm32"))]
        pub(in crate::xai) const fn client(&self) -> &crate::exchange::family::Client {
            &self.client
        }

        /// Revalidates admission exactly as before a model round (renewing a
        /// stale receipt), then authorizes one physical side request
        /// carrying `body` on the current receipt.
        #[cfg(not(target_arch = "wasm32"))]
        pub(in crate::xai) async fn side_request(
            self: &Arc<Self>,
            body: &[u8],
        ) -> Result<(crate::transport::Request, SuperGrokDispatchGuard), &'static str> {
            self.side_request_to(
                crate::xai::SUPERGROK_RESPONSES_PATH,
                "text/event-stream",
                body,
            )
            .await
        }

        /// [`Self::side_request`] to another `path` of the same origin.
        #[cfg(not(target_arch = "wasm32"))]
        pub(in crate::xai) async fn side_request_to(
            self: &Arc<Self>,
            path: &'static str,
            accept: &'static str,
            body: &[u8],
        ) -> Result<(crate::transport::Request, SuperGrokDispatchGuard), &'static str> {
            Arc::clone(self)
                .revalidate_runtime_authority(self.clock.now())
                .await
                .map_err(|_| "SuperGrok admission is no longer current")?;
            let target = self
                .current_target()
                .map_err(|_| "SuperGrok target is unavailable")?;
            crate::xai::native_auth::supergrok_side_request(&target.execution, path, accept, body)
                .await
        }

        /// One claimed refresh of the session's login after a side
        /// request's HTTP 401, as a model round gets; `true` when the grant
        /// was renewed.
        #[cfg(not(target_arch = "wasm32"))]
        pub(in crate::xai) async fn side_request_rejected(&self) -> bool {
            let Ok(target) = self.current_target() else {
                return false;
            };
            supergrok_credential_rejected(&target.execution)
                .await
                .is_ok()
        }

        fn current_target(
            &self,
        ) -> Result<Arc<SuperGrokDispatchTarget>, RuntimeModelAuthorityError> {
            self.target
                .lock()
                .map(|target| Arc::clone(&target))
                .map_err(|_| RuntimeModelAuthorityError::Unavailable)
        }

        fn revalidate_target(
            &self,
            target: &SuperGrokDispatchTarget,
            checked_at: Timestamp,
        ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
            if checked_at >= self.admitted_until {
                crate::xai::route::log_authority_rejection("route.admitted_window");
                return Err(RuntimeModelAuthorityError::Stale);
            }
            target.resolved.route().revalidate_runtime_authority(
                &self.descriptor,
                target.resolved.model().remote_id(),
                self.descriptor.profile(),
                checked_at,
            )
        }

        /// Replaces a stale receipt before any dispatch: one claimed refresh
        /// and exact catalog resolution of the same selection, accepted only
        /// for the same route identity and model semantics. Concurrent callers
        /// note their `checked_at`, wait for one renewal and then check the
        /// receipt it installed, whose observation never postdates the earliest
        /// noted check. A floor left by a cancelled renewal only lowers a later
        /// stamp inside the admitted window.
        async fn renew(
            &self,
            stale: Arc<SuperGrokDispatchTarget>,
            checked_at: Timestamp,
        ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
            // Outside the admitted window no renewal can help: refuse before
            // any refresh, catalog request or wait.
            if checked_at < self.admitted_from || checked_at >= self.admitted_until {
                return Err(RuntimeModelAuthorityError::Stale);
            }
            self.renewal_floor.note(checked_at);
            let _renewal = self.renewal.lock().await;
            // A renewal that failed while this caller waited cleared the floor.
            self.renewal_floor.note(checked_at);
            let current = self.current_target()?;
            if !Arc::ptr_eq(&current, &stale) {
                return self.revalidate_target(&current, checked_at);
            }
            let Some(authority) = stale.resolved.route().credential_authority() else {
                crate::xai::route::log_authority_rejection("route.refresh_unavailable");
                return Err(RuntimeModelAuthorityError::Stale);
            };
            let renewed = authority.renew(&self.renewal_floor).await;
            self.renewal_floor.clear();
            let renewed = renewed.map_err(|error| {
                crate::xai::route::log_authority_rejection("route.renew");
                match error {
                    crate::xai::XaiAuthError::BindingMismatch => {
                        RuntimeModelAuthorityError::ForeignAuthority
                    }
                    _ => RuntimeModelAuthorityError::Stale,
                }
            })?;
            self.install_renewed(&stale, renewed, checked_at)
        }

        fn install_renewed(
            &self,
            stale: &SuperGrokDispatchTarget,
            renewed: crate::xai::XaiRenewedAuthority,
            checked_at: Timestamp,
        ) -> Result<RuntimeModelAuthority, RuntimeModelAuthorityError> {
            let route = stale
                .resolved
                .route()
                .renewed(renewed)
                .map_err(|_| RuntimeModelAuthorityError::ForeignAuthority)?;
            let resolved = stale.resolved.renewed(route).ok_or_else(|| {
                crate::xai::route::log_authority_rejection("route.renewed_target");
                RuntimeModelAuthorityError::ForeignAuthority
            })?;
            let execution = SuperGrokResponsesExecution::new(resolved.clone(), self.client.clone())
                .ok_or(RuntimeModelAuthorityError::ForeignAuthority)?;
            #[cfg(test)]
            let execution = {
                let mut execution = execution;
                if let Some(gate) = &self.request_gate {
                    execution.set_request_gate(Arc::clone(gate));
                }
                execution
            };
            let execution = Arc::new(execution);
            let service = dispatch_service(&self.client, &self.attempt_data, &execution)
                .map_err(|_| RuntimeModelAuthorityError::Invalid)?;
            let target = Arc::new(SuperGrokDispatchTarget {
                resolved,
                execution,
                service,
            });
            let authority = self.revalidate_target(&target, checked_at)?;
            *self
                .target
                .lock()
                .map_err(|_| RuntimeModelAuthorityError::Unavailable)? = target;
            Ok(authority)
        }
    }

    impl fmt::Debug for XaiLanguageModel {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("XaiLanguageModel")
                .field("resolved", &"<redacted exact SuperGrok target>")
                .field("client", &self.client)
                .field("config", &self.config)
                .field("execution", &"shared Responses host")
                .finish_non_exhaustive()
        }
    }

    impl LanguageModel for XaiLanguageModel {
        #[cfg(all(feature = "gateway-client", not(target_arch = "wasm32")))]
        fn recover_round(
            self: Arc<Self>,
            prepared: PreparedCallRecord,
            locator: plakous_model::ModelJournalLocator,
            cancellation: plakous_model::CancellationToken,
        ) -> plakous_model::ModelJournalRecoveryOperation {
            Box::pin(async move {
                Box::pin(crate::families::responses::recover_responses_round(
                    &self.client,
                    &self.attempt_data,
                    &self.descriptor,
                    &CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
                    prepared,
                    locator,
                    cancellation,
                ))
                .await
            })
        }
        fn reference_compaction_trigger(&self) -> Option<u64> {
            self.current_target().ok().and_then(|target| {
                let descriptor = target.resolved.descriptor();
                match descriptor
                    .context_contract()
                    .map(|contract| contract.capacity().rule())
                {
                    Some(CapacityRule::ProviderReservedInput {
                        reported_context_window: Some(window),
                        ..
                    }) => crate::xai::context::grok_reference_compaction_trigger(
                        descriptor.requested_model().as_str(),
                        window,
                    ),
                    _ => None,
                }
            })
        }

        #[cfg(not(target_arch = "wasm32"))]
        fn reachability_probe(&self) -> Option<plakous_model::ReachabilityProbe> {
            let origin = crate::transport::Origin::parse(
                self.current_target()
                    .ok()?
                    .resolved
                    .route()
                    .origin()?
                    .as_str(),
            )
            .ok()?;
            Some(crate::families::responses::bind_reachability_probe(
                self.client.clone(),
                origin,
                self.current_target()
                    .ok()?
                    .resolved
                    .descriptor()
                    .route()
                    .clone(),
            ))
        }

        fn revalidate_runtime_authority(
            self: Arc<Self>,
            checked_at: Timestamp,
        ) -> RuntimeModelAuthorityOperation {
            Box::pin(async move {
                let target = self.current_target()?;
                if checked_at < self.admitted_from || checked_at >= self.admitted_until {
                    return Err(RuntimeModelAuthorityError::Stale);
                }
                let authority = target
                    .resolved
                    .route()
                    .credential_authority()
                    .ok_or(RuntimeModelAuthorityError::Unavailable)?;
                authority.observe().await?;
                let reader = Arc::clone(authority);
                let checked = crate::xai::native_auth::read_authority(move || {
                    reader.ensure_credential_ready()
                })
                .await?
                .and_then(|()| self.revalidate_target(&target, checked_at));
                let result = match checked {
                    Err(RuntimeModelAuthorityError::Stale) => self.renew(target, checked_at).await,
                    result => result,
                };
                if result.is_err() {
                    let current = self.current_target()?;
                    let reader = Arc::clone(
                        current
                            .resolved
                            .route()
                            .credential_authority()
                            .ok_or(RuntimeModelAuthorityError::Unavailable)?,
                    );
                    reader.observe().await?;
                    crate::xai::native_auth::read_authority(move || {
                        reader.ensure_credential_ready()
                    })
                    .await?
                    .or_else(|error| {
                        if error == RuntimeModelAuthorityError::Stale {
                            Ok(())
                        } else {
                            Err(error)
                        }
                    })?;
                }
                result
            })
        }

        fn wait_for_runtime_authority(
            self: Arc<Self>,
        ) -> plakous_model::RuntimeModelAuthorityWaitOperation {
            Box::pin(async move {
                let stale = self.current_target()?;
                let authority = stale
                    .resolved
                    .route()
                    .credential_authority()
                    .ok_or(RuntimeModelAuthorityError::Unavailable)?;
                let mut delay = Duration::from_millis(250);
                let mut previous = None;
                loop {
                    if !Arc::ptr_eq(&self.current_target()?, &stale) {
                        return Ok(());
                    }
                    authority.observe().await?;
                    let reader = Arc::clone(authority);
                    let observation =
                        crate::xai::native_auth::read_authority(move || reader.ready_selection())
                            .await?;
                    if previous.as_ref() != Some(&observation) {
                        delay = Duration::from_millis(250);
                    }
                    previous = Some(observation.clone());
                    match observation {
                        Ok(selection) => {
                            let _renewal = self.renewal.lock().await;
                            if !Arc::ptr_eq(&self.current_target()?, &stale) {
                                return Ok(());
                            }
                            match authority
                                .renew_ready(&selection, &self.renewal_floor, self.clock.as_ref())
                                .await
                            {
                                Ok(renewed) => {
                                    self.install_renewed(&stale, renewed, self.clock.now())?;
                                    return Ok(());
                                }
                                Err(RuntimeModelAuthorityError::AwaitingCredential) => {}
                                Err(error) => return Err(error),
                            }
                        }
                        Err(
                            RuntimeModelAuthorityError::AwaitingCredential
                            | RuntimeModelAuthorityError::Stale,
                        ) => {}
                        Err(error) => return Err(error),
                    }
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(2));
                }
            })
        }

        fn prepare_call(
            self: Arc<Self>,
            plan: ValidatedRequestPlan,
            context: ModelPreparationContext,
        ) -> Result<PreparedModelCall, ModelPreparationError> {
            if let Some(projection) = plan.request().tool_projection() {
                let target = projection.target();
                if target.protocol() != self.descriptor.protocol().as_str()
                    || target.integration_profile() != self.descriptor.profile().as_str()
                    || target.family()
                        != self
                            .descriptor
                            .model_family()
                            .map_or("", plakous_model::ModelFamilyId::as_str)
                    || target.requested_model() != self.descriptor.requested_model().as_str()
                    || target.effective_model() != self.descriptor.requested_model().as_str()
                {
                    return Err(ModelPreparationError::rejected(
                        ModelPreparationErrorKind::InvalidConfiguration,
                        "SuperGrok compiled tool projection does not match the admitted exact target",
                    ));
                }
            }
            self.descriptor.validate_plan_binding(&plan)?;
            self.descriptor
                .validate_plan_admission(plan.request(), &plan)?;
            context
                .authority()
                .validate(&self.descriptor, context.prepared_at())?;
            let target = self.current_target()?;
            let selected = self.revalidate_target(&target, context.prepared_at())?;
            if !selected.same_selected_authority(context.authority()) {
                return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
            }

            let request = plan.request();
            let effort = match request.reasoning() {
                ReasoningPolicy::Disabled => None,
                ReasoningPolicy::Enabled { effort, .. } => effort,
                _ => {
                    return Err(preparation_rejection(
                        ModelPreparationErrorKind::InvalidRequest,
                        "SuperGrok reasoning policy is not admitted",
                    ));
                }
            };
            let exact_efforts = crate::xai::subscription_model_reasoning_effort_options(
                target.resolved.model().remote_id().as_str(),
            );
            if effort
                .as_ref()
                .is_some_and(|effort| !exact_efforts.contains(effort))
                || !SUPERGROK_RESPONSES_DIALECT.supports_reasoning_effort(effort.as_ref())
            {
                return Err(preparation_rejection(
                    ModelPreparationErrorKind::InvalidRequest,
                    "SuperGrok reasoning effort is not admitted",
                ));
            }
            if request.tools().iter().any(|tool| {
                is_unprojected_string_custom_tool_definition(request, tool.definition())
            }) {
                return Err(preparation_rejection(
                    ModelPreparationErrorKind::InvalidRequest,
                    "SuperGrok does not admit custom tools",
                ));
            }
            let canonical_tools = canonical_local_tools(request);
            let expected_model = self
                .descriptor
                .reported_model()
                .unwrap_or(self.descriptor.requested_model())
                .clone();
            let canonical = ResponsesCanonicalDialectData::grok(expected_model, canonical_tools)
                .map_err(|_| {
                    preparation_rejection(
                        ModelPreparationErrorKind::InvalidConfiguration,
                        "SuperGrok canonical projection facts are invalid",
                    )
                })?;
            let authority = request_authority(
                &target.resolved,
                &plan,
                context.authority(),
                context
                    .cache_affinity()
                    .map(plakous_model::ModelCacheAffinity::identity),
            )?;
            let replay_bridge = active_replay_bridge(
                context.active_family_artifact(),
                request,
                authority.clone(),
                context.prepared_at(),
            )?;
            let artifact_binding = authority.artifact_binding().clone();
            let prepared_attempt = prepare_responses_attempt(
                authority,
                request,
                replay_bridge
                    .as_ref()
                    .map(ResponsesArtifactReplayBridge::context),
                &self.attempt_data,
            )
            .map_err(|error| {
                preparation_rejection(
                    error.preparation_error_kind(),
                    format!("SuperGrok request lowering or serialization failed: {error}"),
                )
            })?;
            let wire_digest = prepared_attempt.wire_digest();
            let wire_size = u64::try_from(prepared_attempt.wire_size()).map_err(|_| {
                preparation_rejection(
                    ModelPreparationErrorKind::ResourceLimit,
                    "SuperGrok prepared request exceeds addressable size",
                )
            })?;
            let count_observation = match self.descriptor.context_contract() {
                None => None,
                #[cfg(test)]
                Some(contract)
                    if contract.measurements().iter().any(|certificate| {
                        certificate.certificate_id() == TEST_MEASUREMENT_CERTIFICATE_ID
                    }) =>
                {
                    Some(
                        CountObservation::new(
                            TEST_MEASUREMENT_CERTIFICATE_ID,
                            TEST_MEASUREMENT_CERTIFICATE_REVISION,
                            wire_size,
                        )
                        .map_err(|_| {
                            preparation_rejection(
                                ModelPreparationErrorKind::InvalidConfiguration,
                                "SuperGrok test measurement fixture is invalid",
                            )
                        })?,
                    )
                }
                Some(_) => {
                    let counts = prepared_attempt
                        .wire_occurrence_counts()
                        .copied()
                        .ok_or_else(|| {
                            preparation_rejection(
                                ModelPreparationErrorKind::Projection,
                                "SuperGrok wire grammar is outside the release-verified estimator",
                            )
                        })?;
                    Some(
                        crate::xai::context::count_observation(
                            target.resolved.model().remote_id().as_str(),
                            wire_size,
                            counts,
                        )
                        .map_err(|_| {
                            preparation_rejection(
                                ModelPreparationErrorKind::ResourceLimit,
                                "SuperGrok context upper-bound estimation failed",
                            )
                        })?,
                    )
                }
            };
            let token_projection =
                PreparedTokenProjection::new(wire_digest, wire_size, count_observation)?
                    .with_wire_analysis(
                        prepared_attempt.body().as_ref(),
                        Some(plakous_model::CONSERVATIVE_IMAGE_MAX_TOKENS),
                        &context,
                    )?;
            #[cfg(test)]
            let fixture_contract = self.descriptor.context_contract().is_some_and(|contract| {
                contract.measurements().iter().any(|certificate| {
                    certificate.certificate_id() == TEST_MEASUREMENT_CERTIFICATE_ID
                })
            });
            #[cfg(not(test))]
            let fixture_contract = false;
            let output_limit = if fixture_contract {
                prepared_attempt
                    .enforced_output_tokens()
                    .map(|tokens| {
                        PreparedOutputLimit::enforced_wire_maximum(
                            tokens,
                            "max_output_tokens",
                            wire_digest,
                            crate::xai::XAI_RESPONSES_ADAPTER_REVISION,
                        )
                    })
                    .transpose()?
            } else {
                None
            };
            let cache_use = match (
                context.active_family_artifact(),
                context
                    .cache_affinity()
                    .map(plakous_model::ModelCacheAffinity::identity),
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
            };
            let projection = PreparedModelProjection::new(
                &self.descriptor,
                &plan,
                &context,
                ProtocolId::new(RESPONSES_FAMILY).map_err(|_| {
                    preparation_rejection(
                        ModelPreparationErrorKind::InvalidConfiguration,
                        "Responses protocol-family identity is invalid",
                    )
                })?,
                crate::xai::XAI_RESPONSES_ADAPTER_REVISION,
                GROK_PROJECTION_REVISION,
                GROK_ACCOUNTING_REVISION,
                wire_digest,
                wire_size,
                token_projection,
                cache_use,
                output_limit,
            )?;
            let record =
                PreparedCallRecord::for_prepared(&self.descriptor, &plan, projection, &context)?;
            let execution = PreparedResponsesModelExecution::new(
                prepared_attempt,
                canonical,
                CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
                CanonicalIdSources::with_clock(Arc::clone(&self.clock)),
                replay_bridge
                    .as_ref()
                    .map_or_default(|bridge| bridge.hosted_programs().clone()),
                plan,
                artifact_binding,
                Arc::clone(&self.clock),
                self.descriptor.clone(),
                self.config.event_channel_capacity(),
                None,
            )
            .map_err(|_| {
                preparation_rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    "SuperGrok prepared execution facts are inconsistent",
                )
            })?;
            let clock = Arc::clone(&self.clock);
            let timeout = self.config.operation_timeout();
            #[cfg(all(
                feature = "gateway-client",
                any(not(target_arch = "wasm32"), feature = "openai")
            ))]
            let deferred = self.client.journals_relay();
            #[cfg(not(all(
                feature = "gateway-client",
                any(not(target_arch = "wasm32"), feature = "openai")
            )))]
            let deferred = false;
            Ok(PreparedModelCall::new(record, move |call_context| {
                Box::pin(async move {
                    let service = Arc::clone(
                        &self
                            .current_target()
                            .map_err(ModelPreparationError::from)
                            .map_err(plakous_model::ModelError::from)?
                            .service,
                    );
                    let deadline = operation_deadline(clock.as_ref(), timeout, None);
                    start_prepared_responses_model_call(execution, service, call_context, deadline)
                        .await
                })
            })
            .with_deferred_dispatch(deferred))
        }
    }

    fn request_authority(
        resolved: &XaiResolvedModel,
        plan: &ValidatedRequestPlan,
        runtime: &RuntimeModelAuthority,
        cache_affinity: Option<Digest>,
    ) -> Result<ResponsesRequestAuthority, ModelPreparationError> {
        let identity = resolved.route().identity().ok_or_else(|| {
            preparation_rejection(
                ModelPreparationErrorKind::InvalidConfiguration,
                "SuperGrok route identity is unavailable",
            )
        })?;
        if identity.account_binding() != runtime.account_binding() {
            return Err(RuntimeModelAuthorityError::ForeignAuthority.into());
        }
        ResponsesRequestAuthority::from_admitted_operation(
            resolved.descriptor(),
            plan,
            plan.request(),
            runtime.account_binding(),
            supergrok_semantic_revisions().map_err(|_| {
                preparation_rejection(
                    ModelPreparationErrorKind::InvalidConfiguration,
                    "SuperGrok semantic revisions are invalid",
                )
            })?,
            cache_affinity,
            ResponsesStoragePolicy::Stateless,
        )
        .map_err(|error| {
            let message = match error {
                crate::families::responses::ResponsesReplayError::IncompleteAuthority => {
                    "SuperGrok request authority is incomplete for the admitted operation"
                }
                crate::families::responses::ResponsesReplayError::AuthorityConstruction => {
                    "SuperGrok request authority identity construction failed"
                }
                _ => "SuperGrok request authority does not match the admitted operation",
            };
            preparation_rejection(ModelPreparationErrorKind::InvalidRequest, message)
        })
    }

    fn supergrok_semantic_revisions()
    -> Result<ResponsesSemanticRevisions, XaiLanguageModelConfigError> {
        ResponsesSemanticRevisions::new(5, 4, 5)
            .map_err(|_| XaiLanguageModelConfigError::SharedBinding)
    }

    fn operation_deadline(
        clock: &dyn Clock,
        timeout: Duration,
        requested: Option<Timestamp>,
    ) -> Instant {
        let now = Instant::now();
        let configured = now.checked_add(timeout).unwrap_or(now);
        let Some(requested) = requested else {
            return configured;
        };
        let wall_now = clock.now();
        if requested <= wall_now {
            return now;
        }
        now.checked_add(Duration::from_secs(
            requested.seconds().saturating_sub(wall_now.seconds()),
        ))
        .map_or(configured, |deadline| deadline.min(configured))
    }

    fn active_replay_bridge(
        active: Option<&plakous_model::ActiveFamilyArtifact>,
        request: &plakous_model::ModelRequest,
        authority: ResponsesRequestAuthority,
        now: Timestamp,
    ) -> Result<Option<ResponsesArtifactReplayBridge>, ModelPreparationError> {
        let Some(active) = active else {
            return Ok(None);
        };
        match ResponsesArtifactReplayBridge::from_active_artifact(
            active,
            request,
            authority,
            SUPERGROK_RESPONSES_DIALECT.output_item_replay(),
            Some(SUPERGROK_RESPONSES_DIALECT.opaque_output_replay()),
            None,
            now,
        ) {
            Ok(bridge) => Ok(Some(bridge)),
            // The artifact continues a different canonical prefix or was
            // produced under a different stable prefix, so it is not this
            // request's to reuse. Prepare fresh rather than refusing: a
            // compaction fold, a qualification probe and a replaced turn all
            // legitimately differ. The tool-free operation-budget wrap-up does
            // not: the binding leaves tool selection out, so it keeps replay.
            Err(error) if error.artifact_is_not_for_this_request() => Ok(None),
            Err(error) => Err(preparation_rejection(
                ModelPreparationErrorKind::InvalidRequest,
                format!("SuperGrok active Responses artifact is not reusable: {error}"),
            )),
        }
    }

    fn preparation_rejection(
        kind: ModelPreparationErrorKind,
        message: impl AsRef<str>,
    ) -> ModelPreparationError {
        ModelPreparationError::rejected(kind, message)
    }

    #[cfg(test)]
    fn covered_projection_after_output(
        plan: &ValidatedRequestPlan,
        output: &[plakous_model::ConversationItem],
    ) -> Result<plakous_model::CanonicalItemPrefixIdentity, std::io::Error> {
        plan.request()
            .input()
            .staged_canonical_item_prefix_identity(output)
            .map_err(std::io::Error::other)
    }

    #[cfg(test)]
    #[allow(
        clippy::expect_used,
        clippy::unwrap_used,
        reason = "unit tests use bounded fixture assertions"
    )]
    mod tests;
}

#[cfg(feature = "xai-native-auth")]
pub use shared_host_model::{StandardXaiHttpConfig, XaiLanguageModel, XaiLanguageModelConfigError};
