//! Git CLI snapshots, adopts, excludes, and worktree registration.

use std::io::{BufRead as _, BufReader, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::process::{Command, Output};

use rustix::fs::{Mode, OFlags};

use super::{
    AdoptFailure, AdoptLanding, AdoptRequest, ChangeKind, ChangedPath, ConflictPath, Path,
    VcsError, VcsErrorKind, VcsSnapshot, create_private, mint_error, private_scratch, seed_private,
    wait_bounded_while,
};

/// Ceiling on a `git` read: status, rev-parse, counts, name lists.
pub(super) const GIT_QUERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Ceiling on a `git` step that mints, seals, adopts, or unmints a copy.
pub(super) const GIT_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Runs `command` to completion or to `timeout`, whichever comes first. A
/// `git` that stalls (a lock, a credential prompt, a hung filesystem) fails
/// with `TimedOut` instead of holding the seal, adopt, or mint forever.
///
/// Output goes to scratch files, as the mint hook's does: nothing the command
/// leaves running can hold a pipe this process must drain.
pub(super) fn output_within(
    command: Command,
    timeout: std::time::Duration,
) -> std::io::Result<Output> {
    capture_output(command, timeout, None, usize::MAX)
}

/// Files instead of pipes keep a surviving descendant from pinning the caller
/// on stdin or an output drain. Bound both the wait and the final reads.
pub(crate) fn capture_output(
    command: Command,
    timeout: std::time::Duration,
    input: Option<&[u8]>,
    limit: usize,
) -> std::io::Result<Output> {
    capture_tracked(command, timeout, input, limit, &mut false)
}

fn capture_tracked(
    mut command: Command,
    timeout: std::time::Duration,
    input: Option<&[u8]>,
    limit: usize,
    started: &mut bool,
) -> std::io::Result<Output> {
    use std::fs::File;
    use std::io::{Error, ErrorKind, Write as _};
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;

    let scratch = private_scratch()?;
    let stdout = scratch.path().join("stdout");
    let stderr = scratch.path().join("stderr");
    let stdin = if let Some(bytes) = input {
        let path = scratch.path().join("stdin");
        create_private(&path)?.write_all(bytes)?;
        Stdio::from(File::open(path)?)
    } else {
        Stdio::null()
    };
    let mut child = command
        .stdin(stdin)
        .stdout(create_private(&stdout)?)
        .stderr(create_private(&stderr)?)
        .process_group(0)
        .spawn()?;
    *started = true;
    let within_limit = || {
        limit == usize::MAX
            || [&stdout, &stderr]
                .iter()
                .all(|path| std::fs::metadata(path).is_ok_and(|meta| meta.len() <= limit as u64))
    };
    let exceeded = || Error::other("VCS output exceeds limit");
    let Some(status) = wait_bounded_while(&mut child, timeout, within_limit)? else {
        if !within_limit() {
            return Err(exceeded());
        }
        return Err(Error::new(
            ErrorKind::TimedOut,
            format!("VCS command exceeded {}s and was killed", timeout.as_secs()),
        ));
    };
    let read = |path: &Path| {
        let mut bytes = Vec::new();
        File::open(path)?
            .take(limit.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(exceeded());
        }
        Ok(bytes)
    };
    Ok(Output {
        status,
        stdout: read(&stdout)?,
        stderr: read(&stderr)?,
    })
}

/// Whether `git worktree list` still names `path`. Git records the real
/// path, so a missing directory is also compared through the real path of its
/// deepest existing ancestor.
pub(super) fn git_worktree_registered(launch: &Path, path: &Path) -> Result<bool, VcsError> {
    git_worktree_registered_within(launch, path, GIT_WRITE_TIMEOUT)
}

/// [`git_worktree_registered`] bounded by an explicit remaining timeout budget.
pub(super) fn git_worktree_registered_within(
    launch: &Path,
    path: &Path,
    timeout: std::time::Duration,
) -> Result<bool, VcsError> {
    let listed = git_run_within(launch, &["worktree", "list", "--porcelain", "-z"], timeout)
        .ok()
        .filter(|output| output.status.success())
        .ok_or_else(|| {
            VcsError::new(
                VcsErrorKind::RecoveryRequired,
                "Git worktree registrations could not be listed",
            )
        })?;
    let mut spellings = vec![path.to_path_buf()];
    if let Some(real) = path.ancestors().find_map(|ancestor| {
        let real = ancestor.canonicalize().ok()?;
        Some(real.join(path.strip_prefix(ancestor).ok()?))
    }) {
        spellings.push(real);
    }
    Ok(listed.stdout.split(|byte| *byte == 0).any(|field| {
        spellings
            .iter()
            .any(|spelling| field == format!("worktree {}", spelling.display()).as_bytes())
    }))
}

/// The one `git` constructor in the workspace module; every call builds on it.
///
/// Repository-controlled code never runs inside Plak's own git steps: the
/// inherited `GIT_*` steering variables are dropped (a caller re-adds only the
/// ones it sets deliberately), hooks resolve under `/dev/null` and so never exist,
/// fsmonitor, ext protocol, external diff, credential helpers, and ssh helpers
/// are disabled, and auto-gc/pagers are off. Repositories configuring clean,
/// smudge, or process filters (such as Git LFS or git-crypt) are refused before
/// snapshot, mint, or adopt rather than silently blanking their filters.
/// `git` never prompts: no terminal prompt and no askpass helper, so a remote
/// or credential question fails instead of waiting for input nobody can give.
pub(super) fn git_command(cwd: &Path) -> Command {
    let mut command = Command::new("git");
    strip_git_environment(&mut command);
    command
        .current_dir(cwd)
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "submodule.recurse=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "protocol.ext.allow=never",
            "-c",
            "core.pager=cat",
            "-c",
            "gc.auto=0",
            "-c",
            "diff.external=",
            "-c",
            "core.sshCommand=false",
            "-c",
            "credential.helper=",
        ])
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "");
    // Without this, an unconfigured identity makes git resolve the host's
    // FQDN for every reflog entry; musl's resolver waits out its full timeout
    // when there is no network. Configured `user.email` still takes precedence.
    if std::env::var_os("EMAIL").is_none() {
        command.env("EMAIL", FALLBACK_EMAIL);
    }
    command
}

/// Refuses snapshot, mint, and adopt in repositories with configured clean,
/// smudge, or process filters (including Git LFS, `git-crypt`, and custom
/// repo-configured filter drivers) without executing any filter.
///
/// Blanking filters silently would corrupt LFS pointers or store `git-crypt`
/// plaintext in snapshot commits; executing repo-configured filters would run
/// repository-controlled code. Refusal preserves both integrity and safety.
pub(super) fn reject_configured_git_filters(
    path: &Path,
    tree_ref: Option<&str>,
) -> Result<(), VcsError> {
    check_attribute_git_version(path)?;
    let ambient_drivers = reject_config_filter_drivers(path)?;
    let root = inspect_filter_attributes(path, ambient_drivers)?;
    for rev in ["HEAD"].into_iter().chain(tree_ref) {
        scan_tree_gitattributes(&root, rev)?;
    }
    Ok(())
}

// Status and divergence do not publish possibly bypassed filter output. If no
// driver is configured, reading them cannot execute a filter at all.
pub(super) fn reject_observed_git_filters(path: &Path) -> Result<(), VcsError> {
    check_attribute_git_version(path)?;
    if reject_config_filter_drivers(path)? {
        inspect_filter_attributes(path, true)?;
    }
    Ok(())
}

fn check_attribute_git_version(path: &Path) -> Result<(), VcsError> {
    let output = attribute_query(path, &["--version"], GIT_QUERY_TIMEOUT)?;
    let version = String::from_utf8_lossy(&output.stdout);
    let supported = version.strip_prefix("git version ").is_some_and(|version| {
        let mut parts = version.trim_end().split('.');
        let mut number = || parts.next().and_then(|part| part.parse::<u32>().ok());
        matches!((number(), number()), (Some(major), Some(minor)) if (major, minor) >= (2, 44))
    });
    if !supported {
        return Err(VcsError::mint_unavailable(
            "Git attribute inspection requires Git 2.44 or later",
        ));
    }
    Ok(())
}

fn inspect_filter_attributes(
    path: &Path,
    ambient_drivers: bool,
) -> Result<std::path::PathBuf, VcsError> {
    let toplevel = git_attribute_path(path, &["rev-parse", "--show-toplevel"])?;
    if ambient_drivers {
        for source in ["GIT_ATTR_GLOBAL", "GIT_ATTR_SYSTEM"] {
            let name = git_attribute_path(&toplevel, &["var", source])?;
            scan_attributes_file(source, &toplevel.join(name), false)?;
        }
    }
    reject_attribute_filters(&toplevel)?;
    Ok(toplevel)
}

pub(super) fn require_copy_root(path: &Path) -> Result<(), VcsError> {
    let root = git_attribute_path(path, &["rev-parse", "--show-toplevel"])?;
    if path.is_symlink() || path.canonicalize().ok().as_ref() != Some(&root) {
        return Err(VcsError::seal_failed("copy is not a Git worktree root"));
    }
    Ok(())
}

fn git_attribute_path(path: &Path, args: &[&str]) -> Result<std::path::PathBuf, VcsError> {
    let result = attribute_query(path, args, GIT_QUERY_TIMEOUT)?;
    let name = result.stdout.strip_suffix(b"\n").unwrap_or(&result.stdout);
    if name.is_empty() {
        return Err(VcsError::mint_unavailable(
            "could not resolve git attribute source",
        ));
    }
    Ok(std::ffi::OsStr::from_bytes(name).into())
}

fn reject_config_filter_drivers(path: &Path) -> Result<bool, VcsError> {
    let output = git_query(
        path,
        &[
            "config",
            "--includes",
            "--show-scope",
            "--null",
            "--get-regexp",
            r"^(filter\..*\.(clean|smudge|process)|attr\.tree)$",
        ],
    )
    .map_err(|_| VcsError::mint_unavailable("could not inspect git filter configuration"))?;
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    if !output.status.success() {
        return Err(VcsError::mint_unavailable(
            "could not inspect repository git filter configuration",
        ));
    }
    let mut fields = output
        .stdout
        .strip_suffix(&[0])
        .unwrap_or(&output.stdout)
        .split(|byte| *byte == 0);
    let mut ambient = false;
    while let Some(scope) = fields.next() {
        let entry = fields.next().ok_or_else(|| {
            VcsError::mint_unavailable("could not parse git filter configuration")
        })?;
        let (key_bytes, value_bytes) = match entry.iter().position(|byte| *byte == b'\n') {
            Some(pos) => (&entry[..pos], &entry[pos + 1..]),
            None => (entry, &[][..]),
        };
        if key_bytes == b"attr.tree" {
            return Err(VcsError::mint_unavailable(
                "git attr.tree selects an uninspected attribute source",
            ));
        }
        let value = String::from_utf8_lossy(value_bytes);
        if value.trim().is_empty() {
            continue;
        }
        if matches!(scope, b"global" | b"system") {
            ambient = true;
            continue;
        }
        let key = String::from_utf8_lossy(key_bytes);
        return Err(VcsError::mint_unavailable(format!(
            "git repository configures clean/smudge/process filter `{key}`; \
             plak refuses snapshot, mint, and adopt in filtered repositories \
             (such as git-lfs or git-crypt) rather than executing or bypassing filters"
        )));
    }
    Ok(ambient)
}

fn reject_attribute_filters(toplevel: &Path) -> Result<(), VcsError> {
    let common = git_attribute_path(
        toplevel,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    scan_attributes_file("info/attributes", &common.join("info/attributes"), false)?;
    let attr = git_query(
        toplevel,
        &[
            "config",
            "--includes",
            "--path",
            "--null",
            "--get",
            "core.attributesFile",
        ],
    )
    .map_err(|_| VcsError::mint_unavailable("could not inspect core.attributesFile"))?;
    match attr.status.code() {
        Some(0) => {
            let name = attr.stdout.strip_suffix(&[0]).unwrap_or(&attr.stdout);
            if !name.is_empty() {
                scan_attributes_file(
                    "core.attributesFile",
                    &toplevel.join(std::ffi::OsStr::from_bytes(name)),
                    false,
                )?;
            }
        }
        Some(1) => {}
        _ => {
            return Err(VcsError::mint_unavailable(
                "could not inspect core.attributesFile",
            ));
        }
    }
    let mut directories = std::collections::HashSet::new();
    // A file can be ignored itself but still govern eligible files in its directory.
    scan_attributes_file(".gitattributes", &toplevel.join(".gitattributes"), true)?;
    stream_attribute_entries(
        toplevel,
        &[
            "ls-files",
            "--cached",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        |entry, _| {
            let rel = Path::new(std::ffi::OsStr::from_bytes(
                entry.strip_suffix(b"/").unwrap_or(entry),
            ));
            for parent in rel
                .ancestors()
                .skip(1)
                .filter(|path| !path.as_os_str().is_empty())
            {
                if directories.contains(parent) {
                    break;
                }
                if directories.len() >= 8192 {
                    directories.clear();
                }
                directories.insert(parent.to_path_buf());
                let attributes = parent.join(".gitattributes");
                scan_attributes_file(
                    &attributes.to_string_lossy(),
                    &toplevel.join(&attributes),
                    true,
                )?;
            }
            Ok(())
        },
    )?;
    // Git falls back to the index when an attribute file is missing on disk.
    scan_attribute_blobs(
        toplevel,
        &[
            "ls-files",
            "--stage",
            "-z",
            "--",
            ":(glob)**/.gitattributes",
        ],
        false,
    )
}

const MAX_ATTRIBUTES_BYTES: usize = 4 * 1024 * 1024;
const MAX_ATTRIBUTE_LIST_BYTES: usize = 32 * 1024 * 1024;
const MAX_ATTRIBUTE_BLOBS: usize = 1024;

fn attribute_query(
    path: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<Output, VcsError> {
    let mut command = git_command(path);
    command.args(args).env("GIT_NO_LAZY_FETCH", "1");
    capture_output(command, timeout, None, MAX_ATTRIBUTE_LIST_BYTES)
        .ok()
        .filter(|output| output.status.success())
        .ok_or_else(|| VcsError::mint_unavailable("could not inspect git attributes within limits"))
}

fn stream_attribute_entries(
    root: &Path,
    args: &[&str],
    mut visit: impl FnMut(&[u8], std::time::Duration) -> Result<(), VcsError> + Send,
) -> Result<(), VcsError> {
    let refused =
        || VcsError::mint_unavailable("could not inspect git attribute listing within limits");
    let mut command = git_command(root);
    command
        .args(args)
        .env("GIT_NO_LAZY_FETCH", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().map_err(|_| refused())?;
    let stdout = child.stdout.take().ok_or_else(refused)?;
    let deadline = std::time::Instant::now() + GIT_QUERY_TIMEOUT;
    std::thread::scope(|scope| {
        let reader = scope.spawn(move || {
            let mut stdout = BufReader::new(stdout);
            let mut entry = Vec::new();
            loop {
                entry.clear();
                if (&mut stdout)
                    .take(64 * 1024)
                    .read_until(0, &mut entry)
                    .map_err(|_| refused())?
                    == 0
                {
                    return Ok(());
                }
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if entry.pop() != Some(0) || remaining.is_zero() {
                    return Err(refused());
                }
                visit(&entry, remaining)?;
            }
        });
        let status = wait_bounded_while(&mut child, GIT_QUERY_TIMEOUT, || true);
        reader.join().map_err(|_| refused())??;
        if !status.is_ok_and(|status| status.is_some_and(|status| status.success())) {
            return Err(refused());
        }
        Ok(())
    })
}

fn scan_tree_gitattributes(toplevel: &Path, rev: &str) -> Result<(), VcsError> {
    let verify = git_query(
        toplevel,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{tree}}"),
        ],
    )
    .map_err(|_| VcsError::mint_unavailable("could not resolve git attribute tree"))?;
    if rev == "HEAD" && verify.status.code() == Some(1) {
        return Ok(());
    }
    if !verify.status.success() {
        return Err(VcsError::mint_unavailable(
            "could not resolve git attribute tree",
        ));
    }
    // ls-tree pathspecs are literal prefixes, not recursive globs. Match the
    // basename on the raw NUL-delimited names instead; gitlinks are not trees.
    let tree = String::from_utf8_lossy(&verify.stdout);
    scan_attribute_blobs(toplevel, &["ls-tree", "-r", "-z", tree.trim()], true)
}

fn scan_attribute_blobs(root: &Path, listing: &[&str], tree: bool) -> Result<(), VcsError> {
    let mut inspected = std::collections::HashSet::new();
    stream_attribute_entries(root, listing, |entry, remaining| {
        let deadline = std::time::Instant::now() + remaining;
        let query = |args: &[&str]| {
            attribute_query(
                root,
                args,
                deadline.saturating_duration_since(std::time::Instant::now()),
            )
        };
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            return Err(VcsError::mint_unavailable(
                "could not parse git attributes listing",
            ));
        };
        let (header, name) = (&entry[..tab], &entry[tab + 1..]);
        if name.rsplit(|byte| *byte == b'/').next() != Some(b".gitattributes".as_slice()) {
            return Ok(());
        }
        let header = String::from_utf8_lossy(header);
        let mut fields = header.split_ascii_whitespace();
        if !matches!(fields.next(), Some("100644" | "100755")) {
            return Ok(());
        }
        if tree {
            fields.next(); // object type
        }
        let id = fields
            .next()
            .filter(|id| id.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| VcsError::mint_unavailable("could not parse git attribute blob id"))?;
        if !inspected.insert(id.to_owned()) {
            return Ok(());
        }
        if inspected.len() > MAX_ATTRIBUTE_BLOBS {
            return Err(VcsError::mint_unavailable(
                "too many git attribute blobs to inspect",
            ));
        }
        let size = query(&["cat-file", "-s", id])?;
        if !String::from_utf8_lossy(&size.stdout)
            .trim()
            .parse::<usize>()
            .is_ok_and(|size| size <= MAX_ATTRIBUTES_BYTES)
        {
            return Err(VcsError::mint_unavailable(format!(
                "git attributes `{}` exceed the inspection size limit",
                String::from_utf8_lossy(name)
            )));
        }
        let blob = query(&["cat-file", "blob", id])?;
        scan_attributes_bytes(&String::from_utf8_lossy(name), &blob.stdout)?;
        Ok(())
    })
}

fn scan_attributes_file(source: &str, file_path: &Path, worktree: bool) -> Result<(), VcsError> {
    let meta = match std::fs::symlink_metadata(file_path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => {
            return Err(VcsError::mint_unavailable(format!(
                "could not inspect git attributes `{source}`"
            )));
        }
    };
    if !meta.file_type().is_file() {
        if worktree && (meta.file_type().is_symlink() || meta.is_dir()) {
            return Ok(());
        }
        return Err(VcsError::mint_unavailable(format!(
            "git attributes `{source}` is not a regular file"
        )));
    }
    let fd = rustix::fs::open(
        file_path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|_| VcsError::mint_unavailable(format!("could not read git attributes `{source}`")))?;
    let file = std::fs::File::from(fd);
    let mut raw = Vec::new();
    Read::take(file, (MAX_ATTRIBUTES_BYTES + 1) as u64)
        .read_to_end(&mut raw)
        .map_err(|_| {
            VcsError::mint_unavailable(format!("could not read git attributes `{source}`"))
        })?;
    if raw.len() > MAX_ATTRIBUTES_BYTES {
        return Err(VcsError::mint_unavailable(format!(
            "git attributes `{source}` exceeds the inspection size limit"
        )));
    }
    scan_attributes_bytes(source, &raw)
}

fn scan_attributes_bytes(source: &str, bytes: &[u8]) -> Result<(), VcsError> {
    if let Some(filter_name) = first_active_filter_attr(bytes) {
        return Err(VcsError::mint_unavailable(format!(
            "git attributes `{source}` enable `filter={filter_name}`; \
             plak refuses snapshot, mint, and adopt in filtered repositories \
             (such as git-lfs or git-crypt) rather than executing or bypassing filters"
        )));
    }
    Ok(())
}

fn first_active_filter_attr(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes));
    for line in text.lines() {
        let trimmed = line.trim_ascii();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let unquoted = || {
            trimmed
                .find(|c: char| c.is_ascii_whitespace())
                .map_or("", |end| &trimmed[end..])
        };
        let attrs = quoted_attribute_tail(trimmed).unwrap_or_else(unquoted);
        for token in attrs.split_ascii_whitespace() {
            if let Some(value) = token.strip_prefix("filter=")
                && !value.is_empty()
            {
                return Some(value.to_owned());
            }
        }
    }
    None
}

// Git falls back to the first blank when C-style unquoting fails.
fn quoted_attribute_tail(line: &str) -> Option<&str> {
    let mut bytes = line.strip_prefix('"')?.bytes().enumerate();
    while let Some((index, byte)) = bytes.next() {
        match byte {
            b'"' => return line.get(index + 2..),
            b'\\' => match bytes.next()?.1 {
                b'a' | b'b' | b'f' | b'n' | b'r' | b't' | b'v' | b'\\' | b'"' => {}
                b'0'..=b'3'
                    if matches!(bytes.next()?.1, b'0'..=b'7')
                        && matches!(bytes.next()?.1, b'0'..=b'7') => {}
                _ => return None,
            },
            _ => {}
        }
    }
    None
}

/// Identity fallback for reflog entries Plak's git steps write when neither
/// git configuration nor the environment names one.
pub(super) const FALLBACK_EMAIL: &str = "plak@local";

/// Every variable git reads to relocate the repository, inject configuration,
/// run an external program, or change identity, refs, attributes or tracing.
/// A fixed list because the CLI boundary forbids ambient environment
/// iteration; removing `GIT_CONFIG_COUNT` leaves any `GIT_CONFIG_KEY_<n>` inert.
const STEERING_GIT_VARIABLES: &[&str] = &[
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_ASKPASS",
    "GIT_ATTR_NOSYSTEM",
    "GIT_ATTR_SOURCE",
    "GIT_AUTHOR_DATE",
    "GIT_AUTHOR_EMAIL",
    "GIT_AUTHOR_NAME",
    "GIT_CEILING_DIRECTORIES",
    "GIT_COMMITTER_DATE",
    "GIT_COMMITTER_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMON_DIR",
    "GIT_CONFIG",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_NOSYSTEM",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_SYSTEM",
    "GIT_CURL_VERBOSE",
    "GIT_DEFAULT_HASH",
    "GIT_DEFAULT_REF_FORMAT",
    "GIT_DIFF_OPTS",
    "GIT_DIR",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_EDITOR",
    "GIT_EXEC_PATH",
    "GIT_EXTERNAL_DIFF",
    "GIT_GLOB_PATHSPECS",
    "GIT_GRAFT_FILE",
    "GIT_ICASE_PATHSPECS",
    "GIT_INDEX_FILE",
    "GIT_INDEX_VERSION",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NAMESPACE",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_OPTIONAL_LOCKS",
    "GIT_PAGER",
    "GIT_PREFIX",
    "GIT_QUARANTINE_PATH",
    "GIT_REDACT_COOKIES",
    "GIT_REPLACE_REF_BASE",
    "GIT_SEQUENCE_EDITOR",
    "GIT_SHALLOW_FILE",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    "GIT_TEMPLATE_DIR",
    "GIT_TERMINAL_PROMPT",
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE_CURL",
    "GIT_TRACE_CURL_NO_DATA",
    "GIT_TRACE_PACKET",
    "GIT_TRACE_PERFORMANCE",
    "GIT_TRACE_REDACT",
    "GIT_TRACE_SETUP",
    "GIT_WORK_TREE",
];

pub(super) fn strip_git_environment(command: &mut Command) {
    for name in STEERING_GIT_VARIABLES {
        command.env_remove(name);
    }
}

/// A `git` step that changes a copy, bounded by [`GIT_WRITE_TIMEOUT`].
pub(super) fn git_run(cwd: &Path, args: &[&str]) -> Result<Output, std::io::Error> {
    git_run_within(cwd, args, GIT_WRITE_TIMEOUT)
}

/// [`git_run`] bounded by an explicit remaining timeout budget.
pub(super) fn git_run_within(
    cwd: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<Output, std::io::Error> {
    let mut command = git_command(cwd);
    command.args(args);
    output_within(command, timeout)
}

pub(super) fn git_run_stdin_within(
    cwd: &Path,
    args: &[&str],
    input: &[u8],
    timeout: std::time::Duration,
) -> std::io::Result<Output> {
    let mut command = git_command(cwd);
    command.args(args);
    capture_output(command, timeout, Some(input), usize::MAX)
}

/// A `git` read, bounded by [`GIT_QUERY_TIMEOUT`]. It takes no optional locks,
/// so a status poll never contends with the agent's own `git`.
pub fn git_query(cwd: &Path, args: &[&str]) -> Result<Output, std::io::Error> {
    git_query_stdin_within(cwd, args, None, GIT_QUERY_TIMEOUT)
}

pub(super) fn git_query_within(
    cwd: &Path,
    args: &[&str],
    timeout: std::time::Duration,
) -> Result<Output, std::io::Error> {
    git_query_stdin_within(cwd, args, None, timeout)
}

pub(super) fn git_query_stdin(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
) -> Result<Output, std::io::Error> {
    git_query_stdin_within(cwd, args, stdin, GIT_QUERY_TIMEOUT)
}

fn git_query_stdin_within(
    cwd: &Path,
    args: &[&str],
    stdin: Option<&[u8]>,
    timeout: std::time::Duration,
) -> Result<Output, std::io::Error> {
    let mut command = git_command(cwd);
    command.args(args).env("GIT_OPTIONAL_LOCKS", "0");
    capture_output(command, timeout, stdin, usize::MAX)
}

/// `git` with the snapshot's temp index bound. Every index-writing step of
/// `snapshot` runs through here so the real index is never touched.
fn git_run_indexed(
    cwd: &Path,
    index: &Path,
    args: &[impl AsRef<std::ffi::OsStr>],
) -> Result<Output, std::io::Error> {
    let mut command = git_command(cwd);
    command.args(args).env("GIT_INDEX_FILE", index);
    output_within(command, GIT_WRITE_TIMEOUT)
}

pub(super) fn git_text(cwd: &Path, args: &[&str], what: &str) -> Result<String, VcsError> {
    let output = git_query(cwd, args).map_err(|_| mint_error(what))?;
    if !output.status.success() {
        return Err(mint_error(what));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Fixed author/committer date for snapshot wrapper commits.
const SNAPSHOT_DATE: &str = "@0 +0000";

pub(super) fn git_branch(cwd: &Path) -> Option<String> {
    let output = git_query(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
        .filter(|branch| !branch.is_empty())
}

pub(super) fn git_snapshot(path: &Path, label: &str) -> Result<VcsSnapshot, VcsError> {
    let reported = git_text(
        path,
        &["rev-parse", "--git-path", "index"],
        "git index path could not be resolved",
    )?;
    if reported.is_empty() {
        return Err(mint_error("git index path was empty"));
    }
    reject_configured_git_filters(path, None)?;
    let index_source = {
        let reported = Path::new(&reported);
        if reported.is_absolute() {
            reported.to_path_buf()
        } else {
            path.join(reported)
        }
    };
    let scratch = private_scratch().map_err(|_| mint_error("snapshot scratch was unavailable"))?;
    let temp_index = scratch.path().join("index");
    // A missing source index is an empty index; a zero-byte file is not a
    // valid index, so leave the temp path absent rather than creating one.
    // A large repository's index is tens of megabytes and every mint, seal
    // and adopt seeds one, so share its extents where the filesystem can.
    match seed_private(&index_source, &temp_index) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {
            return Err(mint_error("snapshot index could not be seeded"));
        }
    }
    git_snapshot_indexed(path, &temp_index, label)
}

fn git_snapshot_indexed(
    path: &Path,
    temp_index: &Path,
    label: &str,
) -> Result<VcsSnapshot, VcsError> {
    let staged = git_run_indexed(path, temp_index, &["add", "-A"])
        .map_err(|_| mint_error("git add could not stage the snapshot"))?;
    if !staged.status.success() {
        return Err(mint_error("git add refused the snapshot"));
    }
    unstage_secret_paths(path, temp_index)?;
    let output = git_run_indexed(path, temp_index, &["write-tree"])
        .map_err(|_| mint_error("git write-tree failed"))?;
    if !output.status.success() {
        return Err(mint_error("git write-tree refused the snapshot"));
    }
    let content = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if content.is_empty() {
        return Err(mint_error("git write-tree produced no tree"));
    }
    let message = format!("plak snapshot {label}");
    let probe = git_query(path, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .map_err(|_| mint_error("cannot inspect snapshot HEAD"))?;
    let head = if probe.status.success() {
        let id = String::from_utf8_lossy(&probe.stdout).trim().to_owned();
        if !matches!(id.len(), 40 | 64) || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
            return Err(mint_error("invalid snapshot HEAD"));
        }
        Some(id)
    } else {
        let unknown = || mint_error("cannot confirm an unborn snapshot HEAD");
        let branch = git_text(path, &["symbolic-ref", "--quiet", "HEAD"], "snapshot HEAD")?;
        if probe.status.code() != Some(1)
            || !branch.starts_with("refs/heads/")
            || git_query(path, &["show-ref", "--verify", "--quiet", &branch])
                .map_err(|_| unknown())?
                .status
                .code()
                != Some(1)
        {
            return Err(unknown());
        }
        None
    };
    let mut args = vec![
        "-c",
        "user.name=plak",
        "-c",
        "user.email=plak@local",
        // A fixed date keeps the wrapper commit a pure function of the tree,
        // HEAD, and the label: no wall clock in a candidate's identity.
        "-c",
        "commit.gpgsign=false",
        "commit-tree",
        content.as_str(),
    ];
    if let Some(head) = head.as_deref() {
        args.push("-p");
        args.push(head);
    }
    args.push("-m");
    args.push(message.as_str());
    let mut command = git_command(path);
    command
        .args(&args)
        .env("GIT_AUTHOR_DATE", SNAPSHOT_DATE)
        .env("GIT_COMMITTER_DATE", SNAPSHOT_DATE);
    let output = output_within(command, GIT_WRITE_TIMEOUT)
        .map_err(|_| mint_error("git commit-tree failed"))?;
    if !output.status.success() {
        return Err(mint_error("git commit-tree refused the snapshot"));
    }
    let commit = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if commit.is_empty() {
        return Err(mint_error("git commit-tree produced no commit"));
    }
    Ok(VcsSnapshot {
        history_left_base: false,
        commit,
        content,
        change_id: None,
    })
}

pub(super) fn git_adopt(request: &AdoptRequest<'_>) -> Result<AdoptLanding, AdoptFailure> {
    let AdoptRequest {
        target_path,
        base_commit,
        candidate,
        expected_target,
        ..
    } = *request;
    let candidate_commit = candidate.commit.as_str();
    reject_configured_git_filters(target_path, Some(candidate_commit))
        .map_err(|error| AdoptFailure::Unavailable(error.detail))?;
    let target = git_snapshot(target_path, "adopt-target")
        .map_err(|error| AdoptFailure::Unavailable(error.detail))?;
    if let Some(expected) = expected_target
        && !target.matches_expectation(expected)
    {
        return Err(AdoptFailure::TargetChanged(target.token()));
    }
    check_markers(request)?;
    let merged_tree = merge_adoption_tree(request, &target, base_commit, candidate_commit)?;
    apply_adoption_tree(request, target, &merged_tree)
}

fn merge_adoption_tree(
    request: &AdoptRequest<'_>,
    target: &VcsSnapshot,
    base_commit: &str,
    candidate_commit: &str,
) -> Result<String, AdoptFailure> {
    let target_path = request.target_path;
    let merged = git_run(
        target_path,
        &[
            "merge-tree",
            "--write-tree",
            "-z",
            &format!("--merge-base={base_commit}"),
            target.commit.as_str(),
            candidate_commit,
        ],
    )
    .map_err(|_| AdoptFailure::Unavailable("git merge-tree failed".to_owned()))?;
    let stdout = String::from_utf8_lossy(&merged.stdout).into_owned();
    if !merged.status.success() {
        // `merge-tree --write-tree` exits 1 for a content conflict and >1 for
        // anything else (bad base object, corrupt ref). Only the former is a
        // `merge_conflict`; the rest is the VCS refusing to run the merge.
        if merged.status.code() == Some(1) {
            return Err(AdoptFailure::Conflict {
                paths: parse_merge_tree_conflicts(&stdout),
            });
        }
        return Err(AdoptFailure::Unavailable(format!(
            "git merge-tree exited {}: {}",
            merged
                .status
                .code()
                .map_or_else(|| "by signal".to_owned(), |code| code.to_string()),
            stderr_excerpt(&merged.stderr)
        )));
    }
    // `-z` ends the tree id with NUL rather than a newline.
    let Some(merged_tree) = stdout
        .split('\0')
        .next()
        .map(str::trim)
        .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_hexdigit()))
    else {
        return Err(AdoptFailure::Unavailable(
            "git merge-tree produced no tree".to_owned(),
        ));
    };
    Ok(merged_tree.to_owned())
}

fn apply_adoption_tree(
    request: &AdoptRequest<'_>,
    target: VcsSnapshot,
    merged_tree: &str,
) -> Result<AdoptLanding, AdoptFailure> {
    let target_path = request.target_path;
    let names = git_run(
        target_path,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-status",
            "-z",
            "-M",
            target.content.as_str(),
            merged_tree,
        ],
    )
    .map_err(|_| AdoptFailure::Unavailable("git diff failed".to_owned()))?;
    if !names.status.success() {
        return Err(AdoptFailure::Unavailable(
            "git diff refused the merged tree".to_owned(),
        ));
    }
    let files = parse_name_status(&names.stdout)?;
    let files_changed = u32::try_from(files.len()).unwrap_or(u32::MAX);
    if files_changed == 0 {
        let after = commit_tree(target_path, merged_tree, &target.commit, "plak adoption")
            .map_err(|error| AdoptFailure::Unavailable(error.detail))?;
        pin_adoption(request, &target.commit, &after)
            .map_err(|error| AdoptFailure::Unavailable(error.detail))?;
        return Ok(AdoptLanding {
            target_before: target.commit,
            target_after: after,
            files_changed: 0,
            files,
            child_base: None,
        });
    }
    let patch = git_patch(target_path, &target.content, merged_tree)
        .map_err(|_| AdoptFailure::Unavailable("git diff failed".to_owned()))?;
    if !patch.status.success() {
        return Err(AdoptFailure::Unavailable(
            "git diff refused the merged tree".to_owned(),
        ));
    }
    // `git apply` is atomic by default, worktree-only, binary-safe, and never
    // commits — the human checkout keeps its own HEAD and its own index.
    if let Err(error) = git_apply(target_path, &patch.stdout) {
        if error.kind == VcsErrorKind::RecoveryRequired {
            return Err(AdoptFailure::RecoveryRequired(error.detail));
        }
        let stderr = error.detail;
        // The patch was cut against the target snapshot taken above; a hunk
        // that no longer applies means the worktree moved in between. Any
        // other refusal (mode, CRLF, permissions) is the VCS, not a race.
        let moved = [
            "does not match index",
            "patch does not apply",
            "already exists",
        ]
        .iter()
        .any(|needle| stderr.contains(needle));
        if moved {
            return Err(AdoptFailure::TargetChanged(target.token()));
        }
        return Err(AdoptFailure::Unavailable(format!(
            "git apply refused the merged patch: {stderr}"
        )));
    }
    // Pin the exact merge result, not a second snapshot racing a target edit.
    let after = commit_tree(target_path, merged_tree, &target.commit, "plak adoption")
        .map_err(|error| AdoptFailure::RecoveryRequired(error.detail))?;
    pin_adoption(request, &target.commit, &after).map_err(|error| {
        AdoptFailure::RecoveryRequired(format!(
            "adoption provenance needs recovery; inspect the target before retrying: {}",
            error.detail
        ))
    })?;
    Ok(AdoptLanding {
        target_before: target.commit,
        target_after: after,
        files_changed,
        files,
        child_base: None,
    })
}

fn commit_tree(path: &Path, tree: &str, parent: &str, label: &str) -> Result<String, VcsError> {
    let mut command = git_command(path);
    command
        .args(["commit-tree", tree, "-p", parent, "-m", label])
        .env("GIT_AUTHOR_NAME", "plak")
        .env("GIT_AUTHOR_EMAIL", "plak@local")
        .env("GIT_COMMITTER_NAME", "plak")
        .env("GIT_COMMITTER_EMAIL", "plak@local")
        .env("GIT_AUTHOR_DATE", "@0 +0000")
        .env("GIT_COMMITTER_DATE", "@0 +0000");
    let output = output_within(command, GIT_WRITE_TIMEOUT)
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if !output.status.success() {
        return Err(VcsError::seal_failed(
            "cannot preserve adoption tree; inspect the target before retrying",
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn pin_adoption(request: &AdoptRequest<'_>, before: &str, after: &str) -> Result<(), VcsError> {
    let refs = super::pins::landing(request, before, after);
    super::pins::update(
        request.target_path,
        request.namespace,
        &refs
            .iter()
            .map(|(name, value)| (name.clone(), Some(value.as_str())))
            .collect::<Vec<_>>(),
        false,
    )
}

/// Refuses a candidate that still holds an opening or closing conflict
/// marker line in a path a refresh left markers in.
fn check_markers(request: &AdoptRequest<'_>) -> Result<(), AdoptFailure> {
    if request.resolver_paths.is_empty() {
        return Ok(());
    }
    let commit = request.candidate.commit.as_str();
    let mut args = vec![
        "--literal-pathspecs",
        "grep",
        "-l",
        "-z",
        "-I",
        "-E",
        "^(<<<<<<<|>>>>>>>)( |$)",
        commit,
        "--",
    ];
    args.extend(request.resolver_paths.iter().map(String::as_str));
    let output = git_query(request.target_path, &args)
        .map_err(|error| AdoptFailure::Unavailable(error.to_string()))?;
    if output.status.code() == Some(1) {
        return Ok(());
    }
    if !output.status.success() {
        return Err(AdoptFailure::Unavailable(
            "cannot inspect conflict markers".into(),
        ));
    }
    let prefix = format!("{commit}:");
    let paths = String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(|path| ConflictPath {
            path: path.strip_prefix(&prefix).unwrap_or(path).to_owned(),
            kind: "unresolved markers".into(),
        })
        .collect();
    Err(AdoptFailure::Conflict { paths })
}

/// `git diff --name-status -z -M`: one record is `<status> NUL <path> NUL`,
/// and a rename is `<Rscore> NUL <old> NUL <new> NUL`.
fn parse_name_status(stdout: &[u8]) -> Result<Vec<ChangedPath>, AdoptFailure> {
    let mut parts = stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    if parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    let mut files = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let status = std::str::from_utf8(parts[index]).map_err(|_| {
            AdoptFailure::Unavailable("git diff name-status was not utf-8".to_owned())
        })?;
        let kind = status.as_bytes().first().copied().ok_or_else(|| {
            AdoptFailure::Unavailable("git diff name-status was empty".to_owned())
        })?;
        // A rename carries the old path. A copy (`-C`, or a repo that detects
        // copies) is an added destination; the source is unchanged, and the
        // receipt vocabulary has no copy letter.
        if matches!(kind, b'R' | b'C') {
            if index + 2 >= parts.len() {
                return Err(AdoptFailure::Unavailable(
                    "git diff name-status rename was truncated".to_owned(),
                ));
            }
            let from = utf8_path(parts[index + 1]);
            let path = utf8_path(parts[index + 2]);
            if kind == b'C' {
                files.push(ChangedPath {
                    status: ChangeKind::Added,
                    path,
                    from: None,
                });
            } else {
                files.push(ChangedPath {
                    status: ChangeKind::Renamed,
                    path,
                    from: Some(from),
                });
            }
            index += 3;
            continue;
        }
        let parsed = match kind {
            b'A' => ChangeKind::Added,
            b'M' => ChangeKind::Modified,
            b'D' => ChangeKind::Deleted,
            b'T' => ChangeKind::TypeChanged,
            _ => {
                return Err(AdoptFailure::Unavailable(format!(
                    "git diff name-status {status} is not a landing status"
                )));
            }
        };
        if index + 1 >= parts.len() {
            return Err(AdoptFailure::Unavailable(
                "git diff name-status record was truncated".to_owned(),
            ));
        }
        files.push(ChangedPath {
            status: parsed,
            path: utf8_path(parts[index + 1]),
            from: None,
        });
        index += 2;
    }
    Ok(files)
}

/// A non-UTF-8 path is lossy so the landing still records the file. Git's
/// `-z` record is bytes; refusing the adopt for one path would drop the rest.
fn utf8_path(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

pub(super) fn git_patch(path: &Path, from: &str, to: &str) -> std::io::Result<Output> {
    git_run(
        path,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--binary",
            "-M",
            from,
            to,
        ],
    )
}

/// Applies the merged-tree patch to the target's working copy. The patch goes
/// through a scratch file rather than a pipe so this module keeps one process
/// constructor per VCS. `Err` carries git's stderr excerpt.
pub(super) fn git_apply(target_path: &Path, patch: &[u8]) -> Result<(), VcsError> {
    use std::io::Write as _;
    let Ok(scratch) = private_scratch() else {
        return Err(mint_error(
            "the patch scratch directory could not be created",
        ));
    };
    let patch_path = scratch.path().join("adopt.patch");
    if create_private(&patch_path)
        .and_then(|mut file| file.write_all(patch))
        .is_err()
    {
        return Err(mint_error("the patch scratch file could not be written"));
    }
    let patch_text = patch_path.display().to_string();
    // `git apply` is atomic by default, worktree-only, and binary-safe.
    let mut command = git_command(target_path);
    command.args(["apply", "--whitespace=nowarn", patch_text.as_str()]);
    let mut started = false;
    let applied = capture_tracked(command, GIT_WRITE_TIMEOUT, None, usize::MAX, &mut started);
    drop(scratch);
    match applied {
        Ok(output) if output.status.success() => Ok(()),
        Ok(output) if output.status.code().is_some() => {
            Err(mint_error(&stderr_excerpt(&output.stderr)))
        }
        Ok(_) => Err(VcsError::new(
            VcsErrorKind::RecoveryRequired,
            "git apply ended by signal",
        )),
        Err(error) if started => Err(VcsError::new(
            VcsErrorKind::RecoveryRequired,
            format!("git apply outcome unknown: {error}"),
        )),
        Err(error) => Err(mint_error(&format!("git apply could not start: {error}"))),
    }
}

/// How much subprocess stderr a typed failure quotes.
pub(super) const STDERR_EXCERPT_BYTES: usize = 240;

/// The first `STDERR_EXCERPT_BYTES` of a subprocess's stderr, one line.
pub(super) fn stderr_excerpt(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let joined: String = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");
    if joined.is_empty() {
        return "(no stderr)".to_owned();
    }
    let mut end = joined.len().min(STDERR_EXCERPT_BYTES);
    while end > 0 && !joined.is_char_boundary(end) {
        end -= 1;
    }
    joined[..end].to_owned()
}

/// `git merge-tree --write-tree -z` prints `<tree>NUL`, then conflicted-file
/// info records (`<mode> <object> <stage>\t<path>NUL`), an empty record, then
/// messages `<n>NUL<path>...NUL<type>NUL<message>NUL`.
///
/// Kind is the first non-`contents` `CONFLICT` type for a path, else
/// `contents`, so a binary path (both `binary` and `contents`) stays `binary`.
pub(super) fn parse_merge_tree_conflicts(stdout: &str) -> Vec<ConflictPath> {
    let fields: Vec<&str> = stdout.split('\0').collect();
    let mut index = 0;
    if fields
        .first()
        .is_some_and(|field| !field.contains('\t') && field.parse::<usize>().is_err())
    {
        index = 1;
    }
    let mut from_info = Vec::new();
    let mut seen_info = std::collections::HashSet::new();
    while index < fields.len() {
        let field = fields[index];
        if field.is_empty() {
            index += 1;
            break;
        }
        let Some((_, path)) = field.split_once('\t') else {
            break;
        };
        if !path.is_empty() && seen_info.insert(path) {
            from_info.push(path.to_owned());
        }
        index += 1;
    }
    let mut order = Vec::<String>::new();
    let mut kinds = std::collections::BTreeMap::<String, String>::new();
    while index < fields.len() {
        let Ok(count) = fields[index].parse::<usize>() else {
            break;
        };
        index += 1;
        if index + count + 2 > fields.len() {
            break;
        }
        let paths = &fields[index..index + count];
        index += count;
        let type_field = fields[index];
        index += 2;
        let Some(kind) = conflict_type_kind(type_field) else {
            continue;
        };
        for path in paths {
            if path.is_empty() {
                continue;
            }
            note_conflict_kind(&mut order, &mut kinds, path, kind);
        }
    }
    if order.is_empty() {
        from_info
            .into_iter()
            .map(|path| ConflictPath {
                path,
                kind: "contents".to_owned(),
            })
            .collect()
    } else {
        order
            .into_iter()
            .map(|path| ConflictPath {
                kind: kinds.remove(&path).unwrap_or_else(|| "contents".to_owned()),
                path,
            })
            .collect()
    }
}

fn conflict_type_kind(field: &str) -> Option<&str> {
    let kind = field.strip_prefix("CONFLICT (")?.strip_suffix(')')?;
    (!kind.is_empty()).then_some(kind)
}

fn note_conflict_kind(
    order: &mut Vec<String>,
    kinds: &mut std::collections::BTreeMap<String, String>,
    path: &str,
    kind: &str,
) {
    match kinds.get(path).map(String::as_str) {
        None => {
            order.push(path.to_owned());
            kinds.insert(path.to_owned(), kind.to_owned());
        }
        Some("contents") if kind != "contents" => {
            kinds.insert(path.to_owned(), kind.to_owned());
        }
        Some(_) => {}
    }
}

pub(super) fn git_worktree_dirty(path: &Path) -> bool {
    if reject_observed_git_filters(path).is_err() {
        return true;
    }
    git_query(
        path,
        &[
            "status",
            "--porcelain",
            "-uall",
            "--ignore-submodules=dirty",
        ],
    )
    .is_ok_and(|output| output.status.success() && !output.stdout.is_empty())
}

/// `(ahead, behind)` of `child` against `parent` since `base`.
///
/// Ahead is child commits in `base..HEAD` whose trees differ from the base,
/// plus one when the child work
/// tree differs from `base`. Uncommitted work that already matches `base`
/// adds nothing. Behind is parent commits since `base` whose tree is not
/// the base tree, plus one for parent work-tree edits that are in neither
/// HEAD nor `base`. No base omits the counts. Every read uses
/// [`git_query`]: 30s, `GIT_OPTIONAL_LOCKS=0`, no object writes.
pub(super) fn git_ahead_behind(
    child: &Path,
    parent: &Path,
    base: Option<&str>,
) -> Option<(u64, u64)> {
    let base = base.filter(|base| !base.is_empty())?;
    let count = |root: &Path| {
        let committed = commits_differing_from_base(root, base)?;
        Some(committed.saturating_add(u64::from(worktree_differs_from_base(root, base)?)))
    };
    Some((count(child)?, count(parent)?))
}
fn commits_differing_from_base(root: &Path, base: &str) -> Option<u64> {
    let spec = format!("{base}^{{tree}}");
    let base_tree = git_query(root, &["rev-parse", spec.as_str()]).ok()?;
    if !base_tree.status.success() {
        return None;
    }
    let base_content = std::str::from_utf8(&base_tree.stdout).ok()?.trim();
    if base_content.is_empty() {
        return None;
    }
    let range = format!("{base}..HEAD");
    let listed = git_query(
        root,
        &[
            "rev-list",
            "--no-commit-header",
            "--format=%T",
            range.as_str(),
        ],
    )
    .ok()?;
    if !listed.status.success() {
        return None;
    }
    let mut behind = 0_u64;
    for tree in std::str::from_utf8(&listed.stdout).ok()?.lines() {
        let tree = tree.trim();
        if !tree.is_empty() && tree != base_content {
            behind = behind.saturating_add(1);
        }
    }
    Some(behind)
}

/// Work-tree edits that are neither in HEAD nor in `base`. A secret path
/// does not count. Mint-time dirt that the base already carries does not.
/// The same question is child ahead and parent behind.
fn worktree_differs_from_base(root: &Path, base: &str) -> Option<bool> {
    reject_observed_git_filters(root).ok()?;
    let changed = status_changes(&status_z(root)?)?;
    if changed.is_empty() {
        return Some(false);
    }
    // `git diff <base>` reports mint-time untracked dirt as a deletion: the
    // snapshot tree has the file and the index does not. That content is
    // already in `base`, so it is not new work.
    let listed = git_query(root, &["ls-tree", "-r", "-z", base]).ok()?;
    if !listed.status.success() {
        return None;
    }
    let blobs = ls_tree_blobs(&listed.stdout)?;
    if tracked_worktree_differs_from_base(root, base, &blobs, &changed)? {
        return Some(true);
    }
    Some(
        changed
            .iter()
            .any(|(path, untracked)| *untracked && !blobs.contains_key(path)),
    )
}

/// A tracked difference from `base` that is not mint-time dirt still sitting
/// in the work tree with the base blob's bytes.
///
/// `--no-renames` keeps a rename as a deletion plus an addition, so the new
/// path counts even when the blob is unchanged. `--no-filters` hashes the
/// work-tree bytes without executing filters. A filtered file is considered
/// equal only if its raw bytes equal the stored blob.
fn tracked_worktree_differs_from_base(
    root: &Path,
    base: &str,
    blobs: &std::collections::BTreeMap<String, String>,
    changed: &std::collections::BTreeMap<String, bool>,
) -> Option<bool> {
    let diff = git_query(
        root,
        &[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--ignore-submodules=dirty",
            base,
            "--",
        ],
    )
    .ok()?;
    if !diff.status.success() {
        return None;
    }
    let mut parts = diff.stdout.split(|byte| *byte == 0).collect::<Vec<_>>();
    if parts.last().is_some_and(|part| part.is_empty()) {
        parts.pop();
    }
    let mut sitting = Vec::new();
    let mut index = 0;
    while index < parts.len() {
        let status = std::str::from_utf8(parts[index]).ok()?;
        let kind = *status.as_bytes().first()?;
        if index + 1 >= parts.len() {
            return None;
        }
        let path = std::str::from_utf8(parts[index + 1]).ok()?;
        index += 2;
        if !changed.contains_key(path) {
            continue;
        }
        if kind == b'D' && root.join(path).is_file() {
            sitting.push(path.to_owned());
            continue;
        }
        return Some(true);
    }
    if sitting.is_empty() {
        return Some(false);
    }
    Some(!worktree_files_match_base_blobs(root, blobs, &sitting)?)
}

/// Every path's work-tree bytes equal the blob `base` records for it.
/// `hash-object` has no `-w`, so the read writes no object.
fn worktree_files_match_base_blobs(
    root: &Path,
    blobs: &std::collections::BTreeMap<String, String>,
    paths: &[String],
) -> Option<bool> {
    let hashed = hash_worktree_paths(root, paths)?;
    Some(
        paths
            .iter()
            .zip(hashed)
            .all(|(path, hash)| blobs.get(path).is_some_and(|blob| blob == &hash)),
    )
}

fn ls_tree_blobs(bytes: &[u8]) -> Option<std::collections::BTreeMap<String, String>> {
    let mut blobs = std::collections::BTreeMap::new();
    for record in bytes.split(|byte| *byte == 0) {
        if record.is_empty() {
            continue;
        }
        let tab = record.iter().position(|byte| *byte == b'\t')?;
        let meta = std::str::from_utf8(&record[..tab]).ok()?;
        let hash = meta.split(' ').nth(2)?;
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let path = std::str::from_utf8(&record[tab + 1..]).ok()?;
        blobs.insert(path.to_owned(), hash.to_owned());
    }
    Some(blobs)
}

/// `--no-filters` is deliberate: see [`tracked_worktree_differs_from_base`].
/// A newline or leading quote would require Git's quoted-path encoding in
/// `--stdin-paths`; hash those exceptional paths on their own.
fn hash_worktree_paths(root: &Path, paths: &[String]) -> Option<Vec<String>> {
    let mut hashes = vec![String::new(); paths.len()];
    let mut batched = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        if path.contains('\n') || path.starts_with('"') {
            hashes[index] = hash_one_worktree_path(root, path)?;
        } else {
            batched.push(index);
        }
    }
    if batched.is_empty() {
        return Some(hashes);
    }
    let mut stdin = Vec::new();
    for index in &batched {
        stdin.extend(paths[*index].as_bytes());
        stdin.push(b'\n');
    }
    let batch_output = git_query_stdin(
        root,
        &["hash-object", "--no-filters", "--stdin-paths"],
        Some(&stdin),
    )
    .ok()?;
    if !batch_output.status.success() {
        return None;
    }
    let lines = std::str::from_utf8(&batch_output.stdout).ok()?.lines();
    let mut lines = lines.filter(|line| !line.is_empty());
    for index in batched {
        let hash = lines.next()?;
        if !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        hash.clone_into(&mut hashes[index]);
    }

    lines.next().is_none().then_some(hashes)
}

fn hash_one_worktree_path(root: &Path, path: &str) -> Option<String> {
    let hashed = git_query(root, &["hash-object", "--no-filters", "--", path]).ok()?;
    if !hashed.status.success() {
        return None;
    }
    let hash = std::str::from_utf8(&hashed.stdout).ok()?.trim();
    hash.bytes()
        .all(|byte| byte.is_ascii_hexdigit())
        .then(|| hash.to_owned())
        .filter(|hash| !hash.is_empty())
}

pub(super) fn status_z(path: &Path) -> Option<Vec<u8>> {
    let output = git_query(
        path,
        &[
            "status",
            "--porcelain",
            "--no-renames",
            "-z",
            "-uall",
            "--ignore-submodules=dirty",
        ],
    )
    .ok()?;
    output.status.success().then_some(output.stdout)
}

fn status_changes(bytes: &[u8]) -> Option<std::collections::BTreeMap<String, bool>> {
    let mut changed = std::collections::BTreeMap::new();
    for record in bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
    {
        if record.len() < 4 || record[2] != b' ' {
            return None;
        }
        let path = std::str::from_utf8(&record[3..]).ok()?;
        if !is_secret_git_path(path) {
            changed.insert(path.to_owned(), &record[..2] == b"??");
        }
    }
    Some(changed)
}

const SECRET_NAMES: &[&str] = &[
    ".netrc",
    ".npmrc",
    "credentials.json",
    "id_rsa",
    "id_ed25519",
];

const SECRET_EXTENSIONS: &[&str] = &["pem", "key", "p12", "pfx"];

pub fn secret_fileset() -> String {
    let mut patterns = vec![
        "root-glob-i:'**/.env'".to_owned(),
        "(root-glob-i:'**/.env.*' ~ root-glob-i:'**/.env.example')".to_owned(),
    ];
    patterns.extend(
        SECRET_NAMES
            .iter()
            .map(|name| format!("root-glob-i:'**/{name}'")),
    );
    patterns.extend(
        SECRET_EXTENSIONS
            .iter()
            .map(|ext| format!("root-glob-i:'**/*.{ext}'")),
    );
    patterns.join(" | ")
}

pub fn is_secret_git_path(path: &str) -> bool {
    let file = Path::new(path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(path);
    let lower = file.to_ascii_lowercase();
    lower == ".env"
        || (lower.starts_with(".env.") && lower != ".env.example")
        || SECRET_NAMES.contains(&lower.as_str())
        || lower
            .rsplit_once('.')
            .is_some_and(|(_, ext)| SECRET_EXTENSIONS.contains(&ext))
}

/// Keeps a snapshot commit from pinning a secret the tool policy already
/// excludes. Runs against the snapshot's temp index, never the
/// real one. Uses `-z` NUL-delimited output so non-ASCII and C-quoted paths
/// (such as `café/.env`) can never evade `is_secret_git_path`.
fn unstage_secret_paths(child: &Path, index: &Path) -> Result<(), VcsError> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let listed = git_run_indexed(child, index, &["diff", "--cached", "--name-only", "-z"])
        .map_err(|_| mint_error("git diff --cached failed on the snapshot index"))?;
    let raw_bytes = if listed.status.success() {
        listed.stdout
    } else {
        // No HEAD to diff against: every staged path is new.
        let all = git_run_indexed(child, index, &["ls-files", "--cached", "-z"])
            .map_err(|_| mint_error("git ls-files failed on the snapshot index"))?;
        if !all.status.success() {
            return Err(mint_error("snapshot index could not be listed"));
        }
        all.stdout
    };
    for raw_path in raw_bytes
        .split(|byte| *byte == 0)
        .filter(|part| !part.is_empty())
    {
        let lossy = String::from_utf8_lossy(raw_path);
        if !is_secret_git_path(&lossy) {
            continue;
        }
        let path_os = OsStr::from_bytes(raw_path);
        let reset = git_run_indexed(
            child,
            index,
            &[
                OsStr::new("reset"),
                OsStr::new("-q"),
                OsStr::new("--"),
                path_os,
            ],
        )
        .map_err(|_| mint_error("git reset failed on the snapshot index"))?;
        if reset.status.success() {
            continue;
        }
        // Unborn HEAD: there is nothing to reset the entry back to.
        let removed = git_run_indexed(
            child,
            index,
            &[
                OsStr::new("rm"),
                OsStr::new("--cached"),
                OsStr::new("--force"),
                OsStr::new("-q"),
                OsStr::new("--"),
                path_os,
            ],
        )
        .map_err(|_| mint_error("git rm --cached failed on the snapshot index"))?;
        if !removed.status.success() {
            return Err(mint_error("a secret path could not be unstaged"));
        }
    }
    Ok(())
}

pub(super) fn ensure_plak_mint_excludes(launch: &Path) -> Result<(), VcsError> {
    let git = launch.join(".git");
    if !git.exists() {
        return Ok(());
    }
    let reported = git_text(
        launch,
        &["rev-parse", "--git-path", "info/exclude"],
        "git exclude path could not be resolved",
    )?;
    if reported.is_empty() {
        return Err(mint_error("git exclude path was empty"));
    }
    let path = {
        let reported = Path::new(&reported);
        if reported.is_absolute() {
            reported.to_path_buf()
        } else {
            launch.join(reported)
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|_| mint_error("git exclude directory could not be created"))?;
    }
    super::append_exclude_lines(&path)?;
    Ok(())
}

/// Removes a copy a crash left between `git worktree add` and the tree
/// recording it. Copy ids are tree-scoped and the tree never mints an id it has
/// recorded, so an existing destination for this id was never handed to an
/// agent: its registration, directory and `plak/<tree8>/<agent_id>` branch all go.
pub(super) fn reclaim_orphan_worktree(
    launch: &Path,
    dest: &Path,
    copy_id: &str,
) -> Result<(), VcsError> {
    let branch = super::branch_of_copy_dir(copy_id).ok_or_else(|| {
        VcsError::mint_unavailable("unrecognized orphan identity; directory retained")
    })?;
    let dest_text = dest.display().to_string();
    let _ = git_run(launch, &["worktree", "remove", "-f", "-f", &dest_text]);
    if dest.is_symlink() {
        std::fs::remove_file(dest)
    } else if dest.exists() {
        std::fs::remove_dir_all(dest)
    } else {
        Ok(())
    }
    .map_err(|_| VcsError::mint_failed("an orphaned worktree directory could not be removed"))?;
    if git_worktree_registered(launch, dest)? {
        return Err(VcsError::mint_failed(
            "orphan worktree registration remains",
        ));
    }
    let reference = format!("refs/heads/{branch}");
    let present = git_run(
        launch,
        &["show-ref", "--verify", "--quiet", reference.as_str()],
    )
    .map_err(|_| VcsError::mint_failed("orphan branch state could not be checked"))?;
    if present.status.success() {
        let removed = git_run(launch, &["branch", "-D", branch.as_str()])
            .map_err(|_| VcsError::mint_failed("orphan branch cleanup could not run"))?;
        if !removed.status.success() {
            return Err(VcsError::mint_failed("orphan branch cleanup failed"));
        }
    }
    Ok(())
}

pub(super) fn unmint_git_dest(launch: &Path, dest: &Path, dest_text: &str, branch: &str) {
    let _ = git_run(launch, &["worktree", "remove", "-f", "-f", dest_text]);
    let _ = std::fs::remove_dir_all(dest);
    if !branch.is_empty() {
        // Safe even with an unadopted candidate: the candidate's commit is
        // pinned under `refs/plak/<namespace>/candidates/<id>`, which is never removed here.
        let _ = git_run(launch, &["branch", "-D", branch]);
    }
}
