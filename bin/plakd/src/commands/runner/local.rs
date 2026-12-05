//! The host's journaled connection to its home-local process daemon.

mod obsolete;
mod start;
pub(crate) use obsolete::{older, refuse_obsolete_jobs};
pub(crate) use start::detached_helper;

use std::sync::Arc;
use std::time::Duration;

use crate::hosted::error::{CliFailure, CliResult};
use plakous::runner::{ConnectError, FileCallJournal, RunnerClient};

use super::home::LocalRunnerHome;
use crate::home::paths::PlakPaths;

/// Dials before starting, and retries both daemon-exit races under one bound.
pub(crate) async fn dial(paths: &PlakPaths) -> CliResult<RunnerClient> {
    let home = LocalRunnerHome::of(paths);
    plakous::runner::daemon::check_socket_path(&home.socket_path())
        .map_err(|error| CliFailure::new(error.to_string()))?;
    home.prepare_build(paths)?;
    let journal = Arc::new(
        FileCallJournal::open(
            home.root()
                .join("calls")
                .join(crate::home::state::state_key()),
        )
        .map_err(|error| CliFailure::new(format!("the local runner journal failed: {error}")))?,
    );
    let bind = super::bind(super::host_id(paths)?, false);
    let attempt = async {
        let mut starter = start::Starter::new();
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(home.socket_path()).await {
                match RunnerClient::connect_home_local(
                    stream,
                    bind.clone(),
                    crate::test_hooks::runner_windows(),
                    Some(journal.clone()),
                )
                .await
                {
                    Ok((client, _)) => return Ok(client),
                    // An idle daemon can exit with a connection queued.
                    Err(ConnectError::Closed) => {}
                    Err(error) => return Err(CliFailure::new(error.to_string())),
                }
            } else {
                check_start(&home)?;
                // Socket removal precedes lock release. A busy lock is
                // not permission to spawn another daemon.
                let _ = starter.start(paths, &home).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::time::timeout(super::START_WAIT, attempt)
        .await
        .map_err(|_| CliFailure::new("the home-local runner did not answer within 10 s"))?
}

/// Reconnects the existing client so every session retains the same transport.
pub(crate) async fn reconnect(paths: &PlakPaths, client: &RunnerClient) -> CliResult<()> {
    let home = LocalRunnerHome::of(paths);
    let attempt = async {
        let mut starter = start::Starter::new();
        loop {
            if let Ok(stream) = tokio::net::UnixStream::connect(home.socket_path()).await {
                match client.reconnect(stream).await {
                    Ok(_) => {
                        return Ok(());
                    }
                    Err(ConnectError::Closed) => {}
                    Err(error) => return Err(CliFailure::new(error.to_string())),
                }
            } else {
                check_start(&home)?;
                let _ = starter.start(paths, &home).await;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    let window = crate::test_hooks::runner_reconnect_window(super::START_WAIT);
    tokio::time::timeout(window, attempt).await.map_err(|_| {
        CliFailure::new(format!(
            "the home-local runner did not reconnect within {} s",
            window.as_secs()
        ))
    })?
}

fn check_start(home: &LocalRunnerHome) -> CliResult<()> {
    match plakous::runner::FileOwnerFloors::open(home.floors_path()) {
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::InvalidData
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
                    | std::io::ErrorKind::IsADirectory
                    | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Err(CliFailure::new(format!(
                "the home-local runner refused {}: {error}",
                home.floors_path().display()
            )))
        }
        _ => Ok(()),
    }
}
