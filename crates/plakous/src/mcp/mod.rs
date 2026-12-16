//! Frozen MCP records and, with the `mcp` feature, the MCP client: a
//! portable Streamable HTTP client over [`crate::runtime::HttpTransport`],
//! which also runs on `wasm32`, a native stdio client, and the tool pack.

#![forbid(unsafe_code)]

#[cfg_attr(
    not(feature = "mcp"),
    allow(
        dead_code,
        reason = "the record vocabulary reuses the client's naming errors"
    )
)]
mod error;
mod naming;
mod record;

#[cfg(feature = "mcp")]
mod client;
#[cfg(feature = "mcp")]
mod http;
#[cfg(feature = "mcp")]
mod listing;
#[cfg(feature = "mcp")]
mod lowering;
#[cfg(feature = "mcp")]
mod pack;
#[cfg(feature = "mcp")]
mod protocol;
#[cfg(feature = "mcp")]
mod result;
#[cfg(all(feature = "mcp", not(target_arch = "wasm32")))]
mod stdio;

pub use record::McpToolRecord;

#[cfg(feature = "mcp")]
pub use client::{
    DEFAULT_CALL_TIMEOUT, DEFAULT_STARTUP_TIMEOUT, MAX_LISTED_TOOLS, MAX_LISTING_BYTES, McpClient,
};
#[cfg(feature = "mcp")]
pub use error::{McpError, McpErrorKind, McpNamedSecretMissing, McpSecretRequirement};
#[cfg(feature = "mcp")]
pub use http::{MAX_RESPONSE_BYTES, McpHttpEndpoint};
#[cfg(feature = "mcp")]
pub use listing::{FrozenMcpListing, McpToolSelection};
#[cfg(feature = "mcp")]
pub use lowering::SchemaRefusal;
#[cfg(feature = "mcp")]
pub use naming::{MAX_EXPOSED_NAME_BYTES, exposed_tool_name};
#[cfg(all(feature = "mcp", feature = "codemode"))]
pub(crate) use pack::definition as tool_definition;
#[cfg(feature = "mcp")]
pub use pack::{McpToolPack, effect as tool_effect};
#[cfg(feature = "mcp")]
pub use protocol::{
    McpCallResult, McpContent, McpServerInfo, McpTool, OFFERED_PROTOCOL_VERSION,
    SUPPORTED_PROTOCOL_VERSIONS,
};
#[cfg(feature = "mcp")]
pub use record::MAX_DESCRIPTION_BYTES;
#[cfg(all(feature = "mcp", feature = "codemode"))]
pub(crate) use result::map_call_result;
#[cfg(feature = "mcp")]
pub use result::{MAX_INLINE_TEXT_BYTES, untrusted_header};
#[cfg(all(feature = "mcp", not(target_arch = "wasm32")))]
pub use {
    plakous_tools::ServiceSecretValue,
    stdio::{MAX_LINE_BYTES, McpStdioServer},
};

#[cfg(all(test, feature = "mcp"))]
mod tests;
