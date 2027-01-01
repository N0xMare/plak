mod carrier;
pub(crate) mod keys;
pub(crate) mod onboarding;
pub use onboarding::{InitEdge, identity, init_edge};
pub(crate) mod policy;
pub(crate) mod readings;
mod relay;

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use plakous::runner::protocol::{HostFrame, frame};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use url::Url;

use crate::home::{RunnerHome, RunnerToml, validate_edge_name, validate_host_id};
use crate::machine::{Machine, START_WAIT, checked_socket, start_daemon};
use crate::{Failure, Result};

pub(crate) use keys::public_key;

const HANDSHAKE_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Eq, PartialEq)]
/// Canonical relay URL and transcript scope, with no inline credentials.
struct Relay {
    url: Url,
    machine: String,
    home: String,
}

fn is_loopback_ip(url: &Url) -> bool {
    matches!(
        url.host(),
        Some(url::Host::Ipv4(ip)) if ip == std::net::Ipv4Addr::LOCALHOST
    ) || matches!(
        url.host(),
        Some(url::Host::Ipv6(ip)) if ip == std::net::Ipv6Addr::LOCALHOST
    )
}

impl Relay {
    fn parse(value: &str) -> io::Result<Self> {
        if value.len() > 512 || (!value.starts_with("wss://") && !value.starts_with("ws://")) {
            return Err(failed());
        }
        let url = Url::parse(value).map_err(|_| failed())?;
        if url.as_str() != value
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.scheme() == "ws" && !is_loopback_ip(&url))
        {
            return Err(failed());
        }
        let mut parts = url.path().split('/');
        let (Some(""), Some("v1"), Some(deployment), Some(machine), Some(home), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(failed());
        };
        let lower_hex = |byte: u8| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte);
        if !(1..=63).contains(&deployment.len())
            || !deployment
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || machine.len() != 64
            || !machine.bytes().all(lower_hex)
            || validate_host_id(home).is_err()
        {
            return Err(failed());
        }
        Ok(Self {
            machine: machine.into(),
            home: home.into(),
            url,
        })
    }

    fn is_plaintext_loopback(&self) -> bool {
        self.url.scheme() == "ws" && is_loopback_ip(&self.url)
    }

    fn matches_machine(&self, machine: &str) -> bool {
        self.machine == fingerprint(machine)
    }

    fn host_authority(&self) -> String {
        match (self.url.host_str(), self.url.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_owned(),
            _ => String::new(),
        }
    }
}

/// The home ID encoded in a valid relay URL, when the URL parses cleanly.
pub(crate) fn relay_home(url: &str) -> Option<String> {
    Relay::parse(url).ok().map(|relay| relay.home)
}

fn fingerprint(machine: &str) -> String {
    hex_digest(&Sha256::digest(machine.as_bytes()))
}

/// Lowercase hexadecimal of `bytes`.
pub(crate) fn hex_digest(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 16] = b"0123456789abcdef";
    bytes
        .iter()
        .flat_map(|byte| {
            [
                ALPHABET[usize::from(byte >> 4)],
                ALPHABET[usize::from(byte & 15)],
            ]
        })
        .map(char::from)
        .collect()
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Home-configured dial and credential references for an edge runner.
struct EdgeEndpoint {
    relay: Relay,
    key_file: PathBuf,
    token_file: PathBuf,
    peer: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UplinkConfig {
    url: String,
    key_file: PathBuf,
    token_file: PathBuf,
    #[serde(default)]
    host_keys: BTreeMap<String, String>,
}

impl UplinkConfig {
    pub(crate) fn url(&self) -> &str {
        &self.url
    }

    pub(crate) fn key_file(&self) -> &Path {
        &self.key_file
    }

    pub(crate) fn token_file(&self) -> &Path {
        &self.token_file
    }

    pub(crate) fn host_key_values(&self) -> impl Iterator<Item = &str> {
        self.host_keys.values().map(String::as_str)
    }

    pub(crate) fn validate(&self) -> io::Result<()> {
        Relay::parse(&self.url)?;
        if !private_path(&self.key_file) || !private_path(&self.token_file) {
            return Err(failed());
        }
        for (home, key) in &self.host_keys {
            validate_host_id(home).map_err(|_| failed())?;
            public_key(key)?;
        }
        Ok(())
    }

    fn is_consented(&self, hosts: &[String]) -> bool {
        Relay::parse(&self.url).is_ok_and(|relay| {
            hosts.contains(&relay.home) && self.host_keys.contains_key(&relay.home)
        })
    }

    fn endpoint(self, hosts: &[String]) -> io::Result<EdgeEndpoint> {
        let relay = Relay::parse(&self.url)?;
        let peer = self
            .host_keys
            .get(&relay.home)
            .filter(|_| hosts.contains(&relay.home))
            .ok_or_else(failed)?
            .clone();
        Ok(EdgeEndpoint {
            relay,
            key_file: self.key_file,
            token_file: self.token_file,
            peer,
        })
    }
}

pub(crate) fn private_path(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= 4096
        && path.file_name().is_some()
        && !path.components().any(|c| c == Component::ParentDir)
}

#[derive(Clone, Copy)]
enum Role {
    /// The host end, which only the hosted Durable Object runs; here it is
    /// the peer the runner end is tested against.
    #[cfg(test)]
    Host,
    Runner,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            #[cfg(test)]
            Self::Host => "host",
            Self::Runner => "runner",
        }
    }
}

fn failed() -> io::Error {
    io::Error::other("runner edge channel refused or closed")
}

/// `runner edge-key`: generates (replacing only when asked) or reads the
/// key pair at `path` and prints only its public key.
pub fn key_command(path: &Path, generate: Option<bool>, stdout: &mut dyn io::Write) -> Result<()> {
    let public = match generate {
        Some(replace) => keys::generate(path, replace),
        None => keys::public(path),
    }
    .map_err(|error| Failure::new(format!("runner edge key: {error}")))?;
    writeln!(stdout, "{public}").map_err(|_| Failure::new("stdout failed"))
}

/// The runner end of the edge carrier over `wire`, so the hosted object's
/// host end is tested against this exact handshake.
#[cfg(feature = "test-support")]
pub async fn runner_carrier<S: AsyncRead + AsyncWrite + Unpin>(
    wire: S,
    relay_url: &str,
    key: Arc<rustls::sign::CertifiedKey>,
    host_key: Vec<u8>,
) -> io::Result<impl AsyncRead + AsyncWrite + Unpin> {
    carrier::authenticate(wire, &Relay::parse(relay_url)?, Role::Runner, key, host_key).await
}

/// Which edge uplink(s) `connect --edge` should run.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum EdgeSelection {
    /// Singular `[edge]`, or all `[edges.<name>]` when `[edges]` is configured.
    Default,
    /// All configured edges (`[edge]` or all `[edges.<name>]`).
    All,
    /// One specific named edge from `[edges.<name>]`.
    Named(String),
}

/// Non-secret status summary of one configured edge uplink.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EdgeStatus {
    /// Edge name for `[edges.<name>]`, or `None` for legacy singular `[edge]`.
    pub name: Option<String>,
    /// Canonical relay URL (validated to contain no credentials, query, or fragment).
    pub relay_url: String,
    /// Relay `host[:port]` authority for concise status summaries.
    pub relay_host: String,
    /// Target host home ID encoded in the relay URL.
    pub home_id: String,
    /// Whether `hosts` and this edge's `host_keys` both consent to `home_id`.
    pub consented: bool,
    /// Whether a running uplink currently holds this edge's lock file.
    pub running: bool,
}

impl EdgeStatus {
    /// Concise status label for CLI and JSON output.
    #[must_use]
    pub const fn state_label(&self) -> &'static str {
        match (self.consented, self.running) {
            (true, true) => "running",
            (true, false) => "stopped",
            (false, true) => "running, consent missing",
            (false, false) => "consent missing",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum EdgeTarget {
    Singular,
    Named(String),
}

impl EdgeTarget {
    fn label(&self) -> String {
        match self {
            Self::Singular => "runner edge".to_owned(),
            Self::Named(name) => format!("runner edge [{name}]"),
        }
    }

    fn lock_name(&self) -> String {
        match self {
            Self::Singular => "edge.lock".to_owned(),
            Self::Named(name) => format!("edge-{name}.lock"),
        }
    }
}

/// Non-secret status of every edge configured in `runner.toml` (`[edge]` or
/// sorted `[edges.<name>]`). Never creates files or reads credentials.
pub fn edge_statuses(home: &RunnerHome) -> Result<Vec<EdgeStatus>> {
    let config = home.config()?;
    if let Some(edge) = &config.edge {
        return Ok(vec![build_edge_status(
            home.root(),
            &EdgeTarget::Singular,
            edge,
            &config.hosts,
        )?]);
    }
    let mut statuses = Vec::with_capacity(config.edges.len());
    for (name, edge) in &config.edges {
        let target = EdgeTarget::Named(name.clone());
        statuses.push(build_edge_status(
            home.root(),
            &target,
            edge,
            &config.hosts,
        )?);
    }
    Ok(statuses)
}

fn build_edge_status(
    root: &Path,
    target: &EdgeTarget,
    edge: &UplinkConfig,
    hosts: &[String],
) -> Result<EdgeStatus> {
    let relay = Relay::parse(&edge.url)
        .map_err(|_| Failure::new("runner.toml: invalid edge configuration"))?;
    let name = match target {
        EdgeTarget::Singular => None,
        EdgeTarget::Named(name) => Some(name.clone()),
    };
    Ok(EdgeStatus {
        name,
        relay_host: relay.host_authority(),
        relay_url: relay.url.to_string(),
        home_id: relay.home,
        consented: edge.is_consented(hosts),
        running: is_uplink_locked(root, target),
    })
}

/// The relay URL `runner.toml`'s `[edge]` (or sole `[edges.<name>]`) names,
/// when it is configured and consented; never a key or token.
pub fn uplink_url(home: &RunnerHome) -> Option<String> {
    let statuses = edge_statuses(home).ok()?;
    match statuses.as_slice() {
        [only] if only.consented => Some(only.relay_url.clone()),
        _ => None,
    }
}

#[cfg(test)]
fn endpoint(home: &RunnerHome) -> io::Result<EdgeEndpoint> {
    endpoint_for(home, &EdgeTarget::Singular)
}

fn endpoint_for(home: &RunnerHome, target: &EdgeTarget) -> io::Result<EdgeEndpoint> {
    let mut config = home.config().map_err(|_| failed())?;
    let uplink = match target {
        EdgeTarget::Singular => config.edge.ok_or_else(failed)?,
        EdgeTarget::Named(name) => config.edges.remove(name).ok_or_else(failed)?,
    };
    uplink.endpoint(&config.hosts)
}

// Hello is daemon-first, so start policy is carried inside TLS
// before the first native frame, not in the relay.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Intent {
    Bind = 1,
    Qualify = 2,
    /// Not a runner connection: the uplink itself sends its readings for as
    /// long as the channel stays open.
    Readings = 3,
}

impl Intent {
    async fn read(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        match tokio::time::timeout(HANDSHAKE_WAIT, stream.read_u8())
            .await
            .map_err(|_| failed())??
        {
            1 => Ok(Self::Bind),
            2 => Ok(Self::Qualify),
            3 => Ok(Self::Readings),
            _ => Err(failed()),
        }
    }

    async fn connect(
        self,
        socket: &Path,
        start: impl FnOnce() -> io::Result<()> + Send + 'static,
    ) -> io::Result<tokio::net::UnixStream> {
        crate::daemon::connect_or_start(
            socket,
            move || match self {
                Self::Bind => start(),
                Self::Qualify | Self::Readings => {
                    Err(io::Error::other("the runner must already be serving"))
                }
            },
            START_WAIT,
        )
        .await
    }
}

#[cfg(test)]
fn lock_uplink(root: &Path) -> Result<std::fs::File> {
    lock_uplink_target(root, &EdgeTarget::Singular)
}

fn lock_uplink_target(root: &Path, target: &EdgeTarget) -> Result<std::fs::File> {
    let lock_name = target.lock_name();
    let lock = crate::home::private_directory(root, root)
        .and_then(|dir| crate::home::open_private_append(&dir, Path::new(&lock_name)))
        .map_err(|error| Failure::new(format!("cannot open {lock_name}: {error}")))?;
    for attempt in 0..2 {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(std::fs::TryLockError::WouldBlock) if attempt == 0 => {
                // Tolerate a concurrent read-only status probe holding a brief shared lock.
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(match target {
                    EdgeTarget::Singular => {
                        Failure::new("an edge uplink is already running for this runner home")
                    }
                    EdgeTarget::Named(name) => Failure::new(format!(
                        "edge uplink {name:?} is already running for this runner home"
                    )),
                });
            }
            Err(std::fs::TryLockError::Error(error)) => {
                return Err(Failure::new(format!("cannot lock {lock_name}: {error}")));
            }
        }
    }
    Err(Failure::new(format!("cannot lock {lock_name}")))
}

/// Non-destructively probes whether an uplink currently holds `target`'s lock.
fn is_uplink_locked(root: &Path, target: &EdgeTarget) -> bool {
    use rustix::fs::{self, Mode, OFlags};
    let Ok(dir) = plakous_model::private_fs::open_directory(root) else {
        return false;
    };
    let lock_name = target.lock_name();
    let Ok(fd) = fs::openat(
        &dir,
        lock_name.as_str(),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) else {
        return false;
    };
    let file = std::fs::File::from(fd);
    matches!(
        file.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

fn resolve_targets(config: &RunnerToml, selection: &EdgeSelection) -> Result<Vec<EdgeTarget>> {
    match selection {
        EdgeSelection::Named(name) => {
            validate_edge_name(name)?;
            if config.edge.is_some() {
                return Err(Failure::new(format!(
                    "runner edge {name:?} is not configured (runner.toml uses singular [edge])"
                )));
            }
            if !config.edges.contains_key(name) {
                return Err(Failure::new(format!(
                    "runner edge {name:?} is not configured in runner.toml"
                )));
            }
            Ok(vec![EdgeTarget::Named(name.clone())])
        }
        EdgeSelection::Default | EdgeSelection::All => {
            if config.edge.is_some() {
                Ok(vec![EdgeTarget::Singular])
            } else if !config.edges.is_empty() {
                Ok(config
                    .edges
                    .keys()
                    .cloned()
                    .map(EdgeTarget::Named)
                    .collect())
            } else {
                Err(Failure::new(
                    "runner edge configuration or consent is unavailable",
                ))
            }
        }
    }
}

fn preflight_edge(
    home: &RunnerHome,
    target: &EdgeTarget,
    machine: &str,
    local_host: &str,
) -> Result<()> {
    let endpoint_config = endpoint_for(home, target)
        .map_err(|_| Failure::new("runner edge configuration or consent is unavailable"))?;
    if !endpoint_config.relay.matches_machine(machine) {
        return Err(Failure::new(
            "runner edge URL does not identify this machine",
        ));
    }
    if endpoint_config.relay.home == local_host {
        return Err(Failure::new(
            "runner edge consent must name a different home",
        ));
    }
    keys::load(&endpoint_config.key_file)
        .map_err(|error| Failure::new(format!("runner edge key: {error}")))?;
    let token = keys::read(&endpoint_config.token_file)
        .map_err(|error| Failure::new(format!("runner edge token file: {error}")))?;
    relay::auth_headers(&token)
        .map_err(|_| Failure::new("runner edge token file: invalid token format"))?;
    Ok(())
}

pub(crate) fn shutdown_signal() -> Result<tokio::sync::watch::Receiver<bool>> {
    use tokio::signal::unix::{SignalKind, signal};
    let handler = |kind| {
        signal(kind).map_err(|error| Failure::new(format!("the runner signal handler: {error}")))
    };
    let mut terminate = handler(SignalKind::terminate())?;
    let mut interrupt = handler(SignalKind::interrupt())?;
    let (tx, rx) = tokio::sync::watch::channel(false);
    tokio::spawn(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
        let _ = tx.send(true);
    });
    Ok(rx)
}

async fn wait_shutdown(shutdown: &mut tokio::sync::watch::Receiver<bool>) {
    if *shutdown.borrow() {
        return;
    }
    let _ = shutdown.wait_for(|stop| *stop).await;
}

/// `runner connect --edge`: the outbound uplink to the edge relay (singular
/// `[edge]` or all `[edges.<name>]`), reconnecting with backoff until stopped.
pub async fn uplink(runner: &Machine) -> Result<()> {
    uplink_selected(runner, EdgeSelection::Default).await
}

/// `runner connect --edge [--name <edge> | --all]`: runs the selected edge
/// uplink(s) with per-edge lock, credential, pin and reconnect isolation,
/// stopping cleanly on SIGINT or SIGTERM.
pub async fn uplink_selected(runner: &Machine, selection: EdgeSelection) -> Result<()> {
    let shutdown = shutdown_signal()?;
    let machine =
        crate::machine_id().map_err(|_| Failure::new("runner machine identity is unavailable"))?;
    uplink_supervised(runner, selection, &machine, shutdown).await
}

pub(crate) async fn uplink_supervised(
    runner: &Machine,
    selection: EdgeSelection,
    machine: &str,
    shutdown: tokio::sync::watch::Receiver<bool>,
) -> Result<()> {
    let home = runner.runner_home();
    let socket = checked_socket(&home)?;
    let config = home.config()?;
    let targets = resolve_targets(&config, &selection)?;
    // Acquire every target lock in deterministic sorted order before starting
    // any task so `--all` and `--name <x>` cannot race the same edge.
    let mut locked = Vec::with_capacity(targets.len());
    for target in targets {
        let lock = lock_uplink_target(home.root(), &target)?;
        locked.push((target, lock));
    }
    let local_host = crate::home::host_id(&runner.home)?;
    if locked.len() == 1 {
        preflight_edge(&home, &locked[0].0, machine, &local_host)?;
    } else {
        let mut ready = 0usize;
        let mut first_error = None;
        for (target, _) in &locked {
            match preflight_edge(&home, target, machine, &local_host) {
                Ok(()) => ready += 1,
                Err(error) => {
                    eprintln!("{}: {error}; will retry", target.label());
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }
        if ready == 0
            && let Some(error) = first_error
        {
            return Err(error);
        }
    }
    let cap = channel_cap(crate::environment::runner_edge_channels().as_deref());
    fit_open_files(cap.saturating_mul(locked.len()));
    // Readings outlive a link and are shared across all configured edges;
    // each host receives only its own attributed process details.
    let monitor = Arc::new(readings::Monitor::new());
    let mut tasks = tokio::task::JoinSet::new();
    for (target, lock) in locked {
        let runner = runner.clone();
        let home = home.clone();
        let socket = socket.clone();
        let machine = machine.to_owned();
        let monitor = Arc::clone(&monitor);
        let shutdown = shutdown.clone();
        eprintln!("{}: connecting to relay", target.label());
        tasks.spawn(async move {
            let _lock = lock;
            keep_linked(
                &runner, &home, &target, &socket, &machine, &monitor, shutdown,
            )
            .await;
        });
    }
    if let Some(telemetry) = config.telemetry {
        let home_for_telemetry = home.clone();
        let runner_id = machine.to_owned();
        let monitor = Arc::clone(&monitor);
        let shutdown = shutdown.clone();
        tasks.spawn(async move {
            if let Err(error) = crate::telemetry::serve_configured(
                &home_for_telemetry,
                &telemetry,
                runner_id,
                monitor,
                shutdown,
            )
            .await
            {
                eprintln!("runner telemetry: {error}");
            }
        });
    }
    supervise_tasks(tasks, shutdown, monitor.run(runner)).await
}

async fn supervise_tasks(
    mut tasks: tokio::task::JoinSet<()>,
    shutdown: tokio::sync::watch::Receiver<bool>,
    monitor: impl Future<Output = ()>,
) -> Result<()> {
    let (cancel_monitor, mut monitor_cancelled) = tokio::sync::oneshot::channel::<()>();
    let mut monitor_shutdown = shutdown.clone();
    let monitor_task = async {
        tokio::select! {
            () = monitor => {}
            () = wait_shutdown(&mut monitor_shutdown) => {}
            _ = &mut monitor_cancelled => {}
        }
    };
    let links_task = async {
        let mut unexpected = false;
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result {
                eprintln!("runner edge: edge task exited unexpectedly: {error}");
                unexpected = true;
            }
        }
        let _ = cancel_monitor.send(());
        unexpected || !*shutdown.borrow()
    };
    let (aborted_without_shutdown, ()) = tokio::join!(links_task, monitor_task);
    if aborted_without_shutdown {
        return Err(Failure::new(
            "all edge uplink tasks terminated unexpectedly",
        ));
    }
    Ok(())
}

async fn keep_linked(
    runner: &Machine,
    home: &RunnerHome,
    target: &EdgeTarget,
    socket: &Path,
    machine: &str,
    monitor: &readings::Monitor,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let label = target.label();
    let mut backoff = Duration::from_millis(250);
    let mut last = None;
    loop {
        if *shutdown.borrow() {
            return;
        }
        let started = tokio::time::Instant::now();
        let reason = if let Ok(ep) = endpoint_for(home, target)
            && ep.relay.matches_machine(machine)
            && crate::home::existing_host_id(&runner.home).is_ok_and(|local| ep.relay.home != local)
        {
            tokio::select! {
                () = wait_shutdown(&mut shutdown) => return,
                result = runner_link(runner, home, target, socket, ep, monitor) => match result {
                    Ok(()) => "link closed".to_owned(),
                    Err(error) => relay::diagnostic(&error),
                },
            }
        } else {
            "local configuration or consent unavailable".to_owned()
        };
        if last.as_ref() != Some(&reason) || started.elapsed() >= Duration::from_secs(10) {
            eprintln!("{label}: {reason}; reconnecting");
            last = Some(reason);
        }
        if started.elapsed() >= Duration::from_secs(10) {
            backoff = Duration::from_millis(250);
        }
        let jitter = Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
        tokio::select! {
            () = wait_shutdown(&mut shutdown) => return,
            () = tokio::time::sleep(backoff + jitter) => {}
        }
        backoff = (backoff * 2).min(Duration::from_secs(5));
    }
}

/// Hosted channels one uplink serves at once by default. The primary leg
/// declares the cap, and the relay refuses hosted legs past it at once. A
/// held channel costs the uplink about 45 KiB beside its relay socket and
/// two file descriptors, so the most this flag allows is also the default.
const DEFAULT_CHANNELS: usize = 128;
/// The most channels `PLAK_RUNNER_EDGE_CHANNELS` may allow.
const MAX_CHANNELS: usize = 128;

/// The uplink's channel cap: `PLAK_RUNNER_EDGE_CHANNELS` when it is a whole
/// number in `1..=128`, else the default.
fn channel_cap(value: Option<&std::ffi::OsStr>) -> usize {
    value
        .and_then(std::ffi::OsStr::to_str)
        .and_then(|value| value.parse().ok())
        .filter(|cap| (1..=MAX_CHANNELS).contains(cap))
        .unwrap_or(DEFAULT_CHANNELS)
}

/// Raises the soft open-file limit, up to the hard one, so `cap` channels
/// fit: each holds a relay socket and a daemon connection here, and a daemon
/// this process starts inherits the limit. macOS starts agents at 256.
fn fit_open_files(cap: usize) {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let wanted = u64::try_from(cap.saturating_mul(4).saturating_add(256)).unwrap_or(u64::MAX);
    let limit = getrlimit(Resource::Nofile);
    if limit.current.is_some_and(|current| current < wanted) {
        let current = Some(limit.maximum.map_or(wanted, |maximum| maximum.min(wanted)));
        if setrlimit(Resource::Nofile, Rlimit { current, ..limit }).is_err() {
            eprintln!("runner edge: could not raise the open-file limit for {cap} channels");
        }
    }
}

async fn runner_link(
    runner: &Machine,
    home: &RunnerHome,
    target: &EdgeTarget,
    socket: &Path,
    ep: EdgeEndpoint,
    monitor: &readings::Monitor,
) -> io::Result<()> {
    use futures_util::StreamExt as _;
    let label = target.label();
    let key = keys::load(&ep.key_file)?;
    let public = keys::encoded_public(&key)?;
    let peer = public_key(&ep.peer)?;
    let allowed = consent_guard(home, target, &ep, public);
    let token = keys::read(&ep.token_file)?;
    relay::auth_headers(&token)?;
    let fingerprint = Sha256::digest(&*token);
    let guard = allowed.clone();
    let path = ep.token_file.clone();
    let revoked = relay::revoked(tokio::time::interval(Duration::from_secs(1)), move || {
        guard() && keys::read(&path).is_ok_and(|t| Sha256::digest(&*t) == fingerprint)
    });
    let runner_copy = runner.clone();
    let home_copy = home.clone();
    let start = move || {
        let config = home_copy.config().map_err(|_| failed())?;
        start_daemon(&runner_copy, &home_copy, &config, true)
    };
    let served = Served { socket, monitor };
    let cap = channel_cap(crate::environment::runner_edge_channels().as_deref());
    fit_open_files(cap);
    let (requests, mut opened) = tokio::sync::mpsc::channel(cap);
    let primary = async {
        let (wire, bridge) = relay::open_leg(
            &ep.relay,
            Role::Runner,
            &token,
            false,
            None,
            Some(requests),
            Some(monitor.load()),
        )
        .await?;
        tokio::select! {
            result = bridge => result,
            result = serve_link(
                wire,
                ep.clone(),
                served,
                &label,
                key.clone(),
                peer.clone(),
                allowed.clone(),
                start.clone(),
            ) => result,
        }
    };
    // Each hosted object's channel is its own leg, carrier and daemon
    // connection, authenticated exactly as the primary leg is.
    let channel = |id: String| {
        let (ep, key, peer, allowed, start) = (
            ep.clone(),
            key.clone(),
            peer.clone(),
            allowed.clone(),
            start.clone(),
        );
        let token = &token;
        let label = &label;
        async move {
            let (wire, bridge) =
                relay::open_leg(&ep.relay, Role::Runner, token, false, Some(&id), None, None)
                    .await?;
            tokio::select! {
                result = bridge => result,
                result = serve_link(wire, ep, served, label, key, peer, allowed, start) => result,
            }
        }
    };
    let channels = async {
        let mut active = futures_util::stream::FuturesUnordered::new();
        loop {
            tokio::select! {
                id = opened.recv(), if active.len() < cap => match id {
                    Some(id) => active.push(channel(id)),
                    None => std::future::pending::<()>().await,
                },
                Some(result) = active.next() => {
                    if let Err(error) = result {
                        eprintln!("{label}: hosted channel: {}", relay::diagnostic(&error));
                    }
                }
            }
        }
    };
    tokio::select! {
        () = revoked => Err(failed()),
        result = primary => result,
        () = channels => Ok(()),
    }
}

/// What this machine answers a host's leg with.
#[derive(Clone, Copy)]
struct Served<'a> {
    /// The daemon's socket.
    socket: &'a Path,
    monitor: &'a readings::Monitor,
}

#[allow(
    clippy::too_many_arguments,
    reason = "internal link helper keeps per-edge policy and transport explicit"
)]
async fn serve_link(
    wire: DuplexStream,
    ep: EdgeEndpoint,
    served: Served<'_>,
    label: &str,
    key: Arc<rustls::sign::CertifiedKey>,
    peer: Vec<u8>,
    allowed: impl Fn() -> bool,
    start: impl FnOnce() -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let mut stream = tokio::time::timeout(
        HANDSHAKE_WAIT,
        carrier::authenticate(wire, &ep.relay, Role::Runner, key, peer),
    )
    .await
    .map_err(|_| failed())??;
    let intent = Intent::read(&mut stream).await?;
    if !allowed() {
        return Err(failed());
    }
    if intent == Intent::Readings {
        return served.monitor.serve(stream, &ep.relay.home).await;
    }
    eprintln!("{label}: host authenticated");
    let mut daemon = intent.connect(served.socket, start).await?;
    forward(&mut stream, &mut daemon, &ep.relay.home, intent, allowed).await
}

fn consent_guard(
    home: &RunnerHome,
    target: &EdgeTarget,
    ep: &EdgeEndpoint,
    public: String,
) -> impl Fn() -> bool + Clone + Send + 'static {
    let home = home.clone();
    let target = target.clone();
    let ep = ep.clone();
    move || {
        endpoint_for(&home, &target).is_ok_and(|current| current == ep)
            && keys::public(&ep.key_file).is_ok_and(|current| current == public)
    }
}

async fn forward(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    daemon: &mut (impl AsyncRead + AsyncWrite + Unpin),
    home: &str,
    intent: Intent,
    allowed: impl Fn() -> bool,
) -> io::Result<()> {
    tokio::time::timeout(HANDSHAKE_WAIT, async {
        let hello = read_first(daemon).await?;
        stream.write_all(&hello).await?;
        stream.flush().await?;
        let first = read_first(stream).await?;
        let frame: HostFrame = frame::decode(&first[4..]).map_err(|_| failed())?;
        let claimed = match (intent, &frame) {
            (Intent::Bind, HostFrame::Bind(bind)) => &bind.host_id,
            (Intent::Qualify, HostFrame::Qualify { host_id, .. }) => host_id,
            _ => return Err(failed()),
        };
        if claimed != home || !allowed() {
            return Err(failed());
        }
        daemon.write_all(&first).await?;
        Ok::<_, io::Error>(())
    })
    .await
    .map_err(|_| failed())??;
    tokio::io::copy_bidirectional(stream, daemon).await?;
    Ok(())
}

pub(crate) async fn read_first(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).await?;
    let len = usize::try_from(u32::from_be_bytes(prefix)).map_err(|_| failed())?;
    if len == 0 || len > frame::MAX_FRAME_BYTES {
        return Err(failed());
    }
    let mut raw = vec![0; len + 4];
    raw[..4].copy_from_slice(&prefix);
    stream.read_exact(&mut raw[4..]).await?;
    Ok(raw)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "local runner carrier fixtures")]
mod tests;
