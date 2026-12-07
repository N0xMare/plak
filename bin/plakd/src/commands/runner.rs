//! `plakd runner`: this machine's runner daemon and the host's view of its
//! runners (spec 02 §1, spec 01 §8.4).
//!
//! On a runner machine, `serve` runs the daemon in the foreground and
//! `connect --stdio` (what a host's ssh runs) bridges to it, starting it
//! detached when none answers. `allow` pairs a host by adding its identity
//! to the allowlist, and `ps` lists the lines and jobs the daemon holds. On a
//! host, `pair <name>` pairs this host with `[runners.<name>]` over ssh and
//! `ps <name>` lists that runner's lines.

pub(crate) mod dial;
pub(crate) mod edge;
#[cfg(feature = "web")]
pub(crate) mod environment;
#[cfg(feature = "web")]
pub(crate) mod local;
mod operator;
pub(crate) use operator::{LocalReclamation, local_reclamation};
pub(crate) mod ownership;
pub(crate) mod registry;
pub(crate) mod services;

pub(crate) use plakd_runner::home;
pub(crate) use plakd_runner::machine::{checked_local_socket, login_shell_path};

use plakd_runner::machine::{self, Machine};

use crate::hosted::error::{CliFailure, CliResult, ProcessOutcome};
use plakous::runner::protocol::{Bind, Refusal, retention};

use crate::home::paths::PlakPaths;
use crate::product_config::RunnerConfig;
use dial::ssh_status;
pub(crate) use dial::{STRICT_SSH_OPTIONS, version};
use home::{LocalRunnerHome, RunnerHome};

pub(crate) fn retention_versions() -> Vec<u32> {
    (1..=retention::VERSION)
        .filter(|version| retention::admits(*version))
        .collect()
}

/// This process's bind as the home's `host_id`. Its `host_instance` is the
/// process instance tree custody names, the same for the process's life, so
/// a runner's line holder and a tree's custodian are one process. A runner
/// holds the lines whose transfers it accepted from that instance, and every
/// connection this process makes to a runner binds with it, one per runner,
/// since a second bind of an instance ends its older connection (spec 01
/// §8.4). The `host_id` names the home and is shared by all its processes;
/// the instance names one of them.
pub(crate) fn bind(host_id: String, inspect: bool) -> Bind {
    Bind {
        host_id,
        host_instance: crate::orchestration::tree::process_instance().to_string(),
        version: version(),
        inspect,
    }
}

/// This process as a runner machine: this home and build, serving with
/// `plakd runner serve`.
pub(crate) fn machine(paths: &PlakPaths) -> Machine {
    Machine {
        home: paths.home().to_path_buf(),
        version: version(),
        host_instance: crate::orchestration::tree::process_instance().to_string(),
        binary_id: crate::build_identity::known_binary_id,
        lease_clock: crate::test_hooks::runner_lease_clock,
        daemon_environment: crate::test_hooks::upgrade_runner_environment,
        serve_arguments: &["runner", "serve"],
    }
}

/// This build's runner home in `paths`.
pub(crate) fn runner_home(paths: &PlakPaths) -> RunnerHome {
    RunnerHome::of(paths.home(), &version())
}

/// This build's home-local runner home in `paths`.
pub(crate) fn local_home(paths: &PlakPaths) -> LocalRunnerHome {
    LocalRunnerHome::of(paths.home(), &version())
}

/// Creates `directory` with mode 0700, or closes an existing one of this
/// user's to everyone else.
pub(crate) fn private_directory(directory: &std::path::Path) -> CliResult<()> {
    Ok(home::private_directory(directory)?)
}

/// This home's stable host identity, created on first use.
pub(crate) fn host_id(paths: &PlakPaths) -> CliResult<String> {
    Ok(home::host_id(paths.home())?)
}

/// This home's host identity, never minted.
pub(crate) fn existing_host_id(paths: &PlakPaths) -> CliResult<String> {
    Ok(home::existing_host_id(paths.home())?)
}

/// A `plakd runner` command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum RunnerCommand {
    Serve,
    ServeLocal,
    Connect {
        binary: Option<String>,
        no_start: bool,
    },
    ConnectEdge,
    EdgeKey {
        path: std::path::PathBuf,
        generate: Option<bool>,
    },
    Allow {
        host_id: String,
        edge_key: Option<String>,
    },
    Ps {
        name: Option<String>,
    },
    CheckObsolete,
    Pair {
        name: String,
    },
    /// Removes the local pairing pin. Refuses while a session on this runner
    /// still has a non-terminal job.
    Unpair {
        name: String,
        abandon_jobs: bool,
    },
}

/// Runs one `plakd runner` command.
pub(crate) fn run(
    paths: &PlakPaths,
    command: RunnerCommand,
    stdout: &mut dyn std::io::Write,
) -> CliResult<ProcessOutcome> {
    if matches!(command, RunnerCommand::CheckObsolete) {
        return check_obsolete(paths, stdout);
    }
    if matches!(
        command,
        RunnerCommand::Pair { .. } | RunnerCommand::Unpair { .. }
    ) {
        crate::store::revisions::refuse_incompatible(paths).map_err(CliFailure::new)?;
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_name("plak-runner")
        .build()
        .map_err(|error| CliFailure::new(format!("the runner runtime did not start: {error}")))?;
    match command {
        RunnerCommand::Serve => runtime
            .block_on(machine::serve(&machine(paths)))
            .map_err(Into::into),
        RunnerCommand::ServeLocal => runtime
            .block_on(machine::serve_local(&machine(paths)))
            .map_err(Into::into),
        RunnerCommand::Connect {
            binary: None,
            no_start,
        } => {
            let bridged = runtime.block_on(machine::connect(&machine(paths), no_start));
            // The bridge's stdin copy may still sit in a blocking read of
            // the host's input; waiting for it would keep stdout open after
            // the daemon closed, so the host would not see the link end.
            runtime.shutdown_background();
            return bridged
                .map(|()| ProcessOutcome::Success)
                .map_err(Into::into);
        }
        RunnerCommand::Connect {
            binary: Some(_), ..
        } => {
            unreachable!("binary selection execs before runner runtime construction")
        }
        RunnerCommand::ConnectEdge => runtime
            .block_on(edge::uplink(&machine(paths)))
            .map_err(Into::into),
        RunnerCommand::EdgeKey { path, generate } => {
            edge::key_command(&path, generate, stdout).map_err(Into::into)
        }
        RunnerCommand::Allow { host_id, edge_key } => {
            machine::allow(&machine(paths), &host_id, edge_key.as_deref(), stdout)
                .map_err(Into::into)
        }
        RunnerCommand::Ps { name: None } => runtime
            .block_on(machine::ps(&machine(paths), stdout))
            .map_err(Into::into),
        RunnerCommand::Ps { name: Some(name) } => runtime.block_on(ps_remote(paths, &name, stdout)),
        RunnerCommand::CheckObsolete => unreachable!("checked before the runner runtime"),
        RunnerCommand::Pair { name } => runtime.block_on(pair(paths, &name, stdout)),
        RunnerCommand::Unpair { name, abandon_jobs } => unpair(paths, &name, abandon_jobs, stdout),
    }?;
    Ok(ProcessOutcome::Success)
}

/// `plakd runner check-obsolete`: the upgrade preflight alone. Inspects
/// only, never transfers or stops a line; any work, foreground use or
/// unreadable inventory on an older native protocol refuses.
fn check_obsolete(paths: &PlakPaths, stdout: &mut dyn std::io::Write) -> CliResult<ProcessOutcome> {
    local::refuse_obsolete_jobs(paths)?;
    writeln!(stdout, "no older runner protocol holds work")
        .map_err(|_| CliFailure::new("stdout failed"))?;
    Ok(ProcessOutcome::Success)
}

/// Execs the exact installed build before any runner or product-state setup.
pub(crate) fn connect_binary(binary: &str) -> CliResult<ProcessOutcome> {
    use std::os::unix::process::CommandExt as _;
    let executable = crate::build_identity::installed_for_binary(binary)?;
    let error = std::process::Command::new(executable)
        .args(["runner", "connect", "--stdio"])
        .exec();
    Err(CliFailure::new(format!(
        "runner_binary_exec_failed: {error}; reinstall the matching runner snapshot and retry --binary",
    )))
}

/// `plakd runner ps <name>`: what a configured runner holds.
async fn ps_remote(
    paths: &PlakPaths,
    name: &str,
    stdout: &mut dyn std::io::Write,
) -> CliResult<()> {
    let configured = configured(paths, name)?;
    let pin = registry::read_pin(paths, name);
    let target = dial::Target {
        name,
        config: &configured,
        pin: pin.as_ref(),
    };
    let dialed = dial::dial_placed(paths, name, target, true)
        .await
        .map_err(|failure| CliFailure::new(format!("runner {name}: {failure:?}")))?;
    let lines = dialed
        .client
        .lines()
        .await
        .map_err(|error| CliFailure::new(format!("runner {name}: {error:?}")))?;
    Ok(machine::render_lines(&lines, stdout)?)
}

/// Proves consent over the selected transport before publishing the pin.
async fn pair(paths: &PlakPaths, name: &str, stdout: &mut dyn std::io::Write) -> CliResult<()> {
    let ours = version();
    if ours.source_revision == "unknown" {
        return Err(CliFailure::new(
            "this build does not know its source revision, so it cannot pair with a remote runner; install a release or maintainer build",
        ));
    }
    let configured = configured(paths, name)?;
    let host_id = host_id(paths)?;
    let (dialed, edge) = match &configured {
        RunnerConfig::Ssh { ssh, command } => {
            let status = ssh_status(ssh, &[command, "runner", "allow", &host_id], false)
                .await
                .map_err(|error| CliFailure::new(format!("ssh could not be started: {error}")))?;
            if !status.success() {
                return Err(CliFailure::new(format!(
                    "runner {name}: `plakd runner allow` did not succeed over ssh ({status})"
                )));
            }
            let target = dial::Target {
                name,
                config: &configured,
                pin: None,
            };
            let dialed = dial::dial_placed(paths, name, target, false)
                .await
                .map_err(|failure| CliFailure::new(format!("runner {name}: {failure:?}")))?;
            if let Err(error) = dialed.client.lines().await {
                let reason = match dialed.client.refusal() {
                    Some(Refusal::NotPaired { .. }) => {
                        "the runner does not list this host".to_owned()
                    }
                    Some(refusal) => format!("{refusal:?}"),
                    None => format!("{error:?}"),
                };
                return Err(CliFailure::new(format!("runner {name}: {reason}")));
            }
            (dialed, None)
        }
        RunnerConfig::Edge(endpoint) => {
            let pin = endpoint
                .pin()
                .map_err(|_| CliFailure::new("runner edge key could not be read"))?;
            let dialed = dial::pair_edge(host_id.clone(), endpoint, &pin).await?;
            (dialed, Some(pin))
        }
    };
    let record = PairedRunner {
        runner_id: dialed.hello.runner_id.clone(),
        source_revision: dialed.hello.version.source_revision.clone(),
        flavor: dialed.hello.version.flavor.clone(),
        binary_id: dialed.hello.binary_id.clone(),
        edge,
        machine_id: dialed.hello.machine_id.clone().filter(|id| !id.is_empty()).ok_or_else(|| CliFailure::new("runner machine identity is unavailable; re-pair on a runner that can verify its machine identity"))?,
        roots: dialed.client.workspace_options().await.map_err(|error| CliFailure::new(format!("runner workspace options: {error:?}")))?.roots.ok_or_else(|| CliFailure::new("a machine runner must advertise effective roots"))?,
    };
    let directory = paths.home().join("runners").join(name);
    private_directory(&directory)?;
    let bytes =
        serde_json::to_vec_pretty(&record).map_err(|error| CliFailure::new(error.to_string()))?;
    registry::overlap_guard(paths)?
        .with_pin_admission(
            plakous::runner::RunnerPin {
                runner_id: record.runner_id.clone(),
                machine_id: record.machine_id.clone(),
                roots: record.roots.clone(),
            },
            || {
                home::write_private(&directory.join("runner.json"), &bytes)
                    .map_err(|_| plakous::runner::PlacementFailure::RunnerNotPaired)
            },
        )
        .map_err(|failure| CliFailure::new(format!("runner pairing refused: {failure:?}")))?;
    writeln!(
        stdout,
        "paired host {host_id} with runner {name} ({})",
        dialed.hello.runner_id
    )
    .map_err(|_| CliFailure::new("stdout failed"))
}

/// `plakd runner unpair <name>`: drops this host's pairing pin after refusing
/// while any session on that runner, or a finished child in its tree, still
/// has a non-terminal job. `--abandon-jobs` drops the pin anyway and names
/// the processes left running. It does not ssh, and it does not edit the
/// runner's `runner.toml`.
fn unpair(
    paths: &PlakPaths,
    name: &str,
    abandon_jobs: bool,
    stdout: &mut dyn std::io::Write,
) -> CliResult<()> {
    let pin = registry::read_pin(paths, name).ok_or_else(|| {
        CliFailure::new(format!("runner {name} is not paired; nothing to unpair"))
    })?;
    let mut product = crate::store::ProductStore::open(paths)
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let mut sessions: std::collections::BTreeSet<_> = product
        .root_ids_on_runner(&pin.runner_id)
        .map_err(CliFailure::new)?
        .into_iter()
        .collect();
    let child_trees = crate::orchestration::store::SqliteTreeStore::tree_ids_with_children_on(
        &paths.product_database(),
        &pin.runner_id,
    )
    .map_err(|error| CliFailure::new(error.message()))?;
    sessions.extend(child_trees);
    let mut blocked = Vec::new();
    for id in sessions {
        let labels = match product.load(&id) {
            Ok(record) => crate::commands::session::running_job_labels(
                paths,
                &record,
                Some(&pin.runner_id),
                abandon_jobs,
            )
            .map_err(|error| CliFailure::new(error.to_string()))?,
            Err(_) if abandon_jobs => vec!["job records on this runner unknown".to_owned()],
            Err(error) => return Err(CliFailure::new(error.clone())),
        };
        if !labels.is_empty() {
            blocked.push(format!("{id} ({})", labels.join(", ")));
        }
    }
    if !blocked.is_empty() && !abandon_jobs {
        return Err(CliFailure::new(format!(
            "runner {name} still has running jobs: {}; open the session to reconcile and stop the jobs, or unpair with --abandon-jobs",
            blocked.join("; ")
        )));
    }
    let path = paths.home().join("runners").join(name).join("runner.json");
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(CliFailure::new(format!(
                "runner {name} pairing pin could not be removed: {error}"
            )));
        }
    }
    let abandoned = if abandon_jobs && !blocked.is_empty() {
        format!(
            "; abandoned running jobs {} (left to the runner)",
            blocked.join("; ")
        )
    } else {
        String::new()
    };
    writeln!(stdout, "unpaired runner {name}{abandoned}")
        .map_err(|_| CliFailure::new("stdout failed"))
}

/// What a host records of a runner it paired with.
#[derive(Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PairedRunner {
    pub(crate) runner_id: String,
    source_revision: String,
    flavor: String,
    binary_id: Option<String>,
    pub(crate) machine_id: String,
    pub(crate) roots: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edge: Option<edge::SavedPin>,
}

pub(crate) fn configured(paths: &PlakPaths, name: &str) -> CliResult<RunnerConfig> {
    let config = crate::product_config::ProductConfig::load(paths).map_err(CliFailure::new)?;
    config.runners.get(name).cloned().ok_or_else(|| {
        CliFailure::new(format!(
            "no [runners.{name}] in config.toml; configure SSH or edge"
        ))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
