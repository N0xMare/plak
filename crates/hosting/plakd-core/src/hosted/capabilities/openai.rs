use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::PlatformProvider;
use crate::hosted::binding::ResolvedProtocol;

/// `OpenAI` direct-API route facts, independent of a `ChatGPT` subscription.
pub static OPENAI: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "openai",
    aliases: &["openai"],
    kind: RouteKind::Platform(PlatformProvider::OpenAi),
    presentation: CodingPresentation::Codex,
    protocol: Some(ResolvedProtocol::Responses),
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::OpenAi.usage_label(),
};

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::openai::OPENAI_API_HOSTED_RETRIEVAL)
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::OPENAI_API_HOSTED_RETRIEVAL)
}
