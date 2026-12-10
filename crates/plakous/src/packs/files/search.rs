//! Bounded deterministic repository search and directory listing.
//!
//! Its own bound table and its own walker: search changes independently of
//! edit semantics, so it is its own pack.

mod issued;
mod list_entries;
mod text;

pub use text::{
    PLAKOUS_GROK_GREP_DESCRIPTION, PLAKOUS_GROK_LIST_DIR_DESCRIPTION,
    PLAKOUS_TOOL_SEARCH_REPOSITORY_DESCRIPTION, PLAKOUS_TOOL_SEARCH_REQUIRES_GLOB,
    PLAKOUS_TOOL_SEARCH_REQUIRES_QUERY, PLAKOUS_TOOL_SEARCH_RESULT_BOUND,
};
use text::{
    PLAKOUS_TOOL_SEARCH_NO_MATCHES, PLAKOUS_TOOL_SEARCH_NO_MATCHES_SEARCHED,
    search_lossy_lines_note, search_no_entries_at_offset,
};

use std::collections::BTreeMap;
use std::fmt;
use std::fmt::Write as _;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use plakous_model::{ToolConcurrency, ToolDefinition, ToolEffect};
use serde::Deserialize;
use serde_json::json;

use plakous_tools::CodingPresentation;
use plakous_tools::PromptPin;
use plakous_tools::ToolProjectionLoweringV2;
use plakous_tools::object_schema;
use plakous_tools::{MenuBinding, MenuEntry, MenuShape, ToolPack, tool_name};
use plakous_tools::{
    RepositoryMatchCase, RepositoryQuery, RepositoryQueryLimits, RepositoryQueryStopReason,
    ToolContext, ToolExecutor, ToolFuture, ToolInvocation, ToolOutcome, ToolRegistration,
    ToolRuntimeError, ToolRuntimeErrorKind,
};

use plakous_tools::{
    MAX_STANDARD_SEARCH_FILES, MAX_STANDARD_SEARCH_MATCHES, SEARCH_REPOSITORY_CAPABILITY_NAME,
};
use plakous_tools::{
    backend_runtime_error, decode_arguments, deserialize_optional_semantic_u64,
    generation_stamp_prefix, operation_context,
};
use plakous_tools::{standard_definition, standard_registration};

const STANDARD_SEARCH_MATCHES: usize = 256;
const STANDARD_SEARCH_FILE_BYTES: u64 = 1024 * 1024;
const STANDARD_SEARCH_TREE_ENTRIES: usize = 10_000;
// Covers ordinary source trees well beyond this repository while bounding I/O.
const STANDARD_SEARCH_TOTAL_BYTES: u64 = 256 * 1024 * 1024;
const STANDARD_SEARCH_MATCH_BYTES: usize = 4 * 1024;
const STANDARD_SEARCH_RESULT_BYTES: usize = 64 * 1024;
// A regex walk may collect more rows than one page prints: a count or a path
// list folds many matches into one line.
const STANDARD_SEARCH_REGEX_RESULT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone)]
pub(crate) struct SearchRepositoryTool;

struct BoundedSearchResult {
    text: String,
    max_bytes: usize,
}

struct RegexEntry {
    text: String,
    hits: Range<usize>,
}

impl BoundedSearchResult {
    fn new(max_bytes: usize) -> Self {
        Self {
            text: String::new(),
            max_bytes,
        }
    }

    fn finish(self) -> String {
        self.text
    }
}

impl fmt::Write for BoundedSearchResult {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if value.len() > self.max_bytes.saturating_sub(self.text.len()) {
            return Err(fmt::Error);
        }
        self.text.push_str(value);
        Ok(())
    }
}

/// Reports entries the repository walk could not traverse, and only then.
///
/// A clean walk keeps the existing result text byte for byte; a walk that
/// surveyed past a socket, fifo, device or unreadable entry says so, so the
/// model reads a short result as bounded rather than as an empty repository.
fn write_entries_skipped(
    output: &mut BoundedSearchResult,
    entries_skipped: usize,
) -> Result<(), ToolRuntimeError> {
    if entries_skipped == 0 {
        return Ok(());
    }
    writeln!(output, "entries_skipped={entries_skipped}").map_err(|_| search_result_bound_error())
}

fn search_result_bound_error() -> ToolRuntimeError {
    ToolRuntimeError::new(
        ToolRuntimeErrorKind::ResourceLimit,
        PLAKOUS_TOOL_SEARCH_RESULT_BOUND,
    )
}

fn query_root(context: &ToolContext, path: &Path) -> Result<PathBuf, ToolRuntimeError> {
    context.workspace().relative_input(path)
}

fn execute_list_directory(
    context: &ToolContext,
    args: &SearchArgs,
    want_value: bool,
) -> Result<ToolOutcome, ToolRuntimeError> {
    context.check_cancelled()?;
    let directory = context.workspace().resolve_existing(&args.path)?;
    let metadata = fs::metadata(&directory).map_err(|_| {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::InvalidArguments,
            "list_dir target is not accessible",
        )
    })?;
    if !metadata.is_dir() {
        return ToolOutcome::failure_text("list_dir target is not a directory");
    }
    let mut incomplete = false;
    let mut entries = fs::read_dir(&directory)
        .map_err(|_| {
            ToolRuntimeError::new(
                ToolRuntimeErrorKind::Execution,
                "list_dir could not read the directory",
            )
        })?
        .filter_map(|entry| {
            if let Ok(entry) = entry {
                Some(entry)
            } else {
                incomplete = true;
                None
            }
        })
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| !name.starts_with('.'))
        })
        .map(|entry| {
            let suffix = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                "/"
            } else {
                ""
            };
            format!("{}{suffix}", entry.file_name().to_string_lossy())
        })
        .collect::<Vec<_>>();
    entries.sort();
    let stamp = generation_stamp_prefix(context);
    let outcome = ToolOutcome::success_text(format!("{stamp}{}", entries.join("\n")))?;
    Ok(if want_value {
        let mut listed = args.path.display().to_string();
        listed.shrink_to_fit();
        let count = bounded_value_count::<plakous_tools::ListedEntry>(
            listed.capacity(),
            entries.iter().map(String::len),
        );
        let entries_cut = (entries.len() - count) as u64;
        let mut values = Vec::with_capacity(count);
        values.extend(entries.into_iter().take(count).map(|name| {
            let path = name.trim_end_matches('/').to_owned();
            let metadata = fs::symlink_metadata(directory.join(&path)).ok();
            incomplete |= metadata.is_none();
            let kind = match metadata.as_ref().map(fs::Metadata::file_type) {
                Some(kind) if kind.is_file() => plakous_tools::ListedEntryKind::File,
                Some(kind) if kind.is_dir() => plakous_tools::ListedEntryKind::Directory,
                Some(kind) if kind.is_symlink() => plakous_tools::ListedEntryKind::Link,
                _ => plakous_tools::ListedEntryKind::Other,
            };
            let size = metadata
                .filter(fs::Metadata::is_file)
                .map_or(0, |metadata| metadata.len());
            plakous_tools::ListedEntry { path, kind, size }
        }));
        outcome.with_value(plakous_tools::ExecutionValue::Listing(
            plakous_tools::ListingValue {
                path: listed,
                entries: values,
                entries_cut,
                incomplete,
            },
        ))?
    } else {
        outcome
    })
}

/// `list_dir` through the environment's backend: one level, hidden entries
/// left out, in the host listing's text and value shapes. A regular file is
/// refused as the host listing refuses it, and a listing the backend cut
/// short ends with a marker. Unlike the host listing, the backend's walk
/// applies the workspace-root ignore rules and leaves out symbolic links,
/// which `RepositoryQuery::list` never reports.
async fn list_directory_on_backend(
    context: &ToolContext,
    args: &SearchArgs,
    want_value: bool,
) -> Result<ToolOutcome, ToolRuntimeError> {
    context.check_cancelled()?;
    let limits = RepositoryQueryLimits::new(
        MAX_STANDARD_SEARCH_FILES,
        STANDARD_SEARCH_TREE_ENTRIES,
        STANDARD_SEARCH_FILE_BYTES,
        STANDARD_SEARCH_FILE_BYTES,
        MAX_STANDARD_SEARCH_MATCHES,
        1,
        STANDARD_SEARCH_RESULT_BYTES - 1024,
    )
    .map_err(backend_runtime_error)?;
    let root = query_root(context, &args.path)?;
    let query =
        RepositoryQuery::list(root.clone(), None, 1, limits).map_err(backend_runtime_error)?;
    let result = context
        .environment()
        .query_repository(query, operation_context(context))
        .await
        .map_err(backend_runtime_error)?;
    // The walk lists a regular file target as itself.
    if let [entry] = result.matches()
        && !entry.is_directory()
        && entry.path() == root
    {
        return ToolOutcome::failure_text("list_dir target is not a directory");
    }
    let mut listed = result
        .matches()
        .iter()
        .filter_map(|entry| {
            let name = entry.path().file_name()?.to_string_lossy().into_owned();
            (!name.starts_with('.')).then_some((name, entry))
        })
        .collect::<Vec<_>>();
    listed.sort_by(|(left, _), (right, _)| left.cmp(right));
    let entries = listed
        .iter()
        .map(|(name, entry)| format!("{name}{}", if entry.is_directory() { "/" } else { "" }))
        .collect::<Vec<_>>();
    let mut text = entries.join("\n");
    if result.incomplete() {
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(
            text,
            "[truncated: the listing stopped after {} entries; list a subdirectory]",
            entries.len()
        );
    }
    let stamp = generation_stamp_prefix(context);
    let outcome = ToolOutcome::success_text(format!("{stamp}{text}"))?;
    if !want_value {
        return Ok(outcome);
    }
    let mut path = args.path.display().to_string();
    path.shrink_to_fit();
    let count = bounded_value_count::<plakous_tools::ListedEntry>(
        path.capacity(),
        listed.iter().map(|(name, _)| name.len()),
    );
    let values = listed
        .iter()
        .take(count)
        .map(|(name, entry)| plakous_tools::ListedEntry {
            path: name.clone(),
            kind: if entry.is_directory() {
                plakous_tools::ListedEntryKind::Directory
            } else {
                plakous_tools::ListedEntryKind::File
            },
            size: entry.entry_size(),
        })
        .collect();
    outcome.with_value(plakous_tools::ExecutionValue::Listing(
        plakous_tools::ListingValue {
            path,
            entries: values,
            entries_cut: (listed.len() - count) as u64,
            incomplete: result.incomplete(),
        },
    ))
}

async fn execute_regex_search(
    context: &ToolContext,
    args: &SearchArgs,
    advice: &str,
    want_value: bool,
) -> Result<ToolOutcome, ToolRuntimeError> {
    context.check_cancelled()?;
    let pattern = args.query.as_deref().ok_or_else(|| {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::InvalidArguments,
            PLAKOUS_TOOL_SEARCH_REQUIRES_QUERY,
        )
    })?;
    let before = args.context.or(args.before_context).unwrap_or(0).min(32) as usize;
    let after = args.context.or(args.after_context).unwrap_or(0).min(32) as usize;
    let counts_only = args.counts_only.unwrap_or(false);
    let paths_only = args.paths_only.unwrap_or(false);
    let offset = args
        .offset
        .and_then(|skip| usize::try_from(skip).ok())
        .unwrap_or(0);
    let head_limit = args
        .head_limit
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(200);
    // The walk stops on matches, never on a file count: counts and path lists
    // need every match, a content page needs only its window.
    let match_cap = if counts_only || paths_only {
        MAX_STANDARD_SEARCH_MATCHES
    } else {
        offset.saturating_add(head_limit)
    };
    let match_cap = match_cap.clamp(1, MAX_STANDARD_SEARCH_MATCHES);
    let limits = RepositoryQueryLimits::new(
        MAX_STANDARD_SEARCH_FILES,
        STANDARD_SEARCH_TREE_ENTRIES,
        STANDARD_SEARCH_FILE_BYTES,
        STANDARD_SEARCH_TOTAL_BYTES,
        match_cap,
        STANDARD_SEARCH_MATCH_BYTES,
        STANDARD_SEARCH_REGEX_RESULT_BYTES,
    )
    .map_err(backend_runtime_error)?;
    let match_case = if args.case_sensitive.unwrap_or(false) {
        RepositoryMatchCase::Sensitive
    } else {
        RepositoryMatchCase::AsciiInsensitive
    };
    let (result, job_output) = regex_query(context, args, pattern, match_case, limits).await?;
    context.check_cancelled()?;
    let issued_lines = if job_output && (before != 0 || after != 0) && !counts_only && !paths_only {
        Some(issued::lines_around_hits(context, &args.path, result.matches(), before, after).await?)
    } else {
        None
    };
    let entries = regex_entries(
        context,
        &result,
        before,
        after,
        counts_only,
        paths_only,
        issued_lines.as_ref(),
    )
    .await?;
    let mut output = BoundedSearchResult::new(STANDARD_SEARCH_RESULT_BYTES - 1024);
    let stamp = generation_stamp_prefix(context);
    let mut clipped = false;
    let mut written = 0_usize;
    let mut presented = want_value.then(Vec::new);
    for entry in entries.iter().skip(offset).take(head_limit) {
        if writeln!(output, "{}", entry.text).is_err() {
            clipped = true;
            break;
        }
        written += 1;
        if let Some(presented) = &mut presented {
            presented.push(entry.hits.clone());
        }
    }
    if written == 0 && !clipped {
        writeln!(output, "{}", empty_page(&result, entries.len(), offset))
            .map_err(|_| search_result_bound_error())?;
    }
    let mut notes = search_limit_notes(&result, match_cap, STANDARD_SEARCH_REGEX_RESULT_BYTES);
    if clipped {
        notes.push(format!(
            "output stopped at {} KiB",
            (STANDARD_SEARCH_RESULT_BYTES - 1024) / 1024
        ));
    }
    let header = search_notes_header(&notes, result.incomplete(), clipped, advice);
    let outcome = ToolOutcome::success_text(format!("{stamp}{header}{}", output.finish()))?;
    let hits = presented
        .into_iter()
        .flatten()
        .flat_map(|range| result.matches()[range].iter());
    with_search_hits(
        outcome,
        want_value.then_some(pattern),
        hits,
        result.matches().len(),
        result.incomplete(),
    )
}

/// The line a regex page with no entries carries, so it is never empty. It
/// does not claim no matches beside a header that names unsearched files.
fn empty_page(
    result: &plakous_tools::RepositoryQueryResult,
    entries: usize,
    offset: usize,
) -> String {
    if entries != 0 {
        return search_no_entries_at_offset(offset, entries);
    }
    let unsearched = result.skipped_oversize()
        + result.skipped_binary()
        + result.skipped_changed()
        + result.entries_skipped();
    if unsearched != 0 || result.incomplete() {
        PLAKOUS_TOOL_SEARCH_NO_MATCHES_SEARCHED.to_owned()
    } else {
        PLAKOUS_TOOL_SEARCH_NO_MATCHES.to_owned()
    }
}

/// Runs one regex query: an admitted job-output file, or a workspace walk.
/// The flag says the result came from a job-output file.
async fn regex_query(
    context: &ToolContext,
    args: &SearchArgs,
    pattern: &str,
    match_case: RepositoryMatchCase,
    limits: RepositoryQueryLimits,
) -> Result<(plakous_tools::RepositoryQueryResult, bool), ToolRuntimeError> {
    if let Some(result) = issued::search_issued(
        context,
        &args.path,
        Some(pattern),
        true,
        match_case,
        args.filename_glob.as_deref(),
        limits,
    )
    .await?
    {
        return Ok((result, true));
    }
    let mut query = RepositoryQuery::regex(
        query_root(context, &args.path)?,
        pattern,
        match_case,
        limits,
    )
    .map_err(|error| {
        ToolRuntimeError::new(
            ToolRuntimeErrorKind::InvalidArguments,
            error.message().as_str(),
        )
    })?;
    if let Some(glob) = args.filename_glob.clone() {
        query = query.with_path_glob(glob).map_err(backend_runtime_error)?;
    }
    let result = context
        .environment()
        .query_repository(query, operation_context(context))
        .await
        .map_err(backend_runtime_error)?;
    Ok((result, false))
}

/// The first 4096 bytes of a value's query, cut on a character boundary.
fn value_query(query: &str) -> String {
    let mut query = query[..query.floor_char_boundary(query.len().min(4_096))].to_owned();
    query.shrink_to_fit();
    query
}

fn bounded_value_count<T>(reserved: usize, sizes: impl Iterator<Item = usize>) -> usize {
    let mut room = plakous_tools::MAX_TOOL_OUTCOME_BYTES
        .saturating_sub(size_of::<plakous_tools::ExecutionValue>())
        .saturating_sub(reserved);
    sizes
        .take_while(|size| {
            let bytes = size.saturating_add(size_of::<T>());
            if bytes > room {
                return false;
            }
            room -= bytes;
            true
        })
        .count()
}

fn with_search_hits<'a>(
    outcome: ToolOutcome,
    query: Option<&str>,
    matches: impl Iterator<Item = &'a plakous_tools::RepositoryQueryMatch>,
    known_matches: usize,
    incomplete: bool,
) -> Result<ToolOutcome, ToolRuntimeError> {
    let Some(query) = query else {
        return Ok(outcome);
    };
    let query = value_query(query);
    let mut hits = Vec::new();
    let mut strings = 0_usize;
    let room = plakous_tools::MAX_TOOL_OUTCOME_BYTES
        .saturating_sub(size_of::<plakous_tools::ExecutionValue>())
        .saturating_sub(query.capacity());
    for hit in matches {
        let mut path = hit.path().to_string_lossy().into_owned();
        let mut text = String::from_utf8_lossy(hit.bytes()).into_owned();
        path.shrink_to_fit();
        text.shrink_to_fit();
        let next_strings = strings
            .saturating_add(path.capacity())
            .saturating_add(text.capacity());
        if next_strings.saturating_add((hits.len() + 1) * size_of::<plakous_tools::SearchHit>())
            > room
        {
            break;
        }
        if hits.len() == hits.capacity() {
            // Grow geometrically, never past the slots the remaining room can hold.
            let slots = room.saturating_sub(next_strings) / size_of::<plakous_tools::SearchHit>();
            let target = (hits.capacity() * 2).max(8).min(slots);
            hits.reserve_exact(target - hits.len());
        }
        if next_strings.saturating_add(hits.capacity() * size_of::<plakous_tools::SearchHit>())
            > room
        {
            break;
        }
        hits.push(plakous_tools::SearchHit {
            path,
            line: hit.line(),
            text,
            truncated: hit.truncated(),
        });
        strings = next_strings;
    }
    hits.shrink_to_fit();
    let hits_cut = known_matches.saturating_sub(hits.len()) as u64;
    outcome.with_value(plakous_tools::ExecutionValue::SearchHits(
        plakous_tools::SearchHitsValue {
            query,
            hits,
            hits_cut,
            incomplete,
        },
    ))
}

fn search_narrowing_advice(exposed_name: &str) -> &'static str {
    match exposed_name {
        "grep" => "narrow path or pattern",
        _ => "narrow path, filename_glob or query",
    }
}

fn search_notes_header(notes: &[String], incomplete: bool, clipped: bool, advice: &str) -> String {
    if notes.is_empty() {
        return String::new();
    }
    let advice = if incomplete || clipped {
        format!("; {advice}")
    } else {
        String::new()
    };
    format!("[incomplete={incomplete}; {}{advice}]\n", notes.join("; "))
}

/// Formats a regex walk's matches as ripgrep-style rows, one per line, a
/// count per file, or a path per file.
async fn regex_entries(
    context: &ToolContext,
    result: &plakous_tools::RepositoryQueryResult,
    before: usize,
    after: usize,
    counts_only: bool,
    paths_only: bool,
    issued_lines: Option<&BTreeMap<usize, String>>,
) -> Result<Vec<RegexEntry>, ToolRuntimeError> {
    let mut entries = Vec::new();
    let mut by_file: Vec<(&Path, Vec<&plakous_tools::RepositoryQueryMatch>)> = Vec::new();
    for matched in result.matches() {
        match by_file.last_mut() {
            Some((path, hits)) if *path == matched.path() => hits.push(matched),
            _ => by_file.push((matched.path(), vec![matched])),
        }
    }
    let mut first_hit = 0;
    for (path, hits) in by_file {
        let end_hit = first_hit + hits.len();
        let file_display = path.to_string_lossy();
        if counts_only {
            entries.push(RegexEntry {
                text: format!("{file_display}:{}", hits.len()),
                hits: first_hit..end_hit,
            });
        } else if paths_only {
            entries.push(RegexEntry {
                text: file_display.into_owned(),
                hits: first_hit..end_hit,
            });
        } else if before == 0 && after == 0 {
            for (index, hit) in hits.into_iter().enumerate() {
                let line = String::from_utf8_lossy(hit.bytes());
                let clipped = if hit.truncated() { " …" } else { "" };
                entries.push(RegexEntry {
                    text: format!("{file_display}:{}:{line}{clipped}", hit.line()),
                    hits: first_hit + index..first_hit + index + 1,
                });
            }
        } else {
            append_context_lines(
                context,
                path,
                &hits,
                &mut entries,
                &ContextWindow {
                    before,
                    after,
                    first_hit,
                    issued_lines,
                },
            )
            .await?;
        }
        first_hit = end_hit;
    }
    Ok(entries)
}

/// Reports skipped files and the resource that stopped a repository query.
fn search_limit_notes(
    result: &plakous_tools::RepositoryQueryResult,
    match_cap: usize,
    result_bytes: usize,
) -> Vec<String> {
    let mut notes = Vec::new();
    if result.skipped_oversize() != 0 {
        notes.push(format!(
            "{} files over {} KiB were not searched",
            result.skipped_oversize(),
            STANDARD_SEARCH_FILE_BYTES / 1024
        ));
    }
    if result.skipped_binary() != 0 {
        notes.push(format!(
            "{} binary or non-UTF-8 files were not searched",
            result.skipped_binary()
        ));
    }
    if result.skipped_changed() != 0 {
        notes.push(format!(
            "{} files changed during the search and were not searched",
            result.skipped_changed()
        ));
    }
    if result.entries_skipped() != 0 {
        notes.push(format!(
            "{} unreadable entries were skipped",
            result.entries_skipped()
        ));
    }
    if result.lossy_lines() != 0 {
        notes.push(search_lossy_lines_note(result.lossy_lines()));
    }
    if let Some(reason) = result.stop_reason() {
        let reason = match reason {
            RepositoryQueryStopReason::Matches => {
                format!("match bound: stopped after {match_cap} matches")
            }
            RepositoryQueryStopReason::ScannedBytes => format!(
                "scanned-byte bound: {} MiB",
                STANDARD_SEARCH_TOTAL_BYTES / (1024 * 1024)
            ),
            RepositoryQueryStopReason::TreeEntries => {
                format!("tree-entry bound: {STANDARD_SEARCH_TREE_ENTRIES} entries")
            }
            RepositoryQueryStopReason::Files => {
                format!("file bound: {MAX_STANDARD_SEARCH_FILES} files")
            }
            RepositoryQueryStopReason::ResultBytes => {
                format!("retained-result bound: {} KiB", result_bytes / 1024)
            }
        };
        notes.insert(0, reason);
    }
    notes
}

/// Context lines around regex hits, plus where those hits sit in the result.
struct ContextWindow<'a> {
    before: usize,
    after: usize,
    first_hit: usize,
    /// The lines around the hits of a job-output file, already read.
    issued_lines: Option<&'a BTreeMap<usize, String>>,
}

/// A row's line within the bound a match row keeps, cut on a character
/// boundary and marked ` …` when cut, so one long context line cannot fill
/// the page before its match.
fn bounded_row_line(line: &str) -> std::borrow::Cow<'_, str> {
    if line.len() <= STANDARD_SEARCH_MATCH_BYTES {
        return std::borrow::Cow::Borrowed(line);
    }
    let cut = line.floor_char_boundary(STANDARD_SEARCH_MATCH_BYTES);
    std::borrow::Cow::Owned(format!("{} …", &line[..cut]))
}

/// One file's lines, whole or only those around its hits.
enum FileLines<'a> {
    Whole(Vec<&'a str>),
    Around(&'a BTreeMap<usize, String>),
}

impl FileLines<'_> {
    fn get(&self, index: usize) -> Option<&str> {
        match self {
            Self::Whole(lines) => lines.get(index).copied(),
            Self::Around(lines) => lines.get(&index).map(String::as_str),
        }
    }
}

/// Emits ripgrep-style match (`:`) and context (`-`) lines for one file.
async fn append_context_lines(
    context: &ToolContext,
    path: &Path,
    hits: &[&plakous_tools::RepositoryQueryMatch],
    entries: &mut Vec<RegexEntry>,
    window: &ContextWindow<'_>,
) -> Result<(), ToolRuntimeError> {
    let owned;
    let file_lines = if let Some(lines) = window.issued_lines {
        FileLines::Around(lines)
    } else {
        let bytes =
            read_context_bytes(context.environment(), path, operation_context(context)).await?;
        owned = String::from_utf8_lossy(&bytes).into_owned();
        FileLines::Whole(owned.lines().collect())
    };
    let file_display = path.to_string_lossy();
    let mut emitted = BTreeMap::<usize, char>::new();
    for hit in hits {
        let line_index = usize::try_from(hit.line().saturating_sub(1)).unwrap_or(usize::MAX);
        let start = line_index.saturating_sub(window.before);
        let end = line_index.saturating_add(window.after + 1);
        for index in (start..end).filter(|index| file_lines.get(*index).is_some()) {
            let marker = if index == line_index { ':' } else { '-' };
            emitted
                .entry(index)
                .and_modify(|existing| {
                    if marker == ':' {
                        *existing = ':';
                    }
                })
                .or_insert(marker);
        }
    }
    for (index, marker) in emitted {
        let line = bounded_row_line(file_lines.get(index).unwrap_or_default());
        let hit = hits
            .binary_search_by_key(&(index as u64 + 1), |hit| hit.line())
            .ok();
        let hits = hit.map_or(0..0, |hit| {
            window.first_hit + hit..window.first_hit + hit + 1
        });
        entries.push(RegexEntry {
            text: format!("{file_display}{marker}{}{marker}{line}", index + 1),
            hits,
        });
    }
    Ok(())
}

impl SearchRepositoryTool {
    pub(crate) fn new() -> Result<(ToolDefinition, Self), ToolRuntimeError> {
        Ok((
            standard_definition(
                SEARCH_REPOSITORY_CAPABILITY_NAME,
                PLAKOUS_TOOL_SEARCH_REPOSITORY_DESCRIPTION,
                object_schema(
                    json!({
                        "query": {"type": "string"},
                        "path": {"type": "string"},
                        "case_sensitive": {"type": "boolean"},
                        "filename_glob": {"type": "string"},
                        "paths_only": {"type": "boolean"},
                        "counts_only": {"type": "boolean"},
                        "head_limit": {"type": "integer", "minimum": 1, "maximum": 4096},
                        "offset": {"type": "integer", "minimum": 0},
                        "use_regex": {"type": "boolean"},
                        "list_directory": {"type": "boolean"},
                        "before_context": {"type": "integer", "minimum": 0},
                        "after_context": {"type": "integer", "minimum": 0},
                        "context": {"type": "integer", "minimum": 0}
                    }),
                    &["path", "query"],
                ),
                ToolConcurrency::Parallel,
                ToolEffect::ReadOnly,
            )?,
            Self,
        ))
    }
}

async fn read_context_bytes(
    environment: &plakous_tools::ExecutionEnvironment,
    path: &Path,
    control: plakous_tools::OperationContext,
) -> Result<Vec<u8>, ToolRuntimeError> {
    let resolved = environment.workspace().resolve_existing(path)?;
    let relative = environment.workspace().relative_input(resolved)?;
    let mut request = plakous_tools::WorkspaceReadSliceRequest::start(
        relative,
        plakous_tools::MAX_STANDARD_TEXT_BYTES,
    )
    .map_err(backend_runtime_error)?;
    let mut bytes = Vec::new();
    loop {
        let slice = environment
            .read_workspace(request, control.clone())
            .await
            .map_err(backend_runtime_error)?;
        bytes.extend_from_slice(slice.bytes());
        let Some(next) = slice.next().cloned() else {
            return Ok(bytes);
        };
        request = plakous_tools::WorkspaceReadSliceRequest::resume(
            next,
            plakous_tools::MAX_STANDARD_TEXT_BYTES,
        )
        .map_err(backend_runtime_error)?;
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    query: Option<String>,
    path: PathBuf,
    case_sensitive: Option<bool>,
    filename_glob: Option<String>,
    paths_only: Option<bool>,
    counts_only: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_semantic_u64")]
    head_limit: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_optional_semantic_u64")]
    offset: Option<u64>,
    #[serde(default)]
    use_regex: Option<bool>,
    #[serde(default)]
    list_directory: Option<bool>,
    #[serde(default, deserialize_with = "deserialize_optional_semantic_u64")]
    before_context: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_optional_semantic_u64")]
    after_context: Option<u64>,
    #[serde(default, deserialize_with = "deserialize_optional_semantic_u64")]
    context: Option<u64>,
}

impl ToolExecutor for SearchRepositoryTool {
    fn execute(self: Arc<Self>, invocation: ToolInvocation, context: ToolContext) -> ToolFuture {
        Box::pin(async move {
            context.check_cancelled()?;
            let args: SearchArgs = decode_arguments(&invocation)?;
            let advice = search_narrowing_advice(
                invocation
                    .exposure()
                    .map_or(invocation.identity().name(), |binding| {
                        binding.exposed_name()
                    })
                    .as_str(),
            );
            if args.list_directory.unwrap_or(false) {
                // A runner's workspace, and every workspace of a wasm32
                // host, is listed by its backend, never the host filesystem.
                if context.environment().is_remote() || cfg!(target_arch = "wasm32") {
                    return list_directory_on_backend(&context, &args, invocation.want_value())
                        .await;
                }
                return execute_list_directory(&context, &args, invocation.want_value());
            }
            if args.use_regex.unwrap_or(false) {
                return execute_regex_search(&context, &args, advice, invocation.want_value())
                    .await;
            }
            {
                let q: String = args
                    .query
                    .as_deref()
                    .or(args.filename_glob.as_deref())
                    .unwrap_or_default()
                    .chars()
                    .take(100)
                    .collect();
                let _ = context.progress().report(&q, None, None);
            }
            let match_cap = repository_match_cap(
                &args,
                if args.paths_only.unwrap_or(false) {
                    MAX_STANDARD_SEARCH_MATCHES
                } else {
                    STANDARD_SEARCH_MATCHES
                },
            );
            let limits = if args.paths_only.unwrap_or(false) {
                repository_query_limits(&args, MAX_STANDARD_SEARCH_MATCHES)?
            } else {
                repository_query_limits(&args, STANDARD_SEARCH_MATCHES)?
            };
            // A filename-glob listing ignores its query: its identity is the
            // glob under the searched root.
            let wanted_query = if !invocation.want_value() {
                None
            } else if args.paths_only.unwrap_or(false) {
                args.filename_glob
                    .as_deref()
                    .map(|glob| format!("{}/{glob}", args.path.display()))
            } else {
                args.query.clone()
            };
            let match_case = if args.case_sensitive.unwrap_or(false) {
                RepositoryMatchCase::Sensitive
            } else {
                RepositoryMatchCase::AsciiInsensitive
            };
            let pattern = if args.paths_only.unwrap_or(false) {
                if args.filename_glob.is_none() {
                    return Err(ToolRuntimeError::new(
                        ToolRuntimeErrorKind::InvalidArguments,
                        PLAKOUS_TOOL_SEARCH_REQUIRES_GLOB,
                    ));
                }
                None
            } else {
                Some(args.query.as_deref().ok_or_else(|| {
                    ToolRuntimeError::new(
                        ToolRuntimeErrorKind::InvalidArguments,
                        PLAKOUS_TOOL_SEARCH_REQUIRES_QUERY,
                    )
                })?)
            };
            let job_output = issued::search_issued(
                &context,
                &args.path,
                pattern,
                false,
                match_case,
                args.filename_glob.as_deref(),
                limits,
            )
            .await?;
            let result = if let Some(result) = job_output {
                result
            } else {
                let root = query_root(&context, &args.path)?;
                let query = if let Some(needle) = pattern {
                    let mut query =
                        RepositoryQuery::new(root, needle.as_bytes().to_vec(), match_case, limits)
                            .map_err(backend_runtime_error)?;
                    if let Some(glob) = args.filename_glob.clone() {
                        query = query.with_path_glob(glob).map_err(backend_runtime_error)?;
                    }
                    query
                } else {
                    let glob = args.filename_glob.clone().ok_or_else(|| {
                        ToolRuntimeError::new(
                            ToolRuntimeErrorKind::InvalidArguments,
                            PLAKOUS_TOOL_SEARCH_REQUIRES_GLOB,
                        )
                    })?;
                    RepositoryQuery::glob(root, glob, limits).map_err(backend_runtime_error)?
                };
                context
                    .environment()
                    .query_repository(query, operation_context(&context))
                    .await
                    .map_err(backend_runtime_error)?
            };
            context.check_cancelled()?;
            let stamp = generation_stamp_prefix(&context);
            let header = search_notes_header(
                &search_limit_notes(&result, match_cap, STANDARD_SEARCH_RESULT_BYTES - 1024),
                result.incomplete(),
                false,
                advice,
            );
            if args.paths_only.unwrap_or(false) {
                let offset = args
                    .offset
                    .and_then(|skip| usize::try_from(skip).ok())
                    .unwrap_or(0);
                let head_limit = args
                    .head_limit
                    .and_then(|limit| usize::try_from(limit).ok())
                    .unwrap_or(result.matches().len());
                let mut output = BoundedSearchResult::new(STANDARD_SEARCH_RESULT_BYTES);
                for matched in result.matches().iter().skip(offset).take(head_limit) {
                    writeln!(output, "{}", matched.path().to_string_lossy())
                        .map_err(|_| search_result_bound_error())?;
                }
                write_entries_skipped(&mut output, result.entries_skipped())?;
                let outcome =
                    ToolOutcome::success_text(format!("{stamp}{header}{}", output.finish()))?;
                return with_search_hits(
                    outcome,
                    wanted_query.as_deref(),
                    result.matches().iter().skip(offset).take(head_limit),
                    result.matches().len(),
                    result.incomplete(),
                );
            }
            let mut output = BoundedSearchResult::new(STANDARD_SEARCH_RESULT_BYTES);
            writeln!(
                output,
                "{stamp}{header}matches={} files_considered={} files_scanned={} bytes_scanned={} skipped_binary={} skipped_oversize={} incomplete={}",
                result.matches().len(),
                result.files_considered(),
                result.files_scanned(),
                result.bytes_scanned(),
                result.skipped_binary(),
                result.skipped_oversize(),
                result.incomplete(),
            )
            .map_err(|_| search_result_bound_error())?;
            write_entries_skipped(&mut output, result.entries_skipped())?;
            let match_limit = args
                .head_limit
                .and_then(|limit| usize::try_from(limit).ok())
                .unwrap_or(result.matches().len())
                .min(result.matches().len());
            for matched in result.matches().iter().take(match_limit) {
                let line = std::str::from_utf8(matched.bytes()).map_err(|error| {
                    ToolRuntimeError::from_sensitive_source(
                        ToolRuntimeErrorKind::Execution,
                        "repository query returned non-UTF-8 text",
                        &error,
                    )
                })?;
                writeln!(
                    output,
                    "{}:{}:{}:{}{}",
                    matched.path().to_string_lossy(),
                    matched.line(),
                    matched.column(),
                    line,
                    if matched.truncated() { " …" } else { "" },
                )
                .map_err(|_| search_result_bound_error())?;
            }
            let outcome = ToolOutcome::success_text(output.finish())?;
            with_search_hits(
                outcome,
                wanted_query.as_deref(),
                result.matches().iter().take(match_limit),
                result.matches().len(),
                result.incomplete(),
            )
        })
    }
}

fn repository_query_limits(
    args: &SearchArgs,
    default_match_cap: usize,
) -> Result<RepositoryQueryLimits, ToolRuntimeError> {
    let max_matches = repository_match_cap(args, default_match_cap);
    RepositoryQueryLimits::new(
        MAX_STANDARD_SEARCH_FILES,
        STANDARD_SEARCH_TREE_ENTRIES,
        STANDARD_SEARCH_FILE_BYTES,
        STANDARD_SEARCH_TOTAL_BYTES,
        max_matches,
        STANDARD_SEARCH_MATCH_BYTES,
        STANDARD_SEARCH_RESULT_BYTES - 1024,
    )
    .map_err(backend_runtime_error)
}

fn repository_match_cap(args: &SearchArgs, default_match_cap: usize) -> usize {
    let offset = args
        .offset
        .and_then(|skip| usize::try_from(skip).ok())
        .unwrap_or(0);
    let head = args
        .head_limit
        .and_then(|limit| usize::try_from(limit).ok())
        .unwrap_or(default_match_cap);
    // `head_limit`/`offset` cap printed rows. The walker must still collect
    // enough matches for the header and skip window; never shrink below the
    // standard search match cap just because the caller asked to print fewer.
    offset
        .saturating_add(head)
        .max(STANDARD_SEARCH_MATCHES)
        .clamp(1, MAX_STANDARD_SEARCH_MATCHES)
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests {
    mod context_read;
    use std::error::Error;

    use super::*;
    use plakous_model::SemanticJsonV1;

    #[test]
    fn search_args_decode_semantic_json_float_head_limit() -> Result<(), Box<dyn Error>> {
        let lowered = json!({
            "query": "needle",
            "path": ".",
            "case_sensitive": false,
            "filename_glob": "*.rs",
            "head_limit": 3_u64
        });
        let semantic = SemanticJsonV1::from_value(lowered)?;
        assert_eq!(semantic.value()["head_limit"].as_u64(), Some(3));
        assert_eq!(semantic.value()["head_limit"].as_f64(), Some(3.0));
        let args: SearchArgs = serde_json::from_value(semantic.value().as_ref().clone())?;
        assert_eq!(args.head_limit, Some(3));
        let uncapped: SearchArgs = serde_json::from_value(json!({
            "query": "needle",
            "path": ".",
            "case_sensitive": false
        }))?;
        assert_eq!(uncapped.head_limit, None);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The search pack.
// ---------------------------------------------------------------------------

/// Its own bound table and its own walker: bounded deterministic repository
/// search, directory listing, and every provider lowering of them.
#[derive(Clone, Copy, Debug, Default)]
pub struct SearchToolPack;

impl SearchToolPack {
    /// Registers repository listing for an explicitly enrolled SDK catalog.
    /// Existing search packs do not enroll this capability.
    ///
    /// # Errors
    ///
    /// Returns a definition or executor-identity error.
    pub fn list_entries_registration() -> Result<ToolRegistration, ToolRuntimeError> {
        standard_registration("list-entries", list_entries::ListEntriesTool::new())
    }
}

impl ToolPack for SearchToolPack {
    fn id(&self) -> &'static str {
        "plakous.search.v3"
    }

    fn registrations(&self) -> Result<Vec<ToolRegistration>, ToolRuntimeError> {
        Ok(vec![standard_registration(
            "search-repository",
            SearchRepositoryTool::new(),
        )?])
    }

    fn menu(&self, presentation: CodingPresentation) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
        search_menu(presentation)
    }

    fn pins(&self) -> &'static [PromptPin] {
        SEARCH_PROMPT_PINS
    }
}

fn search_menu(presentation: CodingPresentation) -> Result<Vec<MenuEntry>, ToolRuntimeError> {
    let search = tool_name(
        SEARCH_REPOSITORY_CAPABILITY_NAME,
        "canonical coding capability name is invalid",
    )?;
    Ok(match presentation {
        // Codex has no search tool; Claude and pi search through the shell.
        CodingPresentation::Codex | CodingPresentation::Claude | CodingPresentation::Pi => {
            Vec::new()
        }
        CodingPresentation::Grok => vec![
            MenuEntry::new(
                "grep",
                vec![MenuBinding::by_effect(search.clone())],
                MenuShape::Structured {
                    description: Arc::from(PLAKOUS_GROK_GREP_DESCRIPTION),
                    schema: object_schema(
                        json!({
                            "pattern": {"type": "string"},
                            "path": {"type": "string"},
                            "glob": {"type": "string"},
                            "-B": {"type": "integer"},
                            "-A": {"type": "integer"},
                            "-C": {"type": "integer"},
                            "-i": {"type": "boolean"},
                            "type": {"type": "string"},
                            "head_limit": {"type": "integer", "maximum": 4096}
                        }),
                        &["pattern"],
                    ),
                },
                ToolProjectionLoweringV2::GrokGrep,
            ),
            MenuEntry::new(
                "list_dir",
                vec![MenuBinding::by_effect(search)],
                MenuShape::Structured {
                    description: Arc::from(PLAKOUS_GROK_LIST_DIR_DESCRIPTION),
                    schema: object_schema(
                        json!({
                            "target_directory": {"type": "string"}
                        }),
                        &["target_directory"],
                    ),
                },
                ToolProjectionLoweringV2::GrokListDir,
            ),
        ],
    })
}

/// Every model-visible string the search pack owns.
static SEARCH_PROMPT_PINS: &[PromptPin] = &[
    PromptPin::new(
        "search.search_repository",
        PLAKOUS_TOOL_SEARCH_REPOSITORY_DESCRIPTION,
        "3dc9f1f582d9d1cd5a1b00f35cdaa90d15246d1f6c718baf2c09de85d18143e8",
    ),
    PromptPin::new(
        "search.grok.grep",
        PLAKOUS_GROK_GREP_DESCRIPTION,
        "6a3f1059486a13db2957e9be611a0fa79fdba7ca9f33baf26f169ff7fe64bda7",
    ),
    PromptPin::new(
        "search.grok.list_dir",
        PLAKOUS_GROK_LIST_DIR_DESCRIPTION,
        "a742b61debc2a5c82fa98a7f5fbe936386fcb60b26e8780d8e9258be2769384a",
    ),
];
