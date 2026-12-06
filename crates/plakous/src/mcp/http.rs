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
use plakous_model::{HttpRequest, HttpTransport};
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
    session: Mutex<Option<String>>,
    version: Mutex<Option<String>>,
    expired: AtomicBool,
}

impl HttpLink {
    pub(crate) fn new(
        endpoint: McpHttpEndpoint,
        transport: std::sync::Arc<dyn HttpTransport + Send + Sync>,
    ) -> Self {
        Self {
            endpoint,
            transport,
            session: Mutex::new(None),
            version: Mutex::new(None),
            expired: AtomicBool::new(false),
        }
    }

    /// Whether the server expired the session since the last call, which
    /// leaves the link without one until a new `initialize`.
    pub(crate) fn take_expired(&self) -> bool {
        self.expired.swap(false, Ordering::AcqRel)
    }

    /// Asks for another `initialize` before the next request.
    pub(crate) fn expire(&self) {
        *lock(&self.session) = None;
        *lock(&self.version) = None;
        self.expired.store(true, Ordering::Release);
    }

    /// Sends the negotiated `MCP-Protocol-Version` on every later request.
    pub(crate) fn set_version(&self, version: &str) {
        *lock(&self.version) = Some(version.to_owned());
    }

    fn request(&self, method: &str) -> HttpRequest {
        let mut request = HttpRequest::new(method, self.endpoint.url.clone());
        for header in &self.endpoint.headers {
            request = request.header(header.name.clone(), header.value.clone());
        }
        if let Some(session) = lock(&self.session).clone() {
            request = request.header(SESSION_ID, session);
        }
        if let Some(version) = lock(&self.version).clone() {
            request = request.header(PROTOCOL_VERSION, version);
        }
        request
    }

    /// Posts one message and returns what the server sent back: nothing for
    /// a `202`, else every JSON-RPC message in the body. `sent` is set once
    /// the request may have reached the server.
    pub(crate) async fn post(
        &self,
        message: &Value,
        sent: &AtomicBool,
    ) -> Result<Vec<Incoming>, McpError> {
        let body = serde_json::to_vec(message).map_err(|error| {
            McpError::with_source(McpErrorKind::Request, "encoding failed", error)
        })?;
        let request = self
            .request("POST")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(body);
        sent.store(true, Ordering::Release);
        let response = self.transport.send(request).await.map_err(|error| {
            McpError::with_source(McpErrorKind::Request, "the http exchange failed", error).sent()
        })?;
        let status = response.status();
        let (session, content_type) = (
            header(response.headers(), SESSION_ID),
            header(response.headers(), "content-type"),
        );
        if let Some(session) = session.filter(|id| check_value(id).is_ok()) {
            *lock(&self.session) = Some(session);
        }
        let event_stream = content_type
            .is_some_and(|kind| kind.to_ascii_lowercase().starts_with("text/event-stream"));
        let had_session = lock(&self.session).is_some();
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
                self.expire();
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
        let mut body = response.into_body();
        let mut bytes = Vec::new();
        while let Some(chunk) = body.next().await {
            let chunk = chunk.map_err(|error| {
                McpError::with_source(McpErrorKind::Request, "the response body failed", error)
                    .sent()
            })?;
            if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(McpError::new(
                    McpErrorKind::Request,
                    format!("the response is over {} MiB", MAX_RESPONSE_BYTES >> 20),
                )
                .sent());
            }
            bytes.extend_from_slice(&chunk);
        }
        let malformed = |reason: String| {
            McpError::new(
                McpErrorKind::Request,
                format!("the response is malformed: {reason}"),
            )
            .sent()
        };
        if event_stream {
            let mut messages = Vec::new();
            for data in sse_data(&bytes) {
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
        if lock(&self.session).is_none() {
            return;
        }
        let _ = self.transport.send(self.request("DELETE")).await;
        *lock(&self.session) = None;
    }
}

fn header(headers: &[(String, Vec<u8>)], name: &str) -> Option<String> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
        .map(str::to_owned)
}

/// The `data` of each event in a `text/event-stream` body, its lines joined
/// by newlines.
fn sse_data(bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes).replace("\r\n", "\n");
    text.split("\n\n")
        .filter_map(|event| {
            let data = event
                .lines()
                .filter_map(|line| line.strip_prefix("data:"))
                .map(|data| data.strip_prefix(' ').unwrap_or(data))
                .collect::<Vec<_>>();
            (!data.is_empty()).then(|| data.join("\n"))
        })
        .filter(|data| !data.trim().is_empty())
        .collect()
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
    fn event_stream_data_is_joined_per_event() {
        let body =
            b": comment\r\nevent: message\r\ndata: {\"a\":\r\ndata: 1}\r\n\r\ndata:{\"b\":2}\n\n";
        assert_eq!(sse_data(body), vec!["{\"a\":\n1}", "{\"b\":2}"]);
    }
}
