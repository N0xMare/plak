//! `edit` and `write`: one exact-text replacement, and one whole-file write,
//! each published as one workspace transaction.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous_model::{ToolDefinition, ToolEffect};
use plakous_tools::{
    EDIT_CAPABILITY_NAME, ExecutionBackendErrorKind, MAX_STANDARD_TEXT_BYTES, StandardOutput,
    ToolContext, ToolExecutor, ToolFuture, ToolInvocation, ToolOutcome, ToolRuntimeError,
    ToolRuntimeErrorKind, WRITE_CAPABILITY_NAME, WorkspaceExpectedFileState, WorkspaceMutation,
    WorkspaceMutationTransaction, WorkspaceReadSliceRequest, WorkspaceReplacement,
    backend_runtime_error, decode_arguments, object_schema, operation_context, standard_definition,
    workspace_concurrency,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::packs::files::mutation::{
    overwrite_expected, preflight_result, result_text, write_read_error,
};
use crate::packs::files::text::{
    PLAKOUS_TOOL_EDIT_AMBIGUOUS, PLAKOUS_TOOL_EDIT_DESCRIPTION, PLAKOUS_TOOL_EDIT_EMPTY,
    PLAKOUS_TOOL_EDIT_NOT_FOUND, PLAKOUS_TOOL_EDIT_NOT_UTF8, PLAKOUS_TOOL_EDIT_RESULT_TOO_LARGE,
    PLAKOUS_TOOL_EDIT_TARGET_TOO_LARGE, PLAKOUS_TOOL_WORKSPACE_CONFLICT,
    PLAKOUS_TOOL_WRITE_DESCRIPTION,
};
use crate::packs::files::{file_dispatch_concurrency, relative_workspace_path};

fn path_property(verb: &str) -> Value {
    json!({
        "type": "string",
        "description": format!("File to {verb}, relative to the workspace root or absolute under it")
    })
}

#[derive(Clone)]
pub(super) struct EditTool;

impl EditTool {
    pub(super) fn new() -> Result<(ToolDefinition, Self), ToolRuntimeError> {
        Ok((
            standard_definition(
                EDIT_CAPABILITY_NAME,
                PLAKOUS_TOOL_EDIT_DESCRIPTION,
                object_schema(
                    json!({
                        "path": path_property("edit"),
                        "old_text": {
                            "type": "string",
                            "description": "Exact text to replace, including whitespace"
                        },
                        "new_text": {"type": "string", "description": "Replacement text"},
                        "replace_all": {
                            "type": "boolean",
                            "description": "Replace every occurrence of old_text"
                        }
                    }),
                    &["path", "old_text", "new_text"],
                ),
                StandardOutput::Text,
                workspace_concurrency(&["workspace.filesystem"])?,
                ToolEffect::Mutating,
            )?,
            Self,
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditArgs {
    path: PathBuf,
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Clone)]
pub(super) struct WriteTool;

impl WriteTool {
    pub(super) fn new() -> Result<(ToolDefinition, Self), ToolRuntimeError> {
        Ok((
            standard_definition(
                WRITE_CAPABILITY_NAME,
                PLAKOUS_TOOL_WRITE_DESCRIPTION,
                object_schema(
                    json!({
                        "path": path_property("write"),
                        "content": {"type": "string", "description": "The whole new file content"}
                    }),
                    &["path", "content"],
                ),
                StandardOutput::Text,
                workspace_concurrency(&["workspace.filesystem"])?,
                ToolEffect::Mutating,
            )?,
            Self,
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: PathBuf,
    content: String,
}

/// The one path a call names, for per-file dispatch permits.
fn named_path(invocation: &ToolInvocation) -> Option<Vec<PathBuf>> {
    invocation
        .arguments()
        .value()
        .get("path")
        .and_then(Value::as_str)
        .map(|path| vec![PathBuf::from(path)])
}

/// A refusal the model can act on becomes a failed result; anything else
/// stays an error.
fn refusal(error: ToolRuntimeError) -> Result<ToolOutcome, ToolRuntimeError> {
    if matches!(
        error.kind(),
        ToolRuntimeErrorKind::InvalidArguments | ToolRuntimeErrorKind::WorkspacePolicy
    ) {
        ToolOutcome::failure_text(error.message().as_str())
    } else {
        Err(error)
    }
}

impl ToolExecutor for EditTool {
    fn dispatch_concurrency(
        &self,
        invocation: &ToolInvocation,
        environment: &plakous_tools::ExecutionEnvironment,
    ) -> Option<plakous_model::ToolConcurrency> {
        file_dispatch_concurrency(environment, named_path(invocation))
    }

    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            context.check_cancelled()?;
            let args: EditArgs = decode_arguments(&invocation)?;
            match edit_mutation(&context, &args).await {
                Ok(mutation) => commit(&context, mutation).await,
                Err(error) => refusal(error),
            }
        })
    }
}

impl ToolExecutor for WriteTool {
    fn dispatch_concurrency(
        &self,
        invocation: &ToolInvocation,
        environment: &plakous_tools::ExecutionEnvironment,
    ) -> Option<plakous_model::ToolConcurrency> {
        file_dispatch_concurrency(environment, named_path(invocation))
    }

    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            context.check_cancelled()?;
            let args: WriteArgs = decode_arguments(&invocation)?;
            let mutation = async {
                let path = relative_workspace_path(&context, &args.path)?;
                let expected = overwrite_expected(&context, &path).await?;
                mutation(path, expected, args.content.into_bytes())
            };
            match mutation.await {
                Ok(mutation) => commit(&context, mutation).await,
                Err(error) => refusal(error),
            }
        })
    }
}

fn invalid(message: &str) -> ToolRuntimeError {
    ToolRuntimeError::new(ToolRuntimeErrorKind::InvalidArguments, message)
}

fn mutation(
    path: PathBuf,
    expected: WorkspaceExpectedFileState,
    content: Vec<u8>,
) -> Result<WorkspaceMutation, ToolRuntimeError> {
    WorkspaceMutation::new(path, expected, WorkspaceReplacement::content(content))
        .map_err(|error| invalid(error.message().as_str()))
}

/// The file with `old_text` replaced once, or everywhere with `replace_all`,
/// guarded on the content it was read at.
async fn edit_mutation(
    context: &ToolContext,
    args: &EditArgs,
) -> Result<WorkspaceMutation, ToolRuntimeError> {
    if args.old_text.is_empty() {
        return Err(invalid(PLAKOUS_TOOL_EDIT_EMPTY));
    }
    let path = relative_workspace_path(context, &args.path)?;
    let read = read_whole(context, &path).await?;
    let original =
        std::str::from_utf8(read.bytes()).map_err(|_| invalid(PLAKOUS_TOOL_EDIT_NOT_UTF8))?;
    let next = replaced(original, &args.old_text, &args.new_text, args.replace_all)?;
    mutation(
        path,
        WorkspaceExpectedFileState::Content(read.content()),
        next.into_bytes(),
    )
}

/// `original` with `old` replaced once, or everywhere with `all`. The
/// result's length is checked against the bound one change reads whole
/// before it is built, so a short file cannot expand without bound.
fn replaced(original: &str, old: &str, new: &str, all: bool) -> Result<String, ToolRuntimeError> {
    let first = original
        .find(old)
        .ok_or_else(|| invalid(PLAKOUS_TOOL_EDIT_NOT_FOUND))?;
    let count = if all {
        original.matches(old).count()
    } else if original.rfind(old) == Some(first) {
        1
    } else {
        return Err(invalid(PLAKOUS_TOOL_EDIT_AMBIGUOUS));
    };
    let length = count
        .checked_mul(new.len())
        .and_then(|added| (original.len() - count * old.len()).checked_add(added));
    let fits = length
        .and_then(|length| u64::try_from(length).ok())
        .is_some_and(|length| length <= MAX_STANDARD_TEXT_BYTES);
    if !fits {
        return Err(invalid(PLAKOUS_TOOL_EDIT_RESULT_TOO_LARGE));
    }
    Ok(original.replace(old, new))
}

async fn read_whole(
    context: &ToolContext,
    path: &Path,
) -> Result<plakous_tools::WorkspaceReadSlice, ToolRuntimeError> {
    let read = context
        .environment()
        .read_workspace(
            WorkspaceReadSliceRequest::start(path, MAX_STANDARD_TEXT_BYTES)
                .map_err(backend_runtime_error)?,
            operation_context(context),
        )
        .await;
    match read {
        Ok(read) if read.next().is_none() => Ok(read),
        Ok(_) => Err(invalid(PLAKOUS_TOOL_EDIT_TARGET_TOO_LARGE)),
        Err(error) if error.kind() == ExecutionBackendErrorKind::Cancelled => {
            Err(backend_runtime_error(error))
        }
        Err(error) => Err(write_read_error(path, error)),
    }
}

/// Publishes one change and reports the changed path.
async fn commit(
    context: &ToolContext,
    mutation: WorkspaceMutation,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let transaction = match WorkspaceMutationTransaction::new(vec![mutation]) {
        Ok(transaction) => transaction,
        Err(error) => return ToolOutcome::failure_text(error.message().as_str()),
    };
    if let Err(error) = preflight_result(&transaction) {
        return ToolOutcome::failure_text(error.message().as_str());
    }
    match context
        .environment()
        .mutate_workspace(transaction, operation_context(context))
        .await
    {
        Ok(result) => ToolOutcome::success_text(result_text(&result)),
        Err(error) if error.kind() == ExecutionBackendErrorKind::Conflict => {
            ToolOutcome::failure_text(PLAKOUS_TOOL_WORKSPACE_CONFLICT)
        }
        Err(error)
            if matches!(
                error.kind(),
                ExecutionBackendErrorKind::RecoveryRequired
                    | ExecutionBackendErrorKind::Cancelled
                    | ExecutionBackendErrorKind::CleanupUnresolved
                    | ExecutionBackendErrorKind::TimedOut
            ) =>
        {
            Err(backend_runtime_error(error))
        }
        Err(error) => ToolOutcome::failure_text(error.message().as_str()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    /// A `replace_all` whose result would pass the bound is refused before
    /// it is built; one that lands exactly on the bound is not.
    #[test]
    fn an_edit_past_the_byte_bound_is_refused_before_it_is_built() {
        let bound = usize::try_from(MAX_STANDARD_TEXT_BYTES).unwrap();
        // 1,024 one-byte matches, each grown to fill the bound exactly.
        let original = "x".repeat(1024);
        let fill = "y".repeat(bound / 1024);
        assert_eq!(replaced(&original, "x", &fill, true).unwrap().len(), bound);
        let over = format!("{fill}y");
        let refused = replaced(&original, "x", &over, true).unwrap_err();
        assert_eq!(
            refused.message().as_str(),
            PLAKOUS_TOOL_EDIT_RESULT_TOO_LARGE
        );
        // A shrinking edit and a single replacement keep their results.
        assert_eq!(replaced("aXbXc", "X", "", true).unwrap(), "abc");
        assert_eq!(replaced("aXb", "X", "YY", false).unwrap(), "aYYb");
        assert_eq!(replaced("aaa", "aa", "b", true).unwrap(), "ba");
        assert_eq!(
            replaced("aaa", "aa", "b", false)
                .unwrap_err()
                .message()
                .as_str(),
            PLAKOUS_TOOL_EDIT_AMBIGUOUS
        );
        assert_eq!(
            replaced("aXbX", "X", "Y", false)
                .unwrap_err()
                .message()
                .as_str(),
            PLAKOUS_TOOL_EDIT_AMBIGUOUS
        );
    }
}
