//! Single-link fixtures for the facade's read tests and offline crash harness.
//! No reconnect, replay, journal or background owner recovery.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use plakous::tools::runner::{
    RunnerBackend, RunnerCall, RunnerCallFuture, RunnerFailure, RunnerLink,
};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{mpsc, oneshot};

use crate::connection::FrameStream;
use crate::protocol::{Bind, Hello, HostFrame, RunnerFrame, TransferOwner, frame};
use crate::service::Policy;
use crate::state::Tables;
use crate::{RunnerIdentity, RunnerLimits, RunnerService, wire};
use plakous::tools::runner::{RunnerExtension, RunnerSecretResolver};
use plakous::tools::{ExecutionEnvironment, ExecutionEnvironmentError};

pub type RunnerLeaseClock = dyn Fn() -> std::time::Instant + Send + Sync;
pub type WorkspaceFactory =
    dyn Fn(&Path, &Path) -> Result<ExecutionEnvironment, ExecutionEnvironmentError> + Send + Sync;

#[derive(Default)]
pub struct RunnerOptions {
    pub machine_id: Option<String>,
    pub limits: RunnerLimits,
    pub workspaces: Option<Arc<WorkspaceFactory>>,
    pub paired_host: Option<String>,
    pub probe_root: Option<PathBuf>,
    pub lease_clock: Option<Arc<RunnerLeaseClock>>,
    pub workspace_catalog: Option<Arc<crate::WorkspaceCatalog>>,
    pub extension: Option<Arc<dyn RunnerExtension>>,
    pub secrets: Option<Arc<RunnerSecretResolver>>,
    pub floors: Option<Arc<crate::FileOwnerFloors>>,
}

pub struct ClientWindows {
    timeout: Duration,
}

impl Default for ClientWindows {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(120),
        }
    }
}

pub struct Loopback(Arc<RunnerBackend>);

impl Loopback {
    pub async fn join(
        service: RunnerService,
        bind: Bind,
        windows: ClientWindows,
    ) -> io::Result<Self> {
        let (host, runner) = tokio::io::duplex(64 * 1024);
        tokio::spawn(async move { service.serve_connection(runner).await });
        Self::connect(host, bind, windows)
            .await
            .map(|(link, _)| link)
    }

    pub async fn connect<S: AsyncRead + AsyncWrite + Send + 'static>(
        stream: S,
        bind: Bind,
        windows: ClientWindows,
    ) -> io::Result<(Self, Hello)> {
        let (reader, mut writer) = tokio::io::split(stream);
        let mut reader = FrameStream::new(reader);
        let Some(Ok(RunnerFrame::Hello(hello))) = reader.next().await else {
            return Err(io::Error::other("expected runner hello"));
        };
        if hello.version.protocol != bind.version.protocol {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "runner version mismatch",
            ));
        }
        writer
            .write_all(&frame::encode(&HostFrame::Bind(bind)).map_err(io::Error::other)?)
            .await?;
        // The next synchronous workspace probe can block the caller's worker.
        // Keep all frame I/O, including the preceding ack, on a separate task.
        let (sender, mut calls) = mpsc::channel::<(RunnerCall, oneshot::Sender<Answer>)>(1);
        tokio::spawn(async move {
            while let Some((call, reply)) = calls.recv().await {
                let exchange = exchange(&mut reader, &mut writer, &call);
                let Ok(answer) = tokio::time::timeout(windows.timeout, exchange).await else {
                    break;
                };
                let _ = reply.send(answer);
            }
        });
        let backend = RunnerBackend::new(hello.descriptor.clone(), Arc::new(Link(sender)))
            .map_err(io::Error::other)?;
        Ok((Self(Arc::new(backend)), hello))
    }

    pub fn backend(&self) -> Arc<RunnerBackend> {
        Arc::clone(&self.0)
    }
}

type Answer = Result<serde_json::Value, RunnerFailure>;
struct Link(mpsc::Sender<(RunnerCall, oneshot::Sender<Answer>)>);

impl RunnerLink for Link {
    fn call(&self, call: RunnerCall) -> RunnerCallFuture {
        let sender = self.0.clone();
        Box::pin(async move {
            let (reply, answer) = oneshot::channel();
            sender
                .send((call, reply))
                .await
                .map_err(|_| RunnerFailure::NotSent("fixture link closed".into()))?;
            answer.await.map_err(|_| lost())?
        })
    }
}

fn lost() -> RunnerFailure {
    RunnerFailure::OutcomeUnknown("fixture link closed".into())
}

async fn send(
    writer: &mut (impl AsyncWrite + Unpin),
    frame: HostFrame,
) -> Result<(), RunnerFailure> {
    let bytes = frame::encode(&frame).map_err(|e| RunnerFailure::NotSent(e.to_string()))?;
    writer.write_all(&bytes).await.map_err(|_| lost())?;
    writer.flush().await.map_err(|_| lost())
}

async fn exchange(
    reader: &mut FrameStream<impl AsyncRead + Unpin>,
    writer: &mut (impl AsyncWrite + Unpin),
    call: &RunnerCall,
) -> Answer {
    let next_id = |_: &str| uuid::Uuid::new_v4().to_string();
    let owner = call.owner().map(wire::wire_owner);
    if let Some(to) = owner.clone() {
        let transfer = TransferOwner {
            control_id: next_id("t"),
            from: None,
            to,
        };
        send(writer, HostFrame::TransferOwner(transfer)).await?;
        if !matches!(
            reader.next().await,
            Some(Ok(RunnerFrame::TransferAccepted { .. }))
        ) {
            return Err(RunnerFailure::StaleOwner);
        }
    }
    let request = wire::request(call, owner, next_id);
    let id = request.request_id.clone();
    send(writer, HostFrame::Request(request)).await?;
    let frame = reader.next().await.and_then(Result::ok).ok_or_else(lost)?;
    let (request_id, answer, ack) = wire::request_answer(frame).ok_or_else(lost)?;
    if request_id != id {
        return Err(lost());
    }
    if ack {
        send(writer, HostFrame::Ack { request_id }).await?;
    }
    answer
}

impl RunnerService {
    /// A new runner instance answering from `environment`, with the default
    /// limits.
    ///
    /// # Errors
    ///
    /// Refuses the reserved `local` runner id.
    pub fn new(
        environment: ExecutionEnvironment,
        identity: RunnerIdentity,
    ) -> Result<Self, ExecutionEnvironmentError> {
        Self::with_limits(environment, identity, RunnerLimits::default())
    }

    /// A new runner instance answering from `environment` within `limits`.
    ///
    /// # Errors
    ///
    /// Refuses the reserved `local` runner id.
    pub fn with_limits(
        environment: ExecutionEnvironment,
        identity: RunnerIdentity,
        limits: RunnerLimits,
    ) -> Result<Self, ExecutionEnvironmentError> {
        Self::with_options(
            environment,
            identity,
            RunnerOptions {
                limits,
                ..RunnerOptions::default()
            },
        )
    }

    /// A new runner instance answering from `environment` with `options`.
    ///
    /// # Errors
    ///
    /// Refuses the reserved `local` runner id.
    pub fn with_options(
        environment: ExecutionEnvironment,
        identity: RunnerIdentity,
        mut options: RunnerOptions,
    ) -> Result<Self, ExecutionEnvironmentError> {
        let catalog = options.workspace_catalog.take();
        let extension = options.extension.take();
        let secrets = options.secrets.take();
        let tables = options
            .floors
            .take()
            .map_or_else(Tables::default, Tables::with_floors);
        Self::start(
            environment,
            identity,
            Policy::Fixture(options),
            catalog,
            extension,
            secrets,
            tables,
        )
    }
}
