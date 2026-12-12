//! The built-in native providers and their pinned route tuples.

use super::{
    CredentialSelectionId, ModelAdapterProfileId, ModelId, NativeSubscriptionError, PRIMARY_SLOT,
    ProtocolId, ProviderAuthorityClassId, ProviderProfileRevisionId, ProviderRouteSelection,
    RouteId,
};

pub use crate::native_provider::NativeProvider;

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
    let ids = super::vertical::require_vertical(provider)?.route_ids();
    Ok(ProviderRouteSelection::new(
        ProtocolId::new(ids.0).map_err(|_| NativeSubscriptionError::Internal)?,
        RouteId::new(ids.1).map_err(|_| NativeSubscriptionError::Internal)?,
        ModelAdapterProfileId::new(ids.2).map_err(|_| NativeSubscriptionError::Internal)?,
        ProviderProfileRevisionId::new(ids.3).map_err(|_| NativeSubscriptionError::Internal)?,
        ModelAdapterProfileId::new(ids.4).map_err(|_| NativeSubscriptionError::Internal)?,
        ProviderProfileRevisionId::new(ids.5).map_err(|_| NativeSubscriptionError::Internal)?,
        ProviderAuthorityClassId::new("oauth-subscription")
            .map_err(|_| NativeSubscriptionError::Internal)?,
        CredentialSelectionId::new(PRIMARY_SLOT).map_err(|_| NativeSubscriptionError::Internal)?,
        requested_model,
    ))
}
