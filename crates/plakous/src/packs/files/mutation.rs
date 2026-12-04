use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use plakous_tools::{
    ExecutionBackendError, ExecutionBackendErrorKind, ToolContext, ToolOutcome, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspaceExpectedFileState, WorkspaceMutationDisposition,
    WorkspaceMutationTransaction, WorkspaceMutationTransactionResult, WorkspaceReadSliceRequest,
    backend_runtime_error, operation_context,
};

use crate::packs::files::text::{
    PLAKOUS_TOOL_WRITE_BINARY, PLAKOUS_TOOL_WRITE_DIRECTORY,
    PLAKOUS_TOOL_WRITE_PARENT_NOT_DIRECTORY, PLAKOUS_TOOL_WRITE_STALE,
    PLAKOUS_TOOL_WRITE_TOO_LARGE, PLAKOUS_TOOL_WRITE_UNREAD,
};

pub(super) type WriteGuards = BTreeMap<PathBuf, WorkspaceExpectedFileState>;

pub(super) fn write_refusal(path: &Path, stale: bool) -> String {
    let template = if stale {
        PLAKOUS_TOOL_WRITE_STALE
    } else {
        PLAKOUS_TOOL_WRITE_UNREAD
    };
    template.replace("{path}", &quoted_path(path))
}

fn quoted_path(path: &Path) -> String {
    serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
}

pub(super) async fn overwrite_expected(
    context: &ToolContext,
    path: &Path,
    write_without_read: bool,
) -> Result<WorkspaceExpectedFileState, ToolRuntimeError> {
    // An observed file keeps the ordinary guard; only an unread one takes the
    // full-file text preflight.
    let text_preflight = write_without_read
        && !path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ipynb"))
        && context
            .environment()
            .last_text_read(context.run_id(), path)
            .is_none();
    let page_size = if text_preflight {
        plakous_tools::MAX_STANDARD_TEXT_BYTES
    } else {
        8_192
    };
    let read = context
        .environment()
        .read_workspace(
            WorkspaceReadSliceRequest::start(path, page_size).map_err(backend_runtime_error)?,
            operation_context(context),
        )
        .await;
    let read = match read {
        Ok(read) => read,
        Err(error) if error.kind() == ExecutionBackendErrorKind::NotFound => {
            return Ok(WorkspaceExpectedFileState::Missing);
        }
        Err(error) => return Err(write_read_error(path, error)),
    };
    if text_preflight {
        let mut bytes = read.bytes().to_vec();
        let mut cursor = read.next().cloned();
        while let Some(next) = cursor {
            context.check_cancelled()?;
            let slice = context
                .environment()
                .read_workspace(
                    WorkspaceReadSliceRequest::resume(next, page_size)
                        .map_err(backend_runtime_error)?,
                    operation_context(context),
                )
                .await
                .map_err(|error| {
                    if error.kind() == ExecutionBackendErrorKind::Conflict {
                        ToolRuntimeError::new(
                            ToolRuntimeErrorKind::WorkspacePolicy,
                            write_refusal(path, true),
                        )
                    } else {
                        write_read_error(path, error)
                    }
                })?;
            bytes.extend_from_slice(slice.bytes());
            cursor = slice.next().cloned();
        }
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            return Err(binary_write_refusal(path));
        }
        return Ok(WorkspaceExpectedFileState::Content(read.content()));
    }
    require_read(context, path, read.content(), is_binary(read.bytes()))
}

pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|byte| *byte == 0)
}

pub(super) fn write_read_error(path: &Path, error: ExecutionBackendError) -> ToolRuntimeError {
    let template = match error.kind() {
        ExecutionBackendErrorKind::ResourceLimit => PLAKOUS_TOOL_WRITE_TOO_LARGE,
        ExecutionBackendErrorKind::IsADirectory => PLAKOUS_TOOL_WRITE_DIRECTORY,
        ExecutionBackendErrorKind::NotADirectory => PLAKOUS_TOOL_WRITE_PARENT_NOT_DIRECTORY,
        _ => return backend_runtime_error(error),
    };
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::WorkspacePolicy,
        template.replace("{path}", &quoted_path(path)),
    )
}

pub(super) fn require_read(
    context: &ToolContext,
    path: &Path,
    revision: plakous_tools::WorkspaceContentIdentity,
    binary: bool,
) -> Result<WorkspaceExpectedFileState, ToolRuntimeError> {
    if binary {
        return Err(binary_write_refusal(path));
    }
    let observed = context.environment().last_text_read(context.run_id(), path);
    match observed {
        Some(identity) if identity == revision => Ok(WorkspaceExpectedFileState::Content(identity)),
        identity => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::WorkspacePolicy,
            write_refusal(path, identity.is_some()),
        )),
    }
}

fn binary_write_refusal(path: &Path) -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::WorkspacePolicy,
        PLAKOUS_TOOL_WRITE_BINARY.replace("{path}", &quoted_path(path)),
    )
}

pub(super) fn guarded_conflict(
    error: &ExecutionBackendError,
    guards: &WriteGuards,
) -> Option<String> {
    if error.kind() != ExecutionBackendErrorKind::Conflict {
        return None;
    }
    let path = error.workspace_conflict_path()?;
    let expected = guards.get(path)?;
    Some(write_refusal(
        path,
        matches!(expected, WorkspaceExpectedFileState::Content(_)),
    ))
}

fn change_line(path: &Path, action: char) -> String {
    format!("\n{action} {}", quoted_path(path))
}

/// Budget every path as changed before any filesystem effect. Account for the
/// nested result wrapper too, so no presentation silently drops a path.
pub(super) fn preflight_result(
    transaction: &WorkspaceMutationTransaction,
) -> Result<(), ToolRuntimeError> {
    let mut worst = format!("changed_files={}", transaction.mutations().len());
    for mutation in transaction.mutations() {
        worst.push_str(&change_line(mutation.path(), 'M'));
    }
    let once = serde_json::Value::String(worst.clone()).to_string();
    let twice = serde_json::Value::String(once).to_string();
    if twice.len() > plakous_model::SemanticJsonV1::maximum_string_bytes() - 4_096 {
        return Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::ResourceLimit,
            "file change result exceeds the text bound; split the transaction",
        ));
    }
    ToolOutcome::success_text(worst).map(|_| ())
}

pub(super) fn result_text(result: &WorkspaceMutationTransactionResult) -> String {
    let mut paths = result
        .items()
        .iter()
        .filter_map(|item| {
            let action = match item.disposition() {
                WorkspaceMutationDisposition::Created => 'A',
                WorkspaceMutationDisposition::Updated => 'M',
                WorkspaceMutationDisposition::Deleted => 'D',
                _ => return None,
            };
            Some((item.path(), action))
        })
        .collect::<Vec<_>>();
    paths.sort_unstable_by(|(left, _), (right, _)| left.as_os_str().cmp(right.as_os_str()));
    let mut text = format!("changed_files={}", paths.len());
    for (path, action) in paths {
        text.push_str(&change_line(path, action));
    }
    text
}

#[cfg(test)]
mod tests;
