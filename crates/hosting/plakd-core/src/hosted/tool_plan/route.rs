//! Release qualification shared by the native and hosted executors.

use plakd_wire_types::hosted_settings::HostedToolPolicy;
#[cfg(target_arch = "wasm32")]
use plakous::hosted_retrieval::DEFAULT_WEB_SEARCH_MAX_USES;
use plakous::model::HostedRetrievalSupport;
#[cfg(not(target_arch = "wasm32"))]
use plakous::tools::web::DEFAULT_WEB_SEARCH_MAX_USES;

use super::OptionalTool;
use crate::hosted::account::{Vertical, VerticalRoute as _};

/// Whether the route's image port takes a requested `size`: the OpenAI
/// Platform and Codex images endpoints do, xAI's does not. A hosted line
/// registers `image_gen` before its route's port exists, so its schema is
/// shaped from this, and the line refuses a connected port that disagrees.
#[must_use]
pub const fn image_gen_takes_size(vertical: Vertical) -> bool {
    matches!(vertical, Vertical::Codex | Vertical::OpenAi)
}

/// Whether `vertical` serves `tool`, as the native host qualified it: a
/// hosted retrieval where the route's port issues that retrieval and the
/// route's release-owned table supports it, `image_gen` where the route
/// has a live-qualified image port, and the Plak-run `fetch_url`
/// on every route.
pub(super) fn qualifies(vertical: Vertical, tool: OptionalTool) -> bool {
    use Vertical::{Anthropic, Claude, Codex, Grok, OpenAi, OpenAiCompat, OpenRouter, XaiApi};
    use plakous::model::HostedRetrievalTool::{WebFetch, WebSearch, XSearch};
    let Some(retrieval) = tool.hosted_retrieval() else {
        // Release-owned image qualification requires a live receipt.
        return tool == OptionalTool::FetchUrl
            || (tool == OptionalTool::ImageGen
                && matches!(vertical, Codex | Grok | OpenAi | XaiApi));
    };
    let Some(table) = vertical.capability().hosted_retrieval else {
        return false;
    };
    let has_port = match vertical {
        Claude | Anthropic => matches!(retrieval, WebSearch | WebFetch),
        Codex | OpenRouter | OpenAi => retrieval == WebSearch,
        Grok | XaiApi => matches!(retrieval, WebSearch | XSearch),
        OpenAiCompat => false,
    };
    has_port && table.support(retrieval) == HostedRetrievalSupport::Supported
}

pub(crate) fn unsupported_web_search_option(
    vertical: Vertical,
    policy: &HostedToolPolicy,
) -> Option<&'static str> {
    match vertical {
        Vertical::Codex | Vertical::OpenAi if !policy.web_search_blocked_domains.is_empty() => {
            Some("blocked_domains")
        }
        Vertical::OpenAi | Vertical::Grok | Vertical::XaiApi
            if policy.web_search_max_uses != DEFAULT_WEB_SEARCH_MAX_USES =>
        {
            Some("max_uses")
        }
        _ => None,
    }
}
