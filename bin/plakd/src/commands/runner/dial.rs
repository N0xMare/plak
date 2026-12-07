//! Outbound runner links: strict SSH or a mutually pinned edge carrier.

pub(crate) mod children;

use std::process::{Command, ExitStatus};

use crate::hosted::error::{CliFailure, CliResult};
use plakous::runner::protocol::{Hello, VersionTriple};
use plakous::runner::{CallJournal, FileCallJournal, RunnerClient};

use crate::home::paths::PlakPaths;
use crate::product_config::RunnerConfig;
use plakous::runner::{PlacementFailure, ProbePhase};
use tokio::io::{AsyncRead, AsyncWrite};

trait Link: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Link for T {}

/// The options every runner dial passes to ssh, ahead of the destination,
/// where they win over the user's ssh config: a known host key only, no
/// agent, credential, X11, port or tunnel forwarding, no environment sent,
/// no local command, no multiplexing, no tty, no prompt, and a 15 s
/// liveness window on a 10 s connect.
pub(crate) const STRICT_SSH_OPTIONS: [&str; 37] = [
    "-T",
    "-o",
    "BatchMode=yes",
    "-o",
    "StrictHostKeyChecking=yes",
    "-o",
    "UpdateHostKeys=no",
    "-o",
    "ForwardAgent=no",
    "-o",
    "GSSAPIDelegateCredentials=no",
    "-o",
    "ForwardX11=no",
    "-o",
    "ForwardX11Trusted=no",
    "-o",
    "Tunnel=no",
    "-o",
    "ClearAllForwardings=yes",
    "-o",
    "SendEnv=-*",
    "-o",
    "PermitLocalCommand=no",
    "-o",
    "RemoteCommand=none",
    "-o",
    "RequestTTY=no",
    "-o",
    "ControlMaster=no",
    "-o",
    "ControlPath=none",
    "-o",
    "ServerAliveInterval=5",
    "-o",
    "ServerAliveCountMax=3",
    "-o",
    "ConnectTimeout=10",
];

/// This build's version triple: the protocol, the source revision it was
/// built from (`unknown` when the build did not say) and its flavor.
pub(crate) fn version() -> VersionTriple {
    let mut version = VersionTriple::current(
        crate::test_hooks::upgrade_runner_revision()
            .unwrap_or_else(|| crate::build_identity::SOURCE_REVISION.to_owned()),
        crate::build_identity::FLAVOR,
    );
    if let Some(protocol) = crate::test_hooks::upgrade_runner_protocol() {
        version.protocol = protocol;
    }
    version
}

/// The ssh invocation that runs `remote` on `destination`.
fn ssh_command(destination: &str, remote: &[&str]) -> Command {
    let mut command = Command::new("ssh");
    command
        .args(STRICT_SSH_OPTIONS)
        .arg("--")
        .arg(destination)
        .args(remote);
    command
}

pub(super) async fn ssh_status(
    destination: &str,
    remote: &[&str],
    quiet: bool,
) -> std::io::Result<ExitStatus> {
    use std::process::Stdio;
    let mut command = ssh_command(destination, remote);
    command.stdin(Stdio::null());
    if quiet {
        command.stdout(Stdio::null()).stderr(Stdio::null());
    }
    children::status(&mut command).await
}

/// A dialed runner: the client, what the runner said in its hello, and the
/// ssh process carrying the link.
pub(crate) struct Dialed {
    pub(crate) client: RunnerClient,
    pub(crate) hello: Hello,
    _ssh: Option<children::SshChild>,
}

#[cfg(test)]
impl Dialed {
    pub(super) fn in_process(client: RunnerClient, hello: Hello) -> Self {
        Self {
            client,
            hello,
            _ssh: None,
        }
    }
}

/// Opens the configured link and binds as this host, or, with `inspect`,
/// as an inspecting connection. A bound host records its keyed calls in the
/// runner's journal under the product home.
pub(super) async fn dial_placed(
    paths: &PlakPaths,
    journal_name: &str,
    target: Target<'_>,
    inspect: bool,
) -> Result<Dialed, PlacementFailure> {
    let bind = super::bind(
        super::host_id(paths).map_err(|_| PlacementFailure::RunnerNotPaired)?,
        inspect,
    );
    let mode = if inspect {
        super::edge::HostMode::Inspect
    } else {
        super::edge::HostMode::Bind
    };
    let (child, stream) = target.open(paths, &bind.host_id, None, mode).await?;
    let journal: Option<std::sync::Arc<dyn CallJournal>> = if inspect {
        None
    } else {
        Some(std::sync::Arc::new(
            FileCallJournal::open(
                paths
                    .home()
                    .join("runners")
                    .join(journal_name)
                    .join("calls"),
            )
            .map_err(|_| unavailable(ProbePhase::Reconcile))?,
        ))
    };
    let (client, hello) =
        RunnerClient::connect_journaled(stream, bind, crate::test_hooks::runner_windows(), journal)
            .await
            .map_err(bind_failed)?;
    Ok(Dialed {
        client,
        hello,
        _ssh: child,
    })
}

/// A paired, exact-triple read-only connection; never binds an owner instance.
pub(crate) async fn qualify(
    paths: &PlakPaths,
    remote: &super::registry::Remote,
    command: Option<&str>,
) -> CliResult<Dialed> {
    let host_id = super::existing_host_id(paths)?;
    let (child, stream) = Target::paired(remote)
        .open(paths, &host_id, command, super::edge::HostMode::Qualify)
        .await
        .map_err(|failure| {
            CliFailure::new(format!(
                "runner qualification transport failed: {failure:?}"
            ))
        })?;
    qualify_stream(child, stream, host_id).await
}

pub(super) async fn pair_edge(
    host_id: String,
    endpoint: &super::edge::EdgeEndpoint,
    pin: &super::edge::SavedPin,
) -> CliResult<Dialed> {
    let stream = super::edge::host_link(
        endpoint,
        &host_id,
        None,
        pin,
        super::edge::HostMode::Inspect,
        || true,
    )
    .await
    .map_err(|error| {
        CliFailure::new(format!(
            "runner edge pairing: {}",
            super::edge::relay_diagnostic(&error)
        ))
    })?;
    // Pairing reads the advertised workspace options. It issues no keyed calls
    // and does not need a call journal.
    let (client, hello) = RunnerClient::connect(
        stream,
        super::bind(host_id, false),
        crate::test_hooks::runner_windows(),
    )
    .await
    .map_err(|failure| CliFailure::new(format!("runner edge pairing bind failed: {failure:?}")))?;
    Ok(Dialed {
        client,
        hello,
        _ssh: None,
    })
}

async fn qualify_stream(
    child: Option<children::SshChild>,
    stream: Box<dyn Link>,
    host_id: String,
) -> CliResult<Dialed> {
    let (client, hello) = RunnerClient::connect_qualification(stream, host_id, version(), crate::test_hooks::runner_windows()).await
        .map_err(|failure| CliFailure::new(format!("check_reopen_runner_qualification: {failure:?}; point the runner link at the matching snapshot and start its daemon before checking reopen")))?;
    Ok(Dialed {
        client,
        hello,
        _ssh: child,
    })
}

pub(super) struct Target<'a> {
    pub(super) name: &'a str,
    pub(super) config: &'a RunnerConfig,
    pub(super) pin: Option<&'a super::PairedRunner>,
}

impl<'a> Target<'a> {
    pub(super) fn paired(remote: &'a super::registry::Remote) -> Self {
        Self {
            name: &remote.name,
            config: &remote.config,
            pin: Some(&remote.pin),
        }
    }

    async fn open(
        self,
        paths: &PlakPaths,
        home_id: &str,
        command_override: Option<&str>,
        mode: super::edge::HostMode,
    ) -> Result<(Option<children::SshChild>, Box<dyn Link>), PlacementFailure> {
        match self.config {
            RunnerConfig::Ssh { ssh, command } => {
                if self.pin.is_some_and(|pin| pin.edge.is_some()) {
                    return Err(PlacementFailure::RunnerNotPaired);
                }
                let mut args = vec![
                    command_override.unwrap_or(command),
                    "runner",
                    "connect",
                    "--stdio",
                ];
                if mode == super::edge::HostMode::Qualify {
                    args.push("--no-start");
                }
                let (child, stream) = children::bridge(&mut ssh_command(ssh, &args))
                    .map_err(|_| unavailable(ProbePhase::Ssh))?;
                Ok((Some(child), Box::new(stream)))
            }
            RunnerConfig::Edge(endpoint) => {
                let pin = self.pin.ok_or(PlacementFailure::RunnerNotPaired)?;
                let saved = pin.edge.as_ref().ok_or(PlacementFailure::RunnerNotPaired)?;
                if command_override.is_some() || endpoint.pin().ok().as_ref() != Some(saved) {
                    return Err(PlacementFailure::RunnerNotPaired);
                }
                let paths = paths.clone();
                let name = self.name.to_owned();
                let runner = pin.runner_id.clone();
                let machine = pin.machine_id.clone();
                let current_pin = saved.clone();
                let config = self.config.clone();
                let admitted = move || {
                    super::registry::read_pin(&paths, &name).is_some_and(|pin| {
                        pin.edge.as_ref() == Some(&current_pin)
                            && pin.runner_id == runner
                            && pin.machine_id == machine
                    }) && super::configured(&paths, &name).is_ok_and(|current| current == config)
                        && matches!(&config, RunnerConfig::Edge(ep) if ep.pin().ok().as_ref() == Some(&current_pin))
                };
                let stream = super::edge::host_link(
                    endpoint,
                    home_id,
                    Some((pin.runner_id.as_str(), pin.machine_id.as_str())),
                    saved,
                    mode,
                    admitted,
                )
                .await
                .map_err(|_| unavailable(ProbePhase::Bind))?;
                Ok((None, Box::new(stream)))
            }
        }
    }
}

pub(super) async fn reconnect_placed(
    paths: &PlakPaths,
    client: &RunnerClient,
    remote: &super::registry::Remote,
) -> Result<Dialed, PlacementFailure> {
    let host_id = super::existing_host_id(paths).map_err(|_| PlacementFailure::RunnerNotPaired)?;
    let (child, stream) = Target::paired(remote)
        .open(paths, &host_id, None, super::edge::HostMode::Bind)
        .await?;
    let hello = client.reconnect(stream).await.map_err(bind_failed)?;
    Ok(Dialed {
        client: client.clone(),
        hello,
        _ssh: child,
    })
}

fn unavailable(phase: ProbePhase) -> PlacementFailure {
    PlacementFailure::RunnerUnreachable {
        phase,
        timed_out: false,
    }
}

fn bind_failed(error: plakous::runner::ConnectError) -> PlacementFailure {
    match error {
        plakous::runner::ConnectError::VersionMismatch { runner } => {
            PlacementFailure::RunnerVersionMismatch {
                expected: version(),
                actual: runner,
            }
        }
        _ => unavailable(ProbePhase::Bind),
    }
}
