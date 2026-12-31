use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Component, Path, PathBuf};

use plakous_model::{Digest, DigestDomain, sha256_hex};

use super::process::{Executor, Output};
use super::{ChangesContent, ChangesRefusal, ChangesRepository, MAX_CHANGES_INPUT_BYTES};
use crate::environment::backend::{ExecutionWorkspace, workspace};

static FILESYSTEM_LANES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

/// What git strips from the end of a pointer file (`gitdir`, `commondir`).
const GIT_ENDS: &[char] = &['\n', '\r'];

/// Maximum entries examined while auditing a git directory for symlinks.
const MAX_GIT_DIR_ENTRIES: usize = 1_000_000;

/// Maximum bytes read from a git pack/reftable name list.
const MAX_LIST_BYTES: u64 = 16 * 1024 * 1024;

/// Config keys that can redirect git outside the repository or run repository
/// filter commands during `status` / `diff`.
const FORBIDDEN_CONFIG: &str = concat!(
    r"^(include(if\..*)?\.path",
    r"|core\.(worktree|excludesfile|attributesfile|bare)",
    r"|diff\.orderfile",
    r"|extensions\.refstorage",
    r"|filter\..*\.(clean|smudge|process)",
    r"|attr\.tree)$",
);

#[derive(Clone, Copy, Eq, PartialEq)]
enum Layout {
    Main,
    Worktree,
    Submodule,
}

#[derive(Clone)]
pub(super) struct Repository {
    pub identity: ChangesRepository,
    /// The repository's own empty tree, the diff base of an unborn branch.
    pub empty_tree: String,
    pub executor: Executor,
}

pub(super) async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> Result<T, ChangesRefusal> + Send + 'static,
) -> Result<T, ChangesRefusal> {
    let permit = FILESYSTEM_LANES
        .acquire()
        .await
        .map_err(|_| ChangesRefusal::Io)?;
    tokio::task::spawn_blocking(move || {
        // A cancelled request must not release capacity while an OS filesystem
        // call is still blocked in this detached worker.
        let _permit = permit;
        operation()
    })
    .await
    .map_err(|_| ChangesRefusal::Io)?
}

impl Repository {
    pub async fn discover(
        workspace: ExecutionWorkspace,
        known: Option<PathBuf>,
        executor: Executor,
    ) -> Result<Self, ChangesRefusal> {
        let audit_control = executor.clone();
        let (identity, layout) = blocking(move || {
            workspace::verified_workspace_root(&workspace).map_err(|_| ChangesRefusal::Conflict)?;
            let (identity, layout) = identify(workspace.root(), known.as_deref())?;
            audit_git_dirs(&identity, &audit_control)?;
            Ok((identity, layout))
        })
        .await?;
        audit_configs(&executor, &identity, layout).await?;
        let mut repo = Self {
            identity,
            empty_tree: String::new(),
            executor,
        };
        // Git must agree with the checkout this read identified; discovery
        // never climbs from a subdirectory into an enclosing repository.
        let paths = repo
            .query(
                &[
                    "rev-parse",
                    "--path-format=absolute",
                    "--absolute-git-dir",
                    "--show-toplevel",
                    "--git-common-dir",
                ],
                16 * 1024,
            )
            .await?;
        if !paths.success {
            return Err(ChangesRefusal::UnsafeRepository);
        }
        let paths = String::from_utf8(paths.bytes).map_err(|_| ChangesRefusal::UnsafeRepository)?;
        let expected = [
            &repo.identity.git_dir,
            &repo.identity.toplevel,
            &repo.identity.common_dir,
        ];
        if paths
            .lines()
            .map(Path::new)
            .ne(expected.into_iter().map(PathBuf::as_path))
        {
            return Err(ChangesRefusal::UnsafeRepository);
        }
        repo.empty_tree = text(
            repo.query(&["hash-object", "-t", "tree", "--stdin"], 128)
                .await?
                .bytes,
        )?;
        if !super::types::object(&repo.empty_tree) {
            return Err(ChangesRefusal::VcsUnavailable);
        }
        Ok(repo)
    }

    pub async fn query(&self, args: &[&str], cap: usize) -> Result<Output, ChangesRefusal> {
        self.executor.check()?;
        self.executor
            .run(&self.identity.toplevel, Some(&self.identity), args, cap)
            .await
    }

    pub fn pathspec(&self, path: Option<&str>) -> Result<String, ChangesRefusal> {
        let prefix = self
            .identity
            .workspace
            .strip_prefix(&self.identity.toplevel)
            .map_err(|_| ChangesRefusal::UnsafeRepository)?;
        let relative = path.map_or_else(|| prefix.to_path_buf(), |path| prefix.join(path));
        Ok(relative
            .to_str()
            .ok_or(ChangesRefusal::UnsafeRepository)?
            .to_owned())
    }

    pub async fn index_identity(&self) -> Result<String, ChangesRefusal> {
        let path = self.identity.git_dir.join("index");
        let control = self.executor.clone();
        blocking(move || {
            control.check()?;
            match workspace::open_regular(&path) {
                Ok(file) => hash(file, 16 * 1024 * 1024),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    Ok(sha256_hex(&[b"absent index"]))
                }
                Err(_) => Err(ChangesRefusal::Io),
            }
        })
        .await
    }
}

/// The current work-tree content of one status entry, read without following
/// links and refused when it is not a regular file.
pub(super) async fn content(
    workspace: &ExecutionWorkspace,
    path: &str,
) -> Result<ChangesContent, ChangesRefusal> {
    super::types::relative(path)?;
    let workspace = workspace.clone();
    let path = path.to_owned();
    blocking(move || {
        let full = match workspace::locate(&workspace, Path::new(&path)) {
            Ok((full, Some(metadata))) if metadata.is_file() => full,
            Ok((_, None)) => return Ok(ChangesContent::Missing),
            Err(error) if error.kind() == crate::ExecutionBackendErrorKind::NotFound => {
                return Ok(ChangesContent::Missing);
            }
            Ok(_) | Err(_) => return Ok(ChangesContent::Unsupported),
        };
        let Ok(file) = workspace::open_regular(&full) else {
            return Err(ChangesRefusal::Conflict);
        };
        let metadata = file.metadata().map_err(|_| ChangesRefusal::Io)?;
        let size = metadata.len();
        if size > MAX_CHANGES_INPUT_BYTES {
            return Ok(ChangesContent::TooLarge { size });
        }
        Ok(ChangesContent::File {
            size,
            digest: sha256_hex(&[
                b"git-worktree-input\0",
                hash(file, MAX_CHANGES_INPUT_BYTES)?.as_bytes(),
                &metadata.mode().to_be_bytes(),
            ]),
        })
    })
    .await
}

/// Identifies the checkout at `known` (or the workspace itself) and the Git
/// directories it uses, refusing symlinks and unverified redirects.
fn identify(
    workspace: &Path,
    known: Option<&Path>,
) -> Result<(ChangesRepository, Layout), ChangesRefusal> {
    let workspace = canonical(workspace)?;
    let toplevel = canonical(known.unwrap_or(&workspace))?;
    if !workspace.starts_with(&toplevel) {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    let jj_meta = |dir: &Path| dir.join(".jj").symlink_metadata().ok();
    let jj_entries = [jj_meta(&workspace), jj_meta(&toplevel)];
    if jj_entries.iter().flatten().any(fs::Metadata::is_symlink) {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    let jj = jj_entries.iter().any(Option::is_some);
    let marker = toplevel.join(".git");
    let metadata = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(if jj {
                ChangesRefusal::VcsUnsupported
            } else {
                ChangesRefusal::NotARepository
            });
        }
        Err(_) => return Err(ChangesRefusal::Io),
    };
    let (git_dir, common_dir, layout) = if metadata.is_dir() {
        let git_dir = canonical(&marker)?;
        if git_dir.join("commondir").symlink_metadata().is_ok() {
            return Err(ChangesRefusal::UnsafeRepository);
        }
        (git_dir.clone(), git_dir, Layout::Main)
    } else if metadata.is_file() {
        let redirect = read_small(&marker)?;
        let target = redirect
            .trim_end_matches(GIT_ENDS)
            .strip_prefix("gitdir: ")
            .ok_or(ChangesRefusal::UnsafeRepository)?;
        let git_dir = no_symlink_path(&toplevel.join(target))?;
        if !fs::symlink_metadata(&git_dir)
            .map_err(|_| ChangesRefusal::UnsafeRepository)?
            .is_dir()
        {
            return Err(ChangesRefusal::UnsafeRepository);
        }
        match read_small(&git_dir.join("commondir")) {
            Ok(common) => {
                let common_dir = no_symlink_path(&git_dir.join(common.trim_end_matches(GIT_ENDS)))?;
                if git_dir.parent() != Some(&common_dir.join("worktrees"))
                    || common_dir.join("commondir").symlink_metadata().is_ok()
                {
                    return Err(ChangesRefusal::UnsafeRepository);
                }
                // Bidirectional binding: the worktree admin dir must point back
                // to this exact checkout's `.git` file.
                let back = read_small(&git_dir.join("gitdir"))?;
                let back = no_symlink_path(&git_dir.join(back.trim_end_matches(GIT_ENDS)))?;
                if back != marker {
                    return Err(ChangesRefusal::UnsafeRepository);
                }
                (git_dir, common_dir, Layout::Worktree)
            }
            Err(ChangesRefusal::NotARepository) => {
                if !submodule_under_ancestor(&toplevel, &git_dir) {
                    return Err(ChangesRefusal::UnsafeRepository);
                }
                (git_dir.clone(), git_dir, Layout::Submodule)
            }
            Err(error) => return Err(error),
        }
    } else {
        return Err(ChangesRefusal::UnsafeRepository);
    };
    let identity = [&workspace, &toplevel, &git_dir, &common_dir]
        .into_iter()
        .map(|path| {
            let metadata = fs::metadata(path).map_err(|_| ChangesRefusal::UnsafeRepository)?;
            Ok(format!(
                "{}\0{}\0{}",
                path.display(),
                metadata.dev(),
                metadata.ino()
            ))
        })
        .collect::<Result<Vec<_>, ChangesRefusal>>()?
        .join("\0");
    Ok((
        ChangesRepository {
            git_view: jj,
            workspace,
            toplevel,
            git_dir,
            common_dir,
            identity: sha256_hex(&[identity.as_bytes()]),
        },
        layout,
    ))
}

/// Resolves an absolute path without traversing any symbolic link.
fn no_symlink_path(path: &Path) -> Result<PathBuf, ChangesRefusal> {
    if !path.is_absolute() {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    let mut at = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                if !at.pop() {
                    return Err(ChangesRefusal::UnsafeRepository);
                }
            }
            Component::CurDir => continue,
            _ => at.push(part),
        }
        if fs::symlink_metadata(&at)
            .map_err(|_| ChangesRefusal::UnsafeRepository)?
            .is_symlink()
        {
            return Err(ChangesRefusal::UnsafeRepository);
        }
    }
    let real = canonical(&at)?;
    if real != at {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    Ok(real)
}

/// True when `git_dir` lies under `<super_git>/modules/...` where `<super_git>`
/// is the `.git` directory or worktree gitdir of a strict ancestor of `toplevel`.
fn submodule_under_ancestor(toplevel: &Path, git_dir: &Path) -> bool {
    let mut cursor = git_dir.parent();
    while let Some(dir) = cursor {
        if dir.file_name().is_some_and(|name| name == "modules")
            && let Some(super_git) = dir.parent()
        {
            if super_git.file_name().is_some_and(|name| name == ".git")
                && let Some(super_root) = super_git.parent()
                && toplevel != super_root
                && toplevel.starts_with(super_root)
            {
                return true;
            }
            if let Ok(back) = read_small(&super_git.join("gitdir"))
                && let Ok(super_marker) =
                    no_symlink_path(&super_git.join(back.trim_end_matches(GIT_ENDS)))
                && super_marker.file_name().is_some_and(|name| name == ".git")
                && let Some(super_root) = super_marker.parent()
                && toplevel != super_root
                && toplevel.starts_with(super_root)
            {
                return true;
            }
        }
        cursor = dir.parent();
    }
    false
}

/// Refuses alternates, symlinks (outside `hooks`), and path-traversing pack or
/// reftable lists inside the repository's git directories.
fn audit_git_dirs(identity: &ChangesRepository, executor: &Executor) -> Result<(), ChangesRefusal> {
    let common = &identity.common_dir;
    let own = &identity.git_dir;
    if ["objects/info/alternates", "objects/info/http-alternates"]
        .iter()
        .any(|name| common.join(name).symlink_metadata().is_ok())
    {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    let common_skip = [
        common.join("hooks"),
        common.join("worktrees"),
        common.join("modules"),
    ];
    no_links(common, &common_skip, executor)?;
    if own != common {
        let own_skip = [own.join("hooks"), own.join("modules")];
        no_links(own, &own_skip, executor)?;
    }
    audit_lists(common, own, executor)
}

fn no_links(directory: &Path, skip: &[PathBuf], executor: &Executor) -> Result<(), ChangesRefusal> {
    let mut left = MAX_GIT_DIR_ENTRIES;
    let mut pending = vec![directory.to_path_buf()];
    while let Some(dir) = pending.pop() {
        executor.check()?;
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(ChangesRefusal::UnsafeRepository),
        };
        for entry in entries {
            let entry = entry.map_err(|_| ChangesRefusal::UnsafeRepository)?;
            let kind = entry
                .file_type()
                .map_err(|_| ChangesRefusal::UnsafeRepository)?;
            left = left
                .checked_sub(1)
                .ok_or(ChangesRefusal::UnsafeRepository)?;
            let path = entry.path();
            if skip.contains(&path) {
                continue;
            }
            if kind.is_symlink() {
                return Err(ChangesRefusal::UnsafeRepository);
            }
            if kind.is_dir() {
                pending.push(path);
            }
        }
    }
    Ok(())
}

fn audit_lists(common: &Path, own: &Path, executor: &Executor) -> Result<(), ChangesRefusal> {
    for dir in [common, own] {
        executor.check()?;
        let tables = dir.join("reftable/tables.list");
        if tables.symlink_metadata().is_ok() {
            beside(&tables, |file| {
                let len = file.metadata().ok()?.len();
                let mut remaining = MAX_LIST_BYTES;
                range_has_slash(file, 0, len, &mut remaining)
            })?;
        }
    }
    let objects = common.join("objects/pack");
    let mut lists = Vec::new();
    let midx = objects.join("multi-pack-index");
    if midx.symlink_metadata().is_ok() {
        lists.push(midx);
    }
    let midx_dir = objects.join("multi-pack-index.d");
    if let Ok(entries) = fs::read_dir(&midx_dir) {
        for entry in entries {
            let entry = entry.map_err(|_| ChangesRefusal::UnsafeRepository)?;
            let path = entry.path();
            if entry
                .file_type()
                .map_err(|_| ChangesRefusal::UnsafeRepository)?
                .is_file()
                && path.extension().is_some_and(|ext| ext == "midx")
            {
                lists.push(path);
            }
        }
    }
    for list in &lists {
        executor.check()?;
        beside(list, packs_have_slash)?;
    }
    Ok(())
}

fn beside(list: &Path, has_slash: impl Fn(&File) -> Option<bool>) -> Result<(), ChangesRefusal> {
    match workspace::open_regular(list)
        .ok()
        .and_then(|file| has_slash(&file))
    {
        Some(false) => Ok(()),
        None if list.symlink_metadata().is_err() => Ok(()),
        Some(true) | None => Err(ChangesRefusal::UnsafeRepository),
    }
}

fn packs_have_slash(file: &File) -> Option<bool> {
    const ENTRY: usize = 12;
    let mut header = [0; ENTRY];
    file.read_exact_at(&mut header, 0).ok()?;
    let mut table = vec![0; (usize::from(header[6]) + 1) * ENTRY];
    file.read_exact_at(&mut table, ENTRY as u64).ok()?;
    let (entries, _) = table.as_chunks::<ENTRY>();
    let start = |entry: &[u8]| Some(u64::from_be_bytes(entry[4..].try_into().ok()?));
    let mut remaining = MAX_LIST_BYTES;
    let mut saw_pnam = false;
    for pair in entries
        .windows(2)
        .filter(|pair| pair[0].starts_with(b"PNAM"))
    {
        if saw_pnam {
            return None;
        }
        saw_pnam = true;
        if range_has_slash(file, start(&pair[0])?, start(&pair[1])?, &mut remaining)? {
            return Some(true);
        }
    }
    Some(false)
}

fn range_has_slash(file: &File, start: u64, end: u64, remaining: &mut u64) -> Option<bool> {
    let mut left = end.checked_sub(start)?;
    *remaining = remaining.checked_sub(left)?;
    let mut offset = start;
    let mut buffer = [0_u8; 8192];
    while left > 0 {
        let take = usize::try_from(left.min(buffer.len() as u64)).ok()?;
        file.read_exact_at(&mut buffer[..take], offset).ok()?;
        if buffer[..take].contains(&b'/') {
            return Some(true);
        }
        offset = offset.checked_add(take as u64)?;
        left -= take as u64;
    }
    Some(false)
}

/// Refuses repository config files that include other files, set external
/// ignore/attribute/worktree/refstorage paths, or define clean/smudge filters.
async fn audit_configs(
    executor: &Executor,
    identity: &ChangesRepository,
    layout: Layout,
) -> Result<(), ChangesRefusal> {
    // Git reads only `common_dir/config` and this checkout's own `git_dir/config.worktree`
    // (for `Layout::Main` / `Layout::Submodule`, `git_dir == common_dir`).
    let configs = [
        (identity.common_dir.join("config"), true),
        (identity.git_dir.join("config.worktree"), false),
    ];
    let mut saw_submodule_worktree = false;
    for (config, is_common_config) in configs {
        if config.symlink_metadata().is_err() {
            continue;
        }
        let path = config.to_str().ok_or(ChangesRefusal::UnsafeRepository)?;
        let output = executor
            .run(
                Path::new("/"),
                None,
                &[
                    "config",
                    "--file",
                    path,
                    "--no-includes",
                    "--null",
                    "--get-regexp",
                    FORBIDDEN_CONFIG,
                ],
                64 * 1024,
            )
            .await?;
        // 1 means no matching keys were present.
        if !matches!(output.code, Some(0 | 1)) {
            return Err(ChangesRefusal::UnsafeRepository);
        }
        for entry in output.bytes.split(|byte| *byte == 0) {
            if entry.is_empty() {
                continue;
            }
            let (name, value) = entry
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or((entry, &b""[..]), |end| (&entry[..end], &entry[end + 1..]));
            match name {
                b"core.bare"
                    if value.eq_ignore_ascii_case(b"false")
                        || (layout == Layout::Worktree && is_common_config) => {}
                b"extensions.refstorage" if !value.contains(&b':') => {}
                b"core.worktree" => {
                    let worktree =
                        std::str::from_utf8(value).map_err(|_| ChangesRefusal::UnsafeRepository)?;
                    match layout {
                        Layout::Submodule => {
                            if no_symlink_path(&identity.git_dir.join(worktree))?
                                != identity.toplevel
                            {
                                return Err(ChangesRefusal::UnsafeRepository);
                            }
                            saw_submodule_worktree = true;
                        }
                        Layout::Worktree if is_common_config => {
                            // A worktree of a submodule inherits the submodule's shared
                            // `core.worktree` in `common_dir/config`; explicit `GIT_DIR`
                            // and `GIT_WORK_TREE` override it. Verify it points to a real
                            // submodule checkout bound back to `common_dir`.
                            let main_root = no_symlink_path(&identity.common_dir.join(worktree))?;
                            if !submodule_under_ancestor(&main_root, &identity.common_dir) {
                                return Err(ChangesRefusal::UnsafeRepository);
                            }
                            let main_redirect = read_small(&main_root.join(".git"))?;
                            let main_target = main_redirect
                                .trim_end_matches(GIT_ENDS)
                                .strip_prefix("gitdir: ")
                                .ok_or(ChangesRefusal::UnsafeRepository)?;
                            if no_symlink_path(&main_root.join(main_target))? != identity.common_dir
                            {
                                return Err(ChangesRefusal::UnsafeRepository);
                            }
                        }
                        Layout::Worktree => {
                            if no_symlink_path(&identity.git_dir.join(worktree))?
                                != identity.toplevel
                            {
                                return Err(ChangesRefusal::UnsafeRepository);
                            }
                        }
                        Layout::Main => return Err(ChangesRefusal::UnsafeRepository),
                    }
                }
                _ if name.starts_with(b"filter.") && value.trim_ascii().is_empty() => {}
                _ => return Err(ChangesRefusal::UnsafeRepository),
            }
        }
    }
    if layout == Layout::Submodule && !saw_submodule_worktree {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    Ok(())
}

fn canonical(path: &Path) -> Result<PathBuf, ChangesRefusal> {
    path.canonicalize()
        .map_err(|_| ChangesRefusal::UnsafeRepository)
}

/// Reads a small Git metadata file; a missing one is `NotARepository`.
fn read_small(path: &Path) -> Result<String, ChangesRefusal> {
    let file = workspace::open_regular(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            ChangesRefusal::NotARepository
        } else {
            ChangesRefusal::UnsafeRepository
        }
    })?;
    let mut bytes = Vec::new();
    file.take(4097)
        .read_to_end(&mut bytes)
        .map_err(|_| ChangesRefusal::Io)?;
    if bytes.len() > 4096 {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    String::from_utf8(bytes).map_err(|_| ChangesRefusal::UnsafeRepository)
}

fn stat(metadata: &fs::Metadata) -> (u64, u64, u64, i64, i64, i64, i64) {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

/// Digests a file, refusing one that changes while it is read.
fn hash(mut file: File, cap: u64) -> Result<String, ChangesRefusal> {
    let before = file.metadata().map_err(|_| ChangesRefusal::Io)?;
    if before.len() > cap {
        return Err(ChangesRefusal::TooLarge);
    }
    let digest = Digest::sha256_reader(DigestDomain::Blob, 1, before.len(), &mut file)
        .map_err(|_| ChangesRefusal::Conflict)?;
    if stat(&before) != stat(&file.metadata().map_err(|_| ChangesRefusal::Io)?) {
        return Err(ChangesRefusal::Conflict);
    }
    Ok(digest.to_string())
}

pub(super) fn text(bytes: Vec<u8>) -> Result<String, ChangesRefusal> {
    String::from_utf8(bytes)
        .map(|text| text.trim_end_matches('\n').to_owned())
        .map_err(|_| ChangesRefusal::UnsafeRepository)
}
