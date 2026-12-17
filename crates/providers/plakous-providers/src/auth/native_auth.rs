//! Provider-neutral primitives shared by native subscription adapters.

use plakous_model::{ProviderConfigurationError, ProviderSemanticEvidence};
use serde::Serialize;

/// Encodes the adapter-owned semantic projection without changing its JSON shape.
///
/// # Errors
///
/// Returns the same identity error for invalid serialization or evidence.
pub fn semantic_provider_evidence(
    revision: u32,
    projection: &impl Serialize,
) -> Result<ProviderSemanticEvidence, ProviderConfigurationError> {
    let bytes = serde_json::to_vec(projection).map_err(|_| ProviderConfigurationError::Identity)?;
    ProviderSemanticEvidence::new(revision, bytes)
}

/// The current Unix time in whole seconds: the system clock natively, the
/// host scope's clock on wasm32. `None` before the epoch or outside a host
/// scope.
#[must_use]
pub fn unix_seconds() -> Option<u64> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .map(|elapsed| elapsed.as_secs())
    }
    #[cfg(target_arch = "wasm32")]
    {
        plakous_model::local_runtime::wall_now().map(plakous_model::Timestamp::seconds)
    }
}
