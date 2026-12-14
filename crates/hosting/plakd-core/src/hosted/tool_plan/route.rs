//! Release qualification shared by the native and hosted executors.

#[cfg(target_arch = "wasm32")]
use plakous::hosted_retrieval::{DEFAULT_WEB_SEARCH_MAX_USES, RetrievalKind};
use plakous::model::{HostedRetrievalSupport, HostedRetrievalTable};
#[cfg(not(target_arch = "wasm32"))]
use plakous::tools::web::{DEFAULT_WEB_SEARCH_MAX_USES, RetrievalKind};

use super::OptionalTool;
use crate::hosted::account::Vertical;
use crate::hosted::account::VerticalRoute as _;

/// Release-owned image generation qualification; support requires a live receipt.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ImageGenRow {
    Supported,
    NotOffered,
}

pub(super) const fn retrieval_kinds(vertical: Vertical) -> &'static [RetrievalKind] {
    use Vertical::{Anthropic, Claude, Codex, Grok, OpenAi, OpenAiCompat, OpenRouter, XaiApi};
    match vertical {
        Claude | Anthropic => &[RetrievalKind::WebSearch, RetrievalKind::PageFetch],
        Codex | OpenRouter | OpenAi => &[RetrievalKind::WebSearch],
        Grok | XaiApi => &[RetrievalKind::WebSearch, RetrievalKind::PostSearch],
        OpenAiCompat => &[],
    }
}

pub(super) const fn image_gen(vertical: Vertical) -> ImageGenRow {
    match vertical {
        Vertical::Codex | Vertical::Grok | Vertical::OpenAi | Vertical::XaiApi => {
            ImageGenRow::Supported
        }
        Vertical::Claude | Vertical::Anthropic | Vertical::OpenRouter | Vertical::OpenAiCompat => {
            ImageGenRow::NotOffered
        }
    }
}

pub(super) fn hosted_retrieval(vertical: Vertical) -> HostedRetrievalTable {
    (vertical.capability().hosted_retrieval)().unwrap_or(HostedRetrievalTable::new(
        HostedRetrievalSupport::NOT_OFFERED,
        HostedRetrievalSupport::NOT_OFFERED,
        HostedRetrievalSupport::NOT_OFFERED,
    ))
}

/// Whether the route's image port takes a requested `size`: the OpenAI
/// Platform and Codex images endpoints do, xAI's does not. A hosted line
/// registers `image_gen` before its route's port exists, so its schema is
/// shaped from this, and the line refuses a connected port that disagrees.
#[must_use]
pub const fn image_gen_takes_size(vertical: Vertical) -> bool {
    matches!(vertical, Vertical::Codex | Vertical::OpenAi)
}

pub(super) const fn has_image_port(vertical: Vertical) -> bool {
    matches!(
        vertical,
        Vertical::Codex | Vertical::Grok | Vertical::OpenAi | Vertical::XaiApi
    )
}

/// Whether `vertical` serves `tool`, as the native host qualified it: a
/// hosted retrieval where the route's port issues that retrieval and the
/// route's release-owned table supports it, `image_gen` where its row is
/// supported and the route has an image port, and the Plak-run `fetch_url`
/// on every route.
pub(super) fn qualifies(vertical: Vertical, tool: OptionalTool) -> bool {
    let kind = match tool {
        OptionalTool::FetchUrl => return true,
        OptionalTool::ImageGen => {
            return image_gen(vertical) == ImageGenRow::Supported && has_image_port(vertical);
        }
        OptionalTool::WebSearch => RetrievalKind::WebSearch,
        OptionalTool::WebFetch => RetrievalKind::PageFetch,
        OptionalTool::XSearch => RetrievalKind::PostSearch,
    };
    retrieval_kinds(vertical).contains(&kind)
        && tool.hosted_retrieval().is_some_and(|tool| {
            hosted_retrieval(vertical).support(tool) == HostedRetrievalSupport::Supported
        })
}

pub(crate) fn unsupported_web_search_option(
    vertical: Vertical,
    blocked_domains: &[String],
    max_uses: u8,
) -> Option<(&'static str, &'static str)> {
    match vertical {
        Vertical::Codex | Vertical::OpenAi if !blocked_domains.is_empty() => Some((
            "blocked_domains",
            "use allowed_domains instead of blocked_domains in [tools.web_search]",
        )),
        Vertical::OpenAi | Vertical::Grok | Vertical::XaiApi
            if max_uses != DEFAULT_WEB_SEARCH_MAX_USES =>
        {
            Some(("max_uses", "remove max_uses from [tools.web_search]"))
        }
        _ => None,
    }
}
