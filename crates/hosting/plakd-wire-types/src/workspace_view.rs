//! Session-scoped workspace and process reads: the JSON bodies of the hosted
//! Home's `POST /api/sessions/<session>/<route>` routes (chapter 02 section
//! 4.5). A request names its session in the path and may name a child agent
//! as `node`; the host resolves the runner, the workspace and every path.
//! Reads are stateless: a later page echoes the first page's
//! [`FileRevision`] as `expected`, and a diff echoes the status answer's
//! repository, observation and entry.

use serde::{Deserialize, Serialize};

use crate::views::ProcessView;

/// Longest relative path a read names or passes on, in bytes.
pub const PATH_BYTES: usize = 4096;
/// Longest child agent id a read names, in bytes.
pub const NODE_BYTES: usize = 128;
/// Most bytes one file page asks for.
pub const PAGE_BYTES: u64 = 256 * 1024;
/// Longest search literal, in bytes.
pub const LITERAL_BYTES: usize = 1024;
/// Most entries one directory listing passes on; it lists one level.
pub const LIST_ENTRIES: usize = 1_000;
/// Most matches one search passes on.
pub const SEARCH_MATCHES: usize = 200;
/// Most bytes one listing, search, status or diff answer carries.
pub const RESULT_BYTES: usize = 256 * 1024;
/// How long the runner may take to answer a file read (connect + exchange).
pub const FILE_WINDOW_MS: u64 = 10_000;
/// How long the runner may take to answer a changes read or the line table.
pub const CHANGES_WINDOW_MS: u64 = 15_000;

/// One session route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionRoute {
    /// `files/list`.
    FilesList,
    /// `files/read`.
    FilesRead,
    /// `files/search`.
    FilesSearch,
    /// `changes/status`.
    ChangesStatus,
    /// `changes/diff`.
    ChangesDiff,
    /// `processes`.
    Processes,
}

impl SessionRoute {
    /// The route named by the path below `/api/sessions/<session>/`.
    #[must_use]
    pub fn parse(route: &str) -> Option<Self> {
        Some(match route {
            "files/list" => Self::FilesList,
            "files/read" => Self::FilesRead,
            "files/search" => Self::FilesSearch,
            "changes/status" => Self::ChangesStatus,
            "changes/diff" => Self::ChangesDiff,
            "processes" => Self::Processes,
            _ => return None,
        })
    }
}

/// A body that names only the node: `changes/status` and `processes`.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NodeRequest {
    /// A child agent id; the root's workspace without it.
    #[serde(default)]
    pub node: Option<String>,
}

/// `files/list`: one level below `path`, which is `.` for the root.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesListRequest {
    /// A child agent id.
    #[serde(default)]
    pub node: Option<String>,
    /// The directory, relative to the workspace root.
    pub path: String,
}

/// `files/read`: one page of one file.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesReadRequest {
    /// A child agent id.
    #[serde(default)]
    pub node: Option<String>,
    /// The file, relative to the workspace root.
    pub path: String,
    /// The first page's revision, required after the first page.
    #[serde(default)]
    pub expected: Option<FileRevision>,
    /// Where the page starts: zero, or the previous page's `next`.
    pub offset: u64,
    /// Most bytes the page carries, at most [`PAGE_BYTES`].
    pub max_bytes: u64,
}

/// `files/search`: a literal below `path`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesSearchRequest {
    /// A child agent id.
    #[serde(default)]
    pub node: Option<String>,
    /// The directory searched, relative to the workspace root.
    pub path: String,
    /// The literal bytes searched for.
    pub literal: String,
    /// Whether case matters; it does unless this is `false`.
    #[serde(default)]
    pub match_case: Option<bool>,
}

/// `changes/diff`: one entry of a status answer, echoed unchanged.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesDiffRequest {
    /// A child agent id.
    #[serde(default)]
    pub node: Option<String>,
    /// The status answer's repository.
    pub repository: ChangesRepository,
    /// The status answer's observation.
    pub observation: ChangesObservation,
    /// One of the status answer's entries.
    pub entry: ChangesEntry,
}

/// A file content revision: its length and digest. The digest is opaque.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileRevision {
    /// The file's length in bytes.
    pub byte_len: u64,
    /// The content digest.
    pub digest: String,
}

/// What a listed entry is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    /// A regular file.
    File,
    /// A directory.
    Directory,
}

/// One listed entry.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileEntry {
    /// The entry, relative to the workspace root.
    pub path: String,
    /// What it is.
    pub kind: FileKind,
    /// A file's size in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
}

/// The bound a listing or search stopped at.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileStopReason {
    /// The tree entry bound.
    TreeEntries,
    /// The file bound.
    Files,
    /// The match bound.
    Matches,
    /// The scanned byte bound.
    ScannedBytes,
    /// The answer byte bound.
    ResultBytes,
}

/// What a listing or search left out.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileQuerySummary {
    /// Entries skipped as unreadable.
    pub skipped_entries: u64,
    /// Binary files skipped.
    pub skipped_binary: u64,
    /// Files over the size bound skipped.
    pub skipped_oversize: u64,
    /// Files that changed while read, skipped.
    pub skipped_changed: u64,
    /// Whether the answer is incomplete.
    pub truncated: bool,
    /// The bound reached, if any.
    pub stop_reason: Option<FileStopReason>,
}

/// The `files/list` answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesListResponse {
    /// The listed entries.
    pub entries: Vec<FileEntry>,
    /// What was left out.
    pub summary: FileQuerySummary,
}

/// The `files/read` answer: one page.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesReadResponse {
    /// The content revision every page of this file carries.
    pub revision: FileRevision,
    /// The file's size, `revision.byte_len`.
    pub size: u64,
    /// The page's offset, as asked.
    pub offset: u64,
    /// The page's bytes, base64.
    pub bytes_b64: String,
    /// The next page's offset, or `null` at the end.
    pub next: Option<u64>,
}

/// One search match.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FileMatch {
    /// The file, relative to the workspace root.
    pub path: String,
    /// One-based line.
    pub line: u64,
    /// One-based column.
    pub column: u64,
    /// The matching line's bytes, base64.
    pub bytes_b64: String,
    /// Whether the line was cut.
    pub truncated: bool,
}

/// The `files/search` answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FilesSearchResponse {
    /// The matches, in the runner's order.
    pub matches: Vec<FileMatch>,
    /// What was left out.
    pub summary: FileQuerySummary,
}

/// The repository a status answer observed, as the runner names it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesRepository {
    /// The session's workspace root.
    pub workspace: String,
    /// The repository's top level.
    pub toplevel: String,
    /// Its git directory.
    pub git_dir: String,
    /// Its common git directory.
    pub common_dir: String,
    /// The repository identity digest.
    pub identity: String,
    /// Whether the view is git's own.
    pub git_view: bool,
}

/// The repository state a status answer observed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesObservation {
    /// The `HEAD` object, absent before the first commit.
    pub head: Option<String>,
    /// The index digest.
    pub index: String,
}

/// An entry's worktree content.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
pub enum ChangesContent {
    /// Not in the worktree.
    Missing,
    /// A regular file.
    File {
        /// Its size in bytes.
        size: u64,
        /// Its digest.
        digest: String,
    },
    /// Over the diff input bound.
    TooLarge {
        /// Its size in bytes.
        size: u64,
    },
    /// Not a regular file.
    Unsupported,
}

/// One changed path.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesEntry {
    /// The path, relative to the repository top level.
    pub path: String,
    /// Git's two-byte porcelain index and worktree state, `??` untracked.
    pub state: String,
    /// The `HEAD` object.
    pub head_object: Option<String>,
    /// The index object.
    pub index_object: Option<String>,
    /// The worktree content.
    pub content: ChangesContent,
}

/// The `changes/status` answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesStatusResponse {
    /// The repository, echoed by a diff.
    pub repository: ChangesRepository,
    /// The observation, echoed by a diff.
    pub observation: ChangesObservation,
    /// The label shown above the entries.
    pub base: String,
    /// Whether the view is git's own.
    pub git_view: bool,
    /// The changed paths, each echoed by its diff.
    pub entries: Vec<ChangesEntry>,
    /// Whether entries were left out to fit [`RESULT_BYTES`].
    pub truncated: bool,
}

/// The `changes/diff` answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ChangesDiffResponse {
    /// A unified diff, or a binary numstat line, base64.
    pub bytes_b64: String,
    /// Whether the entry is binary.
    pub binary: bool,
}

/// The `processes` answer.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessesResponse {
    /// The session's or the node's processes, in line order.
    pub processes: Vec<ProcessView>,
}

/// Why a read did not answer, as `{"error": "<code>"}`.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceReadError {
    /// A body outside its shape or bounds.
    InvalidRequest,
    /// A path that is absolute, escapes the workspace or is too long.
    InvalidPath,
    /// A path inside `.git` or `.jj`, or a repository the runner refuses.
    ProtectedPath,
    /// An `expected` revision or `offset` that names no page.
    InvalidCursor,
    /// The session is not on this home.
    UnknownSession,
    /// The node is not in the session.
    UnknownNode,
    /// The session names no runner workspace.
    NoWorkspace,
    /// No such path.
    NotFound,
    /// Not a regular file.
    NotRegularFile,
    /// The runner may not read it.
    PermissionDenied,
    /// Too large to read.
    FileTooLarge,
    /// The file changed since the revision the read expected.
    ContentChanged,
    /// The repository moved on since the status the diff echoes.
    Conflict,
    /// The workspace is not a git repository.
    NotARepository,
    /// Git is unavailable to the runner.
    VcsUnavailable,
    /// The repository type is not supported.
    VcsUnsupported,
    /// The answer would exceed its bound.
    TooLarge,
    /// The runner did not answer within the read's window.
    Deadline,
    /// The runner failed to read.
    Io,
    /// The runner does not serve the read.
    Unsupported,
    /// The session's runner is unreachable or is not the paired one.
    RunnerUnavailable,
}

impl WorkspaceReadError {
    /// The HTTP status of the refusal. None is `403`, which a client reads
    /// as an expired sign-in.
    #[must_use]
    pub const fn status(self) -> u16 {
        match self {
            Self::InvalidRequest | Self::InvalidPath | Self::InvalidCursor => 400,
            Self::UnknownSession | Self::UnknownNode | Self::NotFound => 404,
            Self::ContentChanged | Self::Conflict => 409,
            Self::ProtectedPath
            | Self::NoWorkspace
            | Self::NotRegularFile
            | Self::PermissionDenied
            | Self::FileTooLarge
            | Self::NotARepository
            | Self::VcsUnavailable
            | Self::VcsUnsupported
            | Self::TooLarge => 422,
            Self::Unsupported => 501,
            Self::Io => 502,
            Self::RunnerUnavailable => 503,
            Self::Deadline => 504,
        }
    }
}

/// A refusal body.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRefusal {
    /// Why.
    pub error: WorkspaceReadError,
}
