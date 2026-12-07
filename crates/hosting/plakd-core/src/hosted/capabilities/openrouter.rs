use super::{CodingPresentation, RouteCapability, RouteKind};

/// Gateway route facts; the binding, not this table, selects its exact wire.
pub static OPENROUTER: RouteCapability = RouteCapability {
    #[cfg(not(target_arch = "wasm32"))]
    review_deadline,
    hosted_retrieval,
    account: "openrouter",
    aliases: &["openrouter"],
    kind: RouteKind::OpenRouter,
    presentation: CodingPresentation::Pi,
    protocol: None,
    #[cfg(not(target_arch = "wasm32"))]
    catalog_label: "OpenRouter",
    native_ptc_refusal: "OpenRouter has no native programmatic tool calling (native-ptc) enrolled; \
     use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: false,
    usage_label: crate::hosted::account::Vertical::OpenRouter.usage_label(),
    #[cfg(not(target_arch = "wasm32"))]
    subscription_label: None,
};

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::openrouter::OPENROUTER_HOSTED_RETRIEVAL)
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::OPENROUTER_HOSTED_RETRIEVAL)
}
#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn review_deadline() -> Option<u64> {
    Some(plakous::openrouter::OPENROUTER_CHAT_REVIEW_DUE_AT)
}
