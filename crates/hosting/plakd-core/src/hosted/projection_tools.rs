//! Deterministic tool subjects from committed arguments.

use std::fmt::Write as _;

use super::projection_text::redact_text_preview;
use plakd_wire_types::views::{ToolOperation as Op, presentation::ActivityKind};

fn operation(name: &str) -> Op {
    Op::classify(name, None, ActivityKind::Tool, None, None)
}

pub(crate) fn process_label(name: &str, args: &serde_json::Value) -> Option<&'static str> {
    plakd_wire_types::views::ToolOperation::process_operation(name, None, args)
        .and_then(plakd_wire_types::views::ToolOperation::process_label)
}

pub(crate) fn process_ids(args: &serde_json::Value) -> Vec<String> {
    let id = |value: &serde_json::Value| {
        value
            .as_u64()
            .filter(|n| *n != 0)
            .map(|n| n.to_string())
            .or_else(|| {
                value.as_str().and_then(|s| {
                    let s = s.trim();
                    let s = s.strip_prefix('p').unwrap_or(s);
                    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
                        return None;
                    }
                    s.parse::<u64>()
                        .ok()
                        .filter(|n| *n != 0)
                        .map(|n| n.to_string())
                })
            })
    };
    if let Some(ids) = args
        .get("session_ids")
        .or_else(|| args.get("task_ids"))
        .or_else(|| args.get("ids"))
        .and_then(serde_json::Value::as_array)
    {
        return ids
            .iter()
            .map(|value| id(value).unwrap_or_else(|| "(unknown)".into()))
            .collect();
    }
    ["session_id", "bash_id", "task_id", "shell_id", "id"]
        .iter()
        .find_map(|key| {
            args.get(key)
                .map(|value| id(value).unwrap_or_else(|| "(unknown)".into()))
        })
        .into_iter()
        .collect()
}

fn process_subject(label: &str, args: &serde_json::Value) -> String {
    let action = match label {
        "process_session_wait" => "Waiting on process",
        "process_session_read" => "Read output of process",
        "process_session_write" => "Sent input to process",
        "process_session_interrupt" => "Sent interrupt to process",
        "process_session_terminate" => "Stopped process",
        _ => "",
    };
    let mut ids = process_ids(args);
    if label == "process_session_write" {
        let bytes = args
            .get("input")
            .or_else(|| args.get("chars"))
            .and_then(serde_json::Value::as_str)
            .map_or(0, str::len);
        for id in &mut ids {
            let _ = write!(id, " · {bytes} bytes");
        }
    }
    crate::hosted::sessions::bound_subject_to(
        &redact_text_preview(&ids.join(", ")),
        240 - action.len() - 1,
    )
}

/// One §5.2 collapsed header subject, built from the tool's own arguments.
///
/// The header formats are normative: `Run {command}`, `Read {path} ({a}-{b})`,
/// `Search "{pattern}"[ in {path}]`, `Edit {path} +{ins}/-{del}`, `Fetch {url}`,
/// `List {path}`. Result-derived counts arrive later from
/// the live result summarizer; the renderer never parses tool output for them.
pub(crate) fn tool_subject_from_args(name: &str, args: &serde_json::Value) -> Option<String> {
    let obj = args.as_object()?;
    if let Some(label) = process_label(name, args).filter(|label| *label != "Shell") {
        return Some(process_subject(label, args));
    }
    let first_str = |keys: &[&str]| {
        keys.iter().find_map(|k| {
            obj.get(*k)
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| {
                    plakous::tools::preview_redaction::text(s)
                        .chars()
                        .take(160)
                        .collect::<String>()
                })
        })
    };
    let first_u64 = |keys: &[&str]| {
        keys.iter()
            .find_map(|k| obj.get(*k).and_then(serde_json::Value::as_u64))
    };
    match operation(name) {
        Op::Run => first_str(&["cmd", "command"]),
        Op::Read => {
            let path = first_str(&[
                "path",
                "file",
                "filepath",
                "target",
                "target_file",
                "file_path",
            ])?;
            // `({start}-{end})` only when the caller actually bounded the read.
            let start = first_u64(&["offset", "start", "start_line", "line"]);
            let limit = first_u64(&["limit", "count", "lines"]);
            Some(match (start, limit) {
                // `limit` counts lines, so the last line read is
                // `start + limit - 1`; `start + limit` named a line the call
                // never asked for.
                (Some(start), Some(limit)) if limit > 0 => format!(
                    "{path} ({start}-{})",
                    start.saturating_add(limit).saturating_sub(1)
                ),
                (Some(start), _) => format!("{path} ({start}-)"),
                _ => path,
            })
        }
        Op::Search => {
            let pattern = first_str(&["query", "pattern", "regex"])?;
            let scope = first_str(&["path", "dir", "directory", "glob"]);
            Some(match scope {
                Some(scope) => format!("\"{pattern}\" in {scope}"),
                None => format!("\"{pattern}\""),
            })
        }
        Op::List => first_str(&["path", "dir", "directory", "target_directory"]),
        Op::Fetch if name != "web__run" => first_str(&["url"]).map(|url| url_host(&url).to_owned()),
        Op::Fetch => first_str(&["url", "query", "prompt"]),
        Op::GenerateImage => {
            let path = first_str(&["path"])?;
            Some(match first_str(&["size"]) {
                Some(size) => format!("{path} ({size})"),
                None => path,
            })
        }
        Op::WebSearch | Op::XSearch => first_str(&["query"]).map(|query| format!("\"{query}\"")),
        Op::Mcp => mcp_arguments_subject(obj),
        Op::Edit | Op::Write if name != "apply_patch" => {
            let path = first_str(&["file_path", "path", "target_file"])?;
            let added = obj
                .get("new_text")
                .or_else(|| obj.get("new_string"))
                .or_else(|| obj.get("contents"))
                .or_else(|| obj.get("content"))
                .and_then(|v| v.as_str())
                .map(|text| text.lines().count());
            let removed = obj
                .get("old_text")
                .or_else(|| obj.get("old_string"))
                .and_then(|v| v.as_str())
                .map(|text| text.lines().count());
            Some(match (added, removed) {
                (Some(added), Some(removed)) => format!("{path} +{added}/-{removed}"),
                (Some(added), None) => format!("{path} +{added}/-0"),
                _ => path,
            })
        }
        Op::Plan => plan_header_subject(obj),
        _ => match name {
            // §5.9: a subagent row names the class it spawned and its brief.
            "spawn_agent" => {
                let class = first_str(&["class"]);
                let brief = first_str(&["description", "prompt", "name"]);
                match (class, brief) {
                    (Some(class), Some(brief)) => Some(format!("{class} · {brief}")),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
            // The three read-side topology tools carry §5.2 subjects too. Left
            // to the generic fallback they rendered as a bare tool name, because
            // none of their arguments is `path`/`query`/`prompt`/`url`.
            "wait_agents" => {
                let ids = obj
                    .get("agent_ids")
                    .and_then(serde_json::Value::as_array)
                    .map(|ids| {
                        ids.iter()
                            .filter_map(serde_json::Value::as_str)
                            .filter(|id| !plakd_wire_types::topology::is_process_task_id(id))
                            .collect::<Vec<_>>()
                            .join(",")
                    })
                    .filter(|ids| !ids.is_empty())?;
                Some(match first_u64(&["timeout_ms"]) {
                    Some(ms) => format!("{ids} · up to {}", format_wait_bound(ms)),
                    None => ids,
                })
            }
            "list_agents" => Some("agents".to_owned()),
            "message_agent" | "recover_agent" => first_str(&["agent_id"]),
            "stop_agent" => first_str(&["agent_id"]).map(|id| match first_str(&["mode"]) {
                Some(mode) if mode == "close" => format!("{id} · close"),
                _ => id,
            }),
            "apply_agent_changes" => {
                first_str(&["agent_id"]).map(|id| match first_str(&["action"]) {
                    Some(action) => format!("{id} · {action}"),
                    None => id,
                })
            }
            // A `wait*` continuation names the cell it resumes and the bound it
            // waits under; the Compose row keeps the counts.
            "wait" | "wait_js" | "wait_py" => {
                let cell = first_str(&["cell_id"])
                    .or_else(|| first_u64(&["cell_id"]).map(|id| id.to_string()));
                let bound = first_u64(&["yield_time_ms"])
                    .map(|ms| format!("up to {}", format_wait_bound(ms)));
                let terminate = obj
                    .get("terminate")
                    .and_then(serde_json::Value::as_bool)
                    .unwrap_or(false);
                let mut parts = Vec::new();
                if let Some(cell) = cell {
                    parts.push(format!("cell {cell}"));
                }
                if terminate {
                    parts.push("terminate".to_owned());
                } else if let Some(bound) = bound {
                    parts.push(bound);
                }
                (!parts.is_empty()).then(|| parts.join(" · "))
            }
            "apply_patch" => {
                let patch = obj
                    .get("patch")
                    .or_else(|| obj.get("input"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                Some(patch_subject(patch))
            }
            _ => first_str(&["path", "query", "prompt", "url", "name", "cmd", "command"]),
        },
    }
}

/// What an agent that runs this call does, as one line: `Running cargo test`,
/// `Reading src/main.rs`. Redacted and bounded as a row's subject is.
pub(crate) fn tool_action(
    name: &str,
    exposed: Option<&str>,
    call: Option<&plakous::agent::ToolCallObservation>,
) -> String {
    let arguments = call.map(plakous::agent::ToolCallObservation::arguments_preview);
    let kind = super::activity::tool_activity_kind(name);
    let (verb, alone) = match Op::classify(name, exposed, kind, None, arguments) {
        Op::Run => ("Running", "a command"),
        Op::WaitProcess => ("Waiting for process", ""),
        Op::ReadProcess => ("Reading process", ""),
        Op::InputProcess => ("Writing to process", ""),
        Op::InterruptProcess => ("Interrupting process", ""),
        Op::StopProcess => ("Stopping process", ""),
        Op::Read => ("Reading", "a file"),
        Op::Search => ("Searching", "files"),
        Op::Edit => ("Editing", "a file"),
        Op::Write => ("Writing", "a file"),
        Op::Fetch => ("Fetching", "a page"),
        Op::WebSearch => ("Searching the web for", "something"),
        Op::XSearch => ("Searching X for", "something"),
        Op::GenerateImage => ("Generating", "an image"),
        Op::List => ("Listing", "files"),
        Op::Plan => return "Planning".to_owned(),
        Op::Compose => return "Running code".to_owned(),
        Op::SpawnAgent => ("Starting", "an agent"),
        Op::WaitAgent => ("Waiting for", "agents"),
        Op::MessageAgent => ("Messaging", "an agent"),
        Op::SubmitResult => return "Submitting its result".to_owned(),
        Op::Compact => return "Compacting".to_owned(),
        Op::Mcp
        | Op::Agent
        | Op::ListAgents
        | Op::Adopt
        | Op::CloseAgent
        | Op::InterruptAgent
        | Op::RecoverAgent
        | Op::DiscardWorkspace
        | Op::StopAll
        | Op::Generic => ("Using", exposed.unwrap_or(name)),
    };
    // Arguments cut to their preview no longer read as JSON; the runtime took
    // its subject from the whole call.
    let subject = arguments
        .filter(|_| verb != "Using")
        .and_then(|arguments| serde_json::from_str(arguments).ok())
        .and_then(|arguments| tool_subject_from_args(name, &arguments))
        .or_else(|| {
            call.filter(|_| verb != "Using" && !is_web_or_mcp_row(name))?
                .subject()
                .map(str::to_owned)
        })
        .filter(|subject| !subject.is_empty());
    let action = format!("{verb} {}", subject.as_deref().unwrap_or(alone));
    crate::hosted::sessions::live_tool_subject(action.trim_end())
}

/// Web search, fetch, image generation and MCP rows carry the host's own
/// subject: the runtime's generic one would be a raw query, a whole URL or
/// one argument.
pub(crate) fn is_web_or_mcp_row(name: &str) -> bool {
    name != "web__run"
        && matches!(
            operation(name),
            Op::Fetch | Op::WebSearch | Op::XSearch | Op::GenerateImage | Op::Mcp
        )
}

/// The host a fetch row names: never the scheme, credentials, path, query
/// or fragment of the URL, which the expanded detail still shows.
fn url_host(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    if host.is_empty() { url } else { host }
}

/// Most bytes of an MCP call's argument summary.
pub(crate) const MCP_ARGUMENTS_SUBJECT_BYTES: usize = 120;

/// A bounded `key=value` summary of an MCP call's scalar arguments, in key
/// order; nested values show as `key=…`.
fn mcp_arguments_subject(args: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let mut summary = String::new();
    for (key, value) in args {
        let value = match value {
            serde_json::Value::String(text) => {
                let text = plakous::tools::preview_redaction::text(text.trim());
                let mut cut: String = text.chars().take(40).collect();
                if cut.len() < text.len() {
                    cut.push('…');
                }
                format!("\"{cut}\"")
            }
            serde_json::Value::Array(_) | serde_json::Value::Object(_) => "…".to_owned(),
            scalar => scalar.to_string(),
        };
        if !summary.is_empty() {
            summary.push(' ');
        }
        let _ = write!(summary, "{key}={value}");
        if summary.len() > MCP_ARGUMENTS_SUBJECT_BYTES {
            let mut end = MCP_ARGUMENTS_SUBJECT_BYTES;
            while !summary.is_char_boundary(end) {
                end -= 1;
            }
            summary.truncate(end);
            summary.push('…');
            break;
        }
    }
    (!summary.is_empty()).then_some(summary)
}

/// `30s` / `1.5s` / `250ms` for a `wait*` yield bound.
pub(crate) fn format_wait_bound(ms: u64) -> String {
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let seconds = ms / 1000;
    let tenths = (ms % 1000) / 100;
    if tenths == 0 {
        format!("{seconds}s")
    } else {
        format!("{seconds}.{tenths}s")
    }
}

/// `Edit {path} +{ins}/-{del}` from a patch body, per §5.2.
///
/// A patch touching more than one file states the file count instead of a path
/// it would have to pick between.
pub(crate) fn patch_subject(patch: &str) -> String {
    if patch.is_empty() {
        return "patch".to_owned();
    }
    let mut files: Vec<&str> = Vec::new();
    for line in patch.lines() {
        for marker in [
            "*** Add File: ",
            "*** Update File: ",
            "*** Delete File: ",
            "+++ b/",
        ] {
            if let Some(touched) = line.strip_prefix(marker) {
                let touched = touched.trim();
                if !touched.is_empty() && !files.contains(&touched) {
                    files.push(touched);
                }
            }
        }
    }
    let adds = patch
        .lines()
        .filter(|line| line.starts_with('+') && !line.starts_with("+++"))
        .count();
    let dels = patch
        .lines()
        .filter(|line| line.starts_with('-') && !line.starts_with("---"))
        .count();
    match files.as_slice() {
        [only] => format!("{only} +{adds}/-{dels}"),
        [] => format!("patch +{adds}/-{dels}"),
        many => format!("{} files +{adds}/-{dels}", many.len()),
    }
}

/// Collapsed Plan subject: `5 items · 1 in progress`, never the key name `todos`.
fn plan_header_subject(obj: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let items = obj
        .get("todos")
        .or_else(|| obj.get("plan"))
        .and_then(serde_json::Value::as_array)?;
    let n = items.len();
    let in_progress = items
        .iter()
        .filter(|item| {
            item.get("status").and_then(serde_json::Value::as_str) == Some("in_progress")
        })
        .count();
    let noun = if n == 1 { "item" } else { "items" };
    Some(if in_progress > 0 {
        format!("{n} {noun} · {in_progress} in progress")
    } else {
        format!("{n} {noun}")
    })
}
