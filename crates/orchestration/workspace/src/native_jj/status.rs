//! A positive no-write proof, not an emulation of the JJ snapshot scanner.

use std::collections::HashMap;
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{CommitId, TreeId, TreeValue};
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::protos::local_working_copy::{FileState, FileStateEntry, FileType, TreeState};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use prost::Message as _;
use rayon::prelude::*;

use super::handles::{JjWorkspaceHandle, Stamp, read_small};
use super::{Result, git, phase, protected, recovery, verify_git_head};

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

    fn is_cacheable(&self) -> bool {
        self.len() <= MAX_CACHED_ENTRIES && self.path_bytes <= MAX_CACHED_PATH_BYTES
    }

    fn len(&self) -> usize {
        self.files.len() + self.dirs.len()
    }
}

pub(super) struct DiskProof {
    root: PathBuf,
    tree: TreeId,
    stamps: HashMap<RepoPathBuf, Stamp>,
    directories: Vec<(PathBuf, Stamp)>,
}

impl DiskProof {
    pub(super) fn matches(&self, root: &Path, tree: &TreeId) -> bool {
        self.root == root && self.tree == *tree
    }
}

fn unproven() -> super::Error {
    "native JJ status could not prove the checkout matches its recorded tree".into()
}

pub(super) async fn observe(path: &Path, base: Option<&str>) -> Result<bool> {
    let started = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    observe_at(path, base, started).await
}

async fn observe_at(path: &Path, base: Option<&str>, started: u128) -> Result<bool> {
    let workspace = JjWorkspaceHandle::admit(path)?;
    let handle = workspace.open(true)?;
    let root = handle.root();
    let state = root.join(".jj/working_copy");
    let checkout = state.join("checkout");
    let checkout_metadata = checkout.symlink_metadata()?;
    if !checkout_metadata.is_file() || checkout_metadata.len() > 64 * 1024 * 1024 {
        return Err(unproven());
    }
    let tree_state = state.join("tree_state");
    let tree_metadata = tree_state.symlink_metadata()?;
    let (tree_stamp, bytes) = read_small(&tree_state, 64 * 1024 * 1024)?;
    if tree_stamp != Stamp::of(&tree_metadata) {
        return Err(unproven());
    }
    let mut stamps = vec![
        (checkout, Stamp::of(&checkout_metadata)),
        (tree_state, tree_stamp),
    ];
    // JJ's normal tree-state loader probes executable-bit support by creating
    // a temporary file, and initializes a missing tree-state file. Decode
    // the pinned library's records instead so observation is read only.
    let state = TreeState::decode(bytes.as_slice())?;
    if state
        .sparse_patterns
        .as_ref()
        .is_some_and(|patterns| patterns.prefixes != [""])
    {
        return Err(unproven());
    }
    // No head lock (a lockfile would itself be a real write), no index open
    // (the default index store can rebuild), and no GitBackend::read_commit.
    let op = handle.sole_head(false).await?;
    let view = handle.operation(&op).await?.view().await?;
    let ws = handle.workspace()?;
    let wc = ws.working_copy();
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
    #[expect(deprecated, reason = "JJ also reads legacy resolved tree states")]
    let recorded_tree = match state.tree_ids.as_slice() {
        [] => &state.legacy_tree_id,
        [only] => only,
        _ => return Err(unproven()),
    };
    if !state.conflict_labels.is_empty() || recorded_tree != commit.tree.as_bytes() {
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
    let prior = handle.disk_proof(&commit.tree);
    let listing = match handle.tree_listing(&commit.tree) {
        Some(listing) => listing,
        None => Arc::new(TreeListing::read(root, &commit.tree, &tree).await?),
    };
    let verified = verify_disk(
        &listing,
        &tree,
        &state.file_states,
        &tree_metadata,
        prior.as_deref(),
        started,
        &mut stamps,
    )
    .await?;
    stat_pool()?.install(|| {
        stamps.par_chunks(64).try_for_each(|chunk| {
            for (path, stamp) in chunk {
                if Stamp::of(&path.symlink_metadata()?) != *stamp {
                    return Err(recovery("JJ status inputs changed during observation"));
                }
            }
            Ok(())
        })
    })?;
    handle.verify_name(&ws)?;
    verify_git_head(&handle, root, git_head.as_ref())?;
    handle.check_head(&op, false).await?;
    handle.remember_observation(
        listing.is_cacheable().then_some(listing),
        Arc::new(verified),
    );
    // Only plain, unlabelled trees are admitted; otherwise divergence and its
    // full labelled identity are unknown rather than equal.
    Ok(commit.tree != baseline)
}

// Share a small stat pool rather than multiply the thread count by the
// number of repository jobs. The initiating blocking job joins every scan.
fn stat_pool() -> Result<&'static rayon::ThreadPool> {
    static POOL: OnceLock<std::result::Result<rayon::ThreadPool, rayon::ThreadPoolBuildError>> =
        OnceLock::new();
    POOL.get_or_init(|| rayon::ThreadPoolBuilder::new().num_threads(4).build())
        .as_ref()
        .map_err(|error| phase("initialize read-only stat pool", Box::new(error)))
}

async fn verify_disk(
    listing: &TreeListing,
    tree: &MergedTree,
    entries: &[FileStateEntry],
    tree_metadata: &fs::Metadata,
    prior: Option<&DiskProof>,
    started: u128,
    stamps: &mut Vec<(PathBuf, Stamp)>,
) -> Result<DiskProof> {
    if entries.len() > MAX_ENTRIES {
        return Err(unproven());
    }
    let mut states = HashMap::with_capacity(entries.len());
    for entry in entries {
        let path = RepoPath::from_internal_string(&entry.path)?;
        if states
            .insert(path, entry.state.as_ref().ok_or_else(unproven)?)
            .is_some()
        {
            return Err(unproven());
        }
    }
    let mut verified = HashMap::new();
    let recorded_mtime = mtime(tree_metadata);
    let blobs = git::LocalBlobs::open(tree.store())?;
    let (files, mut directories) = match prior {
        Some(prior)
            if prior.directories.len() == listing.dirs.len() + 1
                && stat_pool()?.install(|| {
                    prior.directories.par_iter().all(|(path, stamp)| {
                        // Recheck age in case the host clock moved backwards.
                        stamp.predates_probe(started)
                            && path
                                .symlink_metadata()
                                .is_ok_and(|meta| Stamp::of(&meta) == *stamp)
                    })
                }) =>
        {
            // This exact set of directory entries was already checked. Stat
            // every tracked file again; its directory cannot witness a write
            // to an existing file.
            let files = listing
                .files
                .iter()
                .map(|(disk, (_, path, value))| (disk.clone(), path, value))
                .collect();
            (files, prior.directories.clone())
        }
        _ => enumerate(listing)?,
    };
    stamps.extend(directories.iter().cloned());
    if !listing.is_cacheable()
        || directories
            .iter()
            .any(|(_, stamp)| !stamp.predates_probe(started))
    {
        directories.clear();
    }
    let metadata = stat_pool()?.install(|| {
        files
            .par_iter()
            .map(|(path, _, _)| path.symlink_metadata())
            .collect::<std::io::Result<Vec<_>>>()
    })?;
    let mut remaining_bytes = MAX_BYTES;
    for ((disk, path, value), metadata) in files.into_iter().zip(metadata) {
        let stamp = Stamp::of(&metadata);
        match value {
            TreeValue::File { id, executable, .. }
                if metadata.is_file() && (metadata.mode() & 0o111 != 0) == *executable =>
            {
                let stat_clean = states
                    .get(path.as_ref())
                    .is_some_and(|state| unchanged(state, &metadata, recorded_mtime, *executable));
                let reusable = stamp.predates_probe(started);
                if stat_clean
                    || (reusable
                        && prior.is_some_and(|prior| prior.stamps.get(path) == Some(&stamp)))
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
                if reusable && verified.len() < MAX_FALLBACK_STAMPS {
                    verified.insert(path.clone(), stamp.clone());
                }
            }
            TreeValue::Symlink(id) if metadata.is_symlink() => {
                let reusable = stamp.predates_probe(started);
                if reusable && prior.is_some_and(|prior| prior.stamps.get(path) == Some(&stamp)) {
                    blobs.require_presence(id)?;
                } else {
                    git::bound_blob(tree.store(), id, 4096)?;
                    if fs::read_link(&disk)?
                        != Path::new(&tree.store().read_symlink(path, id).await?)
                    {
                        return Err(unproven());
                    }
                }
                if reusable && verified.len() < MAX_FALLBACK_STAMPS {
                    verified.insert(path.clone(), stamp.clone());
                }
            }
            _ => return Err(unproven()),
        }
        stamps.push((disk, stamp));
    }
    Ok(DiskProof {
        root: listing.root.clone(),
        tree: listing.tree.clone(),
        stamps: verified,
        directories,
    })
}

type ListedFiles<'a> = Vec<(PathBuf, &'a RepoPathBuf, &'a TreeValue)>;

fn enumerate(listing: &TreeListing) -> Result<(ListedFiles<'_>, Vec<(PathBuf, Stamp)>)> {
    let root = listing.root.as_path();
    let mut directories = Vec::new();
    let mut seen = vec![false; listing.len()];
    let mut pending = vec![root.to_owned()];
    let mut files = Vec::with_capacity(listing.files.len());
    while let Some(dir) = pending.pop() {
        let metadata = dir.symlink_metadata()?;
        if !metadata.is_dir() {
            return Err(unproven());
        }
        directories.push((dir.clone(), Stamp::of(&metadata)));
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
            files.push((disk, path, value));
        }
    }
    if seen.contains(&false) {
        return Err(unproven());
    }
    Ok((files, directories))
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
    state: &FileState,
    disk: &fs::Metadata,
    recorded_mtime: Option<i64>,
    executable: bool,
) -> bool {
    let expected = if executable {
        FileType::Executable
    } else {
        FileType::Normal
    };
    state.materialized_conflict_data.is_none()
        && state.size == disk.len()
        && state.file_type == i32::from(expected)
        && mtime(disk) == Some(state.mtime_millis_since_epoch)
        && (disk.ctime(), disk.ctime_nsec()) <= (disk.mtime(), disk.mtime_nsec())
        && snapshot_covers_mtime(state.mtime_millis_since_epoch, recorded_mtime)
}

fn snapshot_covers_mtime(file_mtime: i64, recorded_mtime: Option<i64>) -> bool {
    recorded_mtime.is_some_and(|time| file_mtime < time)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jj_stat_shortcut_excludes_the_tree_state_timestamp_tick() {
        assert!(snapshot_covers_mtime(10, Some(11)));
        assert!(!snapshot_covers_mtime(10, Some(10)));
        assert!(!snapshot_covers_mtime(10, Some(9)));
        assert!(!snapshot_covers_mtime(10, None));
    }

    #[test]
    fn jj_probing_a_sibling_preserves_a_warm_workspace_listing() {
        let root = super::super::tests::native_repo();
        let first =
            super::super::tests::mint(root.path(), "first-probe", root.path(), None).unwrap();
        let second =
            super::super::tests::mint(root.path(), "second-probe", root.path(), None).unwrap();
        let workspace = JjWorkspaceHandle::admit(&first.path).unwrap();
        let handle = workspace.open(true).unwrap();
        let tree = git::plain_commit(
            handle.loader().store(),
            &CommitId::try_from_hex(&first.base.commit).unwrap(),
        )
        .unwrap()
        .tree;
        assert!(!super::super::dirty(&first.path));
        let listing = handle.tree_listing(&tree).unwrap();
        let proof = handle.disk_proof(&tree).unwrap();
        assert!(!super::super::dirty(&second.path));
        assert!(Arc::ptr_eq(&listing, &handle.tree_listing(&tree).unwrap()));
        assert!(Arc::ptr_eq(&proof, &handle.disk_proof(&tree).unwrap()));
    }

    #[test]
    fn jj_probe_retains_only_old_file_symlink_and_directory_witnesses() {
        let root = super::super::tests::native_repo();
        let file = root.path().join("SEED.txt");
        let link = root.path().join("link");
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(UNIX_EPOCH + std::time::Duration::from_secs(1_000_000))
            .unwrap();
        std::os::unix::fs::symlink("SEED.txt", &link).unwrap();
        let commit = super::super::snapshot(root.path()).unwrap().commit;
        let touched_at = |path: &Path| {
            let m = path.symlink_metadata().unwrap();
            let (sec, ns) = (m.mtime(), m.mtime_nsec()).max((m.ctime(), m.ctime_nsec()));
            u128::try_from(sec).unwrap() * 1_000_000_000 + u128::try_from(ns).unwrap()
        };
        let workspace = JjWorkspaceHandle::admit(root.path()).unwrap();
        let handle = workspace.open(true).unwrap();
        let tree = git::plain_commit(
            handle.loader().store(),
            &CommitId::try_from_hex(&commit).unwrap(),
        )
        .unwrap()
        .tree;
        let inspect = |started: u128| {
            assert!(!super::super::drive(observe_at(root.path(), Some(&commit), started)).unwrap());
            handle.disk_proof(&tree).unwrap()
        };
        let newest = [file.as_path(), link.as_path(), root.path()]
            .into_iter()
            .map(touched_at)
            .max()
            .unwrap();
        let old = inspect(newest + 1_000_000_000);
        assert_eq!(old.stamps.len(), 2);
        assert_eq!(old.directories.len(), 1);
        for (path, name) in [(&file, "SEED.txt"), (&link, "link")] {
            let just_short = inspect(touched_at(path) + 999_999_999);
            assert!(
                !just_short
                    .stamps
                    .contains_key(RepoPath::from_internal_string(name).unwrap())
            );
        }
        let just_short = inspect(touched_at(root.path()) + 999_999_999);
        assert_eq!(just_short.directories, []);
    }
}
