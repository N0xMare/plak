use super::{CodingPresentation, RouteCapability, RouteKind};

/// Gateway route facts; the binding, not this table, selects its exact wire.
pub static OPENROUTER: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "openrouter",
    aliases: &["openrouter"],
    kind: RouteKind::OpenRouter,
    presentation: CodingPresentation::Pi,
    protocol: None,
    native_ptc_refusal: "OpenRouter has no native programmatic tool calling (native-ptc) enrolled; \
     use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: false,
    usage_label: crate::hosted::account::Vertical::OpenRouter.usage_label(),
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
