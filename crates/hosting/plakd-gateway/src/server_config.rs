//! `<home>/gateway.toml`, the service file. It is separate from `config.toml`
//! so a host config edit never reaches the listener.

use std::collections::BTreeMap;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use super::address::{self, AddressError};
use super::io_file::write_private;
use plakd_accounts::home::SecretHome;

// Separate caps preserve Unix local-admin capacity under TCP load.
pub(super) const MAX_UNIX_CONNECTIONS: u32 = 256;
pub(super) const MAX_TCP_CONNECTIONS: u32 = 256;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    pub socket: PathBuf,
    pub listen_tcp: Option<SocketAddr>,
    pub state_root: PathBuf,
    pub audit_retention_days: u16,
    pub max_inflight: u32,
    pub max_inflight_per_caller: u32,
    /// Model relays one gateway account may have in flight; more wait.
    pub max_inflight_per_account: u32,
    pub max_request_body_bytes: u64,
    pub allow_non_tailnet: bool,
    /// The one compatible Chat endpoint the `openai-compat` account relays
    /// to, when `[openai_compat]` names one.
    pub openai_compat: Option<plakous::openai_compat::Endpoint>,
    /// The MCP servers whose bearer the gateway holds, by gateway account
    /// (`mcp-<id>`): each account relays only to its one URL, by POST.
    pub mcp: BTreeMap<String, String>,
}

/// `[mcp.<id>]`: one MCP server whose bearer the gateway holds.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct McpFile {
    url: String,
}

/// `[openai_compat]`: the operator's compatible Chat server.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenAiCompatFile {
    base_url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    socket: Option<String>,
    listen_tcp: Option<String>,
    state_root: Option<String>,
    audit_retention_days: Option<u16>,
    max_inflight: Option<u32>,
    max_inflight_per_caller: Option<u32>,
    max_inflight_per_account: Option<u32>,
    max_request_body_bytes: Option<u64>,
    allow_non_tailnet: Option<bool>,
    openai_compat: Option<OpenAiCompatFile>,
    mcp: Option<BTreeMap<String, McpFile>>,
}

impl ServerConfig {
    pub fn path(home: &dyn SecretHome) -> PathBuf {
        home.home().join("gateway.toml")
    }

    pub fn gateway_dir(home: &dyn SecretHome) -> PathBuf {
        home.home().join("gateway")
    }

    pub fn load(home: &dyn SecretHome) -> Result<Self, String> {
        Self::load_with_socket(home, default_socket(home))
    }

    pub fn load_with_socket(home: &dyn SecretHome, default: PathBuf) -> Result<Self, String> {
        let path = Self::path(home);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(format!("could not read {}: {error}", path.display())),
        };
        Self::parse_with_socket(&text, default)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn parse(home: &dyn SecretHome, text: &str) -> Result<Self, String> {
        Self::parse_with_socket(text, default_socket(home))
    }

    fn parse_with_socket(text: &str, default: PathBuf) -> Result<Self, String> {
        let file: File = if text.trim().is_empty() {
            File::default()
        } else {
            toml::from_str(text).map_err(|error| {
                error.span().map_or_else(
                    || "gateway.toml: invalid configuration".to_owned(),
                    |span| format!("gateway.toml: invalid configuration at byte {}", span.start),
                )
            })?
        };
        let allow_non_tailnet = file.allow_non_tailnet.unwrap_or(false);
        let socket = match file.socket {
            Some(value) => absolute("socket", &value)?,
            None => default,
        };
        let listen_tcp = match file.listen_tcp {
            Some(value) => {
                let addr: SocketAddr = value
                    .parse()
                    .map_err(|_| "listen_tcp must be <ip>:<port>".to_owned())?;
                address::admit_ip(addr.ip(), allow_non_tailnet).map_err(address_message)?;
                Some(addr)
            }
            None => None,
        };
        let state_root = match file.state_root {
            Some(value) => absolute("state_root", &value)?,
            None => plakd_accounts::application_state_home()?,
        };
        let audit_retention_days = file.audit_retention_days.unwrap_or(30);
        if !(1..=365).contains(&audit_retention_days) {
            return Err("audit_retention_days must be 1..=365".to_owned());
        }
        let max_inflight = file.max_inflight.unwrap_or(256);
        let max_inflight_per_caller = file.max_inflight_per_caller.unwrap_or(128);
        if max_inflight == 0 || max_inflight_per_caller == 0 {
            return Err("inflight limits must be at least 1".to_owned());
        }
        let max_inflight_per_account = file.max_inflight_per_account.unwrap_or(16);
        if !(1..=64).contains(&max_inflight_per_account) {
            return Err("max_inflight_per_account must be 1..=64".to_owned());
        }
        let connection_cap = MAX_UNIX_CONNECTIONS
            + if listen_tcp.is_some() {
                MAX_TCP_CONNECTIONS
            } else {
                0
            };
        if max_inflight > connection_cap {
            tracing::warn!(
                max_inflight,
                connection_cap,
                "gateway max_inflight exceeds the connection cap and is capped"
            );
        }
        let max_request_body_bytes = file
            .max_request_body_bytes
            .unwrap_or(plakous::gateway::server::DEFAULT_MAX_REQUEST_BODY_BYTES as u64);
        let openai_compat = file
            .openai_compat
            .map(|table| {
                plakous::openai_compat::Endpoint::parse(&table.base_url)
                    .map_err(|error| format!("openai_compat.{error}"))
            })
            .transpose()?;
        let mcp = file
            .mcp
            .unwrap_or_default()
            .into_iter()
            .map(|(id, table)| {
                let account = plakous::gateway::mcp_account(&id);
                if !plakd_accounts::secrets::is_mcp_key_account(&account)
                    || id.contains('-')
                    || id.ends_with('_')
                {
                    return Err(format!(
                        "mcp.{id}: the server id must be the line tools' id, \
                         [a-z][a-z0-9_]*, at most 28 bytes"
                    ));
                }
                admit_mcp_url(&table.url).map_err(|reason| format!("mcp.{id}.url {reason}"))?;
                Ok((account, table.url))
            })
            .collect::<Result<_, String>>()?;
        Ok(Self {
            socket,
            listen_tcp,
            state_root,
            audit_retention_days,
            max_inflight: max_inflight.min(connection_cap),
            max_inflight_per_caller,
            max_inflight_per_account,
            max_request_body_bytes,
            allow_non_tailnet,
            openai_compat,
            mcp,
        })
    }

    /// The store the host opens. A configured root must be those exact bytes:
    /// Codex and SuperGrok hash the slot path, so canonicalization, a symlink
    /// spelling or a trailing slash is a different credential.
    pub fn require_host_state_root(state_root: &Path) -> Result<(), String> {
        let host = plakd_accounts::application_state_home()?;
        if state_root.as_os_str().as_encoded_bytes() != host.as_os_str().as_encoded_bytes() {
            return Err(format!(
                "gateway state_root {} is not the host state home {}; the gateway adopts that path exactly, with no canonicalization",
                state_root.display(),
                host.display()
            ));
        }
        Ok(())
    }

    /// Writes a fresh file. Refuses to replace one that already exists.
    pub fn init(home: &dyn SecretHome, listen_tcp: Option<SocketAddr>) -> Result<Self, String> {
        let path = Self::path(home);
        if path.exists() {
            return Err(format!(
                "{} already exists; edit it, it was not replaced",
                path.display()
            ));
        }
        let mut config = Self::parse_with_socket("", default_socket(home))?;
        if let Some(addr) = listen_tcp {
            address::admit_ip(addr.ip(), false).map_err(address_message)?;
            config.listen_tcp = Some(addr);
        }
        let body = render(&config);
        write_private(&path, body.as_bytes()).map_err(|error| error.to_string())?;
        let _ = super::io_file::ensure_private_dir(&Self::gateway_dir(home));
        Ok(config)
    }
}

fn render(config: &ServerConfig) -> String {
    let mut body =
        String::from("# plak-gateway serve. Do not put provider secrets in this file.\n");
    body.push_str(&format!("socket = \"{}\"\n", config.socket.display()));
    if let Some(addr) = config.listen_tcp {
        body.push_str(&format!("listen_tcp = \"{addr}\"\n"));
    }
    body.push_str(&format!(
        "state_root = \"{}\"\naudit_retention_days = {}\nmax_inflight = {}\nmax_inflight_per_caller = {}\nmax_inflight_per_account = {}\nmax_request_body_bytes = {}\nallow_non_tailnet = {}\n",
        config.state_root.display(),
        config.audit_retention_days,
        config.max_inflight,
        config.max_inflight_per_caller,
        config.max_inflight_per_account,
        config.max_request_body_bytes,
        config.allow_non_tailnet,
    ));
    if let Some(endpoint) = &config.openai_compat {
        // The pinned POST URL is the base URL plus the one resource.
        let url = endpoint.request_url();
        let base = url.strip_suffix("/chat/completions").unwrap_or(&url);
        body.push_str(&format!("\n[openai_compat]\nbase_url = \"{base}\"\n"));
    }
    for (account, url) in &config.mcp {
        let id = account
            .strip_prefix("mcp-")
            .unwrap_or(account)
            .replace('-', "_");
        body.push_str(&format!("\n[mcp.{id}]\nurl = \"{url}\"\n"));
    }
    body
}

/// Refuses an MCP URL other than `https://`, or `http://` to exactly
/// `127.0.0.1` or `[::1]`, with a host and no credentials, fragment,
/// whitespace or control characters: the relay pins it byte for byte.
fn admit_mcp_url(url: &str) -> Result<(), &'static str> {
    let (rest, plain) = match (url.strip_prefix("https://"), url.strip_prefix("http://")) {
        (Some(rest), _) => (rest, false),
        (None, Some(rest)) => (rest, true),
        (None, None) => return Err("must be https://, or http:// to a loopback host"),
    };
    let authority = rest.split(['/', '?']).next().unwrap_or_default();
    if authority.is_empty()
        || authority.contains('@')
        || url.contains('#')
        || url.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err("is not an exact URL without credentials or fragment");
    }
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(host, _)| host);
    if plain && !matches!(host, "127.0.0.1" | "[::1]") {
        return Err("must be https://, or http:// to a loopback host");
    }
    Ok(())
}

pub fn default_socket(home: &dyn SecretHome) -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        if runtime.is_absolute() {
            return runtime.join("plak/gateway.sock");
        }
    }
    ServerConfig::gateway_dir(home).join("gateway.sock")
}

fn absolute(name: &str, value: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(value);
    address::absolute_file(&path).map_err(|error| format!("{name}: {error}"))?;
    Ok(path)
}

fn address_message(error: AddressError) -> String {
    error.0.to_owned()
}

pub fn callers_path(home: &dyn SecretHome) -> PathBuf {
    ServerConfig::gateway_dir(home).join("callers.json")
}

pub fn flags_path(home: &dyn SecretHome) -> PathBuf {
    ServerConfig::gateway_dir(home).join("flags.json")
}

pub fn audit_dir(home: &dyn SecretHome) -> PathBuf {
    ServerConfig::gateway_dir(home).join("audit")
}

/// The running service's audit-failure count, for `plak-gateway status`.
pub fn audit_failures_path(home: &dyn SecretHome) -> PathBuf {
    ServerConfig::gateway_dir(home).join("audit-failures")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn openai_compat_names_one_exact_endpoint_and_refuses_public_cleartext() -> Result<(), String> {
        let load = |table: &str| {
            ServerConfig::parse_with_socket(
                &format!("state_root = '/state'\n{table}"),
                PathBuf::from("/gateway.sock"),
            )
        };
        assert_eq!(load("")?.openai_compat, None);
        for (base, pinned) in [
            (
                "http://127.0.0.1:8080/v1",
                "http://127.0.0.1:8080/v1/chat/completions",
            ),
            (
                "http://192.168.50.3:8080/v1",
                "http://192.168.50.3:8080/v1/chat/completions",
            ),
            (
                "http://100.101.102.103:8000/v1/",
                "http://100.101.102.103:8000/v1/chat/completions",
            ),
            (
                "http://[fd7a:115c:a1e0::53]:11434/v1",
                "http://[fd7a:115c:a1e0::53]:11434/v1/chat/completions",
            ),
            (
                "https://llm.example.test/v1",
                "https://llm.example.test/v1/chat/completions",
            ),
        ] {
            let config = load(&format!("[openai_compat]\nbase_url = '{base}'\n"))?;
            let endpoint = config.openai_compat.clone().ok_or("no endpoint")?;
            assert_eq!(endpoint.request_url(), pinned);
            // The rendered file names the same pin.
            assert_eq!(
                ServerConfig::parse_with_socket(&render(&config), PathBuf::from("/gateway.sock"))?,
                config
            );
        }
        for refused in [
            "[openai_compat]\nbase_url = 'http://8.8.8.8:8080/v1'\n",
            "[openai_compat]\nbase_url = 'http://llm.internal:8080/v1'\n",
            "[openai_compat]\nbase_url = 'http://localhost:8080/v1'\n",
            "[openai_compat]\nbase_url = 'http://[fe80::1]:8080/v1'\n",
            "[openai_compat]\nbase_url = 'http://169.254.169.254/v1'\n",
            "[openai_compat]\nbase_url = 'https://user@llm.example.test/v1'\n",
            "[openai_compat]\nbase_url = 'http://192.168.50.3:8080/v1'\napi_key = 'literal'\n",
            "[openai_compat]\n",
        ] {
            assert!(load(refused).is_err(), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn max_inflight_per_account_defaults_to_16_within_1_to_64() -> Result<(), String> {
        let load = |text: &str| {
            ServerConfig::parse_with_socket(
                &format!("state_root = '/state'\n{text}"),
                PathBuf::from("/gateway.sock"),
            )
        };
        assert_eq!(load("")?.max_inflight_per_account, 16);
        let config = load("max_inflight_per_account = 64\n")?;
        assert_eq!(config.max_inflight_per_account, 64);
        assert_eq!(
            ServerConfig::parse_with_socket(&render(&config), PathBuf::from("/gateway.sock"))?,
            config
        );
        assert_eq!(
            load("max_inflight_per_account = 1\n")?.max_inflight_per_account,
            1
        );
        for refused in [
            "max_inflight_per_account = 0\n",
            "max_inflight_per_account = 65\n",
        ] {
            assert!(load(refused).is_err(), "{refused}");
        }
        Ok(())
    }

    #[test]
    fn parse_error_locates_bad_input_without_echoing_it() {
        let error = ServerConfig::parse_with_socket(
            "max_inflight = 'misplaced-value'",
            PathBuf::from("/gateway.sock"),
        )
        .unwrap_err();
        assert!(!error.contains("misplaced-value"));
        assert!(error.contains("byte 15"));
    }

    #[test]
    fn max_inflight_is_capped_by_enabled_listeners() -> Result<(), String> {
        let config = "state_root = '/state'\nmax_inflight = 1000\n";
        let load =
            |text: &str| ServerConfig::parse_with_socket(text, PathBuf::from("/gateway.sock"));
        assert_eq!(load(config)?.max_inflight, MAX_UNIX_CONNECTIONS);
        assert_eq!(
            load(&format!("{config}listen_tcp = '127.0.0.1:1'\n"))?.max_inflight,
            MAX_UNIX_CONNECTIONS + MAX_TCP_CONNECTIONS
        );
        Ok(())
    }
}
