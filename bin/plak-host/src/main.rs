//! Foreground native actor host and local operator commands.

mod runners;
mod settings;
mod tokens;

use std::num::NonZeroUsize;
use std::path::{Path, PathBuf, absolute};
use std::process::ExitCode;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use plakd_native::backup::{
    DEFAULT_BACKUP_RETENTION, create_backup_in, restore_backup, validate_label,
};
use plakd_native::config::{DEFAULT_LISTEN, HostConfig};
use plakd_native::holder::{HostLock, HostLockError};
use plakd_native::lifecycle::{HostStartOptions, NativeHost};
use plakd_native::ops::{self, BackupReply, DoctorCheck, DrainReply, HostStatus, InitHostOptions};
use plakd_native::runner_link::RelayAuth;
use serde_json::{Value, json};
use tokio::time::timeout;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const PROBE: Duration = Duration::from_secs(5);
const MIN_SERVE_WORKER_THREADS: usize = 2;
const MAX_SERVE_WORKER_THREADS: usize = 16;
const FALLBACK_SERVE_WORKER_THREADS: usize = 4;
const MAX_EXPLICIT_WORKER_THREADS: usize = 1_024;

#[derive(Parser)]
#[command(version, about = "Plak native actor host")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Create host.toml and the private files for a new host.
    Init(Init),
    /// Run in the foreground until drain, SIGTERM or Ctrl-C.
    Serve(Config),
    /// Query the running host, or resolve configuration without contacting it.
    Status {
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        json: bool,
    },
    /// Check installation, permissions and live host health.
    Doctor {
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        json: bool,
    },
    /// Ask the host to quiesce, checkpoint and exit.
    Drain {
        #[command(flatten)]
        config: Config,
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(..=3600))]
        timeout: Option<u64>,
        /// Skip waiting for active lines.
        #[arg(long)]
        cut: bool,
    },
    /// Snapshot actor databases, never host secrets.
    Backup {
        #[command(flatten)]
        config: Config,
        #[arg(long, value_name = "DIR")]
        dest: Option<PathBuf>,
        #[arg(long, default_value = "manual")]
        label: String,
        /// Refuse to proceed if the host is running.
        #[arg(long)]
        offline: bool,
    },
    /// Restore actor databases from a verified backup snapshot while the host is stopped.
    Restore {
        /// Snapshot directory created by `plak-host backup` or pre-migration snapshots.
        snapshot: PathBuf,
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        json: bool,
    },
    /// Manage device bearer tokens.
    #[command(subcommand)]
    Token(tokens::Action),
    /// Initialize, inspect, or push Home settings over the local Unix admin socket.
    #[command(subcommand)]
    Settings(settings::Action),
    /// Invite, pair, list, or remove dynamic runners with zero host restart.
    #[command(subcommand)]
    Runner(runners::Action),
}

#[derive(Args)]
struct Init {
    #[arg(long, value_name = "DIR")]
    config_dir: Option<PathBuf>,
    #[arg(long, value_name = "DIR")]
    state_dir: Option<PathBuf>,
    #[arg(long, value_name = "ADDR", default_value = DEFAULT_LISTEN)]
    listen: String,
    #[arg(long, value_name = "ORIGIN")]
    web_origin: Option<String>,
    #[arg(long, value_name = "PATH")]
    admin_socket: Option<PathBuf>,
    #[arg(long, value_name = "URL")]
    gateway_url: Option<String>,
    #[arg(long, value_name = "DIR")]
    assets_dir: Option<PathBuf>,
    /// Seed a new Home with this UUID (auto-generated lowercase UUID v4 when omitted). Never changes an existing Home.
    #[arg(long, value_name = "UUID")]
    home_id: Option<String>,
    /// Deployment component of the runner pairing route.
    #[arg(long, value_name = "NAME")]
    deployment: Option<String>,
    /// Replace host.toml, preserving existing keys, tokens, and Home ID.
    #[arg(long)]
    force: bool,
    /// Emit machine-readable JSON output.
    #[arg(long)]
    json: bool,
}

#[derive(Args)]
struct Config {
    /// Host configuration (default: `$PLAK_HOME/host/host.toml` or `~/.plak/host/host.toml`).
    #[arg(long, value_name = "FILE")]
    config: Option<PathBuf>,
}

fn config_dir(dir: Option<PathBuf>) -> Result<PathBuf> {
    if let Some(dir) = dir {
        return Ok(dir);
    }
    let home = std::env::var_os("PLAK_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::home_dir().map(|p| p.join(".plak")))
        .ok_or("set --config-dir or PLAK_HOME")?;
    Ok(home.join("host"))
}

impl Config {
    fn path(self) -> Result<PathBuf> {
        match self.config {
            Some(path) => Ok(absolute(path)?),
            None => Ok(config_dir(None)?.join("host.toml")),
        }
    }

    fn load_with_path(self) -> Result<(PathBuf, HostConfig)> {
        let path = self.path()?;
        let config = HostConfig::load(&path)?;
        Ok((path, config))
    }

    fn load(self) -> Result<HostConfig> {
        Ok(self.load_with_path()?.1)
    }
}

fn normalize_for_compare(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let mut suffix = Vec::new();
    let mut cur = path;
    while let Some(name) = cur.file_name() {
        suffix.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            break;
        };
        if let Ok(mut canon) = std::fs::canonicalize(parent) {
            for part in suffix.into_iter().rev() {
                canon.push(part);
            }
            return canon;
        }
        cur = parent;
    }
    path.to_path_buf()
}

fn same_path_target(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    if a == b || normalize_for_compare(a) == normalize_for_compare(b) {
        return true;
    }
    if let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b))
        && ma.dev() == mb.dev()
        && ma.ino() == mb.ino()
    {
        return true;
    }
    false
}

pub(crate) fn reject_host_managed_path(
    config: &HostConfig,
    config_path: &Path,
    out: &Path,
) -> Result<()> {
    let norm_out = normalize_for_compare(out);
    let norm_state_dir = normalize_for_compare(&config.state_dir);
    if norm_out == norm_state_dir || norm_out.starts_with(&norm_state_dir) {
        return Err(format!(
            "--out path {} refuses to write inside host-managed state_dir {}",
            out.display(),
            config.state_dir.display()
        )
        .into());
    }
    let token_socket = tokens::socket(config);
    let mut protected: Vec<(&str, &Path)> = vec![
        ("host.toml", config_path),
        ("tokens_file", &config.tokens_file),
        ("cookie_key_file", &config.cookie_key_file),
        ("runner_edge_key_file", &config.runner_edge_key_file),
        ("runner_relay_token_file", &config.runner_relay_token_file),
        ("runners_file", &config.runners_file),
        ("admin_socket", &config.admin_socket),
        ("token_socket", &token_socket),
    ];
    if let Some(gw_key) = &config.gateway_key_file {
        protected.push(("gateway_key_file", gw_key));
    }
    for (label, managed) in protected {
        if same_path_target(out, managed) {
            return Err(format!(
                "--out path {} refuses to overwrite host-managed {label}",
                out.display()
            )
            .into());
        }
    }
    Ok(())
}

fn init(args: Init) -> Result<()> {
    let config_dir = absolute(config_dir(args.config_dir)?)?;
    let state_dir = absolute(args.state_dir.unwrap_or_else(|| config_dir.join("state")))?;
    let assets_dir = args.assets_dir.map(absolute).transpose()?;
    let lock = HostLock::acquire(&state_dir)?;
    let opts = InitHostOptions {
        state_dir,
        config_dir,
        web_origin: args
            .web_origin
            .unwrap_or_else(|| format!("http://{}", args.listen)),
        listen: args.listen,
        admin_socket: args.admin_socket.map(absolute).transpose()?,
        generate_relay_token: true,
        overwrite_config: args.force,
    };
    let report = ops::init_host_dir_with(
        &opts,
        args.gateway_url.as_deref(),
        assets_dir.as_deref(),
        args.deployment.as_deref(),
        Some((&lock, args.home_id.as_deref())),
    )?;
    let config = HostConfig::load(&report.config_path)?;
    let home_id = report.home_id.ok_or("init did not produce a Home UUID")?;
    if args.json {
        let mut payload = json!({
            "config": report.config_path,
            "state_dir": config.state_dir,
            "admin_socket": config.admin_socket,
            "home_id": home_id,
            "edge_public_key": report.runner_edge_public_key,
            "runner_edge_public_key": report.runner_edge_public_key,
        });
        if let Some(name) = args.deployment {
            payload["deployment"] = json!(name);
            payload["runner_route"] = json!(format!("/v1/{name}/<machine>/{home_id}"));
        }
        println!("{payload}");
    } else {
        println!("config: {}", report.config_path.display());
        println!("state_dir: {}", config.state_dir.display());
        println!("admin_socket: {}", config.admin_socket.display());
        println!("home_id: {home_id}");
        println!("runner_edge_public_key: {}", report.runner_edge_public_key);
        if let Some(name) = args.deployment {
            println!("runner route: /v1/{name}/<machine>/{home_id}");
        }
    }
    Ok(())
}

async fn admin(config: &HostConfig, path: &str, body: Option<Value>) -> Result<Vec<u8>> {
    let method = if body.is_some() { "POST" } else { "GET" };
    let data = body.as_ref().map(serde_json::to_vec).transpose()?;
    let response =
        ops::unix_admin_request(&config.admin_socket, method, path, &[], data.as_deref()).await?;
    if response.status != 200 {
        return Err(format!("{path}: HTTP {}", response.status).into());
    }
    Ok(response.body)
}

async fn status(config: &HostConfig) -> Result<HostStatus> {
    let body = timeout(PROBE, admin(config, "/_host/status", None)).await??;
    Ok(serde_json::from_slice(&body)?)
}

fn show_status(value: &Value, json: bool) {
    if json {
        println!("{value}");
    } else if let Some(fields) = value.as_object() {
        for (name, field) in fields {
            if let Some(text) = field.as_str() {
                println!("{name}: {text}");
            } else {
                println!("{name}: {field}");
            }
        }
    }
}

async fn doctor(config: &HostConfig, json: bool) -> Result<()> {
    let mut report = ops::doctor_host(config);
    // Refine the runtime's optional-file checks in place. A missing token
    // store is not an initialized installation, and a present key must parse.
    for item in report.checks.iter_mut().filter(|item| item.ok) {
        let failure = match item.name.as_str() {
            "tokens_file" if !config.tokens_file.is_file() => Some("missing or inaccessible"),
            "runner_edge_key_file"
                if config.runner_edge_key_file.try_exists().unwrap_or(true)
                    && ops::check_runner_key(&config.runner_edge_key_file).is_err() =>
            {
                Some("invalid private key")
            }
            "runner_relay_token_file"
                if config.runners.is_empty()
                    && config.runner_relay_token_file.try_exists().unwrap_or(true)
                    && RelayAuth::load_file(&config.runner_relay_token_file).is_err() =>
            {
                Some("invalid file or permissions")
            }
            _ => None,
        };
        if let Some(detail) = failure {
            item.ok = false;
            detail.clone_into(&mut item.detail);
        }
    }
    let mut check = |name: &str, ok: bool, detail: &str| {
        report.checks.push(DoctorCheck {
            name: name.into(),
            ok,
            detail: detail.into(),
        });
    };
    if let Some(endpoint) = &config.gateway_url {
        let connect = tokio::net::TcpStream::connect((endpoint.resolution_host(), endpoint.port()));
        let ok = matches!(timeout(PROBE, connect).await, Ok(Ok(_)));
        check(
            "gateway",
            ok,
            if ok {
                "TCP reachable"
            } else {
                "TCP unreachable"
            },
        );
    } else {
        check("gateway", true, "not configured");
    }
    if report.host_running {
        let live = status(config).await.ok();
        let ok = live
            .as_ref()
            .is_some_and(|s| Path::new(&s.state_dir) == config.state_dir);
        check(
            "daemon",
            ok,
            if ok {
                "running"
            } else {
                "unreachable or wrong state directory"
            },
        );
        if ok && let Some(live_status) = live {
            let daemon_nofile = match live_status.nofile_soft {
                ops::ReportedNofile::Unknown => None,
                ops::ReportedNofile::Unlimited => Some(ops::check_nofile_limit(
                    None,
                    config.max_open_actors,
                    "daemon soft limit",
                )),
                ops::ReportedNofile::Limit(limit) => Some(ops::check_nofile_limit(
                    Some(limit),
                    config.max_open_actors,
                    "daemon soft limit",
                )),
            };
            if let Some(daemon_nofile) = daemon_nofile {
                if let Some(existing) = report.checks.iter_mut().find(|item| item.name == "nofile")
                {
                    *existing = daemon_nofile;
                } else {
                    report.checks.push(daemon_nofile);
                }
            }
        }
    }
    report.ok = report.checks.iter().all(|item| item.ok);
    if json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        for item in report.checks {
            println!(
                "{} {}: {}",
                if item.ok { "ok" } else { "FAIL" },
                item.name,
                item.detail
            );
        }
    }
    if !report.ok {
        return Err("host checks failed".into());
    }
    Ok(())
}

async fn backup(
    config: &HostConfig,
    dest: Option<PathBuf>,
    label: &str,
    offline: bool,
) -> Result<()> {
    validate_label(label)?;
    let dest = dest
        .map(absolute)
        .transpose()?
        .unwrap_or_else(|| config.state_dir.join("backups"));
    match HostLock::acquire(&config.state_dir) {
        Ok(_lock) => {
            let receipt = create_backup_in(
                &config.state_dir,
                &dest,
                label,
                None,
                DEFAULT_BACKUP_RETENTION,
            )?;
            println!("{}", receipt.path.display());
        }
        Err(HostLockError::Busy { .. }) if !offline => {
            let body = json!({"dest_dir": dest, "label": label});
            let reply: BackupReply =
                serde_json::from_slice(&admin(config, "/_host/backup", Some(body)).await?)?;
            println!("{}", reply.path);
        }
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

async fn run(command: Command) -> Result<()> {
    match command {
        Command::Init(args) => init(args)?,
        Command::Serve(config) => {
            tracing_subscriber::fmt()
                .with_writer(std::io::stderr)
                .with_max_level(tracing_subscriber::filter::LevelFilter::WARN)
                .try_init()?;
            let config = config.load()?;
            let _ = ops::raise_nofile_for_serve(&config);
            let socket = tokens::socket(&config);
            let options = HostStartOptions {
                version: env!("CARGO_PKG_VERSION").to_owned(),
                binary_id: concat!("plak-host-", env!("CARGO_PKG_VERSION")).to_owned(),
                ..HostStartOptions::default()
            };
            let host = NativeHost::start_with_options(config, options).await?;
            tokens::serve(host, &socket).await?;
        }
        Command::Status {
            config,
            dry_run,
            json,
        } => {
            let path = config.path()?;
            let config = HostConfig::load(&path)?;
            let value = if dry_run {
                json!({
                    "config": path,
                    "state_dir": config.state_dir,
                    "admin_socket": config.admin_socket,
                    "listen": config.listen,
                    "web_origin": config.web_origin.as_str(),
                })
            } else {
                serde_json::to_value(status(&config).await?)?
            };
            show_status(&value, json);
        }
        Command::Doctor { config, json } => {
            let config = config.load().inspect_err(|_| {
                if json {
                    let report = json!({
                        "ok": false,
                        "checks": [{"name": "config", "ok": false, "detail": "could not load host.toml"}],
                    });
                    println!("{report}");
                }
            })?;
            doctor(&config, json).await?;
        }
        Command::Drain {
            config,
            timeout: seconds,
            cut,
        } => {
            let config = config.load()?;
            let body = json!({"timeout_ms": seconds.map(|s| s * 1000), "cut": cut});
            let bytes = timeout(PROBE, admin(&config, "/_host/drain", Some(body))).await??;
            let reply: DrainReply = serde_json::from_slice(&bytes)?;
            println!(
                "{} (timeout {} ms, cut: {})",
                reply.status, reply.timeout_ms, reply.cut
            );
        }
        Command::Backup {
            config,
            dest,
            label,
            offline,
        } => backup(&config.load()?, dest, &label, offline).await?,
        Command::Restore {
            snapshot,
            config,
            json,
        } => restore(&config.load()?, snapshot, json)?,
        Command::Token(action) => tokens::run(action).await?,
        Command::Settings(action) => settings::run(action).await?,
        Command::Runner(action) => runners::run(action).await?,
    }
    Ok(())
}

fn restore(config: &HostConfig, snapshot: PathBuf, json: bool) -> Result<()> {
    let snapshot = absolute(snapshot)?;
    let lock = HostLock::acquire(&config.state_dir)?;
    let receipt = restore_backup(&config.state_dir, &snapshot, &lock)?;
    if json {
        println!("{}", serde_json::to_string(&receipt)?);
    } else {
        println!(
            "restored {} database(s) from {} into {}",
            receipt.databases_restored,
            receipt.snapshot.display(),
            receipt.state_dir.display()
        );
        if let Some(home_id) = &receipt.home_id {
            println!("home_id: {home_id}");
        }
        println!(
            "trees: {}, lines: {}",
            receipt.trees_restored, receipt.lines_restored
        );
    }
    Ok(())
}

fn resolve_serve_worker_threads(
    env_val: Option<&str>,
    parallelism: Option<usize>,
) -> (usize, Option<String>) {
    let default = parallelism.map_or(FALLBACK_SERVE_WORKER_THREADS, |n| {
        n.clamp(MIN_SERVE_WORKER_THREADS, MAX_SERVE_WORKER_THREADS)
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

fn serve_worker_threads() -> usize {
    let parallelism = std::thread::available_parallelism()
        .ok()
        .map(NonZeroUsize::get);
    let (threads, warning) = match std::env::var("TOKIO_WORKER_THREADS") {
        Ok(value) => resolve_serve_worker_threads(Some(&value), parallelism),
        Err(std::env::VarError::NotPresent) => resolve_serve_worker_threads(None, parallelism),
        Err(std::env::VarError::NotUnicode(_)) => {
            let (default, _) = resolve_serve_worker_threads(None, parallelism);
            (
                default,
                Some(format!(
                    "ignoring non-UTF-8 TOKIO_WORKER_THREADS; using default {default}"
                )),
            )
        }
    };
    if let Some(warning) = warning {
        eprintln!("plak-host: {warning}");
    }
    threads
}

fn execute(command: Command) -> Result<()> {
    use tokio::runtime::Builder;
    let mut runtime = if matches!(command, Command::Serve(_)) {
        let mut builder = Builder::new_multi_thread();
        builder.worker_threads(serve_worker_threads());
        builder
    } else {
        Builder::new_current_thread()
    };
    runtime.enable_all().build()?.block_on(run(command))
}

fn main() -> ExitCode {
    match execute(Cli::parse().command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("plak-host: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "unit tests")]
mod tests {
    use super::*;

    #[test]
    fn serve_worker_threads_defaults_and_clamps_parallelism() {
        assert_eq!(resolve_serve_worker_threads(None, None), (4, None));
        assert_eq!(resolve_serve_worker_threads(None, Some(1)), (2, None));
        assert_eq!(resolve_serve_worker_threads(None, Some(2)), (2, None));
        assert_eq!(resolve_serve_worker_threads(None, Some(8)), (8, None));
        assert_eq!(resolve_serve_worker_threads(None, Some(16)), (16, None));
        assert_eq!(resolve_serve_worker_threads(None, Some(64)), (16, None));
    }

    #[test]
    fn serve_worker_threads_honors_valid_env_and_rejects_invalid_or_zero() {
        assert_eq!(resolve_serve_worker_threads(Some("1"), Some(8)), (1, None));
        assert_eq!(resolve_serve_worker_threads(Some("6"), Some(64)), (6, None));
        assert_eq!(
            resolve_serve_worker_threads(Some(" 32 "), Some(4)),
            (32, None)
        );

        let (clamped, clamp_warn) = resolve_serve_worker_threads(Some("99999"), Some(8));
        assert_eq!(clamped, MAX_EXPLICIT_WORKER_THREADS);
        assert!(clamp_warn.is_some());

        for bad in ["0", "", "  ", "-1", "abc"] {
            let (threads, warn) = resolve_serve_worker_threads(Some(bad), Some(12));
            assert_eq!(threads, 12, "input={bad:?}");
            assert!(warn.is_some(), "expected warning for input={bad:?}");
        }
    }

    #[test]
    fn serve_runtime_builds_with_resolved_worker_threads() {
        let (threads, _) = resolve_serve_worker_threads(Some("2"), Some(64));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(threads)
            .enable_all()
            .build()
            .unwrap();
        assert_eq!(rt.block_on(async { 1 + 1 }), 2);
    }
}
