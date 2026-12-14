//! This machine's runner daemon (spec 01 §8.4): `serve` runs it in the
//! foreground, `connect --stdio` (what a host's ssh runs) bridges to it,
//! starting it detached when none answers, `allow` pairs a host, and `ps`
//! lists what it holds. The executable that embeds this module names itself
//! and its build through [`Machine`].

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use plakous::runner::daemon;
use plakous::runner::protocol::{Bind, LineStatus, VersionTriple};
use plakous::runner::{
    ClientWindows, FileOwnerFloors, RunnerClient, RunnerIdentity, RunnerLeaseClock, RunnerLimits,
    RunnerOptions, RunnerService,
};
use plakous::tools::{
    ExecutionEnvironment, ExecutionEnvironmentConfig, ExecutionEnvironmentScope, RunnerId,
};

use crate::home::{self, LocalRunnerHome, RunnerHome, RunnerToml, host_id, private_directory};
use crate::{Failure, Result};

/// How long `connect` waits for a daemon it started to listen.
pub const START_WAIT: Duration = Duration::from_secs(10);

/// The executable a runner machine runs, and the product home it serves.
#[derive(Clone)]
pub struct Machine {
    /// The product home (`$PLAK_HOME` or `$HOME/.plak`).
    pub home: PathBuf,
    /// This build's exact triple; runner state is keyed by it.
    pub version: VersionTriple,
    /// This process's host instance, the one every bind it makes names.
    pub host_instance: String,
    /// This executable's id when it is already known, without hashing.
    pub binary_id: fn() -> Option<String>,
    /// The gate's lease clock for a runner home root; `None` in products.
    pub lease_clock: fn(&Path) -> Option<Arc<RunnerLeaseClock>>,
    /// Gate-only variables a detached daemon inherits; empty in products.
    pub daemon_environment: fn() -> Vec<(&'static str, OsString)>,
    /// The arguments that make this executable serve the machine runner.
    pub serve_arguments: &'static [&'static str],
}

impl Machine {
    /// This build's runner home.
    pub fn runner_home(&self) -> RunnerHome {
        RunnerHome::of(&self.home, &self.version)
    }

    /// This build's home-local runner home.
    pub fn local_home(&self) -> LocalRunnerHome {
        LocalRunnerHome::of(&self.home, &self.version)
    }

    /// This process's bind as `host_id`. Its `host_instance` names this
    /// process for its life, so every connection it makes to a runner binds
    /// with it, one per runner: a second bind of an instance ends its older
    /// connection (spec 01 §8.4).
    pub fn bind(&self, host_id: String, inspect: bool) -> Bind {
        Bind {
            host_id,
            host_instance: self.host_instance.clone(),
            version: self.version.clone(),
            inspect,
        }
    }

    fn identity(&self, runner_id: String) -> Result<RunnerIdentity> {
        Ok(RunnerIdentity {
            runner_id: RunnerId::new(runner_id)
                .map_err(|error| Failure::new(format!("runner id: {error}")))?,
            version: self.version.clone(),
            boot_id: boot_id(),
            binary_id: (self.binary_id)(),
        })
    }
}

/// `runner serve`: the daemon, in the foreground, until it is idle.
pub async fn serve(machine: &Machine) -> Result<()> {
    let home = machine.runner_home();
    // Before anything is written for the daemon: a path the platform cannot
    // bind leaves nothing behind.
    let socket = checked_socket(&home)?;
    let config = home.config()?;
    let Some(first) = config.roots.first() else {
        return Err(Failure::new(format!(
            "{} lists no roots; a runner serves only workspaces under its roots",
            home.config_path().display()
        )));
    };
    private_directory(home.root())?;
    home.prepare_build()?;
    let excluded = machine.home.clone();
    refuse_unsafe_roots(&home, &config, &excluded)?;
    if !home::admitted_workspace(&config.roots, &excluded, first) {
        return Err(Failure::new(format!(
            "runner root {} cannot be served: it does not resolve to a directory under the runner's roots",
            first.display()
        )));
    }
    let scope = ExecutionEnvironmentScope::Run(
        plakous::model::RunId::try_from(uuid::Uuid::new_v4())
            .map_err(|error| Failure::new(error.to_string()))?,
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
    let protected_state = plakd_accounts::application_state_home()
        .map_err(Failure::new)?
        .join(plakd_accounts::APPLICATION);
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
    .map_err(|error| Failure::new(format!("runner workspace policy: {error:?}")))?;
    let probe_paths =
        Arc::new(move |candidate: &Path| home::admitted_probe_path(&roots, &excluded, candidate));
    let hosts = host_allowlist(home.clone());
    let floors = FileOwnerFloors::open(home.floors_path())
        .map_err(|error| Failure::new(error.to_string()))?;
    let service = RunnerService::with_options(
        environment,
        machine.identity(home.runner_id()?)?,
        RunnerOptions {
            operator_workspace: Some(crate::operator::workspace(
                &machine.home,
                Some(config.roots.iter().chain(&config.copies).cloned().collect()),
            )?),
            lease_clock: (machine.lease_clock)(home.root()),
            machine_id: plakous::runner::machine_id().ok(),
            workspace_catalog: Some(Arc::new(workspace_catalog)),
            changes_git_enabled: true,
            limits: RunnerLimits::default(),
            workspaces: Some(workspaces),
            extension: Some(extension),
            hosts: Some(hosts),
            probe_paths: Some(probe_paths),
            local_host: Some(host_id(&machine.home)?),
            secrets: Some(Arc::new(runner_secret(machine.home.clone()))),
            floors: Some(Arc::new(floors)),
            path: crate::environment::inherited_path(),
            home: crate::environment::inherited_home(),
            home_local: None,
        },
    )
    .map_err(|error| Failure::new(format!("the runner did not start: {error}")))?;
    match daemon::serve_socket_with_retention(
        service,
        &socket,
        &home.build_directory(),
        config.idle_exit(),
    )
    .await
    {
        // One daemon per user and build is enough.
        Ok(()) | Err(daemon::DaemonError::AlreadyServing(_)) => Ok(()),
        Err(error) => Err(Failure::new(error.to_string())),
    }
}

fn host_allowlist(home: RunnerHome) -> Arc<dyn Fn(&str) -> bool + Send + Sync> {
    Arc::new(move |host_id| {
        // Pairings made while the daemon runs take effect at the next bind.
        home.config()
            .is_ok_and(|config| config.hosts.iter().any(|allowed| allowed == host_id))
    })
}

/// The environment a runner serves `root` with when a request names no
/// workspace.
pub fn initial_environment(
    scope: ExecutionEnvironmentScope,
    root: &Path,
) -> Result<ExecutionEnvironment> {
    host_environment(scope, root, root)
        .map_err(|error| Failure::new(format!("runner root {}: {error}", root.display())))
}

/// A host environment that knows Plak's own names: its backend protects
/// `PLAK_HOME`, `~/.plak` and the `plak` state directory from repository
/// commands and prefixes its temporary entries `.plak-`.
fn host_environment(
    scope: ExecutionEnvironmentScope,
    root: &Path,
    cwd: &Path,
) -> std::result::Result<ExecutionEnvironment, plakous::tools::ExecutionEnvironmentError> {
    let paths = plakous::tools::ProductPaths::for_application(plakd_accounts::APPLICATION)?;
    Ok(
        ExecutionEnvironment::host(scope, root, cwd, ExecutionEnvironmentConfig::default())?
            .with_product_paths(paths),
    )
}

fn admitted_environment(
    scope: ExecutionEnvironmentScope,
    roots: &[PathBuf],
    excluded: &Path,
    protected_state: &Path,
    root: &Path,
    cwd: &Path,
) -> std::result::Result<ExecutionEnvironment, plakous::tools::ExecutionEnvironmentError> {
    if !home::admitted_workspace(roots, excluded, root)
        || home::overlaps_home(root, protected_state)
    {
        return Err(plakous::tools::runner::workspace_refusal());
    }
    host_environment(scope, root, cwd)
}

/// `runner serve --local`: the product home's home-local runner (spec 01
/// §8.4), in the foreground, until it is idle. It serves this home's exact
/// build socket and only this home's host, carries only process sessions,
/// and starts each process in the context its host sends; it serves any
/// workspace outside the product home, as the local runner does.
pub async fn serve_local(machine: &Machine) -> Result<()> {
    let home = machine.local_home();
    let socket = checked_local_socket(&home)?;
    home.prepare_build(&machine.home)?;
    let empty = home.empty_directory();
    home::private_below(&machine.home, &empty)?;
    let scope = || -> Result<ExecutionEnvironmentScope> {
        Ok(ExecutionEnvironmentScope::Run(
            plakous::model::RunId::try_from(uuid::Uuid::new_v4())
                .map_err(|error| Failure::new(error.to_string()))?,
        ))
    };
    let environment = host_environment(scope()?, &empty, &empty)
        .map_err(|error| Failure::new(format!("{}: {error}", empty.display())))?;
    let workspace_scope = scope()?;
    let excluded = machine.home.clone();
    let workspaces = Arc::new(move |root: &Path, cwd: &Path| {
        if !root.is_absolute() || home::overlaps_home(root, &excluded) {
            return Err(plakous::tools::runner::workspace_refusal());
        }
        host_environment(workspace_scope, root, cwd)
    });
    let floors = FileOwnerFloors::open(home.floors_path())
        .map_err(|error| Failure::new(error.to_string()))?;
    let host = host_id(&machine.home)?;
    let service = RunnerService::with_options(
        environment,
        machine.identity(home.runner_id()?)?,
        RunnerOptions {
            lease_clock: (machine.lease_clock)(home.root()),
            machine_id: plakous::runner::machine_id().ok(),
            workspace_catalog: None,
            operator_workspace: Some(crate::operator::workspace(&machine.home, None)?),
            workspaces: Some(workspaces),
            local_host: Some(host.clone()),
            floors: Some(Arc::new(floors)),
            home_local: Some(host),
            ..RunnerOptions::default()
        },
    )
    .map_err(|error| Failure::new(format!("the home-local runner did not start: {error}")))?;
    let idle = RunnerToml::default().idle_exit();
    let retention = home.retention_directory();
    home::private_below(&machine.home, retention)?;
    match daemon::serve_socket_with_retention(service, &socket, retention, idle).await {
        Ok(()) => Ok(()),
        Err(daemon::DaemonError::AlreadyServing(_)) => {
            eprintln!("runner: the local socket lock is still held");
            Ok(())
        }
        Err(error) => Err(Failure::new(error.to_string())),
    }
}

/// Refuses a root or copies root that is relative, or lies inside or
/// around the product home: it would hand a host this machine's own files,
/// the runner's allowlist and floors, and every secret and credential the
/// home holds.
fn refuse_unsafe_roots(home: &RunnerHome, config: &RunnerToml, excluded: &Path) -> Result<()> {
    for root in config.roots.iter().chain(&config.copies) {
        if !root.is_absolute() {
            return Err(Failure::new(format!(
                "{}: {} is not an absolute path",
                home.config_path().display(),
                root.display()
            )));
        }
        if home::overlaps_home(root, excluded) {
            return Err(Failure::new(format!(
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
        return Err(Failure::new(format!(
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
    config: &RunnerToml,
    excluded: PathBuf,
) -> Arc<dyn plakous::tools::runner::RunnerExtension> {
    let roots: Vec<_> = config.roots.iter().chain(&config.copies).cloned().collect();
    let admits: Arc<dyn Fn(&Path) -> bool + Send + Sync> =
        Arc::new(move |candidate: &Path| home::admitted_probe_path(&roots, &excluded, candidate));
    let vcs = crate::remote_vcs::vcs_runner_extension(admits.clone(), config.copies.clone());
    crate::runner_reader::runner_extension(vcs, admits, plakd_accounts::user_home())
}

/// This build's daemon socket in `home`, refused by name when the platform
/// cannot bind or connect to it or to the build's retention endpoint.
pub fn checked_socket(home: &RunnerHome) -> Result<PathBuf> {
    let socket = home.run_directory().join("s.sock");
    for path in [
        &socket,
        &daemon::retention_socket_path(&home.build_directory()),
    ] {
        daemon::check_socket_path(path).map_err(|error| Failure::new(error.to_string()))?;
    }
    Ok(socket)
}

/// The home-local runner's socket, refused by name like [`checked_socket`].
pub fn checked_local_socket(home: &LocalRunnerHome) -> Result<PathBuf> {
    let socket = home.socket_path();
    for path in [
        &socket,
        &daemon::retention_socket_path(home.retention_directory()),
    ] {
        daemon::check_socket_path(path).map_err(|error| Failure::new(error.to_string()))?;
    }
    Ok(socket)
}

/// How the daemon reads a runner secret a service names: from this home's
/// runner shelf (`runner secret set`), never its named secrets.
fn runner_secret(
    home: PathBuf,
) -> impl Fn(&str) -> std::result::Result<Option<String>, String> + Send + Sync + 'static {
    move |name| {
        crate::private_read::read_runner_secret(&home, name)
            .map(|secret| secret.map(|secret| secret.expose_secret().to_owned()))
    }
}

/// `runner connect --stdio`: bridges stdin and stdout to the daemon,
/// starting it detached when none answers unless the caller forbids startup.
pub async fn connect(machine: &Machine, no_start: bool) -> Result<()> {
    let home = machine.runner_home();
    let socket = checked_socket(&home)?;
    let config = home.config()?;
    let start = || {
        if no_start {
            return Err(std::io::Error::other("the runner must already be serving"));
        }
        start_daemon(machine, &home, &config, false)
    };
    daemon::bridge_stdio(&socket, start, START_WAIT)
        .await
        .map_err(|error| Failure::new(format!("the runner link failed: {error}")))
}

/// Starts this executable's runner serve detached, in its own process
/// group, with a cleared environment: `PATH` and `HOME` from `runner.toml`
/// (a login shell answers a missing `PATH`), and this product home.
pub(crate) fn start_daemon(
    machine: &Machine,
    home: &RunnerHome,
    config: &RunnerToml,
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
        .args(machine.serve_arguments)
        .env_clear()
        .env("PATH", path)
        .env("HOME", user_home)
        .env("PLAK_HOME", &machine.home)
        .envs((machine.daemon_environment)())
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
    let mut manager = managed_edge_command(home, daemon);
    let mut child = manager.spawn().inspect_err(|error| {
        eprintln!(
            "runner edge: failed to spawn user service manager {}: {error}",
            manager.as_std().get_program().to_string_lossy()
        );
    })?;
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

/// System locations for `systemd-run` across FHS Linux and NixOS.
const SYSTEMD_RUN_CANDIDATES: &[&str] = &[
    "/usr/bin/systemd-run",
    "/run/current-system/sw/bin/systemd-run",
    "/bin/systemd-run",
];

fn systemd_run_program() -> PathBuf {
    let candidates: Vec<&Path> = SYSTEMD_RUN_CANDIDATES.iter().map(Path::new).collect();
    let path = crate::environment::inherited_path();
    resolve_systemd_run_in(&candidates, path.as_deref().map(std::ffi::OsStr::new))
}

fn resolve_systemd_run_in(candidates: &[&Path], path: Option<&std::ffi::OsStr>) -> PathBuf {
    for candidate in candidates {
        if candidate.is_file() {
            return (*candidate).to_path_buf();
        }
    }
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join("systemd-run");
            if candidate.is_file() {
                return candidate;
            }
        }
    }
    PathBuf::from("/usr/bin/systemd-run")
}

fn managed_edge_command(
    home: &RunnerHome,
    daemon: &std::process::Command,
) -> tokio::process::Command {
    use sha2::{Digest as _, Sha256};
    let hash = Sha256::digest(home.build_directory().as_os_str().as_encoded_bytes());
    let unit = format!("plak-edge-runner-{}", crate::edge::hex_digest(&hash[..16]));
    // A separate transient service, not a process group in the uplink unit.
    // An unavailable manager is not permission to start in the uplink cgroup.
    let mut manager = tokio::process::Command::new(systemd_run_program());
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
pub fn login_shell_path() -> Option<String> {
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

/// `runner allow <host-id>`: pairs a host with this machine's runner.
pub fn allow(
    machine: &Machine,
    host_id: &str,
    edge_key: Option<&str>,
    stdout: &mut dyn std::io::Write,
) -> Result<()> {
    let added = machine.runner_home().allow(host_id, edge_key)?;
    let line = if added {
        format!("host {host_id} may use this runner")
    } else {
        format!("host {host_id} was already paired")
    };
    writeln!(stdout, "{line}").map_err(|_| Failure::new("stdout failed"))
}

/// `runner ps`: the lines and jobs this machine's daemon holds, for every
/// host.
pub async fn ps(machine: &Machine, stdout: &mut dyn std::io::Write) -> Result<()> {
    let Some(lines) = held_lines(machine).await? else {
        writeln!(stdout, "no runner is running").map_err(|_| Failure::new("stdout failed"))?;
        return Ok(());
    };
    render_lines(&lines, stdout)
}

/// The lines this machine's daemon holds for every host, or none when no
/// daemon runs.
pub async fn held_lines(machine: &Machine) -> Result<Option<Vec<LineStatus>>> {
    let socket = checked_socket(&machine.runner_home())?;
    let Ok(stream) = tokio::net::UnixStream::connect(&socket).await else {
        return Ok(None);
    };
    let bind = machine.bind(host_id(&machine.home)?, true);
    let (client, _) = RunnerClient::connect(stream, bind, ClientWindows::default())
        .await
        .map_err(|error| Failure::new(format!("the runner: {error}")))?;
    client
        .lines()
        .await
        .map(Some)
        .map_err(|error| Failure::new(format!("the runner: {error:?}")))
}

/// One line per line a runner holds, with its host and job count.
pub fn render_lines(lines: &[LineStatus], stdout: &mut dyn std::io::Write) -> Result<()> {
    use std::fmt::Write as _;
    let mut text = String::new();
    if lines.is_empty() {
        text.push_str("no lines\n");
    }
    for line in lines {
        let jobs = line.jobs["jobs"].as_array().map_or(0, Vec::len);
        let held = if line.adopted { "held" } else { "orphaned" };
        let plural = if jobs == 1 { "" } else { "s" };
        let _ = writeln!(
            text,
            "host {} line {} {held} {jobs} job{plural}",
            line.host_id, line.line
        );
    }
    stdout
        .write_all(text.as_bytes())
        .map_err(|_| Failure::new("stdout failed"))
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
mod tests;
