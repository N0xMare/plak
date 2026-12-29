//! Cloning a project's repository (spec 01 §8.4). The one git step that
//! uses the machine's own credentials: it runs before any session has files
//! there, over an address [`Repository`] admitted, and nothing of the login
//! leaves the machine.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use plakd_wire_types::projects::Repository;
use rustix::fs::{FlockOperation, Mode, OFlags};

use super::git::{capture_output, git_query, stderr_excerpt, strip_git_environment};
use super::{VcsError, mint_error};

/// How long one clone may take.
const CLONE_TIMEOUT: Duration = Duration::from_secs(45 * 60);
/// The most git may print; a clone is quiet, so this is its error text.
const OUTPUT_LIMIT: usize = 1024 * 1024;
/// The file in a clone's git directory that names the repository Plak cloned
/// there, so a repeated clone finds it done.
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
    let staging = parent.join(format!(".plak-clone-{}", repository.directory()));
    let failed = |error: &dyn std::fmt::Display| {
        VcsError::mint_failed(format!(
            "{} could not be cloned: {error}",
            repository.as_str()
        ))
    };
    // Held until the end, so two sessions that start at once clone once.
    let _lock = lock(&staging).map_err(|error| failed(&error))?;
    let cleaned = Cleanup(&staging);
    if cloned_before(repository, path) {
        return Ok(());
    }
    if occupied(path) {
        return Err(failed(&format!("{} is already there", path.display())));
    }
    let inner = staging.join(name);
    // Left by a runner that stopped partway.
    if inner.symlink_metadata().is_ok() {
        std::fs::remove_dir_all(&inner).map_err(|error| failed(&error))?;
    }
    let output = capture_output(
        command(repository, parent, &inner),
        CLONE_TIMEOUT,
        None,
        OUTPUT_LIMIT,
    )
    .map_err(|error| failed(&error))?;
    if !output.status.success() {
        return Err(failed(&stderr_excerpt(
            without_user_information(&String::from_utf8_lossy(&output.stderr)).as_bytes(),
        )));
    }
    std::fs::write(inner.join(".git").join(MARKER), repository.as_str())
        .map_err(|error| failed(&error))?;
    // A rename onto anything but an empty directory fails.
    std::fs::rename(&inner, path).map_err(|error| failed(&error))?;
    drop(cleaned);
    Ok(())
}

/// Whether something a clone may not replace is at `path`: anything but an
/// empty directory.
pub fn occupied(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|kind| {
        !kind.is_dir()
            || std::fs::read_dir(path).map_or(true, |mut entries| entries.next().is_some())
    })
}

/// Whether `path` is the clone of `repository` Plak made there.
pub fn cloned_before(repository: &Repository, path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|kind| kind.is_dir())
        && std::fs::read_to_string(path.join(".git").join(MARKER))
            .is_ok_and(|address| address == repository.as_str())
}

/// Removes the staging directory on every way out.
struct Cleanup<'a>(&'a Path);

impl Drop for Cleanup<'_> {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(self.0) {
            tracing::warn!(%error, path = %self.0.display(), "a clone's staging directory remains");
        }
    }
}

/// Creates and locks the staging directory, waiting for a clone that holds
/// it. That one removes the directory when it ends, so the lock counts only
/// while the path still names what was locked.
fn lock(staging: &Path) -> std::io::Result<std::fs::File> {
    loop {
        match std::fs::create_dir(staging) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
        let opened = rustix::fs::open(
            staging,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        );
        let directory = match opened {
            Err(rustix::io::Errno::NOENT) => continue,
            opened => std::fs::File::from(opened?),
        };
        rustix::fs::flock(&directory, FlockOperation::LockExclusive)?;
        let held = rustix::fs::fstat(&directory)?;
        if rustix::fs::lstat(staging)
            .is_ok_and(|now| (now.st_dev, now.st_ino) == (held.st_dev, held.st_ino))
        {
            return Ok(directory);
        }
    }
}

/// `git clone` with the machine's own configuration and credential helpers,
/// but no prompt, no hook and no transport the address does not need. HTTPS
/// and SSH go together: a machine's configuration may turn one into the
/// other.
fn command(repository: &Repository, cwd: &Path, into: &PathBuf) -> Command {
    let mut command = Command::new("git");
    strip_git_environment(&mut command);
    command.current_dir(cwd);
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
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_SSH_COMMAND", ssh_command(cwd))
        .env("GH_PROMPT_DISABLED", "1")
        .args(["clone", "--quiet", "--no-recurse-submodules", "--"])
        .arg(repository.as_str())
        .arg(into);
    command
}

/// The ssh the machine's git configuration names, unable to ask anything.
fn ssh_command(cwd: &Path) -> String {
    let configured = git_query(
        cwd,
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

/// `text` with `user:token@` cut from every URL: the machine's configuration
/// may rewrite an address into one that holds a token.
fn without_user_information(text: &str) -> String {
    let mut parts = text.split("://");
    let mut plain = parts.next().unwrap_or_default().to_owned();
    for part in parts {
        let end = part
            .find(|character: char| {
                character == '/' || character == '\'' || character.is_whitespace()
            })
            .unwrap_or(part.len());
        let start = part[..end].rfind('@').map_or(0, |at| at + 1);
        plain.push_str("://");
        plain.push_str(&part[start..]);
    }
    plain
}

#[cfg(test)]
mod tests;
