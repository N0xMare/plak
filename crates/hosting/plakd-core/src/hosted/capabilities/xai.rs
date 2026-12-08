use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::PlatformProvider;
use crate::hosted::binding::ResolvedProtocol;

/// xAI direct-API route facts, independent of Grok subscription credentials.
pub static XAI: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "xai-api",
    aliases: &["xai-api"],
    kind: RouteKind::Platform(PlatformProvider::Xai),
    presentation: CodingPresentation::Grok,
    protocol: Some(ResolvedProtocol::Responses),
    native_ptc_refusal: "the xAI API has no native programmatic tool calling (native-ptc) enrolled; \
                 use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: false,
    usage_label: crate::hosted::account::Vertical::XaiApi.usage_label(),
};

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::xai::XAI_API_HOSTED_RETRIEVAL)
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::XAI_API_HOSTED_RETRIEVAL)
}
