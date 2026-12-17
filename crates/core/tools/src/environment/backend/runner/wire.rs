//! The JSON schema of runner requests, results and errors. Every request is
//! decoded through the same validating constructors a local caller uses; a
//! result keeps the bounds its type carries.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;

use super::super::changes::{ChangesAnswer, ChangesRefusal, ChangesRequest};
pub(super) use super::super::hex::malformed;
pub(super) use super::super::hex::{hex, unhex};
use super::super::{
    ExecutionBackendError, ExecutionBackendErrorKind, ExecutionWorkspace, LiteralProcessIntent,
    LiteralProcessRequest, LiteralProcessResult, RepositoryMatchCase, RepositoryQuery,
    RepositoryQueryLimits, WorkspaceContentIdentity, WorkspaceExpectedFileState, WorkspaceMutation,
    WorkspaceMutationTransaction, WorkspaceReadCursor, WorkspaceReadSlice,
    WorkspaceReadSliceRequest, WorkspaceReplacement, invalid_request,
};
use crate::ExecutionEnvironment;

#[cfg(all(test, unix))]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod changes_tests;

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod pinned_tests;

pub(super) fn decode_changes_request(
    value: Value,
) -> Result<ChangesRequest, ExecutionBackendError> {
    from_value(value)
}

pub(super) fn encode_changes_answer(
    answer: &ChangesAnswer,
) -> Result<Value, ExecutionBackendError> {
    answer.validate().map_err(|_| malformed())?;
    if matches!(
        answer,
        ChangesAnswer::Refused(ChangesRefusal::VcsUnsupportedVersion { .. })
    ) {
        // The paired Changes reply is pinned; only the local caller gets version evidence.
        return to_value(&ChangesAnswer::Refused(ChangesRefusal::VcsUnavailable));
    }
    to_value(answer)
}

pub(super) fn decode_changes_answer(value: Value) -> Result<ChangesAnswer, ExecutionBackendError> {
    let answer: ChangesAnswer = from_value(value)?;
    answer.validate().map_err(|_| malformed())?;
    Ok(answer)
}

pub(super) fn to_value(value: &impl Serialize) -> Result<Value, ExecutionBackendError> {
    // Encoding a payload fails only on a path that is not UTF-8.
    serde_json::to_value(value).map_err(|_| invalid_request("runner wire path is not UTF-8"))
}

pub(super) fn from_value<T: DeserializeOwned>(value: Value) -> Result<T, ExecutionBackendError> {
    serde_json::from_value(value).map_err(|_| malformed())
}

pub(super) fn path_text(path: &Path) -> Result<String, ExecutionBackendError> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| invalid_request("runner wire path is not UTF-8"))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    root: String,
    cwd: String,
    request: Value,
}

/// Wraps a request with the workspace it is for.
pub(super) fn envelope(
    workspace: &ExecutionWorkspace,
    request: Value,
) -> Result<Value, ExecutionBackendError> {
    to_value(&Envelope {
        root: path_text(workspace.root())?,
        cwd: path_text(workspace.cwd())?,
        request,
    })
}

/// The workspace root and cwd `payload` names, when it is an envelope.
pub(super) fn envelope_workspace(payload: &Value) -> Option<(PathBuf, PathBuf)> {
    let root = payload.get("root")?.as_str()?;
    let cwd = payload.get("cwd")?.as_str()?;
    Some((PathBuf::from(root), PathBuf::from(cwd)))
}

/// The request inside `payload`, which must name `environment`'s own
/// workspace.
pub(super) fn open_envelope(
    environment: &ExecutionEnvironment,
    payload: Value,
) -> Result<Value, ExecutionBackendError> {
    let envelope: Envelope = from_value(payload)?;
    check_workspace(
        environment,
        Path::new(&envelope.root),
        Path::new(&envelope.cwd),
    )?;
    Ok(envelope.request)
}

pub(super) fn check_workspace(
    environment: &ExecutionEnvironment,
    root: &Path,
    cwd: &Path,
) -> Result<(), ExecutionBackendError> {
    let mismatch = match (root == environment.root(), cwd == environment.cwd()) {
        (true, true) => return Ok(()),
        (false, true) => "workspace root",
        (true, false) => "workspace working directory",
        (false, false) => "workspace root and working directory",
    };
    Err(ExecutionBackendError::new(
        ExecutionBackendErrorKind::WorkspacePolicy,
        format!(
            "workspace identity mismatch: expected the runner's canonical {mismatch}, but the request presented a different {mismatch}; check the session's runner placement and workspace"
        ),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadRequestWire {
    path: String,
    expected: Option<WorkspaceContentIdentity>,
    offset: u64,
    max_bytes: u64,
}

pub(super) fn decode_read_request(
    value: Value,
) -> Result<WorkspaceReadSliceRequest, ExecutionBackendError> {
    let wire: ReadRequestWire = from_value(value)?;
    match wire.expected {
        None if wire.offset == 0 => WorkspaceReadSliceRequest::start(wire.path, wire.max_bytes),
        None => Err(malformed()),
        Some(content) => WorkspaceReadSliceRequest::resume(
            WorkspaceReadCursor::new(wire.path, content, wire.offset)?,
            wire.max_bytes,
        ),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorWire {
    path: String,
    content: WorkspaceContentIdentity,
    offset: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSliceWire {
    content: WorkspaceContentIdentity,
    offset: u64,
    bytes: String,
    next: Option<CursorWire>,
}

pub(super) fn decode_read_slice(value: Value) -> Result<WorkspaceReadSlice, ExecutionBackendError> {
    let wire: ReadSliceWire = from_value(value)?;
    let bytes = unhex(&wire.bytes)?;
    let end = wire
        .offset
        .checked_add(u64::try_from(bytes.len()).map_err(|_| malformed())?)
        .ok_or_else(malformed)?;
    if end > wire.content.byte_len() {
        return Err(malformed());
    }
    Ok(WorkspaceReadSlice {
        content: wire.content,
        offset: wire.offset,
        bytes: bytes.into(),
        next: wire
            .next
            .map(|cursor| WorkspaceReadCursor::new(cursor.path, cursor.content, cursor.offset))
            .transpose()?,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QueryWire {
    root: String,
    literal: String,
    match_case: RepositoryMatchCase,
    limits: RepositoryQueryLimits,
    path_glob: Option<String>,
    list_only: bool,
    list_depth: Option<usize>,
    regex: Option<String>,
}

/// Rebuilds the query through the constructor its fields name, and refuses
/// a combination no constructor produces.
pub(super) fn decode_query(value: &Value) -> Result<RepositoryQuery, ExecutionBackendError> {
    let wire = QueryWire::deserialize(value).map_err(|_| malformed())?;
    let (root, case, limits) = (wire.root, wire.match_case, wire.limits);
    let query = match (wire.regex, wire.list_only, wire.list_depth) {
        (Some(pattern), false, None) => RepositoryQuery::regex(root, pattern, case, limits)?,
        (None, true, Some(depth)) => {
            RepositoryQuery::list(root, wire.path_glob.clone(), depth, limits)?
        }
        (None, true, None) => {
            RepositoryQuery::glob(root, wire.path_glob.clone().ok_or_else(malformed)?, limits)?
        }
        (None, false, None) => RepositoryQuery::new(root, unhex(&wire.literal)?, case, limits)?,
        _ => return Err(malformed()),
    };
    let query = match (wire.path_glob, query.path_glob.is_some()) {
        (Some(glob), false) => query.with_path_glob(glob)?,
        _ => query,
    };
    if to_value(&query)? != *value {
        return Err(malformed());
    }
    Ok(query)
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum ExpectedWire {
    Missing,
    Any,
    Content { content: WorkspaceContentIdentity },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum ReplacementWire {
    Missing,
    Content { bytes: String },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct MutationWire {
    path: String,
    expected: ExpectedWire,
    replacement: ReplacementWire,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TransactionWire {
    mutations: Vec<MutationWire>,
}

pub(super) fn encode_transaction(
    transaction: &WorkspaceMutationTransaction,
) -> Result<Value, ExecutionBackendError> {
    let mutations = transaction
        .mutations()
        .iter()
        .map(|mutation| {
            Ok(MutationWire {
                path: path_text(mutation.path())?,
                expected: match mutation.expected() {
                    WorkspaceExpectedFileState::Missing => ExpectedWire::Missing,
                    WorkspaceExpectedFileState::Any => ExpectedWire::Any,
                    WorkspaceExpectedFileState::Content(content) => {
                        ExpectedWire::Content { content }
                    }
                },
                replacement: match mutation.replacement() {
                    WorkspaceReplacement::Missing => ReplacementWire::Missing,
                    WorkspaceReplacement::Content(bytes) => {
                        ReplacementWire::Content { bytes: hex(bytes) }
                    }
                },
            })
        })
        .collect::<Result<Vec<_>, ExecutionBackendError>>()?;
    to_value(&TransactionWire { mutations })
}

pub(super) fn decode_transaction(
    value: Value,
) -> Result<WorkspaceMutationTransaction, ExecutionBackendError> {
    let wire: TransactionWire = from_value(value)?;
    let mutations = wire
        .mutations
        .into_iter()
        .map(|mutation| {
            let expected = match mutation.expected {
                ExpectedWire::Missing => WorkspaceExpectedFileState::Missing,
                ExpectedWire::Any => WorkspaceExpectedFileState::Any,
                ExpectedWire::Content { content } => WorkspaceExpectedFileState::Content(content),
            };
            let replacement = match mutation.replacement {
                ReplacementWire::Missing => WorkspaceReplacement::Missing,
                ReplacementWire::Content { bytes } => WorkspaceReplacement::content(unhex(&bytes)?),
            };
            WorkspaceMutation::new(mutation.path, expected, replacement)
        })
        .collect::<Result<Vec<_>, ExecutionBackendError>>()?;
    WorkspaceMutationTransaction::new(mutations)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessRequestWire {
    program: String,
    arguments: Vec<String>,
    cwd: String,
    stdin: String,
    destructive: bool,
    network: bool,
}

pub(super) fn decode_process_request(
    value: Value,
) -> Result<LiteralProcessRequest, ExecutionBackendError> {
    let wire: ProcessRequestWire = from_value(value)?;
    LiteralProcessRequest::new(
        wire.program,
        wire.arguments,
        wire.cwd,
        unhex(&wire.stdin)?,
        LiteralProcessIntent::new(wire.destructive, wire.network),
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProcessResultWire {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
}

pub(super) fn decode_process_result(
    value: Value,
) -> Result<LiteralProcessResult, ExecutionBackendError> {
    let wire: ProcessResultWire = from_value(value)?;
    LiteralProcessResult::new(wire.exit_code, unhex(&wire.stdout)?, unhex(&wire.stderr)?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ErrorWire {
    kind: String,
    message: String,
    proven_no_effect: bool,
    conflict_path: Option<String>,
}

pub(super) fn encode_error(error: &ExecutionBackendError) -> Value {
    serde_json::json!({
        "kind": error.kind(),
        "message": error.message().as_str(),
        "proven_no_effect": error.proven_no_effect(),
        "conflict_path": error.workspace_conflict_path().and_then(Path::to_str),
    })
}

/// A runner's error as this process's error. One that does not decode is of
/// unknown outcome.
pub(super) fn decode_error(value: Value) -> ExecutionBackendError {
    let Ok(wire) = serde_json::from_value::<ErrorWire>(value) else {
        return ExecutionBackendError::new(
            ExecutionBackendErrorKind::RecoveryRequired,
            "the runner's error could not be read; its outcome is unknown",
        );
    };
    let Ok(kind) = serde_json::from_value(Value::String(wire.kind)) else {
        return ExecutionBackendError::new(
            ExecutionBackendErrorKind::RecoveryRequired,
            "the runner's error kind is unknown; its outcome is unknown",
        );
    };
    let mut error =
        ExecutionBackendError::new(kind, wire.message).with_proven_no_effect(wire.proven_no_effect);
    if let Some(path) = wire.conflict_path {
        error = error.at_workspace_path(Path::new(&path));
    }
    error
}
