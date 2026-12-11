//! The model-visible text of Code Mode's presentations: Codex `exec`/`wait`,
//! product `exec_js`/`wait_js`, Python `exec_py`/`wait_py` and the typed
//! Python SDK `run_py`.
//!
//! Everything here is pure text and schema over a [`CatalogTool`] list: the
//! descriptions, input schemas, the Codex Lark grammar and `exec` pragma
//! parser, the Python wrapper bootstrap and the SDK declarations. A cell
//! session runs what these present; nothing here dispatches, registers or
//! persists. The Codex wording is adapted from `rust-v0.173.0` and its
//! grammar and pragma parser come from the vendored protocol snapshot
//! (`vendor/codex-code-mode-protocol/PROVENANCE.md`).

use std::time::Duration;

use serde_json::{Value, json};

mod codex_exec;
mod render_py;
mod render_ts;
mod sdk_api;
mod text;

#[cfg(test)]
mod tests;

pub use codex_exec::{
    ContentItem, ImageDetail, MAX_OUTPUT_TOKENS, MAX_SOURCE_BYTES, MAX_YIELD_TIME_MS,
    ParsedExecSource, parse_exec_source, truncate_content_items,
};
pub use render_py::{
    normalize_python_identifier, python_bootstrap, python_custom_exec_description,
    python_exec_description,
};
pub use render_ts::{
    codex_exec_description, javascript_exec_description, javascript_globals,
    normalize_javascript_identifier,
};

use super::PythonBootstrap;

/// How a nested tool takes its one input.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogInput {
    /// One raw string (a freeform tool).
    Text,
    /// A JSON object described by this JSON Schema.
    Structured(Value),
}

/// What a nested tool returns, as the catalog declares it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CatalogReturns {
    /// A UTF-8 string.
    Text,
    /// A process result object (`output`, `exit_code`, `session_id`, `status`).
    Object,
    /// Not declared (`Promise<unknown>` in a Codex catalog).
    Unknown,
}

/// One nested tool as a presentation names and describes it.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogTool {
    /// The exposed tool name a cell calls it by.
    pub name: String,
    /// The model-visible description.
    pub description: String,
    /// The input shape.
    pub input: CatalogInput,
    /// The declared result.
    pub returns: CatalogReturns,
}

/// Which Codex `exec` wording a catalog is presented with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexCatalog {
    /// The frozen seven-tool reference wording.
    Exact,
    /// Codex's minimum-optimal wording, which names the image helper only
    /// with `view_image` in the catalog.
    Minimal,
}

/// The Codex `exec` input grammar, unchanged from Codex 0.153.3 through
/// 0.173.0. A custom (raw UTF-8) tool presents it as its Lark format.
pub const CODEX_EXEC_GRAMMAR: &str = r"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";

/// Most UTF-8 bytes of one Codex `exec` source.
pub const CODEX_EXEC_MAX_BYTES: u32 = 1_048_576;

/// The Codex `exec` and `wait` default yield window.
pub const DEFAULT_YIELD_MS: u64 = 10_000;

/// The Codex `exec` and `wait` default output budget, in tokens.
pub const DEFAULT_OUTPUT_TOKENS: u64 = 10_000;

/// The longest `wait` window any presentation admits.
pub const MAX_WAIT_MS: u32 = 600_000;

/// The Codex `wait` description.
pub const CODEX_WAIT_DESCRIPTION: &str = "Waits on a yielded `exec` cell and returns new output or completion.\n- Use `wait` only after `exec` returns `Script running with cell ID ...`.\n- `cell_id` identifies the running `exec` cell to resume.\n- `yield_time_ms` controls how long to wait for more output before yielding again. Defaults to 10000 ms; clamped to at most 600000 ms.\n- `max_tokens` limits how much new output this wait call returns. Defaults to 10000 tokens.\n- `terminate: true` stops the running cell; false or omitted waits for output.\n- `wait` returns only the new output since the last yield, or the final completion or termination result for that cell.\n- If the cell is still running, `wait` may yield again with the same `cell_id`.\n- If the cell has already finished, `wait` returns the completed result and closes the cell.";

/// The product `wait_js` description.
pub const JAVASCRIPT_WAIT_DESCRIPTION: &str = text::PLAKOUS_JS_PTC_WAIT_DESCRIPTION;

/// The `wait_py` description.
pub const PYTHON_WAIT_DESCRIPTION: &str = text::PLAKOUS_PY_PTC_WAIT_DESCRIPTION;

/// The Lark grammar of the raw-UTF-8 `exec_py`: any non-empty source.
pub const PYTHON_CUSTOM_EXEC_GRAMMAR: &str = "start: /(?s).+/";

/// Most UTF-8 bytes of one Python cell source.
pub const PYTHON_SOURCE_BYTES: u32 = 262_144;

/// Most bytes one Python observation may return.
pub const PYTHON_MAX_OUTPUT_BYTES: u64 = 1_048_576;

/// The Codex `wait` input schema.
#[must_use]
pub fn codex_wait_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "cell_id": {
                "type": "string",
                "description": "Identifier of the running exec cell."
            },
            "yield_time_ms": {
                "type": "number",
                "maximum": MAX_WAIT_MS,
                "description": "Wait before yielding more output. Defaults to 10000 ms; clamped to at most 600000 ms."
            },
            "max_tokens": {
                "type": "number",
                "description": "Output token budget for this wait call. Defaults to 10000 tokens."
            },
            "terminate": {
                "type": "boolean",
                "description": "True stops the running exec cell; false or omitted waits for output."
            }
        }),
        &["cell_id"],
    )
}

/// The product `exec_js` input schema.
#[must_use]
pub fn javascript_exec_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "source": {"type": "string", "minLength": 1},
            "yield_time_ms": {"type": "integer", "minimum": 0, "maximum": 10_000},
            "max_output_tokens": {"type": "integer", "minimum": 1, "maximum": 10_000}
        }),
        &["source"],
    )
}

/// The product `wait_js` input schema.
#[must_use]
pub fn javascript_wait_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "cell_id": {"type": "string", "minLength": 1},
            "yield_time_ms": {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS},
            "max_tokens": {"type": "integer", "minimum": 1, "maximum": 10_000},
            "terminate": {"type": "boolean"}
        }),
        &["cell_id"],
    )
}

/// The structured `exec_py` input schema.
#[must_use]
pub fn python_exec_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "code": {"type": "string", "minLength": 1},
            "yield_time_ms": {"type": "integer", "minimum": 0, "maximum": 10_000},
            "max_output_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": PYTHON_MAX_OUTPUT_BYTES
            }
        }),
        &["code"],
    )
}

/// The `wait_py` input schema; output caps are UTF-8 bytes.
#[must_use]
pub fn python_wait_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "cell_id": {"type": "string", "minLength": 1},
            "yield_time_ms": {"type": "integer", "minimum": 0, "maximum": MAX_WAIT_MS},
            "max_output_bytes": {"type": "integer", "minimum": 1, "maximum": PYTHON_MAX_OUTPUT_BYTES},
            "terminate": {"type": "boolean"}
        }),
        &["cell_id"],
    )
}

/// The typed Python SDK `run_py` input schema.
#[must_use]
pub fn python_sdk_run_schema() -> Value {
    plakous_tools::object_schema(
        json!({"code": {"type": "string", "minLength": 1, "maxLength": PYTHON_SOURCE_BYTES}}),
        &["code"],
    )
}

/// The typed Python SDK `run_py` description, naming `foreground` as the
/// cell's limit in whole seconds.
#[must_use]
pub fn python_sdk_description(foreground: Duration) -> String {
    format!(
        "Run a Python SDK cell. Supply code; await I/O. Use keyword arguments or one dict, help(tool) for signatures, and the pre-imported asyncio.gather for independent calls. Tool failures raise ToolError. Fresh globals each cell; only state survives. No wait or background cells. Foreground limit {} seconds. Processes are not sandboxed.\n\n{}",
        foreground.as_secs(),
        sdk_api::SdkApi::core().declarations()
    )
}

/// The typed Python SDK's bootstrap: its records, namespaces and wrappers.
///
/// # Errors
///
/// Returns the bootstrap bound it exceeds.
pub fn python_sdk_bootstrap() -> Result<PythonBootstrap, String> {
    sdk_api::SdkApi::core().bootstrap()
}

/// Checks one SDK call, such as `ctx.read`, against the SDK's own keyword set.
///
/// # Errors
///
/// Refuses an unknown function, a missing or extra keyword, or a value of
/// the wrong shape.
pub fn validate_python_sdk_call(name: &str, input: &Value) -> Result<(), String> {
    sdk_api::SdkApi::core().validate(name, input)
}
