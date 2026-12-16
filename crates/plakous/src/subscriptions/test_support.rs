//! Explicit qualification-only native resolution from caller-owned model doubles.

use super::NativeToolMode;
use super::resolution::{ResolvedNativeModel, ResolvedProvider, SubscriptionResolutionEvidence};
use plakous_model::{ConfiguredLanguageModel, Timestamp};
pub use plakous_providers::transport::Origin as TestDialOrigin;

/// Supplies native construction evidence without credentials or inference.
/// This test-support seam has no supported embedder stability claim.
///
/// # Errors
/// Returns invalid fixed fixture time.
pub fn resolved_provider(
    configured: ConfiguredLanguageModel,
    native_tool_mode: Option<NativeToolMode>,
) -> Result<ResolvedProvider, Box<dyn std::error::Error>> {
    let descriptor = configured.registered().descriptor().clone();
    let model = configured.model();
    let route = configured.configuration().selected().route();
    let evidence = SubscriptionResolutionEvidence {
        credential_selection_epoch: "binding-fixture-epoch".into(),
        route_fingerprint: route.route().as_str().to_owned(),
        adapter_revision: "binding-fixture-adapter".into(),
        catalog_expires_at: Timestamp::new(u64::MAX / 4, 0)?,
        exact: None,
    };
    Ok(ResolvedProvider {
        model: ResolvedNativeModel {
            service_tiers: Vec::new(),
            selected_model: descriptor.requested_model().clone(),
            descriptor,
            model,
            evidence,
            retrieval: None,
            image_gen: None,
        },
        configured,
        native_tool_mode,
        reresolution: None,
    })
}
