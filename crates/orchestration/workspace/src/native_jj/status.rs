//! A positive no-write proof, not an emulation of the JJ snapshot scanner.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{CommitId, TreeValue};
use jj_lib::merged_tree::MergedTree;
use jj_lib::repo_path::RepoPath;

use super::handles::{JjWorkspaceHandle, Stamp};
use super::{Result, git, protected, recovery, verify_git_head};

const MAX_ENTRIES: usize = 100_000;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_BLOB: u64 = 8 * 1024 * 1024;

fn unproven() -> super::Error {
    "native JJ status could not prove the checkout matches its recorded tree".into()
}

pub(super) async fn observe(path: &Path, base: Option<&str>) -> Result<bool> {
    let workspace = JjWorkspaceHandle::admit(path)?;
    let handle = workspace.open(true)?;
    let root = handle.root();
    let state = root.join(".jj/working_copy");
    let mut stamps = BTreeMap::new();
    for file in [state.join("checkout"), state.join("tree_state")] {
        let metadata = file.symlink_metadata()?;
        if !metadata.is_file() || metadata.len() > 64 * 1024 * 1024 {
            return Err(unproven());
        }
        stamps.insert(file, Stamp::of(&metadata));
    }
    // No head lock (a lockfile would itself be a real write), no index open
    // (the default index store can rebuild), and no GitBackend::read_commit.
    let op = handle.sole_head(false).await?;
    let view = handle.operation(&op).await?.view().await?;
    let ws = handle.workspace()?;
    let wc = ws.working_copy();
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
    verify_disk(root, &tree, &mut stamps).await?;
    for (path, stamp) in stamps {
        if Stamp::of(&path.symlink_metadata()?) != stamp {
            return Err(recovery("JJ status inputs changed during observation"));
        }
    }
    handle.verify_name(&ws)?;
    verify_git_head(&handle, root, git_head.as_ref())?;
    handle.verify_head(&op, false).await?;
    // Only plain, unlabelled trees are admitted; otherwise divergence and its
    // full labelled identity are unknown rather than equal.
    Ok(commit.tree != baseline)
}

async fn verify_disk(
    root: &Path,
    tree: &MergedTree,
    stamps: &mut BTreeMap<PathBuf, Stamp>,
) -> Result<()> {
    let mut expected = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    let mut entries = tree.entries();
    while let Some((path, value)) = entries.next().await {
        if protected(&path) || path.as_internal_file_string().len() > 4096 {
            return Err(unproven());
        }
        let disk = path.to_fs_path(root)?;
        let value = value?.into_resolved().ok().flatten().ok_or_else(unproven)?;
        for dir in disk.ancestors().skip(1).take_while(|dir| *dir != root) {
            dirs.insert(dir.to_owned());
            if expected.len() + dirs.len() > MAX_ENTRIES {
                return Err(unproven());
            }
        }
        expected.insert(disk, (path, value));
        if expected.len() + dirs.len() > MAX_ENTRIES {
            return Err(unproven());
        }
    }
    let mut pending = vec![root.to_owned()];
    let mut remaining_bytes = MAX_BYTES;
    while let Some(dir) = pending.pop() {
        let metadata = dir.symlink_metadata()?;
        if !metadata.is_dir() {
            return Err(unproven());
        }
        stamps.insert(dir.clone(), Stamp::of(&metadata));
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
            if dirs.remove(&disk) {
                pending.push(disk);
                continue;
            }
            // Never try to emulate ignore rules or interpret nested repos.
            let (path, value) = expected.remove(&disk).ok_or_else(unproven)?;
            let metadata = disk.symlink_metadata()?;
            let stamp = Stamp::of(&metadata);
            match value {
                TreeValue::File { id, executable, .. }
                    if metadata.is_file() && (metadata.mode() & 0o111 != 0) == executable =>
                {
                    let size = git::bound_blob(tree.store(), &id, remaining_bytes.min(MAX_BLOB))?;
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
                        .read_file(&path, &id)
                        .await?
                        .take(size + 1)
                        .read_to_end(&mut recorded)
                        .await?;
                    if actual != recorded || actual.len() as u64 != size {
                        return Err(unproven());
                    }
                }
                TreeValue::Symlink(id) if metadata.is_symlink() => {
                    git::bound_blob(tree.store(), &id, 4096)?;
                    if fs::read_link(&disk)?
                        != Path::new(&tree.store().read_symlink(&path, &id).await?)
                    {
                        return Err(unproven());
                    }
                }
                _ => return Err(unproven()),
            }
            stamps.insert(disk, stamp);
        }
    }
    if !expected.is_empty() || !dirs.is_empty() {
        return Err(unproven());
    }
    Ok(())
}
