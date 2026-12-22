//! Home's session-scoped workspace and process reads (chapter 02 section
//! 4.5). Each read binds a fresh connection to the session's runner as a
//! host instance of its own, sends one unkeyed `BuildRead` request or one
//! line-table question, and closes it. Every request is pinned to the
//! workspace the session record names: the browser names only paths
//! relative to it, and nothing is kept between reads.

use std::collections::BTreeMap;
use std::rc::Rc;

use base64::Engine as _;
use futures_util::future::{Either, select};
use plakd_wire_types::views::{ProcessStatus, ProcessView};
use plakd_wire_types::workspace_view::{
    CHANGES_WINDOW_MS, ChangesContent, ChangesDiffRequest, ChangesDiffResponse, ChangesEntry,
    ChangesObservation, ChangesRepository, ChangesStatusResponse, FILE_WINDOW_MS, FileEntry,
    FileKind, FileMatch, FileQuerySummary, FileRevision, FileStopReason, FilesListRequest,
    FilesListResponse, FilesReadRequest, FilesReadResponse, FilesSearchRequest,
    FilesSearchResponse, LIST_ENTRIES, LITERAL_BYTES, NODE_BYTES, NodeRequest, PAGE_BYTES,
    PATH_BYTES, ProcessesResponse, RESULT_BYTES, SEARCH_MATCHES, SessionRoute, WorkspaceReadError,
    WorkspaceRefusal,
};
use plakous::model::{Digest, DigestDomain, parse_hex_lower32};
use plakous::runner::protocol::{
    HostFrame, LineStatus, Operation, Refusal, Request, RequestClass, RunnerFrame, VersionTriple,
    capabilities, verbs,
};
use serde::de::{DeserializeOwned, IgnoredAny};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::channel::{RelayLegOpener, RunnerConfig};
use super::{Expected, Link, LinkError, RunnerHost, digest, hex};

type Failure = WorkspaceReadError;

/// Most changed paths one status read accepts from the runner.
const CHANGES_ENTRIES: usize = 2_000;
/// Largest worktree file a diff entry may name, in bytes.
const DIFF_INPUT_BYTES: u64 = 1024 * 1024;

/// What a read is pinned to, resolved by Home from the session record and
/// never from the browser.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Placement {
    /// The workspace root the runner registered for the session.
    pub root: String,
    /// The working directory inside it.
    pub cwd: String,
    /// For a process read, each runner line of the session or node and the
    /// agent it belongs to: `root` or a child id.
    #[serde(default)]
    pub lines: BTreeMap<String, String>,
}

/// One session read, checked against its bounds before anything is sent.
/// Paths are normalized as the runner normalizes them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SessionRead {
    /// `files/list`.
    FilesList(FilesListRequest),
    /// `files/read`.
    FilesRead(FilesReadRequest),
    /// `files/search`.
    FilesSearch(FilesSearchRequest),
    /// `changes/status`.
    ChangesStatus(NodeRequest),
    /// `changes/diff`.
    ChangesDiff(Box<ChangesDiffRequest>),
    /// `processes`.
    Processes(NodeRequest),
}

impl SessionRead {
    /// Decodes `route`'s JSON object body and checks its bounds.
    ///
    /// # Errors
    /// Refuses an unknown key, a body outside its bounds, or a path that is
    /// absolute, escapes the workspace or names `.git` or `.jj`.
    pub fn parse(route: SessionRoute, text: &str) -> Result<Self, Failure> {
        let value: Value = serde_json::from_str(text).map_err(|_| Failure::InvalidRequest)?;
        // The derived decoder would also take an array as the fields in order.
        if !value.is_object() {
            return Err(Failure::InvalidRequest);
        }
        let read = match route {
            SessionRoute::FilesList => {
                let mut request: FilesListRequest = decode(value)?;
                request.path = relative(&request.path, true)?;
                Self::FilesList(request)
            }
            SessionRoute::FilesRead => {
                let mut request: FilesReadRequest = decode(value)?;
                request.path = relative(&request.path, false)?;
                page(&request)?;
                Self::FilesRead(request)
            }
            SessionRoute::FilesSearch => {
                let mut request: FilesSearchRequest = decode(value)?;
                request.path = relative(&request.path, true)?;
                let literal = &request.literal;
                if literal.is_empty()
                    || literal.len() > LITERAL_BYTES
                    || literal.contains('\0')
                    || (request.match_case == Some(false) && !literal.is_ascii())
                {
                    return Err(Failure::InvalidRequest);
                }
                Self::FilesSearch(request)
            }
            SessionRoute::ChangesStatus => Self::ChangesStatus(decode(value)?),
            SessionRoute::ChangesDiff => {
                let request: ChangesDiffRequest = decode(value)?;
                echoed(&request)?;
                Self::ChangesDiff(Box::new(request))
            }
            SessionRoute::Processes => Self::Processes(decode(value)?),
        };
        if read.node().is_some_and(|node| {
            node.is_empty() || node.len() > NODE_BYTES || node.chars().any(char::is_control)
        }) {
            return Err(Failure::InvalidRequest);
        }
        Ok(read)
    }

    /// The child agent the read names, if any.
    #[must_use]
    pub fn node(&self) -> Option<&str> {
        match self {
            Self::FilesList(request) => request.node.as_deref(),
            Self::FilesRead(request) => request.node.as_deref(),
            Self::FilesSearch(request) => request.node.as_deref(),
            Self::ChangesStatus(request) | Self::Processes(request) => request.node.as_deref(),
            Self::ChangesDiff(request) => request.node.as_deref(),
        }
    }
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, Failure> {
    serde_json::from_value(value).map_err(|_| Failure::InvalidRequest)
}

/// The runner's normal form of a workspace-relative path: no `.` or empty
/// component, joined by `/`. `directory` admits the root, `.` or empty.
fn relative(path: &str, directory: bool) -> Result<String, Failure> {
    if path.len() > PATH_BYTES || path.contains('\0') || path.starts_with('/') {
        return Err(Failure::InvalidPath);
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(Failure::InvalidPath),
            name if protected(name) => return Err(Failure::ProtectedPath),
            name => parts.push(name),
        }
    }
    if parts.is_empty() && !directory {
        return Err(Failure::InvalidPath);
    }
    Ok(parts.join("/"))
}

fn protected(name: &str) -> bool {
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".jj")
}

/// A first page starts at zero without a revision; a later one names the
/// first page's revision and an offset strictly inside it.
fn page(request: &FilesReadRequest) -> Result<(), Failure> {
    if !(1..=PAGE_BYTES).contains(&request.max_bytes) {
        return Err(Failure::InvalidRequest);
    }
    let valid = match &request.expected {
        None => request.offset == 0,
        Some(revision) => {
            DigestWire::parse(&revision.digest).is_some()
                && request.offset > 0
                && request.offset < revision.byte_len
        }
    };
    if valid {
        Ok(())
    } else {
        Err(Failure::InvalidCursor)
    }
}

/// The diff echo must be one entry the runner's own status could have
/// answered; its `repository.workspace` is replaced by the pinned root.
fn echoed(request: &ChangesDiffRequest) -> Result<(), Failure> {
    let ChangesDiffRequest {
        repository,
        observation,
        entry,
        ..
    } = request;
    let absolute = |path: &str| {
        path.starts_with('/')
            && path.len() <= PATH_BYTES
            && !path.contains('\0')
            && !path.split('/').any(|part| part == "..")
    };
    let content = match &entry.content {
        ChangesContent::File { size, digest } => *size <= DIFF_INPUT_BYTES && sha256(digest),
        _ => true,
    };
    let valid = [
        &repository.toplevel,
        &repository.git_dir,
        &repository.common_dir,
    ]
    .into_iter()
    .all(|path| absolute(path))
        && sha256(&repository.identity)
        && sha256(&observation.index)
        && observation.head.as_deref().is_none_or(object)
        && entry.head_object.as_deref().is_none_or(object)
        && entry.index_object.as_deref().is_none_or(object)
        && entry.state.len() == 2
        && entry
            .state
            .bytes()
            .all(|byte| b".MADRCUT?!".contains(&byte))
        && content;
    if !valid {
        return Err(Failure::InvalidRequest);
    }
    // An echo carries the runner's normal form; `.` is listable, never diffable.
    if relative(&entry.path, false)? != entry.path {
        return Err(Failure::InvalidPath);
    }
    Ok(())
}

fn sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn object(value: &str) -> bool {
    matches!(value.len(), 40 | 64) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The runner's content digest, a model digest of the blob domain. Browsers
/// see it as `sha256:v<version>:<hex>`, which this end turns back into the
/// runner's form.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(transparent)]
struct DigestWire(Digest);

impl<'de> Deserialize<'de> for DigestWire {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let digest = Digest::deserialize(decoder)?;
        if digest.domain() != DigestDomain::Blob {
            return Err(serde::de::Error::custom(
                "runner content digest is not a blob digest",
            ));
        }
        Ok(Self(digest))
    }
}

impl DigestWire {
    fn text(&self) -> String {
        format!("sha256:v{}:{}", self.0.version(), self.0)
    }

    fn parse(text: &str) -> Option<Self> {
        let (version, digest) = text.strip_prefix("sha256:v")?.split_once(':')?;
        if version.starts_with('0') || !version.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let bytes = parse_hex_lower32(digest)?;
        Digest::from_sha256_bytes(DigestDomain::Blob, version.parse().ok()?, bytes)
            .ok()
            .map(Self)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ContentWire {
    byte_len: u64,
    digest: DigestWire,
}

impl ContentWire {
    fn revision(&self) -> FileRevision {
        FileRevision {
            byte_len: self.byte_len,
            digest: self.digest.text(),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CursorWire {
    #[allow(dead_code, reason = "the runner names the path it read")]
    path: String,
    content: ContentWire,
    offset: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SliceWire {
    content: ContentWire,
    offset: u64,
    bytes: String,
    next: Option<CursorWire>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchWire {
    is_directory: bool,
    entry_size: u64,
    path: String,
    line: u64,
    column: u64,
    bytes: String,
    truncated: bool,
    #[allow(dead_code, reason = "a match's file revision is not passed on")]
    content: IgnoredAny,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
#[allow(dead_code, reason = "scan counters are not passed on")]
struct QueryWire {
    matches: Vec<MatchWire>,
    files_considered: u64,
    files_scanned: u64,
    bytes_scanned: u64,
    skipped_binary: u64,
    skipped_oversize: u64,
    skipped_changed: u64,
    entries_skipped: u64,
    lossy_lines: u64,
    stop_reason: Option<FileStopReason>,
}

impl QueryWire {
    fn summary(&self) -> FileQuerySummary {
        FileQuerySummary {
            skipped_entries: self.entries_skipped,
            skipped_binary: self.skipped_binary,
            skipped_oversize: self.skipped_oversize,
            skipped_changed: self.skipped_changed,
            truncated: self.stop_reason.is_some(),
            stop_reason: self.stop_reason,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StatusWire {
    repository: ChangesRepository,
    observation: ChangesObservation,
    base_label: String,
    entries: Vec<ChangesEntry>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum DiffWire {
    Patch { text: String },
    Binary { numstat: String },
}

#[derive(Deserialize)]
#[serde(
    tag = "answer",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
enum ChangesWire {
    Status(StatusWire),
    Diff(DiffWire),
    Refused(String),
}

/// Answers one session read from the runner `expected` names, pinned to
/// `placement`, as the JSON body of a `200`. The read's window bounds
/// connecting and answering together.
///
/// # Errors
/// Returns the refusal the read answers instead: the runner's own, a runner
/// that is unreachable or did not answer in the read's window, or an answer
/// outside its bounds.
pub async fn read(
    host: &dyn RunnerHost,
    expected: Expected,
    placement: &Placement,
    read: &SessionRead,
) -> Result<Value, Failure> {
    let window = match read {
        SessionRead::FilesList(_) | SessionRead::FilesRead(_) | SessionRead::FilesSearch(_) => {
            FILE_WINDOW_MS
        }
        SessionRead::ChangesStatus(_) | SessionRead::ChangesDiff(_) | SessionRead::Processes(_) => {
            CHANGES_WINDOW_MS
        }
    };
    let opened = std::cell::RefCell::new(None);
    let work = async {
        let link = Link::connect(host, expected).await.map_err(unreachable)?;
        opened.replace(Some(Rc::clone(&link)));
        answer(host, &link, placement, read).await
    };
    let answer = match select(Box::pin(work), host.sleep(window)).await {
        Either::Left((answer, _)) => answer,
        Either::Right(((), _)) => Err(Failure::Deadline),
    };
    if let Some(link) = opened.take() {
        link.close();
    }
    answer
}

async fn answer(
    host: &dyn RunnerHost,
    link: &Link,
    placement: &Placement,
    read: &SessionRead,
) -> Result<Value, Failure> {
    if let SessionRead::Processes(_) = read {
        let request_id = link.next_id();
        let RunnerFrame::Lines { lines, .. } = link
            .exchange(host, HostFrame::Lines { request_id }, CHANGES_WINDOW_MS)
            .await
            .map_err(unreachable)?
        else {
            return Err(Failure::Io);
        };
        return encode(&ProcessesResponse {
            processes: processes(&lines, &placement.lines),
        });
    }
    if !link
        .hello()
        .capabilities
        .iter()
        .any(|capability| capability == capabilities::WORKSPACE_VERBS)
    {
        return Err(Failure::Unsupported);
    }
    let call = |verb, request, window| ask(host, link, placement, verb, request, window);
    match read {
        SessionRead::FilesList(request) => {
            let query = query(&request.path, "", true, true, LIST_ENTRIES);
            let answer = call(verbs::QUERY_REPOSITORY, query, FILE_WINDOW_MS).await?;
            list(from_runner(answer)?)
        }
        SessionRead::FilesRead(request) => {
            let wire = json!({
                "path": request.path,
                "expected": request.expected.as_ref().map(|revision| json!({
                    "byte_len": revision.byte_len,
                    "digest": DigestWire::parse(&revision.digest),
                })),
                "offset": request.offset,
                "max_bytes": request.max_bytes,
            });
            // The path was normalized here, so a later page the runner
            // finds invalid names a bad cursor.
            let answer = call(verbs::READ_WORKSPACE, wire, FILE_WINDOW_MS)
                .await
                .map_err(|failure| match failure {
                    Failure::InvalidPath if request.expected.is_some() => Failure::InvalidCursor,
                    failure => failure,
                })?;
            slice(request, from_runner(answer)?)
        }
        SessionRead::FilesSearch(request) => {
            let sensitive = request.match_case != Some(false);
            let query = query(
                &request.path,
                &request.literal,
                sensitive,
                false,
                SEARCH_MATCHES,
            );
            let answer = call(verbs::QUERY_REPOSITORY, query, FILE_WINDOW_MS).await?;
            search(from_runner(answer)?)
        }
        SessionRead::ChangesStatus(_) => {
            let wire = json!({"query": "status", "repository": null});
            match from_runner(call(verbs::WORKSPACE_CHANGES, wire, CHANGES_WINDOW_MS).await?)? {
                ChangesWire::Status(status) => self::status(status),
                ChangesWire::Refused(reason) => Err(refused(&reason)),
                ChangesWire::Diff(_) => Err(Failure::Io),
            }
        }
        SessionRead::ChangesDiff(request) => {
            let repository = pinned(&request.repository, &placement.root)?;
            let wire = json!({
                "query": "diff",
                "repository": repository,
                "observation": request.observation,
                "entry": request.entry,
            });
            match from_runner(call(verbs::WORKSPACE_CHANGES, wire, CHANGES_WINDOW_MS).await?)? {
                ChangesWire::Diff(diff) => self::diff(diff),
                ChangesWire::Refused(reason) => Err(refused(&reason)),
                ChangesWire::Status(_) => Err(Failure::Io),
            }
        }
        SessionRead::Processes(_) => Err(Failure::Io),
    }
}

/// The diff's repository with its workspace replaced by the session's root,
/// which must be the echoed top level itself: an ancestor would let a
/// browser probe for repositories above the session's workspace.
fn pinned(repository: &ChangesRepository, root: &str) -> Result<ChangesRepository, Failure> {
    if repository.toplevel.trim_end_matches('/') != root.trim_end_matches('/') {
        return Err(Failure::Conflict);
    }
    Ok(ChangesRepository {
        workspace: root.to_owned(),
        ..repository.clone()
    })
}

fn query(root: &str, literal: &str, sensitive: bool, list: bool, matches: usize) -> Value {
    json!({
        "root": root,
        "literal": hex(literal.as_bytes()),
        "match_case": if sensitive { "sensitive" } else { "ascii_insensitive" },
        "limits": {
            "max_files": 1_000,
            "max_tree_entries": 10_000,
            "max_file_bytes": 1024 * 1024,
            "max_total_bytes": 16 * 1024 * 1024,
            "max_matches": matches,
            "max_match_bytes": 2048,
            "max_result_bytes": RESULT_BYTES,
        },
        "path_glob": list.then_some("**"),
        "list_only": list,
        "list_depth": list.then_some(1),
        "regex": null,
    })
}

async fn ask(
    host: &dyn RunnerHost,
    link: &Link,
    placement: &Placement,
    verb: &str,
    request: Value,
    window: u64,
) -> Result<Value, Failure> {
    let operation = Operation {
        verb: verb.to_owned(),
        payload: json!({"root": placement.root, "cwd": placement.cwd, "request": request}),
    };
    let request = Request {
        request_id: link.next_id(),
        class: RequestClass::BuildRead,
        owner: None,
        deadline_ms: Some(window),
        digest: digest(&operation).map_err(|_| Failure::Io)?,
        replay: false,
        age_ms: None,
        operation,
    };
    match link
        .exchange(host, HostFrame::Request(request), window)
        .await
        .map_err(unreachable)?
    {
        RunnerFrame::Result { payload, .. } => Ok(payload),
        RunnerFrame::Error { error, .. } => Err(backend(&error.error)),
        RunnerFrame::Refused {
            refusal: Refusal::Unsupported { .. },
            ..
        } => Err(Failure::Unsupported),
        _ => Err(Failure::Io),
    }
}

fn from_runner<T: DeserializeOwned>(payload: Value) -> Result<T, Failure> {
    serde_json::from_value(payload).map_err(|_| Failure::Io)
}

fn encode(value: &impl Serialize) -> Result<Value, Failure> {
    serde_json::to_value(value).map_err(|_| Failure::Io)
}

fn unreachable(error: LinkError) -> Failure {
    match error {
        LinkError::TimedOut => Failure::Deadline,
        LinkError::Unavailable(_)
        | LinkError::Busy(_)
        | LinkError::Refused(_)
        | LinkError::ProtocolMismatch { .. }
        | LinkError::Closed => Failure::RunnerUnavailable,
    }
}

/// The execution environment's error kind as a read refusal.
fn backend(error: &Value) -> Failure {
    match error.get("kind").and_then(Value::as_str) {
        Some("denied") => Failure::PermissionDenied,
        Some("resource_limit") => Failure::FileTooLarge,
        Some("conflict") => Failure::ContentChanged,
        Some("workspace_policy" | "symlink_escape" | "outside_workspace") => Failure::ProtectedPath,
        Some("not_found" | "not_a_directory") => Failure::NotFound,
        Some("is_a_directory" | "not_a_regular_file") => Failure::NotRegularFile,
        Some("timed_out" | "cancelled") => Failure::Deadline,
        Some("invalid_request") => Failure::InvalidPath,
        Some("unsupported") => Failure::Unsupported,
        _ => Failure::Io,
    }
}

/// A Changes refusal as a read refusal.
fn refused(reason: &str) -> Failure {
    match reason {
        "not_a_repository" => Failure::NotARepository,
        "vcs_unavailable" => Failure::VcsUnavailable,
        "vcs_unsupported" => Failure::VcsUnsupported,
        "protected_path" | "unsafe_repository" => Failure::ProtectedPath,
        "invalid_request" => Failure::InvalidRequest,
        "conflict" => Failure::Conflict,
        "too_large" | "output_limit" => Failure::TooLarge,
        "deadline" | "cancelled" => Failure::Deadline,
        _ => Failure::Io,
    }
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn unhex(text: &str) -> Result<Vec<u8>, Failure> {
    if !text.len().is_multiple_of(2) {
        return Err(Failure::Io);
    }
    (0..text.len())
        .step_by(2)
        .map(|at| {
            text.get(at..at + 2)
                .and_then(|pair| u8::from_str_radix(pair, 16).ok())
                .ok_or(Failure::Io)
        })
        .collect()
}

/// Keeps the leading rows whose JSON fits the answer bound.
fn bounded<T: Serialize>(rows: &mut Vec<T>, used: usize) -> Result<bool, Failure> {
    let mut bytes = used;
    for (index, row) in rows.iter().enumerate() {
        let size = serde_json::to_vec(row).map_err(|_| Failure::Io)?.len() + 1;
        if bytes.saturating_add(size) > RESULT_BYTES {
            rows.truncate(index);
            return Ok(true);
        }
        bytes += size;
    }
    Ok(false)
}

fn cut(summary: &mut FileQuerySummary) {
    summary.truncated = true;
    summary.stop_reason = Some(FileStopReason::ResultBytes);
}

fn shown(path: &str) -> bool {
    !path.is_empty() && !path.starts_with('/') && !path.split('/').any(protected)
}

fn list(wire: QueryWire) -> Result<Value, Failure> {
    if wire.matches.len() > LIST_ENTRIES {
        return Err(Failure::Io);
    }
    let mut summary = wire.summary();
    let mut entries: Vec<FileEntry> = wire
        .matches
        .into_iter()
        .filter(|row| shown(&row.path))
        .map(|row| FileEntry {
            kind: if row.is_directory {
                FileKind::Directory
            } else {
                FileKind::File
            },
            size: (!row.is_directory).then_some(row.entry_size),
            path: row.path,
        })
        .collect();
    if bounded(&mut entries, 512)? {
        cut(&mut summary);
    }
    encode(&FilesListResponse { entries, summary })
}

fn search(wire: QueryWire) -> Result<Value, Failure> {
    if wire.matches.len() > SEARCH_MATCHES {
        return Err(Failure::Io);
    }
    let mut summary = wire.summary();
    let mut matches = wire
        .matches
        .into_iter()
        .filter(|row| shown(&row.path))
        .map(|row| {
            Ok(FileMatch {
                bytes_b64: b64(&unhex(&row.bytes)?),
                path: row.path,
                line: row.line,
                column: row.column,
                truncated: row.truncated,
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;
    if bounded(&mut matches, 512)? {
        cut(&mut summary);
    }
    encode(&FilesSearchResponse { matches, summary })
}

/// One page as asked: at the asked offset, of the expected revision, and
/// either ending the file or naming the next page's offset.
fn slice(request: &FilesReadRequest, wire: SliceWire) -> Result<Value, Failure> {
    let bytes = unhex(&wire.bytes)?;
    let size = wire.content.byte_len;
    let end = wire
        .offset
        .checked_add(u64::try_from(bytes.len()).map_err(|_| Failure::Io)?)
        .ok_or(Failure::Io)?;
    let revision = wire.content.revision();
    if request
        .expected
        .as_ref()
        .is_some_and(|expected| *expected != revision)
    {
        return Err(Failure::ContentChanged);
    }
    let next = match &wire.next {
        Some(cursor) if cursor.offset == end && cursor.content == wire.content && end < size => {
            Some(end)
        }
        None if end == size => None,
        _ => return Err(Failure::Io),
    };
    if wire.offset != request.offset || end - wire.offset > request.max_bytes {
        return Err(Failure::Io);
    }
    encode(&FilesReadResponse {
        revision,
        size,
        offset: wire.offset,
        bytes_b64: b64(&bytes),
        next,
    })
}

fn status(wire: StatusWire) -> Result<Value, Failure> {
    if wire.entries.len() > CHANGES_ENTRIES {
        return Err(Failure::TooLarge);
    }
    let used = 512
        + serde_json::to_vec(&(&wire.repository, &wire.observation, &wire.base_label))
            .map_err(|_| Failure::Io)?
            .len();
    let mut entries = wire.entries;
    let truncated = bounded(&mut entries, used)?;
    encode(&ChangesStatusResponse {
        git_view: wire.repository.git_view,
        repository: wire.repository,
        observation: wire.observation,
        base: wire.base_label,
        entries,
        truncated,
    })
}

fn diff(wire: DiffWire) -> Result<Value, Failure> {
    let (text, binary) = match wire {
        DiffWire::Patch { text } => (text, false),
        DiffWire::Binary { numstat } => (numstat, true),
    };
    if text.len() > RESULT_BYTES {
        return Err(Failure::TooLarge);
    }
    encode(&ChangesDiffResponse {
        bytes_b64: b64(text.as_bytes()),
        binary,
    })
}

// The process wires ignore fields a newer runner adds, so a job snapshot
// still lists its jobs.
#[derive(Deserialize)]
struct StartedWire {
    seconds: u64,
}

#[derive(Deserialize)]
struct JobWire {
    number: u32,
    command: String,
    started_at: StartedWire,
    elapsed_ms: u64,
    status: Value,
    output: String,
}

#[derive(Deserialize)]
struct SnapshotWire {
    jobs: Vec<JobWire>,
}

/// The jobs of the lines in `owners`, as process views of their agents. A
/// process is `<line>:p<number>`, the identity a stop names.
fn processes(lines: &[LineStatus], owners: &BTreeMap<String, String>) -> Vec<ProcessView> {
    lines
        .iter()
        .filter_map(|line| Some((line, owners.get(&line.line)?)))
        .filter_map(|(line, owner)| {
            let snapshot = SnapshotWire::deserialize(&line.jobs).ok()?;
            Some(snapshot.jobs.into_iter().filter_map(move |job| {
                let status = match job.status.get("status").and_then(Value::as_str)? {
                    "running" => ProcessStatus::Running,
                    "exited" => ProcessStatus::Exited(
                        job.status
                            .get("code")
                            .and_then(Value::as_i64)
                            .and_then(|code| i32::try_from(code).ok()),
                    ),
                    "stopped" => ProcessStatus::Stopped,
                    "released" => ProcessStatus::Released,
                    "outcome_unknown" => ProcessStatus::OutcomeUnknown,
                    _ => return None,
                };
                Some(ProcessView {
                    id: format!("{}:p{}", line.line, job.number),
                    command: job.command.split_whitespace().collect::<Vec<_>>().join(" "),
                    owner: owner.clone(),
                    started_at: job.started_at.seconds,
                    elapsed_ms: job.elapsed_ms,
                    status,
                    output: job.output,
                })
            }))
        })
        .flatten()
        .collect()
}

/// Answers one session workspace read from the paired runner `name` in
/// `config`, returning JSON `{status, body}` (`200` on success, or the
/// refusal's HTTP status and `{error}`).
pub async fn read_session_workspace_json(
    opener: Rc<dyn RelayLegOpener>,
    config: &RunnerConfig,
    version: VersionTriple,
    name: &str,
    instance: String,
    route: &str,
    placement: &str,
    request: &str,
) -> String {
    let refusal = |error: WorkspaceReadError| {
        json!({ "status": error.status(), "body": WorkspaceRefusal { error } }).to_string()
    };
    let Some(route) = SessionRoute::parse(route) else {
        return refusal(WorkspaceReadError::InvalidRequest);
    };
    let session = match SessionRead::parse(route, request) {
        Ok(session) => session,
        Err(error) => return refusal(error),
    };
    let Ok(placement) = serde_json::from_str::<Placement>(placement) else {
        return refusal(WorkspaceReadError::NoWorkspace);
    };
    let Some(route) = config.route(opener, version, name) else {
        return refusal(WorkspaceReadError::RunnerUnavailable);
    };
    let expected = route.expected(instance);
    match read(route.host.as_ref(), expected, &placement, &session).await {
        Ok(body) => json!({ "status": 200, "body": body }).to_string(),
        Err(error) => refusal(error),
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
