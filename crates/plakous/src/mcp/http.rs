//! The Streamable HTTP link over the portable [`HttpTransport`], so the same
//! client runs on native hosts and in `wasm32` Workers behind a fetch or
//! Service Binding transport.
//!
//! Every message is one `POST`: a `200` carries the JSON-RPC reply as
//! `application/json` (a single message or a batch) or as one
//! `text/event-stream` exchange, and a `202` acknowledges a notification.
//! No `GET` stream is opened. `Mcp-Session-Id` is echoed once the server
//! issues one, and `DELETE` ends the session. A session the server expired
//! (`404`) is dropped, and the client initializes a new one before its next
//! request.

use std::fmt;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt as _;
use plakous_model::{HttpRequest, HttpTransport, HttpTransportErrorKind};
use serde_json::Value;

use super::error::{McpError, McpErrorKind};
use super::protocol::{self, Incoming};

/// Largest response body one exchange may carry.
pub const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

const SESSION_ID: &str = "mcp-session-id";
const PROTOCOL_VERSION: &str = "mcp-protocol-version";
/// Headers the link owns; a definition may not set them.
const RESERVED: [&str; 7] = [
    "accept",
    "authorization",
    "content-length",
    "content-type",
    "host",
    SESSION_ID,
    PROTOCOL_VERSION,
];

/// One Streamable HTTP endpoint: its URL and request headers, with secret
/// header values resolved by the embedder (from env or a secret store).
#[derive(Clone)]
pub struct McpHttpEndpoint {
    url: String,
    headers: Vec<Header>,
}

#[derive(Clone)]
struct Header {
    name: String,
    value: String,
    secret: bool,
}

impl McpHttpEndpoint {
    /// An endpoint at `url`: `https://`, or `http://` to exactly `127.0.0.1`
    /// or `[::1]`, with no userinfo or fragment.
    ///
    /// # Errors
    ///
    /// Returns a definition error for any other URL.
    pub fn new(url: &str) -> Result<Self, McpError> {
        let invalid = |reason: &str| {
            McpError::new(McpErrorKind::Definition, format!("mcp server url {reason}"))
        };
        let (rest, plain) = if let Some(rest) = url.strip_prefix("https://") {
            (rest, false)
        } else if let Some(rest) = url.strip_prefix("http://") {
            (rest, true)
        } else {
            return Err(invalid("must be https://, or http:// to a loopback host"));
        };
        let authority = rest.split(['/', '?']).next().unwrap_or_default();
        if authority.is_empty() || url.chars().any(|ch| ch.is_whitespace() || ch.is_control()) {
            return Err(invalid("is not an absolute URL"));
        }
        if authority.contains('@') {
            return Err(invalid("cannot carry credentials"));
        }
        if url.contains('#') {
            return Err(invalid("cannot carry a fragment"));
        }
        let host = authority
            .strip_prefix('[')
            .and_then(|bracketed| bracketed.split_once(']'))
            .map_or_else(
                || authority.split(':').next().unwrap_or_default(),
                |(host, _)| host,
            );
        if plain && !matches!(host, "127.0.0.1" | "::1") {
            return Err(invalid("must be https://, or http:// to a loopback host"));
        }
        Ok(Self {
            url: url.to_owned(),
            headers: Vec::new(),
        })
    }

    /// Adds a literal header, such as `X-Lebop-Workspace`.
    ///
    /// # Errors
    ///
    /// Refuses an invalid or transport-owned name, a repeated name, or a
    /// value with control characters.
    pub fn with_header(self, name: &str, value: &str) -> Result<Self, McpError> {
        self.push(name, value, false)
    }

    /// Adds a header whose value is a secret; it is never printed.
    ///
    /// # Errors
    ///
    /// As [`Self::with_header`].
    pub fn with_secret_header(self, name: &str, value: &str) -> Result<Self, McpError> {
        self.push(name, value, true)
    }

    /// Sends `Authorization: Bearer <token>`.
    ///
    /// # Errors
    ///
    /// Refuses a second bearer or a token with control characters.
    pub fn with_bearer(mut self, token: &str) -> Result<Self, McpError> {
        if self
            .headers
            .iter()
            .any(|header| header.name == "authorization")
        {
            return Err(definition("declares Authorization twice"));
        }
        check_value(token)?;
        self.headers.push(Header {
            name: "authorization".to_owned(),
            value: format!("Bearer {token}"),
            secret: true,
        });
        Ok(self)
    }

    fn push(mut self, name: &str, value: &str, secret: bool) -> Result<Self, McpError> {
        let name = name.to_ascii_lowercase();
        let token = |byte: u8| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte);
        if name.is_empty() || !name.bytes().all(token) {
            return Err(definition("has an invalid header name"));
        }
        if RESERVED.contains(&name.as_str()) || name == "proxy-authorization" {
            return Err(definition(&format!(
                "cannot set the transport header {name}"
            )));
        }
        if self.headers.iter().any(|header| header.name == name) {
            return Err(definition(&format!("declares header {name} twice")));
        }
        check_value(value)?;
        self.headers.push(Header {
            name,
            value: value.to_owned(),
            secret,
        });
        Ok(self)
    }

    /// Returns the configured URL.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

fn definition(reason: &str) -> McpError {
    McpError::new(McpErrorKind::Definition, format!("mcp server {reason}"))
}

fn check_value(value: &str) -> Result<(), McpError> {
    if value
        .bytes()
        .any(|byte| byte.is_ascii_control() && byte != b'\t')
    {
        return Err(definition("header value has control characters"));
    }
    Ok(())
}

impl fmt::Debug for McpHttpEndpoint {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers = self
            .headers
            .iter()
            .map(|header| {
                let value = if header.secret {
                    "<redacted>"
                } else {
                    &header.value
                };
                format!("{}: {value}", header.name)
            })
            .collect::<Vec<_>>();
        formatter
            .debug_struct("McpHttpEndpoint")
            .field("url", &self.url)
            .field("headers", &headers)
            .finish()
    }
}

/// The session state of one HTTP connection.
pub(crate) struct HttpLink {
    endpoint: McpHttpEndpoint,
    transport: std::sync::Arc<dyn HttpTransport + Send + Sync>,
    session: Mutex<HttpSession>,
    closed: AtomicBool,
}

#[derive(Default)]
struct HttpSession {
    id: Option<String>,
    version: Option<String>,
    generation: u64,
    expired: bool,
}

impl HttpSession {
    fn expire(&mut self) {
        self.id = None;
        self.version = None;
        self.generation += 1;
        self.expired = true;
    }
}

impl HttpLink {
    pub(crate) fn new(
        endpoint: McpHttpEndpoint,
        transport: std::sync::Arc<dyn HttpTransport + Send + Sync>,
    ) -> Self {
        Self {
            endpoint,
            transport,
            session: Mutex::default(),
            closed: AtomicBool::new(false),
        }
    }

    pub(crate) fn renewed(&self) {
        lock(&self.session).expired = false;
    }

    pub(crate) fn mark_closed(&self) {
        self.closed.store(true, Ordering::Release);
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }

    /// Whether the session is expired and waits for a new `initialize`.
    pub(crate) fn is_expired(&self) -> bool {
        lock(&self.session).expired
    }

    pub(crate) fn generation(&self) -> u64 {
        lock(&self.session).generation
    }

    /// Asks for another `initialize` before the next request.
    pub(crate) fn expire(&self) {
        lock(&self.session).expire();
    }

    /// Sends the negotiated `MCP-Protocol-Version` on every later request.
    pub(crate) fn set_version(&self, version: &str) {
        lock(&self.session).version = Some(version.to_owned());
    }

    fn request(&self, method: &str, state: &HttpSession) -> HttpRequest {
        let mut request = HttpRequest::new(method, self.endpoint.url.clone());
        for header in &self.endpoint.headers {
            request = request.header(header.name.clone(), header.value.clone());
        }
        if let Some(session) = state.id.clone() {
            request = request.header(SESSION_ID, session);
        }
        if let Some(version) = state.version.clone() {
            request = request.header(PROTOCOL_VERSION, version);
        }
        request
    }

    /// Posts one message and returns what the server sent back: nothing for
    /// a `202`, else every JSON-RPC message in the body. `sent` is set once
    /// the request may have reached the server. An event stream is read as
    /// its events arrive and left once one answers the request, so a server
    /// that keeps the stream open does not hold the call to its timeout.
    pub(crate) async fn post(
        &self,
        message: &Value,
        sent: &AtomicBool,
        generation: u64,
    ) -> Result<Vec<Incoming>, McpError> {
        if self.is_closed() {
            return Err(McpError::new(
                McpErrorKind::Closed,
                "the HTTP client was closed",
            ));
        }
        let body = serde_json::to_vec(message).map_err(|error| {
            McpError::with_source(McpErrorKind::Request, "encoding failed", error)
        })?;
        let (request, had_session) = {
            let state = lock(&self.session);
            if state.generation != generation {
                return Err(McpError::new(
                    McpErrorKind::Closed,
                    "the HTTP session changed before dispatch",
                ));
            }
            (self.request("POST", &state), state.id.is_some())
        };
        let request = request
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body);
        sent.store(true, Ordering::Release);
        let response = self.transport.send(request).await.map_err(|error| {
            // A request proven unsent keeps its transport's reason, such as
            // the gateway's remedy, and cannot have acted.
            if error.kind() == HttpTransportErrorKind::InvalidRequest {
                sent.store(false, Ordering::Release);
                let message = format!("the request was refused before it was sent: {error}");
                return McpError::with_source(McpErrorKind::Request, message, error);
            }
            McpError::with_source(McpErrorKind::Request, "the http exchange failed", error).sent()
        })?;
        let status = response.status();
        let (session, content_type) = (
            header(response.headers(), SESSION_ID),
            header(response.headers(), "content-type"),
        );
        {
            let mut state = lock(&self.session);
            if state.generation == generation {
                if status == 404 && had_session {
                    state.expire();
                } else if message["method"] == "initialize" {
                    state.id = session.filter(|id| check_value(id).is_ok());
                }
            }
        }
        let event_stream = content_type
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
        match status {
            200 => {}
            202 => return Ok(Vec::new()),
            401 | 403 => {
                return Err(McpError::new(
                    McpErrorKind::Authorization,
                    format!("the server refused the credentials (HTTP {status})"),
                ));
            }
            404 if had_session => {
                return Err(McpError::new(
                    McpErrorKind::Closed,
                    "the http session expired (HTTP 404)",
                )
                .sent());
            }
            _ => {
                return Err(McpError::new(
                    McpErrorKind::Request,
                    format!("the server answered HTTP {status}"),
                )
                .sent());
            }
        }
        let malformed = |reason: String| {
            McpError::new(
                McpErrorKind::Request,
                format!("the response is malformed: {reason}"),
            )
            .sent()
        };
        let request_id = message.get("id").and_then(Value::as_u64);
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        let mut received = 0_usize;
        let mut events = SseEvents::default();
        let mut messages = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| {
                McpError::with_source(McpErrorKind::Request, "the response body failed", error)
                    .sent()
            })?;
            received += chunk.len();
            if received > MAX_RESPONSE_BYTES {
                return Err(McpError::new(
                    McpErrorKind::Request,
                    format!("the response is over {} MiB", MAX_RESPONSE_BYTES >> 20),
                )
                .sent());
            }
            if !event_stream {
                bytes.extend_from_slice(&chunk);
                continue;
            }
            for data in events.push(&chunk) {
                messages.extend(protocol::parse(data.as_bytes()).map_err(malformed)?);
            }
            if request_id.is_some_and(|id| messages.iter().any(|message| message.answers(id))) {
                return Ok(messages);
            }
        }
        if event_stream {
            if let Some(data) = events.finish() {
                messages.extend(protocol::parse(data.as_bytes()).map_err(malformed)?);
            }
            Ok(messages)
        } else if bytes.iter().all(u8::is_ascii_whitespace) {
            Ok(Vec::new())
        } else {
            protocol::parse(&bytes).map_err(malformed)
        }
    }

    /// Ends the server session with `DELETE`; every failure, including a
    /// `404` or `405`, is ignored.
    pub(crate) async fn close(&self) {
        let request = {
            let mut state = lock(&self.session);
            if state.id.is_none() {
                return;
            }
            let request = self.request("DELETE", &state);
            state.expire();
            request
        };
        let _ = self.transport.send(request).await;
    }
}

fn header(headers: &[(String, Vec<u8>)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .map(str::to_owned)
}

/// A `text/event-stream` body read as it arrives: `CR`, `LF` and `CRLF`
/// end lines, a blank line ends an event, and each event's `data` lines
/// are joined by newlines.
#[derive(Default)]
struct SseEvents {
    /// The current event's text, with line ends as `LF`.
    pending: Vec<u8>,
    /// The last byte was a `CR`, which a following `LF` belongs to.
    after_cr: bool,
}

impl SseEvents {
    /// The data of the events `chunk` completes.
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut events = Vec::new();
        for &byte in chunk {
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                continue;
            }
            let byte = if byte == b'\r' {
                self.after_cr = true;
                b'\n'
            } else {
                byte
            };
            self.pending.push(byte);
            if self.pending.ends_with(b"\n\n") {
                events.extend(Self::data(&std::mem::take(&mut self.pending)));
            }
        }
        events
    }

    /// The data of an event the body ended without a blank line after.
    fn finish(self) -> Option<String> {
        Self::data(&self.pending)
    }

    fn data(event: &[u8]) -> Option<String> {
        let event = String::from_utf8_lossy(event);
        let data = event
            .lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(|data| data.strip_prefix(' ').unwrap_or(data))
            .collect::<Vec<_>>();
        let data = data.join("\n");
        (!data.trim().is_empty()).then_some(data)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoints_admit_https_and_loopback_http_only() {
        for url in [
            "https://lebop.example/mcp",
            "http://127.0.0.1:8787/mcp",
            "http://[::1]:9/mcp",
        ] {
            assert!(McpHttpEndpoint::new(url).is_ok(), "{url}");
        }
        for url in [
            "http://example.com/mcp",
            "http://localhost/mcp",
            "ftp://x/mcp",
            "https://user:pw@x/mcp",
            "https://x/mcp#frag",
            "https:///mcp",
        ] {
            assert!(McpHttpEndpoint::new(url).is_err(), "{url}");
        }
    }

    #[test]
    fn transport_headers_are_refused_and_secrets_never_print() -> Result<(), McpError> {
        let endpoint = McpHttpEndpoint::new("https://x/mcp")?
            .with_header("X-Lebop-Workspace", "ws1")?
            .with_secret_header("X-Api-Key", "key-51d0e2")?
            .with_bearer("tok-7f3a9c")?;
        let shown = format!("{endpoint:?}");
        assert!(shown.contains("x-lebop-workspace: ws1"));
        assert!(!shown.contains("key-51d0e2") && !shown.contains("tok-7f3a9c"));
        for name in [
            "Mcp-Session-Id",
            "Authorization",
            "Content-Type",
            "bad name",
        ] {
            assert!(endpoint.clone().with_header(name, "v").is_err(), "{name}");
        }
        assert!(
            endpoint
                .clone()
                .with_header("x-lebop-workspace", "again")
                .is_err()
        );
        assert!(endpoint.clone().with_bearer("again").is_err());
        assert!(endpoint.with_header("x-mode", "a\r\nb").is_err());
        Ok(())
    }

    #[test]
    fn event_stream_data_is_joined_per_event_as_it_arrives() {
        let body: &[u8] =
            b": comment\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:{\"b\":2}\r\rdata: 3";
        // Every split, including one between a CR and its LF, gives the
        // same events, each as soon as its blank line arrives.
        for cut in 0..=body.len() {
            let mut events = SseEvents::default();
            let mut data = events.push(&body[..cut]);
            data.extend(events.push(&body[cut..]));
            assert_eq!(data, ["{\"a\":\n1}", "{\"b\":2}"], "cut at {cut}");
            assert_eq!(events.finish().as_deref(), Some("3"));
        }
        let mut events = SseEvents::default();
        assert_eq!(events.push(b"data: 1\n"), Vec::<String>::new());
        assert_eq!(events.push(b"\n"), ["1"]);
    }
}
