//! JJ workspaces through bounded `jj` CLI subprocesses.
//!
//! Every repository step is one `jj` subprocess, or one `git --git-dir` for
//! exact commit objects and provenance refs, bounded and killed by process
//! group like the Git backend's steps. Plak's own steps in one repository
//! share an exclusive lock, so a mint, seal, adopt or forget never
//! interleaves with another Plak step; JJ's operation log reconciles anyone
//! else.
//!
//! Neither user nor per-repository configuration is loaded: every setting is
//! a `--config` argument, so no alias can redirect a revset or template.
//! Commits are named only as `commit_id(<hex>)` or `change_id(<hex>)` over
//! validated identities, and paths only as quoted `root-file:` filesets.
//! Untracked secrets and `.plak` content are never auto-tracked, and a
//! tracked one that changed on disk is refused before JJ can store it.

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::{AdoptFailure, AdoptLanding, MintedCopy, VcsError, VcsErrorKind, VcsSnapshot};

mod adopt;
#[cfg(test)]
mod tests;

/// Ceiling on a `jj` read.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Ceiling on a `jj` step that snapshots, mints, seals, adopts or forgets.
const WRITE_TIMEOUT: Duration = Duration::from_secs(120);
/// Largest stdout or stderr a single step may produce.
const OUTPUT_LIMIT: usize = 64 * 1024 * 1024;

/// Ambient JJ variables that change identity, time, config or editors.
const JJ_VARIABLES: &[&str] = &[
    "JJ_CONFIG",
    "JJ_EDITOR",
    "JJ_EMAIL",
    "JJ_OP_HOSTNAME",
    "JJ_OP_TIMESTAMP",
    "JJ_OP_USERNAME",
    "JJ_PAGER",
    "JJ_RANDOMNESS_SEED",
    "JJ_TIMESTAMP",
    "JJ_TZ_OFFSET_MINS",
    "JJ_USER",
];

const COMMIT_TEMPLATE: &str = r#"commit_id ++ " " ++ change_id ++ " " ++ empty ++ " " ++ parents.map(|c| c.commit_id()).join(",") ++ "\n""#;
const ENTRY_TEMPLATE: &str = r#"json(path) ++ "\t" ++ status ++ "\t" ++ json(source.path()) ++ "\t" ++ source.file_type() ++ "\t" ++ target.file_type() ++ "\t" ++ target.conflict() ++ "\n""#;

/// A copy whose `.jj/repo` is a directory, not a workspace of the launch repo
/// (live 2026-09-08 D-J1).
///
/// `jj workspace add` writes `{copy}/.jj/repo` as a **pointer file** naming
/// the launch repo. A standalone repo — `jj git init` run inside the copy,
/// with the pointer moved aside — writes a `.jj/repo` **directory** instead.
/// Such a copy still answers `jj status` and `jj log`, so nothing downstream
/// notices: its seal compares a foreign change against the recorded base
/// (`Revision ... doesn't exist`, or a bogus "diverged") and its adopt would
/// rebase a range the launch repo has never heard of. Only minted copies are
/// asked; the launch checkout's own `.jj/repo` is a directory by definition.
pub(super) fn jj_detached_copy(path: &Path) -> Option<PathBuf> {
    if !crate::workspace::git_redirect_fence::is_minted_occupancy_copy(path) {
        return None;
    }
    let pointer = path.join(".jj").join("repo");
    pointer.is_dir().then_some(pointer)
}

/// Typed refusal for a copy that stopped being a workspace of the launch repo.
pub(super) fn jj_require_workspace(path: &Path) -> Result<(), VcsError> {
    match jj_detached_copy(path) {
        Some(pointer) => Err(VcsError::mint_unavailable(format!(
            "the copy is not a workspace of the launch repo: `{}` is a standalone jj repo",
            pointer.display()
        ))),
        None => Ok(()),
    }
}

fn recovery(detail: impl Into<String>) -> VcsError {
    VcsError::new(VcsErrorKind::RecoveryRequired, detail)
}

fn refused(detail: impl Into<String>) -> VcsError {
    VcsError::seal_failed(detail)
}

/// A validated full commit identity, safe to place inside a revset.
fn exact(id: &str) -> Result<String, VcsError> {
    if matches!(id.len(), 40 | 64) && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        Ok(format!("commit_id({})", id.to_ascii_lowercase()))
    } else {
        Err(refused("invalid JJ commit identity"))
    }
}

/// A validated full change identity in JJ's reverse-hex alphabet.
fn change(id: &str) -> Result<String, VcsError> {
    if id.len() == 32 && id.bytes().all(|byte| (b'k'..=b'z').contains(&byte)) {
        Ok(format!("change_id({id})"))
    } else {
        Err(refused("invalid JJ change identity"))
    }
}

/// One repository path as an exact fileset. Control characters are refused
/// rather than escaped.
fn file(path: &str) -> Result<String, VcsError> {
    if path.is_empty() || path.chars().any(char::is_control) {
        return Err(refused("unsupported JJ repository path"));
    }
    let mut quoted = String::from("root-file:\"");
    for character in path.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    Ok(quoted)
}

/// Every path a snapshot never stores: `.plak` content and secret files.
fn protected_fileset() -> String {
    format!(
        "{} | root-glob-i:'**/.plak/**'",
        super::git::secret_fileset()
    )
}

fn is_protected(path: &str) -> bool {
    path.split('/')
        .any(|name| name.eq_ignore_ascii_case(".plak"))
        || super::is_secret_git_path(path)
}

fn settings() -> [String; 10] {
    [
        "user.name=\"plak\"".to_owned(),
        "user.email=\"plak@local\"".to_owned(),
        "operation.hostname=\"local\"".to_owned(),
        "operation.username=\"plak\"".to_owned(),
        "signing.behavior=\"drop\"".to_owned(),
        "ui.paginate=\"never\"".to_owned(),
        "fsmonitor.backend=\"none\"".to_owned(),
        "snapshot.auto-update-stale=false".to_owned(),
        "snapshot.max-new-file-size=1073741824".to_owned(),
        format!("snapshot.auto-track=\"all() ~ ({})\"", protected_fileset()),
    ]
}

fn executable() -> Result<PathBuf, VcsError> {
    crate::workspace::git_redirect_fence::discover_real_jj()
        .map_err(|_| VcsError::mint_unavailable("jj CLI not found on PATH; install jj"))
}

/// Runs one bounded `jj` step in `cwd` and returns its stdout.
fn jj<S: AsRef<OsStr>>(
    cwd: &Path,
    write: bool,
    args: impl IntoIterator<Item = S>,
) -> Result<Vec<u8>, VcsError> {
    let timeout = if write { WRITE_TIMEOUT } else { QUERY_TIMEOUT };
    jj_within(cwd, write, args, timeout)
}

/// [`jj`] bounded by an explicit remaining timeout budget.
fn jj_within<S: AsRef<OsStr>>(
    cwd: &Path,
    write: bool,
    args: impl IntoIterator<Item = S>,
    timeout: Duration,
) -> Result<Vec<u8>, VcsError> {
    let config_home = super::private_scratch()
        .map_err(|error| refused(format!("JJ scratch directory: {error}")))?;
    let mut command = Command::new(executable()?);
    super::git::strip_git_environment(&mut command);
    for name in JJ_VARIABLES {
        command.env_remove(name);
    }
    // An empty private config home keeps the per-repository config, which JJ
    // stores beside the user config, out of every step.
    command
        .current_dir(cwd)
        .env("JJ_CONFIG", "/dev/null")
        .env("XDG_CONFIG_HOME", config_home.path())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["--no-pager", "--color=never", "--quiet"]);
    for setting in settings() {
        command.arg("--config").arg(setting);
    }
    command.args(args);
    let step_limit = if write { WRITE_TIMEOUT } else { QUERY_TIMEOUT };
    let output = super::git::capture_output(command, timeout.min(step_limit), None, OUTPUT_LIMIT);
    drop(config_home);
    let output = output.map_err(|error| {
        if write {
            recovery(format!(
                "JJ step outcome uncertain; recovery required: {error}"
            ))
        } else {
            refused(format!("JJ query failed: {error}"))
        }
    })?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let excerpt = super::git::stderr_excerpt(&output.stderr);
    Err(if excerpt.contains("working copy is stale") {
        recovery(format!(
            "JJ working copy recovery required; files preserved: {excerpt}"
        ))
    } else {
        refused(format!("JJ operation failed: {excerpt}"))
    })
}

fn text(bytes: Vec<u8>) -> Result<String, VcsError> {
    String::from_utf8(bytes).map_err(|_| refused("JJ printed non-UTF-8 output"))
}

/// One commit as JJ reports it.
#[derive(Clone, Debug)]
struct Commit {
    id: String,
    change: String,
    empty: bool,
    parents: Vec<String>,
}

fn parse_commits(output: &str) -> Result<Vec<Commit>, VcsError> {
    output
        .lines()
        .map(|line| {
            let mut fields = line.split(' ');
            let (Some(id), Some(change), Some(empty), Some(parents), None) = (
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
                fields.next(),
            ) else {
                return Err(refused("unrecognized JJ commit listing"));
            };
            Ok(Commit {
                id: id.to_owned(),
                change: change.to_owned(),
                empty: empty == "true",
                parents: parents
                    .split(',')
                    .filter(|parent| !parent.is_empty())
                    .map(str::to_owned)
                    .collect(),
            })
        })
        .collect()
}

/// A diff entry between two trees.
struct Entry {
    path: String,
    status: String,
    source: String,
    source_type: String,
    target_type: String,
    conflict: bool,
}

fn parse_entries(output: &str) -> Result<Vec<Entry>, VcsError> {
    let invalid = || refused("unrecognized JJ diff listing");
    output
        .lines()
        .map(|line| {
            let fields = line.split('\t').collect::<Vec<_>>();
            let [path, status, source, source_type, target_type, conflict] = fields[..] else {
                return Err(invalid());
            };
            let path = serde_json::from_str(path).map_err(|_| invalid())?;
            let source = serde_json::from_str(source).map_err(|_| invalid())?;
            Ok(Entry {
                path,
                status: status.to_owned(),
                source,
                source_type: source_type.to_owned(),
                target_type: target_type.to_owned(),
                conflict: conflict == "true",
            })
        })
        .collect()
}

fn parse_paths(output: &str) -> Result<Vec<String>, VcsError> {
    output
        .lines()
        .map(|line| serde_json::from_str(line).map_err(|_| refused("unrecognized JJ path listing")))
        .collect()
}

/// The JJ identity of a tree: its merged term ids and conflict labels, framed.
/// A resolved tree is its single Git tree id with no labels.
fn tree_content(ids: &[&str], labels: &[&str]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"plak-jj-tree-v1\0");
    for terms in [ids, labels] {
        hash.update((terms.len() as u64).to_be_bytes());
        for term in terms {
            hash.update((term.len() as u64).to_be_bytes());
            hash.update(term.as_bytes());
        }
    }
    let mut result = String::from("jj-tree-v1:");
    for byte in hash.finalize() {
        let _ = write!(result, "{byte:02x}");
    }
    result
}

/// The content identity of a raw Git commit object written by JJ.
fn commit_content(object: &[u8]) -> Result<String, VcsError> {
    let invalid = || refused("unrecognized JJ commit object");
    let headers = object
        .split(|byte| *byte == b'\n')
        .take_while(|line| !line.is_empty());
    let mut fields: Vec<(&[u8], Vec<u8>)> = Vec::new();
    for line in headers {
        if let Some(continued) = line.strip_prefix(b" ") {
            let (_, value) = fields.last_mut().ok_or_else(invalid)?;
            value.push(b'\n');
            value.extend_from_slice(continued);
        } else {
            let split = line
                .iter()
                .position(|byte| *byte == b' ')
                .unwrap_or(line.len());
            let value = line.get(split + 1..).unwrap_or_default().to_vec();
            fields.push((&line[..split], value));
        }
    }
    let field = |name: &[u8]| {
        fields
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| std::str::from_utf8(value).map_err(|_| invalid()))
            .transpose()
    };
    match field(b"jj:trees")? {
        Some(trees) => {
            let labels = field(b"jj:conflict-labels")?
                .map_or_default(|labels| labels.split('\n').collect::<Vec<_>>());
            Ok(tree_content(&trees.split(' ').collect::<Vec<_>>(), &labels))
        }
        None => Ok(tree_content(&[field(b"tree")?.ok_or_else(invalid)?], &[])),
    }
}

fn read_small(path: &Path) -> Result<Vec<u8>, VcsError> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(4097).read_to_end(&mut bytes))
        .map_err(|error| refused(format!("{}: {error}", path.display())))?;
    if bytes.len() > 4096 {
        return Err(refused(format!("{} is too large", path.display())));
    }
    while bytes.last().is_some_and(u8::is_ascii_whitespace) {
        bytes.pop();
    }
    Ok(bytes)
}

/// One JJ workspace: its root, the repository it belongs to, and that
/// repository's Git store.
struct Repo {
    root: PathBuf,
    directory: PathBuf,
    git_dir: PathBuf,
}

impl Repo {
    /// The JJ workspace containing `path`.
    fn open(path: &Path) -> Result<Self, VcsError> {
        jj_require_workspace(path)?;
        let root = path
            .ancestors()
            .find(|ancestor| ancestor.join(".jj").is_dir())
            .ok_or_else(|| VcsError::mint_unavailable("path is not inside a JJ workspace"))?
            .to_owned();
        if super::copy_layout_kind(path) == Some(super::SessionVcs::Jj)
            && (root != path || path.is_symlink())
        {
            return Err(refused("copy is not a JJ workspace root"));
        }
        let admin = root.join(".jj");
        let pointer = admin.join("repo");
        let metadata = pointer
            .symlink_metadata()
            .map_err(|_| VcsError::mint_unavailable("JJ workspace has no repository"))?;
        let directory = if metadata.is_dir() {
            pointer
        } else if metadata.is_file() {
            admin.join(OsStr::from_bytes(&read_small(&pointer)?))
        } else {
            return Err(VcsError::mint_unavailable(
                "unsupported JJ repository pointer",
            ));
        };
        let directory = directory
            .canonicalize()
            .map_err(|_| recovery("JJ workspace repository is missing; recovery required"))?;
        let store = directory.join("store");
        let target = read_small(&store.join("git_target")).map_err(|_| {
            VcsError::mint_unavailable("only Git-backed JJ repositories are supported")
        })?;
        let git_dir = store
            .join(OsStr::from_bytes(&target))
            .canonicalize()
            .map_err(|_| recovery("JJ Git store is missing; recovery required"))?;
        Ok(Self {
            root,
            directory,
            git_dir,
        })
    }

    fn same_repo(&self, other: &Self) -> bool {
        self.directory == other.directory
    }

    /// Serializes Plak's own steps in this repository, across threads and
    /// processes.
    fn lock(&self) -> Result<std::fs::File, VcsError> {
        use rustix::fs::{FlockOperation, Mode, OFlags};
        let locked = rustix::fs::open(
            self.directory.join("plak.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(std::fs::File::from)
        .and_then(|file| rustix::fs::flock(&file, FlockOperation::LockExclusive).map(|()| file));
        locked.map_err(|error| refused(format!("JJ repository lock: {error}")))
    }

    /// [`Self::lock`] bounded by `deadline` so lock contention never bypasses
    /// an operation's time budget.
    fn lock_within(&self, deadline: std::time::Instant) -> Result<std::fs::File, VcsError> {
        use rustix::fs::{Mode, OFlags};
        let file = rustix::fs::open(
            self.directory.join("plak.lock"),
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map(std::fs::File::from)
        .map_err(|error| recovery(format!("JJ repository lock: {error}")))?;
        match super::lock_exclusive_until(&file, deadline) {
            Ok(true) => Ok(file),
            Ok(false) => Err(recovery(
                "JJ repository lock exceeded its time budget; retained",
            )),
            Err(error) => Err(recovery(format!("JJ repository lock: {error}"))),
        }
    }

    fn jj<S: AsRef<OsStr>>(
        &self,
        write: bool,
        args: impl IntoIterator<Item = S>,
    ) -> Result<String, VcsError> {
        text(jj(&self.root, write, args)?)
    }

    fn jj_within<S: AsRef<OsStr>>(
        &self,
        write: bool,
        args: impl IntoIterator<Item = S>,
        timeout: Duration,
    ) -> Result<String, VcsError> {
        text(jj_within(&self.root, write, args, timeout)?)
    }

    /// Exactly one commit for `revset`, read without snapshotting.
    fn commit(&self, revset: &str) -> Result<Commit, VcsError> {
        let listed = self.jj(
            false,
            [
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                revset,
                "-T",
                COMMIT_TEMPLATE,
            ],
        )?;
        match <[Commit; 1]>::try_from(parse_commits(&listed)?) {
            Ok([commit]) => Ok(commit),
            Err(_) => Err(refused("JJ revision did not name exactly one commit")),
        }
    }

    fn commits(&self, revset: &str) -> Result<Vec<Commit>, VcsError> {
        parse_commits(&self.jj(
            false,
            [
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                revset,
                "-T",
                COMMIT_TEMPLATE,
            ],
        )?)
    }

    fn git_dir_arg(&self) -> Result<String, VcsError> {
        self.git_dir
            .to_str()
            .map(|dir| format!("--git-dir={dir}"))
            .ok_or_else(|| refused("JJ Git store path is not UTF-8"))
    }

    /// Content identities of `ids`, in order, from the exact Git objects.
    fn contents(&self, ids: &[&str]) -> Result<Vec<String>, VcsError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut input = String::new();
        for id in ids {
            exact(id)?;
            input.push_str(id);
            input.push('\n');
        }
        let output = super::git::git_query_stdin(
            &self.git_dir,
            &[&self.git_dir_arg()?, "cat-file", "--batch"],
            Some(input.as_bytes()),
        )
        .map_err(|error| refused(format!("JJ commit objects could not be read: {error}")))?;
        if !output.status.success() {
            return Err(refused("JJ commit objects could not be read"));
        }
        let mut rest = output.stdout.as_slice();
        let mut contents = Vec::with_capacity(ids.len());
        for _ in ids {
            let invalid = || refused("JJ commit object is missing or not a commit");
            let end = rest
                .iter()
                .position(|byte| *byte == b'\n')
                .ok_or_else(invalid)?;
            let header = std::str::from_utf8(&rest[..end]).map_err(|_| invalid())?;
            let mut fields = header.split(' ');
            let (Some(_), Some("commit"), Some(size)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(invalid());
            };
            let size: usize = size.parse().map_err(|_| invalid())?;
            let object = rest.get(end + 1..end + 1 + size).ok_or_else(invalid)?;
            contents.push(commit_content(object)?);
            rest = rest.get(end + 2 + size..).unwrap_or_default();
        }
        Ok(contents)
    }

    fn describe(&self, commit: &Commit) -> Result<VcsSnapshot, VcsError> {
        let content = self
            .contents(&[commit.id.as_str()])?
            .pop()
            .ok_or_else(|| refused("JJ commit object could not be read"))?;
        Ok(VcsSnapshot {
            history_left_base: false,
            commit: commit.id.clone(),
            content,
            change_id: Some(commit.change.clone()),
        })
    }

    /// Paths of `revset` matching the protected fileset.
    fn protected_paths(&self, revset: &str) -> Result<Vec<String>, VcsError> {
        parse_paths(&self.jj(
            false,
            [
                "--ignore-working-copy",
                "file",
                "list",
                "-r",
                revset,
                "-T",
                "json(path) ++ \"\\n\"",
                &protected_fileset(),
            ],
        )?)
    }

    /// Refuses before JJ can store changed bytes of a tracked protected path.
    fn guard_tracked_protected(&self) -> Result<(), VcsError> {
        for path in self.protected_paths("@")? {
            let recorded = jj(
                &self.root,
                false,
                [
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "-r",
                    "@",
                    &file(&path)?,
                ],
            )?;
            let on_disk = std::fs::symlink_metadata(self.root.join(&path))
                .ok()
                .filter(std::fs::Metadata::is_file)
                .and_then(|_| std::fs::read(self.root.join(&path)).ok());
            if on_disk.as_deref() != Some(recorded.as_slice()) {
                return Err(refused(
                    "snapshot refused changes to a tracked secret path; working files preserved",
                ));
            }
        }
        Ok(())
    }

    /// Records the working copy and returns its commit.
    fn snapshot_commit(&self) -> Result<Commit, VcsError> {
        self.guard_tracked_protected()?;
        let listed = self.jj(
            true,
            ["log", "--no-graph", "-r", "@", "-T", COMMIT_TEMPLATE],
        )?;
        match <[Commit; 1]>::try_from(parse_commits(&listed)?) {
            Ok([commit]) => Ok(commit),
            Err(_) => Err(refused("JJ working copy did not name exactly one commit")),
        }
    }

    fn snapshot(&self) -> Result<VcsSnapshot, VcsError> {
        let commit = self.snapshot_commit()?;
        self.describe(&commit)
    }

    fn read_pin(&self, reference: &str) -> Result<Option<String>, VcsError> {
        self.read_pin_within(reference, super::git::GIT_QUERY_TIMEOUT)
    }

    fn read_pin_within(
        &self,
        reference: &str,
        timeout: Duration,
    ) -> Result<Option<String>, VcsError> {
        super::pins::check_name(reference)?;
        let output = super::git::git_query_within(
            &self.git_dir,
            &[
                &self.git_dir_arg()?,
                "rev-parse",
                "--verify",
                "--quiet",
                "--end-of-options",
                &format!("{reference}^{{commit}}"),
            ],
            timeout.min(super::git::GIT_QUERY_TIMEOUT),
        )
        .map_err(|error| refused(format!("provenance ref could not be read: {error}")))?;
        match output.status.code() {
            Some(0) => Ok(Some(
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )),
            Some(1) => Ok(None),
            _ => Err(refused("provenance ref could not be read")),
        }
    }

    fn update_pins(
        &self,
        refs: &[(String, Option<&str>)],
        create_only: bool,
    ) -> Result<(), VcsError> {
        self.update_pins_within(refs, create_only, WRITE_TIMEOUT)
    }

    fn update_pins_within(
        &self,
        refs: &[(String, Option<&str>)],
        create_only: bool,
        timeout: Duration,
    ) -> Result<(), VcsError> {
        super::pins::update_reserved_in_within(
            &self.git_dir,
            &[&self.git_dir_arg()?],
            refs,
            create_only,
            timeout.min(WRITE_TIMEOUT),
        )
    }

    /// Abandons visible commits by change id; already hidden ones are skipped.
    fn abandon(&self, changes: &[String]) -> Result<(), VcsError> {
        let mut revsets = Vec::with_capacity(changes.len());
        for id in changes {
            revsets.push(change(id)?);
        }
        if revsets.is_empty() {
            return Ok(());
        }
        let union = revsets.join(" | ");
        if self.commits(&union)?.is_empty() {
            return Ok(());
        }
        self.jj(
            true,
            [
                "--ignore-working-copy",
                "abandon",
                "--ignore-immutable",
                &union,
            ],
        )?;
        Ok(())
    }

    /// Creates a commit on `parents` with `tree`'s exact tree and returns its
    /// change id; it never touches the working copy.
    fn new_commit(
        &self,
        parents: &[String],
        tree: &str,
        description: &str,
    ) -> Result<String, VcsError> {
        let nonce = uuid::Uuid::new_v4().simple().to_string();
        let mut args = vec![
            "--ignore-working-copy".to_owned(),
            "new".to_owned(),
            "--no-edit".to_owned(),
            "-m".to_owned(),
            format!("plak scratch {nonce}"),
        ];
        let mut first = String::new();
        for parent in parents {
            let parent = exact(parent)?;
            args.push("-r".to_owned());
            args.push(parent.clone());
            if first.is_empty() {
                first = parent;
            }
        }
        if first.is_empty() {
            return Err(refused("JJ commit needs a parent"));
        }
        self.jj(true, &args)?;
        let created = self.commit(&format!(
            "children({first}) & description(exact:\"plak scratch {nonce}\\n\")"
        ))?;
        let target = change(&created.change)?;
        self.jj(
            true,
            [
                "--ignore-working-copy",
                "restore",
                "--ignore-immutable",
                "--from",
                &exact(tree)?,
                "--into",
                &target,
            ],
        )?;
        self.jj(
            true,
            [
                "--ignore-working-copy",
                "describe",
                "--ignore-immutable",
                "-m",
                description,
                &target,
            ],
        )?;
        Ok(created.change)
    }
}

pub(super) fn jj_snapshot(path: &Path) -> Result<VcsSnapshot, VcsError> {
    let repo = Repo::open(path)?;
    let _lock = repo.lock()?;
    repo.snapshot()
}

/// Whether the immutable candidate is an ancestor of the copy's working-copy
/// commit.
pub fn jj_copy_is_over_candidate(
    launch: &Path,
    agent_id: &str,
    candidate: &VcsSnapshot,
) -> Result<bool, VcsError> {
    let launch = Repo::open(launch)?;
    let copy = Repo::open(&launch.root.join(".plak/workspaces").join(agent_id))?;
    if !launch.same_repo(&copy) {
        return Err(recovery("copy no longer belongs to the launch repository"));
    }
    let _lock = launch.lock()?;
    let candidate = exact(&candidate.commit)?;
    copy.commit(&candidate)?;
    Ok(!copy.commits(&format!("{candidate} & ::@"))?.is_empty())
}

/// Compares the copy's recorded working files against the minted base tree.
pub fn jj_diverged_from_base(
    path: &Path,
    base_change_id: Option<&str>,
    base_commit: &str,
) -> Result<bool, VcsError> {
    let _ = base_change_id;
    let repo = Repo::open(path)?;
    let _lock = repo.lock()?;
    validate_jj_copy_base(path, base_commit)?;
    let current = repo.snapshot()?;
    let base = repo.commit(&exact(base_commit)?)?;
    Ok(current.content != repo.describe(&base)?.content)
}

pub(super) fn jj_adopt(request: &super::AdoptRequest<'_>) -> Result<AdoptLanding, AdoptFailure> {
    adopt::adopt(request)
}

/// Whether the working-copy commit changes anything relative to its parents.
/// Any failure is reported as dirty.
pub(super) fn jj_workspace_dirty(path: &Path) -> bool {
    (|| {
        let repo = Repo::open(path)?;
        let _lock = repo.lock()?;
        Ok::<_, VcsError>(!repo.snapshot_commit()?.empty)
    })()
    .unwrap_or(true)
}

/// What a project's folder read asks of a JJ workspace.
pub(super) struct FolderFacts {
    /// Files the working-copy commit changes. Absent when it could not be
    /// recorded; the rest then describes the last recorded one.
    pub(super) uncommitted: Option<u64>,
    /// The working-copy commit's parents.
    pub(super) parents: Vec<String>,
    /// The nearest local bookmarks at or below the working copy, by name.
    pub(super) bookmarks: Vec<String>,
}

/// Reads `path`'s workspace. Like `jj status`, it records the working copy
/// in JJ's own operation log first; no file or bookmark changes.
pub(super) fn folder(path: &Path) -> Result<FolderFacts, VcsError> {
    let repo = Repo::open(path)?;
    let _lock = repo.lock()?;
    let recorded = repo.snapshot_commit().is_ok();
    let log = |revset, template| {
        repo.jj(
            false,
            [
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "-r",
                revset,
                "-T",
                template,
            ],
        )
    };
    let changed = log("@", "self.diff().files().len() ++ \"\\n\"")?;
    let mut bookmarks = parse_paths(&log(
        "heads(::@ & bookmarks())",
        r#"local_bookmarks.map(|b| json(b.name()) ++ "\n").join("")"#,
    )?)?;
    bookmarks.sort();
    Ok(FolderFacts {
        uncommitted: recorded.then(|| changed.trim().parse().ok()).flatten(),
        parents: repo.commit("@")?.parents,
        bookmarks,
    })
}

/// Non-empty commits only the child has since `base`, and those the parent
/// has gained since `base`'s parents, other than copies of `base`'s tree.
pub(super) fn jj_ahead_behind(
    child: &Path,
    parent: &Path,
    base: Option<&str>,
) -> Option<(u64, u64)> {
    let base = exact(base?).ok()?;
    let child = Repo::open(child).ok()?;
    let parent = Repo::open(parent).ok()?;
    if !child.same_repo(&parent) {
        return None;
    }
    let _lock = child.lock().ok()?;
    let base_commit = child.commit(&base).ok()?;
    let base_content = child.describe(&base_commit).ok()?.content;
    let ahead = child
        .commits(&format!("(::@ ~ ::{base}) ~ empty()"))
        .ok()?
        .len();
    let gained = parent
        .commits(&format!("(::@ ~ ::parents({base})) ~ empty()"))
        .ok()?;
    let ids = gained
        .iter()
        .map(|commit| commit.id.as_str())
        .collect::<Vec<_>>();
    let behind = parent
        .contents(&ids)
        .ok()?
        .iter()
        .filter(|content| **content != base_content)
        .count();
    Some((u64::try_from(ahead).ok()?, u64::try_from(behind).ok()?))
}

/// Proves the copy still owns the exact recorded base, independent of ancestry.
pub fn validate_jj_copy_base(path: &Path, base: &str) -> Result<(), VcsError> {
    let repo = Repo::open(path)?;
    exact(base)?;
    let id = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| refused("invalid copy path"))?;
    let (namespace, agent) =
        super::copy_namespace_owner(&repo.git_dir, id).map_err(|error| recovery(error.detail))?;
    let reference = super::copy_base_ref(&namespace, &agent);
    if repo.read_pin(&reference)?.as_deref() != Some(base) {
        return Err(recovery(
            "jj copy base provenance is missing or differs; inspect the retained copy",
        ));
    }
    Ok(())
}

pub(super) fn history_left_base(path: &Path, base: &str, sealed: &str) -> Result<bool, VcsError> {
    let repo = Repo::open(path)?;
    let (base, sealed) = (exact(base)?, exact(sealed)?);
    repo.commit(&base)?;
    repo.commit(&sealed)?;
    Ok(repo.commits(&format!("{base} & ::{sealed}"))?.is_empty())
}

pub(super) fn pin_references(
    path: &Path,
    namespace: &str,
    refs: &[(String, Option<&str>)],
    create_only: bool,
) -> Result<(), VcsError> {
    let repo = Repo::open(path)?;
    let _lock = repo.lock()?;
    let _namespace = super::reserve_candidate_namespace(&repo.git_dir, namespace)
        .map_err(|error| recovery(error.detail))?;
    repo.update_pins(refs, create_only)
}

pub(super) fn seal(
    path: &Path,
    namespace: &str,
    candidate: &str,
    base: &str,
) -> Result<VcsSnapshot, VcsError> {
    let reference = super::candidate_ref(namespace, candidate);
    let base_reference = super::candidate_base_ref(namespace, candidate);
    let create_only = candidate.starts_with("failed-");
    (|| {
        let repo = Repo::open(path)?;
        let _lock = repo.lock()?;
        if crate::workspace::git_redirect_fence::is_minted_jj_copy(path) {
            validate_jj_copy_base(path, base)?;
        }
        let _namespace = super::reserve_candidate_namespace(&repo.git_dir, namespace)
            .map_err(|error| recovery(error.detail))?;
        if create_only {
            for name in [&reference, &base_reference] {
                if repo.read_pin(name)?.is_some() {
                    return Err(refused("create-only provenance pin already exists"));
                }
            }
        }
        let sealed = repo.snapshot()?;
        repo.update_pins(
            &[
                (reference.clone(), Some(sealed.commit.as_str())),
                (base_reference.clone(), Some(base)),
            ],
            create_only,
        )?;
        Ok(sealed)
    })()
    .map_err(|mut error: VcsError| {
        error.detail = format!("{reference}: {}", error.detail);
        error
    })
}

pub(super) fn mint(request: &super::MintRequest<'_>) -> Result<MintedCopy, VcsError> {
    let super::MintRequest {
        launch,
        agent_id,
        parent_cwd,
        base,
        namespace,
        ..
    } = *request;
    let tree8 = namespace
        .get(..8)
        .ok_or_else(|| VcsError::mint_unavailable("invalid tree namespace"))?;
    let names = super::copy_names(tree8, agent_id);
    if super::branch_of_copy_dir(&names.dir).is_none() {
        return Err(VcsError::mint_unavailable("invalid copy identity"));
    }
    let launch_repo = Repo::open(launch)?;
    let parent = Repo::open(parent_cwd)?;
    if !parent.same_repo(&launch_repo) {
        return Err(VcsError::mint_unavailable(
            "mint parent belongs to a different JJ repository",
        ));
    }
    let dest = launch_repo.root.join(".plak/workspaces").join(&names.dir);
    let _lock = parent.lock()?;
    let _namespace = super::reserve_copy_namespace(&parent.git_dir, namespace)?;
    let head = parent.snapshot_commit()?;
    let exclude = parent.git_dir.join("info/exclude");
    if let Some(info) = exclude.parent() {
        std::fs::create_dir_all(info).map_err(|_| refused("Git info directory unavailable"))?;
    }
    if exclude
        .symlink_metadata()
        .is_ok_and(|metadata| !metadata.is_file())
    {
        return Err(refused("unsupported Git info/exclude file"));
    }
    super::append_exclude_lines(&exclude)?;
    let supplied = match base {
        Some(base) => Some(parent.commit(&exact(&base.commit)?)?),
        None => None,
    };
    let source = supplied.as_ref().unwrap_or(&head);
    if !parent.protected_paths(&exact(&source.id)?)?.is_empty() {
        return Err(refused(
            "mint refused a base with a protected tracked path; working files preserved",
        ));
    }
    if dest
        .try_exists()
        .map_err(|error| refused(error.to_string()))?
    {
        return Err(refused("workspace destination already exists"));
    }
    // Never follow a planted link out of the launch checkout.
    let workspaces = launch_repo.root.join(".plak/workspaces");
    for directory in [launch_repo.root.join(".plak"), workspaces] {
        match std::fs::create_dir(&directory) {
            Ok(()) => {}
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && directory
                        .symlink_metadata()
                        .is_ok_and(|metadata| metadata.is_dir()) => {}
            Err(_) => return Err(refused("workspace directory could not be created")),
        }
    }
    let minted = (|| {
        let mut add = vec![
            OsString::from("workspace"),
            "add".into(),
            "--no-colocate".into(),
            "--name".into(),
            names.jj_workspace.clone().into(),
        ];
        if let Some(base) = &supplied {
            add.extend(["-r".into(), exact(&base.id)?.into()]);
        } else {
            add.extend(["-m".into(), format!("plak base {}", names.dir).into()]);
            for parent_id in &head.parents {
                add.extend(["-r".into(), exact(parent_id)?.into()]);
            }
        }
        add.push(dest.clone().into_os_string());
        parent.jj(true, &add)?;
        let copy = Repo::open(&dest)?;
        if !copy.same_repo(&parent) {
            return Err(recovery("new workspace points at a different repository"));
        }
        let base = if let Some(base) = supplied {
            base
        } else {
            // The copy starts on a sibling of the parent's working-copy
            // commit, so the parent's later edits never rebase the copy.
            copy.jj(
                true,
                ["restore", "--from", &exact(&head.id)?, "--into", "@"],
            )?;
            copy.jj(true, ["new"])?;
            copy.commit("@-")?
        };
        let described = copy.describe(&base)?;
        copy.update_pins(
            &[(
                super::copy_base_ref(namespace, agent_id),
                Some(described.commit.as_str()),
            )],
            false,
        )?;
        crate::workspace::git_redirect_fence::install_jj(&dest, &described.commit)
            .map_err(refused)?;
        crate::workspace::git_redirect_fence::install(&dest).map_err(refused)?;
        Ok(described)
    })();
    match minted {
        Ok(base) => Ok(MintedCopy {
            path: dest,
            branch: Some(names.jj_workspace),
            base,
        }),
        Err(error) if dest.symlink_metadata().is_ok() => Err(recovery(format!(
            "workspace initialization incomplete; recovery required; retained at {}: {}",
            dest.display(),
            error.detail
        ))),
        Err(error) => Err(error),
    }
}

/// Proves a copy holds nothing beyond `sealed` before its removal: once the
/// working copy is recorded, every file in it is in the working-copy commit,
/// the root build cache or Plak's own fence, and that commit's content is the
/// seal's. JJ has no index, so no staged second version can hide work.
pub(super) fn check_reclaimable(path: &Path, sealed: Option<&VcsSnapshot>) -> Result<(), VcsError> {
    let uncovered = |detail: &str| {
        VcsError::reclamation_refused(super::ReclamationRefusal::StaticCoverage, detail)
    };
    let id = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| VcsError::mint_unavailable("workspace path has no identity"))?;
    let repo = Repo::open(path)?;
    if repo.root != path {
        return Err(VcsError::mint_unavailable(
            "copy is not a JJ workspace root; retained",
        ));
    }
    let (namespace, agent) = super::copy_namespace_owner(&repo.git_dir, id)?;
    let base = repo.read_pin(&super::copy_base_ref(&namespace, &agent))?;
    let _lock = repo.lock()?;
    let current = repo.snapshot()?;
    let tracked = parse_paths(&repo.jj(
        false,
        [
            "--ignore-working-copy",
            "file",
            "list",
            "-r",
            "@",
            "-T",
            "json(path) ++ \"\\n\"",
        ],
    )?)?
    .into_iter()
    .collect::<std::collections::BTreeSet<_>>();
    let unreadable = |_| VcsError::mint_unavailable("copy contents could not be listed; retained");
    let mut directories = vec![PathBuf::new()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(path.join(&directory)).map_err(unreadable)? {
            let entry = entry.map_err(unreadable)?;
            let relative = directory.join(entry.file_name());
            let kind = entry.file_type().map_err(unreadable)?;
            // A directory or special file holds no bytes of its own, except a
            // nested `.git` or `.jj` marker which indicates an embedded
            // repository that JJ sealing does not cover.
            let file_name = entry.file_name();
            if file_name == OsStr::new(".git")
                || (file_name == OsStr::new(".jj") && relative != Path::new(".jj"))
            {
                return Err(uncovered(
                    "nested repository content is not covered by sealing; workspace retained",
                ));
            }
            if kind.is_dir() {
                if relative != Path::new(".jj") {
                    if relative.starts_with("target")
                        && super::is_bare_git_dir(&path.join(&relative))
                    {
                        return Err(uncovered(
                            "nested repository content is not covered by sealing; workspace retained",
                        ));
                    }
                    directories.push(relative);
                }
                continue;
            }
            if !kind.is_file() && !kind.is_symlink() {
                continue;
            }
            let name = relative.to_str().ok_or_else(|| {
                uncovered("a non-UTF-8 path is not covered by sealing; workspace retained")
            })?;
            if tracked.contains(name)
                || crate::workspace::git_redirect_fence::ignored_path_is_managed(
                    path,
                    &relative,
                    base.as_deref(),
                )
            {
                continue;
            }
            if crate::workspace::git_redirect_fence::is_fence_path(&relative) {
                return Err(uncovered(&format!(
                    "{}; workspace retained",
                    crate::workspace::git_redirect_fence::FENCE_NOT_INSTALLED
                )));
            }
            if super::is_secret_git_path(name) {
                return Err(uncovered(
                    "secret content is not covered by sealing; workspace retained",
                ));
            }
            if kind.is_symlink() && relative == Path::new("target") {
                return Err(uncovered(
                    "untracked content is not covered by sealing; workspace retained",
                ));
            }
            if !relative.starts_with("target") {
                return Err(uncovered(
                    "untracked content is not covered by sealing; workspace retained",
                ));
            }
        }
    }
    if let Some(sealed) = sealed
        && current.content != sealed.content
    {
        return Err(VcsError::reclamation_refused(
            super::ReclamationRefusal::ChangedAfterSeal,
            "workspace changed after sealing; workspace retained",
        ));
    }
    Ok(())
}

/// Forgets the copy's workspace, abandons its unused frozen base, removes
/// the directory, then drops the base pin. Candidate pins are untouched.
#[cfg(test)]
pub(super) fn forget(launch: &Path, path: &Path, namespace: &str) -> Result<(), VcsError> {
    forget_within(
        launch,
        path,
        namespace,
        std::time::Instant::now() + WRITE_TIMEOUT,
    )
}

/// Reads a small regular file under `{dir}/.jj` without following symlinks.
fn read_small_nofollow(path: &Path, limit: usize) -> Option<Vec<u8>> {
    use rustix::fs::{Mode, OFlags};
    use std::io::Read as _;

    let fd = rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = std::fs::File::from(fd);
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() <= limit).then_some(bytes)
}

fn read_protobuf_varint(bytes: &[u8], offset: &mut usize) -> Option<u64> {
    let mut value = 0_u64;
    let mut shift = 0_u32;
    loop {
        let byte = *bytes.get(*offset)?;
        *offset += 1;
        value |= u64::from(byte & 0x7f).checked_shl(shift)?;
        if byte & 0x80 == 0 {
            return Some(value);
        }
        shift = shift.checked_add(7)?;
        if shift >= 64 {
            return None;
        }
    }
}

/// Reads the JJ workspace name recorded in `{dir}/.jj/working_copy/checkout`
/// (JJ `local_working_copy.proto::Checkout`, field 3 `workspace_name`),
/// without following symlinks. Works both before and after `jj workspace forget`.
fn checkout_workspace_name(dir: &Path) -> Option<String> {
    let jj_dir = dir.join(".jj");
    if !jj_dir.symlink_metadata().is_ok_and(|meta| meta.is_dir())
        || !jj_dir
            .join("repo")
            .symlink_metadata()
            .is_ok_and(|meta| meta.is_file())
    {
        return None;
    }
    let wc_dir = jj_dir.join("working_copy");
    if !wc_dir.symlink_metadata().is_ok_and(|meta| meta.is_dir()) {
        return None;
    }
    if read_small_nofollow(&wc_dir.join("type"), 64).as_deref() != Some(b"local".as_slice()) {
        return None;
    }
    let bytes = read_small_nofollow(&wc_dir.join("checkout"), 4096)?;
    let mut offset = 0;
    let mut workspace_name = None;
    while offset < bytes.len() {
        let tag = read_protobuf_varint(&bytes, &mut offset)?;
        let field = tag >> 3;
        let wire_type = tag & 0x7;
        match wire_type {
            0 => {
                read_protobuf_varint(&bytes, &mut offset)?;
            }
            1 => {
                offset = offset.checked_add(8)?;
                if offset > bytes.len() {
                    return None;
                }
            }
            2 => {
                let len = usize::try_from(read_protobuf_varint(&bytes, &mut offset)?).ok()?;
                let end = offset.checked_add(len)?;
                let slice = bytes.get(offset..end)?;
                offset = end;
                if field == 3 {
                    workspace_name = Some(std::str::from_utf8(slice).ok()?.to_owned());
                }
            }
            5 => {
                offset = offset.checked_add(4)?;
                if offset > bytes.len() {
                    return None;
                }
            }
            _ => return None,
        }
    }
    workspace_name
}

pub(super) fn forget_within(
    launch: &Path,
    path: &Path,
    namespace: &str,
    deadline: std::time::Instant,
) -> Result<(), VcsError> {
    let remaining = || -> Result<Duration, VcsError> {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            Err(recovery(
                "workspace unmint exceeded its time budget; retained",
            ))
        } else {
            Ok(left)
        }
    };
    let id = path
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| VcsError::mint_unavailable("workspace path has no identity"))?;
    let (tree8, agent) = super::names::copy_parts(id)
        .ok_or_else(|| VcsError::mint_unavailable("unrecognized copy identity; retained"))?;
    if namespace.get(..8) != Some(tree8) {
        return Err(VcsError::mint_unavailable(
            "copy belongs to another namespace; retained",
        ));
    }
    remaining()?;
    let launch = Repo::open(launch)?;
    let presence = super::verified_copy_path(&launch.root, "workspaces", id, path)?;
    let _lock = launch.lock_within(deadline)?;
    let _namespace =
        super::verify_existing_copy_namespace_within(&launch.git_dir, namespace, deadline)?;
    let name = super::copy_names(tree8, agent).jj_workspace;
    let base_ref = super::copy_base_ref(namespace, agent);
    let base = launch.read_pin_within(&base_ref, remaining()?)?;
    let registered = parse_paths(&launch.jj_within(
        false,
        [
            "--ignore-working-copy",
            "workspace",
            "list",
            "-T",
            "json(name) ++ \"\\n\"",
        ],
        remaining()?,
    )?)?
    .contains(&name);
    if base.is_none() {
        if matches!(presence, super::CopyPresence::Dir(_)) || registered {
            return Err(recovery("copy has no Plak ownership pin; retained"));
        }
        return Ok(());
    }
    if let super::CopyPresence::Dir(ref dir) = presence {
        if checkout_workspace_name(dir).as_deref() != Some(name.as_str()) {
            return Err(recovery(
                "copy directory does not match this JJ workspace identity; retained",
            ));
        }
        let copy = Repo::open(dir)?;
        if !launch.same_repo(&copy) {
            return Err(recovery("copy no longer belongs to the launch repository"));
        }
        if registered {
            let current = parse_paths(&copy.jj_within(
                false,
                [
                    "--ignore-working-copy",
                    "workspace",
                    "list",
                    "-T",
                    "if(target.current_working_copy(), json(name) ++ \"\\n\", \"\")",
                ],
                remaining()?,
            )?)?;
            if current.as_slice() != [name.as_str()] {
                return Err(recovery(
                    "copy directory belongs to a different JJ workspace; retained",
                ));
            }
        }
    }
    // Forget registration before deleting the directory (spec 03 §6.2).
    if registered {
        launch.jj_within(
            true,
            [
                "--ignore-working-copy",
                "workspace",
                "forget",
                name.as_str(),
            ],
            remaining()?,
        )?;
    }
    // Delete directory contents keeping `{dir}/.jj` until last so a partial
    // failure keeps workspace identity + `base_ref` for clean retry.
    if let super::CopyPresence::Dir(ref dir) = presence {
        super::remove_dir_contents_except(dir, Some(OsStr::new(".jj")), deadline)?;
        super::remove_dir_within(dir, deadline)?;
    }
    if let Some(base) = base {
        // Only a visible frozen base nothing builds on any more is abandoned.
        let revset = exact(&base)?;
        let frozen = launch
            .jj_within(
                false,
                [
                    "--ignore-working-copy",
                    "log",
                    "--no-graph",
                    "-r",
                    &format!("{revset} & visible_heads()"),
                    "-T",
                    "description.first_line()",
                ],
                remaining()?,
            )
            .map_err(|error| recovery(format!("forgotten workspace base: {}", error.detail)))?;
        if frozen.starts_with("plak base ") {
            launch.jj_within(
                true,
                [
                    "--ignore-working-copy",
                    "abandon",
                    "--ignore-immutable",
                    &revset,
                ],
                remaining()?,
            )?;
        }
    }
    launch
        .update_pins_within(&[(base_ref, None)], false, remaining()?)
        .map_err(|error| {
            recovery(format!(
                "remove forgotten workspace base pin: {}",
                error.detail
            ))
        })?;
    Ok(())
}

/// The exact commit `id` when the repository at `path` knows it.
#[cfg(test)]
pub(super) fn resolve(path: &Path, id: &str) -> Option<String> {
    let repo = Repo::open(path).ok()?;
    Some(repo.commit(&exact(id).ok()?).ok()?.id)
}
