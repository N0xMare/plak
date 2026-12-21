//! Three-way landing of a sealed candidate into a JJ target workspace.
//!
//! The merge is JJ's own: a scratch commit carrying the incoming tree on the
//! base is rebased onto the target's snapshotted working-copy commit, so its
//! tree is `target + (incoming - base)` with first-class conflicts. A clean
//! result is squashed into the working copy; a conflicted one never touches
//! it. Scratch commits are abandoned afterwards.

use super::{
    ENTRY_TEMPLATE, Entry, Repo, change, exact, is_protected, parse_entries, recovery, refused,
};
use crate::workspace::occupancy_vcs::{
    ADOPT_RECEIPT_FILE_LIMIT, AdoptFailure, AdoptLanding, AdoptRequest, ChangeKind, ChangedPath,
    ConflictPath, VcsError, VcsErrorKind,
};

fn failure(error: VcsError) -> AdoptFailure {
    if error.kind == VcsErrorKind::RecoveryRequired {
        AdoptFailure::RecoveryRequired(error.detail)
    } else {
        AdoptFailure::Unavailable(error.detail)
    }
}

fn contents(path: &str) -> ConflictPath {
    ConflictPath {
        path: path.to_owned(),
        kind: "contents".into(),
    }
}

pub(super) fn adopt(request: &AdoptRequest<'_>) -> Result<AdoptLanding, AdoptFailure> {
    let target = Repo::open(request.target_path).map_err(failure)?;
    if request.child_path.symlink_metadata().is_ok() {
        let child = Repo::open(request.child_path).map_err(failure)?;
        if !child.same_repo(&target) {
            return Err(AdoptFailure::Unavailable(
                "candidate belongs to a different JJ repository".into(),
            ));
        }
    }
    let _lock = target.lock().map_err(failure)?;
    if request.source_agent_id.is_some()
        && request
            .child_path
            .try_exists()
            .map_err(|error| AdoptFailure::Unavailable(error.to_string()))?
    {
        super::validate_jj_copy_base(request.child_path, request.base_commit).map_err(failure)?;
    }
    let _namespace = crate::workspace::occupancy_vcs::reserve_candidate_namespace(
        &target.git_dir,
        request.namespace,
    )
    .map_err(failure)?;
    let mut scratch = Vec::new();
    let result = land(&target, request, &mut scratch);
    if let Err(error) = target.abandon(&scratch) {
        tracing::warn!(detail = %error.detail, "JJ adoption scratch commits remain visible");
    }
    result.map_err(failure)?
}

fn land(
    target: &Repo,
    request: &AdoptRequest<'_>,
    scratch: &mut Vec<String>,
) -> Result<Result<AdoptLanding, AdoptFailure>, VcsError> {
    let (base, incoming) = (request.base_commit, request.candidate.commit.as_str());
    let (base_rev, incoming_rev) = (exact(base)?, exact(incoming)?);
    target.commit(&base_rev)?;
    target.commit(&incoming_rev)?;
    let head = target.snapshot_commit()?;
    let before = target.describe(&head)?;
    if request
        .expected_target
        .is_some_and(|expected| !before.matches_expectation(expected))
    {
        return Ok(Err(AdoptFailure::TargetChanged(before.token())));
    }
    let head_rev = exact(&head.id)?;
    let merged = target.new_commit(&[base.to_owned()], incoming, "plak adopt")?;
    scratch.push(merged.clone());
    let merged_rev = change(&merged)?;
    target.jj(
        true,
        [
            "--ignore-working-copy",
            "rebase",
            "--ignore-immutable",
            "-r",
            &merged_rev,
            "-o",
            &head_rev,
        ],
    )?;
    let entries = parse_entries(&target.jj(
        false,
        [
            "--ignore-working-copy",
            "diff",
            "-r",
            &merged_rev,
            "-T",
            ENTRY_TEMPLATE,
        ],
    )?)?;
    let paths = entries
        .iter()
        .filter(|entry| entry.conflict)
        .map(|entry| entry.path.as_str())
        .collect::<Vec<_>>();
    if !paths.is_empty() {
        return Ok(Err(AdoptFailure::Conflict {
            paths: paths.iter().map(|path| contents(path)).collect(),
        }));
    }
    let files = plan(target, &entries)?;
    let after = if entries.is_empty() {
        before.clone()
    } else {
        let expected = target.describe(&target.commit(&merged_rev)?)?;
        target
            .jj(
                true,
                [
                    "squash",
                    "--ignore-immutable",
                    "--use-destination-message",
                    "--from",
                    &merged_rev,
                    "--into",
                    "@",
                ],
            )
            .map_err(|error| {
                recovery(format!(
                    "JJ adoption outcome uncertain; recovery required: {}",
                    error.detail
                ))
            })?;
        verify_landing(target, &expected.content)?
    };
    let refs = crate::workspace::occupancy_vcs::pins::landing(request, &head.id, &after.commit);
    let refs = refs
        .iter()
        .map(|(name, id)| (name.clone(), Some(id.as_str())))
        .collect::<Vec<_>>();
    target.update_pins(&refs, false).map_err(|error| {
        recovery(format!(
            "retain adoption provenance after publication: {}",
            error.detail
        ))
    })?;
    if request.source_agent_id.is_some()
        && request
            .child_path
            .try_exists()
            .map_err(|error| recovery(error.to_string()))?
    {
        crate::workspace::git_redirect_fence::install_jj(request.child_path, incoming)
            .map_err(recovery)?;
    }
    Ok(Ok(AdoptLanding {
        target_before: before.token(),
        target_after: after.token(),
        files_changed: u32::try_from(entries.len()).unwrap_or(u32::MAX),
        files,
        child_base: None,
    }))
}

pub(super) fn verify_landing(
    target: &Repo,
    expected: &str,
) -> Result<super::VcsSnapshot, VcsError> {
    let readback = || {
        if !target.commits("@ & conflicts()")?.is_empty() {
            return Err(refused("working copy has conflicts"));
        }
        let after = target.describe(&target.commit("@")?)?;
        if after.content != expected {
            return Err(refused("working copy differs from the planned merge"));
        }
        Ok(after)
    };
    readback().map_err(|error| {
        recovery(format!(
            "JJ adoption published but readback failed: {}",
            error.detail
        ))
    })
}

/// The receipt for a clean landing, refusing what checkout must not write.
fn plan(target: &Repo, entries: &[Entry]) -> Result<Vec<ChangedPath>, VcsError> {
    let mut files = Vec::new();
    for entry in entries {
        let renamed = entry.status == "renamed";
        if is_protected(&entry.path) || (renamed && is_protected(&entry.source)) {
            return Err(refused("adoption refused a protected path"));
        }
        if entry.path.len() > 4096
            || entry
                .path
                .split('/')
                .any(|part| part.eq_ignore_ascii_case(".git") || part.eq_ignore_ascii_case(".jj"))
        {
            return Err(refused("adoption found an unsupported or colliding path"));
        }
        if entry.target_type == "git-submodule" {
            return Err(refused("JJ adoption does not materialize Git submodules"));
        }
        let status = match entry.status.as_str() {
            "added" | "copied" => ChangeKind::Added,
            "removed" => ChangeKind::Deleted,
            "renamed" => ChangeKind::Renamed,
            _ if entry.source_type != entry.target_type => ChangeKind::TypeChanged,
            _ => ChangeKind::Modified,
        };
        if matches!(status, ChangeKind::Added | ChangeKind::Renamed)
            && target.root.join(&entry.path).symlink_metadata().is_ok()
        {
            return Err(recovery(
                "adoption would overwrite an untracked or colliding entry; files preserved",
            ));
        }
        if files.len() <= ADOPT_RECEIPT_FILE_LIMIT {
            files.push(ChangedPath {
                status,
                path: entry.path.clone(),
                from: renamed.then(|| entry.source.clone()),
            });
        }
    }
    Ok(files)
}
