#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
mod catalog_share;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
mod gateway_reresolve;
#[cfg(all(
    feature = "gateway-client",
    any(feature = "claude", feature = "codex", feature = "grok")
))]
mod gateway_routes;
#[cfg(all(feature = "gateway-client", any(feature = "codex", feature = "grok")))]
pub use catalog_share::{CatalogKey, CatalogShare, ShareFuture};
#[cfg(all(feature = "gateway-client", feature = "codex"))]
pub use gateway_routes::GatewayCodexCatalog;
#[cfg(all(feature = "gateway-client", feature = "claude"))]
pub use gateway_routes::claude_with_gateway;
#[cfg(all(feature = "gateway-client", feature = "grok"))]
pub use gateway_routes::grok_with_gateway;
#[cfg(all(
    feature = "gateway-client",
    any(feature = "claude", feature = "codex", feature = "grok")
))]
pub use gateway_routes::{
    GatewaySubscriptionError, GatewaySubscriptionRoute, gateway_route_selection,
};
#[cfg(all(feature = "gateway-client", feature = "codex"))]
pub use plakous_providers::routes::codex_oauth::CodexCatalogSnapshot;
#[cfg(all(feature = "gateway-client", feature = "grok"))]
pub use plakous_providers::routes::supergrok_oauth::XaiCatalogSnapshot;
