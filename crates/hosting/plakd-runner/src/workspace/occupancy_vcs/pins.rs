//! Atomic Git provenance publication and removal.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::{VcsError, namespace};

pub(super) fn landing(
    request: &super::AdoptRequest<'_>,
    before: &str,
    after: &str,
) -> Vec<(String, String)> {
    let id = request.candidate_id;
    let mut refs = vec![
        (
            reference(request.namespace, "adopted", &format!("{id}-before")),
            before.to_owned(),
        ),
        (
            reference(request.namespace, "adopted", &format!("{id}-after")),
            after.to_owned(),
        ),
    ];
    if let Some(agent) = request.source_agent_id {
        refs.push((
            reference(request.namespace, "bases", agent),
            request.candidate.commit.clone(),
        ));
    }
    refs
}

pub(super) fn reference(namespace: &str, family: &str, id: &str) -> String {
    format!(
        "refs/plak/{}/{family}/{id}",
        namespace.get(..16).unwrap_or(namespace)
    )
}

pub(super) fn common(path: &Path) -> Result<PathBuf, VcsError> {
    common_within(path, super::git::GIT_QUERY_TIMEOUT)
}

pub(super) fn common_within(
    path: &Path,
    timeout: std::time::Duration,
) -> Result<PathBuf, VcsError> {
    let output = super::git::git_query_within(
        path,
        &["rev-parse", "--git-common-dir"],
        timeout.min(super::git::GIT_QUERY_TIMEOUT),
    )
    .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if !output.status.success() {
        return Err(VcsError::seal_failed("cannot locate provenance repository"));
    }
    Ok(path.join(String::from_utf8_lossy(&output.stdout).trim()))
}

pub(super) fn update(
    path: &Path,
    namespace: &str,
    refs: &[(String, Option<&str>)],
    create_only: bool,
) -> Result<(), VcsError> {
    let _guard = namespace::reserve(&common(path)?, namespace)?;
    update_reserved(path, refs, create_only)
}

/// Caller holds the namespace reservation through publication.
pub(super) fn update_reserved(
    path: &Path,
    refs: &[(String, Option<&str>)],
    create_only: bool,
) -> Result<(), VcsError> {
    update_reserved_in(path, &[], refs, create_only)
}

/// [`update_reserved`] bounded by an explicit remaining timeout budget.
pub(super) fn update_reserved_within(
    path: &Path,
    refs: &[(String, Option<&str>)],
    create_only: bool,
    timeout: std::time::Duration,
) -> Result<(), VcsError> {
    update_reserved_in_within(path, &[], refs, create_only, timeout)
}

/// Refuses a provenance ref name Git could read as revision syntax.
pub(super) fn check_name(name: &str) -> Result<(), VcsError> {
    if name.starts_with("refs/plak/")
        && name.bytes().all(|byte| byte.is_ascii_graphic())
        && !name.contains("..")
        && !name.contains("@{")
        && !name.contains(['^', '~', ':', '?', '*', '[', '\\'])
    {
        Ok(())
    } else {
        Err(VcsError::seal_failed("invalid provenance reference"))
    }
}

/// [`update_reserved`] with leading global `git` arguments, such as the
/// `--git-dir` of a JJ repository's Git store.
pub(super) fn update_reserved_in(
    path: &Path,
    global: &[&str],
    refs: &[(String, Option<&str>)],
    create_only: bool,
) -> Result<(), VcsError> {
    update_reserved_in_within(path, global, refs, create_only, super::GIT_WRITE_TIMEOUT)
}

/// [`update_reserved_in`] bounded by an explicit remaining timeout budget.
pub(super) fn update_reserved_in_within(
    path: &Path,
    global: &[&str],
    refs: &[(String, Option<&str>)],
    create_only: bool,
    timeout: std::time::Duration,
) -> Result<(), VcsError> {
    let mut transaction = String::from("start\n");
    for (name, commit) in refs {
        if name.bytes().any(|byte| byte.is_ascii_whitespace())
            || commit.is_some_and(|value| value.bytes().any(|byte| byte.is_ascii_whitespace()))
        {
            return Err(VcsError::seal_failed("invalid provenance reference"));
        }
        match commit {
            Some(commit) => {
                let verb = if create_only { "create" } else { "update" };
                let _ = writeln!(transaction, "{verb} {name} {commit}");
            }
            None => {
                let _ = writeln!(transaction, "delete {name}");
            }
        }
    }
    transaction.push_str("prepare\ncommit\n");
    let mut args = global.to_vec();
    args.extend(["update-ref", "--stdin"]);
    let output = super::git::git_run_stdin_within(path, &args, transaction.as_bytes(), timeout)
        .map_err(|error| VcsError::seal_failed(error.to_string()))?;
    if !output.status.success() {
        let names = refs
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        return Err(VcsError::seal_failed(format!(
            "provenance transaction refused for {names}; existing refs retained"
        )));
    }
    Ok(())
}
