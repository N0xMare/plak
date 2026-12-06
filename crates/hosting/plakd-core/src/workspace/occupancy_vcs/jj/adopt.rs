//! Three-way landing of a sealed candidate into a JJ target workspace.
//!
//! The merge is JJ's own: a scratch commit carrying the incoming tree on the
//! base is rebased onto the target's snapshotted working-copy commit, so its
//! tree is `target + (incoming - base)` with first-class conflicts. A clean
//! result is squashed into the working copy; a conflicted one never touches
//! it. Scratch commits are abandoned afterwards, and a pinned conflict
//! candidate stays readable through its provenance refs.

use std::collections::BTreeSet;

use super::{
    ENTRY_TEMPLATE, Entry, Repo, change, exact, file, has_marker, is_protected, parse_entries,
    parse_paths, recovery, refused,
};
use crate::workspace::occupancy_vcs::{
    ADOPT_RECEIPT_FILE_LIMIT, AdoptFailure, AdoptLanding, AdoptRequest, ChangeKind, ChangedPath,
    ConflictCandidate, ConflictPath, VcsError, VcsErrorKind, candidate_base_ref, candidate_ref,
    candidate_refs,
};

/// Most paths passed to one step as filesets; larger sets are not pinned or
/// accepted.
const MAX_FILESET_PATHS: usize = 1024;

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
    if request.revert.is_none() && request.child_path.symlink_metadata().is_ok() {
        let child = Repo::open(request.child_path).map_err(failure)?;
        if !child.same_repo(&target) {
            return Err(AdoptFailure::Unavailable(
                "candidate belongs to a different JJ repository".into(),
            ));
        }
    }
    let _lock = target.lock().map_err(failure)?;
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
    let (base, incoming) = match request.revert {
        Some(range) => {
            let [_, _, before, after] = candidate_refs(request.namespace, request.candidate_id);
            if target.read_pin(&before)?.as_deref() != Some(range.before.as_str())
                || target.read_pin(&after)?.as_deref() != Some(range.after.as_str())
            {
                return Ok(Err(AdoptFailure::NotApplicable(
                    "adoption provenance pins are missing or changed; nothing was reverted".into(),
                )));
            }
            (range.after.as_str(), range.before.as_str())
        }
        None => (request.base_commit, request.candidate.commit.as_str()),
    };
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
    if !request.accept_conflicts && !request.resolver_paths.is_empty() {
        let paths = unresolved(target, &incoming_rev, request.resolver_paths)?;
        if !paths.is_empty() {
            return Ok(Err(AdoptFailure::Conflict {
                paths,
                candidate: None,
            }));
        }
    }
    if let Some(reason) = request.resolution_refusal {
        return Ok(Err(AdoptFailure::NotApplicable(reason.to_owned())));
    }
    let head_rev = exact(&head.id)?;
    if request.revert.is_some() {
        let paths = revert_conflicts(target, &base_rev, &head_rev, &incoming_rev)?;
        if !paths.is_empty() {
            return Ok(Err(AdoptFailure::Conflict {
                paths,
                candidate: None,
            }));
        }
    }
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
    let paths = new_conflicts(target, request, &entries, &incoming_rev, &merged_rev)?;
    if !paths.is_empty() {
        let candidate = match request.conflict_pin {
            Some(pin)
                if text_conflicts(
                    target,
                    [&base_rev, &head_rev, &incoming_rev],
                    &merged_rev,
                    &paths,
                )? =>
            {
                // A resolver publishes this ancestry: a sibling copy of the
                // target, never the target's working-copy commit itself.
                let frozen = target.new_commit(&head.parents, &head.id, "plak conflict base")?;
                scratch.push(frozen.clone());
                let frozen_rev = change(&frozen)?;
                target.jj(
                    true,
                    [
                        "--ignore-working-copy",
                        "rebase",
                        "--ignore-immutable",
                        "-r",
                        &merged_rev,
                        "-o",
                        &frozen_rev,
                    ],
                )?;
                target.jj(
                    true,
                    [
                        "--ignore-working-copy",
                        "describe",
                        "--ignore-immutable",
                        "-m",
                        &pin.label,
                        &merged_rev,
                    ],
                )?;
                let snapshot = target.describe(&target.commit(&merged_rev)?)?;
                let base = target.describe(&target.commit(&frozen_rev)?)?;
                target.update_pins(
                    &[
                        (
                            candidate_ref(request.namespace, &pin.id),
                            Some(snapshot.commit.as_str()),
                        ),
                        (
                            candidate_base_ref(request.namespace, &pin.id),
                            Some(base.commit.as_str()),
                        ),
                    ],
                    false,
                )?;
                Some(Box::new(ConflictCandidate { snapshot, base }))
            }
            _ => None,
        };
        return Ok(Err(AdoptFailure::Conflict {
            paths: paths.iter().map(|path| contents(path)).collect(),
            candidate,
        }));
    }
    let files = plan(target, &entries)?;
    let after = if entries.is_empty() {
        before.clone()
    } else {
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
        target.describe(&target.commit("@")?)?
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
    Ok(Ok(AdoptLanding {
        target_before: before.token(),
        target_after: after.token(),
        files_changed: u32::try_from(entries.len()).unwrap_or(u32::MAX),
        files,
        child_base: None,
    }))
}

fn filesets(paths: &[String]) -> Result<Vec<String>, VcsError> {
    paths.iter().map(|path| file(path)).collect()
}

/// Resolver paths whose incoming content is still a conflict or holds
/// conflict markers.
fn unresolved(
    target: &Repo,
    incoming: &str,
    names: &[String],
) -> Result<Vec<ConflictPath>, VcsError> {
    if names.len() > MAX_FILESET_PATHS {
        return Err(refused("too many resolver paths to inspect"));
    }
    let mut args = [
        "--ignore-working-copy",
        "file",
        "list",
        "-r",
        incoming,
        "-T",
        "json(path) ++ \"\\t\" ++ conflict ++ \"\\t\" ++ file_type ++ \"\\n\"",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(filesets(names)?);
    let listed = target.jj(false, &args)?;
    let mut paths = Vec::new();
    for name in names {
        let line = listed.lines().find_map(|line| {
            let (path, rest) = line.split_once('\t')?;
            (serde_json::from_str::<String>(path).ok()? == *name).then_some(rest)
        });
        let unresolved = match line {
            Some(rest) if rest.starts_with("true\t") => true,
            Some("false\tfile") => has_marker(&super::jj(
                &target.root,
                false,
                [
                    "--ignore-working-copy",
                    "file",
                    "show",
                    "-r",
                    incoming,
                    &file(name)?,
                ],
            )?),
            _ => false,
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

fn changed(
    target: &Repo,
    from: &str,
    to: &str,
    paths: &[String],
) -> Result<BTreeSet<String>, VcsError> {
    let mut args = [
        "--ignore-working-copy",
        "diff",
        "--from",
        from,
        "--to",
        to,
        "-T",
        "json(path) ++ \"\\n\"",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(filesets(paths)?);
    Ok(parse_paths(&target.jj(false, &args)?)?
        .into_iter()
        .collect())
}

/// A conflict the reverted adoption recorded and that both the target and
/// the pre-adoption tree have since moved away from: flattening the reverse
/// merge would cancel a side a later resolution chose.
fn revert_conflicts(
    target: &Repo,
    base: &str,
    head: &str,
    incoming: &str,
) -> Result<Vec<ConflictPath>, VcsError> {
    let conflicted = parse_paths(&target.jj(
        false,
        [
            "--ignore-working-copy",
            "file",
            "list",
            "-r",
            base,
            "-T",
            "if(conflict, json(path) ++ \"\\n\")",
        ],
    )?)?;
    if conflicted.is_empty() {
        return Ok(Vec::new());
    }
    if conflicted.len() > MAX_FILESET_PATHS {
        return Err(refused("too many recorded conflicts to revert"));
    }
    let target_moved = changed(target, base, head, &conflicted)?;
    let incoming_moved = changed(target, base, incoming, &conflicted)?;
    Ok(conflicted
        .iter()
        .filter(|path| target_moved.contains(*path) && incoming_moved.contains(*path))
        .map(|path| contents(path))
        .collect())
}

/// Conflicts the merge introduced, other than incoming conflicts this
/// adoption accepts unchanged.
fn new_conflicts(
    target: &Repo,
    request: &AdoptRequest<'_>,
    entries: &[Entry],
    incoming: &str,
    merged: &str,
) -> Result<Vec<String>, VcsError> {
    let accepts = |path: &str| {
        request.revert.is_some()
            || (request.accept_conflicts && request.resolver_paths.iter().any(|name| name == path))
    };
    let conflicted = entries
        .iter()
        .filter(|entry| entry.conflict)
        .map(|entry| entry.path.clone())
        .collect::<Vec<_>>();
    let accepted = conflicted
        .iter()
        .filter(|path| accepts(path))
        .cloned()
        .collect::<Vec<_>>();
    let differ = if accepted.is_empty() || accepted.len() > MAX_FILESET_PATHS {
        accepted.iter().cloned().collect()
    } else {
        changed(target, incoming, merged, &accepted)?
    };
    Ok(conflicted
        .into_iter()
        .filter(|path| !accepts(path) || differ.contains(path))
        .collect())
}

/// Whether every conflict is between regular text files, so a resolver can
/// edit its markers. The base side may be absent.
fn text_conflicts(
    target: &Repo,
    sides: [&str; 3],
    merged: &str,
    paths: &[String],
) -> Result<bool, VcsError> {
    if paths.len() > MAX_FILESET_PATHS {
        return Ok(false);
    }
    let selected = filesets(paths)?;
    for (index, side) in sides.into_iter().enumerate() {
        let mut args = [
            "--ignore-working-copy",
            "file",
            "list",
            "-r",
            side,
            "-T",
            "json(path) ++ \"\\t\" ++ file_type ++ \"\\n\"",
        ]
        .map(str::to_owned)
        .to_vec();
        args.extend(selected.iter().cloned());
        let listed = target.jj(false, &args)?;
        for path in paths {
            let kind = listed.lines().find_map(|line| {
                let (name, kind) = line.split_once('\t')?;
                (serde_json::from_str::<String>(name).ok()? == *path).then_some(kind)
            });
            match kind {
                Some("file" | "conflict") => {}
                None if index == 0 => {}
                _ => return Ok(false),
            }
        }
    }
    let mut args = ["--ignore-working-copy", "file", "show", "-r", merged]
        .map(str::to_owned)
        .to_vec();
    args.extend(selected);
    // An output past the step's limit is not a resolvable text conflict.
    Ok(super::jj(&target.root, false, &args).is_ok_and(|bytes| !bytes.contains(&0)))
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
