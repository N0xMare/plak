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
    native_ptc_refusal: "this Codex model has no native programmatic tool calling (native-ptc) enrolled; \
             Codex Code Mode is enrolled only on CodeModeOnly rows; use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Codex.usage_label(),
};

#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    NativeProvider::Codex.hosted_retrieval()
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::CODEX_HOSTED_RETRIEVAL)
}
