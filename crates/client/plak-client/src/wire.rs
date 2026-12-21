//! One authenticated wire protocol 14 connection.
//!
//! The connection is driven by its caller: [`Connection::request`] sends a
//! request and reads until its answer, keeping every other frame for
//! [`Connection::next`]. While a read waits, a `ping` request goes out every
//! 20 seconds, as the web client sends it. A ping still unanswered at the
//! next tick closes the connection, and no request waits longer than
//! [`REQUEST_WAIT`] for its answer.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14};
use plakd_wire_types::wire::{self, BlobChunk, Hello, LifecycleReason, Welcome};
use serde::Serialize;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::transport::{self, Stream};
use crate::{Error, Host, Result};

/// The interval between keepalive pings.
const PING_INTERVAL: Duration = Duration::from_secs(20);
/// The host waits 10 seconds for Hello; the client waits as long for Welcome.
const WELCOME_WAIT: Duration = Duration::from_secs(10);
/// The longest a request waits for its answer.
const REQUEST_WAIT: Duration = Duration::from_secs(60);

/// An admitted request's answer.
#[derive(Clone, Debug)]
pub enum Answer {
    /// An answer protocol 14 replaced.
    V14(v14::AnswerV14),
    /// An answer protocol 14 shares with the common wire.
    Wire(wire::Answer),
}

/// A request refusal as the host sent it.
#[derive(Clone, Debug)]
pub struct Refusal(pub v14::RequestRefusal);

impl Refusal {
    /// The refusal's wire name, such as `session_lifecycle_refused`.
    pub fn name(&self) -> String {
        self.fields()
            .get("refusal")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("refused")
            .to_owned()
    }

    /// Whether the host refused because the session is busy.
    pub fn busy(&self) -> bool {
        matches!(
            &self.0,
            v14::RequestRefusal::Shared(shared) if matches!(
                shared.as_inner(),
                wire::RequestRefusal::SessionLifecycleRefused {
                    reason: LifecycleReason::Busy { .. },
                    ..
                }
            )
        )
    }

    fn fields(&self) -> serde_json::Map<String, serde_json::Value> {
        match serde_json::to_value(&self.0) {
            Ok(serde_json::Value::Object(fields)) => fields,
            _ => serde_json::Map::new(),
        }
    }
}

/// A JSON value as short text: a string bare, an object by its tag.
fn compact(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Object(fields) => {
            let tag = ["reason", "kind", "status", "phase"]
                .iter()
                .find_map(|key| fields.get(*key).and_then(serde_json::Value::as_str));
            tag.map_or_else(|| value.to_string(), str::to_owned)
        }
        other => other.to_string(),
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = self
            .fields()
            .iter()
            .filter(|(key, _)| key.as_str() != "refusal")
            .map(|(key, value)| format!("{key}={}", compact(value)))
            .collect::<Vec<_>>()
            .join(" ");
        if detail.is_empty() {
            formatter.write_str(&self.name())
        } else {
            write!(formatter, "{} ({detail})", self.name())
        }
    }
}

/// A protocol 14 request from a common wire operation.
pub(crate) fn op(op: wire::Op) -> Result<v14::Op> {
    let value = serde_json::to_value(op).map_err(|error| Error::Decode(error.into()))?;
    serde_json::from_value(value).map_err(|error| Error::Decode(error.into()))
}

/// One open connection.
pub struct Connection {
    socket: WebSocketStream<Stream>,
    welcome: Welcome,
    host: Host,
    binary_id: String,
    next_id: u64,
    backlog: VecDeque<HostFrame>,
    keepalive: tokio::time::Interval,
    pings: Vec<u64>,
}

impl Connection {
    /// Opens `/wire`, sends Hello and waits for Welcome.
    pub async fn open(host: &Host, binary_id: &str) -> Result<Self> {
        let socket = transport::websocket(host).await?;
        let start = tokio::time::Instant::now() + PING_INTERVAL;
        let mut keepalive = tokio::time::interval_at(start, PING_INTERVAL);
        keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut connection = Self {
            socket,
            welcome: Welcome {
                extension: None,
                proto: 0,
                binary_id: String::new(),
                host_generation: 0,
                state_key: String::new(),
                caps: Vec::new(),
                session: None,
            },
            host: host.clone(),
            binary_id: binary_id.to_owned(),
            next_id: 0,
            backlog: VecDeque::new(),
            keepalive,
            pings: Vec::new(),
        };
        connection
            .send(&wire::ClientFrame::Hello(Hello {
                proto: v14::WIRE_VERSION,
                binary_id: binary_id.to_owned(),
                caps: Vec::new(),
            }))
            .await?;
        let first = tokio::time::timeout(WELCOME_WAIT, connection.read())
            .await
            .map_err(|_| Error::Handshake("no welcome within 10 seconds".into()))??;
        match first {
            HostFrame::Shared(frame) => match frame.into_inner() {
                wire::HostFrame::Welcome(welcome) => connection.welcome = welcome,
                wire::HostFrame::Refused(refusal) => {
                    return Err(Error::Handshake(
                        serde_json::to_string(&refusal).unwrap_or_default(),
                    ));
                }
                other => return Err(Error::Protocol(format!("expected welcome, got {other:?}"))),
            },
            HostFrame::Draft(_) => return Err(Error::Protocol("expected welcome".into())),
        }
        Ok(connection)
    }

    /// The host's Welcome.
    pub fn welcome(&self) -> &Welcome {
        &self.welcome
    }

    /// The build ID this client sent in Hello.
    pub(crate) fn binary_id(&self) -> &str {
        &self.binary_id
    }

    /// The host this connection reached.
    pub fn host(&self) -> &Host {
        &self.host
    }

    async fn send<T: Serialize>(&mut self, frame: &T) -> Result<()> {
        let text = wire::encode_line(frame).map_err(|error| Error::Decode(error.into()))?;
        self.socket
            .send(Message::text(text.trim_end().to_owned()))
            .await
            .map_err(Error::Socket)
    }

    /// Sends a request without waiting; returns its id.
    pub(crate) async fn send_request(&mut self, op: v14::Op) -> Result<u64> {
        self.next_id += 1;
        let id = self.next_id;
        self.send(&v14::ClientFrame::Draft(v14::ClientFrameV14::Request {
            id,
            op: Box::new(op),
        }))
        .await?;
        Ok(id)
    }

    /// Sends one blob part, before the request that names it.
    pub(crate) async fn send_blob(&mut self, chunk: BlobChunk) -> Result<()> {
        self.send(&wire::ClientFrame::Blob(chunk)).await
    }

    /// Sends a request and waits for its answer.
    pub async fn request(&mut self, op: v14::Op) -> Result<Answer> {
        let id = self.send_request(op).await?;
        self.answer(id).await
    }

    /// [`Connection::request`] for a common wire operation.
    pub async fn call(&mut self, operation: wire::Op) -> Result<Answer> {
        self.request(op(operation)?).await
    }

    /// Waits up to [`REQUEST_WAIT`] for the answer to request `id`, keeping
    /// other frames. A request left unanswered closes the connection: its
    /// answer can no longer be told apart from a later one.
    pub(crate) async fn answer(&mut self, id: u64) -> Result<Answer> {
        let answered = |frame: &HostFrame| {
            matches!(frame, HostFrame::Draft(draft)
                if matches!(**draft, HostFrameV14::Response { id: answered, .. } if answered == id))
        };
        let frame = if let Some(at) = self.backlog.iter().position(answered) {
            self.backlog.remove(at)
        } else {
            let wait = async {
                loop {
                    let frame = self.read().await?;
                    if answered(&frame) {
                        return Ok(frame);
                    }
                    self.backlog.push_back(frame);
                }
            };
            Some(
                tokio::time::timeout(REQUEST_WAIT, wait)
                    .await
                    .map_err(|_| {
                        Error::Closed("timed out waiting for the host's answer".into())
                    })??,
            )
        };
        let Some(HostFrame::Draft(draft)) = frame else {
            return Err(Error::Protocol("lost an answer".into()));
        };
        let HostFrameV14::Response { outcome, .. } = *draft else {
            return Err(Error::Protocol("lost an answer".into()));
        };
        match outcome {
            v14::Outcome::Ok(answer) => Ok(match *answer {
                v14::Answer::Draft(answer) => Answer::V14(answer),
                v14::Answer::Shared(answer) => Answer::Wire(answer.into_inner()),
            }),
            v14::Outcome::Refused(refusal) => Err(Error::Refused(Refusal(*refusal))),
        }
    }

    /// The next frame that is not an answer this connection consumed.
    pub async fn next(&mut self) -> Result<HostFrame> {
        if let Some(frame) = self.backlog.pop_front() {
            return Ok(frame);
        }
        self.read().await
    }

    async fn read(&mut self) -> Result<HostFrame> {
        loop {
            let message = tokio::select! {
                _ = self.keepalive.tick() => {
                    if !self.pings.is_empty() {
                        return Err(Error::Closed("the host stopped answering pings".into()));
                    }
                    let id = self.send_request(op(wire::Op::Ping)?).await?;
                    self.pings.push(id);
                    continue;
                }
                message = self.socket.next() => message,
            };
            let text = match message {
                None => return Err(Error::Closed("the host closed the socket".into())),
                Some(Err(error)) => return Err(Error::Socket(error)),
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(frame))) => {
                    return Err(Error::Closed(frame.map_or_else(
                        || "the host closed the socket".into(),
                        |frame| format!("{} {}", u16::from(frame.code), frame.reason),
                    )));
                }
                Some(Ok(_)) => continue,
            };
            let frame: HostFrame =
                wire::decode_line(&text).map_err(|error| Error::Decode(error.into()))?;
            match &frame {
                HostFrame::Draft(draft) => {
                    if let HostFrameV14::Response { id, .. } = **draft
                        && let Some(at) = self.pings.iter().position(|ping| *ping == id)
                    {
                        self.pings.swap_remove(at);
                        continue;
                    }
                }
                HostFrame::Shared(shared) => {
                    if matches!(shared.as_inner(), wire::HostFrame::Bye) {
                        return Err(Error::Closed("the host said bye".into()));
                    }
                }
            }
            return Ok(frame);
        }
    }
}
