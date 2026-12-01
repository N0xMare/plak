//! Service-pipe ownership and bounded stdio request correlation.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous_model::CancellationToken;
use plakous_tools::{ProgressSink, SERVICE_PROCESS_TERMINATE_GRACE, ServiceHandle, ServiceProcess};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::protocol::{Error, Id, InvalidRequestId, MalformedLine, Message};
use super::wire_budget::{Budget, Frame};

const MAX_LINE: usize = 16 * 1024 * 1024;
const MAX_DISCOVERY_PROBE_WINDOW: Duration = Duration::from_secs(15);
const QUEUED: u8 = 0;
const WRITING: u8 = 1;
const WRITTEN: u8 = 2;
const WITHDRAWN: u8 = 3;

pub(super) struct Stdio {
    state: Arc<State>,
    requests: mpsc::Sender<Outbound>,
    control: mpsc::Sender<Outbound>,
    joined: watch::Receiver<bool>,
}

struct State {
    stop: CancellationToken,
    pending: Mutex<HashMap<i64, Pending>>,
    handle: Mutex<Option<ServiceHandle>>,
    stderr: Mutex<String>,
    budget: Budget,
    control_budget: Budget,
    modern: AtomicBool,
}

struct Pending {
    terminal: oneshot::Sender<Result<Frame, Error>>,
    progress: Option<ProgressSink>,
    dispatch: Arc<AtomicU8>,
    discovery: bool,
}

#[derive(Clone, Copy)]
enum RequestMode {
    Normal,
    Discovery { allow_silent_fallback: bool },
}

struct Outbound {
    bytes: Frame,
    dispatch: Arc<AtomicU8>,
    deadline: Instant,
    best_effort: bool,
}

impl Stdio {
    pub(super) fn start(process: ServiceProcess, root: String, budget: Budget) -> Self {
        let (requests, inbound) = mpsc::channel(super::pool::MAX_IN_FLIGHT_CALLS);
        let (control, replies) = mpsc::channel(8);
        let (done, joined) = watch::channel(false);
        let state = Arc::new(State {
            stop: CancellationToken::new(),
            pending: Mutex::new(HashMap::new()),
            handle: Mutex::new(Some(process.handle)),
            stderr: Mutex::new(String::new()),
            budget,
            control_budget: Budget::with_capacity(512 * 1024),
            modern: AtomicBool::new(false),
        });
        let owner = Arc::clone(&state);
        let callbacks = control.clone();
        tokio::spawn(async move {
            {
                let read = reader(process.stdout, &owner, &callbacks, &root);
                let write = writer(process.stdin, inbound, replies);
                tokio::select! {
                    () = owner.stop.cancelled() => {}
                    _ = read => {}
                    () = write => {}
                }
            }
            owner.stop.cancel();
            lock(&owner.pending).clear();
            let handle = {
                let mut handle = lock(&owner.handle);
                if let Some(handle) = handle.as_ref() {
                    *lock(&owner.stderr) = handle.stderr_tail();
                }
                handle.take()
            };
            if let Some(handle) = handle
                && let Err(error) = handle.terminate(SERVICE_PROCESS_TERMINATE_GRACE).await
            {
                tracing::warn!(target: "plakous_mcp::surface::stdio", %error, "mcp server process group was not joined");
            }
            done.send_replace(true);
        });
        Self {
            state,
            requests,
            control,
            joined,
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.state.stop.is_cancelled()
            || lock(&self.state.handle)
                .as_ref()
                .is_some_and(ServiceHandle::runner_link_is_closed)
    }

    pub(super) fn set_modern(&self) {
        self.state.modern.store(true, Ordering::Release);
    }

    pub(super) fn stderr_tail(&self) -> String {
        lock(&self.state.handle).as_ref().map_or_else(
            || lock(&self.state.stderr).clone(),
            ServiceHandle::stderr_tail,
        )
    }

    pub(super) async fn close(&self) {
        self.state.stop.cancel();
        let _ = self.joined.clone().wait_for(|done| *done).await;
    }

    pub(super) fn initialized(&self, bytes: Frame, deadline: Instant) -> Result<(), Error> {
        // The first listing queues behind this notification on the same lane.
        self.requests
            .try_send(Outbound {
                bytes,
                dispatch: Arc::new(AtomicU8::new(QUEUED)),
                deadline,
                best_effort: false,
            })
            .map_err(|_| Error::NotSent)
    }

    fn cancel(&self, bytes: Frame) {
        let _ = self.control.try_send(Outbound {
            bytes,
            dispatch: Arc::new(AtomicU8::new(QUEUED)),
            deadline: Instant::now() + Duration::from_secs(2),
            best_effort: false,
        });
    }

    pub(super) async fn request(
        &self,
        id: i64,
        bytes: Frame,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
    ) -> Result<Frame, Error> {
        self.send_request(id, bytes, deadline, cancel, progress, RequestMode::Normal)
            .await
    }

    pub(super) async fn discover(
        &self,
        id: i64,
        bytes: Frame,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Frame, Error> {
        let now = Instant::now();
        // Leave half the remaining startup budget for initialize and listing.
        let window = (deadline.saturating_duration_since(now) / 2).min(MAX_DISCOVERY_PROBE_WINDOW);
        let probe_deadline = now + window;
        let mode = RequestMode::Discovery {
            allow_silent_fallback: probe_deadline < deadline,
        };
        self.send_request(id, bytes, deadline.min(probe_deadline), cancel, None, mode)
            .await
    }

    async fn send_request(
        &self,
        id: i64,
        bytes: Frame,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
        mode: RequestMode,
    ) -> Result<Frame, Error> {
        let (terminal, response) = oneshot::channel();
        let dispatch = Arc::new(AtomicU8::new(QUEUED));
        lock(&self.state.pending).insert(
            id,
            Pending {
                terminal,
                progress,
                dispatch: Arc::clone(&dispatch),
                discovery: matches!(mode, RequestMode::Discovery { .. }),
            },
        );
        let mut guard = PendingGuard {
            client: self,
            id,
            dispatch: Arc::clone(&dispatch),
            done: false,
        };
        self.requests
            .try_send(Outbound {
                bytes,
                dispatch,
                deadline,
                best_effort: false,
            })
            .map_err(|_| Error::NotSent)?;
        tokio::select! {
            biased;
            result = response => {
                match result {
                    Ok(result) => {
                        guard.done = true;
                        result
                    }
                    Err(_) if guard.withdraw() => Err(Error::NotSent),
                    Err(_) => Err(Error::Closed),
                }
            }
            () = cancel.cancelled() => Err(Error::Cancelled { sent: !guard.withdraw() }),
            () = tokio::time::sleep_until(deadline) => {
                if matches!(mode, RequestMode::Discovery { allow_silent_fallback: true })
                    && guard.dispatch.load(Ordering::Acquire) == WRITTEN
                {
                    guard.done = true;
                    Err(Error::StdioProbeSilent)
                } else {
                    Err(Error::Timeout { sent: !guard.withdraw() })
                }
            }
        }
    }
}

impl Drop for Stdio {
    fn drop(&mut self) {
        self.state.stop.cancel();
    }
}

struct PendingGuard<'a> {
    client: &'a Stdio,
    id: i64,
    dispatch: Arc<AtomicU8>,
    done: bool,
}

impl PendingGuard<'_> {
    fn withdraw(&self) -> bool {
        !matches!(
            self.dispatch
                .compare_exchange(QUEUED, WITHDRAWN, Ordering::AcqRel, Ordering::Acquire)
                .unwrap_or_else(|state| state),
            WRITING | WRITTEN
        )
    }
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        lock(&self.client.state.pending).remove(&self.id);
        if !self.done && !self.withdraw() && !self.client.is_closed() {
            let notification = serde_json::json!({
                "jsonrpc": "2.0", "method": "notifications/cancelled",
                "params": {"requestId": self.id}
            });
            if let Ok(bytes) = self.client.state.control_budget.encode(&notification) {
                self.client.cancel(bytes);
            }
        }
    }
}

async fn writer(
    mut pipe: std::pin::Pin<Box<dyn tokio::io::AsyncWrite + Send>>,
    mut requests: mpsc::Receiver<Outbound>,
    mut control: mpsc::Receiver<Outbound>,
) {
    let mut reported_stall = false;
    loop {
        let outbound = tokio::select! {
            outbound = control.recv() => outbound,
            outbound = requests.recv() => outbound,
        };
        let Some(Outbound {
            bytes,
            dispatch,
            deadline,
            best_effort,
        }) = outbound
        else {
            return;
        };
        if Instant::now() >= deadline {
            continue;
        }
        if dispatch
            .compare_exchange(QUEUED, WRITING, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            continue;
        }
        let mut started = false;
        let write = async {
            let offset = if best_effort {
                let count = pipe.write(&bytes).await?;
                if count == 0 {
                    return Err(std::io::ErrorKind::WriteZero.into());
                }
                started = true;
                count
            } else {
                0
            };
            pipe.write_all(&bytes[offset..]).await?;
            pipe.write_all(b"\n").await?;
            pipe.flush().await
        };
        match tokio::time::timeout_at(deadline, write).await {
            Ok(Ok(())) => dispatch.store(WRITTEN, Ordering::Release),
            Err(_) if best_effort && !started => {
                if !reported_stall {
                    tracing::warn!(target: "plakous_mcp::surface::stdio", "mcp stdio dropped a best-effort reply blocked on stdin");
                    reported_stall = true;
                }
            }
            // A partial write cannot be abandoned without corrupting framing.
            _ => return,
        }
    }
}

async fn reader(
    pipe: std::pin::Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    state: &State,
    control: &mpsc::Sender<Outbound>,
    root: &str,
) -> Result<(), Error> {
    let mut reader = BufReader::new(pipe);
    let mut line = state.budget.frame();
    let mut discard = false;
    let mut reported_limit = false;
    let mut reported_malformed = false;
    let mut reported_reply_drop = false;
    let mut sent_uncorrelated_refusal = false;
    loop {
        let chunk = reader.fill_buf().await.map_err(|_| Error::Closed)?;
        if chunk.is_empty() {
            return Err(Error::Closed);
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let content = newline.unwrap_or(chunk.len());
        if !discard && (line.len() + content >= MAX_LINE || line.extend(&chunk[..content]).is_err())
        {
            if !reported_limit {
                tracing::warn!(target: "plakous_mcp::surface::stdio", "mcp stdio discarded a stdout line beyond its wire budget");
                reported_limit = true;
            }
            reject_discovery(state, None, Error::Limit);
            line = state.budget.frame();
            discard = true;
        }
        reader.consume(content + usize::from(newline.is_some()));
        if newline.is_none() {
            continue;
        }
        if discard {
            discard = false;
            continue;
        }
        line = line.without_bom();
        if line.iter().all(u8::is_ascii_whitespace) {
            line = state.budget.frame();
            continue;
        }
        let Ok(message) = Message::parse(&line) else {
            if !reported_malformed {
                tracing::warn!(target: "plakous_mcp::surface::stdio", "mcp stdio discarded a malformed stdout line");
                reported_malformed = true;
            }
            match super::protocol::malformed_line(&line) {
                Some(MalformedLine::Response(id)) => {
                    reject_discovery(state, Some(id), Error::Protocol);
                }
                Some(MalformedLine::Request(id)) => {
                    let uncorrelated = matches!(id, InvalidRequestId::Null);
                    // JSON logs can look like invalid requests. Do not let a
                    // stream of null-ID replies fill the peer's stdin.
                    if !uncorrelated || !sent_uncorrelated_refusal {
                        let queued = try_reply(control, &mut reported_reply_drop, || {
                            state.control_budget.encode(&serde_json::json!({
                                "jsonrpc": "2.0", "id": id,
                                "error": {"code": -32600, "message": "Invalid Request"}
                            }))
                        });
                        sent_uncorrelated_refusal |= uncorrelated && queued;
                    }
                }
                None => {}
            }
            line = state.budget.frame();
            continue;
        };
        match message {
            Message::Terminal(Id::Number(id), _) => {
                let terminal = {
                    let mut pending = lock(&state.pending);
                    if pending.get(&id).is_some_and(Pending::possibly_sent) {
                        pending.remove(&id)
                    } else {
                        None
                    }
                };
                if let Some(pending) = terminal {
                    let _ = pending.terminal.send(Ok(line));
                    line = state.budget.frame();
                    continue;
                }
            }
            Message::Notice(method, Some(raw)) if method == "notifications/progress" => {
                if let Ok(progress) = super::protocol::decode::<super::client::ProgressUpdate>(raw)
                    && let Id::Number(id) = progress.progress_token
                {
                    let sink = lock(&state.pending)
                        .get(&id)
                        .filter(|pending| pending.possibly_sent())
                        .and_then(|p| p.progress.clone());
                    if let Some(sink) = sink {
                        progress.report(&sink);
                    }
                }
            }
            Message::Callback(id, method) => {
                let root = (!state.modern.load(Ordering::Acquire)).then_some(root);
                let encode = || super::client::callback(&state.control_budget, &id, &method, root);
                if root.is_some() && matches!(method.as_str(), "ping" | "roots/list") {
                    queue_reply(control, encode()?)?;
                } else {
                    try_reply(control, &mut reported_reply_drop, encode);
                }
            }
            _ => {}
        }
        line = state.budget.frame();
    }
}

fn queue_reply(control: &mpsc::Sender<Outbound>, bytes: Frame) -> Result<(), Error> {
    control
        .try_send(reply(bytes, false))
        .map_err(|_| Error::Limit)
}

fn try_reply(
    control: &mpsc::Sender<Outbound>,
    reported_drop: &mut bool,
    encode: impl FnOnce() -> Result<Frame, Error>,
) -> bool {
    // Leave queue capacity for required replies.
    if control.capacity() > 1
        && let Ok(slot) = control.try_reserve()
        && let Ok(bytes) = encode()
    {
        slot.send(reply(bytes, true));
        return true;
    }
    if !*reported_drop {
        tracing::warn!(target: "plakous_mcp::surface::stdio", "mcp stdio dropped a best-effort reply under control pressure");
        *reported_drop = true;
    }
    false
}

fn reply(bytes: Frame, best_effort: bool) -> Outbound {
    Outbound {
        bytes,
        dispatch: Arc::new(AtomicU8::new(QUEUED)),
        deadline: Instant::now() + Duration::from_secs(2),
        best_effort,
    }
}

impl Pending {
    fn possibly_sent(&self) -> bool {
        matches!(self.dispatch.load(Ordering::Acquire), WRITING | WRITTEN)
    }
}

fn reject_discovery(state: &State, id: Option<i64>, error: Error) {
    let mut pending = lock(&state.pending);
    let probe = pending.iter().find_map(|(&key, request)| {
        (request.discovery && request.possibly_sent() && id.is_none_or(|id| id == key))
            .then_some(key)
    });
    if let Some(probe) = probe
        && let Some(request) = pending.remove(&probe)
    {
        let _ = request.terminal.send(Err(error));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
