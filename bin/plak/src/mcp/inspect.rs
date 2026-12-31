//! `plak_inspect`: read-only inspection of one session's agent tree,
//! background processes, workspace changes and optional file diff.

use std::cmp::Reverse;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use plak_client::{Error, Host, routes};
use plakd_wire_types::views::{NodeView, ProcessStatus, ProcessView, TreeView};
use plakd_wire_types::workspace_view::{
    ChangesContent, ChangesDiffRequest, ChangesDiffResponse, ChangesEntry, ChangesStatusResponse,
    FilesReadRequest, FilesReadResponse, PAGE_BYTES, PATH_BYTES, ProcessesResponse,
    WorkspaceRefusal,
};
use serde_json::{Map, Value, json};

use super::{Arguments, MAX_BYTES, cut_json_string, error_line};
use crate::{Failure, turn};

/// Sections requested by `plak_inspect`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Include {
    pub(super) agents: bool,
    pub(super) processes: bool,
    pub(super) changes: bool,
}

impl Include {
    pub(super) const ALL: Self = Self {
        agents: true,
        processes: true,
        changes: true,
    };
}

/// Decoded file diff payload from `changes/diff` or `files/read`.
pub(super) enum DiffData {
    Text {
        patch: String,
        server_truncated: bool,
        synthetic: bool,
    },
    Binary(String),
}

pub(super) struct ChangesResult {
    pub(super) status: ChangesStatusResponse,
    pub(super) diff: Option<Result<DiffData, String>>,
}

/// Parses `include`, defaulting to all three sections when omitted.
pub(super) fn parse_include(args: &Arguments<'_>, has_diff: bool) -> Result<Include, Failure> {
    let bad = || Failure::usage("include must be a list of agents, processes or changes");
    let Some(value) = args.0.get("include") else {
        return Ok(Include::ALL);
    };
    if value.is_null() {
        return Ok(Include::ALL);
    }
    let Value::Array(items) = value else {
        return Err(bad());
    };
    let mut include = Include {
        agents: false,
        processes: false,
        changes: false,
    };
    for item in items {
        match item.as_str() {
            Some("agents") => include.agents = true,
            Some("processes") => include.processes = true,
            Some("changes") => include.changes = true,
            _ => return Err(bad()),
        }
    }
    if !include.agents && !include.processes && !include.changes && !has_diff {
        return Err(Failure::usage(
            "include must name at least one of agents, processes or changes",
        ));
    }
    Ok(include)
}

/// Validates and normalizes a workspace-relative `diff_path`.
pub(super) fn parse_diff_path(raw: Option<String>) -> Result<Option<String>, Failure> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if raw.len() > PATH_BYTES {
        return Err(Failure::usage(format!(
            "diff_path must be at most {PATH_BYTES} bytes"
        )));
    }
    if raw.chars().any(char::is_control) {
        return Err(Failure::usage(
            "diff_path cannot contain control characters",
        ));
    }
    if raw.trim().is_empty() || raw.starts_with('/') {
        return Err(Failure::usage(
            "diff_path must be a relative path inside the workspace",
        ));
    }
    let mut parts = Vec::new();
    for part in raw.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                return Err(Failure::usage(
                    "diff_path must be a relative path inside the workspace",
                ));
            }
            name if name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".jj") => {
                return Err(Failure::usage("diff_path cannot inspect .git or .jj"));
            }
            name => parts.push(name),
        }
    }
    if parts.is_empty() {
        return Err(Failure::usage("diff_path must name a file"));
    }
    Ok(Some(parts.join("/")))
}

pub(super) async fn inspect(
    host: Option<&str>,
    args: &Arguments<'_>,
    phase: &mut String,
) -> Result<Value, Failure> {
    args.check(&["session", "include", "diff_path"])?;
    let diff_path = parse_diff_path(args.text("diff_path")?)?;
    let include = parse_include(args, diff_path.is_some())?;
    let (mut connection, row) = super::session(host, args).await?;
    *phase = format!("inspecting session {}", row.session);
    let host = connection.host().clone();
    let session_id = row.session.clone();

    let agents_fut = async {
        if !include.agents {
            return None;
        }
        let fetched = match crate::attach(&mut connection, &row.node).await {
            Ok(mut view) => connection
                .topology(&mut view)
                .await
                .map_err(|error| Failure::from_error("read the agent tree", &error)),
            Err(failure) => Err(failure),
        };
        Some(fetched.map_err(|failure| error_line(&failure)))
    };
    let processes_fut = async {
        if !include.processes {
            return None;
        }
        Some(fetch_processes(&host, &session_id).await)
    };
    let changes_fut = async {
        if !include.changes && diff_path.is_none() {
            return None;
        }
        Some(fetch_changes(&host, &session_id, diff_path.as_deref()).await)
    };

    let (agents, processes, changes) = tokio::join!(agents_fut, processes_fut, changes_fut);
    Ok(assemble(
        &session_id,
        include,
        diff_path.as_deref(),
        agents,
        processes,
        changes,
    ))
}

pub(super) async fn fetch_processes(
    host: &Host,
    session: &str,
) -> Result<Vec<ProcessView>, String> {
    let path = format!("/api/sessions/{session}/processes");
    let value = routes::post(host, &path, &json!({}))
        .await
        .map_err(|error| workspace_error(&error))?;
    let response: ProcessesResponse =
        serde_json::from_value(value).map_err(|error| format!("decode processes: {error}"))?;
    let (mut running, mut finished): (Vec<_>, Vec<_>) = response
        .processes
        .into_iter()
        .partition(|process| process.status.is_live());
    running.sort_by_key(|process| process.started_at);
    finished.sort_by_key(|process| {
        Reverse(
            process
                .started_at
                .saturating_mul(1000)
                .saturating_add(process.elapsed_ms),
        )
    });
    running.extend(finished);
    Ok(running)
}

async fn fetch_changes(
    host: &Host,
    session: &str,
    diff_path: Option<&str>,
) -> Result<ChangesResult, String> {
    let status_path = format!("/api/sessions/{session}/changes/status");
    let value = routes::post(host, &status_path, &json!({}))
        .await
        .map_err(|error| workspace_error(&error))?;
    let status: ChangesStatusResponse =
        serde_json::from_value(value).map_err(|error| format!("decode changes: {error}"))?;
    let diff = match diff_path {
        Some(path) => Some(fetch_diff(host, session, &status, path).await),
        None => None,
    };
    Ok(ChangesResult { status, diff })
}

async fn fetch_diff(
    host: &Host,
    session: &str,
    status: &ChangesStatusResponse,
    path: &str,
) -> Result<DiffData, String> {
    let Some(entry) = status.entries.iter().find(|entry| entry.path == path) else {
        return Err(format!("no changed file at {path}"));
    };
    match entry.content {
        ChangesContent::TooLarge { .. } => return Err("file is too large to diff".into()),
        ChangesContent::Unsupported => return Err("not a regular file".into()),
        ChangesContent::Missing | ChangesContent::File { .. } => {}
    }
    if entry.state == "??" {
        let ChangesContent::File { size, .. } = entry.content else {
            return Err("untracked path is missing or not a regular file".into());
        };
        let route = format!("/api/sessions/{session}/files/read");
        let request = FilesReadRequest {
            node: None,
            path: entry.path.clone(),
            expected: None,
            offset: 0,
            max_bytes: PAGE_BYTES,
        };
        let body = serde_json::to_value(request).map_err(|error| error.to_string())?;
        let value = routes::post(host, &route, &body)
            .await
            .map_err(|error| workspace_error(&error))?;
        let response: FilesReadResponse =
            serde_json::from_value(value).map_err(|error| format!("decode file read: {error}"))?;
        let bytes = STANDARD
            .decode(&response.bytes_b64)
            .map_err(|error| format!("decode file bytes: {error}"))?;
        let has_more = response.next.is_some();
        let Some(text) = decode_untracked_utf8(&bytes, has_more) else {
            return Ok(DiffData::Binary(String::new()));
        };
        let truncated = has_more || response.size > PAGE_BYTES || size > PAGE_BYTES;
        return Ok(DiffData::Text {
            patch: added_diff(&entry.path, text),
            server_truncated: truncated,
            synthetic: true,
        });
    }
    if status.repository.toplevel != status.repository.workspace {
        return Err("diffs require a session at the repository root".into());
    }
    let route = format!("/api/sessions/{session}/changes/diff");
    let request = ChangesDiffRequest {
        node: None,
        repository: status.repository.clone(),
        observation: status.observation.clone(),
        entry: entry.clone(),
    };
    let body = serde_json::to_value(request).map_err(|error| error.to_string())?;
    let value = routes::post(host, &route, &body)
        .await
        .map_err(|error| workspace_error(&error))?;
    let response: ChangesDiffResponse =
        serde_json::from_value(value).map_err(|error| format!("decode diff: {error}"))?;
    let bytes = STANDARD
        .decode(&response.bytes_b64)
        .map_err(|error| format!("decode diff bytes: {error}"))?;
    let text = String::from_utf8_lossy(&bytes).into_owned();
    if response.binary {
        Ok(DiffData::Binary(text))
    } else {
        Ok(DiffData::Text {
            patch: text,
            server_truncated: false,
            synthetic: false,
        })
    }
}

/// Extracts the typed workspace refusal code from an HTTP error body when present.
pub(super) fn workspace_error(error: &Error) -> String {
    if let Error::Http { body, .. } = error
        && let Ok(refusal) = serde_json::from_str::<WorkspaceRefusal>(body)
        && let Ok(Value::String(code)) = serde_json::to_value(refusal.error)
    {
        return code;
    }
    error.to_string().replace('\n', " ")
}

/// Decodes bytes from `/files/read` as UTF-8, allowing a trailing incomplete
/// multi-byte character when `has_more` indicates a non-final page split.
pub(super) fn decode_untracked_utf8(bytes: &[u8], has_more: bool) -> Option<&str> {
    if bytes.contains(&0) {
        return None;
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(error) if has_more && error.error_len().is_none() => {
            std::str::from_utf8(&bytes[..error.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

/// Builds a synthetic unified diff for a validated UTF-8 untracked file.
pub(super) fn added_diff(path: &str, text: &str) -> String {
    let safe_path = if path.chars().any(char::is_control) {
        format!("{path:?}")
    } else {
        format!("b/{path}")
    };
    let lines = text.lines().count();
    let mut diff = format!("--- /dev/null\n+++ {safe_path}\n");
    if lines > 0 {
        let _ = writeln!(diff, "@@ -0,0 +1,{lines} @@");
    }
    for line in text.split_inclusive('\n') {
        diff.push('+');
        diff.push_str(line);
    }
    if !text.is_empty() && !text.ends_with('\n') {
        diff.push_str("\n\\ No newline at end of file\n");
    }
    diff
}

pub(super) fn agent_value(node: &NodeView) -> Value {
    let state = match (&node.parent_agent_id, node.active_turn) {
        (None, true) => "busy".to_owned(),
        (None, false) => "idle".to_owned(),
        (Some(_), _) => turn::tag(serde_json::to_value(node.status).unwrap_or_default()),
    };
    let mut object = json!({"agent": node.agent_id, "state": state});
    if let Some(template) = &node.template {
        object["template"] = template.clone().into();
    }
    if !node.model_tuple.is_empty() {
        let model = if node.model_account.is_empty() {
            node.model_tuple.clone()
        } else {
            format!("{}={}", node.model_account, node.model_tuple)
        };
        object["model"] = model.into();
    }
    if let Some(parent) = &node.parent_agent_id {
        object["parent"] = parent.clone().into();
    }
    if !node.description.trim().is_empty() {
        object["title"] = turn::one_line(&node.description, 100).into();
    }
    if let Some(fault) = &node.fault {
        object["fault"] = turn::one_line(fault, 120).into();
    }
    object
}

pub(super) fn process_value(process: &ProcessView) -> Value {
    let (state, exit) = match process.status {
        ProcessStatus::Running => ("running", None),
        ProcessStatus::Stopping => ("stopping", None),
        ProcessStatus::Exited(code) => ("exited", code),
        ProcessStatus::Stopped => ("stopped", None),
        ProcessStatus::Released => ("released", None),
        ProcessStatus::OutcomeUnknown => ("outcome_unknown", None),
    };
    let mut object = json!({
        "id": process.id,
        "command": turn::one_line(&process.command, 160),
        "state": state,
    });
    if let Some(code) = exit {
        object["exit"] = code.into();
    }
    if process.owner != "root" && !process.owner.is_empty() {
        object["owner"] = process.owner.clone().into();
    }
    object
}

fn change_value(entry: &ChangesEntry) -> Value {
    json!({"status": entry.state, "path": entry.path})
}

fn map_bytes(map: &Map<String, Value>) -> usize {
    Value::Object(map.clone()).to_string().len()
}

/// Inserts a bounded JSON array section with optional `<key>_more` and truncation flag.
fn insert_section(
    map: &mut Map<String, Value>,
    key: &str,
    more_key: &str,
    truncated_key: Option<(&str, bool)>,
    items: Vec<Value>,
    cap: usize,
    reserve: usize,
) {
    let total = items.len();
    let overhead = key.len() + more_key.len() + 64;
    let budget = MAX_BYTES
        .saturating_sub(map_bytes(map))
        .saturating_sub(reserve)
        .saturating_sub(overhead)
        .min(cap);
    let mut kept = Vec::new();
    let mut used = 2; // `[]`
    for item in items {
        let len = item.to_string().len();
        let sep = usize::from(!kept.is_empty());
        if used + sep + len > budget {
            break;
        }
        used += sep + len;
        kept.push(item);
    }
    let more = total.saturating_sub(kept.len());
    map.insert(key.into(), Value::Array(kept));
    if more > 0 {
        map.insert(more_key.into(), more.into());
    }
    if let Some((flag_key, server_truncated)) = truncated_key
        && (server_truncated || more > 0)
    {
        map.insert(flag_key.into(), true.into());
    }
}

/// Enforces `map_bytes(map) <= MAX_BYTES` as a strict final postcondition.
fn enforce_budget(map: &mut Map<String, Value>, diff_meta: Option<(usize, bool)>) {
    if map_bytes(map) <= MAX_BYTES {
        return;
    }
    // 1. Trim `diff` first (if present).
    if let Some(patch) = map.get("diff").and_then(Value::as_str).map(str::to_owned) {
        let excess = map_bytes(map) - MAX_BYTES;
        let current_len = serde_json::to_string(&patch).map_or(2, |s| s.len());
        let (total, server_truncated) = diff_meta.unwrap_or((patch.len(), false));
        let target = current_len.saturating_sub(excess + 64).max(2);
        let (head, _) = cut_json_string(&patch, target);
        map.insert("diff".into(), head.into());
        let note = if server_truncated {
            format!("the first {} of at least {total} bytes", head.len())
        } else {
            format!("the first {} of {total} bytes", head.len())
        };
        map.insert("diff_cut".into(), note.into());
    }
    // 2. Pop trailing entries from arrays (changes -> processes -> agents).
    for (key, more_key, truncated_key) in [
        ("changes", "changes_more", Some("changes_truncated")),
        ("processes", "processes_more", None),
        ("agents", "agents_more", None),
    ] {
        while map_bytes(map) > MAX_BYTES {
            let popped = map
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .and_then(Vec::pop)
                .is_some();
            if !popped {
                break;
            }
            let prev = map.get(more_key).and_then(Value::as_u64).unwrap_or(0);
            map.insert(more_key.into(), (prev + 1).into());
            if let Some(flag_key) = truncated_key {
                map.insert(flag_key.into(), true.into());
            }
        }
    }
    // 3. Drop `diff` completely if still over, then trim error strings.
    if map_bytes(map) > MAX_BYTES && map.remove("diff").is_some() {
        let (total, server_truncated) = diff_meta.unwrap_or((0, false));
        let note = if server_truncated {
            format!("omitted (at least {total} bytes); response at 20 KB cap")
        } else {
            format!("omitted ({total} bytes); response at 20 KB cap")
        };
        map.insert("diff_cut".into(), note.into());
    }
    for key in [
        "diff_error",
        "changes_error",
        "processes_error",
        "agents_error",
    ] {
        if map_bytes(map) <= MAX_BYTES {
            break;
        }
        if let Some(text) = map.get(key).and_then(Value::as_str).map(str::to_owned) {
            let excess = map_bytes(map) - MAX_BYTES;
            let current_len = serde_json::to_string(&text).map_or(2, |s| s.len());
            let target = current_len.saturating_sub(excess + 8).max(2);
            let (head, _) = cut_json_string(&text, target);
            map.insert(key.into(), head.into());
        }
    }
}

/// Assembles the compact `plak_inspect` response strictly within [`MAX_BYTES`].
pub(super) fn assemble(
    session: &str,
    include: Include,
    diff_path: Option<&str>,
    agents: Option<Result<TreeView, String>>,
    processes: Option<Result<Vec<ProcessView>, String>>,
    changes: Option<Result<ChangesResult, String>>,
) -> Value {
    let mut map = Map::new();
    map.insert("session".into(), session.into());
    if let Some(path) = diff_path {
        map.insert("diff_path".into(), path.into());
    }

    let (mut agent_items, mut process_items, mut change_items) = (None, None, None);
    let mut changes_server_truncated = false;
    let mut diff_data = None;

    if let Some(result) = agents {
        match result {
            Ok(tree) => agent_items = Some(tree.nodes.iter().map(agent_value).collect::<Vec<_>>()),
            Err(error) => {
                map.insert("agents_error".into(), turn::one_line(&error, 240).into());
            }
        }
    }
    if let Some(result) = processes {
        match result {
            Ok(rows) => process_items = Some(rows.iter().map(process_value).collect::<Vec<_>>()),
            Err(error) => {
                map.insert("processes_error".into(), turn::one_line(&error, 240).into());
            }
        }
    }
    if let Some(result) = changes {
        match result {
            Ok(loaded) => {
                changes_server_truncated = loaded.status.truncated;
                if include.changes {
                    change_items = Some(
                        loaded
                            .status
                            .entries
                            .iter()
                            .map(change_value)
                            .collect::<Vec<_>>(),
                    );
                }
                if let Some(diff) = loaded.diff {
                    match diff {
                        Ok(data) => diff_data = Some(data),
                        Err(error) => {
                            map.insert("diff_error".into(), turn::one_line(&error, 240).into());
                        }
                    }
                }
            }
            Err(error) => {
                let text = turn::one_line(&error, 240);
                if include.changes {
                    map.insert("changes_error".into(), text.clone().into());
                }
                if diff_path.is_some() {
                    map.insert("diff_error".into(), text.into());
                }
            }
        }
    }

    let has_text_diff = matches!(diff_data, Some(DiffData::Text { .. }));
    let reserve = if has_text_diff { 10_000 } else { 0 };

    if let Some(items) = agent_items {
        let cap = if has_text_diff { 4_000 } else { 6_000 };
        insert_section(&mut map, "agents", "agents_more", None, items, cap, reserve);
    }
    if let Some(items) = process_items {
        let cap = if has_text_diff { 2_500 } else { 4_000 };
        insert_section(
            &mut map,
            "processes",
            "processes_more",
            None,
            items,
            cap,
            reserve,
        );
    }
    if let Some(items) = change_items {
        let cap = if has_text_diff { 4_000 } else { MAX_BYTES };
        insert_section(
            &mut map,
            "changes",
            "changes_more",
            Some(("changes_truncated", changes_server_truncated)),
            items,
            cap,
            reserve,
        );
    }

    let mut diff_meta = None;
    if let Some(diff) = diff_data {
        match diff {
            DiffData::Binary(summary) => {
                map.insert("diff_binary".into(), true.into());
                if !summary.trim().is_empty() {
                    let avail = MAX_BYTES.saturating_sub(map_bytes(&map)).saturating_sub(32);
                    let (head, _) = cut_json_string(summary.trim_end(), avail);
                    map.insert("diff".into(), head.into());
                }
            }
            DiffData::Text {
                patch,
                server_truncated,
                synthetic,
            } => {
                if synthetic {
                    map.insert("diff_synthetic".into(), true.into());
                }
                let total_bytes = patch.len();
                diff_meta = Some((total_bytes, server_truncated));
                let cut_note = |shown: usize| {
                    if server_truncated && shown == total_bytes {
                        format!("truncated by host at {shown} bytes")
                    } else if server_truncated {
                        format!("the first {shown} of at least {total_bytes} bytes")
                    } else {
                        format!("the first {shown} of {total_bytes} bytes")
                    }
                };
                let full_avail = MAX_BYTES.saturating_sub(map_bytes(&map)).saturating_sub(8);
                let full_json_len = serde_json::to_string(&patch).map_or(usize::MAX, |s| s.len());
                if !server_truncated && full_json_len <= full_avail {
                    map.insert("diff".into(), patch.into());
                } else {
                    let max_note = cut_note(total_bytes).len().max(
                        format!("the first {total_bytes} of at least {total_bytes} bytes").len(),
                    );
                    let note_overhead = 12 + max_note + 2;
                    let avail = MAX_BYTES
                        .saturating_sub(map_bytes(&map))
                        .saturating_sub(8 + note_overhead);
                    let (head, _) = cut_json_string(&patch, avail);
                    map.insert("diff".into(), head.into());
                    map.insert("diff_cut".into(), cut_note(head.len()).into());
                }
            }
        }
    }

    enforce_budget(&mut map, diff_meta);
    Value::Object(map)
}
