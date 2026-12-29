//! Strict closed TOML configuration for the native host (`host.toml`).
//!
//! Secret material (gateway keys, runner edge keys, runner relay tokens,
//! auth tokens, cookie signing keys) is referenced strictly by file path, never
//! embedded inline in `host.toml`.

use std::collections::BTreeMap;
use std::fs;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::path::{Component, Path, PathBuf};

use plakd_core::line::cell_heap::CellHeap;
use plakd_wire_types::hosted_settings::HostedLineTools;
use serde::{Deserialize, Serialize};
use url::Url;

/// Default native listen address (loopback only).
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
/// Default warm line retention on native hosts (1 hour).
pub const DEFAULT_LINE_WARM_MS: u64 = 3_600_000;
/// Default LRU cap for concurrently open actor stores.
pub const DEFAULT_MAX_OPEN_ACTORS: usize = 128;
const MAX_LINE_WARM_MS: u64 = 86_400_000;
const MAX_OPEN_ACTORS_CAP: usize = 16_384;
const MAX_WORKER_SHARDS: usize = 64;
const MAX_HEAP_MIB: u64 = 4_096;
const MIB: u64 = 1024 * 1024;

/// Failure loading or validating `host.toml`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct ConfigError(String);

impl ConfigError {
    pub(crate) fn parse_msg(message: impl Into<String>) -> Self {
        Self(message.into())
    }

    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Validated browser origin (`https://<host>[:<port>]` or loopback
/// `http://127.0.0.1[:<port>]` / `http://[::1][:<port>]`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WebOrigin {
    origin: String,
    https: bool,
}

impl WebOrigin {
    /// Parses and validates a browser origin with no path, query, fragment, or
    /// userinfo.
    pub fn parse(value: &str) -> Result<Self, ConfigError> {
        let url = Url::parse(value)
            .map_err(|_| ConfigError::new("web_origin must be a valid origin URL"))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
            || (url.path() != "/" && !url.path().is_empty())
            || value.ends_with('/')
        {
            return Err(ConfigError::new(
                "web_origin must be an exact origin without trailing slash, path, query, fragment, or credentials",
            ));
        }
        let https = match url.scheme() {
            "https" => {
                if url.host_str().is_none_or(str::is_empty) {
                    return Err(ConfigError::new("web_origin must include a host"));
                }
                true
            }
            "http" => {
                let is_loopback = matches!(
                    url.host(),
                    Some(
                        url::Host::Ipv4(Ipv4Addr::LOCALHOST) | url::Host::Ipv6(Ipv6Addr::LOCALHOST)
                    )
                );
                if !is_loopback {
                    return Err(ConfigError::new(
                        "plain http:// web_origin is admitted only for loopback literals 127.0.0.1 or [::1]",
                    ));
                }
                if url.port().is_none_or(|port| port == 0) {
                    return Err(ConfigError::new(
                        "plain http:// loopback web_origin must include an explicit non-zero port",
                    ));
                }
                false
            }
            _ => {
                return Err(ConfigError::new(
                    "web_origin must use https:// or loopback http://",
                ));
            }
        };
        Ok(Self {
            origin: url.origin().ascii_serialization(),
            https,
        })
    }

    /// Canonical origin string.
    pub fn as_str(&self) -> &str {
        &self.origin
    }

    /// True when `web_origin` uses `https://` (requires `; Secure` on cookies).
    pub const fn is_https(&self) -> bool {
        self.https
    }
}

/// Validated operator-configured HTTP endpoint origin: either `https://<host>[:<port>]`
/// or plain `http://<ip>:<port>` to a loopback or private address literal
/// (matching `Origin::private_http`: RFC 1918, `100.64.0.0/10` Tailnet, or
/// ULA `fc00::/7` excluding `fd00:ec2::/32`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndpointOrigin {
    scheme_https: bool,
    host: String,
    port: u16,
    authority: String,
    literal_ip: Option<IpAddr>,
}

impl EndpointOrigin {
    /// Parses an operator-configured origin (`gateway_url` or MCP base URL).
    /// When `allow_path` is `false`, rejects any non-empty path/query.
    pub fn parse(value: &str, allow_path: bool) -> Result<Self, ConfigError> {
        if value.is_empty()
            || value
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
        {
            return Err(ConfigError::new(
                "endpoint URL must not be empty or contain whitespace/control characters",
            ));
        }
        let url = Url::parse(value).map_err(|_| ConfigError::new("endpoint URL is malformed"))?;
        if !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || (!allow_path
                && (url.query().is_some()
                    || (url.path() != "/" && !url.path().is_empty())
                    || value.ends_with('/')))
        {
            return Err(ConfigError::new(
                "endpoint URL must not contain credentials, fragment, or unexpected path/query",
            ));
        }
        let host_str = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| ConfigError::new("endpoint URL must include a host"))?;
        match url.scheme() {
            "https" => {
                let port = url.port().unwrap_or(443);
                if port == 0 {
                    return Err(ConfigError::new("endpoint port must be non-zero"));
                }
                let literal_ip = match url.host() {
                    Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
                    Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
                    _ => None,
                };
                if literal_ip.is_some_and(is_forbidden_https_literal_ip) {
                    return Err(ConfigError::new(
                        "https:// endpoint must not target link-local, unspecified, or metadata IP literals",
                    ));
                }
                let authority = match url.port() {
                    Some(explicit) => format!("{host_str}:{explicit}"),
                    None => host_str.to_owned(),
                };
                Ok(Self {
                    scheme_https: true,
                    host: host_str.to_owned(),
                    port,
                    authority,
                    literal_ip,
                })
            }
            "http" => {
                let ip = match url.host() {
                    Some(url::Host::Ipv4(v4)) => IpAddr::V4(v4),
                    Some(url::Host::Ipv6(v6)) => IpAddr::V6(v6),
                    _ => {
                        return Err(ConfigError::new(
                            "plain http:// endpoint must name a loopback or private IP literal, not a hostname",
                        ));
                    }
                };
                if !is_loopback_or_private_http_ip(ip) {
                    return Err(ConfigError::new(
                        "plain http:// endpoint must be loopback, RFC 1918, tailnet (100.64.0.0/10), or ULA",
                    ));
                }
                let port = url.port().unwrap_or(80);
                if port == 0 {
                    return Err(ConfigError::new("endpoint port must be non-zero"));
                }
                let host = match ip {
                    IpAddr::V4(v4) => v4.to_string(),
                    IpAddr::V6(v6) => format!("[{v6}]"),
                };
                let authority = format!("{host}:{port}");
                Ok(Self {
                    scheme_https: false,
                    host,
                    port,
                    authority,
                    literal_ip: Some(ip),
                })
            }
            _ => Err(ConfigError::new(
                "endpoint URL must use https:// or private/loopback http://",
            )),
        }
    }

    /// True if this endpoint uses TLS (`https://`).
    pub const fn is_https(&self) -> bool {
        self.scheme_https
    }

    /// Host string (IPv6 literals include brackets `[...]`).
    pub fn host(&self) -> &str {
        &self.host
    }

    /// Host string suitable for DNS resolution or TLS SNI (no IPv6 brackets).
    pub fn resolution_host(&self) -> &str {
        self.host
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .unwrap_or(&self.host)
    }

    /// TCP port.
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// HTTP `Host` authority (`host` or `host:port`).
    pub fn authority(&self) -> &str {
        &self.authority
    }

    /// Parsed IP literal if the endpoint named an IP address directly.
    pub const fn literal_ip(&self) -> Option<IpAddr> {
        self.literal_ip
    }
}

/// Admits loopback (`127.0.0.1`, `::1`), RFC 1918, RFC 6598 Tailnet
/// (`100.64.0.0/10`), and RFC 4193 ULA (`fc00::/7`) outside `fd00:ec2::/32`.
/// Matches `plakous_providers::transport::Origin::private_http`.
pub fn is_loopback_or_private_http_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            if v4 == Ipv4Addr::LOCALHOST {
                return true;
            }
            let [first, second, ..] = v4.octets();
            first == 10
                || (first == 172 && (16..=31).contains(&second))
                || (first == 192 && second == 168)
                || (first == 100 && (64..=127).contains(&second))
        }
        IpAddr::V6(v6) => {
            if v6 == Ipv6Addr::LOCALHOST {
                return true;
            }
            let [first, second, ..] = v6.segments();
            first & 0xfe00 == 0xfc00 && !(first == 0xfd00 && second == 0x0ec2)
        }
    }
}

/// Refuses unspecified, link-local, and AWS metadata IP literals even on `https://`.
fn is_forbidden_https_literal_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_unspecified() || v4.is_link_local() || v4.is_multicast(),
        IpAddr::V6(v6) => {
            let [first, second, ..] = v6.segments();
            v6.is_unspecified()
                || v6.is_multicast()
                || (first & 0xffc0 == 0xfe80)
                || (first == 0xfd00 && second == 0x0ec2)
        }
    }
}

/// One proven runner entry configured in `[runners.<name>]`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RunnerEntry {
    /// Relay route URL (`wss://...` or loopback `ws://127.0.0.1:...`).
    pub relay: String,
    /// Runner's printed Ed25519 public key (base64url SPKI).
    pub runner_key: String,
    /// Runner's stable identity.
    pub runner_id: String,
    /// Runner's physical-machine identity.
    pub machine_id: String,
    /// Optional runner OS tag for the line prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
}

/// Validated native host configuration parsed from `host.toml`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct HostConfig {
    /// Directory holding actor SQLite stores, `host.lock`, and `backups/`.
    pub state_dir: PathBuf,
    /// Directory holding `tokens.toml`, `cookie.key`, and key/token files.
    pub config_dir: PathBuf,
    /// TCP bind address for HTTP/WebSocket ingress (loopback or explicit host IP).
    pub listen: SocketAddr,
    /// Owner-only (`0600`) Unix admin socket path.
    pub admin_socket: PathBuf,
    /// Canonical web origin (`https://...` or loopback `http://127.0.0.1:...`).
    pub web_origin: WebOrigin,
    /// Optional credential gateway endpoint (`https://...` or private/loopback `http://...`).
    pub gateway_url: Option<EndpointOrigin>,
    /// Optional path to the gateway caller key file (`0600`).
    pub gateway_key_file: Option<PathBuf>,
    /// Path to the host's Ed25519 runner edge private key file (`0600`).
    pub runner_edge_key_file: PathBuf,
    /// Path to the runner-link outer relay token file (`0600`).
    pub runner_relay_token_file: PathBuf,
    /// Path to `tokens.toml` (`0600`).
    pub tokens_file: PathBuf,
    /// Path to `cookie.key` (`0600`, 32 random bytes).
    pub cookie_key_file: PathBuf,
    /// Path to the operator-managed dynamic runner file (`0600`, default `<state_dir>/runners.toml`).
    pub runners_file: PathBuf,
    /// Optional static web assets directory.
    pub assets_dir: Option<PathBuf>,
    /// Idle warm retention for open Line actors in milliseconds.
    pub line_warm_ms: u64,
    /// Maximum concurrently open actor stores before LRU eviction.
    pub max_open_actors: usize,
    /// Number of single-threaded `LocalSet` actor worker shards.
    pub worker_shards: usize,
    /// Code Mode cell heap bounds (converted from MiB to bytes).
    pub code_mode_heap_mib: CellHeap,
    /// Deployment-level line tools (`MCP` servers and external agents).
    pub line_tools: HostedLineTools,
    /// Configured paired runners keyed by alias.
    pub runners: BTreeMap<String, RunnerEntry>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct HeapMibFile {
    javascript: Option<u64>,
    python: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct HostConfigFile {
    state_dir: String,
    config_dir: String,
    listen: Option<String>,
    admin_socket: Option<String>,
    web_origin: String,
    gateway_url: Option<String>,
    gateway_key_file: Option<String>,
    runner_edge_key_file: Option<String>,
    runner_relay_token_file: Option<String>,
    tokens_file: Option<String>,
    cookie_key_file: Option<String>,
    runners_file: Option<String>,
    assets_dir: Option<String>,
    line_warm_ms: Option<u64>,
    max_open_actors: Option<usize>,
    worker_shards: Option<usize>,
    code_mode_heap_mib: Option<HeapMibFile>,
    #[serde(default)]
    line_tools: HostedLineTools,
    #[serde(default)]
    runners: BTreeMap<String, RunnerEntry>,
}

impl HostConfig {
    /// The private socket for token edits, beside the admin socket.
    #[must_use]
    pub fn token_socket(&self) -> PathBuf {
        let mut path = self.admin_socket.clone();
        path.add_extension("t");
        path
    }

    /// Reads and validates `host.toml` from disk.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = fs::read_to_string(path).map_err(|error| {
            ConfigError::new(format!("could not read {}: {error}", path.display()))
        })?;
        Self::parse(&text)
    }

    /// Parses and validates a closed `host.toml` document.
    ///
    /// Parse errors report the byte offset without echoing raw TOML values.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let file: HostConfigFile = toml::from_str(text).map_err(|error| {
            error.span().map_or_else(
                || ConfigError::new("host.toml: invalid configuration"),
                |span| {
                    ConfigError::new(format!(
                        "host.toml: invalid configuration at byte {}",
                        span.start
                    ))
                },
            )
        })?;

        let state_dir = absolute_path("state_dir", &file.state_dir)?;
        let config_dir = absolute_path("config_dir", &file.config_dir)?;

        let listen: SocketAddr = file
            .listen
            .as_deref()
            .unwrap_or(DEFAULT_LISTEN)
            .parse()
            .map_err(|_| ConfigError::new("listen must be <ip>:<port>"))?;
        if listen.ip().is_unspecified() {
            return Err(ConfigError::new(
                "listen must not be a wildcard bind (0.0.0.0 or ::)",
            ));
        }
        if listen.port() == 0 {
            return Err(ConfigError::new("listen port must be non-zero"));
        }

        let admin_socket = match file.admin_socket {
            Some(value) => absolute_path("admin_socket", &value)?,
            None => state_dir.join("admin.sock"),
        };
        let web_origin = WebOrigin::parse(&file.web_origin)?;

        let gateway_url = file
            .gateway_url
            .as_deref()
            .map(|url| EndpointOrigin::parse(url, false))
            .transpose()?;
        let gateway_key_file = match file.gateway_key_file {
            Some(value) => Some(absolute_path("gateway_key_file", &value)?),
            None => gateway_url.as_ref().map(|_| config_dir.join("gateway.key")),
        };
        let runner_edge_key_file = match file.runner_edge_key_file {
            Some(value) => absolute_path("runner_edge_key_file", &value)?,
            None => config_dir.join("runner-edge.key"),
        };
        let runner_relay_token_file = match file.runner_relay_token_file {
            Some(value) => absolute_path("runner_relay_token_file", &value)?,
            None => config_dir.join("runner-relay.token"),
        };
        let tokens_file = match file.tokens_file {
            Some(value) => absolute_path("tokens_file", &value)?,
            None => config_dir.join("tokens.toml"),
        };
        let cookie_key_file = match file.cookie_key_file {
            Some(value) => absolute_path("cookie_key_file", &value)?,
            None => config_dir.join("cookie.key"),
        };
        let runners_file = match file.runners_file {
            Some(value) => absolute_path("runners_file", &value)?,
            None => state_dir.join("runners.toml"),
        };
        let assets_dir = file
            .assets_dir
            .as_deref()
            .map(|value| absolute_path("assets_dir", value))
            .transpose()?;

        let line_warm_ms = file.line_warm_ms.unwrap_or(DEFAULT_LINE_WARM_MS);
        if line_warm_ms > MAX_LINE_WARM_MS {
            return Err(ConfigError::new(format!(
                "line_warm_ms must be 0..={MAX_LINE_WARM_MS}"
            )));
        }

        let max_open_actors = file.max_open_actors.unwrap_or(DEFAULT_MAX_OPEN_ACTORS);
        if !(1..=MAX_OPEN_ACTORS_CAP).contains(&max_open_actors) {
            return Err(ConfigError::new(format!(
                "max_open_actors must be 1..={MAX_OPEN_ACTORS_CAP}"
            )));
        }

        let default_shards = std::thread::available_parallelism()
            .map_or(4, NonZeroUsize::get)
            .min(8);
        let worker_shards = file.worker_shards.unwrap_or(default_shards);
        if !(1..=MAX_WORKER_SHARDS).contains(&worker_shards) {
            return Err(ConfigError::new(format!(
                "worker_shards must be 1..={MAX_WORKER_SHARDS}"
            )));
        }

        let code_mode_heap_mib = parse_heap_mib(file.code_mode_heap_mib)?;

        for (alias, runner) in &file.runners {
            validate_runner_entry(alias, runner)?;
        }

        Ok(Self {
            state_dir,
            config_dir,
            listen,
            admin_socket,
            web_origin,
            gateway_url,
            gateway_key_file,
            runner_edge_key_file,
            runner_relay_token_file,
            tokens_file,
            cookie_key_file,
            runners_file,
            assets_dir,
            line_warm_ms,
            max_open_actors,
            worker_shards,
            code_mode_heap_mib,
            line_tools: file.line_tools,
            runners: file.runners,
        })
    }

    /// Serializes `runners` to the JSON object format accepted by
    /// `plakd_core::runner::channel::RunnerConfig::parse`.
    pub fn runners_json(&self) -> Result<String, ConfigError> {
        serde_json::to_string(&self.runners)
            .map_err(|error| ConfigError::new(format!("could not serialize runners: {error}")))
    }
}

fn absolute_path(field: &str, value: &str) -> Result<PathBuf, ConfigError> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(ConfigError::new(format!(
            "{field} must be a non-empty path without control characters"
        )));
    }
    let path = PathBuf::from(value);
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
    {
        return Err(ConfigError::new(format!(
            "{field} must be an absolute path without '..'"
        )));
    }
    Ok(path)
}

fn parse_heap_mib(file: Option<HeapMibFile>) -> Result<CellHeap, ConfigError> {
    let mut heap = CellHeap::default();
    let Some(file) = file else {
        return Ok(heap);
    };
    if let Some(js) = file.javascript {
        if !(1..=MAX_HEAP_MIB).contains(&js) {
            return Err(ConfigError::new(format!(
                "code_mode_heap_mib.javascript must be 1..={MAX_HEAP_MIB}"
            )));
        }
        heap.javascript = js * MIB;
    }
    if let Some(py) = file.python {
        if !(1..=MAX_HEAP_MIB).contains(&py) {
            return Err(ConfigError::new(format!(
                "code_mode_heap_mib.python must be 1..={MAX_HEAP_MIB}"
            )));
        }
        heap.python = py * MIB;
    }
    Ok(heap)
}

/// Validates a runner alias matching `plakd-core` ingress (`[a-z][a-z0-9-]{0,31}`).
pub fn validate_runner_alias(alias: &str) -> Result<(), ConfigError> {
    if alias.is_empty()
        || alias.len() > 32
        || !alias.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        || !alias
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        return Err(ConfigError::new(format!(
            "runners.{alias}: alias must match [a-z][a-z0-9-]{{0,31}}"
        )));
    }
    Ok(())
}

/// Validates a paired runner entry for either `host.toml` or `runners.toml`.
pub fn validate_runner_entry(alias: &str, entry: &RunnerEntry) -> Result<(), ConfigError> {
    validate_runner_alias(alias)?;
    if entry.runner_id.trim().is_empty() || entry.machine_id.trim().is_empty() {
        return Err(ConfigError::new(format!(
            "runners.{alias}: runner_id and machine_id must be non-empty"
        )));
    }
    if let Some(os) = &entry.os
        && (os.is_empty()
            || os.len() > 32
            || !os
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')))
    {
        return Err(ConfigError::new(format!(
            "runners.{alias}: os must be 1..=32 ASCII alphanumeric, '-', or '_'"
        )));
    }
    if plakd_core::runner::carrier::public_key(&entry.runner_key).is_err() {
        return Err(ConfigError::new(format!(
            "runners.{alias}: runner_key is not a valid Ed25519 public key"
        )));
    }
    let url = Url::parse(&entry.relay)
        .map_err(|_| ConfigError::new(format!("runners.{alias}: relay URL is malformed")))?;
    let valid_scheme = match url.scheme() {
        "wss" => true,
        "ws" => matches!(
            url.host(),
            Some(url::Host::Ipv4(Ipv4Addr::LOCALHOST) | url::Host::Ipv6(Ipv6Addr::LOCALHOST))
        ),
        _ => false,
    };
    if !valid_scheme
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(ConfigError::new(format!(
            "runners.{alias}: relay URL must be wss:// or loopback ws://"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
state_dir = "/var/lib/plak/state"
config_dir = "/etc/plak"
web_origin = "https://plak.example.test"
"#;

    #[test]
    fn parses_minimal_config_with_sensible_defaults() {
        let cfg = HostConfig::parse(BASE).unwrap();
        assert_eq!(cfg.state_dir, PathBuf::from("/var/lib/plak/state"));
        assert_eq!(cfg.config_dir, PathBuf::from("/etc/plak"));
        assert_eq!(cfg.listen, "127.0.0.1:8787".parse::<SocketAddr>().unwrap());
        assert_eq!(
            cfg.admin_socket,
            PathBuf::from("/var/lib/plak/state/admin.sock")
        );
        assert!(cfg.web_origin.is_https());
        assert_eq!(cfg.gateway_url, None);
        assert_eq!(cfg.gateway_key_file, None);
        assert_eq!(
            cfg.runner_edge_key_file,
            PathBuf::from("/etc/plak/runner-edge.key")
        );
        assert_eq!(
            cfg.runner_relay_token_file,
            PathBuf::from("/etc/plak/runner-relay.token")
        );
        assert_eq!(cfg.tokens_file, PathBuf::from("/etc/plak/tokens.toml"));
        assert_eq!(cfg.cookie_key_file, PathBuf::from("/etc/plak/cookie.key"));
        assert_eq!(
            cfg.runners_file,
            PathBuf::from("/var/lib/plak/state/runners.toml")
        );
        assert_eq!(cfg.line_warm_ms, DEFAULT_LINE_WARM_MS);
        assert_eq!(cfg.max_open_actors, DEFAULT_MAX_OPEN_ACTORS);
        assert!((1..=8).contains(&cfg.worker_shards));
        assert_eq!(cfg.code_mode_heap_mib, CellHeap::default());
    }

    #[test]
    fn parses_full_config_with_tailnet_gateway_heap_and_runners() {
        let priv_key = plakd_core::runner::carrier::generate_key().unwrap();
        let pub_key = plakd_core::runner::carrier::printed_public_key(
            &plakd_core::runner::carrier::private_key(&priv_key).unwrap(),
        );
        let machine = "a".repeat(64);
        let toml = format!(
            r#"
state_dir = "/var/lib/plak/state"
config_dir = "/etc/plak"
listen = "127.0.0.1:9001"
admin_socket = "/run/plak/admin.sock"
web_origin = "http://127.0.0.1:9001"
gateway_url = "http://100.100.1.2:8181"
gateway_key_file = "/etc/plak/custom-gw.key"
runner_edge_key_file = "/etc/plak/edge.key"
runner_relay_token_file = "/etc/plak/relay.tok"
tokens_file = "/etc/plak/toks.toml"
cookie_key_file = "/etc/plak/ck.key"
assets_dir = "/srv/plak/assets"
line_warm_ms = 60000
max_open_actors = 64
worker_shards = 4

[code_mode_heap_mib]
javascript = 64
python = 128

[runners.devbox]
relay = "ws://127.0.0.1:9001/v1/local/{machine}/00000000-0000-4000-8000-000000000001"
runner_key = "{pub_key}"
runner_id = "r-1"
machine_id = "m-1"
os = "linux"
"#
        );
        let cfg = HostConfig::parse(&toml).unwrap();
        assert!(!cfg.web_origin.is_https());
        assert_eq!(cfg.listen, "127.0.0.1:9001".parse().unwrap());
        let gw = cfg.gateway_url.as_ref().unwrap();
        assert!(!gw.is_https());
        assert_eq!(gw.authority(), "100.100.1.2:8181");
        assert_eq!(cfg.code_mode_heap_mib.javascript, 64 * MIB);
        assert_eq!(cfg.code_mode_heap_mib.python, 128 * MIB);
        assert_eq!(cfg.runners.len(), 1);
        assert!(cfg.runners_json().unwrap().contains("devbox"));
    }

    #[test]
    fn refuses_unknown_fields_and_does_not_echo_values() {
        let err = HostConfig::parse(&format!("{BASE}secret_token = 'super-secret-value'\n"))
            .unwrap_err()
            .to_string();
        assert!(!err.contains("super-secret-value"));
        assert!(err.contains("byte"));
    }

    #[test]
    fn validates_origins_endpoints_and_bounds() {
        // line_warm_ms = 0 disables warm retention (Spec 02 §4.8).
        assert_eq!(
            HostConfig::parse(&format!("{BASE}line_warm_ms = 0\n"))
                .unwrap()
                .line_warm_ms,
            0
        );
        // Canonical web_origin serialization normalizes default port / case.
        assert_eq!(
            WebOrigin::parse("https://PLAK.Example.Test:443")
                .unwrap()
                .as_str(),
            "https://plak.example.test"
        );
        for bad in [
            format!("{BASE}listen = '0.0.0.0:8787'\n"),
            format!("{BASE}listen = '127.0.0.1:0'\n"),
            format!("{BASE}gateway_url = 'http://8.8.8.8:8181'\n"),
            format!("{BASE}gateway_url = 'http://gateway.internal:8181'\n"),
            format!("{BASE}gateway_url = 'http://169.254.169.254:80'\n"),
            format!("{BASE}gateway_url = 'http://[fd00:ec2::254]:80'\n"),
            format!("{BASE}gateway_url = 'https://169.254.169.254'\n"),
            format!("{BASE}gateway_url = 'https://[fe80::1]'\n"),
            format!("{BASE}gateway_url = 'https://[fd00:ec2::254]'\n"),
            format!("{BASE}line_warm_ms = 86400001\n"),
            format!("{BASE}max_open_actors = 0\n"),
            format!("{BASE}worker_shards = 0\n"),
            format!("{BASE}state_dir = 'relative'\n"),
            format!("{BASE}admin_socket = '/var/../etc/admin.sock'\n"),
            r#"
state_dir = "/var/lib/plak"
config_dir = "/etc/plak"
web_origin = "http://plak.example.test"
"#
            .to_owned(),
            r#"
state_dir = "/var/lib/plak"
config_dir = "/etc/plak"
web_origin = "http://127.0.0.1"
"#
            .to_owned(),
            r#"
state_dir = "/var/lib/plak"
config_dir = "/etc/plak"
web_origin = "https://plak.example.test/trailing"
"#
            .to_owned(),
        ] {
            assert!(HostConfig::parse(&bad).is_err(), "{bad}");
        }
    }
}
