//! Cloning a project's repository (spec 01 §8.4). The one git step that
//! uses the machine's own credentials: it runs before any session has files
//! there, over an address [`Repository`] admitted, and nothing of the login
//! leaves the machine.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Condvar, Mutex, PoisonError};
use std::time::Duration;

use plakd_wire_types::projects::Repository;

use super::git::{capture_output, git_query, strip_git_environment};
use super::{VcsError, contained, folder, mint_error};

/// How long one clone may take.
const CLONE_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// The most git may print; a clone is quiet, so this is its error text.
const OUTPUT_LIMIT: usize = 1024 * 1024;
/// The file in a clone's git directory that says Plak made it, so a repeated
/// clone finds it done.
const MARKER: &str = "plak-clone";

/// Clones `repository` to `path`. The clone is made beside `path` and moved
/// there whole, so `path` never holds part of one. A clone Plak already
/// made there of the same repository is success.
pub fn clone_repository(repository: &Repository, path: &Path) -> Result<(), VcsError> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(mint_error("the clone has no folder to go to"));
    };
    if name != repository.directory() {
        return Err(mint_error(
            "a clone goes to a folder named as its repository",
        ));
    }
    let failed = |error: &dyn std::fmt::Display| {
        VcsError::mint_failed(format!(
            "{} could not be cloned: {error}",
            repository.as_str()
        ))
    };
    // Held until the end, so two sessions that start at once clone once.
    let _turn = Turn::take(path);
    if cloned_before(repository, path) {
        return Ok(());
    }
    if occupied(path) {
        return Err(failed(&format!("{} is already there", path.display())));
    }
    // A new folder under a name nobody had, removed on every way out. One left
    // by a runner that was killed stays: nothing proves whose it is.
    let staging = tempfile::Builder::new()
        .prefix(".plak-clone-")
        .tempdir_in(parent)
        .map_err(|error| failed(&error))?;
    let inner = staging.path().join(name);
    let output = capture_output(
        command(repository, &inner),
        CLONE_TIMEOUT,
        None,
        OUTPUT_LIMIT,
    )
    .map_err(|error| failed(&error))?;
    if !output.status.success() {
        return Err(failed(&why(&String::from_utf8_lossy(&output.stderr))));
    }
    std::fs::write(inner.join(".git").join(MARKER), "").map_err(|error| failed(&error))?;
    // A rename onto anything but an empty directory fails.
    std::fs::rename(&inner, path).map_err(|error| failed(&error))
}

/// What kind of failure `stderr` tells of. git's own words never leave the
/// machine: they repeat its configuration, which may hold a password.
fn why(stderr: &str) -> &'static str {
    const KINDS: &[(&[&str], &str)] = &[
        (
            &["Host key verification failed"],
            "this machine does not know the SSH key of its host",
        ),
        (
            &[
                "epository not found",
                "' not found",
                "does not exist",
                "does not appear to be a git repository",
            ],
            "there is no such repository, or this machine's login cannot see it",
        ),
        (
            &[
                "Authentication failed",
                "Permission denied",
                "could not read Username",
                "could not read Password",
                "returned error: 401",
                "returned error: 403",
            ],
            "this machine has no login that may read it",
        ),
        (
            &["No space left on device", "Disk quota exceeded"],
            "the disk is full",
        ),
        (
            &["dubious ownership"],
            "git does not trust it, because it belongs to another user",
        ),
        (
            &["not allowed"],
            "git on this machine reaches it in a way Plak does not allow",
        ),
        (
            &[
                "Could not resolve host",
                "unable to access",
                "Failed to connect",
                "Connection refused",
                "Connection timed out",
                "Connection reset",
                "Network is unreachable",
            ],
            "its host could not be reached",
        ),
    ];
    KINDS
        .iter()
        .find(|(texts, _)| texts.iter().any(|text| stderr.contains(text)))
        .map_or(
            "git failed; run `git clone` there to see why",
            |(_, why)| why,
        )
}

/// Whether something a clone may not replace is at `path`: anything but an
/// empty directory.
pub fn occupied(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|kind| {
        !kind.is_dir()
            || std::fs::read_dir(path).map_or(true, |mut entries| entries.next().is_some())
    })
}

/// Whether `path` is a clone Plak made there and still one of `repository`,
/// with its files checked out. No link is followed.
pub fn cloned_before(repository: &Repository, path: &Path) -> bool {
    let own = |path: &Path| path.symlink_metadata().is_ok_and(|kind| kind.is_dir());
    let Some(path) = own(path).then(|| path.canonicalize().ok()).flatten() else {
        return false;
    };
    let git = path.join(".git");
    own(&git)
        && contained::git_directory(&git, &git).is_ok()
        && git.join(MARKER).is_file()
        && contained::is_git_directory(&git)
        && contained::checkout(&path, &git).is_ok()
        && folder::remotes(&git.join("config"))
            .iter()
            .any(|remote| remote.repository.key() == repository.key())
}

/// The paths this runner clones to now.
static CLONING: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
static CLONED: Condvar = Condvar::new();

/// The right to clone to a path, which one clone at a time has.
struct Turn(PathBuf);

impl Turn {
    fn take(path: &Path) -> Self {
        let held = CLONING.lock().unwrap_or_else(PoisonError::into_inner);
        CLONED
            .wait_while(held, |held| held.contains(path))
            .unwrap_or_else(PoisonError::into_inner)
            .insert(path.to_owned());
        Self(path.to_owned())
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        CLONING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
        CLONED.notify_all();
    }
}

/// `git clone` with the machine's own configuration and credential helpers,
/// but no prompt, no hook and no transport the address does not need. HTTPS
/// and SSH go together: a machine's configuration may turn one into the
/// other. git starts in `/`: a root may be a checkout itself, and git reads
/// the one it starts in.
fn command(repository: &Repository, into: &Path) -> Command {
    let mut command = Command::new("git");
    strip_git_environment(&mut command);
    command.current_dir("/");
    let allowed: &[_] = if repository.local_path().is_some() {
        &["protocol.file.allow=always"]
    } else {
        &["protocol.https.allow=always", "protocol.ssh.allow=always"]
    };
    for setting in [
        "core.hooksPath=/dev/null",
        "core.fsmonitor=false",
        "clone.defaultRemoteName=origin",
        "protocol.allow=never",
        // A connection that has stopped fails after a minute.
        "http.lowSpeedLimit=1000",
        "http.lowSpeedTime=60",
        // Asked after the machine's own helpers. git ignores one that fails.
        "credential.https://github.com.helper=!command -v gh >/dev/null && gh auth git-credential",
    ]
    .iter()
    .chain(allowed)
    {
        command.args(["-c", setting]);
    }
    command
        // The words `why` looks for.
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        // A source on this machine that lacks objects fetches none.
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ASKPASS", "")
        .env("GIT_SSH_COMMAND", ssh_command())
        .env("GH_PROMPT_DISABLED", "1")
        .args(["clone", "--quiet", "--no-recurse-submodules", "--"])
        .arg(repository.as_str())
        .arg(into);
    command
}

/// The ssh the machine's git configuration names, unable to ask anything.
fn ssh_command() -> String {
    let configured = git_query(
        Path::new("/"),
        &[
            "config",
            "--global",
            "--includes",
            "--get",
            "core.sshCommand",
        ],
    )
    .ok()
    .filter(|output| output.status.success())
    .and_then(|output| String::from_utf8(output.stdout).ok())
    .map(|command| command.trim().to_owned())
    .filter(|command| !command.is_empty());
    format!(
        "{} -o BatchMode=yes",
        configured.as_deref().unwrap_or("ssh")
    )
}

#[cfg(test)]
mod tests;
