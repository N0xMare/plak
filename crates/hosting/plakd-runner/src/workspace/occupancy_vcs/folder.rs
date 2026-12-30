//! What a project's folder holds, read without fetching or changing a file:
//! its remotes, branch, uncommitted files and distance from the remote as
//! last fetched (spec 01 §8.4).

use std::os::unix::ffi::OsStrExt as _;
use std::path::Path;
use std::time::UNIX_EPOCH;

use plakd_wire_types::projects::{CloneRemote, MAX_REMOTES, RemoteDistance, Repository};

use super::git::{GIT_QUERY_TIMEOUT, capture_output, git_command, reject_observed_git_filters};
use super::{contained, jj};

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
/// The catalog admitted both, here and in [`observe_jj`].
pub fn observe_git(root: &Path, common: &Path) -> Observed {
    let upstream = query(root, &["rev-parse", "--symbolic-full-name", "@{upstream}"])
        .filter(|name| name.starts_with("refs/remotes/"));
    let remote = upstream.or_else(|| default_branch(common));
    Observed {
        branch: query(root, &["symbolic-ref", "--quiet", "--short", "HEAD"]),
        uncommitted: uncommitted(root),
        remote: remote.and_then(|remote| {
            let own = query(root, &["rev-parse", "--absolute-git-dir"])?;
            distance(root, &[common, Path::new(&own)], &remote, &["HEAD".into()])
        }),
    }
}

/// How many files have uncommitted changes, unless a repository lies inside
/// this one.
fn uncommitted(root: &Path) -> Option<u64> {
    if holds_repository(root)? || index_leads_out(root)? {
        return None;
    }
    reject_observed_git_filters(root).ok()?;
    let args = [
        "status",
        "--porcelain",
        "--no-renames",
        "-z",
        "-uall",
        "--ignore-submodules=all",
    ];
    let status = read(root, &args, None)?;
    let files = status.split(|byte| *byte == 0);
    u64::try_from(files.filter(|entry| !entry.is_empty()).count()).ok()
}

/// Whether the index has a name that is not one of a file below `root`. git
/// adds none, but looks at the file whatever the name.
fn index_leads_out(root: &Path) -> Option<bool> {
    let names = read(root, &["ls-files", "-z"], None)?;
    let out = |name: &[u8]| {
        name.starts_with(b"/") || name.split(|byte| *byte == b'/').any(|part| part == b"..")
    };
    Some(names.split(|byte| *byte == 0).any(out))
}

/// Whether there is a `.git` below `root` in a folder git is not told to
/// ignore. git follows it wherever it leads, also when only listing files.
fn holds_repository(root: &Path) -> Option<bool> {
    let mut found = Vec::new();
    let mut inner = 0;
    let own = root.join(".git");
    contained::walk(root, |path, kind| {
        if !kind.is_dir() || path == own {
            return Ok(false);
        }
        if path.join(".git").symlink_metadata().is_err() {
            return Ok(true);
        }
        // `./` keeps git from reading a name as an option or a pattern.
        found.extend(b"./");
        found.extend(
            path.strip_prefix(root)
                .unwrap_or(path)
                .as_os_str()
                .as_bytes(),
        );
        found.push(0);
        inner += 1;
        Ok(false)
    })
    .ok()?;
    if inner == 0 {
        return Some(false);
    }
    // It reads patterns and the index, and enters none of the folders.
    let ignored = read(root, &["check-ignore", "-z", "--stdin"], Some(&found))?;
    Some(ignored.split_inclusive(|byte| *byte == 0).count() < inner)
}

/// A JJ workspace has no branch checked out, so the nearest bookmark at or
/// below its working copy stands for one. The working-copy commit holds what
/// is uncommitted, so the distance counts from its parents.
pub fn observe_jj(root: &Path, common: &Path) -> Observed {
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
    let text = String::from_utf8(read(cwd, args, None)?).ok()?;
    let text = text.trim_end();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The output of a git read that succeeded. git fetches nothing for it, not
/// even what a partial clone lacks.
fn read(cwd: &Path, args: &[&str], stdin: Option<&[u8]>) -> Option<Vec<u8>> {
    let mut command = git_command(cwd);
    command
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let output = capture_output(command, GIT_QUERY_TIMEOUT, stdin, usize::MAX).ok()?;
    output.status.success().then_some(output.stdout)
}
