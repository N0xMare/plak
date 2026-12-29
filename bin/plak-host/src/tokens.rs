//! The daemon owns an in-memory `TokenAuth`. Serialize offline writes under
//! `host.lock` and send live edits to that owner, never just replace its file.

use std::path::{PathBuf, absolute};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Subcommand, ValueEnum};
use plakd_native::auth::{AuthRole, TokenStore};
use plakd_native::config::HostConfig;
use plakd_native::holder::{HostLock, HostLockError};
use plakd_native::ops;
use plakd_native::server::tokens::request_edit;
use serde_json::json;
use zeroize::Zeroizing;

use super::{Config, Result};

#[derive(Clone, Copy, ValueEnum)]
pub enum Role {
    User,
    Owner,
}

#[derive(Subcommand)]
pub enum Action {
    /// Create a device token. Prints the bearer once on stdout unless --out is given.
    Add {
        #[command(flatten)]
        config: Config,
        #[arg(long, value_name = "DEVICE")]
        name: String,
        #[arg(long)]
        principal: String,
        #[arg(long, value_enum, default_value = "user")]
        role: Role,
        /// Atomically write the raw bearer (`<token>\n`) to PATH (`0600`, `O_NOFOLLOW`, owner-only parent dir) and suppress printing the token to stdout. With `--json`, prints metadata and `token_file` without echoing the token.
        #[arg(long, value_name = "PATH")]
        out: Option<PathBuf>,
        #[arg(long)]
        json: bool,
    },
    /// Show active token metadata, never hashes.
    List {
        #[command(flatten)]
        config: Config,
        #[arg(long)]
        json: bool,
    },
    /// Invalidate a token and its web sessions, and disconnect its principal.
    Revoke {
        #[command(flatten)]
        config: Config,
        name: String,
    },
}

pub async fn run(action: Action) -> Result<()> {
    match action {
        Action::Add {
            config,
            name,
            principal,
            role,
            out,
            json,
        } => {
            let role = match role {
                Role::User => AuthRole::User,
                Role::Owner => AuthRole::Owner,
            };
            let out_path = out.map(absolute).transpose()?;
            let (config_path, host_config) = config.load_with_path()?;
            if let Some(path) = &out_path {
                super::reject_host_managed_path(&host_config, &config_path, path)?;
                ops::precheck_private_out_path(path)?;
            }
            let token = edit(&host_config, &name, Some((&principal, role))).await?;
            if let Some(path) = &out_path {
                let mut payload = Zeroizing::new(Vec::with_capacity(token.len() + 1));
                payload.extend_from_slice(token.as_bytes());
                payload.push(b'\n');
                if let Err(error) = ops::write_private_file(path, &payload) {
                    if let Err(rollback_err) = edit(&host_config, &name, None).await {
                        eprintln!(
                            "plak-host: warning: failed to roll back token '{name}' after --out write error: {rollback_err}"
                        );
                    }
                    return Err(error.into());
                }
                if json {
                    println!(
                        "{}",
                        json!({
                            "name": name,
                            "principal": principal,
                            "role": role,
                            "token_file": path,
                        })
                    );
                } else {
                    println!("wrote token {name} to {}", path.display());
                }
            } else {
                eprintln!(
                    "Save this bearer now. Only its hash is stored; it will never be shown again."
                );
                if json {
                    println!(
                        "{}",
                        json!({"name":name,"principal":principal,"role":role,"token":token.as_str()})
                    );
                } else {
                    println!("{}", token.as_str());
                }
            }
        }
        Action::Revoke { config, name } => {
            edit(&config.load()?, &name, None).await?;
            println!("revoked {name}");
        }
        Action::List { config, json } => {
            let rows = TokenStore::load(&config.load()?.tokens_file)?.list_tokens();
            if json {
                let rows: Vec<_> = rows
                    .iter()
                    .map(|r| {
                        json!({
                            "name": r.name,
                            "principal": r.principal,
                            "role": r.role,
                            "created_at": r.created_at_unix,
                        })
                    })
                    .collect();
                println!("{}", serde_json::to_string(&rows)?);
            } else {
                println!("name\tprincipal\trole\tcreated_at");
                for r in rows {
                    let role = match r.role {
                        AuthRole::User => "user",
                        AuthRole::Owner => "owner",
                    };
                    println!("{}\t{}\t{role}\t{}", r.name, r.principal, r.created_at_unix);
                }
            }
        }
    }
    Ok(())
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

async fn edit(
    config: &HostConfig,
    name: &str,
    add: Option<(&str, AuthRole)>,
) -> Result<Zeroizing<String>> {
    match HostLock::acquire(&config.state_dir) {
        Ok(_lock) => {
            let mut store = TokenStore::load(&config.tokens_file)?;
            if let Some((principal, role)) = add {
                return Ok(store.add_token(name, principal, role, now()?)?);
            }
            store.revoke_token(name)?;
            Ok(Zeroizing::new(String::new()))
        }
        Err(HostLockError::Busy { .. }) => {
            Ok(request_edit(&config.token_socket(), name, add).await?)
        }
        Err(error) => Err(error.into()),
    }
}
