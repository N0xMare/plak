//! The model-visible prose of `exec` and `wait`, shared by both runtimes.

/// The `wait` description.
pub const WAIT_DESCRIPTION: &str = "Wait on a running exec cell and return its new output, or its result once it completes. Use only after exec returns a running cell ID; pass it as cell_id. yield_time_ms (default 10000, max 600000) bounds this wait; max_tokens (default 10000) bounds the output; terminate: true stops the cell.";

/// How `exec` takes its source: a raw-UTF-8 input or a JSON field.
pub(super) fn source_sentence(custom: bool, javascript: bool) -> &'static str {
    match (custom, javascript) {
        (true, true) => {
            "The input is raw JavaScript source, not JSON and not fenced. An optional first line `// @exec: {\"yield_time_ms\": 10000, \"max_output_tokens\": 10000}` sets this call's yield window and output budget."
        }
        (true, false) => "The input is raw Python source, not JSON and not fenced.",
        (false, _) => {
            "Pass the source as code; yield_time_ms and max_output_tokens set this call's yield window and output budget."
        }
    }
}

/// The JavaScript `exec` body after its source sentence.
pub(super) const JAVASCRIPT_BODY: &str = "Runs as an async module in a persistent cell: no Node, filesystem, network or console. Call tools with await tools.name({...}); each resolves to the type declared below, and a failed call rejects. Show output with text(value) and images with image(value) (a data URL or an {image_url, detail} object). store(key, value) and load(key) keep values across cells; yield_control() sends the output so far while the cell continues; exit() ends it. If the cell is still running after its yield window (default 10000 ms), exec returns its cell ID; continue with wait. Unawaited promises are dropped when the module ends.";

/// The Python `exec` body after its source sentence.
pub(super) const PYTHON_BODY: &str = "Runs in a persistent Python cell with top-level await; globals and imports persist across cells. Call tools as await name(key=value); each returns the type declared below, and a failed call raises ToolError. Use asyncio.gather for independent calls and help(name) for a signature. Printed lines and the last expression are shown; image(value) shows an image (a data URL or an {image_url, detail} dict). Cells cannot open files, use the network or sleep; use the tools for workspace effects. If the cell is still running after its yield window (default 10000 ms), exec returns its cell ID; continue with wait.";

/// The heading of the nested declarations.
pub(super) const DECLARATIONS_HEADER: &str = "\n\nTools:\n";
