//! One authenticated wire protocol 14 connection.
//!
//! The connection is driven by its caller: [`Connection::request`] sends a
//! request and reads until its answer, keeping every other frame for
//! [`Connection::next`]. While a read waits, a `ping` request goes out every
//! 20 seconds, as the web client sends it; its answer is consumed here.

use std::collections::VecDeque;
use std::time::Duration;

use futures_util::{SinkExt as _, StreamExt as _};
use plakd_wire_types::v14::{self, HostFrame, HostFrameV14};
use plakd_wire_types::wire::{self, BlobChunk, Hello, Welcome};
use serde::Serialize;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;

use crate::transport::{self, Stream};
use crate::{Error, Host, Result};

/// The interval between keepalive pings.
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// The host waits 10 seconds for Hello; the client waits as long for Welcome.
const WELCOME_WAIT: Duration = Duration::from_secs(10);

/// An admitted request's answer.
#[derive(Clone, Debug)]
pub enum Answer {
    /// An answer protocol 14 replaced.
    V14(v14::AnswerV14),
    /// An answer protocol 14 shares with the common wire.
    Wire(wire::Answer),
}

/// A request refusal: its wire name and the facts it carries.
#[derive(Clone, Debug)]
pub struct Refusal {
    /// The refusal's wire name, such as `session_lifecycle_refused`.
    pub name: String,
    /// Its other fields as compact `key=value` text.
    pub detail: String,
    /// The refusal as the host sent it.
    pub raw: serde_json::Value,
}

impl Refusal {
    fn new(refusal: &v14::RequestRefusal) -> Self {
        let raw = serde_json::to_value(refusal).unwrap_or_default();
        let name = raw
            .get("refusal")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("refused")
            .to_owned();
        let detail = raw
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(key, _)| key.as_str() != "refusal")
            .map(|(key, value)| format!("{key}={}", compact(value)))
            .collect::<Vec<_>>()
            .join(" ");
        Self { name, detail, raw }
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
        if self.detail.is_empty() {
            formatter.write_str(&self.name)
        } else {
            write!(formatter, "{} ({})", self.name, self.detail)
        }
    }
}

/// A protocol 14 request from a common wire operation; the attach that
/// protocol 14 replaced is refused.
pub fn op(op: wire::Op) -> Result<v14::Op> {
    let value = serde_json::to_value(op).map_err(|error| Error::Protocol(error.to_string()))?;
    serde_json::from_value(value).map_err(|error| Error::Protocol(error.to_string()))
}

/// One open connection.
pub struct Connection {
    socket: WebSocketStream<Stream>,
    welcome: Welcome,
    host: Host,
    binary_id: String,
    /// New connections a wait opened before this one.
    pub(crate) reconnects: u32,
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
            reconnects: 0,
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
    pub fn binary_id(&self) -> &str {
        &self.binary_id
    }

    /// The host this connection reached.
    pub fn host(&self) -> &Host {
        &self.host
    }

    async fn send<T: Serialize>(&mut self, frame: &T) -> Result<()> {
        let text = wire::encode_line(frame).map_err(|error| Error::Protocol(error.to_string()))?;
        self.socket
            .send(Message::text(text.trim_end().to_owned()))
            .await
            .map_err(|error| Error::Closed(error.to_string()))
    }

    /// Sends a request without waiting; returns its id.
    pub async fn send_request(&mut self, op: v14::Op) -> Result<u64> {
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
    pub async fn send_blob(&mut self, chunk: BlobChunk) -> Result<()> {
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

    /// Waits for the answer to request `id`, keeping other frames.
    pub async fn answer(&mut self, id: u64) -> Result<Answer> {
        let answered = |frame: &HostFrame| {
            matches!(frame, HostFrame::Draft(draft)
                if matches!(**draft, HostFrameV14::Response { id: answered, .. } if answered == id))
        };
        let frame = if let Some(at) = self.backlog.iter().position(answered) {
            self.backlog.remove(at)
        } else {
            loop {
                let frame = self.read().await?;
                if answered(&frame) {
                    break Some(frame);
                }
                self.backlog.push_back(frame);
            }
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
            v14::Outcome::Refused(refusal) => Err(Error::Refused(Refusal::new(&refusal))),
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
                    let id = self.send_request(op(wire::Op::Ping)?).await?;
                    self.pings.push(id);
                    continue;
                }
                message = self.socket.next() => message,
            };
            let text = match message {
                None => return Err(Error::Closed("the host closed the socket".into())),
                Some(Err(error)) => return Err(Error::Closed(error.to_string())),
                Some(Ok(Message::Text(text))) => text,
                Some(Ok(Message::Close(frame))) => {
                    return Err(Error::Closed(frame.map_or_else(
                        || "the host closed the socket".into(),
                        |frame| format!("{} {}", u16::from(frame.code), frame.reason),
                    )));
                }
                Some(Ok(_)) => continue,
            };
            // The socket's own liveness reply, not a frame.
            if text.as_str() == "pong" {
                continue;
            }
            let frame: HostFrame =
                wire::decode_line(&text).map_err(|error| Error::Protocol(error.to_string()))?;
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

    /// Says bye and closes the socket.
    pub async fn close(mut self) {
        let _ = self.send(&wire::ClientFrame::Bye).await;
        let _ = self.socket.close(None).await;
    }
}
