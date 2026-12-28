//! Protocol 14 as the client speaks it, with no socket and no timer:
//! [`Exchange`] turns requests into messages and messages into answers and
//! frames. Whoever owns the socket sends what it returns, hands it every
//! message, and calls [`Exchange::ping`] on its own clock.

use std::collections::HashMap;
use std::time::Duration;

use plakd_wire_types::v14::{self, HostFrame, HostFrameV14};
use plakd_wire_types::wire::{self, BlobChunk, Hello, LifecycleReason, Welcome};
use serde::Serialize;

use crate::{Error, Result};

/// The interval between keepalive pings.
pub const PING_INTERVAL: Duration = Duration::from_secs(20);
/// The host waits 10 seconds for Hello; the client waits as long for Welcome.
pub const WELCOME_WAIT: Duration = Duration::from_secs(10);
/// The longest a request waits for its answer.
pub const REQUEST_WAIT: Duration = Duration::from_secs(60);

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
pub fn op(op: wire::Op) -> Result<v14::Op> {
    let value = serde_json::to_value(op).map_err(|error| Error::Decode(error.into()))?;
    serde_json::from_value(value).map_err(|error| Error::Decode(error.into()))
}

/// `frame` as one socket message.
fn message<T: Serialize>(frame: &T) -> Result<String> {
    let mut line = wire::encode_line(frame).map_err(|error| Error::Decode(error.into()))?;
    line.truncate(line.trim_end().len());
    Ok(line)
}

/// The message for one blob part, sent before the request that names it.
pub fn blob(chunk: BlobChunk) -> Result<String> {
    message(&wire::ClientFrame::Blob(chunk))
}

/// What a message from the host was.
#[derive(Debug)]
pub enum Received<W> {
    /// The host took the Hello; requests may follow.
    Welcome(Welcome),
    /// The answer to the request that `W` waits for.
    Answer(W, Result<Answer>),
    /// Any other frame.
    Frame(HostFrame),
}

/// One connection's handshake, request numbers, waiting answers and pings.
/// `W` is what a request leaves to be found by its answer. Dropping the
/// exchange when the connection ends drops every `W` still waiting. An error
/// from [`Exchange::ping`] or [`Exchange::receive`] ends the connection.
#[derive(Debug)]
pub struct Exchange<W> {
    welcomed: bool,
    last_id: u64,
    waiting: HashMap<u64, W>,
    /// The ping still unanswered.
    ping: Option<u64>,
}

impl<W> Exchange<W> {
    /// A new exchange and its first message, the Hello.
    pub fn open(binary_id: &str) -> Result<(Self, String)> {
        let hello = message(&wire::ClientFrame::Hello(Hello {
            proto: v14::WIRE_VERSION,
            binary_id: binary_id.to_owned(),
            caps: Vec::new(),
        }))?;
        let exchange = Self {
            welcomed: false,
            last_id: 0,
            waiting: HashMap::new(),
            ping: None,
        };
        Ok((exchange, hello))
    }

    /// `op` as the next request: its number and message.
    fn number(&mut self, op: v14::Op) -> Result<(u64, String)> {
        let id = self.last_id + 1;
        let request = message(&v14::ClientFrame::Draft(v14::ClientFrameV14::Request {
            id,
            op: Box::new(op),
        }))?;
        self.last_id = id;
        Ok((id, request))
    }

    /// The message for a request, whose answer finds `waiter`.
    pub fn request(&mut self, op: v14::Op, waiter: W) -> Result<String> {
        let (id, request) = self.number(op)?;
        self.waiting.insert(id, waiter);
        Ok(request)
    }

    /// Whether a request still waits for its answer.
    pub fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The next keepalive ping, due every [`PING_INTERVAL`]. A ping still
    /// unanswered by then means the host is gone.
    pub fn ping(&mut self) -> Result<String> {
        if self.ping.is_some() {
            return Err(Error::Closed("the host stopped answering pings".into()));
        }
        let (id, ping) = self.number(op(wire::Op::Ping)?)?;
        self.ping = Some(id);
        Ok(ping)
    }

    /// Reads one message; `None` when it was only the exchange's own.
    pub fn receive(&mut self, text: &str) -> Result<Option<Received<W>>> {
        let frame: HostFrame =
            wire::decode_line(text).map_err(|error| Error::Decode(error.into()))?;
        if !self.welcomed {
            return self.welcome(frame).map(Some);
        }
        Ok(match frame {
            HostFrame::Draft(draft) => match *draft {
                HostFrameV14::Response { id, .. } if self.ping == Some(id) => {
                    self.ping = None;
                    None
                }
                HostFrameV14::Response { id, outcome } => self
                    .waiting
                    .remove(&id)
                    .map(|waiter| Received::Answer(waiter, answer(outcome))),
                other => Some(Received::Frame(HostFrame::Draft(Box::new(other)))),
            },
            HostFrame::Shared(shared) if matches!(shared.as_inner(), wire::HostFrame::Bye) => {
                return Err(Error::Closed("the host said bye".into()));
            }
            shared @ HostFrame::Shared(_) => Some(Received::Frame(shared)),
        })
    }

    fn welcome(&mut self, first: HostFrame) -> Result<Received<W>> {
        let HostFrame::Shared(first) = first else {
            return Err(Error::Protocol("expected welcome".into()));
        };
        match first.into_inner() {
            wire::HostFrame::Welcome(welcome) => {
                self.welcomed = true;
                Ok(Received::Welcome(welcome))
            }
            wire::HostFrame::Refused(refusal) => Err(Error::Handshake(
                serde_json::to_string(&refusal).unwrap_or_default(),
            )),
            wire::HostFrame::Bye => Err(Error::Closed("the host said bye".into())),
            other => Err(Error::Protocol(format!("expected welcome, got {other:?}"))),
        }
    }
}

pub(crate) fn unexpected(operation: &str, answer: &Answer) -> Error {
    Error::Protocol(format!("unexpected answer to {operation}: {answer:?}"))
}

fn answer(outcome: v14::Outcome) -> Result<Answer> {
    match outcome {
        v14::Outcome::Ok(answer) => Ok(match *answer {
            v14::Answer::Draft(answer) => Answer::V14(answer),
            v14::Answer::Shared(answer) => Answer::Wire(answer.into_inner()),
        }),
        v14::Outcome::Refused(refusal) => Err(Error::Refused(Refusal(*refusal))),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    const WELCOME: &str = r#"{"frame":"welcome","proto":14,"binary_id":"host","extension":null,
        "host_generation":1,"state_key":"k","caps":[]}"#;

    fn open() -> Exchange<&'static str> {
        let (mut exchange, hello) = Exchange::open("me").unwrap();
        let hello: Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(
            (&hello["frame"], &hello["proto"]),
            (&json!("hello"), &json!(14))
        );
        assert!(matches!(
            exchange.receive(WELCOME),
            Ok(Some(Received::Welcome(welcome))) if welcome.binary_id == "host"
        ));
        exchange
    }

    fn pong(id: u64) -> String {
        json!({"frame":"response","id":id,"outcome":{"ok":{"answer":"pong"}}}).to_string()
    }

    #[test]
    fn nothing_but_a_welcome_opens_the_exchange() {
        for (first, handshake) in [
            (
                r#"{"frame":"refused","kind":"version_mismatch","host":15,"client":14}"#,
                true,
            ),
            (r#"{"frame":"detached","attachment":1}"#, false),
            (&pong(1), false),
        ] {
            let (mut exchange, _) = Exchange::<()>::open("me").unwrap();
            let error = exchange.receive(first).unwrap_err();
            assert_eq!(matches!(error, Error::Handshake(_)), handshake, "{error:?}");
        }
    }

    #[test]
    fn answers_find_their_requests_in_any_order() {
        let mut exchange = open();
        let mut ask = |waiter| {
            let request = exchange.request(op(wire::Op::Ping).unwrap(), waiter);
            let request: Value = serde_json::from_str(&request.unwrap()).unwrap();
            let id = request["id"].as_u64().unwrap();
            assert_eq!(
                request,
                json!({"frame":"request","id":id,"op":{"op":"ping"}})
            );
            id
        };
        let (first, second) = (ask("first"), ask("second"));
        assert_ne!(first, second);
        assert!(matches!(
            exchange.receive(&pong(second)),
            Ok(Some(Received::Answer(
                "second",
                Ok(Answer::Wire(wire::Answer::Pong))
            )))
        ));
        assert!(matches!(
            exchange.receive(r#"{"frame":"detached","attachment":1}"#),
            Ok(Some(Received::Frame(HostFrame::Shared(_))))
        ));
        assert!(exchange.waiting());
        let refused = json!({"frame":"response","id":first,
            "outcome":{"refused":{"refusal":"unknown_session"}}});
        assert!(matches!(
            exchange.receive(&refused.to_string()),
            Ok(Some(Received::Answer("first", Err(Error::Refused(_)))))
        ));
        assert!(!exchange.waiting());
        // A repeated answer finds nobody.
        assert!(matches!(exchange.receive(&pong(second)), Ok(None)));
    }

    #[test]
    fn a_ping_must_be_answered_before_the_next() {
        let mut exchange = open();
        let sent = |ping: String| {
            let ping: Value = serde_json::from_str(&ping).unwrap();
            assert_eq!(ping["op"], json!({"op":"ping"}));
            ping["id"].as_u64().unwrap()
        };
        let id = sent(exchange.ping().unwrap());
        assert!(!exchange.waiting());
        assert!(matches!(exchange.receive(&pong(id)), Ok(None)));
        sent(exchange.ping().unwrap());
        // Other traffic does not stand in for the answer.
        exchange
            .receive(r#"{"frame":"detached","attachment":1}"#)
            .unwrap();
        assert!(matches!(exchange.ping(), Err(Error::Closed(_))));
    }
}
