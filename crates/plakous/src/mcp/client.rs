//! One MCP client connection over Streamable HTTP or, natively, stdio.

use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use plakous_model::{Digest, HttpTransport};
use plakous_tools::McpServerName;
use serde_json::{Map, Value, json};

use super::error::{McpError, McpErrorKind};
use super::http::{HttpLink, McpHttpEndpoint};
use super::listing::{FrozenMcpListing, McpToolSelection, listed_tool_digest};
use super::protocol::{
    self, Incoming, InitializeResult, McpCallResult, McpServerInfo, McpTool,
    SUPPORTED_PROTOCOL_VERSIONS, ToolsPage,
};
#[cfg(not(target_arch = "wasm32"))]
use super::stdio::{McpStdioServer, StdioLink};
use crate::runtime::detached;

/// Default bound on connecting and `initialize`.
pub const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);
/// Default bound on one request after the handshake.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(300);
/// Most tools one listing may carry.
pub const MAX_LISTED_TOOLS: usize = 512;
/// Most encoded bytes one listing may carry.
pub const MAX_LISTING_BYTES: usize = 4 * 1024 * 1024;
const MAX_PAGES: usize = 64;
const MAX_CURSOR_BYTES: usize = 1024;

enum Link {
    Http(Arc<HttpLink>),
    #[cfg(not(target_arch = "wasm32"))]
    Stdio(StdioLink),
}

/// One connection to an MCP server, initialized when it connects or, for
/// [`Self::lazy_http`], at its first request.
///
/// Requests are bounded by the call timeout; nothing is retried, because a
/// call that may have reached the server may have acted.
pub struct McpClient {
    server: McpServerName,
    link: Link,
    next_id: AtomicU64,
    call_timeout: Duration,
    startup: Duration,
    /// The negotiated revision and the server's self-description, once
    /// `initialize` completed.
    session: OnceLock<(String, McpServerInfo)>,
    /// Serializes a lazy client's first `initialize`.
    opening: futures_util::lock::Mutex<()>,
    /// Serializes nested (`call_frozen`) tool invocations to one server.
    call_gate: futures_util::lock::Mutex<()>,
    /// Digests of the last listing, by tool name.
    listed: Mutex<Option<Listing>>,
}

struct Listing {
    generation: u64,
    digests: BTreeMap<String, Digest>,
}

impl std::fmt::Debug for McpClient {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("McpClient")
            .field("server", &self.server)
            .field("protocol_version", &self.protocol_version())
            .finish_non_exhaustive()
    }
}

impl McpClient {
    /// Connects to a Streamable HTTP server through `transport` and
    /// completes `initialize` within `startup`.
    ///
    /// # Errors
    ///
    /// Returns an authorization error for refused credentials, else a
    /// startup error.
    pub async fn connect_http(
        server: McpServerName,
        endpoint: McpHttpEndpoint,
        transport: Arc<dyn HttpTransport + Send + Sync>,
        startup: Duration,
    ) -> Result<Self, McpError> {
        let link = Link::Http(Arc::new(HttpLink::new(endpoint, transport)));
        Self::initialize(server, link, startup).await
    }

    /// A Streamable HTTP client that sends nothing until its first request,
    /// which completes `initialize` within `startup` first. A host that
    /// already holds the server's listing, such as a cached one, builds its
    /// tools without waiting on the server; an unreachable server fails
    /// each call until one connects.
    #[must_use]
    pub fn lazy_http(
        server: McpServerName,
        endpoint: McpHttpEndpoint,
        transport: Arc<dyn HttpTransport + Send + Sync>,
        startup: Duration,
    ) -> Self {
        let link = Link::Http(Arc::new(HttpLink::new(endpoint, transport)));
        Self::unopened(server, link, startup)
    }

    /// Starts a local stdio server in `environment` and completes
    /// `initialize` within `startup`; a failed handshake stops the process.
    ///
    /// # Errors
    ///
    /// Returns a definition error for an invalid process, else a startup
    /// error.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn spawn_stdio(
        server: McpServerName,
        process: McpStdioServer,
        environment: &plakous_tools::ExecutionEnvironment,
        startup: Duration,
    ) -> Result<Self, McpError> {
        let prefix = format!("mcp server {server}");
        let started = tokio::time::Instant::now();
        let link = within(startup, StdioLink::spawn(process, environment))
            .await
            .map_err(|()| {
                McpError::new(McpErrorKind::Startup, format!("{prefix} spawn timed out"))
            })?
            .map_err(|error| error.prefixed(&prefix))?;
        Self::initialize(
            server,
            Link::Stdio(link),
            startup.saturating_sub(started.elapsed()),
        )
        .await
    }

    async fn initialize(
        server: McpServerName,
        link: Link,
        startup: Duration,
    ) -> Result<Self, McpError> {
        let client = Self::unopened(server, link, startup);
        match client.open().await {
            Ok(()) => Ok(client),
            Err(error) => {
                client.close().await;
                Err(error)
            }
        }
    }

    fn unopened(server: McpServerName, link: Link, startup: Duration) -> Self {
        Self {
            server,
            link,
            next_id: AtomicU64::new(1),
            call_timeout: DEFAULT_CALL_TIMEOUT,
            startup,
            session: OnceLock::new(),
            opening: futures_util::lock::Mutex::new(()),
            call_gate: futures_util::lock::Mutex::new(()),
            listed: Mutex::new(None),
        }
    }

    pub(super) async fn lock_call(&self) -> futures_util::lock::MutexGuard<'_, ()> {
        self.call_gate.lock().await
    }

    /// Completes `initialize` once; a failed attempt leaves the next
    /// request to try again.
    async fn open(&self) -> Result<(), McpError> {
        self.check_open()?;
        if self.session.get().is_some() {
            return Ok(());
        }
        let _opening = self.opening.lock().await;
        if self.session.get().is_some() {
            return Ok(());
        }
        let result = self
            .initialize_exchange(self.startup)
            .await
            .map_err(|error| {
                error
                    .during_startup()
                    .prefixed(&format!("mcp server {} initialize", self.server))
            })?;
        let _ = self.session.set((
            result.protocol_version,
            result.server_info.unwrap_or_default(),
        ));
        Ok(())
    }

    /// Sends `initialize` and `notifications/initialized`, checking the
    /// negotiated revision.
    async fn initialize_exchange(&self, limit: Duration) -> Result<InitializeResult, McpError> {
        #[cfg(not(target_arch = "wasm32"))]
        let started = tokio::time::Instant::now();
        #[cfg(target_arch = "wasm32")]
        let started = plakous_model::local_runtime::current().now();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let message = protocol::request(id, "initialize", Some(protocol::initialize_params()));
        let generation = self.generation();
        let result = answer(self.exchange(Some(id), message, limit, generation).await?)?;
        let result: InitializeResult = serde_json::from_value(result).map_err(|error| {
            McpError::with_source(
                McpErrorKind::Startup,
                "the initialize result is malformed",
                error,
            )
        })?;
        if !SUPPORTED_PROTOCOL_VERSIONS.contains(&result.protocol_version.as_str()) {
            return Err(McpError::new(
                McpErrorKind::Startup,
                format!(
                    "the server speaks protocol {:?}, not one of {}",
                    result.protocol_version,
                    SUPPORTED_PROTOCOL_VERSIONS.join(", ")
                ),
            ));
        }
        #[cfg_attr(
            target_arch = "wasm32",
            allow(irrefutable_let_patterns, reason = "wasm32 has no stdio link")
        )]
        if let Link::Http(link) = &self.link {
            link.set_version(&result.protocol_version);
        }
        #[cfg(not(target_arch = "wasm32"))]
        let elapsed = started.elapsed();
        #[cfg(target_arch = "wasm32")]
        let elapsed = plakous_model::local_runtime::current()
            .now()
            .saturating_sub(started);
        let remaining = limit
            .checked_sub(elapsed)
            .filter(|time| !time.is_zero())
            .ok_or_else(|| McpError::new(McpErrorKind::Request, "initialize timed out"))?;
        self.exchange(
            None,
            protocol::notification("notifications/initialized"),
            remaining,
            generation,
        )
        .await?;
        Ok(result)
    }

    fn generation(&self) -> u64 {
        match &self.link {
            Link::Http(link) => link.generation(),
            #[cfg(not(target_arch = "wasm32"))]
            Link::Stdio(_) => 0,
        }
    }

    /// Initializes a new HTTP session after the server expired the last
    /// one. The tools are listed again before the next call, so a tool that
    /// changed meanwhile fails instead of running.
    async fn resume(&self, limit: Duration) -> Result<u64, McpError> {
        self.open().await?;
        #[cfg_attr(
            target_arch = "wasm32",
            allow(irrefutable_let_patterns, reason = "wasm32 has no stdio link")
        )]
        let Link::Http(link) = &self.link else {
            return Ok(0);
        };
        let _opening = self.opening.lock().await;
        self.check_open()?;
        let generation = link.generation();
        if !link.is_expired() {
            return Ok(generation);
        }
        link.expire();
        *lock(&self.listed) = None;
        let resumed = self.initialize_exchange(limit).await.and_then(|result| {
            if result.protocol_version == self.protocol_version() {
                Ok(())
            } else {
                Err(McpError::new(
                    McpErrorKind::Closed,
                    format!(
                        "the new session speaks protocol {:?}, not {:?}",
                        result.protocol_version,
                        self.protocol_version()
                    ),
                ))
            }
        });
        if resumed.is_ok() {
            link.renewed();
        } else {
            link.expire();
        }
        resumed.map_err(|error| error.prefixed("a new session"))?;
        Ok(link.generation())
    }

    /// Bounds each later request.
    #[must_use]
    pub const fn with_call_timeout(mut self, timeout: Duration) -> Self {
        self.call_timeout = timeout;
        self
    }

    /// Returns the configured server id.
    #[must_use]
    pub const fn server(&self) -> &McpServerName {
        &self.server
    }

    /// Returns the negotiated protocol revision, empty until `initialize`
    /// completed.
    #[must_use]
    pub fn protocol_version(&self) -> &str {
        self.session
            .get()
            .map_or("", |(version, _)| version.as_str())
    }

    /// Returns the server's self-description, empty until `initialize`
    /// completed.
    #[must_use]
    pub fn server_info(&self) -> &McpServerInfo {
        static UNOPENED: McpServerInfo = McpServerInfo {
            name: String::new(),
            version: String::new(),
        };
        self.session.get().map_or(&UNOPENED, |(_, info)| info)
    }

    /// Whether a stdio server's process has exited; an HTTP connection is
    /// never closed before [`Self::close`], and an expired session fails its
    /// next request instead.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        match &self.link {
            Link::Http(link) => link.is_closed(),
            #[cfg(not(target_arch = "wasm32"))]
            Link::Stdio(link) => link.is_closed(),
        }
    }

    fn check_open(&self) -> Result<(), McpError> {
        if self.is_closed() {
            return Err(McpError::new(
                McpErrorKind::Closed,
                "the connection was closed",
            ));
        }
        Ok(())
    }

    /// The retained stderr tail of a stdio server, operator text only.
    #[must_use]
    pub fn stderr_tail(&self) -> Option<String> {
        match &self.link {
            Link::Http(_) => None,
            #[cfg(not(target_arch = "wasm32"))]
            Link::Stdio(link) => link.stderr_tail(),
        }
    }

    /// Sends `ping`.
    ///
    /// # Errors
    ///
    /// Returns the request failure.
    pub async fn ping(&self) -> Result<(), McpError> {
        self.request("ping", None, self.call_timeout)
            .await
            .map(drop)
            .map_err(|error| error.prefixed(&format!("mcp server {} ping", self.server)))
    }

    /// Pages through `tools/list` within [`MAX_LISTED_TOOLS`] and
    /// [`MAX_LISTING_BYTES`], and remembers each tool's digest so a frozen
    /// tool that changed fails its call.
    ///
    /// # Errors
    ///
    /// Returns a listing error.
    pub async fn list_tools(&self) -> Result<Vec<McpTool>, McpError> {
        let prefix = format!("mcp server {} tools/list", self.server);
        let generation = self
            .resume(self.call_timeout)
            .await
            .map_err(|error| error.prefixed(&prefix))?;
        let bound = |reason: &str| McpError::new(McpErrorKind::Listing, reason.to_owned());
        let (mut tools, mut bytes, mut cursor) = (Vec::new(), 0_usize, None::<String>);
        let (mut cursors, mut names) = (HashSet::new(), HashSet::new());
        let mut pages = 0;
        loop {
            pages += 1;
            if pages > MAX_PAGES {
                return Err(bound("too many pages").prefixed(&prefix));
            }
            let params = cursor.as_ref().map(|cursor| json!({"cursor": cursor}));
            let page = self
                .request_on(
                    "tools/list",
                    params,
                    self.call_timeout,
                    Session::Validated(generation),
                )
                .await
                .and_then(|page| {
                    serde_json::from_value::<ToolsPage>(page).map_err(|error| {
                        McpError::with_source(McpErrorKind::Listing, "a page is malformed", error)
                    })
                })
                .map_err(|error| error.prefixed(&prefix))?;
            for tool in page.tools {
                if !names.insert(tool.name.clone()) {
                    return Err(bound("a tool is listed twice").prefixed(&prefix));
                }
                bytes += serde_json::to_vec(&tool).map_or(usize::MAX, |encoded| encoded.len());
                tools.push(tool);
                if tools.len() > MAX_LISTED_TOOLS || bytes > MAX_LISTING_BYTES {
                    return Err(bound("the listing is over its bounds").prefixed(&prefix));
                }
            }
            match page.next_cursor.filter(|next| !next.is_empty()) {
                None => break,
                Some(next) if next.len() <= MAX_CURSOR_BYTES && cursors.insert(next.clone()) => {
                    cursor = Some(next);
                }
                Some(_) => return Err(bound("an invalid or repeated cursor").prefixed(&prefix)),
            }
        }
        let digests = tools
            .iter()
            .map(|tool| Ok((tool.name.clone(), listed_tool_digest(&self.server, tool)?)))
            .collect::<Result<_, McpError>>()?;
        let mut listed = lock(&self.listed);
        self.check_open()?;
        if generation != self.generation() {
            return Err(bound("the session changed during listing").prefixed(&prefix));
        }
        *listed = Some(Listing {
            generation,
            digests,
        });
        Ok(tools)
    }

    /// Lists the tools and freezes `selection` within the server's
    /// `allowlist`.
    ///
    /// # Errors
    ///
    /// Returns a listing error or the selection's refusal.
    pub async fn freeze(
        &self,
        allowlist: Option<&[String]>,
        selection: &McpToolSelection,
    ) -> Result<FrozenMcpListing, McpError> {
        let tools = self.list_tools().await?;
        FrozenMcpListing::freeze(&self.server, &tools, allowlist, selection)
    }

    /// Whether a frozen tool still matches the server's listing on the
    /// session its call will use. An expired session is renewed first, and
    /// a connection without a listing on that session lists it: a rebuilt
    /// pack checks drift at its first call, not at bind.
    pub(crate) async fn validated_generation(
        &self,
        tool: &str,
        digest: Digest,
    ) -> Result<Option<u64>, McpError> {
        self.resume(self.call_timeout).await?;
        if lock(&self.listed).is_none() {
            self.list_tools().await?;
        }
        Ok(lock(&self.listed)
            .as_ref()
            .filter(|listed| listed.digests.get(tool) == Some(&digest))
            .map(|listed| listed.generation))
    }

    /// Calls one tool. A result with `isError` is a completed call.
    ///
    /// # Errors
    ///
    /// Returns a request error; [`McpError::may_have_acted`] tells whether
    /// the call may have run.
    pub async fn call_tool(
        &self,
        name: &str,
        arguments: Map<String, Value>,
    ) -> Result<McpCallResult, McpError> {
        self.call_on(name, arguments, Session::Renew).await
    }

    /// Calls a tool [`Self::validated_generation`] validated, on the session it
    /// validated it on: a session that expired since is not renewed, and
    /// the call is not sent.
    pub(crate) async fn call_validated(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        generation: u64,
    ) -> Result<McpCallResult, McpError> {
        self.call_on(name, arguments, Session::Validated(generation))
            .await
    }

    async fn call_on(
        &self,
        name: &str,
        arguments: Map<String, Value>,
        session: Session,
    ) -> Result<McpCallResult, McpError> {
        let params = json!({"name": name, "arguments": arguments});
        self.request_on("tools/call", Some(params), self.call_timeout, session)
            .await
            .and_then(|result| {
                serde_json::from_value(result).map_err(|error| {
                    McpError::with_source(McpErrorKind::Request, "the result is malformed", error)
                        .sent()
                })
            })
            // The listed name may hold any text; the caller names the tool.
            .map_err(|error| error.prefixed(&format!("mcp server {} tools/call", self.server)))
    }

    /// Ends the connection: `DELETE` for an HTTP session, termination for a
    /// stdio process.
    pub async fn close(&self) {
        match &self.link {
            Link::Http(link) => {
                link.mark_closed();
                *lock(&self.listed) = None;
                let link = Arc::clone(link);
                let _ = detached(within(
                    Duration::from_secs(2),
                    async move { link.close().await },
                ))
                .await;
            }
            #[cfg(not(target_arch = "wasm32"))]
            Link::Stdio(link) => {
                *lock(&self.listed) = None;
                link.close().await;
            }
        }
    }

    async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        limit: Duration,
    ) -> Result<Value, McpError> {
        self.request_on(method, params, limit, Session::Renew).await
    }

    async fn request_on(
        &self,
        method: &str,
        params: Option<Value>,
        limit: Duration,
        session: Session,
    ) -> Result<Value, McpError> {
        let generation = match session {
            Session::Renew => self.resume(limit).await?,
            Session::Validated(generation) => generation,
        };
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        answer(
            self.exchange(
                Some(id),
                protocol::request(id, method, params),
                limit,
                generation,
            )
            .await?,
        )
    }

    /// Sends one message within `limit`; a request returns its response.
    async fn exchange(
        &self,
        id: Option<u64>,
        message: Value,
        limit: Duration,
        generation: u64,
    ) -> Result<Option<Incoming>, McpError> {
        let sent = Arc::new(AtomicBool::new(false));
        let outcome =
            match &self.link {
                Link::Http(link) => {
                    let (link, flag) = (Arc::clone(link), Arc::clone(&sent));
                    let posted = detached(within(limit, async move {
                        link.post(&message, &flag, generation).await
                    }))
                    .await;
                    match posted {
                        Some(Ok(Ok(messages))) => Ok(Ok(id.and_then(|id| {
                            messages.into_iter().find(|message| message.answers(id))
                        }))),
                        Some(Ok(Err(error))) => Ok(Err(error)),
                        Some(Err(())) => Err(()),
                        None => Ok(Err(McpError::new(
                            McpErrorKind::Closed,
                            "the exchange was dropped",
                        )
                        .sent())),
                    }
                }
                #[cfg(not(target_arch = "wasm32"))]
                Link::Stdio(link) => within(limit, link.exchange(id, &message, &sent)).await,
            };
        outcome.unwrap_or_else(|()| {
            let error = McpError::new(
                McpErrorKind::Request,
                format!("no answer within {} s", limit.as_secs()),
            );
            Err(if sent.load(Ordering::Acquire) {
                error.sent()
            } else {
                error
            })
        })
    }
}

/// Which session a request may use.
#[derive(Clone, Copy)]
enum Session {
    /// Initialize or renew one as needed.
    Renew,
    /// Only the current one, which a check already used.
    Validated(u64),
}

/// The result of a request's reply; a JSON-RPC error is a definite refusal.
fn answer(reply: Option<Incoming>) -> Result<Value, McpError> {
    match reply {
        Some(Incoming::Response {
            outcome: Ok(result),
            ..
        }) => Ok(result),
        Some(Incoming::Response {
            outcome: Err(error),
            ..
        }) => Err(McpError::new(
            McpErrorKind::Request,
            format!(
                "refused: {} ({})",
                plakous_model::SafeDiagnostic::new(&error.message).as_str(),
                error.code
            ),
        )),
        _ => Err(McpError::new(McpErrorKind::Request, "the server sent no response").sent()),
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `future` bounded by `limit` on the host's timer.
async fn within<F: Future>(limit: Duration, future: F) -> Result<F::Output, ()> {
    #[cfg(not(target_arch = "wasm32"))]
    return tokio::time::timeout(limit, future).await.map_err(drop);
    #[cfg(target_arch = "wasm32")]
    return plakous_model::local_runtime::timeout(limit, future)
        .await
        .map_err(drop);
}
