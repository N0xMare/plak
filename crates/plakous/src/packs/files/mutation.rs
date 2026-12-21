use std::path::Path;

use plakous_tools::{
    ExecutionBackendError, ExecutionBackendErrorKind, ToolContext, ToolOutcome, ToolRuntimeError,
    ToolRuntimeErrorKind, WorkspaceExpectedFileState, WorkspaceMutationDisposition,
    WorkspaceMutationTransaction, WorkspaceMutationTransactionResult, WorkspaceReadSliceRequest,
    backend_runtime_error, operation_context,
};

use crate::packs::files::text::{
    PLAKOUS_TOOL_WRITE_BINARY, PLAKOUS_TOOL_WRITE_DIRECTORY,
    PLAKOUS_TOOL_WRITE_PARENT_NOT_DIRECTORY, PLAKOUS_TOOL_WRITE_TOO_LARGE,
};

fn quoted_path(path: &Path) -> String {
    serde_json::Value::String(path.to_string_lossy().into_owned()).to_string()
}

/// The state a whole-file write expects `path` in: absent, or the text it
/// holds now. A write needs no earlier read; the expected content only stops
/// it from overwriting a change that lands while it is prepared. A binary file
/// is refused rather than replaced with text.
pub(super) async fn overwrite_expected(
    context: &ToolContext,
    path: &Path,
) -> Result<WorkspaceExpectedFileState, ToolRuntimeError> {
    let read = context
        .environment()
        .read_workspace(
            WorkspaceReadSliceRequest::start(path, 8_192).map_err(backend_runtime_error)?,
            operation_context(context),
        )
        .await;
    match read {
        Ok(read) if is_binary(read.bytes()) => Err(ToolRuntimeError::new(
            ToolRuntimeErrorKind::WorkspacePolicy,
            PLAKOUS_TOOL_WRITE_BINARY.replace("{path}", &quoted_path(path)),
        )),
        Ok(read) => Ok(WorkspaceExpectedFileState::Content(read.content())),
        Err(error) if error.kind() == ExecutionBackendErrorKind::NotFound => {
            Ok(WorkspaceExpectedFileState::Missing)
        }
        Err(error) => Err(write_read_error(path, error)),
    }
}

pub(super) fn is_binary(bytes: &[u8]) -> bool {
    bytes.iter().take(8_192).any(|byte| *byte == 0)
}

pub(super) fn write_read_error(path: &Path, error: ExecutionBackendError) -> ToolRuntimeError {
    let template = match error.kind() {
        ExecutionBackendErrorKind::ResourceLimit => PLAKOUS_TOOL_WRITE_TOO_LARGE,
        ExecutionBackendErrorKind::IsADirectory => PLAKOUS_TOOL_WRITE_DIRECTORY,
        ExecutionBackendErrorKind::NotADirectory => PLAKOUS_TOOL_WRITE_PARENT_NOT_DIRECTORY,
        _ => return backend_runtime_error(error).with_proven_no_effect(true),
    };
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::WorkspacePolicy,
        template.replace("{path}", &quoted_path(path)),
    )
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
