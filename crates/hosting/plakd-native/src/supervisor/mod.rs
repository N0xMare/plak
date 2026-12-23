//! Sharded `LocalSet` actor supervisor and typed in-process [`ActorBus`].
//!
//! Architecture:
//! - **1 dedicated OS thread + `tokio::task::LocalSet`** exclusively owning
//!   `HomeActor<NativeHomePlatform>` so browser WebSocket fan-out and HTTP API
//!   calls are never starved by busy Lines.
//! - **`config.worker_shards` OS threads + `LocalSet`s** deterministically
//!   owning `TreeActor` and `LineActor` instances pinned by SHA-256 hash of
//!   actor ID.
//! - **Typed in-process [`ActorBus`]** dispatching `Send` `mpsc` + `oneshot`
//!   RPCs across `Home <-> Tree <-> Line`, spawning each handler onto the
//!   target `LocalSet` so re-entrant cycles (`Home -> Tree -> Home` or
//!   `Tree -> Line -> Tree` on the same shard) never deadlock.
//! - **LRU idle eviction & warm-line retention** honoring `config.line_warm_ms`
//!   and `config.max_open_actors`.

mod bus;
mod home;
mod home_platform;
mod line;
mod shard;
mod socket;
mod tree;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use plakd_core::line::tools::LineTools;
use plakd_core::runner::channel::RunnerConfig;
use plakous::model::SystemClock;
use plakous::runner::protocol::VersionTriple;
use plakous::runtime::TokioRuntime;
use plakous::subscriptions::SystemSubscriptionGateClock;
use sha2::{Digest as _, Sha256};
use tokio::sync::{mpsc, oneshot, watch};
use zeroize::Zeroizing;

use crate::alarms::{AlarmWheel, now_unix_ms};
use crate::config::HostConfig;
use crate::http_client::NativeHttpPorts;
use crate::line_host::LineRuntimeContext;
use crate::runner_link::RunnerLink;
use crate::storage::{ActorStoreManager, StorageError};

use home::{HomeMsg, HomeThreadConfig, run_home_thread};
use shard::{ShardMsg, run_worker_shard};

pub use bus::ActorBus;
pub use socket::{NativeSocket, NativeSocketStreams};

/// Canonical owner principal admitted by `HomeActor` on native hosts.
pub const NATIVE_OWNER_PRINCIPAL: &str = crate::auth::UNIX_ADMIN_PRINCIPAL;

const MAILBOX_CAPACITY: usize = 1024;

/// Error starting or shutting down the actor supervisor.
#[derive(Debug, thiserror::Error)]
pub enum SupervisorError {
    /// Home store admission failed.
    #[error("home admission failed: {0}")]
    HomeAdmission(String),
    /// Home store is at a newer revision than this build can read.
    #[error("home store revision {stored} is newer than supported revision {readable}")]
    NewerHomeRevision {
        /// Stored revision on disk.
        stored: u64,
        /// Highest revision this build reads.
        readable: u64,
    },
    /// Underlying storage error.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Could not spawn a supervisor thread or Tokio runtime.
    #[error("supervisor runtime failure: {0}")]
    Runtime(String),
}

/// Shared lock-free observability counters exposed to `/_host/status` and LRU eviction.
#[derive(Default)]
pub struct SupervisorCounters {
    open_trees: AtomicUsize,
    open_lines: AtomicUsize,
    active_ws_sockets: AtomicUsize,
}

impl SupervisorCounters {
    /// Currently open Tree actor count across all shards.
    #[must_use]
    pub fn open_trees(&self) -> usize {
        self.open_trees.load(Ordering::Acquire)
    }

    /// Currently open Line actor count across all shards.
    #[must_use]
    pub fn open_lines(&self) -> usize {
        self.open_lines.load(Ordering::Acquire)
    }

    /// Currently open `/wire` WebSocket connections.
    #[must_use]
    pub fn active_ws_sockets(&self) -> usize {
        self.active_ws_sockets.load(Ordering::Acquire)
    }

    fn total_open_actors(&self) -> usize {
        self.open_trees() + self.open_lines()
    }
}

/// Owned supervisor managing the Home OS thread, `worker_shards` OS threads,
/// and the durable [`AlarmWheel`].
pub struct ActorSupervisor {
    home_id: String,
    bus: ActorBus,
    alarms: Arc<AlarmWheel>,
    alarm_shutdown: Option<watch::Sender<bool>>,
    alarm_task: Option<tokio::task::JoinHandle<()>>,
    home_thread: Option<JoinHandle<()>>,
    shard_threads: Vec<JoinHandle<()>>,
}

/// Startup parameters for [`ActorSupervisor::start`].
pub struct SupervisorParams {
    /// Validated host configuration.
    pub config: HostConfig,
    /// Actor SQLite store manager.
    pub stores: Arc<ActorStoreManager>,
    /// Outbound HTTP ports (`web`, `gateway`, `mcp`).
    pub http_ports: NativeHttpPorts,
    /// Optional gateway caller key (empty string when gateway is unconfigured).
    pub gateway_key: Zeroizing<String>,
    /// Optional host Ed25519 runner edge private key (base64url PKCS#8).
    pub runner_edge_key: Option<Zeroizing<String>>,
    /// Optional in-process runner-link relay.
    pub runner_link: Option<Arc<RunnerLink>>,
    /// Resolved deployment-level `LineTools`.
    pub line_tools: Arc<LineTools>,
    /// Runner protocol version triple advertised during carrier pairing.
    pub runner_version: VersionTriple,
    /// Build identifier reported in diagnostics and `/wire` handshake.
    pub binary_id: String,
    /// Whether preview-only test hooks (`PUT /admin/test/runner-pins/*`) are enabled.
    pub test_hooks: bool,
}

impl ActorSupervisor {
    /// Starts the dedicated Home thread, `config.worker_shards` worker threads,
    /// admits `HomeActor`, scans persisted alarms, and spawns the alarm wheel.
    pub async fn start(params: SupervisorParams) -> Result<Self, SupervisorError> {
        let shard_count = params.config.worker_shards.max(1);
        let alarms = Arc::new(AlarmWheel::new());
        let counters = Arc::new(SupervisorCounters::default());

        let (home_tx, home_rx) = mpsc::channel::<HomeMsg>(MAILBOX_CAPACITY);
        let mut shard_senders = Vec::with_capacity(shard_count);
        let mut shard_receivers = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            let (tx, rx) = mpsc::channel::<ShardMsg>(MAILBOX_CAPACITY);
            shard_senders.push(tx);
            shard_receivers.push(rx);
        }

        let bus = ActorBus::new(home_tx, Arc::from(shard_senders), Arc::clone(&counters));

        let runners_json = params
            .config
            .runners_json()
            .map_err(|error| SupervisorError::Runtime(error.to_string()))?;
        let runner_version = params.runner_version;
        let gateway_key = Arc::new(params.gateway_key);
        let runner_edge_key = params.runner_edge_key.map(Arc::new);

        // Start Home thread and await HomeActor::admit so we know `home_id`.
        let (ready_tx, ready_rx) = oneshot::channel::<Result<String, SupervisorError>>();
        let home_thread = {
            let config = HomeThreadConfig {
                stores: Arc::clone(&params.stores),
                bus: bus.clone(),
                alarms: Arc::clone(&alarms),
                counters: Arc::clone(&counters),
                http_ports: params.http_ports.clone(),
                gateway_key: Arc::clone(&gateway_key),
                runner_edge_key: runner_edge_key.clone(),
                runner_link: params.runner_link.clone(),
                runner_version: runner_version.clone(),
                runners: params.config.runners.clone(),
                runners_json: runners_json.clone(),
                binary_id: params.binary_id.clone(),
                test_hooks: params.test_hooks,
            };

            thread::Builder::new()
                .name("plak-home".to_owned())
                .spawn(move || {
                    run_home_thread(home_rx, ready_tx, config);
                })
                .map_err(|error| SupervisorError::Runtime(format!("spawn plak-home: {error}")))?
        };

        let home_id = match ready_rx.await {
            Ok(Ok(id)) => id,
            Ok(Err(error)) => {
                let _ = home_thread.join();
                return Err(error);
            }
            Err(_) => {
                let _ = home_thread.join();
                return Err(SupervisorError::HomeAdmission(
                    "home thread exited before admission".to_owned(),
                ));
            }
        };

        let runner_config = Arc::new(RunnerConfig::parse(
            &home_id,
            runner_edge_key.as_deref().map_or("", |k| k.as_str()),
            &runners_json,
        ));
        let line_ctx = LineRuntimeContext {
            stores: Arc::clone(&params.stores),
            bus: bus.clone(),
            alarms: Arc::clone(&alarms),
            http_ports: params.http_ports,
            gateway_key,
            runner_config: Arc::clone(&runner_config),
            runner_link: params.runner_link.clone(),
            runner_version: runner_version.clone(),
            line_tools: params.line_tools,
            runtime: Arc::new(TokioRuntime::new()),
            gate_clock: Arc::new(SystemSubscriptionGateClock::default()),
            utc: Arc::new(SystemClock),
        };

        // Start deterministic worker shards.
        let mut shard_threads = Vec::with_capacity(shard_count);
        for (index, rx) in shard_receivers.into_iter().enumerate() {
            let line_ctx = line_ctx.clone();
            let counters = Arc::clone(&counters);
            let line_warm_ms = params.config.line_warm_ms;
            let max_open_actors = params.config.max_open_actors;
            let handle = thread::Builder::new()
                .name(format!("plak-shard-{index}"))
                .spawn(move || {
                    run_worker_shard(rx, line_ctx, counters, line_warm_ms, max_open_actors);
                })
                .map_err(|error| {
                    SupervisorError::Runtime(format!("spawn plak-shard-{index}: {error}"))
                })?;
            shard_threads.push(handle);
        }

        // Scan persisted Tree/Line SQLite stores read-only to arm boot alarms.
        alarms.scan_persisted(&params.stores, now_unix_ms())?;

        // Launch the AlarmWheel driver on the caller's Tokio runtime.
        let (alarm_shutdown_tx, alarm_shutdown_rx) = watch::channel(false);
        let wheel_bus = bus.clone();
        let alarm_task = tokio::spawn(Arc::clone(&alarms).run(
            move |target| wheel_bus.fire_alarm(target),
            alarm_shutdown_rx,
        ));

        Ok(Self {
            home_id,
            bus,
            alarms,
            alarm_shutdown: Some(alarm_shutdown_tx),
            alarm_task: Some(alarm_task),
            home_thread: Some(home_thread),
            shard_threads,
        })
    }

    /// Admitted stable Home UUID.
    #[must_use]
    pub fn home_id(&self) -> &str {
        &self.home_id
    }

    /// Typed RPC bus into Home and all worker shards.
    #[must_use]
    pub fn bus(&self) -> ActorBus {
        self.bus.clone()
    }

    /// Shared alarm wheel handle.
    #[must_use]
    pub fn alarms(&self) -> &Arc<AlarmWheel> {
        &self.alarms
    }

    /// Stops the alarm wheel, shuts down every worker shard and the Home thread,
    /// and joins all OS threads so every SQLite handle is dropped cleanly before
    /// final `wal_checkpoint(TRUNCATE)`.
    pub async fn shutdown(&mut self) {
        if let Some(tx) = self.alarm_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.alarm_task.take() {
            let _ = task.await;
        }
        self.bus.shutdown_shards().await;
        let shard_threads = std::mem::take(&mut self.shard_threads);
        let _ = tokio::task::spawn_blocking(move || {
            for handle in shard_threads {
                let _ = handle.join();
            }
        })
        .await;

        self.bus.shutdown_home().await;
        if let Some(handle) = self.home_thread.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
    }
}

impl Drop for ActorSupervisor {
    fn drop(&mut self) {
        if let Some(tx) = self.alarm_shutdown.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.alarm_task.take() {
            task.abort();
        }
        self.bus.try_shutdown_shards();
        for handle in self.shard_threads.drain(..) {
            let _ = handle.join();
        }
        self.bus.try_shutdown_home();
        if let Some(handle) = self.home_thread.take() {
            let _ = handle.join();
        }
    }
}

/// Deterministic shard assignment by SHA-256 of actor ID.
#[must_use]
pub fn shard_for_id(id: &str, shard_count: usize) -> usize {
    if shard_count <= 1 {
        return 0;
    }
    let digest = Sha256::digest(id.as_bytes());
    let mut head = [0_u8; 8];
    head.copy_from_slice(&digest[..8]);
    let hash = u64::from_be_bytes(head);
    usize::try_from(hash % u64::try_from(shard_count).unwrap_or(1)).unwrap_or(0)
}

fn strip_actor_prefix<'a>(key: &'a str, prefix: &str) -> &'a str {
    key.strip_prefix(prefix).unwrap_or(key)
}

fn random_u64() -> u64 {
    let mut bytes = [0_u8; 8];
    if getrandom::fill(&mut bytes).is_ok() {
        u64::from_le_bytes(bytes)
    } else {
        0
    }
}
