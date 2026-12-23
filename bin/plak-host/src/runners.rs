//! Operator commands for live hot-reloadable runners (`runner invite | pair | list | rm`).

use std::time::Duration;

use clap::Subcommand;
use plakd_native::config::{HostConfig, validate_runner_alias};
use plakd_native::holder::{HostLock, HostLockError};
use plakd_native::ops;
use plakd_native::runners::{
    RunnerListReply, RunnerRemoveReply, RunnerSource, RunnerStoreError, build_runner_invite,
};
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{Config, PROBE, Result};

const PAIR_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Subcommand)]
pub enum Action {
    /// Print non-secret pairing metadata and the ready-to-run `plak-runner init-edge` command.
    Invite {
        #[command(flatten)]
        config: Config,
        /// Runner alias name (e.g. devbox, macbook).
        name: String,
        /// Override relay base URL (`wss://...` or loopback `ws://127.0.0.1:port`). Defaults to host `web_origin`.
        #[arg(long, value_name = "URL")]
        relay_base: Option<String>,
        /// Deployment route segment (/v1/<deployment>/...). Defaults to "local".
        #[arg(long, value_name = "NAME")]
        deployment: Option<String>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Prove Ed25519 TLS 1.3 handshake via admin.sock, persist to runners.toml (0600), and hot-reload immediately.
    Pair {
        #[command(flatten)]
        config: Config,
        /// Runner alias name to pair dynamically.
        name: String,
        /// Full runner relay route URL (`wss://.../v1/<dep>/<fp>/<home>` or loopback `ws://...`).
        #[arg(long, value_name = "URL")]
        relay: String,
        /// Runner's printed Ed25519 public key (base64url SPKI).
        #[arg(long, value_name = "KEY")]
        runner_key: String,
        /// Optional runner OS tag for prompts (e.g. linux, macos).
        #[arg(long, value_name = "OS")]
        os: Option<String>,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// List configured static and dynamic runners and their live online status.
    List {
        #[command(flatten)]
        config: Config,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
    /// Remove a dynamic runner from runners.toml, hot-reload immediately, and disconnect any active relay slot.
    Rm {
        #[command(flatten)]
        config: Config,
        /// Dynamic runner alias to remove (refuses static host.toml runners).
        name: String,
        /// Emit machine-readable JSON output.
        #[arg(long)]
        json: bool,
    },
}

pub async fn run(action: Action) -> Result<()> {
    match action {
        Action::Invite {
            config,
            name,
            relay_base,
            deployment,
            json,
        } => {
            let host_config = config.load()?;
            let home_id = resolve_home_id(&host_config).await?;
            let host_public_key =
                ops::read_runner_edge_public_key(&host_config.runner_edge_key_file)?;
            let invite = build_runner_invite(
                &host_config,
                &home_id,
                &host_public_key,
                &name,
                relay_base.as_deref(),
                deployment.as_deref(),
            )?;
            if json {
                println!("{}", serde_json::to_string(&invite)?);
            } else {
                println!("name: {}", invite.name);
                println!("home_id: {}", invite.home_id);
                println!("host_public_key: {}", invite.host_public_key);
                println!("deployment: {}", invite.deployment);
                println!("relay_url_template: {}", invite.relay_url_template);
                println!("command: {}", invite.command);
            }
        }
        Action::Pair {
            config,
            name,
            relay,
            runner_key,
            os,
            json,
        } => {
            validate_runner_alias(&name)?;
            let host_config = config.load()?;
            if host_config.runners.contains_key(&name) {
                return Err(RunnerStoreError::StaticRunner(name).into());
            }
            let mut body = json!({
                "relay": relay,
                "runner_key": runner_key,
            });
            if let Some(os_tag) = os {
                body["os"] = json!(os_tag);
            }
            let path = format!("/admin/runners/{name}/pair");
            let payload = serde_json::to_vec(&body)?;
            let response = timeout(
                PAIR_TIMEOUT,
                ops::unix_admin_request(
                    &host_config.admin_socket,
                    "POST",
                    &path,
                    &[("content-type", "application/json")],
                    Some(&payload),
                ),
            )
            .await??;
            if response.status != 200 {
                return Err(format_error(&path, response.status, &response.body).into());
            }
            let proved: Value = serde_json::from_slice(&response.body)?;
            let live_list = fetch_runners_live(&host_config).await.ok();
            let live_entry = live_list
                .as_ref()
                .and_then(|list| list.runners.iter().find(|entry| entry.name == name));
            let pinned = live_entry.map(|entry| entry.pinned);
            let online = live_entry.and_then(|entry| entry.online);
            let runner_id = proved["runner_id"].as_str().unwrap_or_default();
            let machine_id = proved["pin"]["machine"].as_str().unwrap_or_default();
            let proved_relay = proved["relay"].as_str().unwrap_or(&relay);

            if json {
                println!(
                    "{}",
                    json!({
                        "name": name,
                        "source": RunnerSource::Dynamic,
                        "relay": proved_relay,
                        "runner_id": runner_id,
                        "machine_id": machine_id,
                        "pinned": pinned,
                        "online": online,
                    })
                );
            } else {
                let fmt_opt_bool = |value: Option<bool>| match value {
                    Some(true) => "true",
                    Some(false) => "false",
                    None => "unknown",
                };
                println!(
                    "paired {name} (source: dynamic, pinned: {}, online: {})",
                    fmt_opt_bool(pinned),
                    fmt_opt_bool(online)
                );
                println!("runner_id: {runner_id}");
                println!("machine_id: {machine_id}");
                println!("relay: {proved_relay}");
            }
        }
        Action::List { config, json } => {
            let host_config = config.load()?;
            let (host_running, reply) = match fetch_runners_live(&host_config).await {
                Ok(live) => (true, live),
                Err(_) => (false, ops::list_runners_offline(&host_config)?),
            };
            if json {
                println!(
                    "{}",
                    json!({
                        "host_running": host_running,
                        "home_id": reply.home_id,
                        "runners": reply.runners,
                    })
                );
            } else {
                println!("name\tsource\trunner_id\tonline\trelay");
                for row in reply.runners {
                    let source = match row.source {
                        RunnerSource::Static => "static",
                        RunnerSource::Dynamic => "dynamic",
                    };
                    let online = match row.online {
                        Some(true) => "online",
                        Some(false) => "offline",
                        None => "unknown",
                    };
                    println!(
                        "{}\t{source}\t{}\t{online}\t{}",
                        row.name, row.runner_id, row.relay
                    );
                }
            }
        }
        Action::Rm { config, name, json } => {
            validate_runner_alias(&name)?;
            let host_config = config.load()?;
            if host_config.runners.contains_key(&name) {
                return Err(RunnerStoreError::StaticRunner(name).into());
            }
            let reply = match HostLock::acquire(&host_config.state_dir) {
                Ok(lock) => ops::remove_dynamic_runner_offline(&host_config, &name, &lock)?,
                Err(HostLockError::Busy { .. }) => {
                    let path = format!("/_host/runners/{name}");
                    let response = timeout(
                        PROBE,
                        ops::unix_admin_request(
                            &host_config.admin_socket,
                            "DELETE",
                            &path,
                            &[],
                            None,
                        ),
                    )
                    .await??;
                    if response.status != 200 {
                        return Err(format_error(&path, response.status, &response.body).into());
                    }
                    serde_json::from_slice::<RunnerRemoveReply>(&response.body)?
                }
                Err(error) => return Err(error.into()),
            };
            if json {
                println!("{}", serde_json::to_string(&reply)?);
            } else {
                println!(
                    "removed runner {} (disconnected: {})",
                    reply.name, reply.disconnected
                );
            }
        }
    }
    Ok(())
}

async fn resolve_home_id(config: &HostConfig) -> Result<String> {
    if let Some(id) = ops::inspect_home_id(&config.state_dir.join("home.sqlite3")) {
        return Ok(id);
    }
    if let Ok(status) = super::status(config).await {
        return Ok(status.home_id);
    }
    Err("home_id is not initialized; run 'plak-host init' first".into())
}

async fn fetch_runners_live(config: &HostConfig) -> Result<RunnerListReply> {
    let response = timeout(
        PROBE,
        ops::unix_admin_request(&config.admin_socket, "GET", "/_host/runners", &[], None),
    )
    .await??;
    if response.status != 200 {
        return Err(format_error("/_host/runners", response.status, &response.body).into());
    }
    Ok(serde_json::from_slice(&response.body)?)
}

fn format_error(path: &str, status: u16, body: &[u8]) -> String {
    if let Ok(val) = serde_json::from_slice::<Value>(body)
        && let Some(msg) = val.get("error").and_then(|v| v.as_str())
    {
        return format!("{path}: HTTP {status}: {msg}");
    }
    let text = std::str::from_utf8(body).unwrap_or("").trim();
    if text.is_empty() {
        format!("{path}: HTTP {status}")
    } else {
        format!("{path}: HTTP {status}: {text}")
    }
}
