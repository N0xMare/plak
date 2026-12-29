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
//! - Token socket ([`tokens`]) takes live token edits, which are not HTTP routes.

mod admin;
mod assets;
mod http_util;
mod tcp;
pub mod tokens;
mod wire;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use tokio::sync::mpsc;

use crate::auth::TokenAuth;
use crate::config::HostConfig;
use crate::runner_link::RunnerLink;
use crate::runners::LiveRunners;
use crate::storage::ActorStoreManager;
use crate::supervisor::ActorBus;

pub(crate) use admin::{
    bind_unix_admin_socket, remove_unix_admin_socket, serve_unix_admin_listener,
};
pub(crate) use tcp::serve_tcp_listener;
pub(crate) use tokens::TokenSocket;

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
    pub(crate) live_runners: Arc<LiveRunners>,
    pub(crate) runner_link: Option<Arc<RunnerLink>>,
    pub(crate) draining: Arc<AtomicBool>,
    pub(crate) drain_tx: mpsc::Sender<DrainRequest>,
    pub(crate) test_hooks: bool,
    pub(crate) assets_dir_canonical: Option<PathBuf>,
    pub(crate) max_tcp_connections: usize,
    pub(crate) header_read_timeout: Duration,
    pub(crate) body_read_timeout: Duration,
}
