//! A positive no-write proof, not an emulation of the JJ snapshot scanner.

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{CommitId, TreeId, TreeValue};
use jj_lib::local_working_copy::{FileStates, FileType, LocalWorkingCopy};
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};

use super::handles::{JjWorkspaceHandle, Stamp};
use super::{Result, git, protected, recovery, verify_git_head};

const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BLOB: u64 = 8 * 1024 * 1024;
const MAX_FALLBACK_STAMPS: usize = 128;
const MAX_CACHED_ENTRIES: usize = 10_000;
const MAX_CACHED_PATH_BYTES: usize = 2 * 1024 * 1024;

pub(super) struct TreeListing {
    root: PathBuf,
    tree: TreeId,
    files: HashMap<PathBuf, (usize, RepoPathBuf, TreeValue)>,
    dirs: HashMap<PathBuf, usize>,
    path_bytes: usize,
}

impl TreeListing {
    async fn read(root: &Path, id: &TreeId, tree: &MergedTree) -> Result<Self> {
        let mut files = HashMap::new();
        let mut dirs = HashMap::new();
        let mut path_bytes = 0;
        let mut entries = tree.entries();
        while let Some((path, value)) = entries.next().await {
            let name_len = path.as_internal_file_string().len();
            if protected(&path) || name_len > 4096 {
                return Err(unproven());
            }
            let disk = path.to_fs_path(root)?;
            let value = value?.into_resolved().ok().flatten().ok_or_else(unproven)?;
            for dir in disk.ancestors().skip(1).take_while(|dir| *dir != root) {
                if dirs.contains_key(dir) {
                    break;
                }
                let index = files.len() + dirs.len();
                if index == MAX_ENTRIES {
                    return Err(unproven());
                }
                dirs.insert(dir.to_owned(), index);
                path_bytes += dir.as_os_str().len();
            }
            let index = files.len() + dirs.len();
            if index == MAX_ENTRIES {
                return Err(unproven());
            }
            path_bytes += disk.as_os_str().len() + name_len;
            if files.insert(disk, (index, path, value)).is_some() {
                return Err(unproven());
            }
        }
        Ok(Self {
            root: root.to_owned(),
            tree: id.clone(),
            files,
            dirs,
            path_bytes,
        })
    }

    pub(super) fn matches(&self, root: &Path, tree: &TreeId) -> bool {
        self.root == root && self.tree == *tree
    }

    fn len(&self) -> usize {
        self.files.len() + self.dirs.len()
    }
}

pub(super) struct VerifiedFiles {
    root: PathBuf,
    tree: TreeId,
    stamps: HashMap<RepoPathBuf, Stamp>,
}

impl VerifiedFiles {
    pub(super) fn matches(&self, root: &Path, tree: &TreeId) -> bool {
        self.root == root && self.tree == *tree
    }
}

fn unproven() -> super::Error {
    "native JJ status could not prove the checkout matches its recorded tree".into()
}

pub(super) async fn observe(path: &Path, base: Option<&str>) -> Result<bool> {
    let workspace = JjWorkspaceHandle::admit(path)?;
    let handle = workspace.open(true)?;
    let root = handle.root();
    let state = root.join(".jj/working_copy");
    let mut stamps = Vec::new();
    let tree_state = state.join("tree_state");
    let tree_metadata = tree_state.symlink_metadata()?;
    for (file, metadata) in [
        (
            state.join("checkout"),
            state.join("checkout").symlink_metadata()?,
        ),
        (tree_state, tree_metadata.clone()),
    ] {
        if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
            return Err(unproven());
        }
        stamps.push((file, Stamp::of(&metadata)));
    }
    // No head lock (a lockfile would itself be a real write), no index open
    // (the default index store can rebuild), and no GitBackend::read_commit.
    let op = handle.sole_head(false).await?;
    let view = handle.operation(&op).await?.view().await?;
    let ws = handle.workspace()?;
    let wc = ws.working_copy();
    let local = wc.downcast_ref::<LocalWorkingCopy>().ok_or_else(unproven)?;
    if wc.sparse_patterns()? != [RepoPath::root().to_owned()] {
        return Err(unproven());
    }
    let id = view
        .get_wc_commit_id(ws.workspace_name())
        .ok_or_else(unproven)?;
    // An unrelated operation may advance the head while leaving this
    // workspace unchanged. Verify its recorded state's exact immutable id.
    if wc.operation_id() != &op {
        let checkout_view = handle.operation(wc.operation_id()).await?.view().await?;
        if checkout_view.get_wc_commit_id(ws.workspace_name()) != Some(id) {
            return Err(unproven());
        }
    }
    let store = handle.loader().store();
    let commit = git::plain_commit(store, id)?;
    if wc.tree()?.tree_ids().as_resolved() != Some(&commit.tree) {
        return Err(unproven());
    }
    let git_head = git::head(handle.backend()?, root)?;
    if let Some(head) = git_head.as_ref()
        && view.git_head(ws.workspace_name()).as_resolved() != Some(&head.commit)
    {
        return Err(unproven());
    }
    let baseline = if let Some(base) = base {
        git::plain_commit(
            store,
            &CommitId::try_from_hex(base).ok_or("invalid base identity")?,
        )?
        .tree
    } else {
        match commit.parents.as_slice() {
            [] => store.empty_tree_id().clone(),
            [parent] => git::plain_commit(store, parent)?.tree,
            _ => return Err(unproven()), // Computing a merged parent can write trees.
        }
    };
    let tree = MergedTree::resolved(store.clone(), commit.tree.clone());
    let prior = handle.verified_files(&commit.tree);
    let listing = match handle.tree_listing(&commit.tree) {
        Some(listing) => listing,
        None => Arc::new(TreeListing::read(root, &commit.tree, &tree).await?),
    };
    let verified = verify_disk(
        &listing,
        &tree,
        local.file_states()?,
        &tree_metadata,
        prior.as_deref(),
        &mut stamps,
    )
    .await?;
    for (path, stamp) in stamps {
        if Stamp::of(&path.symlink_metadata()?) != stamp {
            return Err(recovery("JJ status inputs changed during observation"));
        }
    }
    handle.verify_name(&ws)?;
    verify_git_head(&handle, root, git_head.as_ref())?;
    handle.check_head(&op, false).await?;
    if listing.len() <= MAX_CACHED_ENTRIES && listing.path_bytes <= MAX_CACHED_PATH_BYTES {
        handle.remember_listing(listing);
    }
    if !verified.is_empty() {
        handle.remember_files(Arc::new(VerifiedFiles {
            root: root.to_owned(),
            tree: commit.tree.clone(),
            stamps: verified,
        }));
    }
    // Only plain, unlabelled trees are admitted; otherwise divergence and its
    // full labelled identity are unknown rather than equal.
    Ok(commit.tree != baseline)
}

async fn verify_disk(
    listing: &TreeListing,
    tree: &MergedTree,
    states: FileStates<'_>,
    tree_metadata: &fs::Metadata,
    prior: Option<&VerifiedFiles>,
    stamps: &mut Vec<(PathBuf, Stamp)>,
) -> Result<HashMap<RepoPathBuf, Stamp>> {
    let mut verified = HashMap::new();
    let recorded_mtime = mtime(tree_metadata);
    let blobs = git::LocalBlobs::open(tree.store())?;
    let root = listing.root.as_path();
    let mut seen = vec![false; listing.len()];
    let mut pending = vec![root.to_owned()];
    let mut remaining_bytes = MAX_BYTES;
    while let Some(dir) = pending.pop() {
        let metadata = dir.symlink_metadata()?;
        if !metadata.is_dir() {
            return Err(unproven());
        }
        stamps.push((dir.clone(), Stamp::of(&metadata)));
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if dir == root
                && [".jj", ".git", ".plak"]
                    .iter()
                    .any(|name| entry.file_name() == *name)
            {
                continue;
            }
            let disk = entry.path();
            if let Some(index) = listing.dirs.get(&disk) {
                if std::mem::replace(&mut seen[*index], true) {
                    return Err(unproven());
                }
                pending.push(disk);
                continue;
            }
            // Never try to emulate ignore rules or interpret nested repos.
            let (index, path, value) = listing.files.get(&disk).ok_or_else(unproven)?;
            if std::mem::replace(&mut seen[*index], true) {
                return Err(unproven());
            }
            let metadata = disk.symlink_metadata()?;
            let stamp = Stamp::of(&metadata);
            match value {
                TreeValue::File { id, executable, .. }
                    if metadata.is_file() && (metadata.mode() & 0o111 != 0) == *executable =>
                {
                    let stat_clean = unchanged(states, path, &metadata, recorded_mtime);
                    if stat_clean
                        || prior.is_some_and(|prior| prior.stamps.get(path) == Some(&stamp))
                    {
                        blobs.require_presence(id)?;
                        if !stat_clean && verified.len() < MAX_FALLBACK_STAMPS {
                            verified.insert(path.clone(), stamp.clone());
                        }
                        stamps.push((disk, stamp));
                        continue;
                    }
                    let size = git::bound_blob(tree.store(), id, remaining_bytes.min(MAX_BLOB))?;
                    if metadata.len() != size {
                        return Err(unproven());
                    }
                    remaining_bytes -= size;
                    let mut actual = Vec::new();
                    let file = fs::File::open(&disk)?;
                    if Stamp::of(&file.metadata()?) != stamp {
                        return Err(unproven());
                    }
                    file.take(size + 1).read_to_end(&mut actual)?;
                    let mut recorded = Vec::new();
                    tree.store()
                        .read_file(path, id)
                        .await?
                        .take(size + 1)
                        .read_to_end(&mut recorded)
                        .await?;
                    if actual != recorded || actual.len() as u64 != size {
                        return Err(unproven());
                    }
                    if verified.len() < MAX_FALLBACK_STAMPS {
                        verified.insert(path.clone(), stamp.clone());
                    }
                }
                TreeValue::Symlink(id) if metadata.is_symlink() => {
                    git::bound_blob(tree.store(), id, 4096)?;
                    if fs::read_link(&disk)?
                        != Path::new(&tree.store().read_symlink(path, id).await?)
                    {
                        return Err(unproven());
                    }
                }
                _ => return Err(unproven()),
            }
            stamps.push((disk, stamp));
        }
    }
    if seen.contains(&false) {
        return Err(unproven());
    }
    Ok(verified)
}

fn mtime(metadata: &fs::Metadata) -> Option<i64> {
    i64::try_from(
        metadata
            .modified()
            .ok()?
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis(),
    )
    .ok()
}

// JJ persists size, millisecond mtime and executable state, but not inode.
// A ctime newer than mtime makes the observation ambiguous, even if another
// snapshot has since saved the same mtime for this entry. The second stat
// compares ctime and inode to catch changes during this observation.
fn unchanged(
    states: FileStates<'_>,
    path: &RepoPath,
    disk: &fs::Metadata,
    recorded_mtime: Option<i64>,
) -> bool {
    let Some(state) = states.get(path) else {
        return false;
    };
    state.materialized_conflict_data.is_none()
        && state.size == disk.len()
        && matches!(state.file_type, FileType::Normal { .. })
        && mtime(disk) == Some(state.mtime.0)
        && (disk.ctime(), disk.ctime_nsec()) <= (disk.mtime(), disk.mtime_nsec())
        && recorded_mtime.is_some_and(|time| state.mtime.0 < time)
}
