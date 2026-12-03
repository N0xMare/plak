//! The stopped-store verification face has no session or writer authority.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use plakd_wire_types::v14;
use plakous_host_protocol::wire::{
    ClientFrame, HandshakeRefusal, HostFrame, NodeAddress, Op, RunnerLabel, SessionActivity,
    SessionEnvironment, SessionResidency, Welcome, admit_hello, decode_line, encode_line,
};
use serde::Serialize;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::task::JoinSet;

use crate::home::paths::PlakPaths;
use crate::hosted::host_service::wire::{ClientInput, HELLO_DEADLINE, host_welcome};
use crate::store::{ProductStore, directory::DirectoryEntry};
use crate::surface_protocol::PlakExtension;
use crate::{CliFailure, CliResult, ProcessOutcome};

use super::socket::{Bound, Reader};

const CLIENTS: usize = 16;
const REQUEST_IDLE: Duration = Duration::from_secs(10);

pub(super) fn serve(paths: &PlakPaths, socket: &Path) -> CliResult<ProcessOutcome> {
    let (runtime, _reload, stop) = super::startup_runtime()?;
    paths.ensure_private_state_home().map_err(CliFailure::new)?;
    let socket = private_socket(paths, socket)?;
    let binary = crate::build_identity::known_binary_id().unwrap_or_else(|| "unknown".into());
    let _home = super::lock::HostLock::take_home_only(paths, &binary)?;
    let _writers = crate::writers::admission(paths, true)?;
    crate::home::state::refuse_unqualified_cut(paths).map_err(CliFailure::new)?;
    super::legacy_upgrade::refuse_unresolved(paths)?;
    for directory in [paths.state_root(), paths.state_dir()] {
        if !std::fs::symlink_metadata(&directory).is_ok_and(|metadata| metadata.is_dir()) {
            return Err(CliFailure::new(
                "verification requires an existing native state directory",
            ));
        }
    }
    ProductStore::directory_stopped(paths, None, None, true).map_err(CliFailure::new)?;

    let mut welcome = host_welcome::<PlakExtension>(binary, super::host_generation(), None);
    welcome.proto = v14::WIRE_VERSION;
    welcome.state_key = crate::home::state::state_key();
    runtime.block_on(async {
        let parent = socket.parent().ok_or_else(invalid_socket)?;
        let listener = Bound::bind_verification(&socket, parent)?;
        eprintln!(
            "plakd host: verification only on {}",
            listener.path().display()
        );
        let mut clients = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(50));
        while !stop.stopped() {
            tokio::select! {
                _ = tick.tick() => {}
                _ = clients.join_next(), if !clients.is_empty() => {}
                accepted = listener.accept_verified(), if clients.len() < CLIENTS => {
                    match accepted {
                        Ok(Some(stream)) => {
                            clients.spawn(connection(stream, paths.clone(), welcome.clone()));
                        }
                        Ok(None) => {}
                        Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
                    }
                }
            }
        }
        Ok::<_, CliFailure>(())
    })?;
    super::shutdown_runtime(runtime);
    Ok(ProcessOutcome::Success)
}

fn invalid_socket() -> CliFailure {
    CliFailure::new(
        "verification socket must be an unused absolute path in a private owned directory outside PLAK_HOME",
    )
}

fn private_socket(paths: &PlakPaths, path: &Path) -> CliResult<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid_socket());
    }
    let parent = path.parent().ok_or_else(invalid_socket)?;
    let metadata = std::fs::symlink_metadata(parent).map_err(|_| invalid_socket())?;
    if !metadata.is_dir()
        || metadata.uid() != rustix::process::geteuid().as_raw()
        || metadata.mode() & 0o077 != 0
    {
        return Err(invalid_socket());
    }
    let parent = parent.canonicalize().map_err(|_| invalid_socket())?;
    let home = paths.home().canonicalize().map_err(|_| invalid_socket())?;
    if parent.starts_with(home) {
        return Err(invalid_socket());
    }
    Ok(parent.join(path.file_name().ok_or_else(invalid_socket)?))
}

async fn connection(stream: UnixStream, paths: PlakPaths, welcome: Welcome<PlakExtension>) {
    let (read, mut write) = stream.into_split();
    let mut reader = Reader::new(read);
    let hello = match tokio::time::timeout(HELLO_DEADLINE, reader.next()).await {
        Ok(Some(Ok(line))) => {
            let line = zeroize::Zeroizing::new(line);
            match decode_line::<ClientFrame<PlakExtension>>(&line) {
                Ok(ClientFrame::Hello(hello)) => admit_hello(&hello, welcome),
                _ => Err(HandshakeRefusal::Malformed {
                    detail: "expected hello".into(),
                }),
            }
        }
        Ok(None) => return,
        _ => Err(HandshakeRefusal::Malformed {
            detail: "missing or invalid hello".into(),
        }),
    };
    match hello {
        Ok(welcome) => {
            if !send(&mut write, &HostFrame::Welcome(welcome)).await {
                return;
            }
        }
        Err(reason) => {
            let _ = send(&mut write, &HostFrame::<PlakExtension>::Refused(reason)).await;
            return;
        }
    }
    while let Ok(Some(Ok(line))) = tokio::time::timeout(REQUEST_IDLE, reader.next()).await {
        let line = zeroize::Zeroizing::new(line);
        let (id, outcome) = match super::protocol_14::decode(&line) {
            Ok(ClientInput::Frame(
                ClientFrame::Request {
                    id,
                    op:
                        Op::ListSessions {
                            workspace,
                            runner,
                            include_archived,
                        },
                },
                _,
            )) => {
                let paths = paths.clone();
                let read = tokio::task::spawn_blocking(move || {
                    ProductStore::directory_stopped(
                        &paths,
                        workspace.as_deref().map(Path::new),
                        runner.as_deref(),
                        include_archived,
                    )
                });
                let outcome = match read.await {
                    Ok(Ok(rows)) => {
                        v14::Outcome::Ok(Box::new(v14::Answer::Draft(v14::AnswerV14::Sessions {
                            rows: rows.into_iter().map(row).collect(),
                        })))
                    }
                    _ => refused("could not read verification directory"),
                };
                (id, outcome)
            }
            Ok(
                ClientInput::Frame(ClientFrame::Request { id, .. }, _)
                | ClientInput::Transcript(id, ..),
            ) => (id, refused("verification host only supports list_sessions")),
            _ => return,
        };
        if !send(&mut write, &v14::HostFrameV14::Response { id, outcome }).await {
            return;
        }
    }
}

fn refused(detail: &str) -> v14::Outcome {
    v14::Outcome::Refused(Box::new(v14::RequestRefusal::session_unavailable(
        detail.to_owned(),
    )))
}

async fn send(write: &mut (impl tokio::io::AsyncWrite + Unpin), frame: &impl Serialize) -> bool {
    let Ok(line) = encode_line(frame) else {
        return false;
    };
    matches!(
        tokio::time::timeout(super::send::TOTAL, write.write_all(line.as_bytes())).await,
        Ok(Ok(()))
    )
}

fn row(entry: DirectoryEntry) -> v14::SessionRow {
    v14::SessionRow {
        session: entry.id,
        node: NodeAddress {
            tree_id: entry.node.tree_id,
            agent_id: entry.node.agent_id,
        },
        title: entry.title,
        workspace: entry.workspace_root.display().to_string(),
        runner: RunnerLabel {
            name: entry.runner_id.clone(),
            runner_id: entry.runner_id,
        },
        runner_status: v14::RunnerStatus::Unknown,
        attention: Vec::new(),
        preview: None,
        cost_root: v14::Cost::Unknown,
        cost_tree: v14::TreeCost {
            cost: v14::Cost::Unknown,
            complete: false,
        },
        activity_seq: 0,
        archived: entry.archived,
        superseded_by: None,
        profile: None,
        differences: Vec::new(),
        created_at: entry.created_at_unix,
        updated_at: entry.updated_at_unix,
        residency: SessionResidency::Dormant,
        activity: SessionActivity::Idle,
        live_work: v14::LiveWork::default(),
        environment: SessionEnvironment::Host,
        hosted_elsewhere: None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "private socket test")]
mod tests {
    use super::*;
    use plakous_host_protocol::wire::Hello;
    use tokio::io::{AsyncBufReadExt as _, BufReader};

    #[tokio::test(start_paused = true)]
    async fn welcomed_idle_operator_releases_its_connection() {
        let (served, peer) = UnixStream::pair().unwrap();
        let mut welcome = host_welcome::<PlakExtension>("test".into(), 1, None);
        welcome.proto = v14::WIRE_VERSION;
        let task = tokio::spawn(connection(
            served,
            PlakPaths::explicit(PathBuf::new()),
            welcome,
        ));
        let mut peer = BufReader::new(peer);
        let hello = encode_line(&ClientFrame::<PlakExtension>::Hello(Hello {
            proto: v14::WIRE_VERSION,
            binary_id: "test".into(),
            caps: Vec::new(),
        }))
        .unwrap();
        peer.get_mut().write_all(hello.as_bytes()).await.unwrap();
        let mut line = String::new();
        peer.read_line(&mut line).await.unwrap();
        assert!(matches!(
            decode_line::<HostFrame<PlakExtension>>(&line),
            Ok(HostFrame::Welcome(_))
        ));
        tokio::time::timeout(REQUEST_IDLE + Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap();
        line.clear();
        assert_eq!(peer.read_line(&mut line).await.unwrap(), 0);
    }
}
