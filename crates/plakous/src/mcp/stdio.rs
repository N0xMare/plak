//! The native stdio link: newline-delimited JSON-RPC over a service
//! process's pipes, with requests correlated by id.

use std::collections::HashMap;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use plakous_tools::{
    EnvironmentVariableName, ExecutionEnvironment, MAX_SERVICE_STDERR_TAIL_BYTES, OperationContext,
    SERVICE_PROCESS_TERMINATE_GRACE, ServiceHandle, ServiceProcessRequest, ServiceSecretValue,
};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::oneshot;

use super::error::{McpError, McpErrorKind};
use super::protocol::{self, Incoming};

/// Longest stdout line the link accepts; a longer one closes it.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

/// A local stdio server started as `program arguments...`.
///
/// Built by the embedding host from its configuration; nothing a model
/// supplies reaches it.
pub struct McpStdioServer {
    program: Arc<str>,
    arguments: Vec<String>,
    environment: Vec<(EnvironmentVariableName, String)>,
    secrets: Vec<(EnvironmentVariableName, ServiceSecretValue)>,
    runner_secrets: Vec<(EnvironmentVariableName, String)>,
}

impl McpStdioServer {
    /// `program` is absolute or a basename looked up on the child's PATH.
    #[must_use]
    pub fn new(program: impl Into<Arc<str>>, arguments: impl IntoIterator<Item = String>) -> Self {
        Self {
            program: program.into(),
            arguments: arguments.into_iter().collect(),
            environment: Vec::new(),
            secrets: Vec::new(),
            runner_secrets: Vec::new(),
        }
    }

    /// Literal environment values.
    #[must_use]
    pub fn with_environment(
        mut self,
        environment: impl IntoIterator<Item = (EnvironmentVariableName, String)>,
    ) -> Self {
        self.environment = environment.into_iter().collect();
        self
    }

    /// Resolved secret environment values; they are never printed.
    #[must_use]
    pub fn with_secret_environment(
        mut self,
        secrets: impl IntoIterator<Item = (EnvironmentVariableName, ServiceSecretValue)>,
    ) -> Self {
        self.secrets = secrets.into_iter().collect();
        self
    }

    /// Secrets the runner that spawns the server fills from its own store,
    /// by variable and secret name; a host spawn refuses them.
    #[must_use]
    pub fn with_runner_secret_environment(
        mut self,
        secrets: impl IntoIterator<Item = (EnvironmentVariableName, String)>,
    ) -> Self {
        self.runner_secrets = secrets.into_iter().collect();
        self
    }

    fn request(self) -> Result<ServiceProcessRequest, McpError> {
        let invalid = |error| {
            McpError::with_source(
                McpErrorKind::Definition,
                "the process definition is invalid",
                error,
            )
        };
        let request = ServiceProcessRequest::new(
            self.program,
            self.arguments,
            self.environment,
            self.secrets,
            MAX_SERVICE_STDERR_TAIL_BYTES,
        )
        .map_err(invalid)?;
        if self.runner_secrets.is_empty() {
            return Ok(request);
        }
        plakous_tools::internal::runner::with_runner_secrets(request, self.runner_secrets)
            .map_err(invalid)
    }
}

impl std::fmt::Debug for McpStdioServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpStdioServer")
            .field("program", &self.program)
            .field("arguments", &self.arguments.len())
            .field("secrets", &self.secrets.len())
            .finish_non_exhaustive()
    }
}

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Incoming>>>>;
type Stdin = Arc<tokio::sync::Mutex<Pin<Box<dyn AsyncWrite + Send>>>>;

pub(crate) struct StdioLink {
    stdin: Stdin,
    pending: Pending,
    closed: Arc<AtomicBool>,
    handle: Mutex<Option<ServiceHandle>>,
    reader: tokio::task::JoinHandle<()>,
}

impl StdioLink {
    pub(crate) async fn spawn(
        server: McpStdioServer,
        environment: &ExecutionEnvironment,
    ) -> Result<Self, McpError> {
        let process = environment
            .spawn_service(
                server.request()?,
                OperationContext::new(plakous_model::CancellationToken::new()),
            )
            .await
            .map_err(|error| {
                McpError::with_source(McpErrorKind::Startup, "the process could not start", error)
            })?;
        let stdin: Stdin = Arc::new(tokio::sync::Mutex::new(process.stdin));
        let pending = Pending::default();
        let closed = Arc::new(AtomicBool::new(false));
        let reader = tokio::spawn(read(
            process.stdout,
            Arc::clone(&stdin),
            Arc::clone(&pending),
            Arc::clone(&closed),
        ));
        Ok(Self {
            stdin,
            pending,
            closed,
            handle: Mutex::new(Some(process.handle)),
            reader,
        })
    }

    /// Writes one message and, for a request, waits for its response.
    pub(crate) async fn exchange(
        &self,
        id: Option<u64>,
        message: &Value,
        sent: &AtomicBool,
    ) -> Result<Option<Incoming>, McpError> {
        let receiver = id.map(|id| {
            let (sender, receiver) = oneshot::channel();
            lock(&self.pending).insert(id, sender);
            (PendingGuard(&self.pending, id), receiver)
        });
        if self.closed.load(Ordering::Acquire) {
            return Err(McpError::new(
                McpErrorKind::Closed,
                "the server process exited",
            ));
        }
        sent.store(true, Ordering::Release);
        write(&self.stdin, message).await.map_err(|error| {
            McpError::with_source(McpErrorKind::Closed, "the server's stdin closed", error).sent()
        })?;
        let Some((_guard, receiver)) = receiver else {
            return Ok(None);
        };
        receiver.await.map(Some).map_err(|_| {
            McpError::new(
                McpErrorKind::Closed,
                "the server process exited during the request",
            )
            .sent()
        })
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    pub(crate) fn stderr_tail(&self) -> Option<String> {
        lock(&self.handle).as_ref().map(ServiceHandle::stderr_tail)
    }

    /// Terminates the process and joins its group.
    pub(crate) async fn close(&self) {
        self.closed.store(true, Ordering::Release);
        lock(&self.pending).clear();
        self.reader.abort();
        let handle = lock(&self.handle).take();
        if let Some(handle) = handle {
            let _ = handle.terminate(SERVICE_PROCESS_TERMINATE_GRACE).await;
        }
    }
}

impl Drop for StdioLink {
    /// Dropping the handle kills the process group without joining it.
    fn drop(&mut self) {
        self.reader.abort();
    }
}

struct PendingGuard<'a>(&'a Pending, u64);

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(self.0).remove(&self.1);
    }
}

async fn write(stdin: &Stdin, message: &Value) -> std::io::Result<()> {
    let mut line = serde_json::to_vec(message)?;
    line.push(b'\n');
    let mut stdin = stdin.lock().await;
    stdin.write_all(&line).await?;
    stdin.flush().await
}

/// Routes each response to its request, answers `ping`, and closes the link
/// at end of stream or on an oversized line. Malformed lines are skipped.
async fn read(
    stdout: Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    stdin: Stdin,
    pending: Pending,
    closed: Arc<AtomicBool>,
) {
    let mut stdout = tokio::io::BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let limit = u64::try_from(MAX_LINE_BYTES).unwrap_or(u64::MAX);
        match (&mut stdout).take(limit).read_until(b'\n', &mut line).await {
            Ok(0) | Err(_) => break,
            Ok(_) if !line.ends_with(b"\n") && line.len() >= MAX_LINE_BYTES => break,
            Ok(_) => {}
        }
        let Ok(messages) = protocol::parse(&line) else {
            continue;
        };
        for message in messages {
            match message {
                Incoming::Response {
                    id: Value::Number(ref number),
                    ..
                } => {
                    let waiter = number.as_u64().and_then(|id| lock(&pending).remove(&id));
                    if let Some(waiter) = waiter {
                        let _ = waiter.send(message);
                    }
                }
                Incoming::Request { id, method } => {
                    let _ = write(&stdin, &protocol::reply_to(&id, &method)).await;
                }
                Incoming::Response { .. } | Incoming::Notification => {}
            }
        }
    }
    closed.store(true, Ordering::Release);
    lock(&pending).clear();
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
