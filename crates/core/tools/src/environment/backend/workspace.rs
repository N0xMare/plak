//! Workspace execution backend responsibilities.
//!
//! Every path is resolved by `lstat`ing each component beneath the verified
//! workspace root, so a symbolic link is refused instead of followed and no
//! path can leave the root. Files are opened `O_NOFOLLOW | O_NONBLOCK` only
//! after their type is known, and writes publish by renaming a synced
//! temporary file over the target.

use plakous_model::{Digest, DigestDomain};
use rustix::fs::{Mode, OFlags};
use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use super::{
    ExecutionBackendError, ExecutionBackendErrorKind, ExecutionWorkspace, MAX_WORKSPACE_FILE_BYTES,
    OperationContext, RepositoryQuery, RepositoryQueryResult, RepositoryQueryStopReason,
    WORKSPACE_CONTENT_IDENTITY_REVISION, WorkspaceContentIdentity, WorkspaceExpectedFileState,
    WorkspaceMutationDisposition, WorkspaceMutationResultItem, WorkspaceMutationTransaction,
    WorkspaceMutationTransactionResult, WorkspaceReadCursor, WorkspaceReadSlice,
    WorkspaceReadSliceRequest, WorkspaceReplacement, backend_error, conflict_error, io_error, lock,
    recovery_required_error, resource_error, validate_relative_path, workspace_error,
    workspace_path_not_found,
};
mod query;

/// Confirms the workspace root is still the directory the environment was
/// admitted with.
pub(super) fn verified_workspace_root(
    workspace: &ExecutionWorkspace,
) -> Result<(), ExecutionBackendError> {
    let metadata = fs::symlink_metadata(workspace.root())
        .map_err(|_| workspace_error("workspace root is unavailable"))?;
    if !metadata.is_dir() {
        return Err(workspace_error("workspace root is not a directory"));
    }
    if metadata.dev() != workspace.root_device || metadata.ino() != workspace.root_inode {
        return Err(conflict_error("workspace root object changed"));
    }
    Ok(())
}

fn check_workspace_control(control: &OperationContext) -> Result<(), ExecutionBackendError> {
    control.check_cancelled()?;
    if matches!(control.class(), super::OperationClass::Unkeyed)
        && control.budget().is_some_and(|budget| {
            u128::from(plakous_model::now_unix_millis()) * 1_000_000
                >= u128::from(budget.seconds()) * 1_000_000_000 + u128::from(budget.nanoseconds())
        })
    {
        return Err(backend_error(
            ExecutionBackendErrorKind::TimedOut,
            "workspace read deadline elapsed",
        ));
    }
    Ok(())
}

/// A refusal decided by looking at a path, before anything was opened for
/// writing.
fn path_error(
    kind: ExecutionBackendErrorKind,
    what: &str,
    relative: &Path,
) -> ExecutionBackendError {
    backend_error(kind, format!("{what}: {}", relative.display())).with_proven_no_effect(true)
}

/// Resolves `relative` beneath the verified root without following any
/// symbolic link.
///
/// Returns the absolute path and the final component's metadata, or `None`
/// when the final component or one of its parents does not exist.
pub(super) fn locate(
    workspace: &ExecutionWorkspace,
    relative: &Path,
) -> Result<(PathBuf, Option<fs::Metadata>), ExecutionBackendError> {
    validate_relative_path(relative, true)?;
    verified_workspace_root(workspace)?;
    let names = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => Some(name),
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut path = workspace.root().to_path_buf();
    let mut metadata =
        fs::symlink_metadata(&path).map_err(|_| io_error("workspace root metadata failed"))?;
    for (index, name) in names.iter().enumerate() {
        if !metadata.is_dir() {
            return Err(path_error(
                ExecutionBackendErrorKind::NotADirectory,
                "a parent component is not a directory",
                relative,
            ));
        }
        path.push(name);
        metadata = match fs::symlink_metadata(&path) {
            Ok(found) if found.is_symlink() => {
                return Err(path_error(
                    ExecutionBackendErrorKind::SymlinkEscape,
                    "path traverses a symbolic link",
                    relative,
                ));
            }
            Ok(found) => found,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                path.extend(&names[index + 1..]);
                return Ok((path, None));
            }
            Err(_) => {
                return Err(path_error(
                    ExecutionBackendErrorKind::Io,
                    "workspace path could not be opened",
                    relative,
                ));
            }
        };
    }
    Ok((path, Some(metadata)))
}

/// Opens a file already known to be regular. `O_NOFOLLOW` refuses a final
/// component swapped for a link, and `O_NONBLOCK` keeps one swapped for a FIFO
/// from waiting on a writer.
pub(super) fn open_regular(path: &Path) -> std::io::Result<fs::File> {
    let file = fs::File::from(rustix::fs::open(
        path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY | OFlags::CLOEXEC,
        Mode::empty(),
    )?);
    if file.metadata()?.is_file() {
        Ok(file)
    } else {
        Err(std::io::Error::other("not a regular file"))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileObservation {
    device: u64,
    inode: u64,
    length: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

impl FileObservation {
    fn capture(metadata: &fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            length: metadata.len(),
            modified_seconds: metadata.mtime(),
            modified_nanoseconds: metadata.mtime_nsec(),
            changed_seconds: metadata.ctime(),
            changed_nanoseconds: metadata.ctime_nsec(),
        }
    }

    fn of(file: &fs::File) -> Result<Self, ExecutionBackendError> {
        file.metadata()
            .map(|metadata| Self::capture(&metadata))
            .map_err(|_| io_error("workspace file metadata failed"))
    }
}

struct WorkspaceSnapshot {
    path: PathBuf,
    content: WorkspaceContentIdentity,
    bytes: Arc<[u8]>,
}

/// Recent read contents with their identities, so a resumed read whose bytes
/// are unchanged skips rehashing the whole file.
#[derive(Default)]
pub(super) struct WorkspaceSnapshotCache {
    entries: VecDeque<WorkspaceSnapshot>,
}

impl WorkspaceSnapshotCache {
    /// Whether `bytes` are exactly a snapshot of `path` with `content`. Only the
    /// bytes prove it: a same-length rewrite inside one timestamp tick leaves
    /// every metadata field unchanged.
    fn holds(&mut self, path: &Path, content: WorkspaceContentIdentity, bytes: &[u8]) -> bool {
        let Some(position) = self.entries.iter().position(|entry| {
            entry.path == path && entry.content == content && *entry.bytes == *bytes
        }) else {
            return false;
        };
        if let Some(entry) = self.entries.remove(position) {
            self.entries.push_back(entry);
        }
        true
    }

    fn insert(&mut self, snapshot: WorkspaceSnapshot) {
        self.entries.retain(|entry| entry.path != snapshot.path);
        self.entries.push_back(snapshot);
        while self.entries.len() > 4 {
            self.entries.pop_front();
        }
    }
}

/// Refuses anything but a regular file, naming which kind it is.
fn require_regular_file(
    metadata: &fs::Metadata,
    relative: &Path,
) -> Result<(), ExecutionBackendError> {
    if metadata.is_file() {
        Ok(())
    } else if metadata.is_dir() {
        Err(path_error(
            ExecutionBackendErrorKind::IsADirectory,
            "path is a directory",
            relative,
        ))
    } else {
        Err(path_error(
            ExecutionBackendErrorKind::NotARegularFile,
            "path is not a regular file",
            relative,
        ))
    }
}

pub(super) fn read_workspace_sync(
    workspace: &ExecutionWorkspace,
    request: &WorkspaceReadSliceRequest,
    control: &OperationContext,
    snapshots: &Mutex<WorkspaceSnapshotCache>,
) -> Result<WorkspaceReadSlice, ExecutionBackendError> {
    check_workspace_control(control)?;
    let (path, metadata) = locate(workspace, request.path())?;
    let metadata = metadata
        .ok_or_else(|| workspace_path_not_found(request.path()).with_proven_no_effect(true))?;
    require_regular_file(&metadata, request.path())?;
    if metadata.len() > MAX_WORKSPACE_FILE_BYTES {
        return Err(resource_error(
            "workspace file exceeds the hard content identity limit",
        ));
    }
    if request.offset() > metadata.len() {
        return Err(conflict_error(
            "workspace read cursor offset exceeds its content length",
        ));
    }
    let slice_end = request
        .offset()
        .saturating_add(request.max_bytes())
        .min(metadata.len());
    let mut file = open_regular(&path).map_err(|_| io_error("workspace file open failed"))?;
    let opened = FileObservation::capture(&metadata);
    if FileObservation::of(&file)? != opened {
        return Err(conflict_error("workspace file changed while reading"));
    }
    let mut reader = CancellationReader::new(&mut file, control);
    let mut bytes = Vec::with_capacity(usize::try_from(metadata.len()).unwrap_or(0));
    (&mut reader)
        .take(MAX_WORKSPACE_FILE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|_| reader.error(io_error("workspace file read failed")))?;
    if FileObservation::of(&file)? != opened
        || u64::try_from(bytes.len()).unwrap_or(u64::MAX) != metadata.len()
    {
        return Err(conflict_error("workspace file changed while reading"));
    }
    let bytes: Arc<[u8]> = bytes.into();
    let cached = request
        .expected_content()
        .filter(|&expected| lock(snapshots).holds(request.path(), expected, &bytes));
    let content = if let Some(content) = cached {
        content
    } else {
        let content = WorkspaceContentIdentity::from_bytes(&bytes)?;
        lock(snapshots).insert(WorkspaceSnapshot {
            path: request.path.clone(),
            content,
            bytes: Arc::clone(&bytes),
        });
        content
    };
    if request
        .expected_content()
        .is_some_and(|expected| expected != content)
    {
        return Err(conflict_error(
            "workspace content changed before read slice resume",
        ));
    }
    let start = usize::try_from(request.offset())
        .map_err(|_| resource_error("workspace read offset is not addressable"))?;
    let end = usize::try_from(slice_end)
        .map_err(|_| resource_error("workspace read end is not addressable"))?;
    let retained: Arc<[u8]> = bytes[start..end].to_vec().into();
    let next = (slice_end < metadata.len()).then(|| WorkspaceReadCursor {
        path: request.path.clone(),
        content,
        offset: slice_end,
    });
    Ok(WorkspaceReadSlice {
        content,
        offset: request.offset(),
        bytes: retained,
        next,
    })
}

pub(super) fn query_repository_sync(
    workspace: &ExecutionWorkspace,
    query: &RepositoryQuery,
    control: &OperationContext,
) -> Result<RepositoryQueryResult, ExecutionBackendError> {
    query::query_repository(workspace, query, control)
}

/// One target of a mutation as preflight found it.
struct Observed {
    path: PathBuf,
    metadata: Option<fs::Metadata>,
}

/// Resolves one mutation target and checks its expected state.
fn observe_mutation_target(
    workspace: &ExecutionWorkspace,
    relative: &Path,
    expected: WorkspaceExpectedFileState,
    control: &OperationContext,
) -> Result<Observed, ExecutionBackendError> {
    let (path, metadata) = locate(workspace, relative)?;
    if metadata
        .as_ref()
        .is_some_and(|metadata| !metadata.is_file())
    {
        return Err(workspace_error(
            "workspace mutation target is not a regular file",
        ));
    }
    verify_expected_file_state(&path, metadata.is_some(), expected, control)
        .map_err(|error| error.at_workspace_path(relative))?;
    Ok(Observed { path, metadata })
}

pub(super) fn mutate_workspace_sync(
    workspace: &ExecutionWorkspace,
    transaction: &WorkspaceMutationTransaction,
    control: &OperationContext,
) -> Result<WorkspaceMutationTransactionResult, ExecutionBackendError> {
    // Every precondition is checked before anything is written, so a refused
    // transaction leaves the workspace untouched.
    let mut observed = Vec::with_capacity(transaction.mutations().len());
    for item in transaction.mutations() {
        check_workspace_control(control)?;
        if item.path().components().any(|component| {
            component.as_os_str().to_str().is_some_and(|name| {
                name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".jj")
            })
        }) {
            return Err(path_error(
                ExecutionBackendErrorKind::WorkspacePolicy,
                "workspace mutation refuses version-control metadata paths",
                item.path(),
            ));
        }
        let target = observe_mutation_target(workspace, item.path(), item.expected(), control)?;
        let disposition = mutation_disposition(
            item.expected(),
            item.replacement(),
            target.metadata.is_some(),
        )?;
        observed.push((target, disposition));
    }

    let mut staged = Vec::with_capacity(observed.len());
    for (item, (target, disposition)) in transaction.mutations().iter().zip(&observed) {
        check_workspace_control(control)?;
        staged.push(match (disposition, item.replacement()) {
            (
                WorkspaceMutationDisposition::Created | WorkspaceMutationDisposition::Updated,
                WorkspaceReplacement::Content(bytes),
            ) => Some(StagedFile::write(
                workspace,
                &target.path,
                bytes,
                target.metadata.as_ref().map(fs::Metadata::permissions),
            )?),
            (
                WorkspaceMutationDisposition::Created | WorkspaceMutationDisposition::Updated,
                WorkspaceReplacement::Missing,
            ) => return Err(io_error("workspace mutation preparation was inconsistent")),
            _ => None,
        });
    }

    // Revalidate after staging and before the first publication, so a
    // conflict here still has no effect.
    for item in transaction.mutations() {
        check_workspace_control(control)?;
        observe_mutation_target(workspace, item.path(), item.expected(), control)?;
    }

    // This is deliberately the last cancellation point. Returning Cancelled
    // after publication started would misrepresent a possibly committed effect.
    check_workspace_control(control)?;
    let mut results = Vec::with_capacity(observed.len());
    for ((item, (target, disposition)), staged) in
        transaction.mutations().iter().zip(observed).zip(staged)
    {
        match (disposition, staged) {
            (WorkspaceMutationDisposition::Deleted, _) => {
                fs::remove_file(&target.path).map_err(|_| {
                    recovery_required_error("workspace mutation delete publication is ambiguous")
                })?;
                sync_parent(&target.path).map_err(|_| {
                    recovery_required_error("workspace mutation delete durability is ambiguous")
                })?;
            }
            (_, Some(staged)) => staged.publish()?,
            (_, None) => {}
        }
        results.push(WorkspaceMutationResultItem {
            path: item.path.clone(),
            disposition,
        });
    }
    Ok(WorkspaceMutationTransactionResult {
        items: results.into(),
    })
}

fn mutation_disposition(
    expected: WorkspaceExpectedFileState,
    replacement: &WorkspaceReplacement,
    existed: bool,
) -> Result<WorkspaceMutationDisposition, ExecutionBackendError> {
    match (expected, replacement) {
        (WorkspaceExpectedFileState::Missing, WorkspaceReplacement::Missing) => {
            Ok(WorkspaceMutationDisposition::Unchanged)
        }
        (WorkspaceExpectedFileState::Missing, WorkspaceReplacement::Content(_)) => {
            Ok(WorkspaceMutationDisposition::Created)
        }
        (WorkspaceExpectedFileState::Any, WorkspaceReplacement::Content(_)) => Ok(if existed {
            WorkspaceMutationDisposition::Updated
        } else {
            WorkspaceMutationDisposition::Created
        }),
        (
            WorkspaceExpectedFileState::Content(expected),
            WorkspaceReplacement::Content(replacement),
        ) => {
            if WorkspaceContentIdentity::from_bytes(replacement)? == expected {
                Ok(WorkspaceMutationDisposition::Unchanged)
            } else {
                Ok(WorkspaceMutationDisposition::Updated)
            }
        }
        (WorkspaceExpectedFileState::Content(_), WorkspaceReplacement::Missing) => {
            Ok(WorkspaceMutationDisposition::Deleted)
        }
        (WorkspaceExpectedFileState::Any, WorkspaceReplacement::Missing) => {
            Err(io_error("workspace mutation preparation was inconsistent"))
        }
    }
}

fn verify_expected_file_state(
    path: &Path,
    exists: bool,
    expected: WorkspaceExpectedFileState,
    control: &OperationContext,
) -> Result<(), ExecutionBackendError> {
    let expected_content = match (exists, expected) {
        (_, WorkspaceExpectedFileState::Any) | (false, WorkspaceExpectedFileState::Missing) => {
            return Ok(());
        }
        (true, WorkspaceExpectedFileState::Missing)
        | (false, WorkspaceExpectedFileState::Content(_)) => {
            return Err(conflict_error(
                "workspace mutation expected state did not match",
            ));
        }
        (true, WorkspaceExpectedFileState::Content(content)) => content,
    };
    let mismatch = || conflict_error("workspace mutation expected content did not match");
    let mut file = open_regular(path).map_err(|_| mismatch())?;
    let metadata = file
        .metadata()
        .map_err(|_| io_error("workspace mutation preflight metadata failed"))?;
    if metadata.len() != expected_content.byte_len() {
        return Err(mismatch());
    }
    let mut reader = CancellationReader::new(&mut file, control);
    let digest = Digest::sha256_reader(
        DigestDomain::Blob,
        WORKSPACE_CONTENT_IDENTITY_REVISION,
        expected_content.byte_len(),
        &mut reader,
    )
    .map_err(|_| reader.error(mismatch()))?;
    if WorkspaceContentIdentity::new(expected_content.byte_len(), digest)? == expected_content {
        Ok(())
    } else {
        Err(mismatch())
    }
}

/// A reader that stops at the operation's cancellation or deadline.
struct CancellationReader<'a> {
    inner: &'a mut fs::File,
    control: &'a OperationContext,
    control_error: Option<ExecutionBackendError>,
}

impl<'a> CancellationReader<'a> {
    fn new(inner: &'a mut fs::File, control: &'a OperationContext) -> Self {
        Self {
            inner,
            control,
            control_error: None,
        }
    }

    /// The error for a failed read: cancellation or timeout when that stopped it.
    fn error(&mut self, otherwise: ExecutionBackendError) -> ExecutionBackendError {
        self.control_error.take().unwrap_or(otherwise)
    }
}

impl Read for CancellationReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if let Err(error) = check_workspace_control(self.control) {
            self.control_error = Some(error);
            Err(std::io::Error::other("workspace operation cancelled"))
        } else {
            self.inner.read(buffer)
        }
    }
}

fn sync_parent(path: &Path) -> std::io::Result<()> {
    fs::File::open(path.parent().unwrap_or(path))?.sync_all()
}

static NEXT_MUTATION_TEMP: AtomicU64 = AtomicU64::new(1);

/// Replacement contents written and synced beside their target, removed
/// again unless published.
struct StagedFile {
    temporary: PathBuf,
    target: PathBuf,
    published: bool,
}

impl StagedFile {
    fn write(
        workspace: &ExecutionWorkspace,
        target: &Path,
        bytes: &[u8],
        permissions: Option<fs::Permissions>,
    ) -> Result<Self, ExecutionBackendError> {
        let parent = target
            .parent()
            .ok_or_else(|| workspace_error("workspace mutation target has no parent"))?;
        fs::create_dir_all(parent)
            .map_err(|_| io_error("workspace mutation parent creation failed"))?;
        for _ in 0..32 {
            let sequence = NEXT_MUTATION_TEMP.fetch_add(1, Ordering::Relaxed);
            let temporary = parent.join(
                workspace
                    .product_paths()
                    .temporary_name("mutation", sequence),
            );
            let mut file = match fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temporary)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(_) => return Err(io_error("workspace mutation temporary file create failed")),
            };
            let staged = Self {
                temporary,
                target: target.to_path_buf(),
                published: false,
            };
            if let Some(permissions) = permissions {
                file.set_permissions(permissions)
                    .map_err(|_| io_error("workspace mutation permissions copy failed"))?;
            }
            file.write_all(bytes)
                .and_then(|()| file.sync_all())
                .map_err(|_| io_error("workspace mutation temporary file write failed"))?;
            return Ok(staged);
        }
        Err(io_error(
            "workspace mutation could not allocate a temporary file",
        ))
    }

    fn publish(mut self) -> Result<(), ExecutionBackendError> {
        fs::rename(&self.temporary, &self.target)
            .map_err(|_| recovery_required_error("workspace mutation publication is ambiguous"))?;
        self.published = true;
        sync_parent(&self.target).map_err(|_| {
            recovery_required_error("workspace mutation publication durability is ambiguous")
        })
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_file(&self.temporary);
        }
    }
}

/// The refusal one component of a resolved path earns from its own errno.
///
/// Only process-cwd preflight calls this, before any child is spawned, so
/// every refusal is proven to have had no effect.
fn resolve_component_error(path: &Path, error: &std::io::Error) -> ExecutionBackendError {
    let refusal = match error.kind() {
        std::io::ErrorKind::NotFound => workspace_path_not_found(path),
        std::io::ErrorKind::NotADirectory => backend_error(
            ExecutionBackendErrorKind::NotADirectory,
            format!("a parent component is not a directory: {}", path.display()),
        ),
        _ => backend_error(
            ExecutionBackendErrorKind::Io,
            format!("workspace path could not be resolved: {}", path.display()),
        ),
    };
    refusal.with_proven_no_effect(true)
}

pub(super) fn resolve_existing_no_symlink(
    workspace: &ExecutionWorkspace,
    relative: &Path,
) -> Result<PathBuf, ExecutionBackendError> {
    validate_relative_path(relative, true)?;
    let candidate = workspace.cwd().join(relative);
    let beneath_root = candidate
        .strip_prefix(workspace.root())
        .map_err(|_| workspace_error("workspace path escapes the root"))?;
    let mut current = workspace.root().to_path_buf();
    for component in beneath_root.components() {
        if matches!(component, Component::CurDir) {
            continue;
        }
        current.push(component.as_os_str());
        let metadata = fs::symlink_metadata(&current)
            .map_err(|error| resolve_component_error(&current, &error))?;
        if metadata.file_type().is_symlink() {
            return Err(backend_error(
                ExecutionBackendErrorKind::SymlinkEscape,
                format!("path traverses a symbolic link: {}", current.display()),
            )
            .with_proven_no_effect(true));
        }
    }
    let canonical = fs::canonicalize(&candidate)
        .map_err(|error| resolve_component_error(&candidate, &error))?;
    if !canonical.starts_with(workspace.root()) {
        return Err(backend_error(
            ExecutionBackendErrorKind::OutsideWorkspace,
            format!(
                "path resolves outside the workspace: {}",
                relative.display()
            ),
        )
        .with_proven_no_effect(true));
    }
    Ok(canonical)
}
