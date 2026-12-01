//! One negotiated MCP generation and its bounded request interface.

use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

use plakous_model::CancellationToken;
use plakous_tools::{ProgressSink, ServiceProcess};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use tokio::time::Instant;

use super::http::{Exchange, Http, PlakousStreamableClient, Reply};
use super::protocol::{
    self, Capabilities, Discover, Error, Id, Initialize, LEGACY, MODERN, Message, Params, Request,
    Retain,
};
use super::routing::Routing;
use super::stdio::Stdio;
use super::wire_budget::{Budget, Frame};

pub(super) struct Peer {
    transport: Transport,
    budget: Budget,
    next: AtomicI64,
    version: Option<&'static str>,
}

enum Transport {
    Stdio(Stdio),
    Http(Arc<Http>),
}

impl Peer {
    pub(super) fn stdio(process: ServiceProcess, budget: Budget, root: &Path) -> Self {
        Self {
            transport: Transport::Stdio(Stdio::start(process, file_uri(root), budget.clone())),
            budget,
            next: AtomicI64::new(0),
            version: None,
        }
    }

    pub(super) fn http(client: PlakousStreamableClient, budget: Budget, root: &Path) -> Self {
        Self {
            transport: Transport::Http(Arc::new(Http::new(client, budget.clone(), file_uri(root)))),
            budget,
            next: AtomicI64::new(0),
            version: None,
        }
    }

    pub(super) async fn negotiate(&mut self, deadline: Instant) -> Result<Capabilities, Error> {
        let cancel = CancellationToken::new();
        self.version = Some(MODERN);
        match self
            .request::<Discover>(
                "server/discover",
                Params::default(),
                deadline,
                &cancel,
                None,
                None,
            )
            .await
        {
            Ok(discovered) => {
                if discovered.result_type != "complete"
                    || discovered.supported_versions.len() > 32
                    || discovered
                        .supported_versions
                        .iter()
                        .any(|v| v.is_empty() || v.len() > 64)
                    || !discovered.supported_versions.iter().any(|v| v == MODERN)
                {
                    return Err(Error::Protocol);
                }
                if let Transport::Stdio(stdio) = &self.transport {
                    stdio.set_modern();
                }
                Ok(discovered.capabilities)
            }
            Err(Error::StdioProbeSilent) => self.initialize(deadline, &cancel).await,
            // A complete rejection consistent with a legacy peer can lead to
            // initialize, but never to a discovery probe with legacy metadata.
            Err(error) if error.permits_initialize() => self.initialize(deadline, &cancel).await,
            Err(error) => Err(error),
        }
    }

    async fn initialize(
        &mut self,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<Capabilities, Error> {
        self.version = None;
        let (id, reply) = self
            .exchange(
                "initialize",
                Params::default(),
                deadline,
                cancel,
                None,
                None,
            )
            .await?;
        let initialized: Initialize = decode_reply(id, &reply.bytes)?;
        let version = LEGACY
            .into_iter()
            .find(|version| *version == initialized.protocol_version)
            .ok_or(Error::Protocol)?;
        self.version = Some(version);
        match &self.transport {
            Transport::Http(http) => {
                http.start_legacy(version, reply.session);
                Box::pin(http.initialized()).await?;
            }
            Transport::Stdio(stdio) => {
                let initialized = self.budget.encode(&serde_json::json!({
                    "jsonrpc": "2.0", "method": "notifications/initialized"
                }))?;
                stdio.initialized(initialized, deadline)?;
            }
        }
        Ok(initialized.capabilities)
    }

    pub(super) fn routing(&self, tool: &protocol::Tool) -> Result<Option<Routing>, Error> {
        match &self.transport {
            Transport::Http(http) if self.version == Some(MODERN) => http.routing(tool).map(Some),
            _ => Ok(None),
        }
    }

    pub(super) async fn request<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Params<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
        routing: Option<&Routing>,
    ) -> Result<T, Error> {
        self.request_with_budget(method, params, deadline, cancel, progress, routing)
            .await
            .map(|(result, _budget)| result)
    }

    pub(super) async fn effect<T: DeserializeOwned + Retain>(
        &self,
        method: &'static str,
        params: Params<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: ProgressSink,
        routing: Option<&Routing>,
    ) -> Result<T, Error> {
        let (mut result, budget): (T, _) = self
            .request_with_budget(method, params, deadline, cancel, Some(progress), routing)
            .await?;
        result.retain(budget);
        Ok(result)
    }

    async fn request_with_budget<T: DeserializeOwned>(
        &self,
        method: &'static str,
        params: Params<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
        routing: Option<&Routing>,
    ) -> Result<(T, tokio::sync::OwnedSemaphorePermit), Error> {
        let (id, mut reply) = self
            .exchange(method, params, deadline, cancel, progress, routing)
            .await?;
        let decode_budget = reply.bytes.reserve_decode()?;
        Ok((decode_reply(id, &reply.bytes)?, decode_budget))
    }

    async fn exchange(
        &self,
        method: &'static str,
        params: Params<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
        progress: Option<ProgressSink>,
        routing: Option<&Routing>,
    ) -> Result<(i64, Reply), Error> {
        if cancel.is_cancelled() {
            return Err(Error::Cancelled { sent: false });
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout { sent: false });
        }
        let id = self
            .next
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .map_err(|_| Error::NotSent)?;
        let bytes = self.budget.encode(&Request::new(
            id,
            method,
            params,
            self.version,
            progress.is_some(),
        ))?;
        let reply = match &self.transport {
            Transport::Stdio(stdio) => {
                let bytes = if method == "server/discover" {
                    stdio.discover(id, bytes, deadline, cancel).await?
                } else {
                    stdio.request(id, bytes, deadline, cancel, progress).await?
                };
                Reply {
                    bytes,
                    session: None,
                }
            }
            Transport::Http(http) => {
                let sent = AtomicBool::new(false);
                let mut guard = HttpGuard {
                    http,
                    id,
                    sent: &sent,
                    done: false,
                };
                let exchange = Exchange {
                    id,
                    method,
                    params: &params,
                    version: self.version,
                    routing,
                    progress: progress.as_ref(),
                    sent: &sent,
                    cancel,
                    deadline,
                };
                tokio::select! {
                    biased;
                    response = Box::pin(http.post(bytes, exchange)) => {
                        guard.done = true;
                        response
                    }
                    () = cancel.cancelled() => Err(Error::Cancelled { sent: sent.load(Ordering::Acquire) }),
                    () = http.closing() => Err(if sent.load(Ordering::Acquire) { Error::Closed } else { Error::NotSent }),
                    () = tokio::time::sleep_until(deadline) => Err(Error::Timeout { sent: sent.load(Ordering::Acquire) }),
                }?
            }
        };
        Ok((id, reply))
    }

    pub(super) fn is_closed(&self) -> bool {
        match &self.transport {
            Transport::Stdio(stdio) => stdio.is_closed(),
            Transport::Http(http) => http.is_closed(),
        }
    }

    pub(super) fn is_stdio(&self) -> bool {
        matches!(self.transport, Transport::Stdio(_))
    }

    #[cfg(test)]
    pub(super) const fn version(&self) -> Option<&'static str> {
        self.version
    }

    pub(super) fn stderr_tail(&self) -> String {
        match &self.transport {
            Transport::Stdio(stdio) => stdio.stderr_tail(),
            Transport::Http(_) => String::new(),
        }
    }

    pub(super) async fn close(&self) {
        match &self.transport {
            Transport::Stdio(stdio) => stdio.close().await,
            Transport::Http(http) => http.close().await,
        }
    }
}

fn decode_reply<T: DeserializeOwned>(id: i64, frame: &Frame) -> Result<T, Error> {
    match Message::parse(frame)? {
        Message::Terminal(Id::Number(received), terminal) if received == id => {
            protocol::terminal(terminal.map_err(Error::Peer)?)
        }
        _ => Err(Error::Protocol),
    }
}

struct HttpGuard<'a> {
    http: &'a Http,
    id: i64,
    sent: &'a AtomicBool,
    done: bool,
}

impl Drop for HttpGuard<'_> {
    fn drop(&mut self) {
        if !self.done && self.sent.load(Ordering::Acquire) {
            self.http.cancel(self.id);
        }
    }
}

pub(super) fn callback(
    budget: &Budget,
    id: &Id,
    method: &str,
    root: Option<&str>,
) -> Result<Frame, Error> {
    let message = match (root, method) {
        (Some(_), "ping") => serde_json::json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        (Some(root), "roots/list") => serde_json::json!({
            "jsonrpc": "2.0", "id": id, "result": {"roots": [{"uri": root}]}
        }),
        _ => serde_json::json!({
            "jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "Method not found"}
        }),
    };
    budget.encode(&message)
}

pub(crate) fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_encoded_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            uri.push(char::from(*byte));
        } else {
            let _ = write!(uri, "%{byte:02X}");
        }
    }
    uri
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ProgressUpdate {
    pub(super) progress_token: Id,
    progress: f64,
    total: Option<f64>,
    message: Option<String>,
}

impl ProgressUpdate {
    pub(super) fn report(&self, sink: &ProgressSink) {
        let units = |value: f64| {
            (0.0..=9_007_199_254_740_991.0)
                .contains(&value)
                .then(|| format!("{value:.0}").parse::<u64>().ok())
                .flatten()
        };
        let total = self.total.and_then(units);
        let completed = units(self.progress).map(|done| total.map_or(done, |all| done.min(all)));
        let percent = match (completed, total) {
            (Some(done), Some(all)) if all > 0 => Some(done.saturating_mul(100) / all),
            _ => None,
        };
        let text = plakous_model::SafeDiagnostic::new(self.message.as_deref().unwrap_or(""));
        let text = text.as_str().trim();
        let mut message = match percent {
            Some(percent) if text.is_empty() => format!("{percent}%"),
            Some(percent) => format!("{percent}% {text}"),
            None => text.to_owned(),
        };
        let mut end = message.len().min(256);
        while !message.is_char_boundary(end) {
            end -= 1;
        }
        message.truncate(end);
        let _ = sink.report(message, completed, total);
    }
}
