use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use plakous_model::{Digest, DigestDomain, sha256_hex};

use super::process::{Executor, Output};
use super::{ChangesContent, ChangesRefusal, ChangesRepository, MAX_CHANGES_INPUT_BYTES};
use crate::environment::backend::{ExecutionWorkspace, workspace};

static FILESYSTEM_LANES: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(8);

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
        let identity = blocking(move || {
            workspace::verified_workspace_root(&workspace).map_err(|_| ChangesRefusal::Conflict)?;
            identify(workspace.root(), known.as_deref())
        })
        .await?;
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
/// directories it uses.
pub(super) fn identify(
    workspace: &Path,
    known: Option<&Path>,
) -> Result<ChangesRepository, ChangesRefusal> {
    let workspace = canonical(workspace)?;
    let toplevel = canonical(known.unwrap_or(&workspace))?;
    if !workspace.starts_with(&toplevel) {
        return Err(ChangesRefusal::UnsafeRepository);
    }
    let jj = workspace.join(".jj").symlink_metadata().is_ok()
        || toplevel.join(".jj").symlink_metadata().is_ok();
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
    let git_dir = if metadata.is_dir() {
        canonical(&marker)?
    } else if metadata.is_file() {
        let redirect = read_small(&marker)?;
        let target = redirect
            .trim_end()
            .strip_prefix("gitdir: ")
            .ok_or(ChangesRefusal::UnsafeRepository)?;
        canonical(&toplevel.join(target))?
    } else {
        return Err(ChangesRefusal::UnsafeRepository);
    };
    let common_dir = match read_small(&git_dir.join("commondir")) {
        Ok(common) => canonical(&git_dir.join(common.trim_end()))?,
        Err(ChangesRefusal::NotARepository) => git_dir.clone(),
        Err(error) => return Err(error),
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
    Ok(ChangesRepository {
        git_view: jj,
        workspace,
        toplevel,
        git_dir,
        common_dir,
        identity: sha256_hex(&[identity.as_bytes()]),
    })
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
