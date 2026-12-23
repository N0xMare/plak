//! The daemon owns an in-memory `TokenAuth`. Serialize offline writes under
//! `host.lock` and send live edits to that owner, never just replace its file.

use std::fs;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _};
use std::path::{Path, PathBuf, absolute};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Subcommand, ValueEnum};
use plakd_native::auth::{AuthRole, TokenAuth, TokenStore};
use plakd_native::config::HostConfig;
use plakd_native::holder::{HostLock, HostLockError};
use plakd_native::lifecycle::NativeHost;
use plakd_native::ops::{self, bind_operator_socket};
use plakd_native::supervisor::ActorBus;
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::UnixStream;
use tokio::time::timeout;
use zeroize::Zeroizing;

use super::{Config, PROBE, Result};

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

pub fn socket(config: &HostConfig) -> PathBuf {
    let mut path = config.admin_socket.clone();
    path.add_extension("t");
    path
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

// The HTTP admin API has no token verbs. Use a single bounded exchange on
// a private sibling socket, authenticating the kernel peer on both ends.
type Reply = std::result::Result<String, String>;

async fn read(stream: &mut UnixStream) -> Result<Zeroizing<Vec<u8>>> {
    let mut data = Zeroizing::new(Vec::with_capacity(4097));
    stream.take(4097).read_to_end(&mut data).await?;
    if data.len() > 4096 {
        return Err("oversized token command".into());
    }
    Ok(data)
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
            timeout(PROBE, async {
                let mut stream = UnixStream::connect(socket(config)).await?;
                TokenAuth::verify_unix_stream_admin_peer(&stream, "", 0)?;
                stream.write_all(&serde_json::to_vec(&(name, add))?).await?;
                stream.shutdown().await?;
                let result: Reply = serde_json::from_slice(&read(&mut stream).await?)?;
                Ok(Zeroizing::new(result?))
            })
            .await?
        }
        Err(error) => Err(error.into()),
    }
}

async fn handle(auth: &TokenAuth, bus: &ActorBus, mut stream: UnixStream) -> Result<()> {
    TokenAuth::verify_unix_stream_admin_peer(&stream, "", 0)?;
    let data = timeout(PROBE, read(&mut stream)).await??;
    let (name, add): (String, Option<(String, AuthRole)>) = serde_json::from_slice(&data)?;
    let result = if let Some((principal, role)) = add {
        auth.add_token(&name, &principal, role, now()?)
    } else {
        // Wire sessions are tagged by principal, not device. Other valid
        // devices can reconnect, but none may retain the revoked session.
        let token = auth.list_tokens().into_iter().find(|t| t.name == name);
        let revoked = auth.revoke_token(&name);
        if let (Ok(()), Some(token)) = (&revoked, token) {
            bus.home_close_principal_sockets(&token.principal).await;
        }
        revoked.map(|()| Zeroizing::new(String::new()))
    };
    let reply = result
        .as_ref()
        .map(|s| s.as_str())
        .map_err(ToString::to_string);
    let bytes = Zeroizing::new(serde_json::to_vec(&reply)?);
    timeout(PROBE, stream.write_all(&bytes)).await??;
    Ok(())
}

pub async fn serve(host: NativeHost, path: &Path) -> Result<()> {
    let bound = bind_operator_socket(path).and_then(|listener| {
        let meta = fs::symlink_metadata(path)?;
        Ok((listener, (meta.dev(), meta.ino())))
    });
    let (listener, identity) = match bound {
        Ok(bound) => bound,
        Err(error) => {
            host.drain(Duration::from_secs(2), true).await?;
            return Err(error.into());
        }
    };
    let auth = host.token_auth().clone();
    let bus = host.bus();
    let edits = async {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let _ = handle(&auth, &bus, stream).await;
                }
                // A transient accept error must not cancel an active host or drain.
                Err(_) => tokio::time::sleep(Duration::from_secs(1)).await,
            }
        }
    };
    let result = tokio::select! {
        result = host.run_until_shutdown() => result,
        never = edits => never,
    };
    // Drain releases host.lock before returning; a successor may have rebound.
    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_socket()
        && (meta.dev(), meta.ino()) == identity
    {
        let _ = fs::remove_file(path);
    }
    Ok(result?)
}
