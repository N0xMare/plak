//! Live hot-reloadable dynamic runner store (`runners.toml`, `0600`,
//! `O_NOFOLLOW`) merged with static `[runners.*]` entries from `host.toml`.
//!
//! Static entries in `host.toml` always take precedence (making read-only
//! `/nix/store/.../host.toml` deployments safe and predictable). Dynamic
//! entries in `<state_dir>/runners.toml` are mutated exclusively by the local
//! host process after peer-UID verification on the Unix admin socket (or
//! offline under `host.lock`), never from `/api/*` or `PUT /api/settings`.

use std::collections::BTreeMap;
use std::io::{self, Read as _};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, PoisonError, RwLock};

use plakd_core::runner::channel::RunnerConfig;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use url::Url;
use zeroize::Zeroizing;

use crate::config::{
    ConfigError, HostConfig, RunnerEntry, validate_runner_alias, validate_runner_entry,
};
use crate::io_file::{open_private_ro, write_private};

const MAX_RUNNERS_FILE_BYTES: usize = 512 * 1024;

/// Where a configured runner entry originates.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunnerSource {
    /// Statically declared in `host.toml` (`[runners.<name>]`); immutable at runtime.
    Static,
    /// Dynamically persisted in `runners.toml` (`0600`); hot-reloadable.
    Dynamic,
}

/// Typed failure loading or mutating dynamic `runners.toml` entries.
#[derive(Debug, thiserror::Error)]
pub enum RunnerStoreError {
    /// Target runner alias is statically declared in `host.toml`.
    #[error(
        "runner '{0}' is statically configured in host.toml and cannot be modified via runners.toml"
    )]
    StaticRunner(String),
    /// Target dynamic runner alias does not exist in `runners.toml`.
    #[error("unknown dynamic runner: {0}")]
    UnknownRunner(String),
    /// Runner alias or entry failed validation.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// `runners.toml` syntax or version is invalid.
    #[error("malformed runners.toml: {0}")]
    Malformed(String),
    /// Underlying filesystem or permission failure.
    #[error("runners.toml I/O error: {0}")]
    Io(#[from] io::Error),
    /// Atomic private-file write failed.
    #[error("runners.toml write error: {0}")]
    Write(#[from] plakous::auth::private_fs::WriteError),
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StoredRunnersFile {
    version: u32,
    #[serde(default)]
    runners: BTreeMap<String, RunnerEntry>,
}

/// File-backed `0600` dynamic runner store (`runners.toml`).
#[derive(Clone, Debug)]
pub struct DynamicRunnerStore {
    path: PathBuf,
    entries: BTreeMap<String, RunnerEntry>,
}

impl DynamicRunnerStore {
    /// Loads `runners.toml` (`0600`, `O_NOFOLLOW`, owner-only). A missing file
    /// starts an empty dynamic store until the first runner is paired.
    pub fn load(path: &Path) -> Result<Self, RunnerStoreError> {
        let text = match open_private_ro(path) {
            Ok(file) => {
                let mut text = String::new();
                let cap = u64::try_from(MAX_RUNNERS_FILE_BYTES + 1).unwrap_or(u64::MAX);
                file.take(cap).read_to_string(&mut text)?;
                if text.len() > MAX_RUNNERS_FILE_BYTES {
                    return Err(RunnerStoreError::Malformed(
                        "runners.toml exceeds maximum allowed size".to_owned(),
                    ));
                }
                text
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(RunnerStoreError::Io(error)),
        };

        let entries = if text.trim().is_empty() {
            BTreeMap::new()
        } else {
            let file: StoredRunnersFile = toml::from_str(&text).map_err(|_| {
                RunnerStoreError::Malformed("runners.toml syntax is invalid".to_owned())
            })?;
            if file.version != 1 {
                return Err(RunnerStoreError::Malformed(
                    "runners.toml version must be 1".to_owned(),
                ));
            }
            for (alias, entry) in &file.runners {
                validate_runner_entry(alias, entry)?;
            }
            file.runners
        };

        Ok(Self {
            path: path.to_path_buf(),
            entries,
        })
    }

    /// Backing file path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Currently persisted dynamic runners.
    #[must_use]
    pub fn entries(&self) -> &BTreeMap<String, RunnerEntry> {
        &self.entries
    }

    /// Inserts or updates a dynamic runner entry atomically (`0600`, `O_NOFOLLOW`).
    ///
    /// Refuses with [`RunnerStoreError::StaticRunner`] if `name` is statically
    /// configured in `host.toml`.
    pub fn upsert(
        &mut self,
        static_runners: &BTreeMap<String, RunnerEntry>,
        name: &str,
        entry: RunnerEntry,
    ) -> Result<(), RunnerStoreError> {
        if static_runners.contains_key(name) {
            return Err(RunnerStoreError::StaticRunner(name.to_owned()));
        }
        validate_runner_entry(name, &entry)?;
        let mut next = self.entries.clone();
        next.insert(name.to_owned(), entry);
        self.persist(next)
    }

    /// Removes a dynamic runner entry atomically (`0600`, `O_NOFOLLOW`) and
    /// returns the removed entry.
    ///
    /// Refuses with [`RunnerStoreError::StaticRunner`] if `name` is statically
    /// configured in `host.toml`, or [`RunnerStoreError::UnknownRunner`] if absent.
    pub fn remove(
        &mut self,
        static_runners: &BTreeMap<String, RunnerEntry>,
        name: &str,
    ) -> Result<RunnerEntry, RunnerStoreError> {
        if static_runners.contains_key(name) {
            return Err(RunnerStoreError::StaticRunner(name.to_owned()));
        }
        if !self.entries.contains_key(name) {
            return Err(RunnerStoreError::UnknownRunner(name.to_owned()));
        }
        let mut next = self.entries.clone();
        let removed = next
            .remove(name)
            .ok_or_else(|| RunnerStoreError::UnknownRunner(name.to_owned()))?;
        self.persist(next)?;
        Ok(removed)
    }

    fn persist(&mut self, next: BTreeMap<String, RunnerEntry>) -> Result<(), RunnerStoreError> {
        let file = StoredRunnersFile {
            version: 1,
            runners: next.clone(),
        };
        let rendered = toml::to_string_pretty(&file)
            .map_err(|error| RunnerStoreError::Malformed(error.to_string()))?;
        write_private(&self.path, rendered.as_bytes())?;
        self.entries = next;
        Ok(())
    }
}

/// Merges static `host.toml` runners with dynamic `runners.toml` runners.
/// Static entries always take precedence on name collisions.
#[must_use]
pub fn merge_runners(
    static_runners: &BTreeMap<String, RunnerEntry>,
    dynamic_runners: &BTreeMap<String, RunnerEntry>,
) -> BTreeMap<String, RunnerEntry> {
    let mut merged = dynamic_runners.clone();
    for (name, entry) in static_runners {
        merged.insert(name.clone(), entry.clone());
    }
    merged
}

struct LiveRunnersState {
    home_id: String,
    dynamic: DynamicRunnerStore,
    merged: BTreeMap<String, RunnerEntry>,
    config: Arc<RunnerConfig>,
}

/// Thread-safe, hot-reloadable runner registry shared across `ServerState`,
/// `HomeActor`, `TreeActor`, and `LineActor`.
pub struct LiveRunners {
    static_runners: BTreeMap<String, RunnerEntry>,
    edge_key: Option<Arc<Zeroizing<String>>>,
    state: RwLock<LiveRunnersState>,
}

impl LiveRunners {
    /// Builds a live registry from static `host.toml` runners and a loaded
    /// dynamic [`DynamicRunnerStore`]. Call [`Self::set_home_id`] once `Home`
    /// admission determines the stable `home_id`.
    #[must_use]
    pub fn new(
        static_runners: BTreeMap<String, RunnerEntry>,
        dynamic: DynamicRunnerStore,
        edge_key: Option<Arc<Zeroizing<String>>>,
    ) -> Self {
        let merged = merge_runners(&static_runners, dynamic.entries());
        let config = Arc::new(build_runner_config("", edge_key.as_deref(), &merged));
        Self {
            static_runners,
            edge_key,
            state: RwLock::new(LiveRunnersState {
                home_id: String::new(),
                dynamic,
                merged,
                config,
            }),
        }
    }

    /// Binds the admitted `home_id` and rebuilds the active [`RunnerConfig`].
    pub fn set_home_id(&self, home_id: String) {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        guard.home_id = home_id;
        guard.config = Arc::new(build_runner_config(
            &guard.home_id,
            self.edge_key.as_deref(),
            &guard.merged,
        ));
    }

    /// Builds a fresh [`RunnerConfig`] snapshot from the current state for `HomeActor`.
    #[must_use]
    pub fn snapshot_for_home(&self) -> RunnerConfig {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        build_runner_config(&guard.home_id, self.edge_key.as_deref(), &guard.merged)
    }

    /// Returns a cloned `Arc<RunnerConfig>` reflecting the latest static + dynamic merge.
    #[must_use]
    pub fn runner_config(&self) -> Arc<RunnerConfig> {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(&guard.config)
    }

    /// Looks up one merged runner entry by alias.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<RunnerEntry> {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        guard.merged.get(name).cloned()
    }

    /// True if `name` is statically declared in `host.toml`.
    #[must_use]
    pub fn is_static(&self, name: &str) -> bool {
        self.static_runners.contains_key(name)
    }

    /// Lists all merged runners in sorted order with their [`RunnerSource`].
    #[must_use]
    pub fn list(&self) -> Vec<(String, RunnerSource, RunnerEntry)> {
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .merged
            .iter()
            .map(|(name, entry)| {
                let source = if self.static_runners.contains_key(name) {
                    RunnerSource::Static
                } else {
                    RunnerSource::Dynamic
                };
                (name.clone(), source, entry.clone())
            })
            .collect()
    }

    /// Persists a proven dynamic runner entry to `runners.toml` (`0600` atomic
    /// rename) and updates the shared [`RunnerConfig`] for all worker shards.
    ///
    /// Returns `Some((previous_entry, shares_route_with_remaining))` if an
    /// existing dynamic alias changed its `(relay, machine_id)` route so the
    /// caller can disconnect the superseded primary relay leg.
    pub fn upsert_dynamic(
        &self,
        name: &str,
        entry: RunnerEntry,
    ) -> Result<Option<(RunnerEntry, bool)>, RunnerStoreError> {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let replaced_prev = guard
            .dynamic
            .entries()
            .get(name)
            .filter(|prev| prev.relay != entry.relay || prev.machine_id != entry.machine_id)
            .cloned();
        guard.dynamic.upsert(&self.static_runners, name, entry)?;
        guard.merged = merge_runners(&self.static_runners, guard.dynamic.entries());
        guard.config = Arc::new(build_runner_config(
            &guard.home_id,
            self.edge_key.as_deref(),
            &guard.merged,
        ));
        let replaced = replaced_prev.map(|prev| {
            let shares_route = guard
                .merged
                .values()
                .any(|other| other.relay == prev.relay && other.machine_id == prev.machine_id);
            (prev, shares_route)
        });
        Ok(replaced)
    }

    /// Removes a dynamic runner entry from `runners.toml` (`0600` atomic
    /// rename), updates the shared [`RunnerConfig`] for all worker shards, and
    /// returns `(removed_entry, shares_route_with_remaining)`.
    pub fn remove_dynamic(&self, name: &str) -> Result<(RunnerEntry, bool), RunnerStoreError> {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        let removed = guard.dynamic.remove(&self.static_runners, name)?;
        guard.merged = merge_runners(&self.static_runners, guard.dynamic.entries());
        let shares_route = guard
            .merged
            .values()
            .any(|other| other.relay == removed.relay && other.machine_id == removed.machine_id);
        guard.config = Arc::new(build_runner_config(
            &guard.home_id,
            self.edge_key.as_deref(),
            &guard.merged,
        ));
        Ok((removed, shares_route))
    }
}

fn build_runner_config(
    home_id: &str,
    edge_key: Option<&Zeroizing<String>>,
    merged: &BTreeMap<String, RunnerEntry>,
) -> RunnerConfig {
    let edge = edge_key.map_or("", |key| key.as_str());
    let json = serde_json::to_string(merged).unwrap_or_else(|_| "{}".to_owned());
    RunnerConfig::parse(home_id, edge, &json)
}

/// Parses `(deployment, machine_hash, routed_home)` from a runner relay URL
/// matching `expected_home` and `sha256(machine_id)`.
#[must_use]
pub fn parse_runner_relay_route(
    relay_url: &str,
    expected_home: &str,
    machine_id: &str,
) -> Option<(String, String, String)> {
    let url = Url::parse(relay_url).ok()?;
    let path = url.path();
    let mut parts = path.split('/');
    let (Some(""), Some("v1"), Some(deployment), Some(machine_hash), Some(home), None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return None;
    };
    let expected_hash = sha256_hex(machine_id.as_bytes());
    if home != expected_home || machine_hash != expected_hash {
        return None;
    }
    Some((
        deployment.to_owned(),
        machine_hash.to_owned(),
        home.to_owned(),
    ))
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// One runner row returned by `GET /_host/runners` and `plak-host runner list`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunnerListEntry {
    /// Runner alias name.
    pub name: String,
    /// `static` (`host.toml`) or `dynamic` (`runners.toml`).
    pub source: RunnerSource,
    /// Configured relay URL.
    pub relay: String,
    /// Runner's stable identity.
    pub runner_id: String,
    /// Runner's physical-machine identity.
    pub machine_id: String,
    /// Optional OS tag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    /// Whether Home SQLite holds a matching pin for this alias.
    pub pinned: bool,
    /// Live relay presence when queried from a running host (`None` when offline).
    pub online: Option<bool>,
    /// Active hosted channel count when online.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<usize>,
    /// Effective channel cap when online.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_cap: Option<usize>,
}

/// JSON payload returned by `GET /_host/runners` on the Unix admin socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunnerListReply {
    /// Admitted stable Home UUID.
    pub home_id: String,
    /// Configured runners with source and live presence.
    pub runners: Vec<RunnerListEntry>,
}

/// JSON payload returned by `DELETE /_host/runners/<name>` on the Unix admin socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunnerRemoveReply {
    /// Removed runner alias.
    pub name: String,
    /// Always `true`.
    pub removed: bool,
    /// Whether an active primary relay leg was disconnected.
    pub disconnected: bool,
}

/// Non-secret pairing metadata returned by `plak-host runner invite`.
///
/// Never contains `runner-relay.token`, `runner-edge.key`, or any secret.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct RunnerInvite {
    /// Operator-chosen runner alias.
    pub name: String,
    /// Stable Home UUID.
    pub home_id: String,
    /// Host Ed25519 public key (base64url SPKI).
    pub host_public_key: String,
    /// Deployment path segment (`/v1/<deployment>/...`).
    pub deployment: String,
    /// Base relay origin (`wss://...` or loopback `ws://127.0.0.1:...`).
    pub relay_base: String,
    /// Relay URL template containing `{fingerprint}` placeholder.
    pub relay_url_template: String,
    /// Ready-to-run non-secret `plak-runner init-edge` command.
    pub command: String,
}

/// Validates a runner relay base origin (`wss://<host>[:port]` or loopback
/// `ws://127.0.0.1[:port]` / `ws://[::1][:port]`) without path, query,
/// fragment, or credentials, returning its canonical normalized origin.
pub fn normalize_relay_base(value: &str) -> Result<String, ConfigError> {
    if value
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '\'' | '"' | '`' | '\\'))
    {
        return Err(ConfigError::parse_msg(
            "relay_base contains disallowed whitespace, quote, or control characters",
        ));
    }
    let trimmed = value.trim_end_matches('/');
    let url = Url::parse(trimmed).map_err(|_| {
        ConfigError::parse_msg("relay_base must be a valid wss:// or loopback ws:// URL")
    })?;
    let valid_scheme = match url.scheme() {
        "wss" => url.host_str().is_some_and(|h| !h.is_empty()),
        "ws" => matches!(
            url.host(),
            Some(url::Host::Ipv4(Ipv4Addr::LOCALHOST) | url::Host::Ipv6(Ipv6Addr::LOCALHOST))
        ),
        _ => false,
    };
    if !valid_scheme
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.path() != "/" && !url.path().is_empty())
        || url.port() == Some(0)
    {
        return Err(ConfigError::parse_msg(
            "relay_base must be wss:// or loopback ws:// with no path, query, fragment, or credentials",
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ConfigError::parse_msg("relay_base must include a host"))?;
    if host.is_empty()
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'))
    {
        return Err(ConfigError::parse_msg(
            "relay_base host contains disallowed characters",
        ));
    }
    let scheme = url.scheme();
    Ok(match url.port() {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// Derives the default relay base origin from `config.web_origin` (`https://`
/// -> `wss://`, loopback `http://` -> `ws://`).
pub fn default_relay_base(config: &HostConfig) -> Result<String, ConfigError> {
    let origin = config.web_origin.as_str();
    let candidate = if let Some(rest) = origin.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = origin.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        return Err(ConfigError::parse_msg(
            "cannot derive relay base from web_origin",
        ));
    };
    normalize_relay_base(&candidate)
}

/// Validates a runner deployment route segment (`1..=63` lowercase ASCII letters,
/// digits, or `-`).
pub fn validate_deployment_name(name: &str) -> Result<(), ConfigError> {
    if !(1..=63).contains(&name.len())
        || !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(ConfigError::parse_msg(
            "deployment must be 1..=63 lowercase ASCII letters, digits, or '-'",
        ));
    }
    Ok(())
}

/// Builds a non-secret [`RunnerInvite`] with a `{fingerprint}` relay template
/// and ready-to-run `plak-runner init-edge` command.
pub fn build_runner_invite(
    config: &HostConfig,
    home_id: &str,
    host_public_key: &str,
    name: &str,
    relay_base: Option<&str>,
    deployment: Option<&str>,
) -> Result<RunnerInvite, ConfigError> {
    validate_runner_alias(name)?;
    let home_id = uuid::Uuid::parse_str(home_id)
        .map_err(|_| ConfigError::parse_msg("home_id must be a valid UUID"))?
        .to_string();
    if host_public_key.is_empty()
        || !host_public_key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
    {
        return Err(ConfigError::parse_msg(
            "host_public_key must be a valid base64url key",
        ));
    }
    let deployment = deployment.unwrap_or("local");
    validate_deployment_name(deployment)?;
    let relay_base = match relay_base {
        Some(base) => normalize_relay_base(base)?,
        None => default_relay_base(config)?,
    };
    let relay_url_template = format!("{relay_base}/v1/{deployment}/{{fingerprint}}/{home_id}");
    let command = format!(
        "plak-runner init-edge --home-id {home_id} --host-key {host_public_key} --url-template '{relay_url_template}' --token-file <path/to/runner-relay.token> --name {name}"
    );
    Ok(RunnerInvite {
        name: name.to_owned(),
        home_id,
        host_public_key: host_public_key.to_owned(),
        deployment: deployment.to_owned(),
        relay_base,
        relay_url_template,
        command,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use plakd_core::runner::carrier::{generate_key, printed_public_key, private_key};

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, canonical)
    }

    fn sample_runner(home_id: &str, machine: &str) -> RunnerEntry {
        let priv_key = generate_key().unwrap();
        let pub_key = printed_public_key(&private_key(&priv_key).unwrap());
        let fp = sha256_hex(machine.as_bytes());
        RunnerEntry {
            relay: format!("ws://127.0.0.1:8787/v1/local/{fp}/{home_id}"),
            runner_key: pub_key,
            runner_id: format!("runner-{machine}"),
            machine_id: machine.to_owned(),
            os: Some("linux".to_owned()),
        }
    }

    #[test]
    fn dynamic_store_persists_0600_respects_static_precedence_and_refuses_symlinks() {
        let (_dir, root) = private_tempdir();
        let runners_path = root.join("runners.toml");
        let home_id = "12345678-1234-4000-8000-123456789abc";

        let mut static_runners = BTreeMap::new();
        static_runners.insert("static-box".to_owned(), sample_runner(home_id, "m-static"));

        let mut store = DynamicRunnerStore::load(&runners_path).unwrap();
        assert!(store.entries().is_empty());

        // Refuses mutating static runner names.
        assert!(matches!(
            store.upsert(
                &static_runners,
                "static-box",
                sample_runner(home_id, "m-override")
            ),
            Err(RunnerStoreError::StaticRunner(name)) if name == "static-box"
        ));
        assert!(matches!(
            store.remove(&static_runners, "static-box"),
            Err(RunnerStoreError::StaticRunner(name)) if name == "static-box"
        ));

        // Persists dynamic runner with strict 0600 permissions.
        let dyn_entry = sample_runner(home_id, "m-dyn");
        store
            .upsert(&static_runners, "dyn-box", dyn_entry.clone())
            .unwrap();
        assert_eq!(
            fs::symlink_metadata(&runners_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        // Reload and verify merged precedence (static wins if same name ever exists on disk).
        let reloaded = DynamicRunnerStore::load(&runners_path).unwrap();
        assert_eq!(reloaded.entries().get("dyn-box"), Some(&dyn_entry));

        let mut colliding_dynamic = BTreeMap::new();
        colliding_dynamic.insert("static-box".to_owned(), sample_runner(home_id, "m-shadow"));
        colliding_dynamic.insert("dyn-box".to_owned(), dyn_entry.clone());
        let merged = merge_runners(&static_runners, &colliding_dynamic);
        assert_eq!(merged["static-box"].machine_id, "m-static");
        assert_eq!(merged["dyn-box"].machine_id, "m-dyn");

        // Remove dynamic runner cleanly.
        let removed = store.remove(&static_runners, "dyn-box").unwrap();
        assert_eq!(removed.machine_id, "m-dyn");
        assert!(matches!(
            store.remove(&static_runners, "dyn-box"),
            Err(RunnerStoreError::UnknownRunner(_))
        ));

        // Refuses symlinked runners.toml.
        let sym = root.join("sym-runners.toml");
        symlink(&runners_path, &sym).unwrap();
        assert!(DynamicRunnerStore::load(&sym).is_err());
    }

    #[test]
    fn build_runner_invite_derives_ws_or_wss_and_contains_no_secrets() {
        let cfg = HostConfig::parse(
            r#"
state_dir = "/var/lib/plak/state"
config_dir = "/etc/plak"
web_origin = "https://plak.example.test"
"#,
        )
        .unwrap();
        let home_id = "12345678-1234-4000-8000-123456789abc";
        let invite =
            build_runner_invite(&cfg, home_id, "PUBKEY_EXAMPLE", "workbox", None, None).unwrap();
        assert_eq!(invite.name, "workbox");
        assert_eq!(invite.home_id, home_id);
        assert_eq!(invite.host_public_key, "PUBKEY_EXAMPLE");
        assert_eq!(invite.deployment, "local");
        assert_eq!(invite.relay_base, "wss://plak.example.test");
        assert_eq!(
            invite.relay_url_template,
            format!("wss://plak.example.test/v1/local/{{fingerprint}}/{home_id}")
        );
        assert!(invite.command.contains("plak-runner init-edge"));
        assert!(invite.command.contains("--home-id"));
        assert!(invite.command.contains("--host-key PUBKEY_EXAMPLE"));
        assert!(
            invite
                .command
                .contains("--url-template 'wss://plak.example.test/v1/local/{fingerprint}/")
        );
        assert!(invite.command.contains("--name workbox"));

        // Refuses non-loopback plain ws:// relay base.
        assert!(
            build_runner_invite(
                &cfg,
                home_id,
                "PUBKEY_EXAMPLE",
                "workbox",
                Some("ws://remote.example.test:8787"),
                None,
            )
            .is_err()
        );

        // Refuses quotes/whitespace/port-0 in relay_base and invalid home_id UUIDs.
        assert_eq!(
            normalize_relay_base("wss://Example.Test:8443/").unwrap(),
            "wss://example.test:8443"
        );
        assert_eq!(
            normalize_relay_base("ws://[::1]:8787/").unwrap(),
            "ws://[::1]:8787"
        );
        assert!(normalize_relay_base("wss://ex'ample.test").is_err());
        assert!(normalize_relay_base("wss://example.test:0").is_err());
        assert!(normalize_relay_base("wss://example.test/extra").is_err());
        assert!(
            build_runner_invite(&cfg, "not-a-uuid", "PUBKEY_EXAMPLE", "workbox", None, None)
                .is_err()
        );
        assert!(
            build_runner_invite(
                &cfg,
                "12345678-1234-4000-8000-123456789abc'rm",
                "PUBKEY_EXAMPLE",
                "workbox",
                None,
                None,
            )
            .is_err()
        );
    }

    #[test]
    fn live_runners_upsert_reports_replaced_route_for_disconnect() {
        let (_dir, root) = private_tempdir();
        let runners_path = root.join("runners.toml");
        let home_id = "12345678-1234-4000-8000-123456789abc";
        let store = DynamicRunnerStore::load(&runners_path).unwrap();
        let live = LiveRunners::new(BTreeMap::new(), store, None);
        live.set_home_id(home_id.to_owned());

        let m1 = sample_runner(home_id, "machine-1");
        let m2 = sample_runner(home_id, "machine-2");

        // Initial insert reports no replaced route.
        assert_eq!(live.upsert_dynamic("box", m1.clone()).unwrap(), None);
        // Same-route update reports no replaced route.
        assert_eq!(live.upsert_dynamic("box", m1.clone()).unwrap(), None);
        // Re-pairing to a new machine reports the superseded entry with shares_route = false.
        let replaced = live.upsert_dynamic("box", m2.clone()).unwrap();
        assert_eq!(replaced, Some((m1.clone(), false)));

        // If another alias shares machine-2's route, replacing `box` back to machine-1 sets shares_route = true.
        assert_eq!(live.upsert_dynamic("box2", m2.clone()).unwrap(), None);
        let replaced_shared = live.upsert_dynamic("box", m1).unwrap();
        assert_eq!(replaced_shared, Some((m2, true)));
    }
}
