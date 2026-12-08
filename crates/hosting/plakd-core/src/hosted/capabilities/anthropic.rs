use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::PlatformProvider;
use crate::hosted::binding::ResolvedProtocol;

/// Anthropic direct-API route facts, independent of Claude subscription credentials.
pub static ANTHROPIC: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "anthropic",
    aliases: &["anthropic"],
    kind: RouteKind::Platform(PlatformProvider::Anthropic),
    presentation: CodingPresentation::Claude,
    protocol: Some(ResolvedProtocol::Messages),
    native_ptc_refusal: "the Anthropic API has no native programmatic tool calling (native-ptc) enrolled; \
                 use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: false,
    usage_label: crate::hosted::account::Vertical::Anthropic.usage_label(),
};

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::anthropic::ANTHROPIC_API_HOSTED_RETRIEVAL)
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::ANTHROPIC_API_HOSTED_RETRIEVAL)
}
