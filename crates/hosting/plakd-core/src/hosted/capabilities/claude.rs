use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::ResolvedProtocol;
use plakous::subscriptions::NativeProvider;

/// Claude subscription route facts; never interchangeable with an API-key route.
pub static CLAUDE: RouteCapability = RouteCapability {
    hosted_retrieval,
    account: "claude",
    aliases: &["claude"],
    kind: RouteKind::Native(NativeProvider::Claude),
    presentation: CodingPresentation::Claude,
    protocol: Some(ResolvedProtocol::Messages),
    native_ptc_refusal: "Claude has no native programmatic tool calling (native-ptc) enrolled; \
             use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Claude.usage_label(),
};

#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    NativeProvider::Claude.hosted_retrieval()
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::CLAUDE_OAUTH_HOSTED_RETRIEVAL)
}
