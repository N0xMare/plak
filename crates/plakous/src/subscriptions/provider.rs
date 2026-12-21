//! The built-in native providers and their pinned route tuples.

use super::{ModelId, NativeProvider, NativeSubscriptionError};
use plakous_model::ProviderRouteSelection;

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
    vertical
        .notice()
        .provider
        .pins()
        .and_then(|pins| pins.selection(requested_model))
        .ok_or(NativeSubscriptionError::Internal)
}
