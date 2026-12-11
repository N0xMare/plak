//! Pinned Codex exec parsing and bounded observation DTOs.

mod description;
mod output;
mod types;

pub use description::{ParsedExecSource, parse_exec_source};
pub use output::truncate_content_items;
pub use types::{ContentItem, ImageDetail, MAX_OUTPUT_TOKENS, MAX_SOURCE_BYTES, MAX_YIELD_TIME_MS};
