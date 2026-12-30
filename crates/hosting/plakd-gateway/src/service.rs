//! The gateway process: exclusive holder, listeners, and bounded drain.

use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use plakous::gateway::server::{Peer, RelayServer};
use tokio::net::{TcpListener, UnixListener};
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use super::accounts::GatewayAccounts;
use super::audit::Audit;
use super::callers::Callers;
use super::dispatch::GatewayState;
use super::flags::Flags;
#[cfg(test)]
use super::holder::HolderMode;
use super::holder::{self, HolderLock};
use super::io_file::ensure_private_dir;
use super::product::ProductGateway;
use super::server_config::{self, MAX_TCP_CONNECTIONS, MAX_UNIX_CONNECTIONS, ServerConfig};
use super::worker::{AccountThread, AccountWorker};
use plakd_accounts::home::AccountHome;

pub(crate) struct Gateway {
    state: Arc<GatewayState>,
    server: RelayServer<ProductGateway>,
    accounts: AccountThread,
    lock: Arc<HolderLock>,
}

impl Gateway {
    /// Opens the service files and takes the exclusive holder. The service
    /// is the store's custodian: it never relays to a gateway, even when the
    /// shared home's config.toml names this one.
    pub(crate) fn open_with(home: &AccountHome, config: ServerConfig) -> Result<Self, String> {
        let _ = ensure_private_dir(&ServerConfig::gateway_dir(home));
        let lock_path = holder::lock_path(&config.state_root);
        let lock = HolderLock::acquire_service(&lock_path).map_err(|error| {
            if holder::is_busy(&error) {
                "the credential store already has a gateway; stop it before `plak-gateway serve`"
                    .to_owned()
            } else {
                error.to_string()
            }
        })?;
        let instance = plakous::gateway::server::new_instance()
            .ok_or_else(|| "could not mint a gateway instance".to_owned())?;
        let callers = Callers::load(&server_config::callers_path(home))
            .map_err(|error| format!("callers.json: {error}"))?;
        let flags = Flags::load(&server_config::flags_path(home))?;
        let audit = Arc::new(
            Audit::open(
                server_config::audit_dir(home),
                config.audit_retention_days,
                Some((
                    server_config::audit_failures_path(home),
                    instance.as_str().to_owned(),
                )),
            )
            .map_err(|error| error.to_string())?,
        );
        let upstream = plakous::gateway::server::http1_upstream()
            .map_err(|error| format!("gateway upstream client: {error}"))?;
        let accounts =
            GatewayAccounts::open(&config, home.clone(), instance.clone(), Arc::clone(&audit))?;
        let lock = Arc::new(lock);
        let (worker, accounts) = AccountWorker::start(accounts, Arc::clone(&lock))
            .map_err(|error| format!("could not start gateway account worker: {error}"))?;
        let account_limit = super::account_limit::AccountLimit::for_config(&config);
        let state = Arc::new(GatewayState {
            instance,
            config,
            callers: Mutex::new(callers),
            flags: Mutex::new(flags),
            audit,
            accounts: worker,
            inflight: std::sync::atomic::AtomicU32::new(0),
            caller_inflight: Mutex::new(std::collections::HashMap::new()),
            draining: std::sync::atomic::AtomicBool::new(false),
            listeners: Mutex::new(Vec::new()),
            shutdown: tokio::sync::Notify::new(),
            next_relay_id: std::sync::atomic::AtomicU64::new(1),
            relays: Mutex::new(std::collections::HashMap::new()),
            account_limit,
        });
        let product = Arc::new(ProductGateway::new(home, Arc::clone(&state)));
        let bound = usize::try_from(state.config.max_request_body_bytes).unwrap_or(usize::MAX);
        let server = RelayServer::new(product, upstream, state.instance.clone())
            .with_max_request_body_bytes(bound);
        #[cfg(feature = "test-support")]
        let server = crate::test_hooks::gateway_loopback_anthropic(server)?;
        Ok(Self {
            state,
            server,
            accounts,
            lock,
        })
    }

    /// The service with the Anthropic upstream dialed at loopback `port`.
    #[cfg(test)]
    pub(crate) fn anthropic_at(mut self, port: u16) -> Self {
        self.server = plakous_offline_crash_harness::with_gateway_loopback(
            self.server,
            "https://api.anthropic.com",
            port,
        )
        .unwrap();
        self
    }

    /// Foreground serve until SIGTERM, Ctrl-C or an admin drain. The holder
    /// lock is released only after in-flight relays and refresh claims
    /// settled (or their deadline passed), the runtime shuts down and the
    /// account worker joins.
    pub(crate) fn serve_foreground(self) -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(GATEWAY_WORKER_THREADS)
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?;
        self.serve_on(runtime)
    }

    pub(super) fn serve_on(self, runtime: tokio::runtime::Runtime) -> Result<(), String> {
        let Self {
            state,
            server,
            accounts,
            lock,
        } = self;
        let stop_state = Arc::clone(&state);
        let listening = Arc::clone(&lock);
        let result = runtime.block_on(async move {
            let stop = async move {
                let mut terminate =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                        .map_err(|error| error.to_string())?;
                tokio::select! {
                    result = tokio::signal::ctrl_c() => {
                        result.map_err(|error| error.to_string())?;
                    }
                    _ = terminate.recv() => {}
                    () = stop_state.shutdown.notified() => {}
                }
                stop_state.draining.store(true, Ordering::Relaxed);
                stop_state.account_limit.drain();
                Ok(())
            };
            run(
                state,
                server,
                &listening,
                stop,
                [MAX_UNIX_CONNECTIONS as usize, MAX_TCP_CONNECTIONS as usize],
            )
            .await
        });
        let deadline = Instant::now() + RUNTIME_SHUTDOWN;
        accounts.close();
        runtime.shutdown_timeout(deadline.saturating_duration_since(Instant::now()));
        finish_accounts(accounts, lock, deadline)?;
        result
    }
}

fn finish_accounts(
    accounts: AccountThread,
    lock: Arc<HolderLock>,
    deadline: Instant,
) -> Result<(), String> {
    if accounts.join_until(deadline) {
        return Ok(());
    }
    // Keep the exclusive holder advertised until process exit even
    // if the detached account worker eventually finishes.
    std::mem::forget(lock);
    Err("gateway account worker did not stop before the shutdown deadline".to_owned())
}

/// Bounded Tokio worker pool for `plak-gateway serve` so idle servers do not
/// spin up one thread per host CPU core.
const GATEWAY_WORKER_THREADS: usize = 4;

/// One-request Unix connections reserved for local emergency control.
const CONTROL_CAP: usize = 4;

/// How long in-flight relays, refresh claims and admin calls may take to
/// settle once the service stops accepting.
const DRAIN_DEADLINE: Duration = Duration::from_secs(30);

/// How long the runtime's remaining tasks get after the drain deadline.
const RUNTIME_SHUTDOWN: Duration = Duration::from_secs(5);

async fn run(
    state: Arc<GatewayState>,
    server: RelayServer<ProductGateway>,
    lock: &HolderLock,
    stop: impl Future<Output = Result<(), String>>,
    [unix_cap, tcp_cap]: [usize; 2],
) -> Result<(), String> {
    prepare_socket(&state.config.socket)?;
    let unix = UnixListener::bind(&state.config.socket)
        .map_err(|error| format!("could not bind {}: {error}", state.config.socket.display()))?;
    std::fs::set_permissions(&state.config.socket, std::fs::Permissions::from_mode(0o600))
        .map_err(|error| error.to_string())?;
    let tcp = match state.config.listen_tcp {
        Some(addr) => {
            if !super::address::interface_has(addr.ip()) {
                return Err(format!("listen_tcp {addr} is not assigned on this machine"));
            }
            let listener = TcpListener::bind(addr)
                .await
                .map_err(|error| format!("could not bind {addr}: {error}"))?;
            Some(listener)
        }
        None => None,
    };
    lock.advertise(&state.config.socket)
        .map_err(|error| format!("could not advertise the gateway listener: {error}"))?;
    {
        let mut listeners = super::dispatch::lock(&state.listeners);
        listeners.push(format!("unix:{}", state.config.socket.display()));
        if let Some(listener) = &tcp {
            let addr = listener.local_addr().map_err(|error| error.to_string())?;
            #[cfg(feature = "test-support")]
            crate::test_hooks::gateway_bound_port(addr.port())?;
            listeners.push(format!("tcp:{addr}"));
        }
    }
    let server = server.with_max_connections(unix_cap + tcp_cap + CONTROL_CAP);
    let unix_controls = Arc::new(Semaphore::new(CONTROL_CAP));
    let unix_connections = Arc::new(Semaphore::new(unix_cap));
    let tcp_connections = Arc::new(Semaphore::new(tcp_cap));
    let mut connections = JoinSet::new();
    // One bounded overload response per listener. Leave later dials queued
    // in the listener backlog while it flushes, without blocking the other listener.
    let mut unix_busy = JoinSet::new();
    let mut tcp_busy = JoinSet::new();
    tokio::pin!(stop);
    loop {
        if state.draining.load(Ordering::Relaxed) {
            break;
        }
        tokio::select! {
            result = &mut stop => {
                result?;
                break;
            }
            _ = connections.join_next(), if !connections.is_empty() => {}
            _ = unix_busy.join_next(), if !unix_busy.is_empty() => {}
            _ = tcp_busy.join_next(), if !tcp_busy.is_empty() => {}
            accepted = unix.accept(), if unix_busy.is_empty() => {
                let Some((stream, _)) = accepted_or_pause(accepted, &mut unix_busy) else { continue; };
                let same_user = stream.peer_cred().map(|cred| cred.uid()).ok()
                    == Some(rustix::process::geteuid().as_raw());
                let peer = Peer::Unix { same_user };
                let task = server.clone();
                let Ok(permit) = Arc::clone(&unix_connections).try_acquire_owned() else {
                    if same_user && let Ok(permit) = Arc::clone(&unix_controls).try_acquire_owned() {
                        connections.spawn(async move {
                            let _permit = permit;
                            let _ = task.serve_control(stream, peer, |body| {
                                super::dispatch::decode(body).is_ok_and(|request| super::dispatch::emergency(&request))
                            }).await;
                        });
                    } else {
                        unix_busy.spawn(async move { let _ = RelayServer::<ProductGateway>::serve_busy(stream).await; });
                    }
                    continue;
                };
                connections.spawn(async move {
                    let _permit = permit;
                    let _ = task.serve(stream, peer).await;
                });
            }
            accepted = accept_tcp(tcp.as_ref()), if tcp.is_some() && tcp_busy.is_empty() => {
                let Some((stream, peer_addr)) = accepted_or_pause(accepted, &mut tcp_busy) else { continue; };
                let Ok(permit) = Arc::clone(&tcp_connections).try_acquire_owned() else {
                    tcp_busy.spawn(async move { let _ = RelayServer::<ProductGateway>::serve_busy(stream).await; });
                    continue;
                };
                let peer = Peer::Tcp(peer_addr);
                let task = server.clone();
                connections.spawn(async move {
                    let _permit = permit;
                    let _ = task.serve(stream, peer).await;
                });
            }
        }
    }
    // Stop new dials at connect, not after the caller has written into an
    // unserviced backlog. Already accepted connections still flush replies.
    drop(unix);
    drop(tcp);
    server.drain();
    super::dispatch::lock(&state.listeners).clear();
    let _ = tokio::time::timeout(DRAIN_DEADLINE, finish_connections(connections, &state)).await;
    Ok(())
}

pub(super) async fn finish_connections(mut connections: JoinSet<()>, state: &GatewayState) {
    // A call leaves the in-flight count before HTTP has flushed its reply.
    // Join the connections too, including the one that requested drain.
    while connections.join_next().await.is_some() {}
    // Detached claims may outlive a caller that closed its connection.
    while state.inflight.load(Ordering::Relaxed) > 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Pause only the failing listener, leaving shutdown and the other listener live.
fn accepted_or_pause<T>(result: std::io::Result<T>, busy: &mut JoinSet<()>) -> Option<T> {
    if result.is_err() {
        busy.spawn(tokio::time::sleep(Duration::from_millis(75)));
    }
    result.ok()
}

async fn accept_tcp(
    listener: Option<&TcpListener>,
) -> std::io::Result<(tokio::net::TcpStream, SocketAddr)> {
    match listener {
        Some(listener) => listener.accept().await,
        None => std::future::pending().await,
    }
}

/// A stale socket of this user is replaced; anything else at the path is
/// refused, never unlinked.
fn prepare_socket(path: &PathBuf) -> Result<(), String> {
    use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent).map_err(|error| error.to_string())?;
    }
    match std::fs::symlink_metadata(path) {
        Ok(meta)
            if meta.file_type().is_socket()
                && meta.uid() == rustix::process::geteuid().as_raw() =>
        {
            std::fs::remove_file(path).map_err(|error| error.to_string())
        }
        Ok(_) => Err(format!(
            "{} exists and is not this user's socket; remove it or set another gateway.toml socket",
            path.display()
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.to_string()),
    }
}

impl std::fmt::Display for super::callers::CallerError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Exists => formatter.write_str("caller exists"),
            Self::Unknown => formatter.write_str("caller unknown"),
            Self::ScopeLimit => formatter.write_str("caller holds too many scopes"),
            Self::Write(error) => error.fmt(formatter),
            Self::Io(message) | Self::Malformed(message) => formatter.write_str(message),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use plakous::gateway::protocol::admin::{AdminRequest, AdminResponse};
    use plakous::gateway::protocol::{Endpoint, PROTOCOL_VERSION, call};
    use plakous::gateway::{GatewayEndpoint, RelayCallError, RelayClient};

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn persistent_accept_errors_pause_each_retry() {
        let mut busy = JoinSet::new();
        let start = tokio::time::Instant::now();
        for _ in 0..2 {
            assert_eq!(
                accepted_or_pause::<()>(Err(std::io::Error::other("EMFILE")), &mut busy),
                None
            );
            assert!(!busy.is_empty());
            busy.join_next().await.unwrap().unwrap();
        }
        assert!(start.elapsed() >= Duration::from_millis(150));
        assert_eq!(accepted_or_pause(Ok(1), &mut busy), Some(1));
        assert!(busy.is_empty());
    }

    /// Parks the worker until `release` sends, after saying so on `started`.
    fn hold(
        worker: &AccountWorker,
        started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
    ) -> Option<()> {
        worker.run(move |_| {
            started.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(10)).unwrap();
        })
    }

    #[tokio::test]
    async fn saturated_listeners_reserve_only_local_control() {
        use plakous::gateway::protocol::admin::DisableTarget;
        use plakous::gateway::protocol::refusal::GatewayRefusal;
        use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};

        async fn start_request(io: &mut (impl AsyncRead + AsyncWrite + Unpin)) -> u16 {
            io.write_all(b"GET /versions HTTP/1.1\r\nhost: gateway\r\n\r\n")
                .await
                .unwrap();
            let mut status = [0; 12];
            io.read_exact(&mut status).await.unwrap();
            std::str::from_utf8(&status[9..]).unwrap().parse().unwrap()
        }
        async fn expect_busy(io: &mut (impl AsyncRead + AsyncWrite + Unpin)) {
            assert_eq!(start_request(io).await, 503);
            let mut response = Vec::new();
            io.read_to_end(&mut response).await.unwrap();
            let response = String::from_utf8(response).unwrap();
            assert!(response.contains("plak-gateway-error: busy"), "{response}");
            assert!(response.contains(r#""code":"busy""#), "{response}");
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            let (_temp, home) = crate::tests::home();
            let mut state = crate::tests::state_for(&home);
            Arc::get_mut(&mut state).unwrap().config.listen_tcp =
                Some("127.0.0.1:0".parse().unwrap());
            let server = RelayServer::new(
                Arc::new(ProductGateway::new(&home, Arc::clone(&state))),
                plakous::gateway::server::http1_upstream().unwrap(),
                state.instance.clone(),
            );
            let socket = state.config.socket.clone();
            let lock = HolderLock::try_acquire(
                &holder::lock_path(&state.config.state_root),
                HolderMode::Exclusive,
            )
            .unwrap();
            let (stop, stopping) = tokio::sync::oneshot::channel();
            let running = Arc::clone(&state);
            let service = tokio::spawn(async move {
                run(
                    running,
                    server,
                    &lock,
                    async { stopping.await.map_err(|e| e.to_string()) },
                    [1, 1],
                )
                .await
            });
            let tcp: SocketAddr = loop {
                if let Some(addr) = state.listeners.lock().unwrap().iter().find_map(|endpoint| {
                    endpoint
                        .strip_prefix("tcp:")
                        .and_then(|addr| addr.parse().ok())
                }) {
                    break addr;
                }
                tokio::task::yield_now().await;
            };
            let mut unix_hold = tokio::net::UnixStream::connect(&socket).await.unwrap();
            assert_eq!(start_request(&mut unix_hold).await, 200);
            let mut tcp_hold = tokio::net::TcpStream::connect(tcp).await.unwrap();
            assert_eq!(start_request(&mut tcp_hold).await, 401);
            expect_busy(&mut tokio::net::TcpStream::connect(tcp).await.unwrap()).await;
            let relay = RelayClient::new(GatewayEndpoint::Unix(socket), None).unwrap();
            let control = RelayClient::call_control();
            assert!(matches!(
                relay
                    .call(
                        Endpoint::Admin,
                        call::encode(&AdminRequest::List {}).unwrap(),
                        &control
                    )
                    .await,
                Err(RelayCallError::Refused(GatewayRefusal::Busy { .. }))
            ));
            for (request, expected) in [
                (
                    AdminRequest::Disable {
                        target: DisableTarget::All {},
                        cut: true,
                    },
                    AdminResponse::Disabled {},
                ),
                (
                    AdminRequest::Enable {
                        target: DisableTarget::All {},
                    },
                    AdminResponse::Enabled {},
                ),
                (AdminRequest::Drain {}, AdminResponse::Draining {}),
            ] {
                let reply = relay
                    .call(Endpoint::Admin, call::encode(&request).unwrap(), &control)
                    .await
                    .unwrap();
                assert_eq!(call::decode::<AdminResponse>(&reply).unwrap(), expected);
            }
            drop((unix_hold, tcp_hold));
            let _ = stop.send(());
            service.await.unwrap().unwrap();
        })
        .await
        .expect("both listeners answer and drain");
    }

    #[tokio::test]
    async fn product_gateway_closes_listeners_and_flushes_an_accepted_call_during_drain() {
        use std::io::Read as _;

        use tokio::io::AsyncWriteExt as _;

        let (_temp, home) = crate::tests::home();
        let mut state = crate::tests::state_for(&home);
        Arc::get_mut(&mut state).unwrap().config.listen_tcp = Some("127.0.0.1:0".parse().unwrap());
        let (started, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let parked = Arc::clone(&state);
        let holding = std::thread::spawn(move || hold(&parked.accounts, started, released));
        entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let server = RelayServer::new(
            Arc::new(ProductGateway::new(&home, Arc::clone(&state))),
            plakous::gateway::server::http1_upstream().unwrap(),
            state.instance.clone(),
        );
        let lock_path = holder::lock_path(&state.config.state_root);
        let lock = HolderLock::try_acquire(&lock_path, HolderMode::Exclusive).unwrap();
        let socket = state.config.socket.clone();
        let running = Arc::clone(&state);
        let service = tokio::spawn(async move {
            run(
                Arc::clone(&running),
                server,
                &lock,
                async {
                    running.shutdown.notified().await;
                    Ok(())
                },
                [MAX_UNIX_CONNECTIONS as usize, MAX_TCP_CONNECTIONS as usize],
            )
            .await
        });
        let tcp = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Some(addr) = state.listeners.lock().unwrap().iter().find_map(|endpoint| {
                    endpoint
                        .strip_prefix("tcp:")
                        .map(|addr| addr.parse().unwrap())
                }) {
                    break addr;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut peer = tokio::net::UnixStream::connect(&socket).await.unwrap();
        let list = call::encode(&AdminRequest::List {}).unwrap();
        let head = format!(
            "POST {} HTTP/1.1\r\nhost: gateway\r\ncontent-length: {}\r\n\r\n",
            Endpoint::Admin.path(PROTOCOL_VERSION),
            list.len(),
        );
        peer.write_all(head.as_bytes()).await.unwrap();
        peer.write_all(&list).await.unwrap();
        // Keep a nonblocking OS socket: after run returns the full reply and
        // EOF must already be readable, not depend on another reactor poll.
        let mut peer = peer.into_std().unwrap();
        let relay = RelayClient::new(GatewayEndpoint::Unix(socket), None).unwrap();
        let control = RelayClient::call_control();
        // The list call is in flight, queued behind the held worker.
        tokio::time::timeout(Duration::from_secs(5), async {
            while state.inflight.load(Ordering::Relaxed) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let acknowledgement = relay
            .call(
                Endpoint::Admin,
                call::encode(&AdminRequest::Drain {}).unwrap(),
                &control,
            )
            .await
            .unwrap();
        assert_eq!(
            call::decode::<AdminResponse>(&acknowledgement).unwrap(),
            AdminResponse::Draining {}
        );
        assert_fresh_dials_are_unsent(&state, &relay, tcp, list).await;
        let Err(error) = HolderLock::try_acquire(&lock_path, HolderMode::Shared) else {
            panic!("the drain released credential custody early");
        };
        assert!(holder::is_busy(&error), "{error}");
        assert!(!service.is_finished());
        release.send(()).unwrap();
        assert_eq!(holding.join().unwrap(), Some(()));
        service.await.unwrap().unwrap();
        let mut reply = String::new();
        peer.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        assert!(
            reply.contains(r#"{"response":"accounts","accounts":["#),
            "{reply}"
        );
    }

    async fn assert_fresh_dials_are_unsent(
        state: &GatewayState,
        unix: &RelayClient,
        tcp: SocketAddr,
        list: Vec<u8>,
    ) {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !state.listeners.lock().unwrap().is_empty() {
                tokio::task::yield_now().await;
            }
            // The Unix client has already negotiated; its next admin call
            // must fail at dial, not after sending a request into the backlog.
            let control = RelayClient::call_control();
            let unix_error = unix
                .call(Endpoint::Admin, list, &control)
                .await
                .unwrap_err();
            let tcp = RelayClient::new(GatewayEndpoint::Tcp(tcp), None).unwrap();
            let tcp_error = tcp.version(&control).await.unwrap_err();
            for error in [unix_error, tcp_error] {
                let RelayCallError::Transport(failure) = error else {
                    panic!("expected a connect failure, got {error:?}");
                };
                assert_eq!(
                    failure.to_string(),
                    "HTTP transport failed in Connect (NotStarted, Io)"
                );
            }
        })
        .await
        .expect("fresh dials must fail while the accepted call is held");
    }

    #[test]
    fn join_timeout_keeps_holder_even_after_worker_finishes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private/holder");
        let lock = Arc::new(HolderLock::try_acquire(&path, HolderMode::Exclusive).unwrap());
        let retained = Arc::downgrade(&lock);
        let (started, entered) = mpsc::channel();
        let (release, released) = mpsc::channel();
        let (_dir, home) = crate::tests::home();
        let (worker, accounts) =
            AccountWorker::start(crate::tests::open_accounts(&home), Arc::clone(&lock)).unwrap();
        let call = std::thread::spawn(move || hold(&worker, started, released));
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        accounts.close();
        assert!(finish_accounts(accounts, lock, Instant::now()).is_err());
        let check_exclusive = || match HolderLock::try_acquire(&path, HolderMode::Shared) {
            Ok(_) => panic!("the exclusive holder was released"),
            Err(error) => assert!(holder::is_busy(&error), "{error}"),
        };
        check_exclusive();
        release.send(()).unwrap();
        assert_eq!(call.join().unwrap(), Some(()));
        let deadline = Instant::now() + Duration::from_secs(2);
        while retained.strong_count() > 1 {
            assert!(
                Instant::now() < deadline,
                "worker did not drop its holder reference"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        check_exclusive();
    }
}
