//! Real-`git`/`jj` repository fixtures for the runner workspace and hosted
//! tree tests: every helper here shells to `git` or `jj`. Only tests that are
//! explicitly VCS-backed (a candidate seal, an adopt landing, a mint hook in a
//! real copy) import this module; everything else runs on `FakeVcs` and a
//! plain temp dir. Fixtures panic on a broken repository rather than typing
//! an error.

#![allow(
    clippy::expect_used,
    clippy::map_unwrap_or,
    clippy::missing_panics_doc,
    clippy::unwrap_used,
    reason = "test fixtures"
)]

use std::path::Path;

pub use std::process::Command;
use tempfile::tempdir;

fn jj_command() -> Command {
    let executable = std::env::var_os("PLAK_TEST_JJ").unwrap_or_else(|| "jj".into());
    Command::new(executable)
}

/// A seeded git repository on `main` with one commit and a local identity.
pub fn git_repo() -> tempfile::TempDir {
    let root = tempdir().unwrap();
    assert!(
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.email", "plak@example.test"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "user.name", "plak"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["config", "commit.gpgsign", "false"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    std::fs::write(root.path().join("SEED.txt"), "seed\n").unwrap();
    assert!(
        Command::new("git")
            .args(["add", "SEED.txt"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    assert!(
        Command::new("git")
            .args(["commit", "-m", "seed"])
            .current_dir(root.path())
            .status()
            .unwrap()
            .success()
    );
    root
}

/// Whether a usable `jj` is on this machine; VCS-backed jj tests skip without one.
pub fn jj_available() -> bool {
    jj_command()
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Runs a jj command in `path` the way a human at the parent checkout
/// would: enough to stale every other workspace in the repo.
/// Runs `jj` in `path` and asserts it succeeded.
pub fn jj_in(path: &Path, args: &[&str]) {
    assert!(
        jj_command()
            .args(["--no-pager"])
            .args([
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local"
            ])
            .args(args)
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(path)
            .status()
            .unwrap()
            .success()
    );
}

/// A seeded colocated jj repository with one commit.
pub fn jj_repo() -> tempfile::TempDir {
    let root = tempdir().unwrap();
    assert!(
        jj_command()
            .args(["--no-pager", "git", "init"])
            .args([
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local"
            ])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(root.path())
            .status()
            .unwrap()
            .success(),
        "jj git init failed"
    );
    std::fs::write(root.path().join("SEED.txt"), "seed\n").unwrap();
    assert!(
        jj_command()
            .args(["--no-pager", "commit", "-m", "seed"])
            .args([
                "--config",
                "user.name=plak",
                "--config",
                "user.email=plak@local"
            ])
            .env("JJ_CONFIG", "/dev/null")
            .current_dir(root.path())
            .status()
            .unwrap()
            .success(),
        "jj seed commit failed"
    );
    root
}
