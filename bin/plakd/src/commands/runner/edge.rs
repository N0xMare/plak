mod carrier;
mod keys;
mod relay;

use std::collections::BTreeMap;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use plakous::runner::protocol::{HostFrame, RunnerFrame, frame};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use url::Url;

use super::home::{RunnerHome, validate_host_id};
use crate::home::paths::PlakPaths;
use crate::hosted::error::{CliFailure, CliResult};

pub(crate) use keys::public_key;

const HANDSHAKE_WAIT: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, Eq, PartialEq)]
/// Canonical relay URL and transcript scope, with no inline credentials.
pub struct Relay {
    url: Url,
    machine: String,
    home: String,
}

impl Relay {
    pub(crate) fn parse(value: &str) -> io::Result<Self> {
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
        self.machine == crate::shipping_artifact::hex_digest(&Sha256::digest(machine.as_bytes()))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
/// Home-configured dial and credential references for an edge runner.
pub struct EdgeEndpoint {
    pub(crate) relay: Relay,
    pub(crate) key_file: PathBuf,
    pub(crate) token_file: PathBuf,
    pub(crate) peer: String,
}

#[derive(Clone, Eq, PartialEq, serde::Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedPin {
    relay: String,
    runner_key: String,
    host_key: String,
}

impl EdgeEndpoint {
    pub(super) fn pin(&self) -> io::Result<SavedPin> {
        Ok(SavedPin {
            relay: self.relay.url.to_string(),
            runner_key: self.peer.clone(),
            host_key: keys::public(&self.key_file)?,
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UplinkConfig {
    url: String,
    key_file: PathBuf,
    token_file: PathBuf,
    #[serde(default)]
    host_keys: BTreeMap<String, String>,
}

impl UplinkConfig {
    pub(super) fn validate(&self) -> io::Result<()> {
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

pub(crate) fn private_path(path: &Path) -> bool {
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

pub(super) fn key_command(
    path: &Path,
    generate: Option<bool>,
    stdout: &mut dyn io::Write,
) -> CliResult<()> {
    let public = match generate {
        Some(replace) => keys::generate(path, replace),
        None => keys::public(path),
    }
    .map_err(|error| CliFailure::new(format!("runner edge key: {error}")))?;
    writeln!(stdout, "{public}").map_err(|_| CliFailure::new("stdout failed"))
}

pub(super) async fn host_link(
    endpoint: &EdgeEndpoint,
    home_id: &str,
    paired: Option<&super::PairedRunner>,
    host_key: &SavedPin,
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
    let first = tokio::time::timeout(HANDSHAKE_WAIT, read_first(&mut stream))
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
        || paired.is_some_and(|pin| {
            pin.runner_id != hello.runner_id || Some(&pin.machine_id) != hello.machine_id.as_ref()
        })
    {
        return Err(failed());
    }
    let (read, write) = tokio::io::split(stream);
    Ok(tokio::io::join(io::Cursor::new(first).chain(read), write))
}

fn endpoint(home: &RunnerHome) -> io::Result<EdgeEndpoint> {
    let config = home.config().map_err(|_| failed())?;
    config.edge.ok_or_else(failed)?.endpoint(&config.hosts)
}

pub(super) async fn uplink(paths: &PlakPaths) -> CliResult<()> {
    let home = RunnerHome::of(paths);
    let socket = super::checked_socket(&home)?;
    let endpoint_config = endpoint(&home)
        .map_err(|_| CliFailure::new("runner edge configuration or consent is unavailable"))?;
    let machine = plakous::runner::machine_id()
        .map_err(|_| CliFailure::new("runner machine identity is unavailable"))?;
    if !endpoint_config.relay.matches_machine(&machine) {
        return Err(CliFailure::new(
            "runner edge URL does not identify this machine",
        ));
    }
    if endpoint_config.relay.home == super::host_id(paths)? {
        return Err(CliFailure::new(
            "runner edge consent must name a different home",
        ));
    }
    keys::load(&endpoint_config.key_file)
        .map_err(|error| CliFailure::new(format!("runner edge key: {error}")))?;
    keys::read(&endpoint_config.token_file)
        .map_err(|error| CliFailure::new(format!("runner edge token file: {error}")))?;
    let start = || {
        let config = home.config().map_err(|_| failed())?;
        super::start_daemon(paths, &home, &config)
    };
    let start_daemon =
        || plakous::runner::daemon::connect_or_start(&socket, start, super::START_WAIT);
    drop(
        start_daemon()
            .await
            .map_err(|error| CliFailure::new(format!("the runner link failed: {error}")))?,
    );
    let maintain_daemon = async {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !socket.exists() && endpoint(&home).is_ok() {
                let _ = start_daemon().await;
            }
        }
    };
    let retry = async {
        let mut backoff = Duration::from_millis(250);
        loop {
            let started = tokio::time::Instant::now();
            if let Ok(ep) = endpoint(&home)
                && ep.relay.matches_machine(&machine)
                && super::existing_host_id(paths).is_ok_and(|local| ep.relay.home != local)
            {
                let _ = runner_link(&home, &socket, ep).await;
            }
            if started.elapsed() >= Duration::from_secs(10) {
                backoff = Duration::from_millis(250);
            }
            let jitter = Duration::from_millis(u64::from(uuid::Uuid::new_v4().as_bytes()[0]));
            tokio::time::sleep(backoff + jitter).await;
            backoff = (backoff * 2).min(Duration::from_secs(5));
        }
    };
    tokio::select! {
        () = maintain_daemon => {}
        () = retry => {}
    }
    Ok(())
}

async fn runner_link(home: &RunnerHome, socket: &Path, ep: EdgeEndpoint) -> io::Result<()> {
    let key = keys::load(&ep.key_file)?;
    let public = keys::encoded_public(&key)?;
    let peer = public_key(&ep.peer)?;
    let allowed = {
        let home = home.clone();
        let ep = ep.clone();
        move || {
            endpoint(&home).is_ok_and(|current| current == ep)
                && keys::public(&ep.key_file).is_ok_and(|current| current == public)
        }
    };
    let wire = relay::open(&ep.relay, Role::Runner, &ep.token_file, allowed.clone()).await?;
    let mut stream = tokio::time::timeout(
        HANDSHAKE_WAIT,
        carrier::authenticate(wire, &ep.relay, Role::Runner, key, peer),
    )
    .await
    .map_err(|_| failed())??;
    if !allowed() {
        return Err(failed());
    }
    let mut daemon = tokio::net::UnixStream::connect(socket).await?;
    if daemon.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Err(failed());
    }
    forward(&mut stream, &mut daemon, &ep.relay.home, allowed).await
}

async fn forward(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    daemon: &mut (impl AsyncRead + AsyncWrite + Unpin),
    home: &str,
    allowed: impl Fn() -> bool,
) -> io::Result<()> {
    tokio::time::timeout(HANDSHAKE_WAIT, async {
        let hello = read_first(daemon).await?;
        stream.write_all(&hello).await?;
        stream.flush().await?;
        let first = read_first(stream).await?;
        let frame: HostFrame = frame::decode(&first[4..]).map_err(|_| failed())?;
        let claimed = match &frame {
            HostFrame::Bind(bind) => &bind.host_id,
            HostFrame::Qualify { host_id, .. } => host_id,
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
