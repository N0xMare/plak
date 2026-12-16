//! The built-in native providers and their pinned route tuples.

use super::{
    CredentialSelectionId, ModelAdapterProfileId, ModelId, NativeSubscriptionError, PRIMARY_SLOT,
    ProtocolId, ProviderAuthorityClassId, ProviderProfileRevisionId, ProviderRouteSelection,
    RouteId,
};

pub use crate::native_provider::NativeProvider;

pub(super) struct RoutePins {
    pub(super) protocol: &'static str,
    pub(super) route: &'static str,
    pub(super) adapter_revision: &'static str,
    pub(super) source_revision: &'static str,
}

impl NativeProvider {
    /// Release-owned hosted retrieval facts for this compiled native route.
    #[must_use]
    pub fn hosted_retrieval(self) -> Option<plakous_model::HostedRetrievalTable> {
        super::vertical::vertical(self).map(super::vertical::NativeVertical::hosted_retrieval)
    }

    /// The provider's model-specific output ceiling, when this route has one.
    #[must_use]
    pub fn maximum_output_tokens(self, model: &str) -> Option<u32> {
        super::vertical::vertical(self).and_then(|vertical| vertical.maximum_output_tokens(model))
    }

    /// Whether this exact native route was compiled into the facade.
    #[must_use]
    pub fn is_compiled(self) -> bool {
        super::vertical::vertical(self).is_some()
    }
}

/// Materializes the complete pinned route/auth tuple for one explicit native
/// provider and literal model selection.
///
/// This does not choose a provider, credential slot, or model. It exposes the
/// immutable integration facts needed to construct a complete
/// [`SelectedProviderConfiguration`](super::SelectedProviderConfiguration)
/// without duplicating provider pins in an application.
///
/// # Errors
///
/// Returns [`NativeSubscriptionError::Internal`] if a pinned identifier does
/// not validate.
pub fn native_provider_route_selection(
    provider: NativeProvider,
    requested_model: ModelId,
) -> Result<ProviderRouteSelection, NativeSubscriptionError> {
    route_selection(
        super::vertical::require_vertical(provider)?,
        requested_model,
    )
}

pub(super) fn route_selection(
    vertical: &dyn super::vertical::NativeVertical,
    requested_model: ModelId,
) -> Result<ProviderRouteSelection, NativeSubscriptionError> {
    let pins = vertical.route_ids();
    let profile = ModelAdapterProfileId::new(vertical.notice().profile_id)
        .map_err(|_| NativeSubscriptionError::Internal)?;
    Ok(ProviderRouteSelection::new(
        ProtocolId::new(pins.protocol).map_err(|_| NativeSubscriptionError::Internal)?,
        RouteId::new(pins.route).map_err(|_| NativeSubscriptionError::Internal)?,
        profile.clone(),
        ProviderProfileRevisionId::new(pins.adapter_revision)
            .map_err(|_| NativeSubscriptionError::Internal)?,
        profile,
        ProviderProfileRevisionId::new(pins.source_revision)
            .map_err(|_| NativeSubscriptionError::Internal)?,
        ProviderAuthorityClassId::new("oauth-subscription")
            .map_err(|_| NativeSubscriptionError::Internal)?,
        CredentialSelectionId::new(PRIMARY_SLOT).map_err(|_| NativeSubscriptionError::Internal)?,
        requested_model,
    ))
}
