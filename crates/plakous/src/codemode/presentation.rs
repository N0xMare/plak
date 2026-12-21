//! The model-visible text of Code Mode's two tools, `exec` and `wait`, in
//! both runtimes.
//!
//! Everything here is pure text and schema over a [`CatalogTool`] list: the
//! `exec` descriptions with their nested declarations, the input schemas,
//! the raw-source grammars and the JavaScript `exec` pragma parser, and the
//! Python wrapper bootstrap. A cell session runs what these present; nothing
//! here dispatches, registers or persists.
//!
//! A nested tool's declared result is its [`CatalogReturns`], the same value
//! the session converts its outcome by, so a declaration and the value a
//! cell receives cannot disagree.

use serde_json::{Value, json};

mod exec;
mod render_py;
mod render_ts;
mod text;

pub use exec::{
    ContentItem, ImageDetail, MAX_OUTPUT_TOKENS, MAX_SOURCE_BYTES, MAX_YIELD_TIME_MS,
    ParsedExecSource, parse_exec_source, truncate_content_items,
};
pub use render_py::{normalize_python_identifier, python_bootstrap, python_exec_description};
pub use render_ts::{
    javascript_exec_description, javascript_globals, normalize_javascript_identifier,
};
pub use text::WAIT_DESCRIPTION;

fn ordered_properties(
    object: &serde_json::Map<String, Value>,
) -> impl Iterator<Item = (&String, &Value, bool)> {
    let required: std::collections::BTreeSet<_> = object
        .get("required")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut properties: Vec<_> = object
        .get("properties")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .collect();
    properties.sort_unstable_by_key(|(name, _)| *name);
    properties
        .into_iter()
        .map(move |(name, schema)| (name, schema, required.contains(name.as_str())))
}

fn comment_lines(text: &str, prefix: &str) -> String {
    text.replace("\r\n", "\n")
        .replace(['\r', '\n', '\u{2028}', '\u{2029}'], prefix)
}

/// How a nested tool takes its one input.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogInput {
    /// One raw string (a freeform tool).
    Text,
    /// A JSON object described by this JSON Schema.
    Structured(Value),
    /// `tools.search(query)`: the deferred catalog's search.
    Search,
    /// `tools.call(name, args)`: one deferred tool, by name, with an object.
    Call,
}

/// What a nested call resolves to in a cell. The declaration a cell is shown
/// and the conversion the session applies both read this one value.
#[derive(Clone, Debug, PartialEq)]
pub enum CatalogReturns {
    /// The tool's text, always as a string: a `Utf8` output contract.
    Text,
    /// The JSON value the tool's text holds, typed by this schema when the
    /// tool declares one: a `Structured` output contract, or a projection
    /// whose raised result is an object.
    Json(Option<Value>),
    /// The tool's text as a string, or for an image result each image as
    /// `{image_url, detail}`: a `ModelContent` output contract.
    Content,
    /// Untrusted text that keeps its `[untrusted data from ...]` header, as an
    /// MCP tool returns it: the text; a JSON object body as that object with
    /// the header in `untrusted_data`; or with images `{text, images}`.
    Framed,
}

/// One nested tool as `exec` names and describes it.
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

/// The Lark grammar of a raw-UTF-8 JavaScript `exec`: an optional
/// `// @exec:` pragma line, then the source.
pub const JAVASCRIPT_EXEC_GRAMMAR: &str = r"
start: pragma_source | plain_source
pragma_source: PRAGMA_LINE NEWLINE SOURCE
plain_source: SOURCE

PRAGMA_LINE: /[ \t]*\/\/ @exec:[^\r\n]*/
NEWLINE: /\r?\n/
SOURCE: /[\s\S]+/
";

/// The Lark grammar of a raw-UTF-8 Python `exec`: any non-empty source.
pub const PYTHON_EXEC_GRAMMAR: &str = "start: /(?s).+/";

/// Most UTF-8 bytes of one cell source.
pub const EXEC_SOURCE_BYTES: u32 = 262_144;

/// The `exec` and `wait` default yield window.
pub const DEFAULT_YIELD_MS: u64 = 10_000;

/// The `exec` and `wait` default output budget, in tokens.
pub const DEFAULT_OUTPUT_TOKENS: u64 = 10_000;

/// The longest `exec` yield window.
pub const MAX_EXEC_YIELD_MS: u64 = 30_000;

/// The longest `wait` window.
pub const MAX_WAIT_MS: u64 = 600_000;

/// Most bytes one Python observation may return.
pub const PYTHON_MAX_OUTPUT_BYTES: u64 = 1_048_576;

/// The JSON `exec` input schema of both runtimes.
#[must_use]
pub fn exec_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "code": {"type": "string", "minLength": 1, "description": "The cell source."},
            "yield_time_ms": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_EXEC_YIELD_MS,
                "description": "Return early with a running cell ID after this long; default 10000."
            },
            "max_output_tokens": {
                "type": "integer",
                "minimum": 1,
                "maximum": 10_000,
                "description": "Output budget for this observation; default 10000."
            }
        }),
        &["code"],
    )
}

/// The `wait` input schema of both runtimes.
#[must_use]
pub fn wait_schema() -> Value {
    plakous_tools::object_schema(
        json!({
            "cell_id": {"type": "string", "minLength": 1, "description": "The running cell's ID from exec."},
            "yield_time_ms": {
                "type": "integer",
                "minimum": 0,
                "maximum": MAX_WAIT_MS,
                "description": "Return after this long if the cell is still running; default 10000."
            },
            "max_tokens": {
                "type": "integer",
                "minimum": 1,
                "maximum": 10_000,
                "description": "Output budget for this observation; default 10000."
            },
            "terminate": {"type": "boolean", "description": "true stops the cell."}
        }),
        &["cell_id"],
    )
}
