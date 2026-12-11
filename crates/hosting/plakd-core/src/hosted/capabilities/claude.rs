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
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Claude.usage_label(),
};

// The same release-owned table the native vertical reports, whether or not
// this build compiles that vertical.
#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::anthropic::CLAUDE_OAUTH_HOSTED_RETRIEVAL)
}

#[allow(
    clippy::unnecessary_wraps,
    reason = "route registry uses the same optional signature for every route"
)]
#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::CLAUDE_OAUTH_HOSTED_RETRIEVAL)
}
