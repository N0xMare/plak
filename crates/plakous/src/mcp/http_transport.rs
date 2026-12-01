//! MCP exchanges on the configured endpoint, with no POST replay.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use plakous_model::CancellationToken;
use plakous_tools::ProgressSink;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::mpsc;

use super::super::protocol::{Error, Id, MODERN, Message, Params};
use super::super::routing::Routing;
use super::super::wire_budget::{Budget, Frame};
use super::{
    EVENT_STREAM, JSON, MAX_SSE_EVENT_BYTES, McpHttpError, PlakousStreamableClient, SESSION_ID,
};
use http::header::{ACCEPT, CONTENT_TYPE};
use http::{HeaderMap, HeaderValue, Method, StatusCode};
use plakous_providers::transport::{
    Bytes, Response, ResponseBody, SensitiveBytes, SseDecoder, SseLimits, sensitive_header_value,
};

const VERSION: &str = "mcp-protocol-version";
const CONTROL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

pub(in crate::mcp::surface) struct Http {
    client: PlakousStreamableClient,
    budget: Budget,
    root: String,
    stop: CancellationToken,
    closing: CancellationToken,
    expired: AtomicBool,
    delete_started: AtomicBool,
    legacy: OnceLock<Legacy>,
    progress: Mutex<HashMap<i64, ProgressSink>>,
}

struct Legacy {
    version: &'static str,
    session: Option<HeaderValue>,
    controls: mpsc::Sender<Control>,
}

struct Control {
    bytes: Frame,
    required: bool,
}

pub(in crate::mcp::surface) struct Reply {
    pub(in crate::mcp::surface) bytes: Frame,
    pub(in crate::mcp::surface) session: Option<HeaderValue>,
}

pub(in crate::mcp::surface) struct Exchange<'a> {
    pub(in crate::mcp::surface) id: i64,
    pub(in crate::mcp::surface) method: &'static str,
    pub(in crate::mcp::surface) params: &'a Params<'a>,
    pub(in crate::mcp::surface) version: Option<&'static str>,
    pub(in crate::mcp::surface) routing: Option<&'a Routing>,
    pub(in crate::mcp::surface) progress: Option<&'a ProgressSink>,
    pub(in crate::mcp::surface) sent: &'a AtomicBool,
    pub(in crate::mcp::surface) cancel: &'a CancellationToken,
    pub(in crate::mcp::surface) deadline: tokio::time::Instant,
}

impl Http {
    pub(in crate::mcp::surface) fn new(
        client: PlakousStreamableClient,
        budget: Budget,
        root: String,
    ) -> Self {
        Self {
            client,
            budget,
            root,
            stop: CancellationToken::new(),
            closing: CancellationToken::new(),
            expired: AtomicBool::new(false),
            delete_started: AtomicBool::new(false),
            legacy: OnceLock::new(),
            progress: Mutex::new(HashMap::new()),
        }
    }

    fn expired(&self) -> bool {
        self.expired.load(Ordering::Acquire)
    }

    pub(in crate::mcp::surface) fn is_closed(&self) -> bool {
        self.stop.is_cancelled()
    }

    pub(in crate::mcp::surface) async fn closing(&self) {
        self.closing.cancelled().await;
    }

    pub(in crate::mcp::surface) fn routing(
        &self,
        tool: &super::super::protocol::Tool,
    ) -> Result<Routing, Error> {
        Routing::validate(&tool.input_schema, &self.client.inner.headers)
    }

    pub(in crate::mcp::surface) fn start_legacy(
        self: &std::sync::Arc<Self>,
        version: &'static str,
        session: Option<HeaderValue>,
    ) {
        let (controls, mut pending) = mpsc::channel(8);
        if self
            .legacy
            .set(Legacy {
                version,
                session: session.clone(),
                controls,
            })
            .is_err()
        {
            return;
        }
        let worker = self.client.clone();
        let stop = self.stop.clone();
        let owner = std::sync::Arc::downgrade(self);
        tokio::spawn(async move {
            loop {
                let next = tokio::select! {
                    () = stop.cancelled() => return,
                    next = pending.recv() => next,
                };
                let Some(Control { bytes, required }) = next else {
                    return;
                };
                let control = control_post(&worker, bytes, version, session.as_ref());
                let result = tokio::select! {
                    () = stop.cancelled() => return,
                    result = tokio::time::timeout(CONTROL_TIMEOUT, control) => result,
                };
                if required && !matches!(result, Ok(Ok(()))) {
                    if let Some(owner) = owner.upgrade() {
                        owner.failed_control();
                    }
                    return;
                }
            }
        });
    }

    pub(in crate::mcp::surface) async fn initialized(
        self: &std::sync::Arc<Self>,
    ) -> Result<(), Error> {
        let legacy = self.legacy.get().ok_or(Error::Protocol)?;
        let bytes = self.budget.encode(&serde_json::json!({
            "jsonrpc": "2.0", "method": "notifications/initialized"
        }))?;
        control_post(&self.client, bytes, legacy.version, legacy.session.as_ref()).await?;
        if let Some(session) = &legacy.session {
            let owner = std::sync::Arc::downgrade(self);
            let session = session.clone();
            let version = legacy.version;
            let client = self.client.clone();
            let stop = self.stop.clone();
            let budget = self.budget.clone();
            tokio::spawn(async move {
                let listen = async {
                    let response = send(
                        &client,
                        Method::GET,
                        None,
                        Some(version),
                        Some(&session),
                        HeaderMap::new(),
                        None,
                    )
                    .await?;
                    if response.status() == StatusCode::METHOD_NOT_ALLOWED {
                        return Ok(());
                    }
                    if !response.status().is_success()
                        || media_type(&response) != Some(EVENT_STREAM)
                    {
                        return Err(Error::Protocol);
                    }
                    let mut body = response.into_body();
                    let mut parser = SseInput::new(&budget);
                    while let Some(chunk) = body.next_chunk().await {
                        let chunk = chunk
                            .map_err(McpHttpError::Transport)
                            .map_err(Error::Http)?;
                        let Some(owner) = owner.upgrade() else {
                            return Ok(());
                        };
                        let mut error = None;
                        parser.push_until(&chunk, |event| {
                            if event.data().is_empty() {
                                return false;
                            }
                            error = match Message::parse(event.data().as_bytes()) {
                                Ok(Message::Callback(id, method)) => {
                                    owner.answer(&id, &method).err()
                                }
                                Ok(Message::Notice(method, Some(raw)))
                                    if method == "notifications/progress" =>
                                {
                                    owner.progress_notice(raw);
                                    None
                                }
                                Ok(_) => None,
                                Err(error) => Some(error),
                            };
                            error.is_some()
                        })?;
                        if let Some(error) = error {
                            return Err(error);
                        }
                    }
                    Ok(())
                };
                tokio::select! {
                    () = stop.cancelled() => {}
                    _ = listen => {}
                }
            });
        }
        Ok(())
    }

    fn answer(&self, id: &Id, method: &str) -> Result<(), Error> {
        let result = super::super::client::callback(&self.budget, id, method, Some(&self.root))
            .and_then(|frame| self.enqueue(frame, true));
        if result.is_err() {
            self.failed_control();
        }
        result
    }

    fn enqueue(&self, bytes: Frame, required: bool) -> Result<(), Error> {
        let legacy = self.legacy.get().ok_or(Error::Protocol)?;
        legacy
            .controls
            .try_send(Control { bytes, required })
            .map_err(|_| Error::Limit)
    }

    fn failed_control(&self) {
        self.stop.cancel();
        self.closing.cancel();
        drop(self.start_delete());
    }

    fn progress_notice(&self, raw: &serde_json::value::RawValue) {
        if let Ok(progress) =
            super::super::protocol::decode::<super::super::client::ProgressUpdate>(raw)
            && let Id::Number(id) = progress.progress_token
        {
            let sink = self
                .progress
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                .cloned();
            if let Some(sink) = sink {
                progress.report(&sink);
            }
        }
    }

    pub(in crate::mcp::surface) fn cancel(&self, id: i64) {
        if self.legacy.get().is_none() || self.is_closed() {
            return;
        }
        if let Ok(bytes) = self.budget.encode(&serde_json::json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": id}
        })) {
            let _ = self.enqueue(bytes, false);
        }
    }

    pub(in crate::mcp::surface) async fn close(&self) {
        self.stop.cancel();
        self.closing.cancel();
        if let Some(close) = self.start_delete() {
            let _ = close.await;
        }
    }

    fn start_delete(&self) -> Option<tokio::task::JoinHandle<()>> {
        if let Some(legacy) = self.legacy.get()
            && let Some(session) = &legacy.session
            && !self.expired()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
            && !self.delete_started.swap(true, Ordering::AcqRel)
        {
            return Some(runtime.spawn(delete(
                self.client.clone(),
                legacy.version,
                session.clone(),
            )));
        }
        None
    }

    pub(in crate::mcp::surface) async fn post(
        &self,
        bytes: Frame,
        exchange: Exchange<'_>,
    ) -> Result<Reply, Error> {
        if self.expired() || self.stop.is_cancelled() {
            return Err(Error::NotSent);
        }
        let session = self.legacy.get().and_then(|legacy| legacy.session.as_ref());
        let _progress_route = exchange
            .progress
            .filter(|_| session.is_some())
            .map(|sink| ProgressRoute::new(&self.progress, exchange.id, sink.clone()));
        let modern = exchange.version == Some(MODERN);
        let headers = if modern {
            super::super::routing::headers(exchange.method, exchange.params, exchange.routing)?
        } else {
            HeaderMap::new()
        };
        let response = send(
            &self.client,
            Method::POST,
            Some(bytes),
            exchange.version,
            session,
            headers,
            Some((self, &exchange)),
        )
        .await?;
        let status = response.status();
        if matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) {
            return Err(Error::Http(McpHttpError::Status(status)));
        }
        let media = media_type(&response);
        if !status.is_success() {
            return self
                .error_response(response, media, status, session.is_some(), &exchange)
                .await;
        }
        if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
            return Err(Error::Protocol);
        }
        let provided = session_header(&response)?;
        if modern && provided.is_some() {
            return Err(Error::Protocol);
        }
        if let Some(selected) = exchange.version {
            let mut versions = response
                .headers()
                .iter()
                .filter(|(name, _)| **name == VERSION);
            if versions
                .next()
                .is_some_and(|(_, header)| header.as_bytes() != selected.as_bytes())
                || versions.next().is_some()
            {
                return Err(Error::Protocol);
            }
        }
        let session = provided.filter(|_| exchange.method == "initialize");
        let mut body = response.into_body();
        let bytes = match media {
            Some(JSON) => collect(&self.budget, &mut body).await?,
            Some(EVENT_STREAM) => {
                let bytes = self.stream(&mut body, &exchange, modern).await?;
                self.budget.drain_terminal(body);
                return Ok(Reply { bytes, session });
            }
            _ => return Err(Error::Protocol),
        };
        match Message::parse(&bytes)? {
            Message::Terminal(Id::Number(id), _) if id == exchange.id => {
                Ok(Reply { bytes, session })
            }
            _ => Err(Error::Protocol),
        }
    }

    async fn error_response(
        &self,
        response: Response,
        media: Option<&str>,
        status: StatusCode,
        session: bool,
        exchange: &Exchange<'_>,
    ) -> Result<Reply, Error> {
        if !status.is_client_error() && !status.is_server_error() {
            return Err(Error::Http(McpHttpError::Status(status)));
        }
        if exchange.method == "server/discover" && status.is_server_error() {
            return Err(Error::Http(McpHttpError::Status(status)));
        }
        let bytes = collect(&self.budget, &mut response.into_body()).await?;
        if status.is_client_error() && exchange.method == "server/discover" && !session {
            if let Ok(Message::Terminal(Id::Number(id), Err(error))) = Message::parse(&bytes)
                && id == exchange.id
                && matches!(error.code, -32022..=-32020)
            {
                return Err(Error::Peer(error));
            }
            return Err(if super::super::protocol::has_discovery_shape(&bytes) {
                Error::Http(McpHttpError::Status(status))
            } else {
                Error::LegacyProbe
            });
        }
        if media == Some(JSON)
            && let Ok(Message::Terminal(Id::Number(id), Err(error))) = Message::parse(&bytes)
            && id == exchange.id
        {
            return Err(Error::Peer(error));
        }
        if status == StatusCode::NOT_FOUND && session {
            self.expired.store(true, Ordering::Release);
            self.stop.cancel();
            return Err(Error::Http(McpHttpError::SessionExpired));
        }
        Err(Error::Http(McpHttpError::Status(status)))
    }

    async fn stream(
        &self,
        body: &mut ResponseBody,
        exchange: &Exchange<'_>,
        modern: bool,
    ) -> Result<Frame, Error> {
        let mut decoder = SseInput::new(&self.budget);
        while let Some(chunk) = body.next_chunk().await {
            let chunk = chunk
                .map_err(McpHttpError::Transport)
                .map_err(Error::Http)?;
            let mut result = None;
            decoder.push_until(&chunk, |event| {
                let data = event.data().as_bytes();
                if data.is_empty() {
                    return false;
                }
                match Message::parse(data) {
                    Ok(Message::Terminal(Id::Number(id), _)) if id == exchange.id => {
                        let mut frame = self.budget.frame();
                        result = Some(frame.extend(data).map(|()| frame));
                    }
                    Ok(Message::Notice(method, Some(raw)))
                        if method == "notifications/progress" =>
                    {
                        if let Some(sink) = exchange.progress
                            && let Ok(progress) = super::super::protocol::decode::<
                                super::super::client::ProgressUpdate,
                            >(raw)
                            && progress.progress_token == Id::Number(exchange.id)
                        {
                            progress.report(sink);
                        }
                    }
                    Ok(Message::Notice(_, _)) => {}
                    Ok(Message::Callback(id, method)) if !modern => {
                        if let Err(error) = self.answer(&id, &method) {
                            result = Some(Err(error));
                        }
                    }
                    _ => result = Some(Err(Error::Protocol)),
                }
                result.is_some()
            })?;
            if let Some(result) = result {
                return result;
            }
        }
        // No EOF dispatch: a result must end in a complete SSE block.
        Err(Error::Http(McpHttpError::StreamEnded))
    }
}

impl Drop for Http {
    fn drop(&mut self) {
        self.stop.cancel();
        drop(self.start_delete());
    }
}

struct ProgressRoute<'a> {
    routes: &'a Mutex<HashMap<i64, ProgressSink>>,
    id: i64,
}

impl<'a> ProgressRoute<'a> {
    fn new(routes: &'a Mutex<HashMap<i64, ProgressSink>>, id: i64, sink: ProgressSink) -> Self {
        routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, sink);
        Self { routes, id }
    }
}

impl Drop for ProgressRoute<'_> {
    fn drop(&mut self) {
        self.routes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

async fn delete(client: PlakousStreamableClient, version: &'static str, session: HeaderValue) {
    let close = async {
        if let Ok(response) = send(
            &client,
            Method::DELETE,
            None,
            Some(version),
            Some(&session),
            HeaderMap::new(),
            None,
        )
        .await
        {
            let _ = response.into_body().close().await;
        }
    };
    let _ = tokio::time::timeout(CONTROL_TIMEOUT, close).await;
}

async fn control_post(
    client: &PlakousStreamableClient,
    bytes: Frame,
    version: &'static str,
    session: Option<&HeaderValue>,
) -> Result<(), Error> {
    let response = send(
        client,
        Method::POST,
        Some(bytes),
        Some(version),
        session,
        HeaderMap::new(),
        None,
    )
    .await?;
    let status = response.status();
    if matches!(status, StatusCode::ACCEPTED | StatusCode::NO_CONTENT) {
        if response
            .into_body()
            .next_chunk()
            .await
            .transpose()
            .map_err(McpHttpError::Transport)
            .map_err(Error::Http)?
            .is_none()
        {
            return Ok(());
        }
        return Err(Error::Protocol);
    }
    Err(Error::Http(McpHttpError::Status(status)))
}

async fn send(
    client: &PlakousStreamableClient,
    method: Method,
    bytes: Option<Frame>,
    version: Option<&'static str>,
    session: Option<&HeaderValue>,
    mut headers: HeaderMap,
    attempt: Option<(&Http, &Exchange<'_>)>,
) -> Result<Response, Error> {
    if method != Method::DELETE {
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("text/event-stream, application/json"),
        );
    }
    if method == Method::POST {
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(JSON));
    }
    if let Some(version) = version {
        headers.insert(VERSION, HeaderValue::from_static(version));
    }
    if let Some(session) = session {
        headers.insert(SESSION_ID, session.clone());
    }
    let bearer = client.bearer().await.map_err(Error::Http)?;
    let (body, _budget) = bytes.map_or_else(|| (Bytes::new(), None), Frame::into_http);
    let request = client
        .request(method, headers, body, bearer.as_ref())
        .map_err(Error::Http)?;
    if let Some((session, exchange)) = attempt {
        if exchange.cancel.is_cancelled() {
            return Err(Error::Cancelled { sent: false });
        }
        if tokio::time::Instant::now() >= exchange.deadline {
            return Err(Error::Timeout { sent: false });
        }
        if session.stop.is_cancelled() || session.expired() {
            return Err(Error::NotSent);
        }
        exchange.sent.store(true, Ordering::Release);
        tracing::trace!(target: "plakous_mcp::surface::http::transport", method = exchange.method, "mcp HTTP request dispatch");
    }
    let response = client.execute(request).await.map_err(Error::Http)?;
    client
        .oauth_refusal(response, bearer.as_ref())
        .await
        .map_err(Error::Http)
}

fn media_type(response: &Response) -> Option<&'static str> {
    let mut values = response
        .headers()
        .iter()
        .filter(|(name, _)| **name == CONTENT_TYPE);
    let (_, first) = values.next()?;
    if values.next().is_some() {
        return None;
    }
    let raw = first.to_str().ok()?;
    let (media, parameters) = raw.split_once(';').unwrap_or((raw, ""));
    let (mut quoted, mut escaped) = (false, false);
    for byte in parameters.bytes() {
        if escaped {
            escaped = false;
        } else {
            match byte {
                b'"' => quoted = !quoted,
                b'\\' if quoted => escaped = true,
                b',' if !quoted => return None,
                _ => {}
            }
        }
    }
    if quoted {
        return None;
    }
    let media = media.trim();
    [JSON, EVENT_STREAM]
        .into_iter()
        .find(|kind| media.eq_ignore_ascii_case(kind))
}

fn session_header(response: &Response) -> Result<Option<HeaderValue>, Error> {
    let mut headers = response
        .headers()
        .iter()
        .filter(|(name, _)| **name == SESSION_ID);
    let Some((_, value)) = headers.next() else {
        return Ok(None);
    };
    let bytes = value.as_bytes();
    if headers.next().is_some()
        || bytes.is_empty()
        || bytes.len() > 4096
        || !bytes.iter().all(|b| (0x21..=0x7e).contains(b))
    {
        return Err(Error::Protocol);
    }
    sensitive_header_value(SensitiveBytes::new(bytes.to_vec()))
        .map(Some)
        .map_err(|_| Error::Protocol)
}

async fn collect(budget: &Budget, body: &mut ResponseBody) -> Result<Frame, Error> {
    let mut bytes = budget.frame();
    while let Some(chunk) = body.next_chunk().await {
        bytes.extend(
            &chunk
                .map_err(McpHttpError::Transport)
                .map_err(Error::Http)?,
        )?;
    }
    Ok(bytes)
}

struct SseInput<'a> {
    decoder: SseDecoder,
    budget: &'a Budget,
    held: Option<OwnedSemaphorePermit>,
}

impl<'a> SseInput<'a> {
    fn new(budget: &'a Budget) -> Self {
        Self {
            decoder: SseDecoder::new(SseLimits {
                max_line_bytes: MAX_SSE_EVENT_BYTES,
                max_event_bytes: MAX_SSE_EVENT_BYTES,
            }),
            budget,
            held: None,
        }
    }

    fn push_until(
        &mut self,
        chunk: &[u8],
        mut event: impl FnMut(plakous_providers::transport::SseMessage) -> bool,
    ) -> Result<(), Error> {
        // Small windows keep a burst of short events from reserving space
        // for the whole HTTP chunk. A physical line may transfer into the
        // data buffer and geometrically grow it before the next window.
        for window in chunk.chunks(4096) {
            let retained = self.decoder.retained_bytes();
            let extra = retained
                .saturating_mul(2)
                .saturating_add(window.len() * 4 + 32)
                .min(8 * MAX_SSE_EVENT_BYTES);
            let reservation = self.budget.reserve(extra)?;
            let held = match &mut self.held {
                Some(held) => {
                    held.merge(reservation);
                    held
                }
                None => self.held.insert(reservation),
            };
            let mut done = false;
            self.decoder
                .push_until(window, |message| {
                    done = event(message);
                    done
                })
                .map_err(McpHttpError::Sse)
                .map_err(Error::Http)?;
            let retained = self.decoder.retained_bytes();
            drop(held.split(held.num_permits().saturating_sub(retained)));
            if done {
                break;
            }
        }
        Ok(())
    }
}
