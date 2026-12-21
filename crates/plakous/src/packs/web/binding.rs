//! Release-owned executable metadata, independent of route ports and credentials.

use crate::packs::web::{ISSUER, ToolExecutorBindingIdentity, ToolRuntimeError, WebTool};

#[cfg(feature = "web-fetch")]
pub(crate) fn fetch(images: bool) -> Result<ToolExecutorBindingIdentity, ToolRuntimeError> {
    ToolExecutorBindingIdentity::new(2, &[ISSUER, b"fetch_url", &[u8::from(images)]])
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
