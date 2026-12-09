use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::ResolvedProtocol;
use plakous::subscriptions::NativeProvider;

/// Grok subscription route facts, independent of direct xAI API credentials.
pub static GROK: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "grok",
    aliases: &["grok", "supergrok", "xai-oauth"],
    kind: RouteKind::Native(NativeProvider::Xai),
    presentation: CodingPresentation::Grok,
    protocol: Some(ResolvedProtocol::Responses),
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Grok.usage_label(),
};

#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    NativeProvider::Xai.hosted_retrieval()
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::SUPERGROK_HOSTED_RETRIEVAL)
}
