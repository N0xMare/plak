//! Pinned Codex exec parsing, descriptions and bounded result DTOs.

mod description;
mod output;
mod types;

pub use description::parse_exec_source;
#[cfg(test)]
pub use description::{ExecDescription, build_exec_description, build_wait_description};
#[cfg(feature = "composition")]
pub use output::truncate_content_items;
#[cfg(feature = "composition")]
pub use types::ImageDetail;
#[cfg(test)]
pub use types::{
    CellId, CodeModeToolKind, ExecuteRequest, ExecutionLimits, MAX_ID_BYTES, ToolDefinition,
    ToolName, ToolNamespaceDescription, V1_NESTED_TOOL_NAMES, WaitRequest,
};
pub use types::{ContentItem, MAX_OUTPUT_TOKENS, MAX_SOURCE_BYTES, MAX_YIELD_TIME_MS};
