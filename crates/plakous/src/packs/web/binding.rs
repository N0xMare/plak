//! Release-owned executable metadata, independent of route ports and credentials.

use crate::packs::web::{ISSUER, ToolExecutorBindingIdentity, ToolRuntimeError, WebTool};

#[cfg(all(feature = "web-fetch", not(target_arch = "wasm32")))]
pub(crate) fn fetch(images: bool) -> Result<ToolExecutorBindingIdentity, ToolRuntimeError> {
    ToolExecutorBindingIdentity::new(2, &[ISSUER, b"fetch_url", &[u8::from(images)]])
}

#[cfg(any(
    feature = "anthropic",
    feature = "codex",
    feature = "grok",
    feature = "claude",
    feature = "openai",
    feature = "openrouter",
    feature = "xai"
))]
pub(crate) fn image() -> Result<ToolExecutorBindingIdentity, ToolRuntimeError> {
    ToolExecutorBindingIdentity::new(1, &[ISSUER, b"image_gen"])
}

pub(crate) fn retrieval(
    tool: WebTool,
    presented: &str,
) -> Result<ToolExecutorBindingIdentity, ToolRuntimeError> {
    ToolExecutorBindingIdentity::new(
        1,
        &[
            ISSUER,
            tool.template_name().as_bytes(),
            presented.as_bytes(),
        ],
    )
}
