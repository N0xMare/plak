//! The model-visible strings this pack owns.
//!
//! A tool's description and its refusals travel with the tool (spec 02 §6.3):
//! they change together. Every parameter a description names is a property of
//! the tool's schema; the coding matrix test checks it.

/// `bash`, before the bound foreground budget and runtime cap.
///
/// Condensed from pi 1.10.0's bash description (MIT); see the README License section.
const BASH_DESCRIPTION: &str = "Run a shell command in the workspace root. Each call is a fresh `/bin/sh -c`; cwd and environment do not persist. timeout is seconds to wait for the result, not a kill timer, clamped to 600; 0 starts the command in the background. Output over 40000 bytes keeps its beginning and end with the omitted byte count; when the result has a `full output:` line, read that file. A command still running after its timeout keeps running in the background under its session_id, and its completion is reported automatically. `&` children survive shell exit; redirect a service's output to a file.";

/// `process_wait`.
pub(crate) const PROCESS_WAIT_DESCRIPTION: &str = "Wait for background processes started by bash. Pass ids (session_id values), or omit them for every unreported background process. Returns when the first of them finishes, a message arrives, or timeout seconds pass (default 300, max 3600; 0 returns a snapshot), with each process's session_id, status, exit_code and output so far. Completion is reported automatically: wait only when this turn needs a result. Processes only: agents are not accepted.";

/// `process_stop`.
pub(crate) const PROCESS_STOP_DESCRIPTION: &str = "Stop a background process by id, the session_id bash returned. Sends SIGTERM to its process group, then SIGKILL after a 2 second grace. Succeeds if the process stopped or had already exited; a natural exit keeps its original status. Processes only: agents are not accepted.";

/// `bash` with this host's foreground budget and hard runtime cap.
pub(crate) fn bash_description(config: plakous_tools::JobConfig) -> String {
    format!(
        "{BASH_DESCRIPTION} Without timeout the call waits {} seconds. Background processes survive the turn and stop at a {}-hour runtime cap, on process_stop, or at session release.",
        config.foreground_seconds(),
        config.max_runtime_hours(),
    )
}

/// Joined output over the page cap: the head, this marker, then the tail.
/// `{omitted}` is replaced by the omitted byte count.
pub const PLAKOUS_TOOL_OUTPUT_OMITTED: &str = "\n[... {omitted} bytes of output omitted ...]\n";

/// Last line of a promotion result or a summarized page of a job with an
/// output file; the path follows.
pub(crate) const PROCESS_OUTPUT_FILE: &str = "full output: ";

/// Above the `full output:` line of a minimized page. `{tool}`, `{dropped}`
/// and `{total}` are replaced by the command family and the line counts.
pub(crate) const PROCESS_OUTPUT_MINIMIZED: &str = "[{tool} output minimized: {dropped} of {total} progress and passing lines omitted; read the full output file for them]";

/// Renders [`PLAKOUS_TOOL_OUTPUT_OMITTED`] for `omitted` bytes.
#[must_use]
pub fn output_omitted_marker(omitted: u64) -> String {
    PLAKOUS_TOOL_OUTPUT_OMITTED.replace("{omitted}", &omitted.to_string())
}
