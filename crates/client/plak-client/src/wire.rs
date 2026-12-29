//! Protocol 14 as the client speaks it, with no socket and no timer:
//! [`Exchange`] turns requests into messages and messages into answers and
//! frames. Whoever owns the socket sends what it returns, hands it every
//! message, and calls [`Exchange::ping`] on its own clock.

use std::collections::HashMap;
use std::time::Duration;

use plakd_wire_types::v14::{self, HostFrame, HostFrameV14};
use plakd_wire_types::views::transcript::TranscriptScope;
use plakd_wire_types::wire::{self, BlobChunk, Hello, LifecycleReason, Welcome, WireError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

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
        name(&self.0, "refusal")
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

    /// Whether the host holds the message or the new session and has no
    /// verdict on it yet, which is no refusal.
    pub fn pending(&self) -> bool {
        match &self.0 {
            v14::RequestRefusal::Draft(refusal) => {
                matches!(refusal, v14::RequestRefusalV14::CreationPending)
            }
            v14::RequestRefusal::Shared(shared) => {
                matches!(shared.as_inner(), wire::RequestRefusal::DraftPending { .. })
            }
        }
    }

    /// Whether the queued message it names has changed or is gone.
    pub fn outdated(&self) -> bool {
        matches!(
            &self.0,
            v14::RequestRefusal::Draft(v14::RequestRefusalV14::QueueItemChanged)
        )
    }

    /// Whether what it asked for may have happened.
    pub fn unknown(&self) -> bool {
        matches!(
            &self.0,
            v14::RequestRefusal::Shared(shared)
                if matches!(shared.as_inner(), wire::RequestRefusal::SessionUnavailable { detail }
                    if detail == wire::OUTCOME_UNKNOWN)
        )
    }

    /// Whether the host holds the request's ID for one that differs. That one
    /// may have been done or refused.
    pub fn bound(&self) -> bool {
        matches!(
            &self.0,
            v14::RequestRefusal::Shared(shared)
                if matches!(shared.as_inner(), wire::RequestRefusal::Malformed { detail }
                    if detail == wire::REQUEST_ID_BOUND)
        )
    }

    fn fields(&self) -> serde_json::Map<String, Value> {
        match serde_json::to_value(&self.0) {
            Ok(Value::Object(fields)) => fields,
            _ => serde_json::Map::new(),
        }
    }
}

/// A JSON value as short text: a string bare, an object by its tag.
fn compact(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(fields) => {
            let tag = ["reason", "kind", "status", "phase"]
                .iter()
                .find_map(|key| fields.get(*key).and_then(Value::as_str));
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
    /// Anything else.
    Event(Event),
}

/// A message that answers no request.
#[derive(Clone, Debug)]
pub enum Event {
    /// A frame, for [`crate::View::apply`].
    Frame(HostFrame),
    /// A message this client cannot read, for [`crate::View::skipped`]. The
    /// connection goes on. A newer host may have sent it, so tell the user
    /// that the client may need an update.
    Skipped(Skipped),
}

/// What is known of a message that did not decode: nothing it said.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Skipped {
    /// The frame's name, such as `snapshot`, or `unknown` for one that is no
    /// frame name; `None` when the message has none to read.
    pub kind: Option<String>,
    /// The attachment it was for.
    pub attachment: Option<u64>,
    /// The transcript it was of.
    pub scope: Option<TranscriptScope>,
    /// The request it belongs to: an older page names one.
    pub id: Option<u64>,
    /// Why it did not decode.
    pub problem: String,
}

/// The fields of an undecodable message that [`Skipped`] reports.
#[derive(Default, Deserialize)]
#[serde(default)]
struct Head {
    frame: Value,
    attachment: Value,
    scope: Value,
    id: Value,
}

/// One connection's handshake, request numbers, waiting answers and pings.
/// `W` is what a request leaves to be found by its answer. Dropping the
/// exchange when the connection ends drops every `W` still waiting. An error
/// from [`Exchange::ping`] or [`Exchange::receive`] ends the connection.
/// Whoever owns the clock gives up a request after [`REQUEST_WAIT`] with
/// [`Exchange::cancel`].
#[derive(Debug)]
pub struct Exchange<W> {
    welcomed: bool,
    last_id: u64,
    waiting: HashMap<u64, W>,
    /// Whether anything arrived since the last ping.
    heard: bool,
}

impl<W> Exchange<W> {
    /// A new exchange and its first message, the Hello, which names the
    /// optional functions the client supports.
    pub fn open(binary_id: &str, caps: &[&str]) -> Result<(Self, String)> {
        let hello = message(&wire::ClientFrame::Hello(Hello {
            proto: v14::WIRE_VERSION,
            binary_id: binary_id.to_owned(),
            caps: caps.iter().map(|&cap| cap.to_owned()).collect(),
        }))?;
        let exchange = Self {
            welcomed: false,
            last_id: 0,
            waiting: HashMap::new(),
            heard: true,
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

    /// The number and message of a request, whose answer finds `waiter`.
    pub fn request(&mut self, op: v14::Op, waiter: W) -> Result<(u64, String)> {
        let (id, request) = self.number(op)?;
        self.waiting.insert(id, waiter);
        Ok((id, request))
    }

    /// Gives up the requests that `gone` picks by number or by waiter. An
    /// answer that still comes is ignored.
    pub fn cancel(&mut self, gone: impl Fn(u64, &W) -> bool) {
        self.waiting.retain(|id, waiter| !gone(*id, waiter));
    }

    /// Whether a request still waits for its answer.
    pub fn waiting(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The next keepalive ping, due every [`PING_INTERVAL`]. When nothing at
    /// all arrived since the last one, its answer included, the host is gone.
    pub fn ping(&mut self) -> Result<String> {
        if !self.heard {
            return Err(Error::Closed("the host stopped answering pings".into()));
        }
        let (_, ping) = self.number(op(wire::Op::Ping)?)?;
        self.heard = false;
        Ok(ping)
    }

    /// Reads one message; `None` when nobody waits for it: a ping's answer,
    /// or one to a request given up. Before the welcome, a message that does
    /// not decode is an error.
    pub fn receive(&mut self, text: &str) -> Result<Option<Received<W>>> {
        self.heard = true;
        let frame: HostFrame = match wire::decode_line(text) {
            Ok(frame) => frame,
            Err(error) if self.welcomed => return Ok(self.unreadable(text, error)),
            Err(error) => return Err(Error::Decode(error.into())),
        };
        if !self.welcomed {
            return self.welcome(frame).map(Some);
        }
        Ok(match frame {
            HostFrame::Draft(draft) => match *draft {
                HostFrameV14::Response { id, outcome } => self
                    .waiting
                    .remove(&id)
                    .map(|waiter| Received::Answer(waiter, answer(outcome))),
                other => Some(Received::Event(Event::Frame(HostFrame::Draft(Box::new(
                    other,
                ))))),
            },
            HostFrame::Shared(shared) if matches!(shared.as_inner(), wire::HostFrame::Bye) => {
                return Err(Error::Closed("the host said bye".into()));
            }
            shared @ HostFrame::Shared(_) => Some(Received::Event(Event::Frame(shared))),
        })
    }

    /// An unreadable answer fails the request it is for; anything else is
    /// skipped.
    fn unreadable(&mut self, text: &str, error: WireError) -> Option<Received<W>> {
        // A list would fill the fields by position, with whatever it holds.
        let head: Head = if text.trim_start().starts_with('{') {
            serde_json::from_str(text).unwrap_or_default()
        } else {
            Head::default()
        };
        let named = |name: &str| {
            name.len() <= 32
                && (name.bytes()).all(|b| matches!(b, b'_' | b'a'..=b'z' | b'0'..=b'9'))
        };
        let kind =
            (head.frame.as_str()).map(|name| if named(name) { name } else { "unknown" }.to_owned());
        let id = head.id.as_u64();
        if let (Some("response"), Some(id)) = (kind.as_deref(), id) {
            let waiter = self.waiting.remove(&id)?;
            return Some(Received::Answer(waiter, Err(Error::Decode(error.into()))));
        }
        Some(Received::Event(Event::Skipped(Skipped {
            kind,
            attachment: head.attachment.as_u64(),
            scope: serde_json::from_value(head.scope).ok(),
            id,
            problem: error.to_string(),
        })))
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
            other => Err(Error::Protocol(format!(
                "expected welcome, got {}",
                name(&other, "frame")
            ))),
        }
    }
}

pub(crate) fn unexpected(operation: &str, answer: &Answer) -> Error {
    let answer = match answer {
        Answer::V14(answer) => name(answer, "answer"),
        Answer::Wire(answer) => name(answer, "answer"),
    };
    Error::Protocol(format!("unexpected answer to {operation}: {answer}"))
}

/// The wire name of a frame, answer or refusal, which `tag` holds: an error
/// names what came and never quotes it.
fn name(value: &impl Serialize, tag: &str) -> String {
    let value = serde_json::to_value(value).unwrap_or_default();
    value[tag].as_str().unwrap_or("unknown").to_owned()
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
        let (mut exchange, hello) = Exchange::open("me", &["one"]).unwrap();
        let hello: Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(
            hello,
            json!({"frame": "hello", "proto": 14, "binary_id": "me", "caps": ["one"]})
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
            let (mut exchange, _) = Exchange::<()>::open("me", &[]).unwrap();
            let error = exchange.receive(first).unwrap_err();
            assert_eq!(matches!(error, Error::Handshake(_)), handshake, "{error:?}");
        }
    }

    #[test]
    fn answers_find_their_requests_in_any_order() {
        let mut exchange = open();
        let mut ask = |waiter| {
            let request = exchange.request(op(wire::Op::Ping).unwrap(), waiter);
            let (id, request) = request.unwrap();
            let request: Value = serde_json::from_str(&request).unwrap();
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
            Ok(Some(Received::Event(Event::Frame(HostFrame::Shared(_)))))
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
    fn a_ping_ends_the_connection_only_if_nothing_arrived_since_the_last() {
        let stale = pong(1);
        for arrived in [
            stale.as_str(),
            r#"{"frame":"detached","attachment":1}"#,
            r#"{"frame":"news"}"#,
            "not JSON",
        ] {
            let mut exchange = open();
            for _ in 0..2 {
                let ping: Value = serde_json::from_str(&exchange.ping().unwrap()).unwrap();
                assert_eq!(ping["op"], json!({"op":"ping"}));
                assert!(!exchange.waiting());
                exchange.receive(arrived).unwrap();
            }
            exchange.ping().unwrap();
            assert!(
                matches!(exchange.ping(), Err(Error::Closed(_))),
                "{arrived}"
            );
        }
    }

    fn ask(exchange: &mut Exchange<&'static str>, waiter: &'static str) -> u64 {
        let ping = op(wire::Op::Ping).unwrap();
        exchange.request(ping, waiter).unwrap().0
    }

    #[test]
    fn an_unreadable_answer_fails_only_the_request_it_is_for() {
        let mut exchange = open();
        let (first, second) = (ask(&mut exchange, "first"), ask(&mut exchange, "second"));
        let unreadable = json!({"frame":"response","id":first,"outcome":{"ok":{"answer":"new"}}});
        let unreadable = unreadable.to_string();
        assert!(matches!(
            exchange.receive(&unreadable),
            Ok(Some(Received::Answer("first", Err(Error::Decode(_)))))
        ));
        // Nobody waits for it any more.
        assert!(matches!(exchange.receive(&unreadable), Ok(None)));
        assert!(matches!(
            exchange.receive(&pong(second)),
            Ok(Some(Received::Answer("second", Ok(_))))
        ));
    }

    #[test]
    fn an_unreadable_message_is_skipped_and_reported_without_its_contents() {
        let mut exchange = open();
        let long = "secret".repeat(9);
        for (message, kind, attachment, id) in [
            (
                json!({"frame":"snapshot","attachment":3,"scope":"root","secret":"secret"}),
                Some("snapshot"),
                Some(3),
                None,
            ),
            (
                json!({"frame":"history_page","attachment":"secret","id":4,"items":["secret"]}),
                Some("history_page"),
                None,
                Some(4),
            ),
            (json!({"frame":"notice_v2"}), Some("notice_v2"), None, None),
            (json!({"frame":"The secret"}), Some("unknown"), None, None),
            (json!({"frame":long}), Some("unknown"), None, None),
            (json!({"frame":{"secret":1}}), None, None, None),
            (json!(["secret"]), None, None, None),
        ] {
            let Ok(Some(Received::Event(Event::Skipped(skipped)))) =
                exchange.receive(&message.to_string())
            else {
                panic!("{message} was not skipped");
            };
            assert_eq!(
                (skipped.kind.as_deref(), skipped.attachment, skipped.id),
                (kind, attachment, id)
            );
            let scope = message.get("scope").map(|_| TranscriptScope::Root);
            assert_eq!(skipped.scope, scope);
            assert_ne!(skipped.problem, "");
            assert!(!format!("{skipped:?}").contains("secret"), "{skipped:?}");
        }
        assert!(matches!(
            exchange.receive(r#"{"frame":"snapshot","text":"secret"#),
            Ok(Some(Received::Event(Event::Skipped(skipped))))
                if skipped.kind.is_none() && !skipped.problem.contains("secret")
        ));
        // Before the welcome it still ends the attempt.
        let (mut exchange, _) = Exchange::<()>::open("me", &[]).unwrap();
        assert!(matches!(
            exchange.receive(r#"{"frame":"news"}"#),
            Err(Error::Decode(_))
        ));
    }

    #[test]
    fn a_request_given_up_leaves_and_its_late_answer_is_ignored() {
        let mut exchange = open();
        let ids = ["first", "second", "third"].map(|waiter| ask(&mut exchange, waiter));
        exchange.cancel(|id, _| id == ids[0]);
        exchange.cancel(|_, waiter| *waiter == "second");
        for id in &ids[..2] {
            assert!(matches!(exchange.receive(&pong(*id)), Ok(None)));
        }
        assert!(exchange.waiting());
        exchange.cancel(|id, _| id == ids[2]);
        assert!(!exchange.waiting());
    }

    #[test]
    fn an_error_names_what_came_and_never_quotes_it() {
        let answer = v14::AnswerV14::TranscriptRow {
            row: serde_json::from_value(json!({"anchor":1,"lane":"runtime","ordinal":0})).unwrap(),
            offset: 0,
            end: 6,
            text: "secret".into(),
            last: true,
        };
        let error = unexpected("attach", &Answer::V14(answer)).to_string();
        assert!(
            error.ends_with("unexpected answer to attach: transcript_row"),
            "{error}"
        );
        let (mut exchange, _) = Exchange::<()>::open("me", &[]).unwrap();
        let first =
            r#"{"frame":"moved","attachment":1,"node":{"tree_id":"secret","agent_id":"a"}}"#;
        let error = exchange.receive(first).unwrap_err().to_string();
        assert!(error.ends_with("expected welcome, got moved"), "{error}");
    }
}
