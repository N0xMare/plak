//! Read-only evidence from old native protocols before switching builds.

use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};

use plakous::runner::daemon;
use plakous::runner::protocol::LineStatus;
use plakous::runner::{ClientWindows, ConnectError, RunnerClient};

use crate::home::paths::PlakPaths;
use crate::{CliFailure, CliResult};

use super::super::{START_WAIT, bind, home::existing_host_id, version};

/// Startup diagnostics are best effort; they never transfer obsolete lines.
pub(crate) async fn older(paths: &PlakPaths) -> Vec<LineStatus> {
    let mut lines = Vec::new();
    let candidates = match sockets(paths, version().protocol) {
        Ok(candidates) => candidates,
        Err(error) => {
            tracing::warn!(target: "plak.runner", phase = "inspection", error = %error, "runner_recovery_failed");
            return lines;
        }
    };
    for (protocol, socket) in candidates {
        match inspect(paths, protocol, &socket, false).await {
            Ok(found) => lines.extend(found),
            Err(error) => {
                tracing::warn!(target: "plak.runner", phase = "inspection", protocol, error = %error, "runner_recovery_failed");
            }
        }
    }
    lines
}

/// Before installation or reopen qualification, prove that obsolete local
/// daemons have no foreground work, jobs, or unconsumed terminal receipts.
pub(crate) fn refuse_obsolete_jobs(paths: &PlakPaths) -> CliResult<()> {
    let protocol = version().protocol;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| preflight(&error))?;
    runtime.block_on(async {
        for (old_protocol, socket) in sockets(paths, protocol)? {
            let lines = inspect(paths, old_protocol, &socket, true).await?;
            for line in lines {
                let jobs = line
                    .jobs
                    .get("jobs")
                    .and_then(serde_json::Value::as_array)
                    .ok_or_else(|| preflight(&"obsolete runner did not report job inventory"))?;
                if line.foreground || !jobs.is_empty() {
                    return Err(unsettled());
                }
            }
        }
        let host = existing_host_id(paths).ok();
        if daemon::obsolete_retained_jobs(&paths.home().join("builds"), host.as_deref(), protocol)
            .await
            .map_err(|error| preflight(&error))?
        {
            return Err(unsettled());
        }
        Ok(())
    })
}

fn sockets(paths: &PlakPaths, current: u32) -> CliResult<Vec<(u32, PathBuf)>> {
    let directories = match std::fs::read_dir(paths.home().join("host/runner")) {
        Ok(directories) => directories,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(preflight(&error)),
    };
    let mut sockets = Vec::new();
    for directory in directories {
        let directory = directory.map_err(|error| preflight(&error))?;
        let name = directory.file_name();
        let Some(name) = name.to_str() else { continue };
        let (protocol, relative) = if let Some(protocol) = daemon::build_protocol(name) {
            (protocol, "run/r.sock")
        } else if let Some(protocol) = name
            .strip_prefix('v')
            .and_then(|version| version.parse().ok())
        {
            (protocol, "run/runner.sock")
        } else {
            continue;
        };
        if protocol >= current {
            continue;
        }
        if !directory
            .file_type()
            .map_err(|error| preflight(&error))?
            .is_dir()
        {
            return Err(preflight(&"obsolete runner directory is not physical"));
        }
        sockets.push((protocol, directory.path().join(relative)));
    }
    sockets.sort_unstable();
    Ok(sockets)
}

async fn inspect(
    paths: &PlakPaths,
    protocol: u32,
    socket: &Path,
    strict: bool,
) -> CliResult<Vec<LineStatus>> {
    let metadata = match std::fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(preflight(&error)),
    };
    let owner = rustix::process::geteuid().as_raw();
    if !metadata.file_type().is_socket() || metadata.uid() != owner || metadata.mode() & 0o077 != 0
    {
        return Err(preflight(
            &"obsolete runner socket must be owned and private",
        ));
    }
    let read = async {
        let stream = match tokio::net::UnixStream::connect(socket).await {
            Ok(stream) => stream,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) && std::fs::File::open(socket.with_extension("lock"))
                    .is_ok_and(|lock| lock.try_lock().is_ok()) =>
            {
                return Ok(Vec::new());
            }
            Err(error) => return Err(preflight(&error)),
        };
        if stream.peer_cred().map_err(|error| preflight(&error))?.uid() != owner {
            return Err(preflight(&"obsolete runner peer UID differs"));
        }
        let mut bind = bind(existing_host_id(paths)?, true);
        bind.version.protocol = protocol;
        let (client, _) =
            match RunnerClient::connect_home_local(stream, bind, ClientWindows::default(), None)
                .await
            {
                Ok(client) => client,
                Err(ConnectError::Closed) if !strict => return Ok(Vec::new()),
                Err(error) => return Err(preflight(&error)),
            };
        let result = client.lines().await;
        client.disconnect();
        result.map_err(|error| preflight(&format_args!("{error:?}")))
    };
    tokio::time::timeout(START_WAIT, read)
        .await
        .map_err(|error| preflight(&error))?
}

fn preflight(error: &impl std::fmt::Display) -> CliFailure {
    CliFailure::new(format!(
        "cannot verify obsolete runner settlement: {error}; inspect and settle with the source build"
    ))
}

fn unsettled() -> CliFailure {
    CliFailure::new(
        "obsolete runner protocol still has work or unconsumed terminals; settle with the source build before upgrading",
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "isolated obsolete socket fixture")]
mod tests;
