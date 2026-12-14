mod carrier;
mod keys;
mod load;
mod policy;
mod relay;

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use plakous::runner::protocol::{HostFrame, RunnerFrame, frame};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream};
use url::Url;

use crate::home::{RunnerHome, validate_host_id};
use crate::machine::{Machine, START_WAIT, checked_socket, start_daemon};
use crate::{Failure, Result};

pub use keys::public_key;
pub use relay::diagnostic as relay_diagnostic;

const HANDSHAKE_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Eq, PartialEq)]
/// Canonical relay URL and transcript scope, with no inline credentials.
pub struct Relay {
    url: Url,
    machine: String,
    home: String,
}

impl Relay {
    pub fn parse(value: &str) -> io::Result<Self> {
        if value.len() > 512 || !value.starts_with("wss://") {
            return Err(failed());
        }
        let url = Url::parse(value).map_err(|_| failed())?;
        if url.as_str() != value
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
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

    fn matches_machine(&self, machine: &str) -> bool {
        self.machine == hex_digest(&Sha256::digest(machine.as_bytes()))
    }

    /// The relay URL, exactly as configured.
    pub fn url(&self) -> &Url {
        &self.url
    }
}

/// Lowercase hexadecimal of `bytes`.
pub fn hex_digest(bytes: &[u8]) -> String {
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
pub struct EdgeEndpoint {
    pub relay: Relay,
    pub key_file: PathBuf,
    pub token_file: PathBuf,
    pub peer: String,
}

/// The edge keys a host pinned when it paired with a runner.
#[derive(Clone, Eq, PartialEq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedPin {
    relay: String,
    runner_key: String,
    host_key: String,
}

impl EdgeEndpoint {
    pub fn pin(&self) -> io::Result<SavedPin> {
        Ok(SavedPin {
            relay: self.relay.url.to_string(),
            runner_key: self.peer.clone(),
            host_key: keys::public(&self.key_file)?,
        })
    }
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

pub fn private_path(path: &Path) -> bool {
    path.is_absolute()
        && path.as_os_str().len() <= 4096
        && path.file_name().is_some()
        && !path.components().any(|c| c == Component::ParentDir)
}

#[derive(Clone, Copy)]
enum Role {
    Host,
    Runner,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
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
    key: std::sync::Arc<rustls::sign::CertifiedKey>,
    host_key: Vec<u8>,
) -> io::Result<impl AsyncRead + AsyncWrite + Unpin> {
    carrier::authenticate(wire, &Relay::parse(relay_url)?, Role::Runner, key, host_key).await
}

/// What a host's edge link is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HostMode {
    Bind,
    Inspect,
    Qualify,
}

/// A host's authenticated edge link to a runner. `paired` is the runner id
/// and machine id the host pinned when it paired, when it has.
pub async fn host_link(
    endpoint: &EdgeEndpoint,
    home_id: &str,
    paired: Option<(&str, &str)>,
    host_key: &SavedPin,
    mode: HostMode,
    admitted: impl Fn() -> bool + Clone + Send + 'static,
) -> io::Result<impl AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    if home_id != endpoint.relay.home {
        return Err(failed());
    }
    let key = keys::load(&endpoint.key_file)?;
    let pinned_ours = public_key(&host_key.host_key)?;
    if key
        .cert
        .first()
        .is_none_or(|ours| ours.as_ref() != pinned_ours)
    {
        return Err(failed());
    }
    let mut stream = tokio::time::timeout(HANDSHAKE_WAIT, async {
        let wire = relay::open(
            &endpoint.relay,
            Role::Host,
            &endpoint.token_file,
            mode != HostMode::Bind,
            admitted.clone(),
        )
        .await?;
        carrier::authenticate(
            wire,
            &endpoint.relay,
            Role::Host,
            key,
            public_key(&endpoint.peer)?,
        )
        .await
    })
    .await
    .map_err(|_| failed())??;
    let intent = match mode {
        HostMode::Bind | HostMode::Inspect => Intent::Bind,
        HostMode::Qualify => Intent::Qualify,
    };
    let first = tokio::time::timeout(START_WAIT + HANDSHAKE_WAIT, async {
        stream.write_u8(intent as u8).await?;
        stream.flush().await?;
        read_first(&mut stream).await
    })
    .await
    .map_err(|_| failed())??;
    let RunnerFrame::Hello(hello) = frame::decode(&first[4..]).map_err(|_| failed())? else {
        return Err(failed());
    };
    if !admitted()
        || !hello
            .machine_id
            .as_deref()
            .is_some_and(|machine| endpoint.relay.matches_machine(machine))
        || paired.is_some_and(|(runner_id, machine_id)| {
            runner_id != hello.runner_id || Some(machine_id) != hello.machine_id.as_deref()
        })
    {
        return Err(failed());
    }
    let (read, write) = tokio::io::split(stream);
    Ok(tokio::io::join(io::Cursor::new(first).chain(read), write))
}

/// The relay URL `runner.toml`'s `[edge]` names, when it is configured and
/// consented; never a key or token.
pub fn uplink_url(home: &RunnerHome) -> Option<String> {
    endpoint(home)
        .ok()
        .map(|endpoint| endpoint.relay.url.to_string())
}

fn endpoint(home: &RunnerHome) -> io::Result<EdgeEndpoint> {
    let config = home.config().map_err(|_| failed())?;
    config.edge.ok_or_else(failed)?.endpoint(&config.hosts)
}

// Hello is daemon-first in v10, so start policy is carried inside TLS
// before the first native frame, not in the relay.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Intent {
    Bind = 1,
    Qualify = 2,
}

impl Intent {
    async fn read(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Self> {
        match tokio::time::timeout(HANDSHAKE_WAIT, stream.read_u8())
            .await
            .map_err(|_| failed())??
        {
            1 => Ok(Self::Bind),
            2 => Ok(Self::Qualify),
            _ => Err(failed()),
        }
    }

    async fn connect(
        self,
        socket: &Path,
        start: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<tokio::net::UnixStream> {
        plakous::runner::daemon::connect_or_start(
            socket,
            || match self {
                Self::Bind => start(),
                Self::Qualify => Err(io::Error::other("the runner must already be serving")),
            },
            START_WAIT,
        )
        .await
    }
}

/// `runner connect --edge`: the outbound uplink to the edge relay, for as
/// long as the process runs, reconnecting with backoff.
pub async fn uplink(runner: &Machine) -> Result<()> {
    let home = runner.runner_home();
    let socket = checked_socket(&home)?;
    let endpoint_config = endpoint(&home)
        .map_err(|_| Failure::new("runner edge configuration or consent is unavailable"))?;
    let machine = plakous::runner::machine_id()
        .map_err(|_| Failure::new("runner machine identity is unavailable"))?;
    if !endpoint_config.relay.matches_machine(&machine) {
        return Err(Failure::new(
            "runner edge URL does not identify this machine",
        ));
    }
    if endpoint_config.relay.home == crate::home::host_id(&runner.home)? {
        return Err(Failure::new(
            "runner edge consent must name a different home",
        ));
    }
    keys::load(&endpoint_config.key_file)
        .map_err(|error| Failure::new(format!("runner edge key: {error}")))?;
    keys::read(&endpoint_config.token_file)
        .map_err(|error| Failure::new(format!("runner edge token file: {error}")))?;
    let start = || {
        let config = home.config().map_err(|_| failed())?;
        start_daemon(runner, &home, &config, true)
    };
    let mut backoff = Duration::from_millis(250);
    let mut last = None;
    eprintln!("runner edge: connecting to relay");
    loop {
        let started = tokio::time::Instant::now();
        let reason = if let Ok(ep) = endpoint(&home)
            && ep.relay.matches_machine(&machine)
            && crate::home::existing_host_id(&runner.home).is_ok_and(|local| ep.relay.home != local)
        {
            match runner_link(runner, &home, &socket, ep, start).await {
                Ok(()) => "link closed".to_owned(),
                Err(error) => relay::diagnostic(&error),
            }
        } else {
            "local configuration or consent unavailable".to_owned()
        };
        if last.as_ref() != Some(&reason) || started.elapsed() >= Duration::from_secs(10) {
            eprintln!("runner edge: {reason}; reconnecting");
            last = Some(reason);
        }
        if started.elapsed() >= Duration::from_secs(10) {
            backoff = Duration::from_millis(250);
        }
        let jitter = Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
        tokio::time::sleep(backoff + jitter).await;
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
    socket: &Path,
    ep: EdgeEndpoint,
    start: impl Fn() -> io::Result<()>,
) -> io::Result<()> {
    use futures_util::StreamExt as _;
    let key = keys::load(&ep.key_file)?;
    let public = keys::encoded_public(&key)?;
    let peer = public_key(&ep.peer)?;
    let allowed = consent_guard(home, &ep, public);
    let cap = channel_cap(crate::environment::runner_edge_channels().as_deref());
    fit_open_files(cap);
    let (requests, mut opened) = tokio::sync::mpsc::channel(cap);
    // The machine's load, sampled once a minute for the primary leg.
    let (latest, load) = tokio::sync::watch::channel(None);
    let sampler = async {
        loop {
            latest.send_replace(Some(load::sample(runner).await));
            tokio::time::sleep(load::PERIOD).await;
        }
    };
    let primary = async {
        let wire = relay::open_leg(
            &ep.relay,
            Role::Runner,
            &ep.token_file,
            false,
            None,
            Some(requests),
            Some(load),
            allowed.clone(),
        )
        .await?;
        serve_link(
            wire,
            ep.clone(),
            socket,
            key.clone(),
            peer.clone(),
            allowed.clone(),
            &start,
        )
        .await
    };
    // Each hosted object's channel is its own leg, carrier and daemon
    // connection, authenticated exactly as the primary leg is.
    let channel = |id: String| {
        let (ep, key, peer, allowed, start) = (
            ep.clone(),
            key.clone(),
            peer.clone(),
            allowed.clone(),
            &start,
        );
        async move {
            let wire = relay::open_leg(
                &ep.relay,
                Role::Runner,
                &ep.token_file,
                false,
                Some(&id),
                None,
                None,
                allowed.clone(),
            )
            .await?;
            serve_link(wire, ep, socket, key, peer, allowed, start).await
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
                        eprintln!("runner edge: hosted channel: {}", relay::diagnostic(&error));
                    }
                }
            }
        }
    };
    tokio::select! {
        result = primary => result,
        () = channels => Ok(()),
        () = sampler => Ok(()),
    }
}

async fn serve_link(
    wire: DuplexStream,
    ep: EdgeEndpoint,
    socket: &Path,
    key: std::sync::Arc<rustls::sign::CertifiedKey>,
    peer: Vec<u8>,
    allowed: impl Fn() -> bool,
    start: impl FnOnce() -> io::Result<()>,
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
    eprintln!("runner edge: host authenticated");
    let mut daemon = intent.connect(socket, start).await?;
    forward(&mut stream, &mut daemon, &ep.relay.home, intent, allowed).await
}

fn consent_guard(
    home: &RunnerHome,
    ep: &EdgeEndpoint,
    public: String,
) -> impl Fn() -> bool + Clone + Send + 'static {
    let home = home.clone();
    let ep = ep.clone();
    move || {
        endpoint(&home).is_ok_and(|current| current == ep)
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

async fn read_first(stream: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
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
