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
mod home;
#[cfg(feature = "web")]
pub(crate) mod local;
mod operator;
pub(crate) use operator::{LocalReclamation, local_reclamation};
pub(crate) mod ownership;
pub(crate) mod registry;
pub(crate) mod services;

pub(crate) use home::{existing_host_id, host_id, private_directory};

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::hosted::error::{CliFailure, CliResult, ProcessOutcome};
use plakous::runner::daemon;
use plakous::runner::protocol::{Bind, LineStatus, Refusal, retention};
use plakous::runner::{
    ClientWindows, FileOwnerFloors, RunnerClient, RunnerIdentity, RunnerLimits, RunnerOptions,
    RunnerService,
};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};

use crate::home::paths::{PlakPaths, SecretShelf};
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

/// How long `connect` waits for a daemon it started to listen.
const START_WAIT: Duration = Duration::from_secs(10);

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
        RunnerCommand::Serve => runtime.block_on(serve(paths)),
        RunnerCommand::ServeLocal => runtime.block_on(serve_local(paths)),
        RunnerCommand::Connect {
            binary: None,
            no_start,
        } => {
            let bridged = runtime.block_on(connect(paths, no_start));
            // The bridge's stdin copy may still sit in a blocking read of
            // the host's input; waiting for it would keep stdout open after
            // the daemon closed, so the host would not see the link end.
            runtime.shutdown_background();
            return bridged.map(|()| ProcessOutcome::Success);
        }
        RunnerCommand::Connect {
            binary: Some(_), ..
        } => {
            unreachable!("binary selection execs before runner runtime construction")
        }
        RunnerCommand::ConnectEdge => runtime.block_on(edge::uplink(paths)),
        RunnerCommand::EdgeKey { path, generate } => edge::key_command(&path, generate, stdout),
        RunnerCommand::Allow { host_id, edge_key } => {
            allow(paths, &host_id, edge_key.as_deref(), stdout)
        }
        RunnerCommand::Ps { name: None } => runtime.block_on(ps_local(paths, stdout)),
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

/// `plakd runner serve`: the daemon, in the foreground, until it is idle.
async fn serve(paths: &PlakPaths) -> CliResult<()> {
    let home = RunnerHome::of(paths);
    // Before anything is written for the daemon: a path the platform cannot
    // bind leaves nothing behind.
    let socket = checked_socket(&home)?;
    let config = home.config()?;
    let Some(first) = config.roots.first() else {
        return Err(CliFailure::new(format!(
            "{} lists no roots; a runner serves only workspaces under its roots",
            home.config_path().display()
        )));
    };
    private_directory(home.root())?;
    home.prepare_build()?;
    let excluded = paths.home().to_path_buf();
    refuse_unsafe_roots(&home, &config, &excluded)?;
    if !home::admitted_workspace(&config.roots, &excluded, first) {
        return Err(CliFailure::new(format!(
            "runner root {} cannot be served: it does not resolve to a directory under the runner's roots",
            first.display()
        )));
    }
    let scope = ExecutionEnvironmentScope::Run(
        plakous::model::RunId::try_from(uuid::Uuid::new_v4())
            .map_err(|error| CliFailure::new(error.to_string()))?,
    );
    let environment = initial_environment(scope, first)?;
    let roots = config
        .roots
        .iter()
        .chain(&config.copies)
        .cloned()
        .collect::<Vec<_>>();
    let workspace_roots = roots.clone();
    let outside = excluded.clone();
    let protected_state = crate::home::paths::application_state_home()
        .map_err(CliFailure::new)?
        .join("plak");
    let workspaces = Arc::new(move |root: &Path, cwd: &Path| {
        admitted_environment(
            scope,
            &workspace_roots,
            &outside,
            &protected_state,
            root,
            cwd,
        )
    });
    let extension = vcs_extension(&config, excluded.clone());
    let workspace_catalog = plakous::runner::WorkspaceCatalog::machine(
        config.roots.clone(),
        &excluded,
        config.copies.is_some(),
    )
    .map_err(|error| CliFailure::new(format!("runner workspace policy: {error:?}")))?;
    let probe_paths =
        Arc::new(move |candidate: &Path| home::admitted_probe_path(&roots, &excluded, candidate));
    let hosts = host_allowlist(home.clone());
    let floors = FileOwnerFloors::open(home.floors_path())
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let service = RunnerService::with_options(
        environment,
        paired_identity(&home)?,
        RunnerOptions {
            operator_workspace: Some(operator::workspace(
                paths,
                Some(config.roots.iter().chain(&config.copies).cloned().collect()),
            )?),
            lease_clock: crate::test_hooks::runner_lease_clock(home.root()),
            machine_id: plakous::runner::machine_id().ok(),
            workspace_catalog: Some(Arc::new(workspace_catalog)),
            changes_git_enabled: true,
            limits: RunnerLimits::default(),
            workspaces: Some(workspaces),
            extension: Some(extension),
            hosts: Some(hosts),
            probe_paths: Some(probe_paths),
            local_host: Some(host_id(paths)?),
            secrets: Some(Arc::new(runner_secret(paths.clone()))),
            floors: Some(Arc::new(floors)),
            path: crate::environment::inherited_path(),
            home: crate::environment::inherited_home(),
            home_local: None,
        },
    )
    .map_err(|error| CliFailure::new(format!("the runner did not start: {error}")))?;
    match daemon::serve_socket_with_retention(
        service,
        &socket,
        &home.build_directory(),
        config.idle_exit(),
    )
    .await
    {
        Ok(()) => Ok(()),
        // One daemon per user and build is enough.
        Err(daemon::DaemonError::AlreadyServing(_)) => Ok(()),
        Err(error) => Err(CliFailure::new(error.to_string())),
    }
}

fn paired_identity(home: &RunnerHome) -> CliResult<RunnerIdentity> {
    let runner_id = RunnerId::new(home.runner_id()?)
        .map_err(|error| CliFailure::new(format!("runner id: {error}")))?;
    Ok(RunnerIdentity {
        runner_id,
        version: version(),
        boot_id: boot_id(),
        binary_id: crate::build_identity::known_binary_id(),
    })
}

fn host_allowlist(home: RunnerHome) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    Arc::new(move |host_id| {
        // Pairings made while the daemon runs take effect at the next bind.
        home.config()
            .is_ok_and(|config| config.hosts.iter().any(|allowed| allowed == host_id))
    })
}

fn initial_environment(
    scope: ExecutionEnvironmentScope,
    root: &Path,
) -> CliResult<ExecutionEnvironment> {
    ExecutionEnvironment::host(scope, root, root, ExecutionEnvironmentConfig::default())
        .map_err(|error| CliFailure::new(format!("runner root {}: {error}", root.display())))
}

fn admitted_environment(
    scope: ExecutionEnvironmentScope,
    roots: &[std::path::PathBuf],
    excluded: &Path,
    protected_state: &Path,
    root: &Path,
    cwd: &Path,
) -> Result<ExecutionEnvironment, plakous::tools::ExecutionEnvironmentError> {
    if !home::admitted_workspace(roots, excluded, root)
        || home::overlaps_home(root, protected_state)
    {
        return Err(plakous::tools::runner::workspace_refusal());
    }
    ExecutionEnvironment::host(scope, root, cwd, ExecutionEnvironmentConfig::default())
}

/// `plakd runner serve --local`: this home's home-local runner (spec 01
/// §8.4), in the foreground, until it is idle. It serves this home's
/// exact build socket and only this home's host, carries only process
/// sessions, and starts each process in the context its host sends; it
/// serves any workspace outside the product home, as the local runner does.
async fn serve_local(paths: &PlakPaths) -> CliResult<()> {
    let home = LocalRunnerHome::of(paths);
    let socket = checked_local_socket(&home)?;
    home.prepare_build(paths)?;
    let empty = home.empty_directory();
    home::private_below(paths.home(), &empty)?;
    let scope = || -> CliResult<ExecutionEnvironmentScope> {
        Ok(ExecutionEnvironmentScope::Run(
            plakous::model::RunId::try_from(uuid::Uuid::new_v4())
                .map_err(|error| CliFailure::new(error.to_string()))?,
        ))
    };
    let environment = ExecutionEnvironment::host(
        scope()?,
        &empty,
        &empty,
        ExecutionEnvironmentConfig::default(),
    )
    .map_err(|error| CliFailure::new(format!("{}: {error}", empty.display())))?;
    let workspace_scope = scope()?;
    let excluded = paths.home().to_path_buf();
    let workspaces = Arc::new(move |root: &Path, cwd: &Path| {
        if !root.is_absolute() || home::overlaps_home(root, &excluded) {
            return Err(plakous::tools::runner::workspace_refusal());
        }
        ExecutionEnvironment::host(
            workspace_scope,
            root,
            cwd,
            ExecutionEnvironmentConfig::default(),
        )
    });
    let floors = FileOwnerFloors::open(home.floors_path())
        .map_err(|error| CliFailure::new(error.to_string()))?;
    let runner_id = RunnerId::new(home.runner_id()?)
        .map_err(|error| CliFailure::new(format!("runner id: {error}")))?;
    let host = host_id(paths)?;
    let service = RunnerService::with_options(
        environment,
        RunnerIdentity {
            runner_id,
            version: version(),
            boot_id: boot_id(),
            binary_id: crate::build_identity::known_binary_id(),
        },
        RunnerOptions {
            lease_clock: crate::test_hooks::runner_lease_clock(home.root()),
            machine_id: plakous::runner::machine_id().ok(),
            workspace_catalog: None,
            operator_workspace: Some(operator::workspace(paths, None)?),
            workspaces: Some(workspaces),
            local_host: Some(host.clone()),
            floors: Some(Arc::new(floors)),
            home_local: Some(host),
            ..RunnerOptions::default()
        },
    )
    .map_err(|error| CliFailure::new(format!("the home-local runner did not start: {error}")))?;
    let idle = home::RunnerToml::default().idle_exit();
    let retention = home.retention_directory();
    home::private_below(paths.home(), retention)?;
    match daemon::serve_socket_with_retention(service, &socket, retention, idle).await {
        Ok(()) => Ok(()),
        Err(daemon::DaemonError::AlreadyServing(_)) => {
            eprintln!("plakd runner: the local socket lock is still held");
            Ok(())
        }
        Err(error) => Err(CliFailure::new(error.to_string())),
    }
}

/// Refuses a root or copies root that is relative, or lies inside or
/// around the product home: it would hand a host this machine's own files,
/// the runner's allowlist and floors, and every secret and credential the
/// home holds.
fn refuse_unsafe_roots(
    home: &RunnerHome,
    config: &home::RunnerToml,
    excluded: &Path,
) -> CliResult<()> {
    for root in config.roots.iter().chain(&config.copies) {
        if !root.is_absolute() {
            return Err(CliFailure::new(format!(
                "{}: {} is not an absolute path",
                home.config_path().display(),
                root.display()
            )));
        }
        if home::overlaps_home(root, excluded) {
            return Err(CliFailure::new(format!(
                "{}: root {} lies inside or around the product home {}; list workspace roots apart from it",
                home.config_path().display(),
                root.display(),
                excluded.display()
            )));
        }
    }
    // Mirrors kept inside a workspace would sit in its tree, and a
    // workspace inside the copies root would be served as a copy.
    if let Some(copies) = &config.copies
        && let Some(root) = config
            .roots
            .iter()
            .find(|root| home::overlaps_home(copies, root))
    {
        return Err(CliFailure::new(format!(
            "{}: copies {} lies inside or around the root {}; keep copies apart from the roots",
            home.config_path().display(),
            copies.display(),
            root.display()
        )));
    }
    Ok(())
}

/// The tree's version control, answering under the roots and the copies
/// root and never inside the product home, and taking copies carried from
/// other runners under the copies root.
fn vcs_extension(
    config: &home::RunnerToml,
    excluded: std::path::PathBuf,
) -> Arc<dyn plakous::tools::runner::RunnerExtension> {
    let roots: Vec<_> = config.roots.iter().chain(&config.copies).cloned().collect();
    let admits: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
        Arc::new(move |candidate: &Path| home::admitted_probe_path(&roots, &excluded, candidate));
    let vcs = crate::orchestration::remote_vcs::vcs_runner_extension(
        admits.clone(),
        config.copies.clone(),
    );
    crate::hosted::runner_reader::runner_extension(vcs, admits, crate::home::paths::user_home())
}

/// This build's daemon socket in `home`, refused by name when the platform
/// cannot bind or connect to it or to the build's retention endpoint.
fn checked_socket(home: &RunnerHome) -> CliResult<std::path::PathBuf> {
    let socket = home.run_directory().join("s.sock");
    for path in [
        &socket,
        &daemon::retention_socket_path(&home.build_directory()),
    ] {
        daemon::check_socket_path(path).map_err(|error| CliFailure::new(error.to_string()))?;
    }
    Ok(socket)
}

/// The home-local runner's socket, refused by name like [`checked_socket`].
fn checked_local_socket(home: &LocalRunnerHome) -> CliResult<std::path::PathBuf> {
    let socket = home.socket_path();
    for path in [
        &socket,
        &daemon::retention_socket_path(home.retention_directory()),
    ] {
        daemon::check_socket_path(path).map_err(|error| CliFailure::new(error.to_string()))?;
    }
    Ok(socket)
}

/// How the daemon reads a runner secret a service names: from this home's
/// runner shelf (`plakd runner secret set`), never its named secrets.
fn runner_secret(
    paths: PlakPaths,
) -> impl Fn(&str) -> Result<Option<String>, String> + Send + Sync + 'static {
    move |name| {
        crate::home::secrets::read_shelf_secret(&paths, SecretShelf::Runner, name)
            .map(|secret| secret.map(|secret| secret.expose_secret().to_owned()))
    }
}

/// `plakd runner connect --stdio`: bridges stdin and stdout to the daemon,
/// starting it detached when none answers unless the caller forbids startup.
async fn connect(paths: &PlakPaths, no_start: bool) -> CliResult<()> {
    let home = RunnerHome::of(paths);
    let socket = checked_socket(&home)?;
    let config = home.config()?;
    let start = || {
        if no_start {
            return Err(std::io::Error::other("the runner must already be serving"));
        }
        start_daemon(paths, &home, &config, false)
    };
    daemon::bridge_stdio(&socket, start, START_WAIT)
        .await
        .map_err(|error| CliFailure::new(format!("the runner link failed: {error}")))
}

/// Starts `plakd runner serve` detached, in its own process group, with a
/// cleared environment: `PATH` and `HOME` from `runner.toml` (a login shell
/// answers a missing `PATH`), and this product home.
fn start_daemon(
    paths: &PlakPaths,
    home: &RunnerHome,
    config: &home::RunnerToml,
    edge: bool,
) -> std::io::Result<()> {
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};

    let executable = std::env::current_exe()?;
    let user_home = config
        .home
        .clone()
        .or_else(crate::environment::inherited_home)
        .unwrap_or_default();
    let path = match &config.path {
        Some(path) => path.clone(),
        None => login_shell_path()
            .or_else(crate::environment::inherited_path)
            .unwrap_or_else(|| "/usr/bin:/bin".to_owned()),
    };
    private_directory(home.root())
        .map_err(|error| std::io::Error::other(error.message().to_owned()))?;
    home.prepare_build()
        .map_err(|error| std::io::Error::other(error.message().to_owned()))?;
    let mut command = std::process::Command::new(executable);
    command
        .args(["runner", "serve"])
        .env_clear()
        .env("PATH", path)
        .env("HOME", user_home)
        .env("PLAK_HOME", paths.home())
        .envs(crate::test_hooks::upgrade_runner_environment())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null());
    if edge && cfg!(target_os = "linux") && crate::environment::service_managed() {
        return start_managed_edge_daemon(home, &command);
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(home.log_path())?;
    // An older log keeps the mode it was created with.
    log.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    command.stderr(log);
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    if let Ok(handle) = tokio::runtime::Handle::try_current() {
        let mut child = tokio::process::Command::from(command).spawn()?;
        handle.spawn(async move {
            let _ = child.wait().await;
        });
        Ok(())
    } else {
        let mut child = command.spawn()?;
        let _ = std::thread::Builder::new()
            .name("runner-reap".to_owned())
            .spawn(move || {
                let _ = child.wait();
            });
        Ok(())
    }
}

fn start_managed_edge_daemon(
    home: &RunnerHome,
    daemon: &std::process::Command,
) -> std::io::Result<()> {
    let mut child = managed_edge_command(home, daemon).spawn()?;
    tokio::spawn(async move {
        match tokio::time::timeout(START_WAIT, child.wait()).await {
            Ok(Ok(status)) if status.success() => {}
            Ok(_) => eprintln!("runner edge: user service manager did not confirm daemon startup"),
            Err(_) => {
                eprintln!("runner edge: user service manager did not confirm daemon startup");
                // Continue waiting in the background so a slow systemd-run child is still reaped.
                let _ = child.wait().await;
            }
        }
    });
    Ok(())
}

fn managed_edge_command(
    home: &RunnerHome,
    daemon: &std::process::Command,
) -> tokio::process::Command {
    use sha2::{Digest as _, Sha256};
    let hash = Sha256::digest(home.build_directory().as_os_str().as_encoded_bytes());
    let unit = format!(
        "plak-edge-runner-{}",
        crate::shipping_artifact::hex_digest(&hash[..16])
    );
    // A separate transient service, not a process group in the uplink unit.
    // An unavailable manager is not permission to start in the uplink cgroup.
    let mut manager = tokio::process::Command::new("/usr/bin/systemd-run");
    manager.env_clear();
    #[cfg(not(target_os = "macos"))]
    manager.envs(crate::environment::user_manager_environment());
    manager
        .args([
            "--user",
            "--collect",
            "--property=Type=exec",
            "--expand-environment=no",
            "--unit",
        ])
        .arg(unit)
        .args(["--", "/usr/bin/env", "-i"]);
    for (key, value) in daemon
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
    {
        let mut assignment = key.to_os_string();
        assignment.push("=");
        assignment.push(value);
        manager.arg(assignment);
    }
    manager
        .arg(daemon.get_program())
        .args(daemon.get_args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    manager
}

/// The `PATH` the user's login shell sets, asked once with a 5 s bound.
pub(crate) fn login_shell_path() -> Option<String> {
    login_shell_answer(&crate::environment::login_shell()?, LOGIN_SHELL_DEADLINE)
}

/// How long a login shell may take to say its `PATH`.
const LOGIN_SHELL_DEADLINE: Duration = Duration::from_secs(5);

/// What `shell -l -c 'printf %s "$PATH"'` prints, when it exits successfully
/// within `deadline` and prints one line. The shell runs in a process group
/// of its own, which is killed once it has answered or the deadline passed:
/// a startup file that leaves a job in the background (`sleep 20 &`) holds
/// the pipe open, so neither its end of output nor its exit is waited for
/// past the deadline.
fn login_shell_answer(shell: &str, deadline: Duration) -> Option<String> {
    let deadline = std::time::Instant::now() + deadline;
    let mut command = std::process::Command::new(shell);
    command
        .args(["-l", "-c", "printf %s \"$PATH\""])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().ok()?;
    let group = i32::try_from(child.id())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    let mut stdout = child.stdout.take()?;
    let (sender, output) = std::sync::mpsc::sync_channel(1);
    // The read ends at end of output, which the group's kill below brings
    // if a background job still holds the pipe.
    std::thread::spawn(move || {
        let mut text = String::new();
        let read = std::io::Read::read_to_string(&mut stdout, &mut text);
        let _ = sender.send(read.map(|_| text));
    });
    // Waited on without reaping, so the group keeps its identity until it
    // is killed.
    let exited = loop {
        let Some(pid) = group else {
            break None;
        };
        match rustix::process::waitid(
            rustix::process::WaitId::Pid(pid),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOWAIT
                | rustix::process::WaitIdOptions::NOHANG,
        ) {
            Ok(Some(status)) => break Some(status.exit_status() == Some(0)),
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => break None,
        }
    };
    if let Some(group) = group {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
    // A child that moved itself out of its group escapes the group's kill;
    // killing it by pid keeps the reap bounded.
    let _ = child.kill();
    let _ = child.wait();
    if exited != Some(true) {
        return None;
    }
    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
    let path = output
        .recv_timeout(remaining + Duration::from_millis(100))
        .ok()?
        .ok()?;
    (!path.is_empty() && !path.contains('\n')).then_some(path)
}

/// `plakd runner allow <host-id>`: pairs a host with this machine's runner.
fn allow(
    paths: &PlakPaths,
    host_id: &str,
    edge_key: Option<&str>,
    stdout: &mut dyn std::io::Write,
) -> CliResult<()> {
    let home = RunnerHome::of(paths);
    let added = home.allow(host_id, edge_key)?;
    let line = if added {
        format!("host {host_id} may use this runner")
    } else {
        format!("host {host_id} was already paired")
    };
    writeln!(stdout, "{line}").map_err(|_| CliFailure::new("stdout failed"))
}

/// `plakd runner ps`: the lines and jobs this machine's daemon holds, for
/// every host.
async fn ps_local(paths: &PlakPaths, stdout: &mut dyn std::io::Write) -> CliResult<()> {
    let home = RunnerHome::of(paths);
    let socket = checked_socket(&home)?;
    let Ok(stream) = tokio::net::UnixStream::connect(&socket).await else {
        writeln!(stdout, "no runner is running").map_err(|_| CliFailure::new("stdout failed"))?;
        return Ok(());
    };
    let bind = bind(host_id(paths)?, true);
    let (client, _) = RunnerClient::connect(stream, bind, ClientWindows::default())
        .await
        .map_err(|error| CliFailure::new(format!("the runner: {error}")))?;
    let lines = client
        .lines()
        .await
        .map_err(|error| CliFailure::new(format!("the runner: {error:?}")))?;
    render_lines(&lines, stdout)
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
    render_lines(&lines, stdout)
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

fn render_lines(lines: &[LineStatus], stdout: &mut dyn std::io::Write) -> CliResult<()> {
    let mut text = String::new();
    if lines.is_empty() {
        text.push_str("no lines\n");
    }
    for line in lines {
        let jobs = line.jobs["jobs"].as_array().map_or(0, Vec::len);
        let held = if line.adopted { "held" } else { "orphaned" };
        text.push_str(&format!(
            "host {} line {} {held} {} job{}\n",
            line.host_id,
            line.line,
            jobs,
            if jobs == 1 { "" } else { "s" }
        ));
    }
    stdout
        .write_all(text.as_bytes())
        .map_err(|_| CliFailure::new("stdout failed"))
}

/// The machine boot this daemon belongs to: Linux's boot id, or the boot
/// time elsewhere.
fn boot_id() -> String {
    if let Ok(id) = std::fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        return id.trim().to_owned();
    }
    std::process::Command::new("sysctl")
        .args(["-n", "kern.boottime"])
        .output()
        .ok()
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests;
