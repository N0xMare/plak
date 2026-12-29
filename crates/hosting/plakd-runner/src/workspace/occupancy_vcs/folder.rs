//! What a project's folder holds, read without fetching or changing a file:
//! its remotes, branch, uncommitted files and distance from the remote as
//! last fetched (spec 01 §8.4).

use std::path::Path;
use std::time::UNIX_EPOCH;

use plakd_wire_types::projects::{CloneRemote, MAX_REMOTES, RemoteDistance, Repository};

use super::git::{git_query, reject_observed_git_filters, status_z};
use super::jj;

/// What the reads of one folder found. Each part is absent when its VCS
/// could not tell.
#[derive(Default)]
pub struct Observed {
    pub branch: Option<String>,
    pub uncommitted: Option<u64>,
    pub remote: Option<RemoteDistance>,
}

/// The remotes the git configuration file `config` names. It is read
/// without includes, so no other file is opened. A remote whose address Plak
/// would not pass to `git` is left out.
pub fn remotes(config: &Path) -> Vec<CloneRemote> {
    let Some(config) = config.to_str() else {
        return Vec::new();
    };
    let Some(listed) = query(
        Path::new("/"),
        &[
            "config",
            "--file",
            config,
            "--null",
            "--get-regexp",
            r"^remote\..*\.url$",
        ],
    ) else {
        return Vec::new();
    };
    let mut remotes: Vec<CloneRemote> = Vec::new();
    for entry in listed.split('\0') {
        let Some((key, address)) = entry.split_once('\n') else {
            continue;
        };
        let Some(name) = key
            .strip_prefix("remote.")
            .and_then(|key| key.strip_suffix(".url"))
        else {
            continue;
        };
        // git fetches from a remote's first address.
        if remotes.iter().any(|remote| remote.name == name) {
            continue;
        }
        if let Ok(repository) = Repository::parse(&plain_address(address)) {
            remotes.push(CloneRemote {
                name: name.to_owned(),
                repository,
            });
        }
    }
    remotes.sort_by(|left, right| left.name.cmp(&right.name));
    remotes.truncate(MAX_REMOTES);
    remotes
}

/// A configured address without the user information that may hold a token,
/// and a plain path as the `file://` address it is.
fn plain_address(address: &str) -> String {
    if address.starts_with('/') {
        return format!("file://{address}");
    }
    if let Some(rest) = address.strip_prefix("https://")
        && let Some((authority, path)) = rest.split_once('/')
        && let Some((_, host)) = authority.rsplit_once('@')
    {
        return format!("https://{host}/{path}");
    }
    address.to_owned()
}

/// The state of the checkout at `root`, whose git directory is `common`.
pub fn observe(root: &Path, common: &Path) -> Observed {
    if root.join(".jj").is_dir() {
        observe_jj(root, common)
    } else {
        observe_git(root, common)
    }
}

fn observe_git(root: &Path, common: &Path) -> Observed {
    // git may resolve a pointer to its directory in another way than Plak.
    let own = ["rev-parse", "--path-format=absolute", "--git-common-dir"];
    if query(root, &own).as_deref().map(Path::new) != Some(common) {
        return Observed::default();
    }
    let uncommitted = reject_observed_git_filters(root)
        .ok()
        .and_then(|()| status_z(root))
        .and_then(|status| {
            let files = status
                .split(|byte| *byte == 0)
                .filter(|part| !part.is_empty());
            u64::try_from(files.count()).ok()
        });
    let upstream = query(root, &["rev-parse", "--symbolic-full-name", "@{upstream}"])
        .filter(|name| name.starts_with("refs/remotes/"));
    let remote = upstream.or_else(|| default_branch(common));
    Observed {
        branch: query(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]),
        uncommitted,
        remote: remote.and_then(|remote| {
            let own = query(root, &["rev-parse", "--absolute-git-dir"])?;
            distance(root, &[common, Path::new(&own)], &remote, &["HEAD".into()])
        }),
    }
}

/// A JJ workspace has no branch checked out, so the nearest bookmark at or
/// below its working copy stands for one. The working-copy commit holds what
/// is uncommitted, so the distance counts from its parents.
fn observe_jj(root: &Path, common: &Path) -> Observed {
    let Ok(facts) = jj::folder(root) else {
        return Observed::default();
    };
    let default = default_branch(common);
    let short = default
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/remotes/origin/"));
    let branch = facts
        .bookmarks
        .iter()
        .find(|name| Some(name.as_str()) == short)
        .or_else(|| facts.bookmarks.first())
        .cloned();
    let remote = branch
        .as_ref()
        .map(|branch| format!("refs/remotes/origin/{branch}"))
        .filter(|name| resolves(common, name))
        .or(default);
    Observed {
        branch,
        uncommitted: facts.uncommitted,
        remote: remote.and_then(|remote| distance(common, &[common], &remote, &facts.parents)),
    }
}

/// The remote branch `origin` had checked out when it was cloned. JJ records
/// none, so `main` and `master` stand in, as in its own `trunk()`.
fn default_branch(common: &Path) -> Option<String> {
    query(
        common,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .into_iter()
    .chain(["main", "master"].map(|name| format!("refs/remotes/origin/{name}")))
    .find(|name| resolves(common, name))
}

fn resolves(cwd: &Path, name: &str) -> bool {
    query(
        cwd,
        &["rev-parse", "--verify", "--quiet", "--end-of-options", name],
    )
    .is_some()
}

/// Counts what `heads` and the fetched `remote` have over each other. `git
/// fetch` rewrites `FETCH_HEAD` in the directory it ran for, one of `dirs`.
fn distance(cwd: &Path, dirs: &[&Path], remote: &str, heads: &[String]) -> Option<RemoteDistance> {
    let count = |of: &[String], over: &[String]| {
        let mut args = vec!["rev-list", "--count"];
        args.extend(of.iter().map(String::as_str));
        args.push("--not");
        args.extend(over.iter().map(String::as_str));
        query(cwd, &args)?.parse::<u64>().ok()
    };
    let fetched = [remote.to_owned()];
    let fetched_at = dirs
        .iter()
        .filter_map(|dir| dir.join("FETCH_HEAD").metadata().ok()?.modified().ok())
        .max()
        .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
        .and_then(|at| u64::try_from(at.as_millis()).ok());
    Some(RemoteDistance {
        branch: remote.strip_prefix("refs/remotes/")?.to_owned(),
        behind: count(&fetched, heads)?,
        ahead: count(heads, &fetched)?,
        fetched_at,
    })
}

/// The trimmed output of a git read that succeeded and printed something.
fn query(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = git_query(cwd, args).ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    let text = text.trim_end();
    (output.status.success() && !text.is_empty()).then(|| text.to_owned())
}
