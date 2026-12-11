/// Exact parsed form of raw `exec` tool input.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ParsedExecSource {
    /// JavaScript source after removing the optional first-line pragma.
    pub code: String,
    /// Optional pragma yield interval.
    pub yield_time_ms: Option<u64>,
    /// Optional pragma output-token bound.
    pub max_output_tokens: Option<usize>,
}

/// Parses raw exec input using the exact pinned upstream grammar.
///
/// # Errors
///
/// Returns the upstream parser's message for a malformed first-line pragma.
pub fn parse_exec_source(input: &str) -> Result<ParsedExecSource, String> {
    plakous_codex_code_mode_protocol::parse_exec_source(input).map(|parsed| ParsedExecSource {
        code: parsed.code,
        yield_time_ms: parsed.yield_time_ms,
        max_output_tokens: parsed.max_output_tokens,
    })
}
