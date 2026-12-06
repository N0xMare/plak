//! Tool subject, preview, and result-summary projection.

use std::collections::HashMap;

use plakous::model::ContentBlock;

use crate::hosted::session_log::{redact_json_preview, redact_text_preview};

use super::{
    PendingToolInfo, TOOL_OBSERVATION_PREVIEW_BYTES, TOOL_PREVIEW_TRUNCATION_MARKER,
    ToolSubjectStash,
};

/// Product-only operation labels; canonical tool identities remain untouched.
pub(super) fn process_observation_label(
    canonical_name: &str,
    exposed_name: Option<&str>,
    args: &serde_json::Value,
) -> Option<&'static str> {
    plakous_host_protocol::views::ToolOperation::process_operation(
        canonical_name,
        exposed_name,
        args,
    )
    .and_then(plakous_host_protocol::views::ToolOperation::process_label)
}

/// A composition cell-wait marker: its canonical identity is its own name.
fn is_cell_wait_marker(canonical_name: &str, exposed_name: &str) -> bool {
    matches!(canonical_name, "wait" | "wait_js" | "wait_py") && canonical_name == exposed_name
}

pub(super) use crate::hosted::projection_tools::{
    process_action_subject, process_ids, process_key, process_subject, process_subject_for_ids,
};
#[cfg(test)]
use crate::hosted::projection_tools::{MCP_ARGUMENTS_SUBJECT_BYTES, process_label, process_wait_outcome};

/// Compact shell subject: `$ ls -la` not `$ /bin/ls ls -la`.
/// Collect final assistant-visible text from a completed model response.
pub(super) fn harvest_assistant_text(response: &plakous::model::ModelResponse) -> String {
    let mut out = String::new();
    for item in response.output() {
        for block in item.blocks() {
            if let ContentBlock::Text(text) = block {
                let t = text.text().trim();
                if t.is_empty() {
                    continue;
                }
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(t);
            }
        }
    }
    out
}

/// The final answer's text blocks as one reader-facing text.
///
/// A response can carry several text blocks (commentary, then the answer).
/// Concatenated raw they run together mid-sentence, so a block that does not
/// already end in a line break is separated from the next by a blank line.
pub(super) fn joined_assistant_text(response: &plakous::model::ModelResponse) -> String {
    let mut out = String::new();
    for item in response.output() {
        for block in item.blocks() {
            let ContentBlock::Text(text) = block else {
                continue;
            };
            let text = text.text();
            if text.is_empty() {
                continue;
            }
            if !out.is_empty() && !out.ends_with('\n') {
                out.push_str("\n\n");
            }
            out.push_str(text);
        }
    }
    out
}

pub(super) use crate::hosted::projection_tools::{is_web_or_mcp_row, tool_subject_from_args};

/// The §5.2 subject of a call the host learnt from its own `ToolStarted`
/// observation.
///
/// The model-facing (exposed) name is tried first because the arguments are
/// shaped by the exposed schema (`exec_command { cmd }`), then the canonical
/// name. `ResponseCompleted` is a droppable observation and live
/// Codex turns never delivered it before the tool ran, so the started event's
/// own bounded preview is the only reliable source. A preview that no longer
/// parses (truncated past the observation bound) yields no subject — nothing is
/// guessed from a partial argument.
pub(super) fn tool_subject_from_observation(
    canonical_name: &str,
    exposed_name: Option<&str>,
    observation: &plakous::agent::ToolCallObservation,
) -> Option<String> {
    let args = serde_json::from_str::<serde_json::Value>(observation.arguments_preview()).ok()?;
    if let Some(label) = process_observation_label(canonical_name, exposed_name, &args)
        .filter(|label| *label != "Shell")
    {
        return Some(process_subject(label, &args, None, &[], None));
    }
    // The cell-wait subject belongs to the composition markers only: another
    // tool spelled `wait` (pi's jobs await) is not a cell continuation.
    exposed_name
        .filter(|name| {
            !matches!(*name, "wait" | "wait_js" | "wait_py")
                || is_cell_wait_marker(canonical_name, name)
        })
        .and_then(|name| tool_subject_from_args(name, &args))
        .or_else(|| tool_subject_from_args(canonical_name, &args))
}

pub(super) fn started_tool_subject(
    canonical_name: &str,
    exposed_name: Option<&str>,
    observation: Option<&plakous::agent::ToolCallObservation>,
    pending: Option<&PendingToolInfo>,
) -> Option<String> {
    let host_subject = || {
        observation
            .and_then(|item| tool_subject_from_observation(canonical_name, exposed_name, item))
            .or_else(|| pending.map(|item| item.subject.clone()))
    };
    if matches!(
        canonical_name,
        "apply_patch"
            | "search_replace"
            | "edit_file"
            | "write_file"
            | "create_file"
            | "Edit"
            | "Write"
            | "write"
    ) || matches!(exposed_name, Some("Edit" | "Write" | "apply_patch"))
        || [Some(canonical_name), exposed_name]
            .into_iter()
            .flatten()
            .any(is_web_or_mcp_row)
    {
        return host_subject()
            .or_else(|| observation.and_then(|item| item.subject().map(str::to_owned)));
    }
    observation
        .and_then(|item| item.subject().map(str::to_owned))
        .or_else(|| {
            observation
                .and_then(|item| tool_subject_from_observation(canonical_name, exposed_name, item))
        })
        .or_else(|| pending.map(|item| item.subject.clone()))
}


/// Whether a preview is the whole result, so counts over it are totals.
pub(super) fn preview_is_complete(preview: &str) -> bool {
    !preview.trim_end().ends_with(TOOL_PREVIEW_TRUNCATION_MARKER)
        && preview.len() < TOOL_OBSERVATION_PREVIEW_BYTES
}

/// The §5.2 count suffix a completed call adds to its header.
///
/// Only the host reads tool output. The observation it reads is a **2 KiB
/// bounded preview**, so a count over it is a total only when the preview is
/// the whole result; otherwise it is approximate and is marked `~`. A 5,000-line
/// read must never render `(64 lines)` as though that were the file (§5.1 "no
/// invented count"). Anything the host cannot count truthfully stays absent.
pub(super) fn tool_result_summary(name: &str, preview: Option<&str>) -> Option<String> {
    let preview = preview?;
    let complete = preview_is_complete(preview);
    // `~` marks a count taken over the bounded window rather than the result.
    let approx = if complete { "" } else { "~" };
    match name {
        // §5.2 admits `({start}-{end})`, `({start}-{end} of {total})`,
        // `(empty)` and `({n} pages)` for Read — never a bare line count, which
        // over a bounded preview is the preview's own size and not the file's.
        "read_file" | "view_file" => complete
            .then(|| preview.lines().count() == 0)
            .and_then(|empty| empty.then(|| "(empty)".to_owned())),
        "search_repository" | "grep" | "Grep" | "glob" | "Glob" | "codebase_search"
        | "file_search" => {
            let matches = preview
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            let files = preview
                .lines()
                .filter_map(|line| line.split_once(':').map(|(path, _)| path))
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            Some(match (matches, files) {
                (0, _) => "(no matches)".to_owned(),
                (1, _) if complete => "(1 match)".to_owned(),
                // Lines with no `path:` prefix are the path-list shape of
                // `glob` / `file_search`, so the tally is files, not matches.
                (matches, 0) => format!("({approx}{matches} files)"),
                (matches, files) => {
                    format!("({approx}{matches} matches in {approx}{files} files)")
                }
            })
        }
        "list_dir" | "list_directory" | "ls" => {
            let entries = preview
                .lines()
                .filter(|line| !line.trim().is_empty())
                .count();
            Some(format!("({approx}{entries} entries)"))
        }
        _ => None,
    }
}

impl ToolSubjectStash {
    pub(super) fn new() -> Self {
        Self {
            by_name: HashMap::new(),
            by_call_id: HashMap::new(),
        }
    }

    pub(super) fn push(&mut self, name: String, call_id: Option<String>, info: PendingToolInfo) {
        let Some(id) = call_id else {
            return;
        };
        if let Some((prior_name, _)) = self.by_call_id.insert(id.clone(), (name.clone(), info)) {
            self.remove_name_id(&prior_name, &id);
        }
        self.by_name.entry(name).or_default().push_back(id);
    }

    /// Reads a stashed subject without consuming it.
    ///
    /// An approval row is projected while the call is still pending, so its
    /// subject must not be taken away from the eventual `ToolStarted` row.
    pub(super) fn peek(&self, name: &str, call_id: Option<&str>) -> Option<&PendingToolInfo> {
        let id = call_id?;
        let (stashed_name, info) = self.by_call_id.get(id)?;
        (stashed_name == name).then_some(info)
    }

    pub(super) fn take(&mut self, name: &str, call_id: Option<&str>) -> Option<PendingToolInfo> {
        if let Some(id) = call_id {
            let (stashed_name, info) = self.by_call_id.remove(id)?;
            self.remove_name_id(&stashed_name, id);
            return (stashed_name == name).then_some(info);
        }

        let queue = self.by_name.get_mut(name)?;
        queue.retain(|id| {
            self.by_call_id
                .get(id)
                .is_some_and(|(stashed_name, _)| stashed_name == name)
        });
        // A missing envelope identity cannot distinguish parallel same-name
        // calls. Correlate only a single remaining candidate; never guess FIFO.
        if queue.len() != 1 {
            return None;
        }
        let id = queue.pop_front()?;
        self.by_name.remove(name);
        self.by_call_id.remove(&id).map(|(_, info)| info)
    }

    pub(super) fn remove_name_id(&mut self, name: &str, call_id: &str) {
        if let Some(queue) = self.by_name.get_mut(name) {
            queue.retain(|id| id != call_id);
            if queue.is_empty() {
                self.by_name.remove(name);
            }
        }
    }
}

pub(super) fn args_detail_preview(args: &serde_json::Value) -> String {
    redact_json_preview(args)
}

pub(super) fn stash_tool_subjects_from_response(
    pending: &mut ToolSubjectStash,
    response: &plakous::model::ModelResponse,
) {
    for item in response.output() {
        for block in item.blocks() {
            if let ContentBlock::ToolCall(call) = block {
                let name = call.canonical_name().as_str().to_owned();
                let call_id = Some(call.call_id().as_uuid().to_string());
                let args_val = call.arguments().cloned().or_else(|| {
                    let raw = call.raw_arguments().trim();
                    if raw.is_empty() {
                        None
                    } else {
                        serde_json::from_str(raw).ok()
                    }
                });
                let subject = args_val
                    .as_ref()
                    .and_then(|v| tool_subject_from_args(&name, v))
                    .map_or_else(|| name.clone(), |subject| redact_text_preview(&subject));
                let detail = args_val
                    .as_ref()
                    .map_or_else(|| subject.clone(), args_detail_preview);
                pending.push(name, call_id, PendingToolInfo { subject, detail });
            }
        }
    }
}

#[cfg(test)]
mod tests;
