//! Resolved native models and providers, and resolution errors.

use super::{
    Arc, CompiledProviderConfiguration, ConfiguredLanguageModel, Digest, DigestDomain, DigestError,
    LanguageModel, ModelId, NativeToolMode, NativeToolModeRequirementError,
    ResolvedModelDescriptor, RuntimeAdmissionWitness, RuntimeModelAuthority, Timestamp,
    require_exact_native_tool_mode, reresolve,
};

/// One gated native model resolution with fresh account-scoped evidence.
///
/// Credential material stays inside the returned [`LanguageModel`].
pub struct ResolvedNativeModel {
    pub(super) service_tiers: Vec<String>,
    pub(super) selected_model: ModelId,
    pub(super) descriptor: ResolvedModelDescriptor,
    pub(super) model: Arc<dyn LanguageModel>,
    pub(super) evidence: SubscriptionResolutionEvidence,
    /// The route's hosted-retrieval port on the same model and grant.
    pub(super) retrieval: Option<Arc<dyn plakous_tools::RetrievalPort>>,
    /// The route's image generation port on the same model and grant.
    pub(super) image_gen: Option<Arc<dyn crate::packs::web::ImageGenPort>>,
}

/// One exact native provider resolution carrying both the executable model and
/// the complete selected-to-effective configuration authority.
pub struct ResolvedProvider {
    pub(super) model: ResolvedNativeModel,
    pub(super) configured: ConfiguredLanguageModel,
    pub(super) native_tool_mode: Option<NativeToolMode>,
    pub(super) reresolution: Option<Arc<reresolve::Reresolution>>,
}

impl ResolvedProvider {
    /// The route's hosted-retrieval port bound to the same model, account
    /// and credential, when the route has one.
    #[must_use]
    pub fn retrieval_port(&self) -> Option<Arc<dyn plakous_tools::RetrievalPort>> {
        self.model.retrieval.clone()
    }

    /// The route's image generation port bound to the same model, account
    /// and credential, when the route has one.
    #[must_use]
    pub fn image_gen_port(&self) -> Option<Arc<dyn crate::packs::web::ImageGenPort>> {
        self.model.image_gen.clone()
    }

    /// Returns the exact resolved model handle.
    #[must_use]
    pub fn model(&self) -> Arc<dyn LanguageModel> {
        self.configured.model()
    }

    /// Returns the complete provider configuration authority.
    #[must_use]
    pub const fn configuration(&self) -> &CompiledProviderConfiguration {
        self.configured.configuration()
    }

    /// Returns the exact catalog-selected model.
    #[must_use]
    pub const fn selected_model(&self) -> &ModelId {
        self.model.selected_model()
    }

    /// Returns the route adapter revision this build resolved: a build
    /// constant that feeds the model binding digest, never credential bytes.
    #[must_use]
    pub fn adapter_revision(&self) -> &str {
        &self.model.evidence.adapter_revision
    }

    /// Returns the fresh execution authority obtained during this resolution.
    #[must_use]
    pub const fn initial_authority(&self) -> &RuntimeModelAuthority {
        self.configured.initial_authority()
    }

    /// Returns a one-way binding to the exact selected login epoch. A fresh
    /// credential generation preserves this value; relogin does not.
    ///
    /// # Errors
    ///
    /// Returns the digest error if the binding input cannot be hashed.
    pub fn credential_selection_binding(&self) -> Result<Digest, DigestError> {
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"plakous/native-credential-selection-v1",
                self.model.evidence.credential_selection_epoch.as_bytes(),
            ],
        )
    }

    /// Returns the sealed model/configuration aggregate for agent construction.
    #[must_use]
    pub fn configured_model(&self) -> ConfiguredLanguageModel {
        self.configured.clone()
    }

    /// Returns the exact native tool mode admitted by fresh resolution evidence.
    ///
    /// Non-Codex providers and missing or unknown catalog values return `None`.
    /// No model-name, shell, route, or neighboring-catalog inference is used.
    #[must_use]
    pub const fn native_tool_mode(&self) -> Option<NativeToolMode> {
        self.native_tool_mode
    }

    /// Requires one exact native tool mode before product dispatch is constructed.
    ///
    /// # Errors
    ///
    /// Returns [`NativeToolModeRequirementError`] when evidence admitted a
    /// different mode or did not admit a recognized mode.
    pub const fn require_native_tool_mode(
        &self,
        required: NativeToolMode,
    ) -> Result<(), NativeToolModeRequirementError> {
        require_exact_native_tool_mode(self.native_tool_mode, required)
    }
}

impl ResolvedNativeModel {
    /// Returns the exact catalog model that was selected.
    #[must_use]
    pub const fn selected_model(&self) -> &ModelId {
        &self.selected_model
    }

    /// Returns the resolved model handle admitted for inference.
    #[must_use]
    pub fn model(&self) -> Arc<dyn LanguageModel> {
        Arc::clone(&self.model)
    }

    /// Returns the exact immutable descriptor retained by resolution evidence.
    #[must_use]
    pub const fn descriptor(&self) -> &ResolvedModelDescriptor {
        &self.descriptor
    }
}

pub(super) struct SubscriptionResolutionEvidence {
    pub(super) credential_selection_epoch: String,
    pub(super) route_fingerprint: String,
    pub(super) adapter_revision: String,
    pub(super) catalog_expires_at: Timestamp,
    pub(super) exact: Option<ExactNativeEvidence>,
}

pub(super) enum ExactNativeEvidence {
    #[cfg(feature = "codex")]
    Codex(Box<plakous_providers::openai::CodexModelResolutionEvidence>),
    #[cfg(feature = "grok")]
    Xai(Box<plakous_providers::xai::XaiModelResolutionEvidence>),
}

// Both Responses dialects expose the same authenticated facts, but Codex
// gives us digests where xAI gives us strings. Keep the original receipt for
// compilation and project only the fields used by re-resolution.
#[cfg(any(feature = "codex", feature = "grok"))]
macro_rules! resolve_receipt {
    ($variant:ident, $receipt:ident, $model:ident, $attach:ident) => {{
        let refuse = |error| NativeModelResolutionError::after_selection($model.clone(), error);
        let descriptor = $receipt
            .validated_descriptor()
            .map_err(|_| refuse(NativeSubscriptionError::ResolutionEvidenceRejected))?
            .clone();
        let authority = if $attach {
            Some(
                RuntimeModelAuthority::new(
                    &descriptor,
                    $receipt.account_fingerprint(),
                    $receipt.credential_authority_binding(),
                    $receipt.selected_credential_generation(),
                    $receipt.catalog_observed_at(),
                    Some($receipt.catalog_expires_at()),
                )
                .map_err(|_| {
                    refuse(NativeSubscriptionError::ProviderAuthorityRevalidationRejected)
                })?,
            )
        } else {
            None
        };
        let evidence = SubscriptionResolutionEvidence {
            credential_selection_epoch: $receipt.credential_selection_epoch().to_string(),
            route_fingerprint: $receipt.route_fingerprint().to_string(),
            adapter_revision: $receipt.adapter_revision().to_owned(),
            catalog_expires_at: $receipt.catalog_expires_at(),
            exact: Some(ExactNativeEvidence::$variant(Box::new($receipt))),
        };
        (descriptor, evidence, authority)
    }};
}
#[cfg(any(feature = "codex", feature = "grok"))]
pub(super) use resolve_receipt;

impl SubscriptionResolutionEvidence {
    pub(super) fn admission_witness(&self) -> Option<&RuntimeAdmissionWitness> {
        #[cfg(feature = "grok")]
        if let Some(ExactNativeEvidence::Xai(receipt)) = &self.exact {
            return Some(receipt.runtime_admission_witness());
        }
        None
    }

    pub(super) fn tool_mode(&self) -> Option<NativeToolMode> {
        #[cfg(feature = "codex")]
        if let Some(ExactNativeEvidence::Codex(receipt)) = &self.exact {
            return super::codex::facade_native_tool_mode(receipt.tool_mode());
        }
        None
    }

    pub(super) fn window_provider(&self) -> Option<std::mem::Discriminant<ExactNativeEvidence>> {
        self.exact.as_ref().map(std::mem::discriminant)
    }
}

#[cfg(any(feature = "codex", feature = "grok"))]
pub(super) fn responses_configuration_error(
    error: plakous_providers::families::responses::ResponsesProviderConfigurationError,
) -> super::NativeSubscriptionError {
    use super::NativeSubscriptionError as Refusal;
    use plakous_providers::families::responses::ResponsesProviderConfigurationError as Error;
    match error {
        Error::PolicyMismatch(field) => Refusal::ProviderConfigurationPolicyMismatch(field),
        Error::Identity => Refusal::ProviderConfigurationIdentityRejected,
        Error::ProviderConfiguration(error) => Refusal::ProviderConfigurationCompileRejected(error),
        _ => Refusal::ProviderConfigurationRejected,
    }
}
