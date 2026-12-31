//! Native host lifecycle: startup, pre-migration backup, readiness notification,
//! graceful `1012 Service Restart` drain, WAL checkpointing, and clean shutdown.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use plakd_core::line::tools::LineTools;
use plakous::runner::protocol::VersionTriple;
use rusqlite::{Connection, OpenFlags};
use tokio::net::TcpListener;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use crate::alarms::now_unix_ms;
use crate::auth::{AuthError, CookieKey, TokenAuth, TokenStore};
use crate::backup::{BackupError, DEFAULT_BACKUP_RETENTION, backup_before_migration};
use crate::config::HostConfig;
use crate::holder::{HostLock, HostLockError};
use crate::http_client::NativeHttpPorts;
use crate::io_file::read_private_bytes;
use crate::notify;
use crate::runner_link::{RelayAuth, RelayAuthError, RunnerLink};
use crate::runners::{DynamicRunnerStore, LiveRunners, RunnerStoreError};
use crate::server::{
    DEFAULT_BODY_READ_TIMEOUT, DEFAULT_DRAIN_TIMEOUT_MS, DEFAULT_HEADER_READ_TIMEOUT,
    DEFAULT_MAX_TCP_CONNECTIONS, DrainRequest, MAX_DRAIN_TIMEOUT_MS, ServerState, TokenSocket,
    bind_unix_admin_socket, remove_unix_admin_socket, serve_tcp_listener,
    serve_unix_admin_listener,
};
use crate::storage::{ActorStoreManager, StorageError};
use crate::supervisor::{ActorBus, ActorSupervisor, SupervisorError, SupervisorParams};

/// Current Home SQLite schema revision written by `plakd-core`.
pub const HOME_SCHEMA_REVISION: u64 = 8;
/// Oldest Home SQLite schema revision `plakd-core` migrates when it opens.
pub const HOME_OLDEST_REVISION: u64 = 6;
const MAX_SECRET_FILE_BYTES: usize = 8_192;
const WS_DRAIN_WAIT: Duration = Duration::from_secs(2);

/// Error starting or draining [`NativeHost`].
#[derive(Debug, thiserror::Error)]
pub enum LifecycleError {
    /// Could not acquire exclusive custody of `<state_dir>/host.lock`.
    #[error(transparent)]
    Lock(#[from] HostLockError),
    /// Pre-migration backup failed before admitting the store.
    #[error(transparent)]
    Backup(#[from] BackupError),
    /// Storage initialization or shutdown checkpoint failed.
    #[error(transparent)]
    Storage(#[from] StorageError),
    /// Authentication store or cookie key failed to load.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// Runner relay token file failed to load.
    #[error(transparent)]
    RelayAuth(#[from] RelayAuthError),
    /// Dynamic `runners.toml` file failed to load.
    #[error(transparent)]
    Runners(#[from] RunnerStoreError),
    /// Actor supervisor failed to start.
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
    /// Configuration or secret material is invalid.
    #[error("invalid host setup: {0}")]
    InvalidSetup(String),
    /// Network listener, Unix admin socket, or filesystem I/O failed.
    #[error("host I/O failed: {0}")]
    Io(#[from] io::Error),
}

/// Optional overrides for [`NativeHost::start_with_options`] (defaults are production-safe).
#[derive(Clone, Debug)]
pub struct HostStartOptions {
    /// Host software version reported on `/_host/status`.
    pub version: String,
    /// Build identifier reported in diagnostics and `/wire` handshake.
    pub binary_id: String,
    /// Runner protocol version triple advertised during carrier pairing.
    pub runner_version: VersionTriple,
    /// Enable preview-only `/admin/test/runner-pins/*` hook (default `false`).
    pub test_hooks: bool,
    /// Maximum concurrent TCP connections admitted by the ingress listener.
    pub max_tcp_connections: usize,
    /// HTTP/1.1 header read timeout for slowloris protection.
    pub header_read_timeout: Duration,
    /// HTTP request body read timeout for slow-body protection.
    pub body_read_timeout: Duration,
}

impl Default for HostStartOptions {
    fn default() -> Self {
        Self {
            version: "native".to_owned(),
            binary_id: "plak-native".to_owned(),
            runner_version: VersionTriple::current("native", "native"),
            test_hooks: false,
            max_tcp_connections: DEFAULT_MAX_TCP_CONNECTIONS,
            header_read_timeout: DEFAULT_HEADER_READ_TIMEOUT,
            body_read_timeout: DEFAULT_BODY_READ_TIMEOUT,
        }
    }
}

/// Running native Plak host process owning its lock, actor supervisor,
/// runner-link relay, HTTP/WS TCP listener, and `0600` Unix admin and token sockets.
pub struct NativeHost {
    config: HostConfig,
    listen_addr: SocketAddr,
    supervisor: ActorSupervisor,
    stores: Arc<ActorStoreManager>,
    token_auth: Arc<TokenAuth>,
    live_runners: Arc<LiveRunners>,
    runner_link: Option<Arc<RunnerLink>>,
    draining: Arc<AtomicBool>,
    drain_rx: Option<mpsc::Receiver<DrainRequest>>,
    tcp_stop: Option<watch::Sender<bool>>,
    tcp_task: Option<tokio::task::JoinHandle<()>>,
    unix_stop: Option<watch::Sender<bool>>,
    unix_task: Option<tokio::task::JoinHandle<()>>,
    token_socket: Option<TokenSocket>,
    lock: Option<HostLock>,
}

impl NativeHost {
    /// Starts a production native host from `config`.
    pub async fn start(config: HostConfig) -> Result<Self, LifecycleError> {
        Self::start_with_options(config, HostStartOptions::default()).await
    }

    /// Starts a native host with explicit [`HostStartOptions`].
    ///
    /// Startup sequence:
    /// 1. Acquire exclusive [`HostLock`] on `<state_dir>/host.lock`.
    /// 2. Inspect existing `home.sqlite3` revision read-only; if older than
    ///    [`HOME_SCHEMA_REVISION`], create an atomic pre-migration backup.
    /// 3. Load `tokens.toml`, `cookie.key`, optional gateway key, runner edge
    ///    key, and runner relay token (`0600` private files only).
    /// 4. Start `RunnerLink`, `ActorSupervisor` (admitting `Home` + scanning
    ///    persisted alarms), TCP listener, and `0600` Unix token and admin sockets.
    /// 5. Emit `sd_notify("READY=1")`.
    pub async fn start_with_options(
        config: HostConfig,
        options: HostStartOptions,
    ) -> Result<Self, LifecycleError> {
        let lock = HostLock::acquire(&config.state_dir)?;

        // Pre-migration backup check BEFORE opening/migrating Home.
        let home_db_path = config.state_dir.join("home.sqlite3");
        if let Some(stored_rev) = inspect_stored_home_revision(&home_db_path)
            && stored_rev < HOME_SCHEMA_REVISION
        {
            let _ = backup_before_migration(
                &config.state_dir,
                stored_rev,
                HOME_SCHEMA_REVISION,
                None,
                DEFAULT_BACKUP_RETENTION,
            )?;
        }

        let stores = Arc::new(ActorStoreManager::new(&config.state_dir)?);

        let token_store = TokenStore::load(&config.tokens_file)?;
        let cookie_key = CookieKey::load_or_create(&config.cookie_key_file)?;
        let token_auth = Arc::new(TokenAuth::new(
            token_store,
            cookie_key,
            config.web_origin.is_https(),
        ));

        let gateway_key = match (&config.gateway_url, &config.gateway_key_file) {
            (Some(_), Some(path)) => read_trimmed_secret(path)?,
            _ => Zeroizing::new(String::new()),
        };

        let dynamic_runners = DynamicRunnerStore::load(&config.runners_file)?;
        let has_runners = !config.runners.is_empty() || !dynamic_runners.entries().is_empty();

        let runner_edge_key =
            load_optional_secret(&config.runner_edge_key_file, has_runners)?.map(Arc::new);
        let runner_link = match RelayAuth::load_file(&config.runner_relay_token_file) {
            Ok(auth) => Some(RunnerLink::new(auth)),
            Err(RelayAuthError::Io(error))
                if error.kind() == io::ErrorKind::NotFound && !has_runners =>
            {
                None
            }
            Err(error) => return Err(LifecycleError::RelayAuth(error)),
        };

        let live_runners = Arc::new(LiveRunners::new(
            config.runners.clone(),
            dynamic_runners,
            runner_edge_key.clone(),
        ));

        let line_tools = Arc::new(
            LineTools::resolve(
                config.line_tools.clone(),
                &|_| None,
                config.code_mode_heap_mib,
            )
            .map_err(|error| LifecycleError::InvalidSetup(error.to_string()))?,
        );

        let assets_dir_canonical = match &config.assets_dir {
            Some(dir) => {
                let canonical = fs::canonicalize(dir)?;
                if !canonical.is_dir() {
                    return Err(LifecycleError::InvalidSetup(
                        "assets_dir must be an existing directory".to_owned(),
                    ));
                }
                Some(canonical)
            }
            None => None,
        };

        let http_ports = NativeHttpPorts::new(config.gateway_url.clone());

        let mut supervisor = ActorSupervisor::start(SupervisorParams {
            config: config.clone(),
            stores: Arc::clone(&stores),
            http_ports,
            gateway_key,
            runner_edge_key,
            live_runners: Arc::clone(&live_runners),
            runner_link: runner_link.clone(),
            line_tools,
            runner_version: options.runner_version,
            binary_id: options.binary_id,
            test_hooks: options.test_hooks,
        })
        .await?;

        let tcp_listener = match TcpListener::bind(config.listen).await {
            Ok(listener) => listener,
            Err(error) => {
                supervisor.shutdown().await;
                let _ = stores.checkpoint_all_and_close();
                return Err(LifecycleError::Io(error));
            }
        };
        let listen_addr = tcp_listener.local_addr()?;
        // The token socket comes first, so a host that reports its status, or is
        // ready for systemd, takes token edits too.
        let sockets = TokenSocket::serve(
            config.token_socket(),
            Arc::clone(&token_auth),
            supervisor.bus(),
        )
        .and_then(|tokens| Ok((tokens, bind_unix_admin_socket(&config.admin_socket)?)));
        let (token_socket, unix_listener) = match sockets {
            Ok(listeners) => listeners,
            Err(error) => {
                supervisor.shutdown().await;
                let _ = stores.checkpoint_all_and_close();
                return Err(LifecycleError::Io(error));
            }
        };

        let draining = Arc::new(AtomicBool::new(false));
        let (drain_tx, drain_rx) = mpsc::channel(4);

        let state = Arc::new(ServerState {
            config: config.clone(),
            home_id: supervisor.home_id().to_owned(),
            version: options.version,
            started_at_ms: now_unix_ms(),
            listen_addr,
            bus: supervisor.bus(),
            stores: Arc::clone(&stores),
            token_auth: Arc::clone(&token_auth),
            live_runners: Arc::clone(&live_runners),
            runner_link: runner_link.clone(),
            draining: Arc::clone(&draining),
            drain_tx,
            test_hooks: options.test_hooks,
            assets_dir_canonical,
            max_tcp_connections: options.max_tcp_connections.max(1),
            header_read_timeout: options.header_read_timeout,
            body_read_timeout: options.body_read_timeout,
        });

        let (tcp_stop, tcp_stop_rx) = watch::channel(false);
        let tcp_task = tokio::spawn(serve_tcp_listener(
            tcp_listener,
            Arc::clone(&state),
            tcp_stop_rx,
        ));

        let (unix_stop, unix_stop_rx) = watch::channel(false);
        let unix_task = tokio::spawn(serve_unix_admin_listener(
            unix_listener,
            state,
            unix_stop_rx,
        ));

        let _ = notify::notify_ready();

        Ok(Self {
            config,
            listen_addr,
            supervisor,
            stores,
            token_auth,
            live_runners,
            runner_link,
            draining,
            drain_rx: Some(drain_rx),
            tcp_stop: Some(tcp_stop),
            tcp_task: Some(tcp_task),
            unix_stop: Some(unix_stop),
            unix_task: Some(unix_task),
            token_socket: Some(token_socket),
            lock: Some(lock),
        })
    }

    /// Admitted stable Home UUID.
    #[must_use]
    pub fn home_id(&self) -> &str {
        self.supervisor.home_id()
    }

    /// Bound TCP listener address.
    #[must_use]
    pub const fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// Path to the active `0600` Unix admin socket.
    #[must_use]
    pub fn admin_socket(&self) -> &Path {
        &self.config.admin_socket
    }

    /// Live [`TokenAuth`] handle (supports runtime token add/list/revoke).
    #[must_use]
    pub fn token_auth(&self) -> &Arc<TokenAuth> {
        &self.token_auth
    }

    /// Live hot-reloadable [`LiveRunners`] registry (static `host.toml` + dynamic `runners.toml`).
    #[must_use]
    pub fn live_runners(&self) -> &Arc<LiveRunners> {
        &self.live_runners
    }

    /// In-process [`RunnerLink`] handle if configured.
    #[must_use]
    pub fn runner_link(&self) -> Option<&Arc<RunnerLink>> {
        self.runner_link.as_ref()
    }

    /// Typed actor bus handle.
    #[must_use]
    pub fn bus(&self) -> ActorBus {
        self.supervisor.bus()
    }

    /// Runs until either `POST /_host/drain` arrives on the Unix admin socket
    /// or `SIGTERM` / `SIGINT` is delivered, then executes [`Self::drain`].
    pub async fn run_until_shutdown(mut self) -> Result<(), LifecycleError> {
        let mut drain_rx = self.drain_rx.take().ok_or_else(|| {
            LifecycleError::InvalidSetup("drain receiver already taken".to_owned())
        })?;
        let mut sigterm =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        let request = tokio::select! {
            req = drain_rx.recv() => req.unwrap_or(DrainRequest {
                timeout: Duration::from_millis(DEFAULT_DRAIN_TIMEOUT_MS),
                cut: false,
            }),
            _ = sigterm.recv() => DrainRequest {
                timeout: Duration::from_millis(DEFAULT_DRAIN_TIMEOUT_MS),
                cut: false,
            },
            _ = tokio::signal::ctrl_c() => DrainRequest {
                timeout: Duration::from_millis(DEFAULT_DRAIN_TIMEOUT_MS),
                cut: false,
            },
        };
        // Give the Unix socket handler a brief moment to flush its HTTP 200 JSON ack.
        tokio::time::sleep(Duration::from_millis(25)).await;
        self.drain(request.timeout, request.cut).await
    }

    /// Performs an orderly drain and clean shutdown:
    /// 1. Emits `sd_notify("STOPPING=1")`.
    /// 2. Stops accepting new TCP connections/requests (late requests get `503`).
    /// 3. Closes all active `/wire` client `WebSockets` with `1012 Service Restart`.
    /// 4. Waits up to `timeout` (unless `cut == true`) for active Lines to quiesce.
    /// 5. Shuts down all actor shards + Home thread cleanly.
    /// 6. Checkpoints all open SQLite stores (`PRAGMA wal_checkpoint(TRUNCATE)`) and closes them.
    /// 7. Stops the Unix admin and token sockets, removes their files, and releases `host.lock`.
    pub async fn drain(mut self, timeout: Duration, cut: bool) -> Result<(), LifecycleError> {
        let _ = notify::notify_stopping();
        self.draining.store(true, Ordering::Release);

        // Stop accepting new TCP connections.
        if let Some(tx) = self.tcp_stop.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.tcp_task.take() {
            let _ = task.await;
        }

        // Close all active /wire WebSockets with 1012 Service Restart and let
        // writer tasks flush their close frames.
        let bus = self.supervisor.bus();
        let closed = bus.home_close_all_sockets(1012, "service restart").await;
        if closed > 0 {
            let ws_deadline = tokio::time::Instant::now()
                + WS_DRAIN_WAIT.min(timeout.max(Duration::from_millis(200)));
            while bus.counters().active_ws_sockets() > 0
                && tokio::time::Instant::now() < ws_deadline
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }

        // Wait for active Line turns/outboxes to quiesce unless `cut` was requested.
        let clamped_timeout = timeout.min(Duration::from_millis(MAX_DRAIN_TIMEOUT_MS));
        if !cut && !clamped_timeout.is_zero() {
            let now = tokio::time::Instant::now();
            let deadline = now.checked_add(clamped_timeout).unwrap_or(now);
            while tokio::time::Instant::now() < deadline {
                if bus.all_shards_quiescent().await {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        // Shut down both Unix listeners before closing actor stores.
        if let Some(tx) = self.unix_stop.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.unix_task.take() {
            let _ = task.await;
        }
        remove_unix_admin_socket(&self.config.admin_socket);
        if let Some(socket) = self.token_socket.take() {
            socket.stop().await;
        }

        // Shut down all actor threads so zero Arc<NativeDatabase> handles remain.
        self.supervisor.shutdown().await;

        // Checkpoint WAL (TRUNCATE) and close all open SQLite stores cleanly.
        self.stores.checkpoint_all_and_close()?;

        // Release exclusive host.lock last.
        self.lock = None;
        Ok(())
    }
}

impl Drop for NativeHost {
    fn drop(&mut self) {
        self.draining.store(true, Ordering::Release);
        if let Some(tx) = self.tcp_stop.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.tcp_task.take() {
            task.abort();
        }
        if let Some(tx) = self.unix_stop.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.unix_task.take() {
            task.abort();
        }
        remove_unix_admin_socket(&self.config.admin_socket);
    }
}

/// Reads the persisted `cloud_admission` schema revision for `home` read-only
/// before `HomeActor::admit` runs, returning `None` for a fresh/missing DB.
pub(crate) fn inspect_stored_home_revision(path: &Path) -> Option<u64> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    let bytes: Vec<u8> = conn
        .query_row(
            "SELECT schema_revision FROM cloud_admission WHERE singleton = 1 AND app = 'home'",
            [],
            |row| row.get(0),
        )
        .ok()?;
    let arr: [u8; 8] = bytes.try_into().ok()?;
    Some(u64::from_be_bytes(arr))
}

fn read_trimmed_secret(path: &Path) -> Result<Zeroizing<String>, LifecycleError> {
    let raw = read_private_bytes(path, MAX_SECRET_FILE_BYTES)?;
    let text = std::str::from_utf8(&raw).map_err(|_| {
        LifecycleError::InvalidSetup(format!("secret {} is not UTF-8", path.display()))
    })?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(LifecycleError::InvalidSetup(format!(
            "secret {} is empty",
            path.display()
        )));
    }
    Ok(Zeroizing::new(trimmed.to_owned()))
}

fn load_optional_secret(
    path: &Path,
    required: bool,
) -> Result<Option<Zeroizing<String>>, LifecycleError> {
    match read_trimmed_secret(path) {
        Ok(secret) => Ok(Some(secret)),
        Err(LifecycleError::Io(error)) if !required && error.kind() == io::ErrorKind::NotFound => {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};

    use futures_util::future::join;

    use super::*;
    use crate::alarms::ActorTarget;

    fn tree(id: &str) -> ActorTarget {
        ActorTarget::Tree(id.to_owned())
    }

    fn line(id: &str) -> ActorTarget {
        ActorTarget::Line(id.to_owned())
    }

    #[tokio::test]
    async fn an_alarm_wakes_only_an_actor_that_has_a_store() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let log = root.join("log");
        tracing_subscriber::fmt()
            .with_writer(Arc::new(File::create(&log).unwrap()))
            .with_ansi(false)
            .init();
        let mut config = HostConfig::parse(&format!(
            "state_dir = \"{0}/state\"\nconfig_dir = \"{0}/config\"\n\
             web_origin = \"http://127.0.0.1:1\"\n",
            root.display()
        ))
        .unwrap();
        config.listen.set_port(0);
        crate::io_file::ensure_private_dir(&config.config_dir).unwrap();
        let host = NativeHost::start(config).await.unwrap();
        let (bus, stores) = (host.bus(), &host.stores);
        let on_disk = |target: &ActorTarget| match target {
            ActorTarget::Home => unreachable!(),
            ActorTarget::Tree(id) => stores.tree_db_path(id).unwrap().exists(),
            ActorTarget::Line(id) => stores.line_dir_path(id).unwrap().exists(),
        };

        drop(stores.open_tree("erased").unwrap());
        stores.forget_tree("erased").unwrap();
        drop(stores.open_line_state("erased").unwrap());
        stores.forget_line("erased").unwrap();
        drop(stores.open_tree("closed").unwrap());
        stores.close_tree("closed").unwrap();
        for target in [
            tree("erased"),
            line("erased"),
            tree("lost"),
            line("lost"),
            tree("closed"),
        ] {
            assert!(bus.fire_alarm(target));
        }
        // The alarm of a new tree comes right behind what creates it.
        let alarm = async { bus.fire_alarm(tree("new")) };
        let (created, fired) = join(bus.tree_root_turn("new"), alarm).await;
        assert!(created.is_ok() && fired);
        while !bus.all_shards_quiescent().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        for target in [tree("erased"), line("erased"), tree("lost"), line("lost")] {
            assert!(!on_disk(&target), "an alarm made a store for {target:?}");
        }
        assert!(on_disk(&tree("closed")) && on_disk(&tree("new")));
        assert_eq!(
            (bus.counters().open_trees(), bus.counters().open_lines()),
            (2, 0)
        );
        // Only the stores this host did not erase are reported.
        let log = fs::read_to_string(&log).unwrap();
        let reported: Vec<&str> = log
            .lines()
            .filter(|row| row.contains("alarm ignored"))
            .collect();
        assert_eq!(reported.len(), 2, "{log}");
        for lost in [r#"Tree("lost")"#, r#"Line("lost")"#] {
            assert!(reported.iter().any(|row| row.contains(lost)), "{log}");
        }
        host.drain(Duration::from_secs(3), true).await.unwrap();
    }
}
