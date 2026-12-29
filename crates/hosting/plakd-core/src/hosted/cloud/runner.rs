//! Hosted runner channels (chapter 01 §8.4, chapter 04 §2.9). Each hosted
//! object binds as its own host instance, `<object key>:<generation>`, of
//! the home. The platform opens an authenticated channel to the runner
//! through the machine's runner-link object; this module speaks the runner
//! protocol over the channel's plaintext and holds no authority of its
//! own beyond the connection it binds.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::pin::pin;
use std::rc::{Rc, Weak};

use futures_channel::oneshot;
use futures_util::future::{Either, select};
use plakous::runner::protocol::frame::{self, FrameReader};
use plakous::runner::protocol::{
    Bind, Hello, HostFrame, LineOwner, Operation, Refusal, Request, RequestClass, RunnerFrame,
    VersionTriple,
};
pub use plakous::tools::runner::hex;
use plakous::tools::runner::{RunnerCall, RunnerFailure, encode_preempt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use super::line::actor::{HostError, LocalFuture};

// One edge policy for both carrier ends; the native runner owns the file.
#[path = "../../../../plakd-runner/src/edge/policy.rs"]
mod policy;

pub mod carrier;
pub mod channel;
pub mod directories;
pub mod leg;
pub mod pairing;
pub mod projects;
mod read;
pub(super) mod readings;
pub mod workspace;
pub mod workspace_view;

/// The start intent a binding host writes inside the authenticated channel
/// before the runner's Hello, as the native edge host does.
const INTENT_BIND: u8 = 1;
/// How long a fresh channel may take to deliver the runner's Hello.
pub const HELLO_WINDOW_MS: u64 = 16_000;
/// How long an effect call or tree step waits for its answer (spec 01 §8.4).
pub const EFFECT_WINDOW_MS: u64 = 120_000;
/// How long an owner control or renewal waits for its answer.
pub const CONTROL_WINDOW_MS: u64 = 30_000;

/// The plaintext of one authenticated runner channel. Bytes are ordered and
/// authenticated by the platform's carrier; a carrier failure closes it.
pub trait RunnerChannel {
    /// Queues bytes toward the runner. A full bounded queue fails the channel.
    fn send(&self, bytes: Vec<u8>) -> Result<(), HostError>;
    /// Resolves once [`Self::send`] takes a frame of any size the runner
    /// protocol admits, or the channel closed. A channel without a bounded
    /// queue is always ready.
    fn writable(&self) -> LocalFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }
    /// The next bytes from the runner, or `None` once the channel closed.
    fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>>;
    /// Closes the channel and discards its queues.
    fn close(&self);
}

/// Platform services for runner channels.
pub trait RunnerHost {
    /// Opens a fresh authenticated channel to the paired runner.
    fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>>;
    /// Runs a task on the object's event loop.
    fn spawn(&self, task: LocalFuture<'static, ()>);
    /// Resolves after `ms` milliseconds.
    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()>;
    /// A fresh random nonce, so request and control IDs of different
    /// connections never collide.
    fn nonce(&self) -> String;
}

/// The runner identity a pairing proved.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerPin {
    /// The runner's stable identity.
    pub runner_id: String,
    /// The runner's physical-machine identity.
    pub machine_id: String,
}

/// A paired runner as the platform resolves it for one object.
#[derive(Clone)]
pub struct RunnerRoute {
    /// Opens channels to the runner and runs the object's tasks.
    pub host: Rc<dyn RunnerHost>,
    /// The home identity: the Bind host ID.
    pub home: String,
    /// The version triple this build speaks; only its protocol binds.
    pub version: VersionTriple,
    /// Lowercase hex SHA-256 of the machine identity the relay route names.
    pub machine: String,
    /// The proven pairing.
    pub pin: Option<RunnerPin>,
}

impl RunnerRoute {
    /// What a channel for `instance` must prove.
    #[must_use]
    pub fn expected(&self, instance: String) -> Expected {
        Expected {
            home: self.home.clone(),
            instance,
            version: self.version.clone(),
            machine: self.machine.clone(),
            pin: self.pin.clone(),
        }
    }
}

/// What a channel must prove before this host binds.
#[derive(Clone, Debug)]
pub struct Expected {
    /// The home identity the runner consented to: the Bind host ID.
    pub home: String,
    /// This object's host instance, `<object key>:<generation>`.
    pub instance: String,
    /// The version triple this build speaks; the runner's protocol must
    /// match it, and its revision and flavor are evidence.
    pub version: VersionTriple,
    /// Lowercase hex SHA-256 of the machine identity the relay route names.
    pub machine: String,
    /// The paired runner, or none while a pairing is being proved.
    pub pin: Option<RunnerPin>,
}

/// A channel the runner has no room for: every channel its uplink serves,
/// or the relay admits, is in use. [`RunnerHost::open`] fails with it at
/// once, and the caller opens again shortly.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RunnerBusy(pub String);

impl fmt::Display for RunnerBusy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RunnerBusy {}

/// Why a runner channel failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LinkError {
    /// The platform could not open or authenticate a channel.
    Unavailable(String),
    /// The runner has no free channel; nothing was sent.
    Busy(RunnerBusy),
    /// The runner's identity does not match the pairing.
    Refused(&'static str),
    /// The runner speaks another runner protocol than this host.
    ProtocolMismatch {
        /// This host's runner protocol.
        host: u32,
        /// The runner's.
        runner: u32,
    },
    /// The channel closed.
    Closed,
    /// The answer did not arrive within its window.
    TimedOut,
}

impl fmt::Display for LinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(detail) => write!(f, "runner channel unavailable: {detail}"),
            Self::Busy(busy) => write!(f, "runner busy: {busy}"),
            Self::Refused(reason) => write!(f, "runner refused: {reason}"),
            Self::ProtocolMismatch { host, runner } => {
                let (older, newer) = if runner < host {
                    ("runner", "host")
                } else {
                    ("host", "runner")
                };
                write!(
                    f,
                    "the host refused the runner: the runner speaks runner protocol \
                     {runner} and this host speaks {host}; upgrade the {older} to the \
                     {newer}'s release"
                )
            }
            Self::Closed => f.write_str("runner channel closed"),
            Self::TimedOut => f.write_str("runner answer timed out"),
        }
    }
}

impl std::error::Error for LinkError {}

/// The request digest the runner keys a call by ([`Operation::digest`]).
///
/// # Errors
/// Returns an error if the operation cannot be encoded.
pub fn digest(operation: &Operation) -> Result<String, LinkError> {
    operation
        .digest()
        .map_err(|_| LinkError::Refused("operation is not canonical JSON"))
}

/// Prepared before opening a channel: a journal hit only needs the digest.
pub(super) struct Rpc {
    operation: Operation,
    pub(super) digest: String,
}

impl Rpc {
    pub(super) fn new(verb: &str, payload: Value) -> Result<Self, LinkError> {
        let operation = Operation {
            verb: verb.to_owned(),
            payload,
        };
        Ok(Self {
            digest: digest(&operation)?,
            operation,
        })
    }

    /// A first send. A replay uses the original request from the journal.
    pub(super) fn request(
        self,
        link: &Link,
        class: RequestClass,
        owner: Option<&LineOwner>,
        window_ms: u64,
    ) -> Request {
        Request {
            request_id: link.next_id(),
            class,
            owner: owner.cloned(),
            deadline_ms: Some(window_ms),
            digest: self.digest,
            replay: false,
            age_ms: None,
            operation: self.operation,
        }
    }
}

/// The runner seam's answer for a runner frame, as the native link maps it.
pub(super) fn answer_value(answer: RunnerFrame) -> Result<Value, RunnerFailure> {
    match answer {
        RunnerFrame::Result { payload, .. } => Ok(payload),
        RunnerFrame::Error { error, .. } => Err(RunnerFailure::Backend(error.error)),
        // Only a replay is answered NotSeen; the key is tombstoned.
        RunnerFrame::NotSeen { .. } => Err(RunnerFailure::Unavailable(
            "the runner never saw the call; nothing ran".into(),
        )),
        RunnerFrame::Spent { .. } => Err(RunnerFailure::Spent),
        RunnerFrame::Expired { .. } => Err(RunnerFailure::OutcomeUnknown(
            "the call is older than the runner keeps answers, so whether it ran is unknown".into(),
        )),
        RunnerFrame::StaleRequest { .. } => Err(RunnerFailure::Refused(
            "the runner holds another request under this call's key".into(),
        )),
        RunnerFrame::StaleOwner { .. } => Err(RunnerFailure::StaleOwner),
        RunnerFrame::Refused { refusal, .. } => Err(match refusal {
            Refusal::Unsupported { .. } => RunnerFailure::Unsupported,
            Refusal::OwnerNotTransferred => RunnerFailure::NotHolder,
            other => RunnerFailure::Refused(format!("{other:?}")),
        }),
        _ => Err(RunnerFailure::OutcomeUnknown(
            "the runner's outcome for this call is unknown".into(),
        )),
    }
}

async fn within<T>(
    host: &dyn RunnerHost,
    window_ms: u64,
    work: impl Future<Output = Result<T, LinkError>>,
) -> Result<T, LinkError> {
    match select(pin!(work), host.sleep(window_ms)).await {
        Either::Left((result, _)) => result,
        Either::Right(((), _)) => Err(LinkError::TimedOut),
    }
}

/// The host end of one runner connection, without I/O: it writes the bind
/// intent, checks the runner's Hello against the pairing, answers with
/// Bind and then frames requests.
pub struct HostSession {
    expected: Expected,
    reader: FrameReader,
    hello: Option<Hello>,
    output: Vec<u8>,
}

impl HostSession {
    /// A session whose first output is the bind intent.
    #[must_use]
    pub fn new(expected: Expected) -> Self {
        Self {
            expected,
            reader: FrameReader::new(),
            hello: None,
            output: vec![INTENT_BIND],
        }
    }

    /// The runner's verified Hello.
    #[must_use]
    pub const fn hello(&self) -> Option<&Hello> {
        self.hello.as_ref()
    }

    /// Takes the bytes to send.
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.output)
    }

    /// Feeds bytes from the runner and returns the frames after its Hello.
    ///
    /// # Errors
    /// Refuses a malformed frame, a first frame that is not a Hello, or a
    /// Hello whose version, machine or runner does not match.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<Vec<RunnerFrame>, LinkError> {
        self.reader.push(bytes);
        let mut frames = Vec::new();
        while let Some(body) = self
            .reader
            .next_frame()
            .map_err(|_| LinkError::Refused("runner frame exceeds its limit"))?
        {
            let frame: RunnerFrame =
                frame::decode(&body).map_err(|_| LinkError::Refused("malformed runner frame"))?;
            if self.hello.is_some() {
                frames.push(frame);
                continue;
            }
            let RunnerFrame::Hello(hello) = frame else {
                return Err(LinkError::Refused("the runner did not speak first"));
            };
            self.verify(&hello)?;
            self.hello = Some(hello);
            self.push(&HostFrame::Bind(Bind {
                host_id: self.expected.home.clone(),
                host_instance: self.expected.instance.clone(),
                version: self.expected.version.clone(),
                inspect: false,
            }))?;
        }
        Ok(frames)
    }

    fn verify(&self, hello: &Hello) -> Result<(), LinkError> {
        // Protocol binds; the runner's revision and flavor are evidence.
        if hello.version.protocol != self.expected.version.protocol {
            return Err(LinkError::ProtocolMismatch {
                host: self.expected.version.protocol,
                runner: hello.version.protocol,
            });
        }
        let Some(machine) = hello.machine_id.as_deref() else {
            return Err(LinkError::Refused("runner has no machine identity"));
        };
        if hex(&Sha256::digest(machine.as_bytes())) != self.expected.machine {
            return Err(LinkError::Refused(
                "runner machine is not the relay route's",
            ));
        }
        if self
            .expected
            .pin
            .as_ref()
            .is_some_and(|pin| pin.runner_id != hello.runner_id || pin.machine_id != machine)
        {
            return Err(LinkError::Refused("runner is not the paired runner"));
        }
        Ok(())
    }

    /// Frames one host frame after the Hello.
    ///
    /// # Errors
    /// Refuses before the Hello or a frame over the size limit.
    pub fn push(&mut self, frame: &HostFrame) -> Result<(), LinkError> {
        if self.hello.is_none() {
            return Err(LinkError::Refused("no runner hello"));
        }
        let bytes = frame::encode(frame).map_err(|_| LinkError::Refused("host frame too large"))?;
        self.output.extend_from_slice(&bytes);
        Ok(())
    }
}

/// What an answer is waiting for.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum Waiting {
    Request(String),
    Control(String),
    Renewal(u64),
}

/// One bound runner connection: a reader task routes each answer to the
/// call waiting for it. Nothing is replayed onto a new connection.
pub struct Link {
    session: RefCell<HostSession>,
    channel: Rc<dyn RunnerChannel>,
    waiters: RefCell<HashMap<Waiting, oneshot::Sender<RunnerFrame>>>,
    closed: Cell<bool>,
    next: Cell<u64>,
    prefix: String,
    hello: Hello,
}

/// A channel `Link::connect` opened and has not bound, closed when dropped.
struct Unbound(Option<Rc<dyn RunnerChannel>>);

impl Drop for Unbound {
    fn drop(&mut self) {
        if let Some(channel) = self.0.take() {
            channel.close();
        }
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.close();
    }
}

impl Link {
    /// Opens a channel, checks the runner's Hello and binds.
    ///
    /// # Errors
    /// Returns the failed step; the channel is closed. A caller that drops
    /// this future before it binds closes the channel too.
    pub async fn connect(host: &dyn RunnerHost, expected: Expected) -> Result<Rc<Self>, LinkError> {
        let channel = host.open().await.map_err(|error| {
            error.downcast_ref::<RunnerBusy>().map_or_else(
                || LinkError::Unavailable(error.to_string()),
                |busy| LinkError::Busy(busy.clone()),
            )
        })?;
        let mut unbound = Unbound(Some(Rc::clone(&channel)));
        let prefix = format!("{}.{}", expected.instance, host.nonce());
        let mut session = HostSession::new(expected);
        let handshake = async {
            channel
                .send(session.take_output())
                .map_err(|_| LinkError::Closed)?;
            loop {
                let Some(bytes) = channel.recv().await else {
                    return Err(LinkError::Closed);
                };
                let early = session.receive(&bytes)?;
                if session.hello().is_some() {
                    channel
                        .send(session.take_output())
                        .map_err(|_| LinkError::Closed)?;
                    return Ok(early);
                }
            }
        };
        // Nothing was sent to the runner before the bind: any failure here
        // is proven to have had no effect.
        let early =
            within(host, HELLO_WINDOW_MS, handshake)
                .await
                .map_err(|error| match error {
                    LinkError::Refused(_) | LinkError::ProtocolMismatch { .. } => error,
                    _ => LinkError::Unavailable(error.to_string()),
                })?;
        let hello = session.hello().cloned().ok_or(LinkError::Closed)?;
        unbound.0 = None;
        let link = Rc::new(Self {
            session: RefCell::new(session),
            channel,
            waiters: RefCell::new(HashMap::new()),
            closed: Cell::new(false),
            next: Cell::new(0),
            prefix,
            hello,
        });
        for frame in early {
            link.route(frame);
        }
        // Waiting for the next frame must not keep the last link alive.
        host.spawn(Box::pin(Self::read(
            Rc::downgrade(&link),
            Rc::clone(&link.channel),
        )));
        Ok(link)
    }

    /// The runner's verified Hello.
    #[must_use]
    pub const fn hello(&self) -> &Hello {
        &self.hello
    }

    /// Whether the connection is gone.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.get()
    }

    /// A request or control ID unique for this connection.
    #[must_use]
    pub fn next_id(&self) -> String {
        let next = self.next.get() + 1;
        self.next.set(next);
        format!("{}.{next}", self.prefix)
    }

    /// A nonce unique for this connection.
    #[must_use]
    pub fn next_nonce(&self) -> u64 {
        let next = self.next.get() + 1;
        self.next.set(next);
        next
    }

    /// Waits for the raw answer, forwarding cancellation and yields without
    /// restarting the deadline. Keyed callers record it before acknowledging.
    pub(super) async fn rpc(
        &self,
        host: &dyn RunnerHost,
        request: Request,
        call: Option<&RunnerCall>,
    ) -> Result<RunnerFrame, LinkError> {
        let window = request.deadline_ms.unwrap_or(EFFECT_WINDOW_MS);
        self.exchange_call(host, HostFrame::Request(request), window, call)
            .await
    }

    async fn forward_signals(
        &self,
        call: &RunnerCall,
        request_id: &str,
        answer: impl Future<Output = Result<RunnerFrame, LinkError>>,
    ) -> Result<RunnerFrame, LinkError> {
        let mut exchange = pin!(answer);
        let mut cancelled = false;
        let mut watching = true;
        let mut preempt = call.preempt().clone();
        while watching || !cancelled {
            // Drop both signal futures before borrowing the new yield value.
            let cancel = {
                let cancel = pin!(async {
                    if cancelled {
                        std::future::pending::<()>().await;
                    }
                    call.cancellation().cancelled().await;
                });
                let listen = watching;
                let changed = pin!(async {
                    if !listen {
                        std::future::pending::<()>().await;
                    }
                    preempt.changed().await
                });
                match select(exchange.as_mut(), select(cancel, changed)).await {
                    Either::Left((answer, _)) => return answer,
                    Either::Right((Either::Left(_), _)) => true,
                    Either::Right((Either::Right((Ok(()), _)), _)) => false,
                    Either::Right((Either::Right((Err(_), _)), _)) => {
                        watching = false;
                        continue;
                    }
                }
            };
            let request_id = request_id.to_owned();
            let frame = if cancel {
                cancelled = true;
                HostFrame::Cancel { request_id }
            } else {
                HostFrame::Preempt {
                    request_id,
                    value: encode_preempt(*preempt.borrow_and_update()),
                }
            };
            let _ = self.send(&frame);
        }
        exchange.await
    }

    /// Sends `frame` and waits for the answer that names it.
    ///
    /// # Errors
    /// Returns a closed or timed-out connection.
    pub async fn exchange(
        &self,
        host: &dyn RunnerHost,
        frame: HostFrame,
        window_ms: u64,
    ) -> Result<RunnerFrame, LinkError> {
        self.exchange_call(host, frame, window_ms, None).await
    }

    async fn exchange_call(
        &self,
        host: &dyn RunnerHost,
        frame: HostFrame,
        window_ms: u64,
        call: Option<&RunnerCall>,
    ) -> Result<RunnerFrame, LinkError> {
        let key = match &frame {
            HostFrame::Request(request) => Waiting::Request(request.request_id.clone()),
            HostFrame::TransferOwner(transfer) => Waiting::Control(transfer.control_id.clone()),
            HostFrame::RenewOwnerLease { nonce } => Waiting::Renewal(*nonce),
            HostFrame::Lines { request_id } | HostFrame::JobTerminals { request_id, .. } => {
                Waiting::Request(request_id.clone())
            }
            _ => return Err(LinkError::Refused("frame has no answer")),
        };
        // Calls run side by side: a request waits for the queue to take a
        // whole frame instead of failing the channel. Nothing is awaited
        // between the wait and the send.
        let answer = within(host, window_ms, async {
            if let (Some(call), Waiting::Request(id)) = (call, &key) {
                let token = call.cancellation();
                if token.is_cancelled()
                    || matches!(
                        select(pin!(token.cancelled()), self.channel.writable()).await,
                        Either::Left(_)
                    )
                    || token.is_cancelled()
                {
                    // A durable claim can settle as unseen without replay: no
                    // request crossed the send boundary and the key is local.
                    return Ok(RunnerFrame::NotSeen {
                        request_id: id.clone(),
                    });
                }
            } else {
                self.channel.writable().await;
            }
            let (sender, receiver) = oneshot::channel();
            self.waiters.borrow_mut().insert(key.clone(), sender);
            self.send(&frame)?;
            let answer = async { receiver.await.map_err(|_| LinkError::Closed) };
            match (call, &key) {
                (Some(call), Waiting::Request(id)) => self.forward_signals(call, id, answer).await,
                _ => answer.await,
            }
        })
        .await;
        self.waiters.borrow_mut().remove(&key);
        answer
    }

    /// Sends one frame that has no answer.
    ///
    /// # Errors
    /// Returns a closed connection.
    pub fn send(&self, frame: &HostFrame) -> Result<(), LinkError> {
        if self.closed.get() {
            return Err(LinkError::Closed);
        }
        let bytes = {
            let mut session = self.session.borrow_mut();
            session.push(frame)?;
            session.take_output()
        };
        if self.channel.send(bytes).is_err() {
            self.close();
            return Err(LinkError::Closed);
        }
        Ok(())
    }

    /// Closes the connection; waiting calls see it closed.
    pub fn close(&self) {
        if !self.closed.replace(true) {
            self.channel.close();
        }
        self.waiters.borrow_mut().clear();
    }

    async fn read(reader: Weak<Self>, channel: Rc<dyn RunnerChannel>) {
        while let Some(bytes) = channel.recv().await {
            let Some(link) = reader.upgrade().filter(|link| !link.is_closed()) else {
                return;
            };
            let frames = link.session.borrow_mut().receive(&bytes);
            match frames {
                Ok(frames) => {
                    for frame in frames {
                        link.route(frame);
                    }
                }
                Err(_) => break,
            }
        }
        if let Some(link) = reader.upgrade() {
            link.close();
        }
    }

    fn route(&self, frame: RunnerFrame) {
        let key = match &frame {
            RunnerFrame::Result { request_id, .. }
            | RunnerFrame::Error { request_id, .. }
            | RunnerFrame::NotSeen { request_id }
            | RunnerFrame::StaleRequest { request_id }
            | RunnerFrame::Spent { request_id }
            | RunnerFrame::Expired { request_id }
            | RunnerFrame::Lines { request_id, .. }
            | RunnerFrame::JobTerminals { request_id, .. }
            | RunnerFrame::Refused {
                request_id: Some(request_id),
                ..
            }
            | RunnerFrame::StaleOwner {
                request_id: Some(request_id),
                ..
            } => Waiting::Request(request_id.clone()),
            RunnerFrame::TransferAccepted { control_id, .. }
            | RunnerFrame::TransferRefused { control_id, .. }
            | RunnerFrame::StaleOwner {
                control_id: Some(control_id),
                ..
            } => Waiting::Control(control_id.clone()),
            RunnerFrame::OwnerLeaseRenewed { nonce, .. } => Waiting::Renewal(*nonce),
            // The same key is still running; its answer names the request later.
            _ => return,
        };
        if let Some(waiter) = self.waiters.borrow_mut().remove(&key) {
            let _ = waiter.send(frame);
        }
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
