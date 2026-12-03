use futures::{AsyncReadExt as _, StreamExt as _};
use jj_lib::backend::{FileId, MergedTreeValue, TreeValue};
use jj_lib::conflicts::MIN_CONFLICT_MARKER_LEN;
use jj_lib::git_backend::GitBackend;
use jj_lib::merged_tree::MergedTree;
use jj_lib::object_id::ObjectId as _;
use jj_lib::repo_path::RepoPath;

use super::{Result, git};
use crate::workspace::occupancy_vcs::{
    AdoptRequest, ConflictPath, ConflictPin, RevertRange, VcsSnapshot, candidate_base_ref,
    candidate_ref, candidate_refs,
};

pub(super) fn has_revert_pins(
    backend: &GitBackend,
    request: &AdoptRequest<'_>,
    range: &RevertRange,
) -> Result<bool> {
    let [_, _, before, after] = candidate_refs(request.namespace, request.candidate_id);
    for (reference, expected) in [(before, &range.before), (after, &range.after)] {
        if git::read_pin(backend, &reference)?.is_none_or(|id| id.hex() != *expected) {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn pin_candidate(
    backend: &GitBackend,
    request: &AdoptRequest<'_>,
    pin: &ConflictPin,
    snapshot: &VcsSnapshot,
    base: &VcsSnapshot,
) -> Result<()> {
    git::update_pins(
        backend,
        &[
            (
                candidate_ref(request.namespace, &pin.id),
                Some(&snapshot.commit),
            ),
            (
                candidate_base_ref(request.namespace, &pin.id),
                Some(&base.commit),
            ),
        ],
        git::PinMode::Replace,
    )
}

pub(super) async fn unresolved_paths(
    request: &AdoptRequest<'_>,
    tree: &MergedTree,
) -> Result<Vec<ConflictPath>> {
    let mut paths = Vec::new();
    if request.accept_conflicts {
        return Ok(paths);
    }
    for name in request.resolver_paths {
        let path = RepoPath::from_internal_string(name)?;
        let value = tree.path_value(path).await?;
        let unresolved = if let Some(TreeValue::File { id, .. }) = value.as_normal() {
            let data = read_file(tree, path, id, 1024 * 1024 * 1024).await?;
            !data.contains(&0) && data.split(|&byte| byte == b'\n').any(is_marker)
        } else {
            !value.is_resolved()
        };
        if unresolved {
            paths.push(ConflictPath {
                path: name.clone(),
                kind: "unresolved markers".into(),
            });
        }
    }
    Ok(paths)
}

fn is_marker(line: &[u8]) -> bool {
    let Some(&marker @ (b'<' | b'>')) = line.first() else {
        return false;
    };
    let len = line.iter().take_while(|&&byte| byte == marker).count();
    len >= MIN_CONFLICT_MARKER_LEN && line.get(len).is_none_or(u8::is_ascii_whitespace)
}

pub(super) async fn changed_revert_conflicts(
    base: &MergedTree,
    target: &MergedTree,
    incoming: &MergedTree,
) -> Result<Vec<ConflictPath>> {
    let mut paths = Vec::new();
    let mut conflicts = base.conflicts();
    while let Some((path, value)) = conflicts.next().await {
        let value = value?.simplify();
        if value != target.path_value(&path).await?.simplify()
            && value != incoming.path_value(&path).await?.simplify()
        {
            // Flattening a reverse merge can cancel a side chosen by a later
            // resolver, even though that resolution changed the adopted path.
            paths.push(contents(&path));
        }
    }
    Ok(paths)
}

fn contents(path: &RepoPath) -> ConflictPath {
    ConflictPath {
        path: path.as_internal_file_string().to_owned(),
        kind: "contents".into(),
    }
}

async fn read_file(tree: &MergedTree, path: &RepoPath, id: &FileId, limit: u64) -> Result<Vec<u8>> {
    git::bound_blob(tree.store(), id, limit)?;
    let mut data = Vec::new();
    tree.store()
        .read_file(path, id)
        .await?
        .read_to_end(&mut data)
        .await?;
    Ok(data)
}

pub(super) async fn new_conflicts(
    merged: &MergedTree,
    target: &MergedTree,
    incoming: &MergedTree,
    accept_incoming: impl Fn(&RepoPath) -> bool,
    mut pinnable: bool,
) -> Result<(Vec<ConflictPath>, bool)> {
    let mut paths = Vec::new();
    let mut conflicts = merged.conflicts();
    while let Some((path, value)) = conflicts.next().await {
        let value = value?.simplify();
        if value == target.path_value(&path).await?.simplify() {
            // An unchanged target conflict is not part of the incoming delta.
            continue;
        }
        if accept_incoming(&path) && value == incoming.path_value(&path).await?.simplify() {
            continue;
        }
        if pinnable {
            pinnable = is_text_conflict(merged, &path, &value).await?;
        }
        paths.push(contents(&path));
    }
    Ok((paths, pinnable))
}

async fn is_text_conflict(
    tree: &MergedTree,
    path: &RepoPath,
    value: &MergedTreeValue,
) -> Result<bool> {
    if !value
        .adds()
        .all(|term| matches!(term, Some(TreeValue::File { .. })))
    {
        return Ok(false);
    }
    for term in value.iter().flatten() {
        let TreeValue::File { id, .. } = term else {
            return Ok(false);
        };
        if read_file(tree, path, id, 1024 * 1024 * 1024)
            .await?
            .contains(&0)
        {
            return Ok(false);
        }
    }
    Ok(true)
}
