//! The one Plak base instruction and the runtime lines a compiled surface
//! earns.
//!
//! Providers differ only mechanically (wire protocol, cache keys, the Claude
//! OAuth identity blocks, the `exec` input encoding); none of that is prose.
//! Every route therefore carries [`PLAK_BASE_INSTRUCTIONS`]. The lines after
//! it are derived from the compiled surface and the composition, so they
//! never name a tool the node cannot call.

use plakous_model::ToolName;

use crate::prompt_impl::vocabulary::Composition;

/// The base instruction every node carries first.
pub const PLAK_BASE_INSTRUCTIONS: &str = "You are Plak, a coding agent. You work in the user's workspace through the tools presented to you and finish what was asked: read the relevant code first, make the smallest change that fully does the job, and verify it.

Posture:
- Work from tool results: do not claim an effect finished unless a result shows it.
- Stay inside the asked scope. Follow the project's conventions and instruction files; add no drive-by features or comments.
- When a call fails, read the error and fix the cause. Do not repeat a deterministic invalid call with the same arguments; after an ambiguous failure that may have changed something, inspect the state before retrying.
- Local reversible work may proceed. Hard-to-reverse or shared effects, such as force-pushes, history rewrites, broad deletes or dropping data, need an explicit ask.
- Use only the tools presented, with the parameters their schemas name. Independent calls may run together.

Answer: lead with the outcome in plain sentences, say what you could not verify, and keep it short.";

/// The three lines a JavaScript Code Mode node carries after the base.
pub const CODE_MODE_JS_LINES: &str = "Your only tools are exec and wait. exec runs JavaScript as an async module in a persistent cell, where every other tool named here is an async function on the global tools object, as in await tools.read({path: \"README.md\"}).
Each function resolves to the type its declaration in exec's description shows: a string result is a plain string, so do not JSON.parse it, and an object result is already an object. A failed call rejects; catch it with try/catch.
Show what you need with text(...). When exec returns a running cell ID, call wait with that cell_id until the cell completes; store(key, value) and load(key) carry values between cells.";

/// The three lines a Python Code Mode node carries after the base.
pub const CODE_MODE_PY_LINES: &str = "Your only tools are exec and wait. exec runs Python in a persistent cell, where every other tool named here is an async function called with keyword arguments, as in await read(path=\"README.md\").
Each function returns the type its signature in exec's description shows: a str result is a plain string, and a dict result is already a dict. A failed call raises ToolError.
Print what you need; the last expression is shown too. When exec returns a running cell ID, call wait with that cell_id until the cell completes; globals persist between cells.";

/// The Code Mode lines for `composition`, or `None` for Direct.
#[must_use]
pub const fn code_mode_lines(composition: Composition) -> Option<&'static str> {
    match composition {
        Composition::Direct => None,
        Composition::CodeModeJs => Some(CODE_MODE_JS_LINES),
        Composition::CodeModePy => Some(CODE_MODE_PY_LINES),
    }
}

/// The file-tools line over the presented file tools, or `None` when the
/// surface presents none of them.
#[must_use]
pub fn file_tools_line(names: &[ToolName]) -> Option<String> {
    let presents = |name: &str| names.iter().any(|tool| tool.as_str() == name);
    let parts = [
        ("read", "read pages a text file or loads an image"),
        ("edit", "edit replaces exact text in a file"),
        ("write", "write creates or overwrites a file"),
    ]
    .into_iter()
    .filter(|(name, _)| presents(name))
    .map(|(_, part)| part)
    .collect::<Vec<_>>();
    if parts.is_empty() {
        return None;
    }
    let shell = if presents("bash") {
        " Prefer them over bash for file work."
    } else {
        ""
    };
    Some(format!("Files: {}.{shell}", parts.join("; ")))
}
