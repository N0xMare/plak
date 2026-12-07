use super::{CodingPresentation, RouteCapability, RouteKind};
use crate::hosted::binding::ResolvedProtocol;
use plakous::subscriptions::NativeProvider;
#[cfg(not(target_arch = "wasm32"))]
use plakous::subscriptions::NativeSubscriptions;

/// Grok subscription route facts, independent of direct xAI API credentials.
pub static GROK: RouteCapability = RouteCapability {
    #[cfg(not(target_arch = "wasm32"))]
    review_deadline,
    hosted_retrieval,
    account: "grok",
    aliases: &["grok", "supergrok", "xai-oauth"],
    kind: RouteKind::Native(NativeProvider::Xai),
    presentation: CodingPresentation::Grok,
    protocol: Some(ResolvedProtocol::Responses),
    #[cfg(not(target_arch = "wasm32"))]
    catalog_label: "SuperGrok subscription",
    native_ptc_refusal: "Grok has no native programmatic tool calling (native-ptc) enrolled; \
             use js-ptc, py-ptc or direct",
    native_protocol_vocabulary: true,
    usage_label: crate::hosted::account::Vertical::Grok.usage_label(),
    #[cfg(not(target_arch = "wasm32"))]
    subscription_label: Some("Grok Subscription"),
};

#[cfg(not(target_arch = "wasm32"))]
pub(crate) const fn tool_result_images() -> bool {
    plakous::xai::SUPERGROK_ALLOW_TOOL_RESULT_IMAGES
}
#[cfg(not(target_arch = "wasm32"))]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    NativeProvider::Xai.hosted_retrieval()
}

#[cfg(target_arch = "wasm32")]
fn hosted_retrieval() -> Option<plakous::model::HostedRetrievalTable> {
    Some(plakous::hosted_retrieval::SUPERGROK_HOSTED_RETRIEVAL)
}

#[cfg(not(target_arch = "wasm32"))]
fn review_deadline() -> Option<u64> {
    NativeSubscriptions::notice(NativeProvider::Xai)
        .ok()
        .map(plakous::subscriptions::CompatibilityNotice::review_due_at)
}
