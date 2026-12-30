use std::path::{Path, PathBuf};
use std::process::Stdio;

use plakous_model::CancellationToken;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::Instant;

use super::super::owned_child::{OwnedChild, Spawned};
use super::ChangesRefusal;

pub(super) struct Output {
    pub success: bool,
    pub code: Option<i32>,
    pub bytes: Vec<u8>,
}

/// Runs bounded Git commands that the request deadline and cancellation stop.
#[derive(Clone)]
pub(super) struct Executor {
    pub deadline: Instant,
    pub cancellation: CancellationToken,
    /// Only the absolute entries of the caller's `PATH`, so a relative entry
    /// can never resolve `git` inside the repository.
    path: std::ffi::OsString,
    program: PathBuf,
}

impl Executor {
    pub fn new(deadline: Instant, cancellation: CancellationToken, path: &std::ffi::OsStr) -> Self {
        Self {
            deadline,
            cancellation,
            path: std::env::join_paths(
                std::env::split_paths(path).filter(|entry| entry.is_absolute()),
            )
            .unwrap_or_default(),
            program: PathBuf::from("git"),
        }
    }

    #[cfg(test)]
    pub fn test_program(mut self, program: PathBuf) -> Self {
        self.program = program;
        self
    }

    pub fn check(&self) -> Result<(), ChangesRefusal> {
        if self.cancellation.is_cancelled() {
            Err(ChangesRefusal::Cancelled)
        } else if Instant::now() >= self.deadline {
            Err(ChangesRefusal::Deadline)
        } else {
            Ok(())
        }
    }

    pub async fn run(
        &self,
        cwd: &Path,
        repository: Option<&super::ChangesRepository>,
        args: &[&str],
        cap: usize,
    ) -> Result<Output, ChangesRefusal> {
        let mut command = command(&self.program, cwd, &self.path);
        if let Some(repo) = repository {
            command.env("GIT_DIR", &repo.git_dir);
            command.env("GIT_WORK_TREE", &repo.toplevel);
        }
        command.args(args);
        self.output(command, cap).await
    }

    pub(super) async fn output(
        &self,
        mut command: Command,
        cap: usize,
    ) -> Result<Output, ChangesRefusal> {
        self.check()?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let Spawned {
            mut child,
            stdout,
            stderr,
            ..
        } = OwnedChild::spawn(&mut command).map_err(|_| ChangesRefusal::VcsUnavailable)?;
        let stdout = stdout.ok_or(ChangesRefusal::Io)?;
        let stderr = stderr.ok_or(ChangesRefusal::Io)?;
        // The child guard kills the group on all incomplete exits and
        // keeps wait ownership without extending the request budget.
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Err(ChangesRefusal::Cancelled),
            () = tokio::time::sleep_until(self.deadline) => Err(ChangesRefusal::Deadline),
            output = async {
                // Keep the unreaped leader's PID reserved until all pipe holders
                // finish. Cancellation can still kill that exact process group.
                let (bytes, _) = tokio::try_join!(
                    Box::pin(drain(stdout, cap)),
                    Box::pin(drain(stderr, 8 * 1024)),
                )?;
                let status = child.wait().await.map_err(|_| ChangesRefusal::Io)?;
                Ok(Output {
                    success: status.success(),
                    code: status.code(),
                    bytes,
                })
            } => output,
        }
    }
}

async fn drain(mut pipe: impl AsyncRead + Unpin, cap: usize) -> Result<Vec<u8>, ChangesRefusal> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 8192];
    loop {
        let read = pipe
            .read(&mut chunk)
            .await
            .map_err(|_| ChangesRefusal::Io)?;
        if read == 0 {
            return Ok(bytes);
        }
        if read > cap.saturating_sub(bytes.len()) {
            return Err(ChangesRefusal::OutputLimit);
        }
        bytes.extend_from_slice(&chunk[..read]);
    }
}

/// A read-only Git command with a curated environment: inherited `GIT_*`
/// variables, user and system configuration, prompts, pagers, fsmonitor and
/// optional index locks are all off.
fn command(program: &Path, cwd: &Path, path: &std::ffi::OsStr) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", path)
        .current_dir(cwd)
        .env("LC_ALL", "C")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CEILING_DIRECTORIES", cwd.parent().unwrap_or(cwd))
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_ASKPASS", "")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("--no-pager")
        .arg("--no-optional-locks");
    for setting in [
        "core.fsmonitor=false",
        "core.hooksPath=/dev/null",
        "core.pager=cat",
        "core.quotePath=false",
        "core.sshCommand=false",
        "core.excludesFile=",
        "core.attributesFile=",
        "credential.helper=",
        "diff.external=",
        "diff.orderFile=/dev/null",
        "diff.renames=false",
        "diff.autoRefreshIndex=false",
        "gc.auto=0",
        "protocol.ext.allow=never",
        "submodule.recurse=false",
        "status.relativePaths=false",
    ] {
        command.args(["-c", setting]);
    }
    command
}
