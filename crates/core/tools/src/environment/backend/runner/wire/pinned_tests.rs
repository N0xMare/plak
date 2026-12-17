//! The environment payloads of runner protocol 10, pinned beside the session
//! and probe payloads: a home-local runner binds any build of its protocol
//! version (spec 01 §8.4), so a payload that changes without a
//! `PROTOCOL_VERSION` bump would meet a peer that reads it differently. Every
//! read, query, mutation, process and error shape this module encodes is
//! sampled once, and each pinned line must decode and encode back to itself.
//! A pinned file never changes.

use std::path::Path;
use std::sync::Arc;

use plakous_runner::protocol::PROTOCOL_VERSION;
use serde_json::Value;

use super::super::super::{
    ExecutionBackendError, ExecutionBackendErrorKind, LiteralProcessIntent, LiteralProcessRequest,
    LiteralProcessResult, RepositoryMatchCase, RepositoryQuery, RepositoryQueryLimits,
    RepositoryQueryMatch, RepositoryQueryResult, RepositoryQueryStopReason,
    WorkspaceContentIdentity, WorkspaceExpectedFileState, WorkspaceMutation,
    WorkspaceMutationDisposition, WorkspaceMutationResultItem, WorkspaceMutationTransaction,
    WorkspaceMutationTransactionResult, WorkspaceReadCursor, WorkspaceReadSlice,
    WorkspaceReadSliceRequest, WorkspaceReplacement,
};
use super::*;

fn content() -> WorkspaceContentIdentity {
    WorkspaceContentIdentity::from_bytes(b"alpha\nbeta\n").unwrap()
}

fn limits() -> RepositoryQueryLimits {
    RepositoryQueryLimits::new(10, 20, 30, 40, 50, 60, 70).unwrap()
}

fn reads() -> Vec<Value> {
    let cursor = WorkspaceReadCursor::new("dir/a.txt", content(), 6).unwrap();
    vec![
        to_value(&WorkspaceReadSliceRequest::start("dir/a.txt", 6).unwrap()).unwrap(),
        to_value(&WorkspaceReadSliceRequest::resume(cursor.clone(), 5).unwrap()).unwrap(),
        to_value(&WorkspaceReadSlice {
            content: content(),
            offset: 0,
            bytes: Arc::from(&b"alpha\n"[..]),
            next: Some(cursor),
        })
        .unwrap(),
        to_value(&WorkspaceReadSlice {
            content: content(),
            offset: 6,
            bytes: Arc::from(&b"beta\n"[..]),
            next: None,
        })
        .unwrap(),
    ]
}

fn queries() -> Vec<Value> {
    let sensitive = RepositoryMatchCase::Sensitive;
    let insensitive = RepositoryMatchCase::AsciiInsensitive;
    [
        RepositoryQuery::new("src", "needle", insensitive, limits()).unwrap(),
        RepositoryQuery::new(".", "needle", sensitive, limits())
            .unwrap()
            .with_path_glob("*.rs")
            .unwrap(),
        RepositoryQuery::regex("src", "ne+dle", sensitive, limits()).unwrap(),
        RepositoryQuery::glob(".", "**/*.md", limits()).unwrap(),
        RepositoryQuery::list("docs", Some("*.md".into()), 2, limits()).unwrap(),
        RepositoryQuery::list(".", None, 1, limits()).unwrap(),
    ]
    .iter()
    .map(|query| to_value(query).unwrap())
    .collect()
}

fn query_results() -> Vec<Value> {
    let item =
        |is_directory, entry_size, path: &str, bytes: &[u8], truncated| RepositoryQueryMatch {
            is_directory,
            entry_size,
            path: path.into(),
            line: 2,
            column: 3,
            bytes: Arc::from(bytes),
            truncated,
            content: content(),
        };
    let result = |matches: Vec<RepositoryQueryMatch>, stop_reason| RepositoryQueryResult {
        matches: matches.into(),
        files_considered: 1,
        files_scanned: 2,
        bytes_scanned: 3,
        skipped_binary: 4,
        skipped_oversize: 5,
        skipped_changed: 6,
        entries_skipped: 7,
        lossy_lines: 8,
        stop_reason,
    };
    let mut results = vec![result(
        vec![
            item(false, 0, "src/a.rs", b"beta", true),
            item(true, 11, "src", b"", false),
        ],
        None,
    )];
    for reason in [
        RepositoryQueryStopReason::TreeEntries,
        RepositoryQueryStopReason::Files,
        RepositoryQueryStopReason::Matches,
        RepositoryQueryStopReason::ScannedBytes,
        RepositoryQueryStopReason::ResultBytes,
    ] {
        results.push(result(Vec::new(), Some(reason)));
    }
    results
        .iter()
        .map(|result| to_value(result).unwrap())
        .collect()
}

fn mutations() -> Vec<Value> {
    let transaction = WorkspaceMutationTransaction::new([
        WorkspaceMutation::new(
            "a.txt",
            WorkspaceExpectedFileState::Missing,
            WorkspaceReplacement::content(b"new".to_vec()),
        )
        .unwrap(),
        WorkspaceMutation::new(
            "b.txt",
            WorkspaceExpectedFileState::Any,
            WorkspaceReplacement::content(Vec::new()),
        )
        .unwrap(),
        WorkspaceMutation::new(
            "c.txt",
            WorkspaceExpectedFileState::Content(content()),
            WorkspaceReplacement::Missing,
        )
        .unwrap(),
    ])
    .unwrap();
    let items = [
        WorkspaceMutationDisposition::Created,
        WorkspaceMutationDisposition::Updated,
        WorkspaceMutationDisposition::Deleted,
        WorkspaceMutationDisposition::Unchanged,
    ]
    .into_iter()
    .enumerate()
    .map(|(index, disposition)| WorkspaceMutationResultItem {
        path: format!("{index}.txt").into(),
        disposition,
    })
    .collect();
    vec![
        encode_transaction(&transaction).unwrap(),
        to_value(&WorkspaceMutationTransactionResult { items }).unwrap(),
    ]
}

fn processes() -> Vec<Value> {
    vec![
        to_value(
            &LiteralProcessRequest::new(
                "git",
                vec!["status".to_owned(), "--short".to_owned()],
                "sub",
                b"in".to_vec(),
                LiteralProcessIntent::new(true, false),
            )
            .unwrap(),
        )
        .unwrap(),
        to_value(&LiteralProcessResult::new(Some(1), b"out".to_vec(), b"err".to_vec()).unwrap())
            .unwrap(),
        to_value(&LiteralProcessResult::new(None, Vec::new(), Vec::new()).unwrap()).unwrap(),
    ]
}

fn errors() -> Vec<Value> {
    use ExecutionBackendErrorKind::*;
    let mut errors: Vec<Value> = [
        IdentityMismatch,
        InvalidRequest,
        WorkspacePolicy,
        NotFound,
        IsADirectory,
        NotARegularFile,
        NotADirectory,
        OutsideWorkspace,
        SymlinkEscape,
        ResourceLimit,
        Conflict,
        RecoveryRequired,
        Denied,
        Cancelled,
        TimedOut,
        CleanupUnresolved,
        Unsupported,
        Io,
    ]
    .into_iter()
    .map(|kind| encode_error(&ExecutionBackendError::new(kind, "message")))
    .collect();
    errors.push(encode_error(
        &ExecutionBackendError::new(Conflict, "changed")
            .with_proven_no_effect(true)
            .at_workspace_path(Path::new("dir/a.txt")),
    ));
    errors
}

/// Decodes one pinned line by its position and encodes it back.
fn reencode(index: usize, value: Value) -> Value {
    match index {
        0 | 1 => to_value(&decode_read_request(value).unwrap()).unwrap(),
        2 | 3 => to_value(&decode_read_slice(value).unwrap()).unwrap(),
        4..=9 => to_value(&decode_query(&value).unwrap()).unwrap(),
        10..=15 => to_value(&from_value::<RepositoryQueryResult>(value).unwrap()).unwrap(),
        16 => encode_transaction(&decode_transaction(value).unwrap()).unwrap(),
        17 => to_value(&from_value::<WorkspaceMutationTransactionResult>(value).unwrap()).unwrap(),
        18 => to_value(&decode_process_request(value).unwrap()).unwrap(),
        19 | 20 => to_value(&decode_process_result(value).unwrap()).unwrap(),
        _ => encode_error(&decode_error(value)),
    }
}

#[test]
fn current_environment_payloads_are_pinned() {
    assert_eq!(PROTOCOL_VERSION, 10);
    let samples: Vec<Value> = [
        reads(),
        queries(),
        query_results(),
        mutations(),
        processes(),
    ]
    .into_iter()
    .flatten()
    .chain(errors())
    .collect();
    let encoded = samples
        .iter()
        .map(|value| value.to_string() + "\n")
        .collect::<String>();
    assert!(
        encoded == include_str!("pinned/v10.jsonl"),
        "protocol 10 environment payloads changed:\n{encoded}"
    );
    for (index, line) in include_str!("pinned/v10.jsonl").lines().enumerate() {
        let value: Value = serde_json::from_str(line).unwrap();
        assert_eq!(reencode(index, value.clone()), value, "line {index}");
    }
}
