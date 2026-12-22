//! Native HTTP/1.1 + WebSocket ingress server (`config.listen`) and private
//! `0600` local Unix admin socket (`config.admin_socket`).
//!
//! - TCP listener routes `/v1/<deployment>/<machine>/<home>` WebSocket upgrades
//!   directly to the in-process [`RunnerLink`], and evaluates all other HTTP
//!   requests through `plakd_core::ingress::decide` (`cookie_auth: true`).
//! - Unix admin socket verifies kernel peer credentials (`uid == geteuid()`)
//!   on every connection via [`TokenAuth::verify_unix_stream_admin_peer`],
//!   serving `/admin/*` directly with `Owner` identity plus `/_host/status`,
//!   `/_host/drain`, and `/_host/backup`.

use std::cell::Cell;
use std::convert::Infallible;
use std::fs::{self, File};
use std::io::{self, Read as _};
use std::net::SocketAddr;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt as _, StreamExt as _};
use http::header::{
    CONNECTION, CONTENT_TYPE, ETAG, HOST, HeaderName, HeaderValue, ORIGIN, SEC_WEBSOCKET_ACCEPT,
    SEC_WEBSOCKET_KEY, SET_COOKIE, UPGRADE,
};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt as _, Full};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioIo, TokioTimer};
use plakd_core::home::socket::{Opened, Upgrade};
use plakd_core::home::{HomeResponse, IngressIdentity, body_limit};
use plakd_core::ingress::{
    self, AdminRoute, AssetResponse, AuthOutcome, AuthRole as IngressAuthRole, BrowserApiRoute,
    IngressConfig, IngressDecision, IngressRequest, IngressRoute, StaticAsset,
};
use rustix::fs::{Mode, OFlags, openat};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::net::{TcpListener, UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Message, Role, WebSocketConfig};
use url::Url;

use crate::alarms::now_unix_ms;
use crate::auth::{AuthError, AuthRole, TokenAuth};
use crate::backup::{DEFAULT_BACKUP_RETENTION, create_backup_in};
use crate::config::HostConfig;
use crate::io_file::{ensure_private_dir, reject_unsafe_path};
use crate::ops::{BackupReply, DrainReply, HostStatus};
use crate::runner_link::RunnerLink;
use crate::storage::ActorStoreManager;
use crate::supervisor::{ActorBus, NATIVE_OWNER_PRINCIPAL, NativeSocketStreams};

/// Default lifetime for browser session cookies issued via `POST /auth/login` (7 days).
pub const DEFAULT_COOKIE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Default drain wait timeout when `POST /_host/drain` omits `timeout_ms` (30 s).
pub const DEFAULT_DRAIN_TIMEOUT_MS: u64 = 30_000;
/// Maximum allowed drain wait timeout (1 hour) so deadline arithmetic cannot overflow.
pub const MAX_DRAIN_TIMEOUT_MS: u64 = 3_600_000;
/// Default maximum concurrent TCP connections admitted by the ingress listener.
pub const DEFAULT_MAX_TCP_CONNECTIONS: usize = 256;
/// Default HTTP/1.1 header read timeout to defend against slowloris clients.
pub const DEFAULT_HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
/// Default HTTP request body read timeout to defend against slow-body clients.
pub const DEFAULT_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_LOGIN_BODY_BYTES: usize = 4_096;
const MAX_CONTROL_BODY_BYTES: usize = 16_384;
const MAX_STATIC_ASSET_BYTES: u64 = 32 * 1024 * 1024;
const WIRE_MAX_MESSAGE_BYTES: usize = 16 * 1024 * 1024 + 4_096;
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const WS_WRITE_TIMEOUT: Duration = Duration::from_secs(15);
const RUNNER_LOAD_HEADER: &str = "plak-runner-load";

/// Drain command sent by `POST /_host/drain` over the Unix admin socket.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrainRequest {
    /// Maximum duration to wait for active lines to quiesce before stopping.
    pub timeout: Duration,
    /// When `true`, skip waiting for active lines to quiesce.
    pub cut: bool,
}

/// Shared state accessible to both the TCP server and Unix admin server.
pub(crate) struct ServerState {
    pub(crate) config: HostConfig,
    pub(crate) home_id: String,
    pub(crate) version: String,
    pub(crate) started_at_ms: i64,
    pub(crate) listen_addr: SocketAddr,
    pub(crate) bus: ActorBus,
    pub(crate) stores: Arc<ActorStoreManager>,
    pub(crate) token_auth: Arc<TokenAuth>,
    pub(crate) runner_link: Option<Arc<RunnerLink>>,
    pub(crate) draining: Arc<AtomicBool>,
    pub(crate) drain_tx: mpsc::Sender<DrainRequest>,
    pub(crate) test_hooks: bool,
    pub(crate) assets_dir_canonical: Option<PathBuf>,
    pub(crate) max_tcp_connections: usize,
    pub(crate) header_read_timeout: Duration,
    pub(crate) body_read_timeout: Duration,
}

/// Binds the private `0600` Unix admin socket (removing a stale socket file
/// only after verifying it is a socket). Caller MUST hold [`crate::holder::HostLock`].
pub(crate) fn bind_unix_admin_socket(path: &Path) -> io::Result<UnixListener> {
    reject_unsafe_path(path)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_private_dir(parent)?;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_socket() => {
            fs::remove_file(path)?;
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "admin_socket path exists and is not a Unix domain socket",
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

/// Removes the Unix admin socket file on shutdown if it is still a Unix socket.
pub(crate) fn remove_unix_admin_socket(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_socket()
    {
        let _ = fs::remove_file(path);
    }
}

/// Runs the TCP HTTP/WS accept loop until `stop` transitions to `true`.
pub(crate) async fn serve_tcp_listener(
    listener: TcpListener,
    state: Arc<ServerState>,
    mut stop: watch::Receiver<bool>,
) {
    let permits = Arc::new(Semaphore::new(state.max_tcp_connections.max(1)));
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            drop(stream);
                            continue;
                        };
                        let _ = stream.set_nodelay(true);
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let _permit = permit;
                            let io = TokioIo::new(stream);
                            let header_timeout = state.header_read_timeout;
                            let service = service_fn(move |req| {
                                let state = Arc::clone(&state);
                                async move { Ok::<_, Infallible>(handle_tcp_request(state, req).await) }
                            });
                            let mut builder = http1::Builder::new();
                            builder
                                .timer(TokioTimer::new())
                                .header_read_timeout(header_timeout);
                            let conn = builder
                                .serve_connection(io, service)
                                .with_upgrades();
                            let _ = conn.await;
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::server", "TCP accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

/// Runs the private `0600` Unix admin socket accept loop until `stop` becomes `true`.
pub(crate) async fn serve_unix_admin_listener(
    listener: UnixListener,
    state: Arc<ServerState>,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = stop.changed() => {
                if changed.is_err() || *stop.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            serve_unix_connection(state, stream).await;
                        });
                    }
                    Err(error) => {
                        tracing::warn!(target: "plakd_native::server", "Unix admin accept failed: {error}");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }
}

async fn serve_unix_connection(state: Arc<ServerState>, stream: UnixStream) {
    let now = now_unix_ms();
    let Ok((AuthRole::Owner, _initial_identity)) =
        TokenAuth::verify_unix_stream_admin_peer(&stream, NATIVE_OWNER_PRINCIPAL, now)
    else {
        tracing::warn!(
            target: "plakd_native::server",
            "refused Unix admin connection with mismatched peer UID"
        );
        return;
    };
    let io = TokioIo::new(stream);
    let header_timeout = state.header_read_timeout;
    let service = service_fn(move |req| {
        let state = Arc::clone(&state);
        async move { Ok::<_, Infallible>(handle_unix_admin_request(state, req).await) }
    });
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    let _ = builder.serve_connection(io, service).await;
}

// ============================================================================
// TCP Request Handling
// ============================================================================

async fn handle_tcp_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    if state.draining.load(Ordering::Acquire) {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }

    let path = req.uri().path();
    if path.starts_with("/v1/") {
        return handle_runner_link_upgrade(&state, req);
    }

    let is_head = req.method() == Method::HEAD;
    let Ok(ingress_req) = build_tcp_ingress_request(&state.config, &req) else {
        return empty_response(StatusCode::FORBIDDEN);
    };
    let ingress_cfg = IngressConfig {
        web_origin: state.config.web_origin.as_str().to_owned(),
        loopback: !state.config.web_origin.is_https(),
        user_configured: true,
        owner_configured: true,
        cookie_auth: true,
        preview: state.test_hooks,
        assets: state.assets_dir_canonical.is_some(),
    };

    let auth_header =
        match single_header_optional(req.headers(), http::header::AUTHORIZATION.as_str()) {
            Ok(val) => val.map(str::to_owned),
            Err(()) => return empty_response(StatusCode::FORBIDDEN),
        };
    let cookie_header = match single_header_optional(req.headers(), http::header::COOKIE.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::FORBIDDEN),
    };

    let used_cookie = Cell::new(false);
    let now = now_unix_ms();
    let decision = ingress::decide(&ingress_req, &ingress_cfg, |role| {
        Some(authenticate_tcp(
            &state.token_auth,
            role,
            auth_header.as_deref(),
            cookie_header.as_deref(),
            now,
            &used_cookie,
        ))
    });

    match decision {
        IngressDecision::Reject {
            status,
            headers,
            body,
            ..
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            let mut builder = Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        IngressDecision::Authenticate { .. } => empty_response(StatusCode::FORBIDDEN),
        IngressDecision::AuthLogin => handle_auth_login(&state, req).await,
        IngressDecision::AuthLogout => handle_auth_logout(&state),
        IngressDecision::Admitted { identity, route } => {
            // Strict CSRF defense for cookie-authenticated /api/* requests:
            // browsers must supply an exact matching Origin header even on GET.
            if matches!(route, IngressRoute::BrowserApi(_))
                && used_cookie.get()
                && ingress_req.origin.as_deref() != Some(state.config.web_origin.as_str())
            {
                return empty_response(StatusCode::FORBIDDEN);
            }
            match route {
                IngressRoute::Admin(op) => serve_admin(&state, identity, op, req).await,
                IngressRoute::BrowserApi(op) => {
                    serve_browser_api(&state, identity, op, req, is_head).await
                }
                IngressRoute::BrowserWireUpgrade => serve_wire_upgrade(&state, identity, req).await,
                IngressRoute::StaticAsset(plan) => serve_static_asset(&state, &plan, is_head).await,
            }
        }
    }
}

fn authenticate_tcp(
    token_auth: &TokenAuth,
    role: IngressAuthRole,
    auth_header: Option<&str>,
    cookie_header: Option<&str>,
    now_ms: i64,
    used_cookie: &Cell<bool>,
) -> AuthOutcome {
    match role {
        IngressAuthRole::Owner => {
            let Some(header) = auth_header else {
                return AuthOutcome::Unauthenticated;
            };
            match token_auth.verify_bearer(header, now_ms) {
                Some((AuthRole::Owner, identity)) => AuthOutcome::Owner(IngressIdentity {
                    principal: NATIVE_OWNER_PRINCIPAL.to_owned(),
                    exp: identity.exp,
                }),
                Some((AuthRole::User, _)) => AuthOutcome::Forbidden,
                None => AuthOutcome::Unauthenticated,
            }
        }
        IngressAuthRole::User => {
            if let Some(header) = auth_header {
                return match token_auth.verify_bearer(header, now_ms) {
                    Some((AuthRole::User, identity)) => AuthOutcome::User(identity),
                    Some((AuthRole::Owner, _)) => AuthOutcome::Forbidden,
                    None => AuthOutcome::Unauthenticated,
                };
            }
            if let Some(cookie) = cookie_header {
                used_cookie.set(true);
                return match token_auth.verify_cookie(cookie, now_ms) {
                    Some((AuthRole::User, identity)) => AuthOutcome::User(identity),
                    Some((AuthRole::Owner, _)) => AuthOutcome::Forbidden,
                    None => AuthOutcome::Unauthenticated,
                };
            }
            AuthOutcome::Unauthenticated
        }
    }
}

fn handle_runner_link_upgrade(
    state: &ServerState,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Some(runner_link) = state.runner_link.clone() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    if req.method() != Method::GET {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let upgrade_ok = single_header_optional(req.headers(), UPGRADE.as_str())
        .ok()
        .flatten()
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let ws_key = single_header_optional(req.headers(), SEC_WEBSOCKET_KEY.as_str())
        .ok()
        .flatten()
        .map(str::to_owned);
    if !upgrade_ok {
        return empty_response(StatusCode::NOT_FOUND);
    }
    let Some(ws_key) = ws_key else {
        return empty_response(StatusCode::BAD_REQUEST);
    };

    let admitted =
        match runner_link.validate_upgrade(req.uri().path(), req.uri().query(), req.headers()) {
            Ok(admitted) => admitted,
            Err(status) => return empty_response(status),
        };
    let is_primary = admitted.is_primary();
    let accept = derive_accept_key(ws_key.as_bytes());

    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            return;
        };
        let ws = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(RunnerLink::websocket_config()),
        )
        .await;
        runner_link.serve_upgraded(admitted, ws).await;
    });

    let mut builder = Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept);
    if is_primary {
        builder = builder.header(RUNNER_LOAD_HEADER, "1");
    }
    builder
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LoginPayload {
    Object { token: String },
    Bare(String),
}

async fn handle_auth_login(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let Some(body) = read_body_utf8(req, MAX_LOGIN_BODY_BYTES, state.body_read_timeout).await
    else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let token = match serde_json::from_str::<LoginPayload>(&body) {
        Ok(LoginPayload::Object { token } | LoginPayload::Bare(token)) if !token.is_empty() => {
            token
        }
        _ => return empty_response(StatusCode::BAD_REQUEST),
    };
    match state
        .token_auth
        .issue_web_cookie(&token, now_unix_ms(), DEFAULT_COOKIE_TTL_SECS)
    {
        Ok(issued) => {
            let payload = json!({ "ok": true, "exp": issued.exp }).to_string();
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, "application/json")
                .header(SET_COOKIE, issued.set_cookie_header);
            builder = with_security_headers(builder);
            builder
                .body(Full::new(Bytes::from(payload)))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        Err(AuthError::OwnerCookieForbidden) => empty_response(StatusCode::FORBIDDEN),
        Err(AuthError::Unauthorized) => empty_response(StatusCode::UNAUTHORIZED),
        Err(_) => empty_response(StatusCode::BAD_REQUEST),
    }
}

fn handle_auth_logout(state: &ServerState) -> Response<Full<Bytes>> {
    let mut builder = Response::builder()
        .status(StatusCode::NO_CONTENT)
        .header(SET_COOKIE, state.token_auth.clear_web_cookie_header());
    builder = with_security_headers(builder);
    builder
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

async fn serve_wire_upgrade(
    state: &ServerState,
    identity: IngressIdentity,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Ok(Some(ws_key)) = single_header_optional(req.headers(), SEC_WEBSOCKET_KEY.as_str()) else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    let accept = derive_accept_key(ws_key.as_bytes());

    let ticket = match state.bus.home_open_wire(&identity).await {
        Ok(Opened::Upgrade(ticket)) => ticket,
        Ok(Opened::Refused) => return empty_response(StatusCode::FORBIDDEN),
        Ok(Opened::RetryLater) | Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    };

    let streams = match state.bus.home_upgrade_wire(ticket).await {
        Ok(Ok(streams)) => streams,
        Ok(Err(Upgrade::Forbidden)) => return empty_response(StatusCode::FORBIDDEN),
        Ok(Err(Upgrade::Unavailable | Upgrade::Accepted)) | Err(_) => {
            return empty_response(StatusCode::SERVICE_UNAVAILABLE);
        }
    };

    if state.draining.load(Ordering::Acquire) {
        streams.socket.close_with(1012, "service restart");
        state.bus.home_wire_closed(streams.socket).await;
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }

    let bus = state.bus.clone();
    let draining = Arc::clone(&state.draining);
    tokio::spawn(async move {
        let Ok(upgraded) = hyper::upgrade::on(req).await else {
            bus.home_wire_closed(streams.socket).await;
            return;
        };
        if draining.load(Ordering::Acquire) {
            streams.socket.close_with(1012, "service restart");
        }
        let ws = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(wire_ws_config()),
        )
        .await;
        run_wire_websocket(bus, streams, ws).await;
    });

    Response::builder()
        .status(StatusCode::SWITCHING_PROTOCOLS)
        .header(UPGRADE, "websocket")
        .header(CONNECTION, "Upgrade")
        .header(SEC_WEBSOCKET_ACCEPT, accept)
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}

fn wire_ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(WIRE_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(WIRE_MAX_MESSAGE_BYTES))
}

async fn run_wire_websocket<S>(
    bus: ActorBus,
    mut streams: NativeSocketStreams,
    ws: WebSocketStream<S>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let socket = streams.socket;
    let (mut ws_sink, mut ws_stream) = ws.split();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel::<Message>(16);

    let writer_socket = socket.clone();
    let writer = async move {
        loop {
            tokio::select! {
                biased;
                closed = &mut streams.close_rx => {
                    // Deliver any frames already queued before sending Close
                    // (e.g. a `hello` refusal frame followed by close 1008).
                    while let Ok(frame) = streams.frames_rx.try_recv() {
                        let len = frame.len();
                        let send_res = tokio::time::timeout(
                            WS_CLOSE_TIMEOUT,
                            ws_sink.send(Message::Text(frame.into())),
                        )
                        .await;
                        writer_socket.release_buffered(len);
                        if !matches!(send_res, Ok(Ok(()))) {
                            break;
                        }
                    }
                    if let Ok((code, reason)) = closed {
                        let frame = CloseFrame {
                            code: CloseCode::from(code),
                            reason: reason.into(),
                        };
                        let _ = tokio::time::timeout(
                            WS_CLOSE_TIMEOUT,
                            ws_sink.send(Message::Close(Some(frame))),
                        )
                        .await;
                        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, ws_sink.flush()).await;
                    }
                    break;
                }
                ctrl = ctrl_rx.recv() => {
                    if let Some(msg) = ctrl
                        && !matches!(
                            tokio::time::timeout(WS_WRITE_TIMEOUT, ws_sink.send(msg)).await,
                            Ok(Ok(()))
                        )
                    {
                        break;
                    }
                }
                frame = streams.frames_rx.recv() => {
                    let Some(frame) = frame else { break };
                    let len = frame.len();
                    let sent = tokio::time::timeout(
                        WS_WRITE_TIMEOUT,
                        ws_sink.send(Message::Text(frame.into())),
                    )
                    .await;
                    writer_socket.release_buffered(len);
                    if !matches!(sent, Ok(Ok(()))) {
                        break;
                    }
                }
            }
        }
    };

    let reader_bus = bus.clone();
    let reader_socket = socket.clone();
    let reader = async move {
        while let Some(item) = ws_stream.next().await {
            match item {
                Ok(Message::Text(text)) => {
                    if text.as_str() == "ping" {
                        let _ = ctrl_tx.try_send(Message::Text("pong".into()));
                        continue;
                    }
                    reader_bus
                        .home_wire_message(reader_socket.clone(), Some(text.to_string()))
                        .await;
                }
                Ok(Message::Binary(_)) => {
                    reader_bus
                        .home_wire_message(reader_socket.clone(), None)
                        .await;
                }
                Ok(Message::Ping(payload)) => {
                    let _ = ctrl_tx.try_send(Message::Pong(payload));
                }
                Ok(Message::Pong(_)) => {}
                Ok(Message::Close(_) | Message::Frame(_)) | Err(_) => break,
            }
        }
    };

    tokio::select! {
        () = writer => {}
        () = reader => {}
    }
    bus.home_wire_closed(socket).await;
}

// ============================================================================
// Unix Admin Socket Handling
// ============================================================================

async fn handle_unix_admin_request(
    state: Arc<ServerState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let path = req.uri().path();
    let method = req.method().clone();

    if path == "/_host/status" {
        if method != Method::GET {
            return method_not_allowed("GET");
        }
        return handle_host_status(&state);
    }
    if path == "/_host/drain" {
        if method != Method::POST {
            return method_not_allowed("POST");
        }
        return handle_host_drain(&state, req).await;
    }
    if path == "/_host/backup" {
        if method != Method::POST {
            return method_not_allowed("POST");
        }
        return handle_host_backup(&state, req).await;
    }
    if path == "/admin" || path.starts_with("/admin/") {
        return handle_unix_admin_route(&state, req).await;
    }

    empty_response(StatusCode::NOT_FOUND)
}

fn handle_host_status(state: &ServerState) -> Response<Full<Bytes>> {
    let uptime_ms =
        u64::try_from(now_unix_ms().saturating_sub(state.started_at_ms).max(0)).unwrap_or(0);
    let status = HostStatus {
        pid: std::process::id(),
        version: state.version.clone(),
        home_id: state.home_id.clone(),
        uptime_ms,
        open_trees: state.bus.counters().open_trees(),
        open_lines: state.bus.counters().open_lines(),
        active_ws_sockets: state.bus.counters().active_ws_sockets(),
        state_dir: state.config.state_dir.display().to_string(),
        listen_addr: state.listen_addr.to_string(),
    };
    json_response(StatusCode::OK, &status)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct DrainBody {
    timeout_ms: Option<u64>,
    cut: Option<bool>,
}

async fn handle_host_drain(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let mut timeout_ms = DEFAULT_DRAIN_TIMEOUT_MS;
    let mut cut = false;

    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some((k, v)) = pair.split_once('=') {
                if k == "timeout_ms"
                    && let Ok(parsed) = v.parse::<u64>()
                {
                    timeout_ms = parsed;
                } else if k == "cut" {
                    cut = matches!(v, "1" | "true");
                }
            }
        }
    }

    let Some(body) = read_body_utf8(req, MAX_CONTROL_BODY_BYTES, state.body_read_timeout).await
    else {
        return empty_response(StatusCode::BAD_REQUEST);
    };
    if !body.trim().is_empty() {
        let Ok(parsed) = serde_json::from_str::<DrainBody>(&body) else {
            return empty_response(StatusCode::BAD_REQUEST);
        };
        if let Some(ms) = parsed.timeout_ms {
            timeout_ms = ms;
        }
        if let Some(flag) = parsed.cut {
            cut = flag;
        }
    }

    timeout_ms = timeout_ms.min(MAX_DRAIN_TIMEOUT_MS);
    let request = DrainRequest {
        timeout: Duration::from_millis(timeout_ms),
        cut,
    };
    if state.drain_tx.try_send(request).is_err() {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    }
    let reply = DrainReply {
        status: "draining".to_owned(),
        timeout_ms,
        cut,
    };
    json_response(StatusCode::OK, &reply)
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupBody {
    dest_dir: Option<String>,
    label: Option<String>,
    retain: Option<usize>,
}

async fn handle_host_backup(state: &ServerState, req: Request<Incoming>) -> Response<Full<Bytes>> {
    let parsed = match read_body_utf8(req, MAX_CONTROL_BODY_BYTES, state.body_read_timeout).await {
        Some(body) if !body.trim().is_empty() => match serde_json::from_str::<BackupBody>(&body) {
            Ok(parsed) => parsed,
            Err(_) => return empty_response(StatusCode::BAD_REQUEST),
        },
        Some(_) => BackupBody::default(),
        None => return empty_response(StatusCode::BAD_REQUEST),
    };

    let backups_dir = match parsed.dest_dir {
        Some(dest) => {
            let path = PathBuf::from(dest);
            if reject_unsafe_path(&path).is_err() {
                return empty_response(StatusCode::BAD_REQUEST);
            }
            path
        }
        None => state.config.state_dir.join("backups"),
    };
    let label = parsed.label.unwrap_or_else(|| "manual".to_owned());
    let retain = parsed.retain.unwrap_or(DEFAULT_BACKUP_RETENTION);

    // Best-effort WAL checkpoint before snapshotting (`VACUUM INTO` handles WAL consistently either way).
    let _ = state.stores.checkpoint_all();
    let settings_json = state.bus.home_stored_settings_json().await;
    let state_dir = state.config.state_dir.clone();

    let result = tokio::task::spawn_blocking(move || {
        create_backup_in(
            &state_dir,
            &backups_dir,
            &label,
            settings_json.as_deref(),
            retain,
        )
    })
    .await;

    match result {
        Ok(Ok(receipt)) => {
            let reply = BackupReply {
                path: receipt.path.display().to_string(),
                databases_copied: receipt.databases_copied,
                included_settings: receipt.included_settings,
                pruned: receipt.pruned,
            };
            json_response(StatusCode::OK, &reply)
        }
        Ok(Err(error)) => json_response(
            StatusCode::BAD_REQUEST,
            &json!({ "error": error.to_string() }),
        ),
        Err(_) => empty_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

async fn handle_unix_admin_route(
    state: &ServerState,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let now = now_unix_ms();
    let (_, owner_identity) = TokenAuth::verify_unix_admin_peer_as(NATIVE_OWNER_PRINCIPAL, now);
    let if_match = match single_header_optional(req.headers(), http::header::IF_MATCH.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let content_type = match single_header_optional(req.headers(), CONTENT_TYPE.as_str()) {
        Ok(val) => val.map(str::to_owned),
        Err(()) => return empty_response(StatusCode::BAD_REQUEST),
    };
    let ingress_req = IngressRequest {
        method: req.method().as_str().to_owned(),
        target_origin: state.config.web_origin.as_str().to_owned(),
        path: req.uri().path().to_owned(),
        query: uri_has_query(req.uri()),
        host: None,
        origin: None,
        upgrade: None,
        content_type,
        if_match,
        sec_fetch_site: None,
        service_worker: None,
    };
    let ingress_cfg = IngressConfig {
        web_origin: state.config.web_origin.as_str().to_owned(),
        loopback: !state.config.web_origin.is_https(),
        user_configured: true,
        owner_configured: true,
        cookie_auth: true,
        preview: state.test_hooks,
        assets: false,
    };
    match ingress::decide(&ingress_req, &ingress_cfg, |role| match role {
        IngressAuthRole::Owner => Some(AuthOutcome::Owner(owner_identity)),
        IngressAuthRole::User => Some(AuthOutcome::Forbidden),
    }) {
        IngressDecision::Admitted {
            identity,
            route: IngressRoute::Admin(op),
        } => serve_admin(state, identity, op, req).await,
        IngressDecision::Reject {
            status,
            headers,
            body,
            ..
        } => {
            let status = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
            let mut builder = Response::builder().status(status);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            builder
                .body(Full::new(Bytes::from_static(body.as_bytes())))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        _ => empty_response(StatusCode::FORBIDDEN),
    }
}

// ============================================================================
// Admin / Browser API / Static Asset Dispatch
// ============================================================================

async fn serve_admin(
    state: &ServerState,
    identity: IngressIdentity,
    op: AdminRoute,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let Ok(operation) = serde_json::to_value(&op) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let kind = operation["kind"].as_str().unwrap_or_default();
    match state
        .bus
        .home_authorizes(
            IngressIdentity {
                principal: identity.principal.clone(),
                exp: identity.exp,
            },
            true,
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => return empty_response(StatusCode::FORBIDDEN),
        Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }

    let limit = body_limit(kind);
    let body = if limit > 0 {
        read_body_utf8(req, limit, state.body_read_timeout).await
    } else {
        None
    };

    match state.bus.home_admin(identity, operation, body).await {
        Ok(reply) => home_response_to_http(reply, false),
        Err(_) => empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }
}

async fn serve_browser_api(
    state: &ServerState,
    identity: IngressIdentity,
    op: BrowserApiRoute,
    req: Request<Incoming>,
    is_head: bool,
) -> Response<Full<Bytes>> {
    let Ok(operation) = serde_json::to_value(&op) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    let kind = operation["kind"].as_str().unwrap_or_default();
    match state
        .bus
        .home_authorizes(
            IngressIdentity {
                principal: identity.principal.clone(),
                exp: identity.exp,
            },
            false,
        )
        .await
    {
        Ok(true) => {}
        Ok(false) => return empty_response(StatusCode::FORBIDDEN),
        Err(_) => return empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }

    let limit = body_limit(kind);
    let body = if limit > 0 {
        read_body_utf8(req, limit, state.body_read_timeout).await
    } else {
        None
    };

    match state.bus.home_browser(identity, operation, body).await {
        Ok(reply) => home_response_to_http(reply, is_head),
        Err(_) => empty_response(StatusCode::SERVICE_UNAVAILABLE),
    }
}

fn home_response_to_http(reply: HomeResponse, is_head: bool) -> Response<Full<Bytes>> {
    match reply {
        HomeResponse::Refused => empty_response(StatusCode::FORBIDDEN),
        HomeResponse::Unsupported => empty_response(StatusCode::NOT_IMPLEMENTED),
        HomeResponse::Http {
            status,
            body,
            revision,
            plain,
        } => {
            let code = StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let mut builder = Response::builder().status(code);
            if let Some(rev) = revision {
                let tag = format!("\"{rev}\"");
                if ingress::revision(&tag).is_some() {
                    builder = builder.header(ETAG, tag);
                }
            }
            if body.is_some() {
                builder = builder.header(
                    CONTENT_TYPE,
                    if plain {
                        "text/plain; charset=utf-8"
                    } else {
                        "application/json"
                    },
                );
            }
            builder = with_security_headers(builder);
            let bytes = if is_head {
                Bytes::new()
            } else {
                body.map_or_else(Bytes::new, Bytes::from)
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

async fn serve_static_asset(
    state: &ServerState,
    plan: &StaticAsset,
    is_head: bool,
) -> Response<Full<Bytes>> {
    if plan.kill {
        if let AssetResponse::Kill { headers, body } = ingress::kill_switch() {
            let mut builder = Response::builder().status(StatusCode::OK);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            return builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR));
        }
        return empty_response(StatusCode::NOT_FOUND);
    }

    let Some(root) = state.assets_dir_canonical.clone() else {
        return empty_response(StatusCode::NOT_FOUND);
    };
    let plan_path = plan.path.clone();
    let Ok(Some((file, rel_path))) =
        tokio::task::spawn_blocking(move || open_static_asset_nofollow(&root, &plan_path)).await
    else {
        return empty_response(StatusCode::NOT_FOUND);
    };

    let content_type = guess_content_type(&rel_path);
    match ingress::asset_response(
        state.config.web_origin.as_str(),
        plan.worker,
        200,
        None,
        content_type,
    ) {
        AssetResponse::Missing => empty_response(StatusCode::NOT_FOUND),
        AssetResponse::Kill { headers, body } => {
            let mut builder = Response::builder().status(StatusCode::OK);
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            let bytes = if is_head {
                Bytes::new()
            } else {
                Bytes::from_static(body.as_bytes())
            };
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
        AssetResponse::Serve { .. } => {
            let Ok(Some(bytes)) = tokio::task::spawn_blocking(move || {
                let meta = file.metadata().ok()?;
                if !meta.is_file() || meta.len() > MAX_STATIC_ASSET_BYTES {
                    return None;
                }
                if is_head {
                    return Some(Bytes::new());
                }
                let mut buf = Vec::new();
                file.take(MAX_STATIC_ASSET_BYTES + 1)
                    .read_to_end(&mut buf)
                    .ok()?;
                if u64::try_from(buf.len()).unwrap_or(u64::MAX) > MAX_STATIC_ASSET_BYTES {
                    return None;
                }
                Some(Bytes::from(buf))
            })
            .await
            else {
                return empty_response(StatusCode::NOT_FOUND);
            };
            let mut builder = Response::builder()
                .status(StatusCode::OK)
                .header(CONTENT_TYPE, content_type);
            for (&name, &value) in &plan.security_headers {
                builder = builder.header(name, value);
            }
            builder
                .body(Full::new(bytes))
                .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
        }
    }
}

/// Opens a regular file inside `root` walking each component with `O_NOFOLLOW`
/// and verifying canonical containment. Refuses symlinks, directories, and `..`.
fn open_static_asset_nofollow(root: &Path, escaped_path: &str) -> Option<(File, PathBuf)> {
    let trimmed = escaped_path.strip_prefix('/')?;
    let rel_raw = if trimmed.is_empty() {
        "index.html"
    } else {
        trimmed
    };
    let mut segments = Vec::new();
    for raw_seg in rel_raw.split('/') {
        let decoded = percent_decode_once(raw_seg)?;
        if decoded.is_empty()
            || matches!(decoded.as_str(), "." | "..")
            || decoded.contains(['/', '\\', '\0'])
            || decoded.chars().any(char::is_control)
        {
            return None;
        }
        segments.push(decoded);
    }
    if segments.is_empty() {
        return None;
    }

    let mut rel_path = PathBuf::new();
    for seg in &segments {
        rel_path.push(seg);
    }
    let candidate = root.join(&rel_path);
    let canonical = fs::canonicalize(&candidate).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }

    let mut dir_fd = openat(
        rustix::fs::CWD,
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    for seg in &segments[..segments.len() - 1] {
        dir_fd = openat(
            &dir_fd,
            seg.as_str(),
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .ok()?;
    }
    let last = segments.last()?;
    let file_fd = openat(
        &dir_fd,
        last.as_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let file = File::from(file_fd);
    let meta = file.metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some((file, rel_path))
}

fn percent_decode_once(segment: &str) -> Option<String> {
    let mut out = Vec::with_capacity(segment.len());
    let mut bytes = segment.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hi = char::from(bytes.next()?).to_digit(16)?;
            let lo = char::from(bytes.next()?).to_digit(16)?;
            out.push(u8::try_from(hi * 16 + lo).ok()?);
        } else {
            out.push(b);
        }
    }
    String::from_utf8(out).ok()
}

fn guess_content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("wasm") => "application/wasm",
        Some("woff2") => "font/woff2",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

// ============================================================================
// HTTP Helpers
// ============================================================================

fn build_tcp_ingress_request(
    config: &HostConfig,
    req: &Request<Incoming>,
) -> Result<IngressRequest, ()> {
    let headers = req.headers();
    let host = single_header_optional(headers, HOST.as_str())?.map(str::to_owned);
    let origin = single_header_optional(headers, ORIGIN.as_str())?.map(str::to_owned);
    let upgrade = single_header_optional(headers, UPGRADE.as_str())?.map(str::to_owned);
    let content_type = single_header_optional(headers, CONTENT_TYPE.as_str())?.map(str::to_owned);
    let if_match =
        single_header_optional(headers, http::header::IF_MATCH.as_str())?.map(str::to_owned);
    let sec_fetch_site = single_header_optional(headers, "sec-fetch-site")?.map(str::to_owned);
    let service_worker = single_header_optional(headers, "service-worker")?.map(str::to_owned);

    let scheme = if config.web_origin.is_https() {
        "https"
    } else {
        "http"
    };
    let target_origin = host
        .as_deref()
        .filter(|h| {
            !h.is_empty()
                && !h
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '/' | '@' | '?' | '#'))
        })
        .and_then(|h| Url::parse(&format!("{scheme}://{h}/")).ok())
        .filter(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .map_or_default(|url| url.origin().ascii_serialization());

    Ok(IngressRequest {
        method: req.method().as_str().to_owned(),
        target_origin,
        path: req.uri().path().to_owned(),
        query: uri_has_query(req.uri()),
        host,
        origin,
        upgrade,
        content_type,
        if_match,
        sec_fetch_site,
        service_worker,
    })
}

fn uri_has_query(uri: &http::Uri) -> bool {
    uri.query().is_some()
        || uri
            .path_and_query()
            .is_some_and(|pq| pq.as_str().contains('?'))
}

fn single_header_optional<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, ()> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

async fn read_body_utf8(req: Request<Incoming>, limit: usize, timeout: Duration) -> Option<String> {
    tokio::time::timeout(timeout, async {
        let mut body = req.into_body();
        let mut bytes = Vec::new();
        while let Some(frame) = body.frame().await {
            let frame = frame.ok()?;
            if let Ok(data) = frame.into_data() {
                if bytes.len().saturating_add(data.len()) > limit {
                    return None;
                }
                bytes.extend_from_slice(&data);
            }
        }
        String::from_utf8(bytes).ok()
    })
    .await
    .ok()
    .flatten()
}

fn with_security_headers(mut builder: http::response::Builder) -> http::response::Builder {
    for (name, value) in ingress::security_headers() {
        if let (Ok(hname), Ok(hval)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            builder = builder.header(hname, hval);
        }
    }
    builder
}

fn empty_response(status: StatusCode) -> Response<Full<Bytes>> {
    with_security_headers(Response::builder().status(status))
        .body(Full::new(Bytes::new()))
        .unwrap_or_else(|_| Response::new(Full::new(Bytes::new())))
}

fn method_not_allowed(allow: &'static str) -> Response<Full<Bytes>> {
    with_security_headers(
        Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(http::header::ALLOW, allow),
    )
    .body(Full::new(Bytes::new()))
    .unwrap_or_else(|_| empty_response(StatusCode::METHOD_NOT_ALLOWED))
}

fn json_response(status: StatusCode, value: &impl Serialize) -> Response<Full<Bytes>> {
    let Ok(body) = serde_json::to_string(value) else {
        return empty_response(StatusCode::INTERNAL_SERVER_ERROR);
    };
    with_security_headers(
        Response::builder()
            .status(status)
            .header(CONTENT_TYPE, "application/json"),
    )
    .body(Full::new(Bytes::from(body)))
    .unwrap_or_else(|_| empty_response(StatusCode::INTERNAL_SERVER_ERROR))
}
