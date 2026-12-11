use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::ResolvedProtocol;
use plakous::subscriptions::NativeProvider;

/// Codex subscription route facts, independent of direct `OpenAI` API credentials.
pub static CODEX: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "codex",
    aliases: &["codex", "chatgpt"],
    kind: RouteKind::Native(NativeProvider::Codex),
    presentation: CodingPresentation::Codex,
    protocol: Some(ResolvedProtocol::Responses),
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Codex.usage_label(),
};

// The same release-owned table the native vertical reports, whether or not
// this build compiles that vertical.
#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::openai::CODEX_HOSTED_RETRIEVAL)
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::CODEX_HOSTED_RETRIEVAL)
}
