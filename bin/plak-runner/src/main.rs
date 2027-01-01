//! `plak-runner`: a standalone runner machine (spec 01 §8.4). It serves the
//! native runner daemon, bridges a host's ssh to it, and keeps the outbound
//! edge uplink; it holds no provider credential and runs no model.
//!
//! `plak-runner runner <verb>` is accepted as well as `plak-runner <verb>`.
//! Every build of one runner protocol shares the runner home and one daemon.

use std::ffi::OsString;
use std::io::Write as _;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{ArgAction, Parser, Subcommand};
use plakd_runner::machine::{self, Machine};
use plakous::runner::protocol::VersionTriple;

/// The source revision this build was made from, as the build recipe set
/// `PLAK_SOURCE_REVISION`; `unknown` otherwise. It is evidence: a runner
/// binds any host of its own protocol.
const SOURCE_REVISION: &str = match option_env!("PLAK_SOURCE_REVISION") {
    Some(revision) => revision,
    None => "unknown",
};

const FLAVOR: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};

const MIN_DAEMON_WORKER_THREADS: usize = 2;
const MAX_DAEMON_WORKER_THREADS: usize = 8;
const FALLBACK_DAEMON_WORKER_THREADS: usize = 4;
const MAX_EXPLICIT_WORKER_THREADS: usize = 1_024;

#[derive(Debug, Parser)]
#[command(name = "plak-runner", version, about = "Plak runner machine")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Serve this machine's runner daemon in the foreground until it is idle
    /// or SIGTERM or Ctrl-C stops it and its jobs.
    Serve,
    /// Bridge to the daemon (`--stdio`, what a host's ssh runs) or run the
    /// outbound edge uplink (`--edge`).
    Connect {
        #[arg(long, action = ArgAction::SetTrue, conflicts_with = "edge", required_unless_present = "edge")]
        stdio: bool,
        #[arg(long, action = ArgAction::SetTrue)]
        edge: bool,
        #[arg(long, hide = true, conflicts_with = "edge")]
        no_start: bool,
        /// Run one named edge from `[edges.<name>]`.
        #[arg(long, requires = "edge", conflicts_with_all = ["stdio", "all"])]
        name: Option<String>,
        /// Run all configured edges concurrently in one supervisor process.
        #[arg(long, action = ArgAction::SetTrue, requires = "edge", conflicts_with_all = ["stdio", "name"])]
        all: bool,
    },
    /// Pair a host with this machine's runner.
    Allow {
        host_id: String,
        /// Pin the host's edge public key for this home id.
        #[arg(long)]
        edge_key: Option<String>,
        /// Named edge in `[edges.<name>]` when pinning `--edge-key`.
        #[arg(long, requires = "edge_key")]
        name: Option<String>,
    },
    /// Show public machine and edge identity without creating either.
    Identity {
        #[arg(long)]
        key_file: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Configure an outbound relay, create or reuse a key and pin the host.
    InitEdge(EdgeArgs),
    /// Generate or display an endpoint's edge public key.
    EdgeKey {
        #[command(subcommand)]
        action: EdgeKeyAction,
    },
    /// Configure or serve the optional direct read-only telemetry listener (mTLS 1.3).
    Telemetry {
        #[command(subcommand)]
        action: TelemetryAction,
    },
    /// The lines and jobs this machine's daemon holds.
    Ps,
    /// Stop this machine's runner daemon of every protocol, with its jobs.
    Stop,
    /// This runner home, its build, its edge uplink and its daemon.
    Status,
}

#[derive(Debug, clap::Args)]
struct EdgeArgs {
    #[arg(long)]
    home_id: String,
    #[arg(long)]
    host_key: String,
    /// Exact relay URL with this machine's fingerprint.
    #[arg(
        long,
        conflicts_with = "url_template",
        required_unless_present = "url_template"
    )]
    url: Option<String>,
    /// Relay URL containing the literal {fingerprint} placeholder.
    #[arg(long)]
    url_template: Option<String>,
    /// Existing private relay credential file (0600, parent 0700).
    #[arg(long)]
    token_file: PathBuf,
    /// Defaults to `$PLAK_HOME/edge/runner.key` (or `$PLAK_HOME/edge/<name>.key` with `--name`).
    #[arg(long)]
    key_file: Option<PathBuf>,
    /// Rotate the key instead of reusing it.
    #[arg(long)]
    replace_key: bool,
    /// Add an allowed workspace root (repeatable).
    #[arg(long)]
    root: Vec<PathBuf>,
    /// Named edge table (`[edges.<name>]`). Omit to configure singular `[edge]`.
    #[arg(long)]
    name: Option<String>,
    /// Machine alias for the pairing command (defaults to `--name` when valid, else `runner`).
    #[arg(long)]
    runner_name: Option<String>,
    /// Update an existing `[edge]` or `[edges.<name>]` section.
    #[arg(long)]
    force: bool,
    #[arg(long)]
    json: bool,
}

impl EdgeArgs {
    fn options(self) -> plakd_runner::Result<plakd_runner::edge::InitEdge> {
        let url = match (self.url, self.url_template) {
            (Some(url), None) if !url.contains("{fingerprint}") => url,
            (None, Some(template)) if template.contains("{fingerprint}") => template,
            _ => {
                return Err(plakd_runner::Failure::new(
                    "use --url with an exact URL or --url-template with {fingerprint}",
                ));
            }
        };
        Ok(plakd_runner::edge::InitEdge {
            home_id: self.home_id,
            host_key: self.host_key,
            url,
            token_file: self.token_file,
            key_file: self.key_file,
            replace_key: self.replace_key,
            roots: self.root,
            edge_name: self.name,
            runner_name: self.runner_name,
            force: self.force,
        })
    }
}

#[derive(Debug, Subcommand)]
enum EdgeKeyAction {
    /// Exclusively create a private endpoint key and print its public key.
    Generate {
        file: PathBuf,
        /// Atomically replace an existing safe key file.
        #[arg(long)]
        replace: bool,
    },
    /// Print only the public key of an existing pair.
    Public { file: PathBuf },
}

#[derive(Debug, Subcommand)]
enum TelemetryAction {
    /// Configure `[telemetry]` in `runner.toml` with a dedicated `0600` keypair.
    Init {
        /// Bind `ip:port` (loopback or Tailscale; RFC 1918/ULA with `--allow-lan`).
        #[arg(long)]
        listen: String,
        /// Allow RFC 1918 / IPv6 ULA private LAN bind addresses.
        #[arg(long)]
        allow_lan: bool,
        /// Dedicated telemetry private key path (defaults to `$PLAK_HOME/telemetry/runner.key`).
        #[arg(long)]
        key_file: Option<PathBuf>,
        /// Authorized read-only client Ed25519 public key (repeatable, required).
        #[arg(long = "client-key", required = true)]
        client_keys: Vec<String>,
        /// Omit process lists from direct telemetry snapshots.
        #[arg(long)]
        no_processes: bool,
        /// Rotate the telemetry key instead of reusing it.
        #[arg(long)]
        replace_key: bool,
        /// Update an existing `[telemetry]` section in `runner.toml`.
        #[arg(long)]
        force: bool,
        #[arg(long)]
        json: bool,
    },
    /// Serve the configured `[telemetry]` direct read-only mTLS 1.3 listener in the foreground.
    Serve,
}

fn main() -> ExitCode {
    let cli = Cli::parse_from(arguments(std::env::args_os()));
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => {
            eprintln!("plak-runner: {failure}");
            ExitCode::FAILURE
        }
    }
}

/// The command line with the `runner` group word dropped, so a host may
/// dial `<command> runner connect --stdio`.
fn arguments(arguments: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut arguments: Vec<_> = arguments.into_iter().collect();
    if arguments.get(1).is_some_and(|word| word == "runner") {
        arguments.remove(1);
    }
    arguments
}

fn machine() -> plakd_runner::Result<Machine> {
    Ok(Machine {
        home: plakd_runner::product_home().map_err(plakd_runner::Failure::new)?,
        version: VersionTriple::current(SOURCE_REVISION, FLAVOR),
        host_instance: uuid::Uuid::new_v4().to_string(),
    })
}

fn run(command: Command) -> plakd_runner::Result<()> {
    let mut stdout = std::io::stdout();
    if let Command::EdgeKey { action } = command {
        return match action {
            EdgeKeyAction::Generate { file, replace } => {
                plakd_runner::edge::key_command(&file, Some(replace), &mut stdout)
            }
            EdgeKeyAction::Public { file } => {
                plakd_runner::edge::key_command(&file, None, &mut stdout)
            }
        };
    }
    let machine = machine()?;
    if let Command::Allow {
        host_id,
        edge_key,
        name,
    } = &command
    {
        return machine::allow_edge(
            &machine,
            host_id,
            edge_key.as_deref(),
            name.as_deref(),
            &mut stdout,
        );
    }
    let (json, report) = match command {
        Command::Identity { key_file, json } => {
            (json, plakd_runner::edge::identity(&machine, key_file)?)
        }
        Command::InitEdge(args) => (
            args.json,
            plakd_runner::edge::init_edge(&machine, &args.options()?)?,
        ),
        Command::Telemetry {
            action:
                TelemetryAction::Init {
                    listen,
                    allow_lan,
                    key_file,
                    client_keys,
                    no_processes,
                    replace_key,
                    force,
                    json,
                },
        } => {
            let result = plakd_runner::telemetry::init_telemetry(
                &machine.runner_home(),
                &plakd_runner::telemetry::InitTelemetry {
                    listen,
                    allow_lan,
                    key_file,
                    authorized_clients: client_keys,
                    include_processes: !no_processes,
                    replace_key,
                    force,
                },
            )?;
            let out = if json {
                result.to_json_string()
            } else {
                format!(
                    "runner_id {}\nlisten {}\nkey_file {}\npublic_key {}",
                    result.runner_id,
                    result.listen,
                    result.key_file.display(),
                    result.public_key
                )
            };
            return writeln!(stdout, "{out}")
                .map_err(|_| plakd_runner::Failure::new("stdout failed"));
        }
        other => return run_daemon(&other, &machine, stdout),
    };
    let text = if json {
        report.to_string()
    } else {
        let mut lines = Vec::new();
        for field in [
            "edge",
            "relay",
            "fingerprint",
            "runner_id",
            "protocol",
            "runner_key",
        ] {
            if let Some(value) = report.get(field) {
                let text = value
                    .as_str()
                    .map_or_else(|| value.to_string(), str::to_owned);
                lines.push(format!("{field} {text}"));
            }
        }
        if let Some(edges) = report.get("edges").and_then(|value| value.as_array()) {
            for edge in edges {
                let host = edge["relay_host"].as_str().unwrap_or("unknown");
                let state = edge["status"].as_str().unwrap_or("unknown");
                if let Some(name) = edge["name"].as_str() {
                    lines.push(format!("edge {name} {host} ({state})"));
                } else {
                    lines.push(format!("edge {host} ({state})"));
                }
            }
        }
        if let Some(command) = report["pair_command"].as_str() {
            lines.push(command.to_owned());
        }
        lines.join("\n")
    };
    writeln!(stdout, "{text}").map_err(|_| plakd_runner::Failure::new("stdout failed"))
}

fn resolve_daemon_worker_threads(
    env_val: Option<&str>,
    parallelism: Option<usize>,
) -> (usize, Option<String>) {
    let default = parallelism.map_or(FALLBACK_DAEMON_WORKER_THREADS, |n| {
        n.clamp(MIN_DAEMON_WORKER_THREADS, MAX_DAEMON_WORKER_THREADS)
    });
    let Some(raw) = env_val else {
        return (default, None);
    };
    match raw.trim().parse::<usize>() {
        Ok(n) if n > 0 => {
            if n > MAX_EXPLICIT_WORKER_THREADS {
                (
                    MAX_EXPLICIT_WORKER_THREADS,
                    Some(format!(
                        "clamping TOKIO_WORKER_THREADS={n} to {MAX_EXPLICIT_WORKER_THREADS}"
                    )),
                )
            } else {
                (n, None)
            }
        }
        _ => (
            default,
            Some(format!(
                "ignoring invalid TOKIO_WORKER_THREADS={raw:?}; using default {default}"
            )),
        ),
    }
}

fn daemon_worker_threads() -> usize {
    let parallelism = std::thread::available_parallelism()
        .ok()
        .map(NonZeroUsize::get);
    let (threads, warning) = match plakd_runner::tokio_worker_threads() {
        Some(value) => {
            if let Ok(text) = value.into_string() {
                resolve_daemon_worker_threads(Some(&text), parallelism)
            } else {
                let (default, _) = resolve_daemon_worker_threads(None, parallelism);
                (
                    default,
                    Some(format!(
                        "ignoring non-UTF-8 TOKIO_WORKER_THREADS; using default {default}"
                    )),
                )
            }
        }
        None => resolve_daemon_worker_threads(None, parallelism),
    };
    if let Some(warning) = warning {
        eprintln!("plak-runner: {warning}");
    }
    threads
}

fn run_daemon(
    command: &Command,
    machine: &Machine,
    mut stdout: std::io::Stdout,
) -> plakd_runner::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(daemon_worker_threads())
        .enable_all()
        .thread_name("plak-runner")
        .build()
        .map_err(|error| {
            plakd_runner::Failure::new(format!("the runner runtime did not start: {error}"))
        })?;
    match command {
        Command::Serve => {
            let served = runtime.block_on(machine::serve(machine));
            // A stop's cleanup cut short at its bound may leave a job stop
            // in a blocking task; the daemon exits without it.
            runtime.shutdown_background();
            served
        }
        Command::Connect {
            edge: true,
            name,
            all,
            ..
        } => {
            let selection = match (name, *all) {
                (Some(name), false) => plakd_runner::edge::EdgeSelection::Named(name.clone()),
                (None, true) => plakd_runner::edge::EdgeSelection::All,
                (None, false) => plakd_runner::edge::EdgeSelection::Default,
                (Some(_), true) => unreachable!("clap rejects --name with --all"),
            };
            let result = runtime.block_on(plakd_runner::edge::uplink_selected(machine, selection));
            runtime.shutdown_background();
            result
        }
        Command::Connect { no_start, .. } => {
            let bridged = runtime.block_on(machine::connect(machine, *no_start));
            // The bridge's stdin copy may still sit in a blocking read of the
            // host's input; waiting for it would keep stdout open after the
            // daemon closed, so the host would not see the link end.
            runtime.shutdown_background();
            bridged
        }
        Command::Ps => runtime.block_on(machine::ps(machine, &mut stdout)),
        Command::Stop => machine::stop(machine, &mut stdout),
        Command::Status => runtime.block_on(status(machine, &mut stdout)),
        Command::Telemetry {
            action: TelemetryAction::Serve,
        } => {
            let result = runtime.block_on(plakd_runner::telemetry::serve_standalone(machine));
            runtime.shutdown_background();
            result
        }
        Command::Allow { .. }
        | Command::EdgeKey { .. }
        | Command::Identity { .. }
        | Command::InitEdge(_)
        | Command::Telemetry { .. } => Ok(()),
    }
}

/// `plak-runner status`: where this runner keeps its state, which build
/// keys it, whether an edge uplink is configured, and what the daemon holds.
async fn status(machine: &Machine, stdout: &mut dyn std::io::Write) -> plakd_runner::Result<()> {
    installed_status(machine, stdout)?;
    let Some((version, lines)) = machine::inspect(machine).await? else {
        return writeln!(stdout, "no runner is running")
            .map_err(|_| plakd_runner::Failure::new("stdout failed"));
    };
    serving_status(&version, stdout)?;
    machine::render_lines(&lines, stdout)
}

fn installed_status(
    machine: &Machine,
    stdout: &mut dyn std::io::Write,
) -> plakd_runner::Result<()> {
    use std::fmt::Write as _;
    let home = machine.runner_home();
    let config = home.config()?;
    let edges = plakd_runner::edge::edge_statuses(&home)?;
    let mut text = format!(
        "home {}\ninstalled version {} {} protocol {}\nconfig {} ({} roots, {} hosts)\n",
        machine.home.display(),
        machine.version.source_revision,
        machine.version.flavor,
        machine.version.protocol,
        home.config_path().display(),
        config.roots.len(),
        config.hosts.len(),
    );
    match edges.as_slice() {
        [] => text.push_str("edge not configured\n"),
        [only] if only.name.is_none() => {
            let _ = writeln!(
                text,
                "edge {} (host {}, {})",
                only.relay_url,
                only.relay_host,
                only.state_label()
            );
        }
        named => {
            let _ = writeln!(text, "edges ({})", named.len());
            for edge in named {
                let name = edge.name.as_deref().unwrap_or("default");
                let _ = writeln!(
                    text,
                    "  {name} {} (host {}, {})",
                    edge.relay_url,
                    edge.relay_host,
                    edge.state_label()
                );
            }
        }
    }
    stdout
        .write_all(text.as_bytes())
        .map_err(|_| plakd_runner::Failure::new("stdout failed"))
}

fn serving_status(
    version: &VersionTriple,
    stdout: &mut dyn std::io::Write,
) -> plakd_runner::Result<()> {
    writeln!(
        stdout,
        "serving version {} {} protocol {}",
        version.source_revision, version.flavor, version.protocol
    )
    .map_err(|_| plakd_runner::Failure::new("stdout failed"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn status_distinguishes_installed_and_serving_versions() {
        let temp = tempfile::tempdir().unwrap();
        let machine = Machine {
            home: temp.path().to_owned(),
            version: VersionTriple::current("new", "release"),
            host_instance: String::new(),
        };
        let mut output = Vec::new();
        installed_status(&machine, &mut output).unwrap();
        serving_status(&VersionTriple::current("old", "debug"), &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        for prefix in [
            "installed version new release protocol ",
            "serving version old debug protocol ",
        ] {
            assert!(text.lines().any(|line| line.starts_with(prefix)), "{text}");
        }
    }

    fn parse(words: &[&str]) -> Command {
        let words = std::iter::once("plak-runner")
            .chain(words.iter().copied())
            .map(OsString::from);
        Cli::try_parse_from(arguments(words))
            .map(|cli| cli.command)
            .unwrap()
    }

    /// A host dials `<command> runner connect --stdio [--no-start]` and pairs
    /// with `<command> runner allow <id>`; both reach the same verbs here.
    #[test]
    fn plakd_runner_command_lines_parse_with_and_without_the_group_word() {
        for prefix in [&[][..], &["runner"][..]] {
            let with = |rest: &[&str]| parse(&[prefix, rest].concat());
            assert!(matches!(
                with(&["connect", "--stdio", "--no-start"]),
                Command::Connect {
                    stdio: true,
                    edge: false,
                    no_start: true,
                    name: None,
                    all: false,
                }
            ));
            assert!(matches!(
                with(&["connect", "--edge"]),
                Command::Connect {
                    stdio: false,
                    edge: true,
                    no_start: false,
                    name: None,
                    all: false,
                }
            ));
            assert!(matches!(
                with(&["connect", "--edge", "--all"]),
                Command::Connect {
                    stdio: false,
                    edge: true,
                    no_start: false,
                    name: None,
                    all: true,
                }
            ));
            assert!(matches!(
                with(&["connect", "--edge", "--name", "prod"]),
                Command::Connect {
                    stdio: false,
                    edge: true,
                    no_start: false,
                    name: Some(ref n),
                    all: false,
                } if n == "prod"
            ));
            assert!(matches!(with(&["serve"]), Command::Serve));
            assert!(matches!(
                with(&[
                    "allow",
                    "00000000-0000-4000-8000-000000000001",
                    "--edge-key",
                    "k",
                    "--name",
                    "prod",
                ]),
                Command::Allow {
                    edge_key: Some(_),
                    name: Some(ref n),
                    ..
                } if n == "prod"
            ));
        }
    }

    #[test]
    fn rejects_local_daemons_and_invalid_transport_combinations() {
        for words in [
            &["serve", "--local"][..],
            &["connect", "--stdio", "--local"],
            &["connect"],
            &["connect", "--stdio", "--edge"],
            &["connect", "--edge", "--no-start"],
            &["connect", "--stdio", "--all"],
            &["connect", "--stdio", "--name", "prod"],
            &["connect", "--all"],
            &["connect", "--name", "prod"],
            &["connect", "--edge", "--all", "--name", "prod"],
            &[
                "allow",
                "00000000-0000-4000-8000-000000000001",
                "--name",
                "prod",
            ],
        ] {
            let argv = std::iter::once("plak-runner")
                .chain(words.iter().copied())
                .map(OsString::from);
            assert!(Cli::try_parse_from(argv).is_err(), "{words:?}");
        }
    }

    #[test]
    fn status_reports_multiple_named_edges_without_secrets() {
        let temp = tempfile::tempdir().unwrap();
        let machine = Machine {
            home: temp.path().to_owned(),
            version: VersionTriple::current("new", "release"),
            host_instance: String::new(),
        };
        let home = machine.runner_home();
        std::fs::create_dir_all(home.root()).unwrap();
        let fp = "a".repeat(64);
        let h1 = "00000000-0000-4000-8000-000000000001";
        let h2 = "00000000-0000-4000-8000-000000000002";
        std::fs::write(
            home.config_path(),
            format!(
                "roots = ['/work']\nhosts = ['{h1}']\n\
                 [edges.prod]\nurl = 'wss://prod-relay.invalid/v1/prod/{fp}/{h1}'\nkey_file = '/k/r.key'\ntoken_file = '/k/secret-prod.tok'\n\
                 [edges.staging]\nurl = 'wss://staging-relay.invalid/v1/staging/{fp}/{h2}'\nkey_file = '/k/r.key'\ntoken_file = '/k/secret-stage.tok'\n"
            ),
        )
        .unwrap();
        let mut output = Vec::new();
        installed_status(&machine, &mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("edges (2)"), "{text}");
        assert!(
            text.contains("prod wss://prod-relay.invalid/v1/prod/"),
            "{text}"
        );
        assert!(text.contains("host prod-relay.invalid"), "{text}");
        assert!(
            text.contains("staging wss://staging-relay.invalid/v1/staging/"),
            "{text}"
        );
        assert!(text.contains("host staging-relay.invalid"), "{text}");
        assert!(!text.contains("secret-prod"), "{text}");
        assert!(!text.contains("secret-stage"), "{text}");
    }

    /// The daemon a `connect` or uplink starts is this executable's `serve`,
    /// in the same home and build state as `plakd runner serve`.
    #[test]
    fn a_started_daemon_serves_this_binary() {
        let mut machine = machine().unwrap();
        machine.home = PathBuf::from("/plak");
        assert!(matches!(
            Cli::try_parse_from(["plak-runner", machine::SERVE_ARGUMENT]),
            Ok(Cli {
                command: Command::Serve
            })
        ));
        assert!(machine.runner_home().root().starts_with("/plak/runner"));
    }

    #[test]
    fn daemon_worker_threads_defaults_and_clamps_parallelism() {
        assert_eq!(resolve_daemon_worker_threads(None, None), (4, None));
        assert_eq!(resolve_daemon_worker_threads(None, Some(1)), (2, None));
        assert_eq!(resolve_daemon_worker_threads(None, Some(2)), (2, None));
        assert_eq!(resolve_daemon_worker_threads(None, Some(6)), (6, None));
        assert_eq!(resolve_daemon_worker_threads(None, Some(8)), (8, None));
        assert_eq!(resolve_daemon_worker_threads(None, Some(64)), (8, None));
    }

    #[test]
    fn daemon_worker_threads_honors_valid_env_and_rejects_invalid_or_zero() {
        assert_eq!(resolve_daemon_worker_threads(Some("1"), Some(8)), (1, None));
        assert_eq!(
            resolve_daemon_worker_threads(Some("12"), Some(64)),
            (12, None)
        );
        assert_eq!(
            resolve_daemon_worker_threads(Some(" 4 "), Some(2)),
            (4, None)
        );

        let (clamped, clamp_warn) = resolve_daemon_worker_threads(Some("99999"), Some(8));
        assert_eq!(clamped, MAX_EXPLICIT_WORKER_THREADS);
        assert!(clamp_warn.is_some());

        for bad in ["0", "", "  ", "-2", "not-a-number"] {
            let (threads, warn) = resolve_daemon_worker_threads(Some(bad), Some(6));
            assert_eq!(threads, 6, "input={bad:?}");
            assert!(warn.is_some(), "expected warning for input={bad:?}");
        }
    }

    #[test]
    fn daemon_runtime_builds_with_resolved_worker_threads() {
        let (threads, _) = resolve_daemon_worker_threads(Some("2"), Some(64));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .thread_name("plak-runner-test")
            .build()
            .unwrap();
        assert_eq!(rt.block_on(async { 2 + 2 }), 4);
    }
}
