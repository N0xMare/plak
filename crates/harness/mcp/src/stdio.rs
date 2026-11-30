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

use super::protocol::{Error, Id, Message};
use super::wire_budget::{Budget, Frame};

const MAX_LINE: usize = 16 * 1024 * 1024;
const QUEUED: u8 = 0;
const WRITING: u8 = 1;
const WITHDRAWN: u8 = 2;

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
    modern: AtomicBool,
}

struct Pending {
    terminal: oneshot::Sender<Frame>,
    progress: Option<ProgressSink>,
    dispatch: Arc<AtomicU8>,
}

struct Outbound {
    bytes: Frame,
    dispatch: Arc<AtomicU8>,
    deadline: Instant,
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
                tracing::warn!(%error, "mcp server process group was not joined");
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
            })
            .map_err(|_| Error::NotSent)
    }

    fn cancel(&self, bytes: Frame) {
        let _ = self.control.try_send(Outbound {
            bytes,
            dispatch: Arc::new(AtomicU8::new(QUEUED)),
            deadline: Instant::now() + Duration::from_secs(2),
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
        let (terminal, response) = oneshot::channel();
        let dispatch = Arc::new(AtomicU8::new(QUEUED));
        lock(&self.state.pending).insert(
            id,
            Pending {
                terminal,
                progress,
                dispatch: Arc::clone(&dispatch),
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
            })
            .map_err(|_| Error::NotSent)?;
        tokio::select! {
            biased;
            result = response => {
                match result {
                    Ok(frame) => {
                        guard.done = true;
                        Ok(frame)
                    }
                    Err(_) if guard.withdraw() => Err(Error::NotSent),
                    Err(_) => Err(Error::Closed),
                }
            }
            () = cancel.cancelled() => Err(Error::Cancelled { sent: !guard.withdraw() }),
            () = tokio::time::sleep_until(deadline) => Err(Error::Timeout { sent: !guard.withdraw() }),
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
        self.dispatch
            .compare_exchange(QUEUED, WITHDRAWN, Ordering::AcqRel, Ordering::Acquire)
            .unwrap_or_else(|state| state)
            != WRITING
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
            if let Ok(bytes) = self.client.state.budget.encode(&notification) {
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
    loop {
        let outbound = tokio::select! {
            outbound = control.recv() => outbound,
            outbound = requests.recv() => outbound,
        };
        let Some(Outbound {
            bytes,
            dispatch,
            deadline,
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
        let write = async {
            pipe.write_all(&bytes).await?;
            pipe.write_all(b"\n").await?;
            pipe.flush().await
        };
        if !matches!(tokio::time::timeout_at(deadline, write).await, Ok(Ok(()))) {
            return;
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
    let mut reported = false;
    loop {
        let chunk = reader.fill_buf().await.map_err(|_| Error::Closed)?;
        if chunk.is_empty() {
            return Err(Error::Closed);
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let content = newline.unwrap_or(chunk.len());
        if !discard {
            if line.len() + content >= MAX_LINE {
                if !reported {
                    tracing::warn!("mcp stdio discarded an oversized stdout line");
                    reported = true;
                }
                line = state.budget.frame();
                discard = true;
            } else {
                line.extend(&chunk[..content])?;
            }
        }
        reader.consume(content + usize::from(newline.is_some()));
        if newline.is_none() {
            continue;
        }
        if discard {
            discard = false;
            continue;
        }
        match Message::parse(&line)? {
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
                    let _ = pending.terminal.send(line);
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
                if state.modern.load(Ordering::Acquire) {
                    return Err(Error::Protocol);
                }
                let bytes = super::client::callback(&state.budget, &id, &method, root)?;
                control
                    .try_send(Outbound {
                        bytes,
                        dispatch: Arc::new(AtomicU8::new(QUEUED)),
                        deadline: Instant::now() + Duration::from_secs(2),
                    })
                    .map_err(|_| Error::Limit)?;
            }
            _ => {}
        }
        line = state.budget.frame();
    }
}

impl Pending {
    fn possibly_sent(&self) -> bool {
        self.dispatch.load(Ordering::Acquire) == WRITING
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
