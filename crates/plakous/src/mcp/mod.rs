//! Frozen MCP records and, with the `mcp` feature, the MCP client.

#![forbid(unsafe_code)]

#[cfg(feature = "mcp")]
#[path = "client_surface.rs"]
mod surface;
#[cfg(not(feature = "mcp"))]
#[path = "vocabulary_surface.rs"]
mod surface;

#[cfg(feature = "mcp")]
mod exports;
#[cfg(feature = "mcp")]
pub use exports::*;
#[cfg(not(feature = "mcp"))]
pub use surface::McpToolRecord;
