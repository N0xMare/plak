//! The Amp Threads API v2 provider (`https://ampcode.com/api/v2`), reached
//! with a personal access token over any [`HttpTransport`].
//!
//! Requests are built and answers decoded here without I/O; the provider
//! sends each request once through its transport and reads at most
//! [`MAX_RESPONSE_BYTES`] of the answer.

use std::sync::Arc;

use futures_util::StreamExt as _;
use plakous_model::{HttpRequest, HttpTransport, HttpTransportErrorKind};
use serde::Deserialize;
use serde_json::Value;

use super::{
    ExternalAgentError, ExternalAgentFuture, ExternalAgentProvider, ExternalAgentState,
    ExternalMessage, ExternalMessagePage, ExternalThreadId, ExternalThreadPage,
    ExternalThreadStatus, ExternalThreadSummary, ListRequest, ReadRequest, SendMessageReceipt,
    SendMessageRequest, SpawnRequest,
};

/// Amp's public origin.
pub const AMP_DEFAULT_ORIGIN: &str = "https://ampcode.com";
/// Most response body bytes one call reads.
pub const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// The API's version prefix.
const API: &str = "/api/v2";
/// Most bytes of a platform error text kept.
const MAX_ERROR_TEXT_BYTES: usize = 512;
/// Most text bytes kept per read message.
const MAX_MESSAGE_TEXT_BYTES: usize = 16 * 1024;
/// The API's bound on a message.
const MAX_MESSAGE_BYTES: usize = 1_000_000;
/// The API's bound on a cursor.
const MAX_CURSOR_BYTES: usize = 4096;
/// Most sub-threads one status reports.
pub const MAX_SUB_THREADS: usize = 50;
/// The API's bound on labels per thread.
const MAX_LABELS: usize = 20;
/// Most bytes of a token.
const MAX_TOKEN_BYTES: usize = 4096;

/// Where the API is served: Amp itself or a workspace's custom domain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AmpEndpoint {
    origin: String,
}

impl Default for AmpEndpoint {
    fn default() -> Self {
        Self {
            origin: AMP_DEFAULT_ORIGIN.to_owned(),
        }
    }
}

impl AmpEndpoint {
    /// The API at `base`: `https://host[:port]`, optionally ending in
    /// `/api/v2`. Plain `http` is admitted only for a loopback host with a
    /// port, for tests. Userinfo, queries, fragments and other paths are
    /// refused.
    ///
    /// # Errors
    /// [`ExternalAgentError::InvalidRequest`] for any other URL.
    pub fn new(base: &str) -> Result<Self, ExternalAgentError> {
        let invalid =
            |reason: &str| ExternalAgentError::InvalidRequest(format!("amp base url {reason}"));
        let url = url::Url::parse(base).map_err(|_| invalid("is not a valid absolute URL"))?;
        if !url.username().is_empty() || url.password().is_some() {
            return Err(invalid("must name a host without credentials"));
        }
        if url.query().is_some() || url.fragment().is_some() {
            return Err(invalid("may not carry a query or fragment"));
        }
        if !matches!(url.path(), "" | "/" | API | "/api/v2/") {
            return Err(invalid("may only end in /api/v2"));
        }
        let host = url.host().ok_or_else(|| invalid("must name a host"))?;
        let loopback = match &host {
            url::Host::Domain(domain) => *domain == "localhost",
            url::Host::Ipv4(address) => address.is_loopback(),
            url::Host::Ipv6(address) => address.is_loopback(),
        };
        // A port the URL names explicitly; the scheme's default reads as none.
        let port = url.port();
        match url.scheme() {
            "https" => {}
            "http" if loopback && port.is_some_and(|port| port != 0) => {}
            _ => return Err(invalid("must be https")),
        }
        let host = url.host_str().ok_or_else(|| invalid("must name a host"))?;
        Ok(Self {
            origin: port.map_or_else(
                || format!("{}://{host}", url.scheme()),
                |port| format!("{}://{host}:{port}", url.scheme()),
            ),
        })
    }

    /// `scheme://host[:port]`.
    #[must_use]
    pub fn origin(&self) -> &str {
        &self.origin
    }

    fn url(&self, path_and_query: &str) -> String {
        format!("{}{API}{path_and_query}", self.origin)
    }

    fn thread_url(&self, thread: &ExternalThreadId) -> String {
        format!("{}/threads/{thread}", self.origin)
    }
}

/// The credential every request carries.
#[derive(Clone)]
enum Credential {
    /// `Authorization: Bearer <token>`, added here.
    Bearer(Arc<str>),
    /// The transport adds it, as a credential gateway's relay does.
    Transport,
}

/// The authenticated actor and the scopes its credential holds.
#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize)]
pub struct AmpActor {
    /// `user` for a personal access token, `m2m` for an application.
    pub kind: String,
    /// The actor id.
    pub id: String,
    /// The granted scopes, such as `amp.api:threads:write`.
    pub scopes: Vec<String>,
}

/// The Amp Threads API v2 as an [`ExternalAgentProvider`].
#[derive(Clone)]
pub struct AmpExternalAgent {
    transport: Arc<dyn HttpTransport + Send + Sync>,
    endpoint: AmpEndpoint,
    credential: Credential,
}

impl std::fmt::Debug for AmpExternalAgent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AmpExternalAgent")
            .field("origin", &self.endpoint.origin)
            .finish_non_exhaustive()
    }
}

impl AmpExternalAgent {
    /// The API at `endpoint` over `transport`, presenting the personal
    /// access token `token` as a bearer credential.
    ///
    /// # Errors
    /// [`ExternalAgentError::InvalidRequest`] for an empty or malformed token.
    pub fn new(
        transport: Arc<dyn HttpTransport + Send + Sync>,
        endpoint: AmpEndpoint,
        token: &str,
    ) -> Result<Self, ExternalAgentError> {
        if token.is_empty()
            || token.len() > MAX_TOKEN_BYTES
            || !token.bytes().all(|byte| byte.is_ascii_graphic())
        {
            return Err(ExternalAgentError::InvalidRequest(
                "amp token must be 1-4096 visible ASCII characters".to_owned(),
            ));
        }
        Ok(Self {
            transport,
            endpoint,
            credential: Credential::Bearer(Arc::from(token)),
        })
    }

    /// The API at `endpoint` over a `transport` that adds the credential
    /// itself, such as a credential gateway's relay.
    #[must_use]
    pub fn with_transport_credential(
        transport: Arc<dyn HttpTransport + Send + Sync>,
        endpoint: AmpEndpoint,
    ) -> Self {
        Self {
            transport,
            endpoint,
            credential: Credential::Transport,
        }
    }

    /// The endpoint.
    #[must_use]
    pub const fn endpoint(&self) -> &AmpEndpoint {
        &self.endpoint
    }

    /// `GET /api/v2/actor`: checks the credential and lists its scopes.
    ///
    /// # Errors
    /// The credential's refusal, a transport failure or a malformed answer.
    pub async fn actor(&self) -> Result<AmpActor, ExternalAgentError> {
        let body = self
            .call(self.request("GET", "/actor", None), false)
            .await?;
        decode_actor(&body)
    }

    fn request(&self, method: &str, path_and_query: &str, body: Option<Vec<u8>>) -> HttpRequest {
        let mut request = HttpRequest::new(method, self.endpoint.url(path_and_query))
            .header("accept", "application/json");
        if let Credential::Bearer(token) = &self.credential {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            request = request
                .header("content-type", "application/json")
                .body(body);
        }
        request
    }

    /// Sends `request` once and returns its success body. `mutating` marks a
    /// request whose broken exchange may have acted.
    async fn call(
        &self,
        request: HttpRequest,
        mutating: bool,
    ) -> Result<Vec<u8>, ExternalAgentError> {
        let transport =
            |message: String, kind: HttpTransportErrorKind| ExternalAgentError::Transport {
                message,
                may_have_acted: mutating && kind != HttpTransportErrorKind::InvalidRequest,
            };
        let response = self
            .transport
            .send(request)
            .await
            .map_err(|error| transport(error.to_string(), error.kind()))?;
        let status = response.status();
        let retry_after = header(response.headers(), "retry-after")
            .and_then(|value| value.trim().parse::<u64>().ok());
        let mut stream = response.into_body();
        let mut body = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|error| transport(error.to_string(), error.kind()))?;
            if body.len().saturating_add(chunk.len()) > MAX_RESPONSE_BYTES {
                return Err(ExternalAgentError::InvalidResponse(format!(
                    "the answer exceeds {MAX_RESPONSE_BYTES} bytes; ask for a smaller page"
                )));
            }
            body.extend_from_slice(&chunk);
        }
        if (200..300).contains(&status) {
            return Ok(body);
        }
        Err(refusal(status, retry_after, &body))
    }
}

impl ExternalAgentProvider for AmpExternalAgent {
    fn id(&self) -> &'static str {
        "amp"
    }

    fn spawn(&self, request: SpawnRequest) -> ExternalAgentFuture<'_, ExternalThreadSummary> {
        Box::pin(async move {
            let body = spawn_body(&request)?;
            let answer = self
                .call(self.request("POST", "/threads", Some(body)), true)
                .await?;
            decode_spawned(&self.endpoint, &answer, &request)
        })
    }

    fn list(&self, request: ListRequest) -> ExternalAgentFuture<'_, ExternalThreadPage> {
        Box::pin(async move {
            let query = page_query(request.limit, request.cursor.as_deref())?;
            let answer = self
                .call(
                    self.request("GET", &format!("/user/threads{query}"), None),
                    false,
                )
                .await?;
            decode_list(&self.endpoint, &answer, request.limit)
        })
    }

    fn status(&self, thread: ExternalThreadId) -> ExternalAgentFuture<'_, ExternalThreadStatus> {
        Box::pin(async move {
            let answer = self
                .call(
                    self.request("GET", &format!("/threads/{thread}/metadata"), None),
                    false,
                )
                .await?;
            decode_status(&self.endpoint, &answer)
        })
    }

    fn read(&self, request: ReadRequest) -> ExternalAgentFuture<'_, ExternalMessagePage> {
        Box::pin(async move {
            let query = page_query(request.limit, request.cursor.as_deref())?;
            let path = format!("/threads/{}/messages{query}", request.thread);
            let answer = self.call(self.request("GET", &path, None), false).await?;
            decode_messages(request.thread, &answer, request.limit)
        })
    }

    fn send(&self, request: SendMessageRequest) -> ExternalAgentFuture<'_, SendMessageReceipt> {
        Box::pin(async move {
            let body = send_body(&request)?;
            let path = format!("/threads/{}/messages", request.thread);
            let answer = self
                .call(self.request("POST", &path, Some(body)), true)
                .await?;
            decode_posted(&self.endpoint, &answer, request.steer)
        })
    }
}

fn header<'a>(headers: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(field, _)| field.eq_ignore_ascii_case(name))
        .and_then(|(_, value)| std::str::from_utf8(value).ok())
}

/// The typed refusal for a non-success `status` and its `{"error": ...}` body.
fn refusal(status: u16, retry_after_seconds: Option<u64>, body: &[u8]) -> ExternalAgentError {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: String,
    }
    let message = serde_json::from_slice::<ErrorBody>(body).map_or_else(
        |_| "no error detail".to_owned(),
        |body| bounded_text(&body.error, MAX_ERROR_TEXT_BYTES).0,
    );
    match status {
        401 => ExternalAgentError::Unauthorized(message),
        402 => ExternalAgentError::OutOfCredits(message),
        403 => ExternalAgentError::Forbidden(message),
        404 => ExternalAgentError::NotFound(message),
        409 => ExternalAgentError::Conflict(message),
        429 => ExternalAgentError::RateLimited {
            retry_after_seconds,
        },
        _ => ExternalAgentError::Upstream { status, message },
    }
}

/// `text` without control characters other than newline and tab, cut at a
/// character boundary within `limit` bytes; the flag is set when cut.
pub(super) fn bounded_text(text: &str, limit: usize) -> (String, bool) {
    let mut kept = String::with_capacity(text.len().min(limit));
    for character in text.chars() {
        if character.is_control() && !matches!(character, '\n' | '\t') {
            continue;
        }
        if kept.len() + character.len_utf8() > limit {
            return (kept, true);
        }
        kept.push(character);
    }
    (kept, false)
}

fn invalid(message: impl Into<String>) -> ExternalAgentError {
    ExternalAgentError::InvalidRequest(message.into())
}

/// One optional text field: 1 to `max` bytes without control characters.
fn checked_text(name: &str, value: Option<&str>, max: usize) -> Result<(), ExternalAgentError> {
    match value {
        Some(value)
            if value.is_empty() || value.len() > max || value.chars().any(char::is_control) =>
        {
            Err(invalid(format!(
                "{name} must be 1-{max} bytes without control characters"
            )))
        }
        _ => Ok(()),
    }
}

/// The `POST /threads` body: only the fields set, after the API's own checks.
fn spawn_body(request: &SpawnRequest) -> Result<Vec<u8>, ExternalAgentError> {
    if request.message.trim().is_empty() || request.message.len() > MAX_MESSAGE_BYTES {
        return Err(invalid("message must be 1-1000000 bytes of text"));
    }
    if let Some(project) = &request.project
        && (project.is_empty()
            || project.len() > 256
            || project
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
            || project.matches('/').count() > 1
            || project.starts_with('/')
            || project.ends_with('/'))
    {
        return Err(invalid("project must be a project id or namespace/name"));
    }
    checked_text("agent_mode", request.agent_mode.as_deref(), 128)?;
    checked_text("title", request.title.as_deref(), 256)?;
    checked_text("orb_provider", request.orb_provider.as_deref(), 64)?;
    checked_text("orb_sandbox", request.orb_sandbox.as_deref(), 256)?;
    if let Some(size) = &request.orb_size
        && (size.is_empty()
            || size.len() > 64
            || !size
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')))
    {
        return Err(invalid("orb_size must match [A-Za-z0-9._-]{1,64}"));
    }
    if let Some(space) = &request.space_id
        && !is_space_id(space)
    {
        return Err(invalid("space_id must be a thread id T-<uuid>"));
    }
    if request.labels.len() > MAX_LABELS {
        return Err(invalid("at most 20 labels"));
    }
    let labels: Vec<String> = request
        .labels
        .iter()
        .map(|label| label.to_ascii_lowercase())
        .collect();
    if labels.iter().any(|label| {
        label.is_empty()
            || label.len() > 64
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    }) {
        return Err(invalid("labels must be 1-64 letters, digits or hyphens"));
    }
    let mut body = serde_json::Map::new();
    body.insert("message".to_owned(), Value::from(request.message.as_str()));
    for (key, value) in [
        ("project", &request.project),
        ("agentMode", &request.agent_mode),
        ("title", &request.title),
        ("orbProvider", &request.orb_provider),
        ("orbSize", &request.orb_size),
        ("spaceID", &request.space_id),
        ("orbSandbox", &request.orb_sandbox),
    ] {
        if let Some(value) = value {
            body.insert(key.to_owned(), Value::from(value.as_str()));
        }
    }
    if !labels.is_empty() {
        body.insert("labels".to_owned(), Value::from(labels));
    }
    serde_json::to_vec(&Value::Object(body)).map_err(|_| invalid("spawn body could not be encoded"))
}

/// `T-` and a lowercase hyphenated UUID, as the API requires of a Space.
fn is_space_id(value: &str) -> bool {
    let Some(uuid) = value.strip_prefix("T-") else {
        return false;
    };
    let groups: Vec<&str> = uuid.split('-').collect();
    groups.len() == 5
        && groups.iter().zip([8, 4, 4, 4, 12]).all(|(group, length)| {
            group.len() == length
                && group
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        })
}

/// The `POST /threads/{id}/messages` body.
fn send_body(request: &SendMessageRequest) -> Result<Vec<u8>, ExternalAgentError> {
    if request.message.trim().is_empty() || request.message.len() > MAX_MESSAGE_BYTES {
        return Err(invalid("message must be 1-1000000 bytes of text"));
    }
    let mut body = serde_json::json!({ "message": request.message });
    if request.steer {
        body["steer"] = Value::Bool(true);
    }
    serde_json::to_vec(&body).map_err(|_| invalid("message body could not be encoded"))
}

/// `?limit=..&cursor=..` for one page, or nothing.
fn page_query(limit: Option<u32>, cursor: Option<&str>) -> Result<String, ExternalAgentError> {
    let mut parts = Vec::new();
    if let Some(limit) = limit {
        if !(1..=100).contains(&limit) {
            return Err(invalid("limit must be 1-100"));
        }
        parts.push(format!("limit={limit}"));
    }
    if let Some(cursor) = cursor {
        if cursor.is_empty()
            || cursor.len() > MAX_CURSOR_BYTES
            || cursor.chars().any(char::is_control)
        {
            return Err(invalid("cursor must be the previous page's next_cursor"));
        }
        parts.push(format!("cursor={}", percent_encode(cursor)));
    }
    Ok(if parts.is_empty() {
        String::new()
    } else {
        format!("?{}", parts.join("&"))
    })
}

/// RFC 3986 unreserved bytes as they are; every other byte as `%XX`.
fn percent_encode(value: &str) -> String {
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

fn decode<'a, T: Deserialize<'a>>(body: &'a [u8], what: &str) -> Result<T, ExternalAgentError> {
    serde_json::from_slice(body).map_err(|_| {
        ExternalAgentError::InvalidResponse(format!(
            "the {what} answer is not the documented shape"
        ))
    })
}

fn thread_id(value: &str) -> Result<ExternalThreadId, ExternalAgentError> {
    ExternalThreadId::new(value).map_err(|_| {
        ExternalAgentError::InvalidResponse(
            "the platform returned a malformed thread id".to_owned(),
        )
    })
}

fn decode_actor(body: &[u8]) -> Result<AmpActor, ExternalAgentError> {
    #[derive(Deserialize)]
    struct Reply {
        actor: Actor,
    }
    #[derive(Deserialize)]
    struct Actor {
        #[serde(rename = "type")]
        kind: String,
        id: String,
        #[serde(default)]
        scopes: Vec<String>,
    }
    let Reply { actor } = decode(body, "actor")?;
    Ok(AmpActor {
        kind: actor.kind,
        id: actor.id,
        scopes: actor.scopes,
    })
}

fn decode_spawned(
    endpoint: &AmpEndpoint,
    body: &[u8],
    request: &SpawnRequest,
) -> Result<ExternalThreadSummary, ExternalAgentError> {
    #[derive(Deserialize)]
    struct Reply {
        thread: Created,
    }
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Created {
        id: String,
        agent_mode: Option<String>,
    }
    let Reply { thread } = decode(body, "create thread")?;
    let id = thread_id(&thread.id)?;
    Ok(ExternalThreadSummary {
        url: endpoint.thread_url(&id),
        id,
        title: request.title.clone(),
        state: ExternalAgentState::Pending,
        archived: false,
        labels: request
            .labels
            .iter()
            .map(|label| label.to_ascii_lowercase())
            .collect(),
        agent_mode: thread.agent_mode.map(|mode| bounded_text(&mode, 128).0),
        updated_at: None,
    })
}

/// One thread object of the list, metadata and sub-thread answers.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireThread {
    id: String,
    title: Option<String>,
    #[serde(default)]
    archived: bool,
    agent_state: Option<WireAgentState>,
    #[serde(default)]
    labels: Vec<String>,
    updated_at: Option<String>,
    stats: Option<WireStats>,
    #[serde(default)]
    sub_threads: Vec<WireThread>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireAgentState {
    state: String,
    updated_at: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WireStats {
    message_count: Option<u64>,
}

fn agent_state(state: Option<&WireAgentState>) -> ExternalAgentState {
    match state.map(|state| state.state.as_str()) {
        None => ExternalAgentState::Pending,
        Some("working") => ExternalAgentState::Working,
        Some("idle") => ExternalAgentState::Idle,
        Some("awaiting_approval") => ExternalAgentState::AwaitingApproval,
        Some("error") => ExternalAgentState::Error,
        Some(_) => ExternalAgentState::Unknown,
    }
}

fn summary(
    endpoint: &AmpEndpoint,
    thread: &WireThread,
) -> Result<ExternalThreadSummary, ExternalAgentError> {
    let id = thread_id(&thread.id)?;
    Ok(ExternalThreadSummary {
        url: endpoint.thread_url(&id),
        id,
        title: thread
            .title
            .as_deref()
            .map(|title| bounded_text(title, 256).0),
        state: agent_state(thread.agent_state.as_ref()),
        archived: thread.archived,
        labels: thread
            .labels
            .iter()
            .take(MAX_LABELS)
            .map(|label| bounded_text(label, 64).0)
            .collect(),
        agent_mode: None,
        updated_at: thread
            .updated_at
            .as_deref()
            .map(|at| bounded_text(at, 64).0),
    })
}

/// The items of a page the request bounded at `limit`, and its next cursor.
/// An answer longer than the limit is cut to it; its cursor would skip the
/// items cut, so it is dropped.
fn capped<T>(
    items: Vec<T>,
    next_cursor: Option<String>,
    limit: Option<u32>,
) -> (Vec<T>, Option<String>) {
    let limit = limit.map_or(usize::MAX, |limit| limit as usize);
    let over = items.len() > limit;
    let items = items.into_iter().take(limit).collect();
    let next_cursor = next_cursor.filter(|cursor| !cursor.is_empty() && !over);
    (items, next_cursor)
}

fn decode_list(
    endpoint: &AmpEndpoint,
    body: &[u8],
    limit: Option<u32>,
) -> Result<ExternalThreadPage, ExternalAgentError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        #[serde(default)]
        threads: Vec<WireThread>,
        next_cursor: Option<String>,
    }
    let reply: Reply = decode(body, "thread list")?;
    let (threads, next_cursor) = capped(reply.threads, reply.next_cursor, limit);
    Ok(ExternalThreadPage {
        threads: threads
            .iter()
            .map(|thread| summary(endpoint, thread))
            .collect::<Result<_, _>>()?,
        next_cursor,
    })
}

fn decode_status(
    endpoint: &AmpEndpoint,
    body: &[u8],
) -> Result<ExternalThreadStatus, ExternalAgentError> {
    let thread: WireThread = decode(body, "thread metadata")?;
    Ok(ExternalThreadStatus {
        thread: summary(endpoint, &thread)?,
        state_updated_at: thread
            .agent_state
            .as_ref()
            .and_then(|state| state.updated_at.as_deref())
            .map(|at| bounded_text(at, 64).0),
        message_count: thread.stats.as_ref().and_then(|stats| stats.message_count),
        sub_threads: thread
            .sub_threads
            .iter()
            .take(MAX_SUB_THREADS)
            .map(|sub| summary(endpoint, sub))
            .collect::<Result<_, _>>()?,
        sub_thread_count: thread.sub_threads.len(),
        sub_threads_truncated: thread.sub_threads.len() > MAX_SUB_THREADS,
    })
}

fn decode_messages(
    thread: ExternalThreadId,
    body: &[u8],
    limit: Option<u32>,
) -> Result<ExternalMessagePage, ExternalAgentError> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Reply {
        messages: Vec<Value>,
        next_cursor: Option<String>,
    }
    let reply: Reply = decode(body, "thread messages")?;
    let (messages, next_cursor) = capped(reply.messages, reply.next_cursor, limit);
    Ok(ExternalMessagePage {
        thread,
        messages: messages.iter().map(message).collect(),
        next_cursor,
    })
}

/// One message object reduced to its text. Only the id, version and time
/// fields are stable; the rest is read leniently.
fn message(value: &Value) -> ExternalMessage {
    let text_of = |key: &str| {
        value.get(key).and_then(|field| match field {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    };
    let mut parts = Vec::new();
    match value.get("content") {
        Some(Value::String(text)) => parts.push(text.clone()),
        Some(Value::Array(blocks)) => {
            for block in blocks {
                let kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let name = block.get("name").and_then(Value::as_str);
                match (kind, block.get("text").and_then(Value::as_str)) {
                    ("thinking" | "redacted_thinking", _) => {}
                    ("tool_use", _) => {
                        parts.push(format!("[tool call: {}]", name.unwrap_or("unknown")));
                    }
                    ("tool_result", _) => {
                        let failed = block.get("is_error").and_then(Value::as_bool) == Some(true)
                            || block
                                .get("run")
                                .and_then(|run| run.get("status"))
                                .and_then(Value::as_str)
                                == Some("error");
                        parts.push(
                            if failed {
                                "[tool result: error]"
                            } else {
                                "[tool result]"
                            }
                            .to_owned(),
                        );
                    }
                    ("image", _) => parts.push("[image]".to_owned()),
                    (_, Some(text)) => parts.push(text.to_owned()),
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let (text, truncated) = bounded_text(&parts.join("\n"), MAX_MESSAGE_TEXT_BYTES);
    ExternalMessage {
        id: text_of("messageID")
            .or_else(|| text_of("id"))
            .map(|id| bounded_text(&id, 128).0),
        role: text_of("role")
            .map_or_else(|| "unknown".to_owned(), |role| bounded_text(&role, 32).0),
        created_at: text_of("createdAt").map(|at| bounded_text(&at, 64).0),
        text,
        truncated,
    }
}

fn decode_posted(
    endpoint: &AmpEndpoint,
    body: &[u8],
    steered: bool,
) -> Result<SendMessageReceipt, ExternalAgentError> {
    #[derive(Deserialize)]
    struct Reply {
        thread: Posted,
        #[serde(rename = "messageID")]
        message_id: String,
    }
    #[derive(Deserialize)]
    struct Posted {
        id: String,
    }
    let reply: Reply = decode(body, "post message")?;
    let thread = thread_id(&reply.thread.id)?;
    Ok(SendMessageReceipt {
        url: endpoint.thread_url(&thread),
        thread,
        message_id: bounded_text(&reply.message_id, 128).0,
        steered,
    })
}

/// The exact upstream requests a gateway-custodied Amp token may be relayed
/// to: the six Threads API calls at `https://ampcode.com`, with the token in
/// `authorization` as a bearer credential. A workspace's custom domain is
/// reached only with a directly held token.
#[cfg(feature = "gateway-client")]
pub mod pins {
    use plakous_providers::auth::custody::{PathSegment, PinPath, PinQuery, UpstreamPin};

    /// The token's credential header.
    pub const AMP_CREDENTIAL_HEADERS: &[&str] = &["authorization"];

    const fn row(method: &'static str, path: PinPath, query: PinQuery) -> UpstreamPin {
        UpstreamPin {
            origin: super::AMP_DEFAULT_ORIGIN,
            method,
            path,
            query,
            credential_headers: AMP_CREDENTIAL_HEADERS,
            pool_inference: false,
        }
    }

    const PAGE: PinQuery = PinQuery::Keys(&["limit", "cursor"]);

    /// `/api/v2/threads/{threadID}/metadata`; the id is one slug segment.
    const METADATA: PinPath = PinPath::Segments(&[
        PathSegment::Literal("api"),
        PathSegment::Literal("v2"),
        PathSegment::Literal("threads"),
        PathSegment::Any,
        PathSegment::Literal("metadata"),
    ]);

    /// `/api/v2/threads/{threadID}/messages`.
    const MESSAGES: PinPath = PinPath::Segments(&[
        PathSegment::Literal("api"),
        PathSegment::Literal("v2"),
        PathSegment::Literal("threads"),
        PathSegment::Any,
        PathSegment::Literal("messages"),
    ]);

    /// Actor, create, list, metadata, read and post.
    pub const AMP_UPSTREAM_PINS: &[UpstreamPin] = &[
        row("GET", PinPath::Exact("/api/v2/actor"), PinQuery::None),
        row("POST", PinPath::Exact("/api/v2/threads"), PinQuery::None),
        row("GET", PinPath::Exact("/api/v2/user/threads"), PAGE),
        row("GET", METADATA, PinQuery::None),
        row("GET", MESSAGES, PAGE),
        row("POST", MESSAGES, PinQuery::None),
    ];
}
