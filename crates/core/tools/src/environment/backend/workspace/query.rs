//! Repository query walk, glob retain, path list, and file scan.
//!
//! The walk lists each directory with `read_dir` and classifies every child
//! by its own type, without following links: symbolic links are never
//! walked, and sockets, fifos and devices are counted as skipped. A file is
//! scanned only when the file opened is still the one the walk saw.

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use super::super::text_search::{
    PathGlob, RepositoryLiteralMatcher, repository_row_bytes, utf8_prefix_len,
};
use super::super::workspace_types::compile_query_regex;
use super::super::{RepositoryQueryLimits, RepositoryQueryMatch, validate_path_bytes};
use super::{
    ExecutionBackendError, ExecutionWorkspace, FileObservation, OperationContext, RepositoryQuery,
    RepositoryQueryResult, RepositoryQueryStopReason, WorkspaceContentIdentity,
    check_workspace_control, io_error, locate, open_regular, workspace_error,
    workspace_path_not_found,
};

struct DiscoveredRepositoryFile {
    path: PathBuf,
    is_directory: bool,
    size: u64,
    observation: FileObservation,
}

#[derive(Default)]
struct Walk {
    files: Vec<DiscoveredRepositoryFile>,
    entries_skipped: usize,
    stop_reason: Option<RepositoryQueryStopReason>,
}

pub(super) fn query_repository(
    workspace: &ExecutionWorkspace,
    query: &RepositoryQuery,
    control: &OperationContext,
) -> Result<RepositoryQueryResult, ExecutionBackendError> {
    check_workspace_control(control)?;
    let limits = query.limits();
    // A glob with a literal leading directory prefix can only match beneath
    // that prefix, so the walk starts there instead of at the query root.
    // Every path is still named relative to the workspace root.
    let walk_root = match query
        .path_glob
        .as_deref()
        .filter(|_| query.list_depth.is_none())
        .and_then(glob_walk_prefix)
    {
        Some(prefix) => query.root().join(prefix),
        None => query.root().to_path_buf(),
    };
    let pruned = walk_root != query.root();
    let glob_matcher = query.path_glob.as_deref().map(PathGlob::new).transpose()?;
    let start = match locate(workspace, &walk_root) {
        Ok((_, Some(metadata))) => metadata,
        // A glob prefix that names nothing traversable matches nothing.
        Ok((_, None)) | Err(_) if pruned => return Ok(empty_repository_query_result(1)),
        Ok((_, None)) => {
            return Err(workspace_path_not_found(&walk_root).with_proven_no_effect(true));
        }
        Err(error) => return Err(error),
    };
    let root_ignores = ancestor_ignores(workspace, &walk_root);
    if query.list_depth.is_some() && is_ignored(&root_ignores, &walk_root, start.is_dir()) {
        return Ok(empty_repository_query_result(0));
    }
    if pruned {
        let mut cursor = query.root().to_path_buf();
        let tail = walk_root.strip_prefix(query.root()).unwrap_or(&walk_root);
        let components: Vec<_> = tail.components().collect();
        for (index, component) in components.iter().enumerate() {
            cursor.push(component);
            let is_dir = index + 1 < components.len() || start.is_dir();
            if is_ignored(&root_ignores, &cursor, is_dir) {
                return Ok(empty_repository_query_result(0));
            }
        }
    }
    let mut walk = Walk::default();
    if start.is_file() {
        walk.files.push(DiscoveredRepositoryFile {
            path: walk_root,
            is_directory: false,
            size: start.len(),
            observation: FileObservation::capture(&start),
        });
    } else if start.is_dir() {
        walk_directories(
            workspace,
            control,
            query,
            glob_matcher.as_ref(),
            walk_root,
            root_ignores,
            &mut walk,
        )?;
    } else if pruned {
        return Ok(empty_repository_query_result(1));
    } else {
        return Err(workspace_error(
            "repository query root is not a regular file or directory",
        ));
    }
    let Walk {
        mut files,
        entries_skipped,
        mut stop_reason,
    } = walk;
    files.sort_by(|left, right| left.path.cmp(&right.path));
    if let Some(matcher) = glob_matcher.as_ref() {
        files.retain(|entry| matches_query_glob(query, matcher, &entry.path));
    }
    let files_considered = files.len().min(limits.max_files);
    if files.len() > files_considered {
        stop_reason = Some(RepositoryQueryStopReason::Files);
    }
    if query.list_only {
        return list_repository_query_paths(
            control,
            query,
            files,
            files_considered,
            entries_skipped,
            stop_reason,
        );
    }
    scan_repository_query_files(
        workspace,
        query,
        control,
        limits,
        files,
        files_considered,
        entries_skipped,
        stop_reason,
    )
}

fn matches_query_glob(query: &RepositoryQuery, matcher: &PathGlob, relative: &Path) -> bool {
    // A file root is matched by its own path; anything beneath a
    // directory root by its path relative to that root.
    let within = relative
        .strip_prefix(query.root())
        .ok()
        .filter(|within| !within.as_os_str().is_empty())
        .unwrap_or(relative);
    matcher.matches(within)
}

fn walk_directories(
    workspace: &ExecutionWorkspace,
    control: &OperationContext,
    query: &RepositoryQuery,
    glob_matcher: Option<&PathGlob>,
    start: PathBuf,
    start_ignores: IgnoreChain,
    walk: &mut Walk,
) -> Result<(), ExecutionBackendError> {
    let limits = query.limits();
    let mut pending = BTreeMap::from([(start, start_ignores)]);
    let mut tree_entries = 0_usize;
    while let Some((directory_path, parent_ignores)) = pending.pop_first() {
        check_workspace_control(control)?;
        let directory = workspace.root().join(&directory_path);
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => {
                walk.entries_skipped += 1;
                continue;
            }
        };
        let ignores = directory_ignores(&directory, &directory_path, &parent_ignores);
        let mut children = Vec::new();
        for entry in entries {
            check_workspace_control(control)?;
            if tree_entries == limits.max_tree_entries {
                walk.stop_reason = Some(RepositoryQueryStopReason::TreeEntries);
                break;
            }
            tree_entries += 1;
            let Ok(entry) = entry else {
                walk.entries_skipped += 1;
                continue;
            };
            let name = entry.file_name();
            // Version-control metadata is never repository content. Other
            // dot entries (`.github`, `.cargo`) are walked unless ignored.
            let bytes = name.as_encoded_bytes();
            if bytes.eq_ignore_ascii_case(b".git") || bytes.eq_ignore_ascii_case(b".jj") {
                continue;
            }
            let Ok(file_type) = entry.file_type() else {
                walk.entries_skipped += 1;
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            if !file_type.is_dir() && !file_type.is_file() {
                walk.entries_skipped += 1;
                continue;
            }
            let relative = directory_path.join(&name);
            if is_ignored(&ignores, &relative, file_type.is_dir()) {
                continue;
            }
            children.push((relative, entry, file_type.is_dir()));
        }
        if walk.stop_reason.is_some() {
            break;
        }
        children.sort_by(|left, right| left.0.cmp(&right.0));
        for (relative, entry, is_directory) in children {
            check_workspace_control(control)?;
            if validate_path_bytes(&relative).is_err() {
                walk.entries_skipped += 1;
                continue;
            }
            // A file whose path cannot match the glob is never inspected.
            if !is_directory
                && glob_matcher
                    .is_some_and(|matcher| !matches_query_glob(query, matcher, &relative))
            {
                continue;
            }
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => {
                    walk.entries_skipped += 1;
                    continue;
                }
            };
            if is_directory {
                if let Some(depth) = query.list_depth {
                    if glob_matcher
                        .is_none_or(|matcher| matches_query_glob(query, matcher, &relative))
                    {
                        walk.files.push(DiscoveredRepositoryFile {
                            path: relative.clone(),
                            is_directory: true,
                            size: 0,
                            observation: FileObservation::capture(&metadata),
                        });
                    }
                    let level = relative
                        .strip_prefix(query.root())
                        .map_or(usize::MAX, |path| path.components().count());
                    if level >= depth {
                        continue;
                    }
                }
                pending.insert(relative, Arc::clone(&ignores));
            } else if glob_matcher
                .is_none_or(|matcher| matches_query_glob(query, matcher, &relative))
            {
                walk.files.push(DiscoveredRepositoryFile {
                    path: relative,
                    is_directory: false,
                    size: metadata.len(),
                    observation: FileObservation::capture(&metadata),
                });
            }
        }
    }
    Ok(())
}

/// One admitted repository-query file as read for scanning.
#[derive(Debug, Eq, PartialEq)]
enum QueryFileRead {
    /// The file changed since the walk observed it, or while it was read.
    Changed,
    /// The file is over the per-file bound.
    Oversize,
    /// The whole file, up to one byte over the per-file bound.
    Bytes(Vec<u8>),
}

/// Reads one admitted file unless it no longer matches its walk observation or
/// changes while being read. A file that is being written to is skipped, not
/// fatal to the query; mutation preflight keeps the hard conflict.
fn read_unchanged_query_file(
    file: &mut fs::File,
    discovered: FileObservation,
    max_file_bytes: u64,
) -> Result<QueryFileRead, ExecutionBackendError> {
    let observe = |file: &fs::File| {
        file.metadata()
            .map(|metadata| FileObservation::capture(&metadata))
            .map_err(|_| io_error("repository query file metadata failed"))
    };
    let opened = observe(file)?;
    if opened != discovered {
        return Ok(QueryFileRead::Changed);
    }
    if opened.length > max_file_bytes {
        return Ok(QueryFileRead::Oversize);
    }
    let mut bytes = Vec::with_capacity(usize::try_from(opened.length).unwrap_or(0));
    Read::by_ref(file)
        .take(max_file_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| io_error("repository query file read failed"))?;
    if observe(file)? != opened {
        return Ok(QueryFileRead::Changed);
    }
    Ok(QueryFileRead::Bytes(bytes))
}

/// Builds the result of a walk that surveyed nothing.
fn empty_repository_query_result(entries_skipped: usize) -> RepositoryQueryResult {
    RepositoryQueryResult {
        matches: Arc::from([]),
        files_considered: 0,
        files_scanned: 0,
        bytes_scanned: 0,
        skipped_binary: 0,
        skipped_oversize: 0,
        skipped_changed: 0,
        entries_skipped,
        lossy_lines: 0,
        stop_reason: None,
    }
}

/// Returns the literal leading directory prefix every path matching `pattern`
/// must have, when the pattern has one.
///
/// A pattern with no `/` also matches a bare file name at any depth, so it
/// never yields a prefix. Brace alternatives contribute only the prefix they
/// all share.
fn glob_walk_prefix(pattern: &str) -> Option<PathBuf> {
    let mut expansions = expand_glob_braces(pattern).into_iter();
    let mut prefix = literal_directory_prefix(&expansions.next()?);
    for expansion in expansions {
        prefix = shared_path_prefix(&prefix, &literal_directory_prefix(&expansion));
    }
    (!prefix.as_os_str().is_empty()).then_some(prefix)
}

/// Returns the longest leading run of components two paths share.
fn shared_path_prefix(left: &Path, right: &Path) -> PathBuf {
    left.components()
        .zip(right.components())
        .take_while(|(left, right)| left == right)
        .map(|(component, _)| component)
        .collect()
}

/// Returns the leading wildcard-free directory components of one glob.
fn literal_directory_prefix(pattern: &str) -> PathBuf {
    let mut prefix = PathBuf::new();
    let mut components = pattern.split('/').peekable();
    while let Some(component) = components.next() {
        // The last component names files, never a directory to descend into.
        if components.peek().is_none()
            || component.is_empty()
            || component == "."
            || component == ".."
            || component.starts_with('.')
            || component.contains(['*', '?', '[', ']', '{', '}'])
        {
            break;
        }
        prefix.push(component);
    }
    prefix
}

fn expand_glob_braces(pattern: &str) -> Vec<String> {
    let Some(start) = pattern.find('{') else {
        return vec![pattern.to_owned()];
    };
    let Some(end_rel) = pattern[start + 1..].find('}') else {
        return vec![pattern.to_owned()];
    };
    let end = start + 1 + end_rel;
    let inner = &pattern[start + 1..end];
    if inner.is_empty() || inner.contains('{') || inner.contains('/') {
        return vec![pattern.to_owned()];
    }
    let prefix = &pattern[..start];
    let suffix = &pattern[end + 1..];
    inner
        .split(',')
        .map(|alt| format!("{prefix}{alt}{suffix}"))
        .collect()
}

/// The `.gitignore`-style rules in force in one directory: every ancestor's
/// rules, deepest last.
type IgnoreChain = Arc<[Arc<ignore::gitignore::Gitignore>]>;

/// Whether the deepest rule that speaks about `path` ignores it. A deeper
/// `!pattern` re-includes what a shallower rule excluded.
fn is_ignored(chain: &IgnoreChain, path: &Path, is_directory: bool) -> bool {
    for rules in chain.iter().rev() {
        match rules.matched(path, is_directory) {
            ignore::Match::Ignore(_) => return true,
            ignore::Match::Whitelist(_) => return false,
            ignore::Match::None => {}
        }
    }
    false
}

/// Builds one directory's rules from its `.gitignore` and `.ignore`.
fn directory_ignores(directory: &Path, relative: &Path, parent: &IgnoreChain) -> IgnoreChain {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(relative);
    let mut any = false;
    for name in [".gitignore", ".ignore"] {
        any |= add_ignore_file(&mut builder, &directory.join(name));
    }
    extend_chain(parent, any.then(|| builder.build().ok()).flatten())
}

/// The rules of every directory from the workspace root down to `walk_root`,
/// plus the repository's `.git/info/exclude`, so a search that starts in a
/// subdirectory still honours the root `.gitignore`.
fn ancestor_ignores(workspace: &ExecutionWorkspace, walk_root: &Path) -> IgnoreChain {
    let mut chain: IgnoreChain = Arc::from([]);
    if let Ok((exclude, Some(_))) = locate(workspace, Path::new(".git/info/exclude")) {
        let mut builder = ignore::gitignore::GitignoreBuilder::new("");
        if add_ignore_file(&mut builder, &exclude) {
            chain = extend_chain(&chain, builder.build().ok());
        }
    }
    let mut ancestor = PathBuf::new();
    for component in walk_root.components() {
        if let Component::Normal(name) = component {
            chain = directory_ignores(&workspace.root().join(&ancestor), &ancestor, &chain);
            ancestor.push(name);
        }
    }
    chain
}

fn extend_chain(parent: &IgnoreChain, rules: Option<ignore::gitignore::Gitignore>) -> IgnoreChain {
    match rules.filter(|rules| !rules.is_empty()) {
        Some(rules) => parent
            .iter()
            .cloned()
            .chain(std::iter::once(Arc::new(rules)))
            .collect(),
        None => Arc::clone(parent),
    }
}

/// Adds one ignore file's lines; a missing, linked, unreadable or oversized
/// file contributes nothing.
fn add_ignore_file(builder: &mut ignore::gitignore::GitignoreBuilder, path: &Path) -> bool {
    const MAX_IGNORE_FILE_BYTES: u64 = 1_048_576;
    let Ok(file) = open_regular(path) else {
        return false;
    };
    if !file
        .metadata()
        .is_ok_and(|metadata| metadata.len() <= MAX_IGNORE_FILE_BYTES)
    {
        return false;
    }
    let mut text = String::new();
    if file
        .take(MAX_IGNORE_FILE_BYTES)
        .read_to_string(&mut text)
        .is_err()
    {
        return false;
    }
    let mut added = false;
    for line in text.lines() {
        added |= builder.add_line(None, line).is_ok();
    }
    added
}

fn list_repository_query_paths(
    control: &OperationContext,
    query: &RepositoryQuery,
    files: Vec<DiscoveredRepositoryFile>,
    files_considered: usize,
    entries_skipped: usize,
    mut stop_reason: Option<RepositoryQueryStopReason>,
) -> Result<RepositoryQueryResult, ExecutionBackendError> {
    let mut matches = Vec::new();
    let limits = query.limits();
    let empty = WorkspaceContentIdentity::from_bytes(&[])?;
    let mut result_bytes = 0_usize;
    for entry in files.into_iter().take(files_considered) {
        check_workspace_control(control)?;
        if matches.len() == limits.max_matches {
            stop_reason = Some(RepositoryQueryStopReason::Matches);
            break;
        }
        let is_directory = entry.is_directory;
        let entry_size = if is_directory { 0 } else { entry.size };
        let relative = entry.path;
        if query.list_depth.is_some() {
            // Match the SDK's lossy JSON encoding, including escapes and separators.
            let row_bytes = serde_json::json!({
                "path":relative.to_string_lossy(),
                "kind":if is_directory { "directory" } else { "file" }
            })
            .to_string()
            .len()
            .saturating_add(1);
            if row_bytes > limits.max_result_bytes.saturating_sub(result_bytes) {
                stop_reason = Some(RepositoryQueryStopReason::ResultBytes);
                break;
            }
            result_bytes = result_bytes.saturating_add(row_bytes);
        }
        matches.push(RepositoryQueryMatch {
            is_directory,
            entry_size,
            path: relative,
            line: 1,
            column: 1,
            bytes: Arc::from([]),
            truncated: false,
            content: empty,
        });
    }
    Ok(RepositoryQueryResult {
        matches: matches.into(),
        files_considered,
        files_scanned: 0,
        bytes_scanned: 0,
        skipped_binary: 0,
        skipped_oversize: 0,
        skipped_changed: 0,
        entries_skipped,
        lossy_lines: 0,
        stop_reason,
    })
}

fn scan_repository_query_files(
    workspace: &ExecutionWorkspace,
    query: &RepositoryQuery,
    control: &OperationContext,
    limits: RepositoryQueryLimits,
    files: Vec<DiscoveredRepositoryFile>,
    files_considered: usize,
    mut entries_skipped: usize,
    mut stop_reason: Option<RepositoryQueryStopReason>,
) -> Result<RepositoryQueryResult, ExecutionBackendError> {
    let mut matches = Vec::new();
    let mut files_scanned = 0_usize;
    let mut bytes_scanned = 0_u64;
    let mut skipped_binary = 0_usize;
    let mut skipped_oversize = 0_usize;
    let mut skipped_changed = 0_usize;
    let mut result_bytes = format!("matches={} incomplete=true\n", limits.max_matches).len();
    let pattern = RepositoryLiteralMatcher::new(query.literal(), query.match_case());
    let regex = query
        .regex
        .as_deref()
        .map(|pattern| compile_query_regex(pattern, query.match_case()))
        .transpose()?;
    'files: for entry in files.into_iter().take(files_considered) {
        let relative = entry.path;
        check_workspace_control(control)?;
        if entry.size > limits.max_file_bytes {
            skipped_oversize = skipped_oversize.saturating_add(1);
            continue;
        }
        if entry.size > limits.max_total_bytes.saturating_sub(bytes_scanned) {
            stop_reason = Some(RepositoryQueryStopReason::ScannedBytes);
            break;
        }
        // Any open failure but a permission refusal means the entry changed
        // since the walk saw it.
        let mut file = match open_regular(&workspace.root().join(&relative)) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                entries_skipped = entries_skipped.saturating_add(1);
                continue;
            }
            Err(_) => {
                skipped_changed = skipped_changed.saturating_add(1);
                continue;
            }
        };
        let bytes =
            match read_unchanged_query_file(&mut file, entry.observation, limits.max_file_bytes)? {
                QueryFileRead::Changed => {
                    skipped_changed = skipped_changed.saturating_add(1);
                    continue;
                }
                QueryFileRead::Oversize => {
                    skipped_oversize = skipped_oversize.saturating_add(1);
                    continue;
                }
                QueryFileRead::Bytes(bytes) => bytes,
            };
        drop(file);
        let observed = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if observed > limits.max_file_bytes {
            skipped_oversize = skipped_oversize.saturating_add(1);
            continue;
        }
        if observed > limits.max_total_bytes.saturating_sub(bytes_scanned) {
            stop_reason = Some(RepositoryQueryStopReason::ScannedBytes);
            break;
        }
        bytes_scanned = bytes_scanned.saturating_add(observed);
        files_scanned = files_scanned.saturating_add(1);
        if bytes.contains(&0) || std::str::from_utf8(&bytes).is_err() {
            skipped_binary = skipped_binary.saturating_add(1);
            continue;
        }
        let content = WorkspaceContentIdentity::from_bytes(&bytes)?;
        let mut line_number = 1_u64;
        let mut line_start = 0_usize;
        while line_start <= bytes.len() {
            let line_end = bytes[line_start..]
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(bytes.len(), |offset| line_start.saturating_add(offset));
            let line = &bytes[line_start..line_end];
            // A regular expression reports a line once, as grep does; a
            // literal reports every non-overlapping occurrence.
            let mut columns = Vec::new();
            if let Some(regex) = regex.as_ref() {
                if let Some(found) = regex.find(line) {
                    columns.push(found.start());
                }
            } else {
                let mut prefix_len = 0_usize;
                for (index, byte) in line.iter().copied().enumerate() {
                    if index.is_multiple_of(65_536) {
                        check_workspace_control(control)?;
                    }
                    while prefix_len > 0 && !pattern.matches(byte, prefix_len) {
                        prefix_len = pattern.failure[prefix_len - 1];
                    }
                    if pattern.matches(byte, prefix_len) {
                        prefix_len = prefix_len.saturating_add(1);
                    }
                    if prefix_len == pattern.needle.len() {
                        columns.push(index.saturating_add(1).saturating_sub(pattern.needle.len()));
                        prefix_len = 0;
                    }
                }
            }
            for column in columns {
                let retained = utf8_prefix_len(line, line.len().min(limits.max_match_bytes));
                let truncated = retained < line.len();
                let row_bytes =
                    repository_row_bytes(&relative, line_number, column, retained, truncated);
                if matches.len() == limits.max_matches
                    || row_bytes > limits.max_result_bytes.saturating_sub(result_bytes)
                {
                    stop_reason = Some(if matches.len() == limits.max_matches {
                        RepositoryQueryStopReason::Matches
                    } else {
                        RepositoryQueryStopReason::ResultBytes
                    });
                    break 'files;
                }
                matches.push(RepositoryQueryMatch {
                    entry_size: 0,
                    is_directory: false,
                    path: relative.clone(),
                    line: line_number,
                    column: u64::try_from(column.saturating_add(1)).unwrap_or(u64::MAX),
                    bytes: line[..retained].to_vec().into(),
                    truncated,
                    content,
                });
                result_bytes = result_bytes.saturating_add(row_bytes);
            }
            if line_end == bytes.len() {
                break;
            }
            line_start = line_end.saturating_add(1);
            line_number = line_number.saturating_add(1);
        }
    }
    Ok(RepositoryQueryResult {
        matches: matches.into(),
        files_considered,
        files_scanned,
        bytes_scanned,
        skipped_binary,
        skipped_oversize,
        skipped_changed,
        entries_skipped,
        lossy_lines: 0,
        stop_reason,
    })
}

#[cfg(test)]
#[allow(clippy::expect_used, reason = "unit tests may assert with expect")]
mod tests {
    use super::{
        FileObservation, PathBuf, QueryFileRead, glob_walk_prefix, literal_directory_prefix,
        read_unchanged_query_file, shared_path_prefix,
    };
    use std::fs;
    use std::io::Write as _;
    use std::path::Path;

    #[test]
    fn a_glob_prefix_is_its_leading_wildcard_free_directories() {
        assert_eq!(
            glob_walk_prefix("docs/spec/*.md"),
            Some(PathBuf::from("docs/spec"))
        );
        assert_eq!(glob_walk_prefix("docs/**"), Some(PathBuf::from("docs")));
        assert_eq!(glob_walk_prefix("src/lib.rs"), Some(PathBuf::from("src")));
        assert_eq!(
            glob_walk_prefix("docs/{spec,guide}/*.md"),
            Some(PathBuf::from("docs"))
        );
        // A pattern without `/` also matches a bare file name at any depth.
        assert_eq!(glob_walk_prefix("*.md"), None);
        assert_eq!(glob_walk_prefix("**/*.rs"), None);
        assert_eq!(glob_walk_prefix("/etc/*.conf"), None);
        assert_eq!(glob_walk_prefix("../outside/*.md"), None);
        assert_eq!(glob_walk_prefix(".git/*"), None);
        // Brace alternatives contribute only what they all share.
        assert_eq!(glob_walk_prefix("{docs,src}/a/*.md"), None);
        assert_eq!(
            glob_walk_prefix("docs/spec/{a,b}/*.md"),
            Some(PathBuf::from("docs/spec"))
        );
        assert_eq!(literal_directory_prefix("a.md"), PathBuf::new());
        assert_eq!(
            shared_path_prefix(Path::new("a/b/c"), Path::new("a/b/d")),
            PathBuf::from("a/b")
        );
    }

    #[test]
    fn a_file_appended_after_the_walk_is_skipped_not_fatal() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("server.log");
        fs::write(&path, b"started\n").expect("write log");
        let mut file = fs::File::open(&path).expect("open log");
        let discovered = FileObservation::capture(&file.metadata().expect("metadata"));
        fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .and_then(|mut writer| writer.write_all(b"request served\n"))
            .expect("append log");
        assert_eq!(
            read_unchanged_query_file(&mut file, discovered, 1024).expect("read"),
            QueryFileRead::Changed
        );

        let mut file = fs::File::open(&path).expect("reopen log");
        let discovered = FileObservation::capture(&file.metadata().expect("metadata"));
        assert_eq!(
            read_unchanged_query_file(&mut file, discovered, 1024).expect("read"),
            QueryFileRead::Bytes(b"started\nrequest served\n".to_vec())
        );
        let mut file = fs::File::open(&path).expect("reopen log");
        assert_eq!(
            read_unchanged_query_file(&mut file, discovered, 4).expect("read"),
            QueryFileRead::Oversize
        );
    }
}
