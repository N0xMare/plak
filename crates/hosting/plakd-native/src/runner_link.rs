//! In-process `RunnerLink` WebSocket rendezvous relay mirroring
//! `deploy/cloudflare/runner-link/src/worker.mjs` over `tokio` +
//! `tokio-tungstenite`, implementing `plakd_core::runner::channel::RelayLegOpener`
//! directly in-process with zero extra loopback hop for the host side.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt as _, StreamExt as _};
use http::{HeaderMap, HeaderValue, StatusCode};
use plakd_core::line::actor::{HostError, LocalFuture};
use plakd_core::runner::RunnerBusy;
use plakd_core::runner::channel::{RelayGuard, RelayLegOpener, RelayMessage, RelaySocket};
use plakd_wire_types::machines::Readings;
use plakous::model::{Clock, SystemClock};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::tungstenite::protocol::{Message, WebSocketConfig};

use crate::io_file::read_private_bytes;

const ROLE_HEADER: &str = "plak-runner-role";
const CHANNEL_HEADER: &str = "plak-runner-channel";
const CHANNELS_HEADER: &str = "plak-runner-channels";
/// Asks a runner's primary leg for its machine's load and, as `2`, its
/// readings.
pub(crate) const LOAD_RESPONSE_HEADER: &str = "plak-runner-load";
pub(crate) const LOAD_RESPONSE: &str = "2";

const PROBE: &str = "edge-probe-v1";
const IDLE: &str = "edge-idle-v1";
const READY: &str = "edge-ready-v1";
const READ: &str = "edge-read-v1:";
const CREDIT: &str = "edge-credit-v1";
const OPEN: &str = "edge-open-v2:";
const LOAD: &str = "edge-load-v1:";

/// Maximum binary chunk size forwarded by the relay (32 KiB).
pub const CHUNK_BYTES: usize = 32 * 1024;
/// Maximum unacknowledged binary chunks in flight per direction.
pub const RELAY_WINDOW: usize = 8;
/// Receipt prefix length (lowercase UUID string).
pub const RECEIPT_BYTES: usize = 36;
/// Default maximum concurrent hosted channels per runner machine.
pub const DEFAULT_MAX_CHANNELS: usize = 128;
/// Absolute upper bound on concurrent channels per runner machine.
pub const CHANNEL_LIMIT: usize = 256;
/// Default cap when a runner primary leg omits its channel cap header.
pub const UNDECLARED_RUNNER_CHANNELS: usize = 32;
/// Default timeout waiting for a runner to dial back a requested channel leg.
pub const DEFAULT_OPEN_TIMEOUT: Duration = Duration::from_secs(16);
/// Default timeout for completing an inbound runner WebSocket handshake.
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Default cap on concurrent in-flight WebSocket handshakes.
pub const DEFAULT_MAX_PENDING_HANDSHAKES: usize = 128;

const DEFAULT_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TOKEN_FILE_BYTES: usize = 4096;
const MAX_LOAD_MESSAGE_BYTES: usize = 4096;

/// Failure loading or parsing the runner-link outer relay authentication token.
#[derive(Debug, thiserror::Error)]
pub enum RelayAuthError {
    /// Token file contents are empty or malformed.
    #[error("invalid runner relay token format")]
    InvalidToken,
    /// Underlying filesystem or permission failure.
    #[error("runner relay token I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Outer relay authentication policy for `/v1/<deployment>/<machine>/<home>`.
///
/// Always uses a dedicated runner-relay secret separate from user/owner API
/// bearer tokens so runner credentials and client tokens never share a domain.
#[derive(Clone)]
pub enum RelayAuth {
    /// Single-line `Authorization: Bearer <token>` file (hashed as SHA-256).
    Bearer([u8; 32]),
    /// Two-line `cf-access-client-id` + `cf-access-client-secret` file (hashed as SHA-256).
    Access {
        /// SHA-256 of `cf-access-client-id`.
        id: [u8; 32],
        /// SHA-256 of `cf-access-client-secret`.
        secret: [u8; 32],
    },
}

impl std::fmt::Debug for RelayAuth {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Bearer(_) => formatter.write_str("RelayAuth::Bearer(<redacted>)"),
            Self::Access { .. } => formatter.write_str("RelayAuth::Access(<redacted>)"),
        }
    }
}

impl RelayAuth {
    /// Loads a `0600` `runner-relay.token` file (either 1-line Bearer token or
    /// 2-line Cloudflare Access id/secret).
    pub fn load_file(path: &Path) -> Result<Self, RelayAuthError> {
        let raw = read_private_bytes(path, MAX_TOKEN_FILE_BYTES)?;
        Self::from_token_bytes(&raw)
    }

    /// Parses raw token bytes (1-line Bearer token or 2-line CF Access id/secret).
    pub fn from_token_bytes(raw: &[u8]) -> Result<Self, RelayAuthError> {
        let text = std::str::from_utf8(raw).map_err(|_| RelayAuthError::InvalidToken)?;
        let trimmed = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(text);
        if trimmed.is_empty() {
            return Err(RelayAuthError::InvalidToken);
        }
        let lines: Vec<&str> = trimmed
            .split('\n')
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect();
        let valid = |value: &str| !value.is_empty() && value.bytes().all(|b| b.is_ascii_graphic());
        match lines.as_slice() {
            [bearer] if valid(bearer) => Ok(Self::Bearer(sha256_array(bearer.as_bytes()))),
            [id, secret] if valid(id) && valid(secret) => Ok(Self::Access {
                id: sha256_array(id.as_bytes()),
                secret: sha256_array(secret.as_bytes()),
            }),
            _ => Err(RelayAuthError::InvalidToken),
        }
    }

    fn verify(&self, headers: &HeaderMap) -> bool {
        match self {
            Self::Bearer(expected) => {
                let Ok(Some(value)) =
                    single_header_optional_str(headers, http::header::AUTHORIZATION.as_str())
                else {
                    return false;
                };
                let Some(token) = value.strip_prefix("Bearer ") else {
                    return false;
                };
                if token.is_empty() || !token.bytes().all(|b| b.is_ascii_graphic()) {
                    return false;
                }
                let actual = sha256_array(token.as_bytes());
                bool::from(actual.ct_eq(expected))
            }
            Self::Access { id, secret } => {
                let Ok(Some(got_id)) = single_header_optional_str(headers, "cf-access-client-id")
                else {
                    return false;
                };
                let Ok(Some(got_secret)) =
                    single_header_optional_str(headers, "cf-access-client-secret")
                else {
                    return false;
                };
                let id_ok = sha256_array(got_id.as_bytes()).ct_eq(id);
                let secret_ok = sha256_array(got_secret.as_bytes()).ct_eq(secret);
                bool::from(id_ok & secret_ok)
            }
        }
    }
}

/// Last load sample reported by a runner primary leg via `edge-load-v1:<json>`.
#[derive(Clone, Debug, PartialEq)]
pub struct RunnerLoad {
    /// Active jobs on the runner machine.
    pub jobs: Option<u64>,
    /// One-minute load average.
    pub load1: Option<f64>,
    /// Memory currently in use in bytes.
    pub mem_used: Option<u64>,
    /// Total machine memory in bytes.
    pub mem_total: Option<u64>,
    /// Unix timestamp in milliseconds when this sample was recorded.
    pub sampled_at_ms: i64,
    /// The machine's readings, from a runner that takes them.
    pub readings: Option<Readings>,
}

/// Live presence and load view of one runner machine.
#[derive(Clone, Debug, PartialEq)]
pub struct RunnerPresenceInfo {
    /// True when the runner's primary leg is currently connected.
    pub online: bool,
    /// Currently reserved (waiting + paired) hosted channels.
    pub channels: usize,
    /// Effective channel cap when online.
    pub cap: Option<usize>,
    /// Last validated load report from the runner, if any.
    pub load: Option<RunnerLoad>,
    /// Last activity timestamp in Unix milliseconds, if ever observed online.
    pub last_seen_ms: Option<i64>,
}

/// Route key identifying one runner home slot: `(deployment, machine_hex, home_uuid)`.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct MachineKey {
    deployment: String,
    machine: String,
    home: String,
}

/// Validated upgrade metadata returned by [`RunnerLink::validate_upgrade`].
#[derive(Clone, Debug)]
pub struct AdmittedUpgrade {
    key: MachineKey,
    route: String,
    channel: Option<String>,
    declared_cap: Option<usize>,
}

impl AdmittedUpgrade {
    /// True when this upgrade is a primary runner leg (which should receive the
    /// `plak-runner-load: 2` response header).
    pub const fn is_primary(&self) -> bool {
        self.channel.is_none()
    }
}

struct PrimaryState {
    leg_id: String,
    route: String,
    cap: usize,
    open_tx: mpsc::Sender<String>,
    shutdown_tx: Option<oneshot::Sender<()>>,
    load: Option<RunnerLoad>,
    last_seen_ms: i64,
}

enum HostOutbound {
    Text(String),
    Binary(Vec<u8>),
    Close,
}

struct PairedHostEndpoints {
    to_host_rx: mpsc::Receiver<RelayMessage>,
    from_host_tx: mpsc::Sender<HostOutbound>,
}

struct PendingChannel {
    primary_leg_id: String,
    route: String,
    paired_tx: oneshot::Sender<PairedHostEndpoints>,
}

#[derive(Default)]
struct MachineEntry {
    primary: Option<PrimaryState>,
    active_channels: usize,
    pending: HashMap<String, PendingChannel>,
    last_seen_ms: Option<i64>,
}

/// In-process WebSocket rendezvous relay and host-side [`RelayLegOpener`].
pub struct RunnerLink {
    auth: RelayAuth,
    max_channels: usize,
    open_timeout: Duration,
    handshake_timeout: Duration,
    handshake_permits: Arc<Semaphore>,
    machines: Mutex<HashMap<MachineKey, MachineEntry>>,
}

impl RunnerLink {
    /// Creates a new in-process runner-link relay with default bounds (128
    /// channels per machine, 16-second channel dial-back window, 10-second
    /// WebSocket handshake timeout, 128 concurrent pending handshakes).
    pub fn new(auth: RelayAuth) -> Arc<Self> {
        Arc::new(Self {
            auth,
            max_channels: DEFAULT_MAX_CHANNELS,
            open_timeout: DEFAULT_OPEN_TIMEOUT,
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            handshake_permits: Arc::new(Semaphore::new(DEFAULT_MAX_PENDING_HANDSHAKES)),
            machines: Mutex::new(HashMap::new()),
        })
    }

    /// Configures the deployment-level channel cap per machine (clamped to
    /// `1..=CHANNEL_LIMIT`).
    #[must_use]
    pub fn with_max_channels(mut self: Arc<Self>, max_channels: usize) -> Arc<Self> {
        let clamped = max_channels.clamp(1, CHANNEL_LIMIT);
        if let Some(inner) = Arc::get_mut(&mut self) {
            inner.max_channels = clamped;
        }
        self
    }

    /// Configures how long `open_leg` waits for the runner to dial back a
    /// channel leg.
    #[must_use]
    pub fn with_open_timeout(mut self: Arc<Self>, timeout: Duration) -> Arc<Self> {
        if let Some(inner) = Arc::get_mut(&mut self) {
            inner.open_timeout = timeout;
        }
        self
    }

    /// Configures how long an inbound TCP connection has to complete the
    /// WebSocket upgrade handshake before being dropped.
    #[must_use]
    pub fn with_handshake_timeout(mut self: Arc<Self>, timeout: Duration) -> Arc<Self> {
        if let Some(inner) = Arc::get_mut(&mut self) {
            inner.handshake_timeout = timeout;
        }
        self
    }

    /// Configures the maximum number of concurrent in-flight WebSocket
    /// handshakes (clamped to `>= 1`).
    #[must_use]
    pub fn with_max_pending_handshakes(mut self: Arc<Self>, max_pending: usize) -> Arc<Self> {
        if let Some(inner) = Arc::get_mut(&mut self) {
            inner.handshake_permits = Arc::new(Semaphore::new(max_pending.max(1)));
        }
        self
    }

    /// Creates a `LocalSet`-friendly [`RelayLegOpener`] backed by this relay.
    pub fn opener(self: &Arc<Self>) -> Rc<NativeRelayOpener> {
        Rc::new(NativeRelayOpener {
            link: Arc::clone(self),
        })
    }

    /// Returns the WebSocket configuration matching the relay chunk/receipt limits.
    pub fn websocket_config() -> WebSocketConfig {
        WebSocketConfig::default()
            .read_buffer_size(CHUNK_BYTES)
            .write_buffer_size(0)
            .max_write_buffer_size(CHUNK_BYTES + 4096)
            .max_frame_size(Some(CHUNK_BYTES + RECEIPT_BYTES))
            .max_message_size(Some(CHUNK_BYTES + RECEIPT_BYTES))
    }

    /// Validates an incoming runner WebSocket upgrade request's path, query,
    /// outer authentication, role, and channel headers.
    pub fn validate_upgrade(
        &self,
        path: &str,
        query: Option<&str>,
        headers: &HeaderMap,
    ) -> Result<AdmittedUpgrade, StatusCode> {
        if query.is_some_and(|q| !q.is_empty()) {
            return Err(StatusCode::NOT_FOUND);
        }
        let (deployment, machine, home) = parse_route(path).ok_or(StatusCode::NOT_FOUND)?;
        let role =
            single_header_optional_str(headers, ROLE_HEADER).map_err(|()| StatusCode::NOT_FOUND)?;
        if role != Some("runner") {
            return Err(StatusCode::NOT_FOUND);
        }
        if !self.auth.verify(headers) {
            return Err(StatusCode::FORBIDDEN);
        }
        let channel = match single_header_optional_str(headers, CHANNEL_HEADER)
            .map_err(|()| StatusCode::NOT_FOUND)?
        {
            Some(text) => {
                if !is_lowercase_uuid(text) {
                    return Err(StatusCode::NOT_FOUND);
                }
                Some(text.to_owned())
            }
            None => None,
        };
        let declared_cap = if channel.is_none() {
            parse_declared_cap(headers)?
        } else {
            None
        };
        let key = MachineKey {
            deployment,
            machine,
            home,
        };
        if let Some(channel_id) = &channel {
            let machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
            let matching = machines.get(&key).is_some_and(|entry| {
                entry.primary.as_ref().is_some_and(|primary| {
                    entry.pending.get(channel_id).is_some_and(|pending| {
                        pending.primary_leg_id == primary.leg_id && pending.route == path
                    })
                })
            });
            if !matching {
                return Err(StatusCode::NOT_FOUND);
            }
        }
        Ok(AdmittedUpgrade {
            key,
            route: path.to_owned(),
            channel,
            declared_cap,
        })
    }

    /// Accepts one raw TCP connection, performs a bounded WebSocket handshake
    /// with full admission checks, and drives the primary or channel leg until close.
    pub async fn accept_tcp(self: &Arc<Self>, stream: TcpStream) -> io::Result<()> {
        let Ok(permit) = Arc::clone(&self.handshake_permits).try_acquire_owned() else {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "too many concurrent runner WebSocket handshakes",
            ));
        };
        let _ = stream.set_nodelay(true);
        let mut admitted: Option<AdmittedUpgrade> = None;
        let link = Arc::clone(self);
        #[allow(
            clippy::result_large_err,
            reason = "tokio-tungstenite accept_hdr_async callback fixes Err = ErrorResponse"
        )]
        let callback =
            |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
                let uri = request.uri();
                match link.validate_upgrade(uri.path(), uri.query(), request.headers()) {
                    Ok(upgrade) => {
                        if upgrade.is_primary() {
                            response.headers_mut().insert(
                                LOAD_RESPONSE_HEADER,
                                HeaderValue::from_static(LOAD_RESPONSE),
                            );
                        }
                        admitted = Some(upgrade);
                        Ok(response)
                    }
                    Err(status) => {
                        let mut reply = ErrorResponse::new(None);
                        *reply.status_mut() = status;
                        Err(reply)
                    }
                }
            };
        let ws = tokio::time::timeout(
            self.handshake_timeout,
            tokio_tungstenite::accept_hdr_async_with_config(
                stream,
                callback,
                Some(Self::websocket_config()),
            ),
        )
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "runner WebSocket handshake timed out",
            )
        })?
        .map_err(|_| io::Error::other("runner WebSocket upgrade refused"))?;
        drop(permit);
        let Some(admitted) = admitted else {
            return Err(io::Error::other("missing runner admission"));
        };
        self.serve_upgraded(admitted, ws).await;
        Ok(())
    }

    /// Runs an accept loop on `listener`, spawning a task per incoming runner
    /// connection and recovering from transient `accept` errors (such as `EMFILE`).
    pub async fn serve_listener(self: Arc<Self>, listener: TcpListener) {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let link = Arc::clone(&self);
                    tokio::spawn(async move {
                        let _ = link.accept_tcp(stream).await;
                    });
                }
                Err(error) => {
                    tracing::warn!(
                        target: "plakd_native::runner_link",
                        "runner listener accept failed: {error}"
                    );
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    /// Drives an already-upgraded runner WebSocket stream (primary or channel leg).
    pub async fn serve_upgraded<S>(
        self: &Arc<Self>,
        admitted: AdmittedUpgrade,
        ws: WebSocketStream<S>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        if let Some(channel_id) = admitted.channel {
            self.serve_channel_leg(admitted.key, admitted.route, channel_id, ws)
                .await;
        } else {
            self.serve_primary_leg(admitted.key, admitted.route, admitted.declared_cap, ws)
                .await;
        }
    }

    /// Force-closes any active primary leg and cancels pending channel dial-backs
    /// for `(deployment, machine, home)`. Returns `true` when an active primary
    /// leg was present and signaled to close.
    pub fn disconnect_machine(&self, deployment: &str, machine: &str, home: &str) -> bool {
        let key = MachineKey {
            deployment: deployment.to_owned(),
            machine: machine.to_owned(),
            home: home.to_owned(),
        };
        let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = machines.get_mut(&key) else {
            return false;
        };
        let Some(mut primary) = entry.primary.take() else {
            return false;
        };
        if let Some(tx) = primary.shutdown_tx.take() {
            let _ = tx.send(());
        }
        cancel_pending_for_primary(entry, &primary.leg_id);
        entry.last_seen_ms = Some(now_ms());
        true
    }

    /// Returns live online status, active channel count, cap, and last load sample
    /// for `(deployment, machine, home)`.
    pub fn runner_presence(
        &self,
        deployment: &str,
        machine: &str,
        home: &str,
    ) -> RunnerPresenceInfo {
        let key = MachineKey {
            deployment: deployment.to_owned(),
            machine: machine.to_owned(),
            home: home.to_owned(),
        };
        let machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(entry) = machines.get(&key) else {
            return RunnerPresenceInfo {
                online: false,
                channels: 0,
                cap: None,
                load: None,
                last_seen_ms: None,
            };
        };
        match &entry.primary {
            Some(primary) => RunnerPresenceInfo {
                online: true,
                channels: entry.active_channels,
                cap: Some(primary.cap),
                load: primary.load.clone(),
                last_seen_ms: Some(primary.last_seen_ms),
            },
            None => RunnerPresenceInfo {
                online: false,
                channels: entry.active_channels,
                cap: None,
                load: None,
                last_seen_ms: entry.last_seen_ms,
            },
        }
    }

    /// Opens one in-process hosted channel leg toward `(deployment, machine, path)`.
    ///
    /// Returns `Box::new(RunnerBusy(...))` immediately when the runner has
    /// reached its channel cap.
    pub async fn open_hosted_leg(
        self: &Arc<Self>,
        deployment: &str,
        machine: &str,
        path: &str,
    ) -> Result<Rc<dyn RelaySocket>, HostError> {
        let Some((route_deployment, route_machine, home)) = parse_route(path) else {
            return Err("invalid runner route".into());
        };
        if route_deployment != deployment || route_machine != machine {
            return Err("runner route does not match deployment and machine".into());
        }
        let key = MachineKey {
            deployment: route_deployment,
            machine: route_machine,
            home,
        };
        let channel_id = uuid::Uuid::new_v4().to_string();
        let (paired_tx, paired_rx) = oneshot::channel();

        let open_tx = {
            let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(entry) = machines.get_mut(&key) else {
                return Err("runner is offline".into());
            };
            let Some(primary) = &entry.primary else {
                return Err("runner is offline".into());
            };
            if primary.route != path {
                return Err("runner is offline for this route".into());
            }
            if entry.active_channels >= primary.cap {
                return Err(Box::new(RunnerBusy(format!(
                    "runner channel cap reached ({}/{})",
                    entry.active_channels, primary.cap
                ))));
            }
            entry.active_channels += 1;
            let open_tx = primary.open_tx.clone();
            let primary_leg_id = primary.leg_id.clone();
            entry.pending.insert(
                channel_id.clone(),
                PendingChannel {
                    primary_leg_id,
                    route: path.to_owned(),
                    paired_tx,
                },
            );
            open_tx
        };

        let pending_guard = PendingGuard {
            link: Arc::clone(self),
            key,
            channel_id: channel_id.clone(),
        };

        if open_tx.try_send(channel_id).is_err() {
            return Err("runner primary leg is unavailable".into());
        }

        let endpoints = match tokio::time::timeout(self.open_timeout, paired_rx).await {
            Ok(Ok(endpoints)) => endpoints,
            Ok(Err(_)) => return Err("runner disconnected while opening channel".into()),
            Err(_) => return Err("runner channel dial-back timed out".into()),
        };

        // `serve_channel_leg` already removed `channel_id` from `pending` and took slot ownership.
        drop(pending_guard);

        Ok(Rc::new(InProcessRelaySocket {
            from_host_tx: RefCell::new(Some(endpoints.from_host_tx)),
            to_host_rx: RefCell::new(Some(endpoints.to_host_rx)),
        }))
    }

    async fn serve_primary_leg<S>(
        self: &Arc<Self>,
        key: MachineKey,
        route: String,
        declared_cap: Option<usize>,
        mut ws: WebSocketStream<S>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let leg_id = uuid::Uuid::new_v4().to_string();
        let cap = self
            .max_channels
            .min(declared_cap.unwrap_or(UNDECLARED_RUNNER_CHANNELS));
        let (open_tx, mut open_rx) = mpsc::channel::<String>(cap.max(1));
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        let connected_at = now_ms();

        {
            let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
            let entry = machines.entry(key.clone()).or_default();
            if let Some(mut old) = entry.primary.take() {
                if let Some(tx) = old.shutdown_tx.take() {
                    let _ = tx.send(());
                }
                cancel_pending_for_primary(entry, &old.leg_id);
            }
            entry.last_seen_ms = Some(connected_at);
            entry.primary = Some(PrimaryState {
                leg_id: leg_id.clone(),
                route,
                cap,
                open_tx,
                shutdown_tx: Some(shutdown_tx),
                load: None,
                last_seen_ms: connected_at,
            });
        }

        loop {
            tokio::select! {
                _ = &mut shutdown_rx => {
                    close_ws_bounded(&mut ws).await;
                    break;
                }
                Some(channel_id) = open_rx.recv() => {
                    if ws.send(Message::Text(format!("{OPEN}{channel_id}").into())).await.is_err() {
                        break;
                    }
                }
                msg = ws.next() => {
                    match msg {
                        Some(Ok(Message::Text(text))) if text == PROBE => {
                            self.touch_primary(&key, &leg_id);
                            if ws.send(Message::Text(IDLE.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Text(text))) if text.starts_with(LOAD) => {
                            if let Some(load) = parse_machine_load(&text) {
                                self.record_load(&key, &leg_id, load);
                            } else {
                                close_ws_bounded(&mut ws).await;
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            self.touch_primary(&key, &leg_id);
                            if ws.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {
                            self.touch_primary(&key, &leg_id);
                        }
                        _ => {
                            close_ws_bounded(&mut ws).await;
                            break;
                        }
                    }
                }
            }
        }

        let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = machines.get_mut(&key)
            && entry
                .primary
                .as_ref()
                .is_some_and(|primary| primary.leg_id == leg_id)
        {
            entry.primary = None;
            entry.last_seen_ms = Some(now_ms());
            cancel_pending_for_primary(entry, &leg_id);
        }
    }

    async fn serve_channel_leg<S>(
        self: &Arc<Self>,
        key: MachineKey,
        route: String,
        channel_id: String,
        mut ws: WebSocketStream<S>,
    ) where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let pending = {
            let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
            machines.get_mut(&key).and_then(|entry| {
                let primary_leg_id = entry.primary.as_ref().map(|p| p.leg_id.as_str())?;
                let matches = entry
                    .pending
                    .get(&channel_id)
                    .is_some_and(|p| p.primary_leg_id == primary_leg_id && p.route == route);
                matches.then(|| entry.pending.remove(&channel_id)).flatten()
            })
        };
        let Some(pending) = pending else {
            close_ws_bounded(&mut ws).await;
            return;
        };

        // Owns the active_channels slot from this point until the channel closes.
        let _slot_guard = SlotGuard {
            link: Arc::clone(self),
            key,
        };

        let (to_host_tx, to_host_rx) = mpsc::channel(RELAY_WINDOW * 4 + 8);
        let (from_host_tx, mut from_host_rx) = mpsc::channel(RELAY_WINDOW * 4 + 16);

        // Enqueue `edge-ready-v1` for the host BEFORE resolving `open_hosted_leg`
        // so `Channel::attach` observes it as soon as `listen()` starts.
        if to_host_tx
            .try_send(RelayMessage::Text(READY.to_owned()))
            .is_err()
        {
            close_ws_bounded(&mut ws).await;
            return;
        }
        if ws.send(Message::Text(READY.into())).await.is_err() {
            close_ws_bounded(&mut ws).await;
            return;
        }
        if pending
            .paired_tx
            .send(PairedHostEndpoints {
                to_host_rx,
                from_host_tx,
            })
            .is_err()
        {
            close_ws_bounded(&mut ws).await;
            return;
        }

        // Credit-windowed bidirectional forwarding matching `worker.mjs`.
        let mut runner_pending: VecDeque<String> = VecDeque::new();
        let mut host_pending: VecDeque<String> = VecDeque::new();

        loop {
            tokio::select! {
                runner_msg = ws.next() => {
                    match runner_msg {
                        Some(Ok(Message::Binary(bytes))) => {
                            if bytes.is_empty() || bytes.len() > CHUNK_BYTES || runner_pending.len() >= RELAY_WINDOW {
                                break;
                            }
                            let receipt = uuid::Uuid::new_v4().to_string();
                            let mut framed = Vec::with_capacity(RECEIPT_BYTES + bytes.len());
                            framed.extend_from_slice(receipt.as_bytes());
                            framed.extend_from_slice(&bytes);
                            runner_pending.push_back(receipt);
                            if to_host_tx.send(RelayMessage::Binary(framed)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Text(text))) => {
                            if text == PROBE {
                                if ws.send(Message::Text(IDLE.into())).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            let Some(receipt) = text.strip_prefix(READ) else {
                                break;
                            };
                            if host_pending.front().map(String::as_str) != Some(receipt) {
                                break;
                            }
                            host_pending.pop_front();
                            if to_host_tx.send(RelayMessage::Text(CREDIT.to_owned())).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Ping(payload))) => {
                            if ws.send(Message::Pong(payload)).await.is_err() {
                                break;
                            }
                        }
                        Some(Ok(Message::Pong(_))) => {}
                        _ => break,
                    }
                }
                host_msg = from_host_rx.recv() => {
                    match host_msg {
                        Some(HostOutbound::Binary(bytes)) => {
                            if bytes.is_empty() || bytes.len() > CHUNK_BYTES || host_pending.len() >= RELAY_WINDOW {
                                break;
                            }
                            let receipt = uuid::Uuid::new_v4().to_string();
                            let mut framed = Vec::with_capacity(RECEIPT_BYTES + bytes.len());
                            framed.extend_from_slice(receipt.as_bytes());
                            framed.extend_from_slice(&bytes);
                            host_pending.push_back(receipt);
                            if ws.send(Message::Binary(framed.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(HostOutbound::Text(text)) => {
                            let Some(receipt) = text.strip_prefix(READ) else {
                                break;
                            };
                            if runner_pending.front().map(String::as_str) != Some(receipt) {
                                break;
                            }
                            runner_pending.pop_front();
                            if ws.send(Message::Text(CREDIT.into())).await.is_err() {
                                break;
                            }
                        }
                        Some(HostOutbound::Close) | None => break,
                    }
                }
            }
        }

        close_ws_bounded(&mut ws).await;
    }

    fn touch_primary(&self, key: &MachineKey, leg_id: &str) {
        let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = machines.get_mut(key)
            && let Some(primary) = entry.primary.as_mut()
            && primary.leg_id == leg_id
        {
            let now = now_ms();
            primary.last_seen_ms = now;
            entry.last_seen_ms = Some(now);
        }
    }

    fn record_load(&self, key: &MachineKey, leg_id: &str, load: RunnerLoad) {
        let mut machines = self.machines.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = machines.get_mut(key)
            && let Some(primary) = entry.primary.as_mut()
            && primary.leg_id == leg_id
        {
            primary.last_seen_ms = load.sampled_at_ms;
            entry.last_seen_ms = Some(load.sampled_at_ms);
            primary.load = Some(load);
        }
    }
}

/// Decrements `active_channels` if `channel_id` is still in `pending` when
/// `open_hosted_leg` fails, times out, or is dropped before pairing.
struct PendingGuard {
    link: Arc<RunnerLink>,
    key: MachineKey,
    channel_id: String,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let mut machines = self
            .link
            .machines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = machines.get_mut(&self.key)
            && entry.pending.remove(&self.channel_id).is_some()
        {
            entry.active_channels = entry.active_channels.saturating_sub(1);
        }
    }
}

/// Releases one reserved channel slot when a paired channel leg ends.
struct SlotGuard {
    link: Arc<RunnerLink>,
    key: MachineKey,
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let mut machines = self
            .link
            .machines
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = machines.get_mut(&self.key) {
            entry.active_channels = entry.active_channels.saturating_sub(1);
        }
    }
}

fn cancel_pending_for_primary(entry: &mut MachineEntry, primary_leg_id: &str) {
    let before = entry.pending.len();
    entry
        .pending
        .retain(|_, pending| pending.primary_leg_id != primary_leg_id);
    let removed = before - entry.pending.len();
    entry.active_channels = entry.active_channels.saturating_sub(removed);
}

/// `plakd_core::runner::channel::RelayLegOpener` implementation backed by an
/// in-process [`RunnerLink`] (for use inside a `tokio::task::LocalSet`).
pub struct NativeRelayOpener {
    link: Arc<RunnerLink>,
}

impl RelayLegOpener for NativeRelayOpener {
    fn open_leg<'a>(
        &'a self,
        deployment: &'a str,
        machine: &'a str,
        path: &'a str,
    ) -> LocalFuture<'a, Result<Rc<dyn RelaySocket>, HostError>> {
        Box::pin(self.link.open_hosted_leg(deployment, machine, path))
    }

    fn spawn(&self, task: LocalFuture<'static, ()>) {
        tokio::task::spawn_local(task);
    }

    fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
        Box::pin(tokio::time::sleep(Duration::from_millis(ms)))
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::new(SystemClock)
    }

    fn report(&self, message: &str) {
        tracing::warn!(target: "plakd_native::runner_link", "{message}");
    }
}

struct InProcessRelaySocket {
    from_host_tx: RefCell<Option<mpsc::Sender<HostOutbound>>>,
    to_host_rx: RefCell<Option<mpsc::Receiver<RelayMessage>>>,
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl RelaySocket for InProcessRelaySocket {
    fn send_text(&self, text: &str) -> Result<(), HostError> {
        let guard = self.from_host_tx.borrow();
        let Some(tx) = guard.as_ref() else {
            return Err("relay socket closed".into());
        };
        tx.try_send(HostOutbound::Text(text.to_owned()))
            .map_err(|_| HostError::from("relay channel full or closed"))
    }

    fn send_bytes(&self, bytes: &[u8]) -> Result<(), HostError> {
        let guard = self.from_host_tx.borrow();
        let Some(tx) = guard.as_ref() else {
            return Err("relay socket closed".into());
        };
        tx.try_send(HostOutbound::Binary(bytes.to_vec()))
            .map_err(|_| HostError::from("relay channel full or closed"))
    }

    fn close(&self) {
        if let Some(tx) = self.from_host_tx.borrow_mut().take() {
            let _ = tx.try_send(HostOutbound::Close);
        }
    }

    fn listen(
        &self,
        mut on_message: Box<dyn FnMut(Result<RelayMessage, HostError>)>,
        mut on_closed: Box<dyn FnMut()>,
    ) -> RelayGuard {
        let Some(mut rx) = self.to_host_rx.borrow_mut().take() else {
            return RelayGuard::new(());
        };
        let handle = tokio::task::spawn_local(async move {
            while let Some(message) = rx.recv().await {
                on_message(Ok(message));
            }
            on_closed();
        });
        RelayGuard::new(AbortOnDrop(handle))
    }
}

async fn close_ws_bounded<S>(ws: &mut WebSocketStream<S>)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let _ = tokio::time::timeout(DEFAULT_CLOSE_TIMEOUT, ws.close(None)).await;
}

fn single_header_optional_str<'a>(
    headers: &'a HeaderMap,
    name: &str,
) -> Result<Option<&'a str>, ()> {
    let mut iter = headers.get_all(name).iter();
    let Some(first) = iter.next() else {
        return Ok(None);
    };
    if iter.next().is_some() {
        return Err(());
    }
    first.to_str().map(Some).map_err(|_| ())
}

fn parse_route(path: &str) -> Option<(String, String, String)> {
    let mut parts = path.split('/');
    let (Some(""), Some("v1"), Some(deployment), Some(machine), Some(home), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    if !(1..=63).contains(&deployment.len())
        || !deployment
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        || machine.len() != 64
        || !machine
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || !is_lowercase_uuid(home)
    {
        return None;
    }
    Some((deployment.to_owned(), machine.to_owned(), home.to_owned()))
}

fn is_lowercase_uuid(value: &str) -> bool {
    value.len() == 36
        && uuid::Uuid::parse_str(value).is_ok()
        && value
            .bytes()
            .all(|byte| byte == b'-' || byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn parse_declared_cap(headers: &HeaderMap) -> Result<Option<usize>, StatusCode> {
    let Some(raw) =
        single_header_optional_str(headers, CHANNELS_HEADER).map_err(|()| StatusCode::NOT_FOUND)?
    else {
        return Ok(None);
    };
    if raw.is_empty()
        || raw.len() > 3
        || raw.starts_with('0')
        || !raw.bytes().all(|b| b.is_ascii_digit())
    {
        return Ok(None);
    }
    let Some(cap) = raw.parse::<usize>().ok() else {
        return Ok(None);
    };
    Ok((1..=CHANNEL_LIMIT).contains(&cap).then_some(cap))
}

#[derive(Deserialize)]
struct RawLoad {
    jobs: Option<u64>,
    load1: Option<f64>,
    mem_used: Option<u64>,
    mem_total: Option<u64>,
    #[serde(default)]
    readings: serde_json::Value,
}

fn parse_machine_load(message: &str) -> Option<RunnerLoad> {
    if message.len() > MAX_LOAD_MESSAGE_BYTES {
        return None;
    }
    let json = message.strip_prefix(LOAD)?;
    let raw: RawLoad = serde_json::from_str(json).ok()?;
    if let Some(load1) = raw.load1
        && (!load1.is_finite() || load1 < 0.0)
    {
        return None;
    }
    Some(RunnerLoad {
        jobs: raw.jobs,
        load1: raw.load1,
        mem_used: raw.mem_used,
        mem_total: raw.mem_total,
        sampled_at_ms: now_ms(),
        // Readings this build cannot decode do not cost the load.
        readings: serde_json::from_value(raw.readings).ok(),
    })
}

fn sha256_array(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0_u8; 32];
    out.copy_from_slice(&digest);
    out
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::rc::Rc;

    use plakd_core::runner::carrier::{
        Carrier, generate_key, printed_public_key, private_key, public_key,
    };
    use plakd_core::runner::leg::Leg;
    use plakd_core::runner::{Expected, Link, LinkError, RunnerChannel, RunnerHost, RunnerPin};
    use plakous::runner::protocol::{
        Hello, HostFrame, Operation, Request as RunnerRequest, RequestClass, RunnerFrame,
        VersionTriple, frame,
    };
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::task::LocalSet;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;

    use super::*;

    const HOME: &str = "00000000-0000-4000-8000-000000000001";
    const DEPLOYMENT: &str = "local";
    const MACHINE_ID: &str = "native-test-machine-1";
    const RUNNER_ID: &str = "native-test-runner-1";

    fn machine_hex() -> String {
        let digest = Sha256::digest(MACHINE_ID.as_bytes());
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(hex, "{b:02x}");
        }
        hex
    }

    async fn dial_runner_ws(
        addr: std::net::SocketAddr,
        url: &str,
        auth_header: (&'static str, &str),
        extra_headers: &[(&'static str, String)],
    ) -> Result<
        (WebSocketStream<TcpStream>, http::Response<Option<Vec<u8>>>),
        tokio_tungstenite::tungstenite::Error,
    > {
        let tcp = TcpStream::connect(addr).await.unwrap();
        let _ = tcp.set_nodelay(true);
        let mut req = url.into_client_request().unwrap();
        req.headers_mut()
            .insert(auth_header.0, HeaderValue::from_str(auth_header.1).unwrap());
        req.headers_mut()
            .insert(ROLE_HEADER, HeaderValue::from_static("runner"));
        for (k, v) in extra_headers {
            req.headers_mut()
                .insert(*k, HeaderValue::from_str(v).unwrap());
        }
        tokio_tungstenite::client_async_with_config(req, tcp, Some(RunnerLink::websocket_config()))
            .await
    }

    /// Minimal `RunnerHost` bridging `NativeRelayOpener` + `Carrier::host` + `Leg`
    /// with a loopback `ws://127.0.0.1` ALPN URL so we can exercise the REAL
    /// `plakd_core::runner::Link::connect` against REAL `plakd_runner::edge::runner_carrier`!
    struct LoopbackTestHost {
        opener: Rc<NativeRelayOpener>,
        relay_url: String,
        deployment: String,
        machine: String,
        path: String,
        host_key: Arc<rustls::sign::CertifiedKey>,
        runner_pub: Vec<u8>,
    }

    struct LoopbackChannel {
        socket: Rc<dyn RelaySocket>,
        state: Rc<RefCell<ChanState>>,
        _guard: RelayGuard,
    }

    struct ChanState {
        leg: Leg,
        carrier: Carrier,
        inbox: VecDeque<Vec<u8>>,
        closed: bool,
        waker: Option<std::task::Waker>,
    }

    impl LoopbackChannel {
        fn attach(socket: Rc<dyn RelaySocket>, carrier: Carrier) -> Rc<Self> {
            let state = Rc::new(RefCell::new(ChanState {
                leg: Leg::default(),
                carrier,
                inbox: VecDeque::new(),
                closed: false,
                waker: None,
            }));
            let st_msg = Rc::clone(&state);
            let sock_msg = Rc::clone(&socket);
            let on_message: Box<dyn FnMut(Result<RelayMessage, HostError>)> =
                Box::new(move |msg| {
                    let mut st = st_msg.borrow_mut();
                    let res = match msg {
                        Ok(RelayMessage::Text(text)) => st.leg.receive_text(&text).map_err(|_| ()),
                        Ok(RelayMessage::Binary(bytes)) => st
                            .leg
                            .receive_binary(&bytes)
                            .map_err(|_| ())
                            .and_then(|payload| st.carrier.receive(&payload).map_err(|_| ()))
                            .map(|()| {
                                let plain = st.carrier.take_plaintext();
                                if !plain.is_empty() {
                                    st.inbox.push_back(plain);
                                }
                                if st.carrier.closed() {
                                    st.closed = true;
                                }
                                if let Some(w) = st.waker.take() {
                                    w.wake();
                                }
                            }),
                        Err(_) => Err(()),
                    };
                    if res.is_err() {
                        st.closed = true;
                        if let Some(w) = st.waker.take() {
                            w.wake();
                        }
                        drop(st);
                        sock_msg.close();
                        return;
                    }
                    let outgoing = st.carrier.take_outgoing();
                    if !outgoing.is_empty() && st.leg.send(&outgoing).is_err() {
                        st.closed = true;
                        drop(st);
                        sock_msg.close();
                        return;
                    }
                    let drained = st.leg.drain();
                    drop(st);
                    for m in drained {
                        let sent = match m {
                            plakd_core::runner::leg::Message::Text(t) => sock_msg.send_text(&t),
                            plakd_core::runner::leg::Message::Binary(b) => sock_msg.send_bytes(&b),
                        };
                        if sent.is_err() {
                            sock_msg.close();
                            return;
                        }
                    }
                });
            let st_close = Rc::clone(&state);
            let on_closed: Box<dyn FnMut()> = Box::new(move || {
                let mut st = st_close.borrow_mut();
                st.closed = true;
                if let Some(w) = st.waker.take() {
                    w.wake();
                }
            });
            let guard = socket.listen(on_message, on_closed);
            Rc::new(Self {
                socket,
                state,
                _guard: guard,
            })
        }
    }

    impl RunnerChannel for LoopbackChannel {
        fn send(&self, bytes: Vec<u8>) -> Result<(), HostError> {
            let drained = {
                let mut st = self.state.borrow_mut();
                if st.closed {
                    return Err("closed".into());
                }
                st.carrier.send(&bytes)?;
                let outgoing = st.carrier.take_outgoing();
                if !outgoing.is_empty() {
                    st.leg.send(&outgoing)?;
                }
                st.leg.drain()
            };
            for m in drained {
                match m {
                    plakd_core::runner::leg::Message::Text(t) => self.socket.send_text(&t)?,
                    plakd_core::runner::leg::Message::Binary(b) => self.socket.send_bytes(&b)?,
                }
            }
            Ok(())
        }

        fn recv(&self) -> LocalFuture<'_, Option<Vec<u8>>> {
            Box::pin(std::future::poll_fn(|cx| {
                let mut st = self.state.borrow_mut();
                if let Some(bytes) = st.inbox.pop_front() {
                    return std::task::Poll::Ready(Some(bytes));
                }
                if st.closed {
                    return std::task::Poll::Ready(None);
                }
                st.waker = Some(cx.waker().clone());
                std::task::Poll::Pending
            }))
        }

        fn close(&self) {
            self.state.borrow_mut().closed = true;
            self.socket.close();
        }
    }

    impl RunnerHost for LoopbackTestHost {
        fn open(&self) -> LocalFuture<'_, Result<Rc<dyn RunnerChannel>, HostError>> {
            Box::pin(async move {
                let carrier = Carrier::host(
                    Arc::clone(&self.host_key),
                    self.runner_pub.clone(),
                    &self.relay_url,
                    self.opener.clock(),
                )?;
                let socket = self
                    .opener
                    .open_leg(&self.deployment, &self.machine, &self.path)
                    .await?;
                Ok(LoopbackChannel::attach(socket, carrier) as Rc<dyn RunnerChannel>)
            })
        }

        fn spawn(&self, task: LocalFuture<'static, ()>) {
            self.opener.spawn(task);
        }

        fn sleep(&self, ms: u64) -> LocalFuture<'static, ()> {
            self.opener.sleep(ms)
        }

        fn nonce(&self) -> String {
            "nonce1".to_owned()
        }
    }

    async fn try_read_runner_frame(stream: &mut (impl AsyncRead + Unpin)) -> Option<Vec<u8>> {
        let mut len_buf = [0_u8; 4];
        stream.read_exact(&mut len_buf).await.ok()?;
        let len = usize::try_from(u32::from_be_bytes(len_buf)).ok()?;
        let mut body = vec![0_u8; len];
        stream.read_exact(&mut body).await.ok()?;
        Some(body)
    }

    /// Bridges one dialed runner channel WebSocket into a `DuplexStream` speaking
    /// the relay credit/receipt framing, matching `plakd-runner/src/edge/relay.rs`.
    async fn bridge_runner_channel_ws(
        mut ws: WebSocketStream<TcpStream>,
    ) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
        let ready = ws.next().await.unwrap().unwrap();
        assert_eq!(ready, Message::Text(READY.into()));
        let (local, wire) = tokio::io::duplex(2 * CHUNK_BYTES);
        let task = tokio::spawn(async move {
            let (mut sink, mut source) = ws.split();
            let (mut from_app, mut to_app) = tokio::io::split(wire);
            let (ev_tx, mut ev_rx) = mpsc::channel::<Result<String, ()>>(RELAY_WINDOW * 2);
            let recv_task = async {
                while let Some(Ok(msg)) = source.next().await {
                    match msg {
                        Message::Binary(bytes) if bytes.len() > RECEIPT_BYTES => {
                            let (receipt, payload) = bytes.split_at(RECEIPT_BYTES);
                            let receipt = std::str::from_utf8(receipt).unwrap().to_owned();
                            if to_app.write_all(payload).await.is_err() {
                                break;
                            }
                            if ev_tx.send(Ok(receipt)).await.is_err() {
                                break;
                            }
                        }
                        Message::Text(text) if text == CREDIT => {
                            if ev_tx.send(Err(())).await.is_err() {
                                break;
                            }
                        }
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
            };
            let send_task = async {
                let mut outstanding = 0_usize;
                let mut buf = vec![0_u8; CHUNK_BYTES];
                loop {
                    let msg = tokio::select! {
                        ev = ev_rx.recv() => match ev {
                            Some(Ok(receipt)) => Message::Text(format!("{READ}{receipt}").into()),
                            Some(Err(())) if outstanding > 0 => {
                                outstanding -= 1;
                                continue;
                            }
                            _ => break,
                        },
                        read = from_app.read(&mut buf), if outstanding < RELAY_WINDOW => {
                            let Ok(n) = read else { break };
                            if n == 0 {
                                break;
                            }
                            outstanding += 1;
                            Message::Binary(buf[..n].to_vec().into())
                        }
                    };
                    if sink.send(msg).await.is_err() {
                        break;
                    }
                }
            };
            tokio::select! {
                () = recv_task => {}
                () = send_task => {}
            }
        });
        (local, task)
    }

    #[tokio::test]
    async fn end_to_end_loopback_ws_ed25519_carrier_link_cap_and_disconnect() {
        let local = LocalSet::new();
        local
            .run_until(async move {
                let token = "runner-secret-bearer-token";
                let link = RunnerLink::new(RelayAuth::from_token_bytes(token.as_bytes()).unwrap())
                    .with_max_channels(2)
                    .with_open_timeout(Duration::from_secs(5));

                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server_task = tokio::spawn(Arc::clone(&link).serve_listener(listener));

                let machine = machine_hex();
                let path = format!("/v1/{DEPLOYMENT}/{machine}/{HOME}");
                let url = format!("ws://127.0.0.1:{}{path}", addr.port());

                // Wrong token is refused with HTTP 403.
                let bad = dial_runner_ws(addr, &url, ("authorization", "Bearer wrong-token"), &[])
                    .await
                    .unwrap_err();
                assert!(
                    matches!(bad, tokio_tungstenite::tungstenite::Error::Http(ref resp) if resp.status() == StatusCode::FORBIDDEN),
                    "{bad:?}"
                );

                // Offline before primary connects.
                assert!(!link.runner_presence(DEPLOYMENT, &machine, HOME).online);

                // Connect primary runner leg declaring cap = 2.
                let (mut primary_ws, resp) = dial_runner_ws(
                    addr,
                    &url,
                    ("authorization", &format!("Bearer {token}")),
                    &[(CHANNELS_HEADER, "2".to_owned())],
                )
                .await
                .unwrap();
                assert_eq!(
                    resp.headers()
                        .get(LOAD_RESPONSE_HEADER)
                        .and_then(|v| v.to_str().ok()),
                    Some("2")
                );

                // Probe -> idle and load sample -> presence updated.
                primary_ws.send(Message::Text(PROBE.into())).await.unwrap();
                assert_eq!(
                    primary_ws.next().await.unwrap().unwrap(),
                    Message::Text(IDLE.into())
                );
                primary_ws
                    .send(Message::Text(
                        format!("{LOAD}{{\"jobs\":2,\"load1\":0.75,\"mem_used\":2048,\"mem_total\":8192}}")
                            .into(),
                    ))
                    .await
                    .unwrap();
                // Wait briefly for primary task to record the load.
                tokio::time::sleep(Duration::from_millis(30)).await;
                let presence = link.runner_presence(DEPLOYMENT, &machine, HOME);
                assert!(presence.online);
                assert_eq!(presence.cap, Some(2));
                assert_eq!(presence.channels, 0);
                let load = presence.load.unwrap();
                assert_eq!(load.jobs, Some(2));
                assert_eq!(load.mem_used, Some(2048));
                assert_eq!(load.mem_total, Some(8192));
                // This runner is older than the readings.
                assert_eq!(load.readings, None);

                let cpu = "a processor".repeat(60);
                let load = serde_json::json!({"jobs": 0, "load1": null, "mem_used": null, "mem_total": null,
                    "readings": {"sampled_at": 9, "cpu_percent": 12.5, "system": {"cpu": cpu}, "added_later": 1}});
                primary_ws
                    .send(Message::Text(format!("{LOAD}{load}").into()))
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
                let presence = link.runner_presence(DEPLOYMENT, &machine, HOME);
                let readings = presence.load.unwrap().readings.unwrap();
                assert_eq!(readings.cpu_percent, Some(12.5));
                assert_eq!(readings.system.cpu, Some(cpu));
                assert_eq!(readings.memory_used, None);

                // Prepare mutually pinned Ed25519 keys.
                let host_priv = generate_key().unwrap();
                let runner_priv = generate_key().unwrap();
                let host_key = private_key(&host_priv).unwrap();
                let runner_key = private_key(&runner_priv).unwrap();
                let host_pub_bytes = public_key(&printed_public_key(&host_key)).unwrap();
                let runner_pub_bytes = public_key(&printed_public_key(&runner_key)).unwrap();

                let version = VersionTriple::current("rev-test", "native");

                // Runner background handler: receives `edge-open-v2:<uuid>` on primary leg,
                // dials channel leg, runs REAL `plakd_runner::edge::runner_carrier` TLS 1.3
                // Ed25519 mutual pinning, speaks Hello/Bind/Request/Result!
                let runner_url = url.clone();
                let runner_version = version.clone();
                let runner_task = tokio::spawn(async move {
                    let mut channel_tasks = Vec::new();
                    while let Some(Ok(Message::Text(text))) = primary_ws.next().await {
                        if let Some(channel_id) = text.strip_prefix(OPEN) {
                            let ch_id = channel_id.to_owned();
                            let ch_url = runner_url.clone();
                            let rk = Arc::clone(&runner_key);
                            let hp = host_pub_bytes.clone();
                            let ver = runner_version.clone();
                            channel_tasks.push(tokio::spawn(async move {
                                let (ch_ws, _) = dial_runner_ws(
                                    addr,
                                    &ch_url,
                                    ("authorization", &format!("Bearer {token}")),
                                    &[(CHANNEL_HEADER, ch_id)],
                                )
                                .await
                                .unwrap();
                                let (wire, bridge_task) = bridge_runner_channel_ws(ch_ws).await;
                                let mut tls = plakd_runner::edge::runner_carrier(
                                    wire, &ch_url, rk, hp,
                                )
                                .await
                                .unwrap();
                                // Read host bind intent byte (1).
                                let intent = tls.read_u8().await.unwrap();
                                assert_eq!(intent, 1);
                                // Send runner Hello.
                                let hello = RunnerFrame::Hello(Hello {
                                    version: ver,
                                    binary_id: None,
                                    runner_id: RUNNER_ID.to_owned(),
                                    instance: "runner-instance".to_owned(),
                                    boot_id: "boot-1".to_owned(),
                                    machine_id: Some(MACHINE_ID.to_owned()),
                                    descriptor: serde_json::json!({}),
                                    capabilities: Vec::new(),
                                    path: None,
                                    home: None,
                                    job_bound: 4,
                                });
                                tls.write_all(&frame::encode(&hello).unwrap()).await.unwrap();
                                tls.flush().await.unwrap();
                                // Read host Bind.
                                let bind_bytes = try_read_runner_frame(&mut tls).await.unwrap();
                                let HostFrame::Bind(bind) = frame::decode(&bind_bytes).unwrap() else {
                                    panic!("expected Bind");
                                };
                                assert_eq!(bind.host_id, HOME);
                                // Echo Requests -> Results until host closes the channel.
                                while let Some(req_bytes) = try_read_runner_frame(&mut tls).await {
                                    if let Ok(HostFrame::Request(req)) = frame::decode(&req_bytes) {
                                        let reply = RunnerFrame::Result {
                                            request_id: req.request_id,
                                            payload: serde_json::json!({
                                                "echo": req.operation.payload["msg"],
                                                "verb": req.operation.verb,
                                            }),
                                        };
                                        if tls.write_all(&frame::encode(&reply).unwrap()).await.is_err()
                                            || tls.flush().await.is_err()
                                        {
                                            break;
                                        }
                                    }
                                }
                                bridge_task.abort();
                            }));
                        }
                    }
                    for t in channel_tasks {
                        t.abort();
                    }
                });

                let host = LoopbackTestHost {
                    opener: link.opener(),
                    relay_url: url.clone(),
                    deployment: DEPLOYMENT.to_owned(),
                    machine: machine.clone(),
                    path: path.clone(),
                    host_key,
                    runner_pub: runner_pub_bytes,
                };
                let expected = Expected {
                    home: HOME.to_owned(),
                    instance: "line-1:1".to_owned(),
                    version: version.clone(),
                    machine: machine.clone(),
                    pin: Some(RunnerPin {
                        runner_id: RUNNER_ID.to_owned(),
                        machine_id: MACHINE_ID.to_owned(),
                    }),
                };

                // Channel 1: full Ed25519 TLS 1.3 handshake + Hello/Bind + bidirectional Request/Result!
                let link1 = Link::connect(&host, expected.clone()).await.unwrap();
                assert_eq!(link1.hello().runner_id, RUNNER_ID);
                let op = Operation {
                    verb: "ping".to_owned(),
                    payload: serde_json::json!({"msg": "hello-over-native-relay"}),
                };
                let req = RunnerRequest {
                    request_id: link1.next_id(),
                    class: RequestClass::BuildRead,
                    owner: None,
                    deadline_ms: Some(5_000),
                    digest: op.digest().unwrap(),
                    replay: false,
                    age_ms: None,
                    operation: op,
                };
                let answer = link1
                    .exchange(&host, HostFrame::Request(req), 5_000)
                    .await
                    .unwrap();
                let RunnerFrame::Result { payload, .. } = answer else {
                    panic!("expected Result, got {answer:?}");
                };
                assert_eq!(payload["echo"], "hello-over-native-relay");
                assert_eq!(payload["verb"], "ping");
                assert_eq!(link.runner_presence(DEPLOYMENT, &machine, HOME).channels, 1);

                // Channel 2 fills the declared cap of 2.
                let link2 = Link::connect(&host, expected.clone()).await.unwrap();
                assert_eq!(link.runner_presence(DEPLOYMENT, &machine, HOME).channels, 2);

                // Channel 3 MUST fail immediately with LinkError::Busy (RunnerBusy)!
                let busy = Link::connect(&host, expected.clone()).await.err().unwrap();
                assert!(
                    matches!(busy, LinkError::Busy(RunnerBusy(_))),
                    "expected RunnerBusy, got {busy:?}"
                );

                // Cleanly close channel 2 -> slot frees -> new channel succeeds!
                link2.close();
                drop(link2);
                for _ in 0..50 {
                    if link.runner_presence(DEPLOYMENT, &machine, HOME).channels == 1 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert_eq!(link.runner_presence(DEPLOYMENT, &machine, HOME).channels, 1);

                let link3 = Link::connect(&host, expected).await.unwrap();
                assert_eq!(link.runner_presence(DEPLOYMENT, &machine, HOME).channels, 2);

                link1.close();
                link3.close();
                drop(link1);
                drop(link3);

                // Disconnect runner primary -> presence goes offline.
                runner_task.abort();
                for _ in 0..50 {
                    if !link.runner_presence(DEPLOYMENT, &machine, HOME).online {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                assert!(!link.runner_presence(DEPLOYMENT, &machine, HOME).online);
                server_task.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn relay_auth_supports_cf_access_two_line_token() {
        let auth = RelayAuth::from_token_bytes(b"client-id.access\nclient-secret\n").unwrap();
        let link = RunnerLink::new(auth);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(Arc::clone(&link).serve_listener(listener));

        let machine = machine_hex();
        let url = format!(
            "ws://127.0.0.1:{}/v1/{DEPLOYMENT}/{machine}/{HOME}",
            addr.port()
        );

        let (mut ws, _) = dial_runner_ws(
            addr,
            &url,
            ("cf-access-client-id", "client-id.access"),
            &[("cf-access-client-secret", "client-secret".to_owned())],
        )
        .await
        .unwrap();
        ws.send(Message::Text(PROBE.into())).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text(IDLE.into())
        );
        let _ = ws.close(None).await;
        server_task.abort();
    }

    #[tokio::test]
    async fn primary_disconnect_aborts_waiting_open_leg_and_releases_slot() {
        let local = LocalSet::new();
        local
            .run_until(async move {
                let token = "disconnect-test-token";
                let link = RunnerLink::new(RelayAuth::from_token_bytes(token.as_bytes()).unwrap())
                    .with_open_timeout(Duration::from_secs(10));
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let server_task = tokio::spawn(Arc::clone(&link).serve_listener(listener));

                let machine = machine_hex();
                let path = format!("/v1/{DEPLOYMENT}/{machine}/{HOME}");
                let url = format!("ws://127.0.0.1:{}{path}", addr.port());

                let (mut primary_ws, _) = dial_runner_ws(
                    addr,
                    &url,
                    ("authorization", &format!("Bearer {token}")),
                    &[(CHANNELS_HEADER, "1".to_owned())],
                )
                .await
                .unwrap();

                let opener = link.opener();
                let dep = DEPLOYMENT.to_owned();
                let mach = machine.clone();
                let route = path.clone();
                let waiting =
                    tokio::task::spawn_local(
                        async move { opener.open_leg(&dep, &mach, &route).await },
                    );

                // Wait until primary receives edge-open-v2:<uuid>, then drop primary without dialing back.
                let msg = primary_ws.next().await.unwrap().unwrap();
                assert!(matches!(msg, Message::Text(ref t) if t.starts_with(OPEN)));
                let _ = primary_ws.close(None).await;
                drop(primary_ws);

                let res = tokio::time::timeout(Duration::from_secs(2), waiting)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(res.is_err());

                let presence = link.runner_presence(DEPLOYMENT, &machine, HOME);
                assert!(!presence.online);
                assert_eq!(presence.channels, 0);
                server_task.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn different_homes_on_same_machine_do_not_displace_each_other() {
        const HOME_TWO: &str = "00000000-0000-4000-8000-000000000002";

        let token = "multi-home-secret";
        let link = RunnerLink::new(RelayAuth::from_token_bytes(token.as_bytes()).unwrap());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(Arc::clone(&link).serve_listener(listener));

        let machine = machine_hex();
        let url_one = format!(
            "ws://127.0.0.1:{}/v1/{DEPLOYMENT}/{machine}/{HOME}",
            addr.port()
        );
        let url_two = format!(
            "ws://127.0.0.1:{}/v1/{DEPLOYMENT}/{machine}/{HOME_TWO}",
            addr.port()
        );

        let (mut ws_one, _) = dial_runner_ws(
            addr,
            &url_one,
            ("authorization", &format!("Bearer {token}")),
            &[],
        )
        .await
        .unwrap();
        let (mut ws_two, _) = dial_runner_ws(
            addr,
            &url_two,
            ("authorization", &format!("Bearer {token}")),
            &[],
        )
        .await
        .unwrap();

        assert!(link.runner_presence(DEPLOYMENT, &machine, HOME).online);
        assert!(link.runner_presence(DEPLOYMENT, &machine, HOME_TWO).online);

        ws_one.send(Message::Text(PROBE.into())).await.unwrap();
        assert_eq!(
            ws_one.next().await.unwrap().unwrap(),
            Message::Text(IDLE.into())
        );
        ws_two.send(Message::Text(PROBE.into())).await.unwrap();
        assert_eq!(
            ws_two.next().await.unwrap().unwrap(),
            Message::Text(IDLE.into())
        );

        // Closing HOME_TWO must NOT affect HOME.
        let _ = ws_two.close(None).await;
        drop(ws_two);
        for _ in 0..50 {
            if !link.runner_presence(DEPLOYMENT, &machine, HOME_TWO).online {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!link.runner_presence(DEPLOYMENT, &machine, HOME_TWO).online);
        assert!(link.runner_presence(DEPLOYMENT, &machine, HOME).online);

        let _ = ws_one.close(None).await;
        server_task.abort();
    }

    #[tokio::test]
    async fn slowloris_handshake_times_out_and_duplicate_headers_are_rejected() {
        let token = "timeout-test-token";
        let link = RunnerLink::new(RelayAuth::from_token_bytes(token.as_bytes()).unwrap())
            .with_handshake_timeout(Duration::from_millis(150))
            .with_max_pending_handshakes(1);

        // Duplicate role / channel / channels headers are refused with 404.
        let machine = machine_hex();
        let path = format!("/v1/{DEPLOYMENT}/{machine}/{HOME}");
        let mut dup_role = HeaderMap::new();
        dup_role.append(ROLE_HEADER, HeaderValue::from_static("runner"));
        dup_role.append(ROLE_HEADER, HeaderValue::from_static("runner"));
        dup_role.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        assert_eq!(
            link.validate_upgrade(&path, None, &dup_role).unwrap_err(),
            StatusCode::NOT_FOUND
        );

        let mut dup_channels = HeaderMap::new();
        dup_channels.insert(ROLE_HEADER, HeaderValue::from_static("runner"));
        dup_channels.insert(
            http::header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
        );
        dup_channels.append(CHANNELS_HEADER, HeaderValue::from_static("2"));
        dup_channels.append(CHANNELS_HEADER, HeaderValue::from_static("4"));
        assert_eq!(
            link.validate_upgrade(&path, None, &dup_channels)
                .unwrap_err(),
            StatusCode::NOT_FOUND
        );

        // Slowloris TCP client holds the single handshake permit until handshake_timeout.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_task = tokio::spawn(Arc::clone(&link).serve_listener(listener));

        let mut slow_client = TcpStream::connect(addr).await.unwrap();
        // Wait until the server drops the stalled socket on handshake timeout.
        let mut buf = [0_u8; 16];
        let eof = tokio::time::timeout(Duration::from_secs(2), slow_client.read(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(eof, 0);

        // Listener remains healthy and accepts a real runner immediately afterward.
        let url = format!("ws://127.0.0.1:{}{path}", addr.port());
        let (mut ws, _) = dial_runner_ws(
            addr,
            &url,
            ("authorization", &format!("Bearer {token}")),
            &[],
        )
        .await
        .unwrap();
        ws.send(Message::Text(PROBE.into())).await.unwrap();
        assert_eq!(
            ws.next().await.unwrap().unwrap(),
            Message::Text(IDLE.into())
        );
        let _ = ws.close(None).await;
        server_task.abort();
    }
}
