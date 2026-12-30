//! Operator CLI helpers for `bin/plak-host`:
//! - [`init_host_dir`]: initializes `state_dir`, `config_dir`, `host.toml`,
//!   empty `tokens.toml` (`0600`), random `cookie.key` (`0600`), Ed25519
//!   `runner-edge.key` (`0600`), and optional `runner-relay.token` (`0600`).
//! - [`unix_admin_request`]: HTTP/1.1 client over the `0600` Unix admin socket
//!   for `plak-host status | drain | backup` and local `/admin/*` commands.
//! - [`doctor_host`]: non-destructive diagnostic check of directories, private
//!   key permissions, lock status, and SQLite store inventory (never echoes secrets).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http::{Method, Request};
use http_body_util::{BodyExt as _, Full};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use plakd_core::runner::carrier;
use plakd_core::sql::{Database as _, NativeDatabase};
use plakd_wire_types::hosted_settings::{
    HostedProfile, HostedPromptVariant, HostedPrompts, HostedSettingsRevision, HostedTemplate,
    HostedToolPolicy,
};
use plakd_wire_types::topology::{Delegation, TemplateName, Tier};
use plakd_wire_types::{CompositionSelection, HostedSettings, ProtocolSelection};
use rusqlite::{Connection, OpenFlags};
use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use zeroize::Zeroizing;

use crate::auth::{AuthError, CookieKey, TokenStore};
use crate::config::{ConfigError, DEFAULT_LISTEN, HostConfig};
use crate::holder::{HostLock, HostLockError};
use crate::io_file::{
    ensure_private_dir, open_private_ro, reject_unsafe_path, validate_private_out_path,
    write_private,
};
use crate::lifecycle::inspect_stored_home_revision;
use crate::runner_link::RelayAuth;
use crate::runners::{
    DynamicRunnerStore, RunnerListEntry, RunnerListReply, RunnerRemoveReply, RunnerSource,
    RunnerStoreError, merge_runners,
};
use crate::storage::ActorStoreManager;

/// Failure running an operator helper command.
#[derive(Debug, thiserror::Error)]
pub enum OpsError {
    /// Configuration validation failed.
    #[error(transparent)]
    Config(#[from] ConfigError),
    /// Auth store or cookie key failed.
    #[error(transparent)]
    Auth(#[from] AuthError),
    /// Ed25519 key generation or decoding failed.
    #[error("runner edge key error: {0}")]
    Key(String),
    /// Atomic private-file write failed.
    #[error("private file write failed: {0}")]
    Write(#[from] plakous::auth::private_fs::WriteError),
    /// Target `host.toml` already exists and `overwrite` was `false`.
    #[error("refusing to overwrite existing host.toml: {}", .0.display())]
    AlreadyInitialized(PathBuf),
    /// Invalid HTTP method, path, or header for Unix admin client.
    #[error("invalid admin request: {0}")]
    InvalidRequest(String),
    /// HTTP exchange over the Unix admin socket failed.
    #[error("unix admin HTTP error: {0}")]
    Http(String),
    /// Dynamic `runners.toml` store failed.
    #[error(transparent)]
    Runners(#[from] RunnerStoreError),
    /// Underlying I/O error.
    #[error("operator I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Minimum recommended `RLIMIT_NOFILE` floor for `plak-host serve`.
pub const MIN_RECOMMENDED_NOFILE: u64 = 8_192;
/// Hard failure floor for `plak-host doctor` `RLIMIT_NOFILE` checks.
pub const MIN_REQUIRED_NOFILE: u64 = 1_024;
const NOFILE_PER_OPEN_ACTOR: u64 = 20;
const MACOS_OPEN_MAX_FALLBACK: u64 = 10_240;

/// Effective soft/hard `RLIMIT_NOFILE` values (`None` denotes `RLIM_INFINITY`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NofileLimits {
    /// Current soft limit (`rlim_cur`).
    pub soft: Option<u64>,
    /// Current hard limit (`rlim_max`).
    pub hard: Option<u64>,
}

/// Result of attempting to raise `RLIMIT_NOFILE` on `plak-host serve` startup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NofileRaiseOutcome {
    /// Target soft limit recommended for the configured `max_open_actors`.
    pub recommended: u64,
    /// Limits observed before the startup raise.
    pub before: NofileLimits,
    /// Limits observed after the startup raise.
    pub after: NofileLimits,
    /// True if `setrlimit` succeeded in raising the soft limit.
    pub raised: bool,
    /// True if the effective soft limit remains below `recommended`.
    pub below_recommended: bool,
}

/// Computes the recommended `RLIMIT_NOFILE` ceiling for `max_open_actors`.
#[must_use]
pub fn recommended_nofile(max_open_actors: usize) -> u64 {
    let scaled = u64::try_from(max_open_actors)
        .unwrap_or(u64::MAX)
        .saturating_mul(NOFILE_PER_OPEN_ACTOR);
    MIN_RECOMMENDED_NOFILE.max(scaled)
}

/// Reads the current process's soft and hard `RLIMIT_NOFILE` limits.
#[must_use]
pub fn current_nofile_limits() -> NofileLimits {
    let limit = getrlimit(Resource::Nofile);
    NofileLimits {
        soft: limit.current,
        hard: limit.maximum,
    }
}

/// Best-effort raises the current process's soft `RLIMIT_NOFILE` up to
/// [`recommended_nofile`] (clamped by the hard limit) without ever lowering an
/// already-higher soft limit or passing `RLIM_INFINITY` as the soft limit.
pub fn raise_nofile_for_serve(config: &HostConfig) -> NofileRaiseOutcome {
    let recommended = recommended_nofile(config.max_open_actors);
    let outcome = raise_nofile_with(
        recommended,
        cfg!(target_os = "macos"),
        current_nofile_limits,
        |soft, hard| {
            setrlimit(
                Resource::Nofile,
                Rlimit {
                    current: Some(soft),
                    maximum: hard,
                },
            )
        },
    );
    if outcome.below_recommended {
        tracing::warn!(
            target: "plakd_native::ops",
            nofile_soft = outcome.after.soft,
            nofile_hard = outcome.after.hard,
            recommended = outcome.recommended,
            max_open_actors = config.max_open_actors,
            "RLIMIT_NOFILE soft limit is below recommended ceiling; raise LimitNOFILE"
        );
    }
    outcome
}

fn raise_nofile_with(
    recommended: u64,
    is_macos: bool,
    mut get_limits: impl FnMut() -> NofileLimits,
    mut set_limits: impl FnMut(u64, Option<u64>) -> rustix::io::Result<()>,
) -> NofileRaiseOutcome {
    let before = get_limits();
    let mut raised = false;

    if let Some(current) = before.soft
        && current < recommended
    {
        // Always pass a finite soft target (never `None`/`RLIM_INFINITY`, which
        // fails with `EINVAL` on macOS).
        let target = before.hard.map_or(recommended, |max| recommended.min(max));
        if target > current {
            match set_limits(target, before.hard) {
                Ok(()) => raised = true,
                Err(rustix::io::Errno::INVAL) if is_macos && target > MACOS_OPEN_MAX_FALLBACK => {
                    let fallback = target.min(MACOS_OPEN_MAX_FALLBACK);
                    if fallback > current {
                        raised = set_limits(fallback, before.hard).is_ok();
                    }
                }
                Err(_) => {}
            }
        }
    }

    let after = get_limits();
    let below_recommended = after.soft.is_some_and(|soft| soft < recommended);
    NofileRaiseOutcome {
        recommended,
        before,
        after,
        raised,
        below_recommended,
    }
}

/// Evaluates an effective `RLIMIT_NOFILE` ceiling (`None` = unlimited) for
/// `plak-host doctor`.
///
/// Fails (`ok: false`) only when `< 1024`; passes (`ok: true`) when `>= 1024`
/// or unlimited, with an explicit advisory when below [`recommended_nofile`].
#[must_use]
pub fn check_nofile_limit(
    effective: Option<u64>,
    max_open_actors: usize,
    source: &str,
) -> DoctorCheck {
    let recommended = recommended_nofile(max_open_actors);
    let (ok, detail) = match effective {
        None => (true, format!("unlimited ({source})")),
        Some(limit) if limit < MIN_REQUIRED_NOFILE => (
            false,
            format!(
                "{limit} ({source}; must be >= {MIN_REQUIRED_NOFILE}, recommended >= {recommended} for max_open_actors={max_open_actors} + live backups)"
            ),
        ),
        Some(limit) if limit < recommended => (
            true,
            format!(
                "{limit} ({source}; advisory: raise LimitNOFILE to >= {recommended} for max_open_actors={max_open_actors} + live backups)"
            ),
        ),
        Some(limit) => (true, format!("{limit} ({source})")),
    };
    DoctorCheck {
        name: "nofile".to_owned(),
        ok,
        detail,
    }
}

/// Tri-state representation of an `RLIMIT_NOFILE` field on [`HostStatus`]:
/// distinguishes fields omitted by older daemons from explicit JSON `null`
/// (`RLIM_INFINITY`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ReportedNofile {
    /// Field was omitted by an older daemon.
    #[default]
    Unknown,
    /// Daemon reported `RLIM_INFINITY` (JSON `null`).
    Unlimited,
    /// Daemon reported a finite open-file limit.
    Limit(u64),
}

impl ReportedNofile {
    /// Converts a kernel `getrlimit` value (`None` = `RLIM_INFINITY`) into a
    /// reported status value.
    #[must_use]
    pub const fn from_rlimit(limit: Option<u64>) -> Self {
        match limit {
            Some(value) => Self::Limit(value),
            None => Self::Unlimited,
        }
    }

    const fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

impl Serialize for ReportedNofile {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match *self {
            Self::Limit(value) => serializer.serialize_u64(value),
            Self::Unlimited | Self::Unknown => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for ReportedNofile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        Option::<u64>::deserialize(deserializer).map(Self::from_rlimit)
    }
}

/// JSON payload returned by `GET /_host/status` on the Unix admin socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct HostStatus {
    /// Process ID of the running host.
    pub pid: u32,
    /// Host package version.
    pub version: String,
    /// Admitted stable Home UUID.
    pub home_id: String,
    /// Milliseconds elapsed since host start.
    pub uptime_ms: u64,
    /// Currently open Tree actor count.
    pub open_trees: usize,
    /// Currently open Line actor count.
    pub open_lines: usize,
    /// Currently open `/wire` client WebSocket count.
    pub active_ws_sockets: usize,
    /// Configured state directory path.
    pub state_dir: String,
    /// Bound TCP listener address.
    pub listen_addr: String,
    /// Running host soft `RLIMIT_NOFILE`.
    #[serde(default, skip_serializing_if = "ReportedNofile::is_unknown")]
    pub nofile_soft: ReportedNofile,
    /// Running host hard `RLIMIT_NOFILE`.
    #[serde(default, skip_serializing_if = "ReportedNofile::is_unknown")]
    pub nofile_hard: ReportedNofile,
}

/// JSON payload returned by `POST /_host/drain` on the Unix admin socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DrainReply {
    /// Always `"draining"`.
    pub status: String,
    /// Drain quiescence timeout in milliseconds.
    pub timeout_ms: u64,
    /// Whether immediate cut was requested.
    pub cut: bool,
}

/// JSON payload returned by `POST /_host/backup` on the Unix admin socket.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct BackupReply {
    /// Path to the created atomic snapshot directory.
    pub path: String,
    /// Number of SQLite databases snapshotted.
    pub databases_copied: usize,
    /// Whether `settings.json` was exported into the snapshot.
    pub included_settings: bool,
    /// Number of older snapshots pruned to honor retention.
    pub pruned: usize,
}

/// Options for [`init_host_dir`].
#[derive(Clone, Debug)]
pub struct InitHostOptions {
    /// Absolute path to the host state directory (`0700`).
    pub state_dir: PathBuf,
    /// Absolute path to the host config directory (`0700`).
    pub config_dir: PathBuf,
    /// TCP bind address (`<ip>:<port>`, non-wildcard). Defaults to `127.0.0.1:8787`.
    pub listen: String,
    /// Browser origin (`https://...` or loopback `http://127.0.0.1:<port>`).
    pub web_origin: String,
    /// Optional explicit Unix admin socket path (defaults to `<state_dir>/admin.sock`).
    pub admin_socket: Option<PathBuf>,
    /// Generate an initial `0600` random `runner-relay.token` if missing.
    pub generate_relay_token: bool,
    /// Allow overwriting an existing `host.toml`.
    pub overwrite_config: bool,
}

/// Non-secret summary returned by [`init_host_dir`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitHostReport {
    /// Path to the written `host.toml`.
    pub config_path: PathBuf,
    /// Path to `tokens.toml` (`0600`).
    pub tokens_path: PathBuf,
    /// Path to `cookie.key` (`0600`).
    pub cookie_key_path: PathBuf,
    /// Path to `runner-edge.key` (`0600`).
    pub runner_edge_key_path: PathBuf,
    /// Public Ed25519 key (base64url SPKI) corresponding to `runner-edge.key`.
    pub runner_edge_public_key: String,
    /// Path to `runner-relay.token` (`0600`) if generated or already present.
    pub runner_relay_token_path: Option<PathBuf>,
    /// Seeded or existing stable Home UUID, if initialized.
    pub home_id: Option<String>,
}

/// Initializes a native host state/config directory pair with strict `0700`/`0600`
/// permissions, empty `tokens.toml`, random `cookie.key`, Ed25519 `runner-edge.key`,
/// optional `runner-relay.token`, and a validated `host.toml`.
pub fn init_host_dir(options: &InitHostOptions) -> Result<InitHostReport, OpsError> {
    init_host_dir_with(options, None, None, None, None)
}

/// As [`init_host_dir`], with optional endpoints, runner pairing hint, and
/// Home identity seeding (`Some((lock, requested_home_id))` seeds a fresh
/// `home.sqlite3` with `requested_home_id` or an auto-generated lowercase UUID v4,
/// or verifies/preserves the existing Home UUID).
pub fn init_host_dir_with(
    options: &InitHostOptions,
    gateway_url: Option<&str>,
    assets_dir: Option<&Path>,
    deployment: Option<&str>,
    seed: Option<(&HostLock, Option<&str>)>,
) -> Result<InitHostReport, OpsError> {
    ensure_private_dir(&options.state_dir)?;
    ensure_private_dir(&options.config_dir)?;

    let config_path = options.config_dir.join("host.toml");
    reject_unsafe_path(&config_path)?;
    if config_path.exists() && !options.overwrite_config {
        return Err(OpsError::AlreadyInitialized(config_path));
    }

    let tokens_path = options.config_dir.join("tokens.toml");
    if tokens_path.exists() {
        let _ = TokenStore::load(&tokens_path)?;
    } else {
        write_private(&tokens_path, b"version = 1\ntokens = []\n")?;
    }

    let cookie_key_path = options.config_dir.join("cookie.key");
    let _ = CookieKey::load_or_create(&cookie_key_path)?;

    let runner_edge_key_path = options.config_dir.join("runner-edge.key");
    let edge_priv = if runner_edge_key_path.exists() {
        let raw = crate::io_file::read_private_bytes(&runner_edge_key_path, 4_096)?;
        let text = std::str::from_utf8(&raw)
            .map_err(|_| OpsError::Key("runner-edge.key is not UTF-8".to_owned()))?;
        Zeroizing::new(text.trim().to_owned())
    } else {
        let generated = Zeroizing::new(
            carrier::generate_key().map_err(|error| OpsError::Key(error.to_string()))?,
        );
        write_private(
            &runner_edge_key_path,
            format!("{}\n", generated.as_str()).as_bytes(),
        )?;
        generated
    };
    let cert_key = carrier::private_key(edge_priv.as_str())
        .map_err(|error| OpsError::Key(error.to_string()))?;
    let runner_edge_public_key = carrier::printed_public_key(&cert_key);

    let relay_path = options.config_dir.join("runner-relay.token");
    let runner_relay_token_path = if relay_path.exists() {
        Some(relay_path)
    } else if options.generate_relay_token {
        let mut raw = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut *raw).map_err(|error| OpsError::Io(io::Error::other(error)))?;
        let token = Zeroizing::new(URL_SAFE_NO_PAD.encode(*raw));
        write_private(&relay_path, format!("{}\n", token.as_str()).as_bytes())?;
        Some(relay_path)
    } else {
        None
    };

    let listen = if options.listen.is_empty() {
        DEFAULT_LISTEN
    } else {
        options.listen.as_str()
    };
    let mut rendered = format!(
        "state_dir = {}\nconfig_dir = {}\nlisten = {}\nweb_origin = {}\n",
        toml_quote(&options.state_dir.display().to_string()),
        toml_quote(&options.config_dir.display().to_string()),
        toml_quote(listen),
        toml_quote(&options.web_origin),
    );
    if let Some(admin_socket) = &options.admin_socket {
        let _ = writeln!(
            rendered,
            "admin_socket = {}",
            toml_quote(&admin_socket.display().to_string())
        );
    }

    if let Some(url) = gateway_url {
        let _ = writeln!(rendered, "gateway_url = {}", toml_quote(url));
    }
    if let Some(path) = assets_dir {
        let _ = writeln!(
            rendered,
            "assets_dir = {}",
            toml_quote(&path.display().to_string())
        );
    }
    if let Some(name) = deployment {
        // Deployment is a route component, not a global listener restriction.
        if !(1..=63).contains(&name.len())
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(io::Error::other("invalid runner deployment name").into());
        }
        let _ = writeln!(
            rendered,
            "# Runner relay route: /v1/{name}/<machine>/<home>"
        );
    }

    // Validate before persisting so init never writes an invalid host.toml.
    let _ = HostConfig::parse(&rendered)?;
    let home_id = if let Some((lock, requested_id)) = seed {
        if lock.path() != HostLock::lock_path(&options.state_dir) {
            return Err(io::Error::other("wrong state directory lock").into());
        }
        Some(seed_or_preserve_home_id(&options.state_dir, requested_id)?)
    } else {
        inspect_home_id(&options.state_dir.join("home.sqlite3"))
    };
    write_private(&config_path, rendered.as_bytes())?;

    Ok(InitHostReport {
        config_path,
        tokens_path,
        cookie_key_path,
        runner_edge_key_path,
        runner_edge_public_key,
        runner_relay_token_path,
        home_id,
    })
}

/// Seeds a fresh Home through normal admission (auto-generating a lowercase
/// UUID v4 when `requested_id` is `None`), or verifies/preserves an existing
/// Home's stable UUID. Never rewrites an existing Home ID.
fn seed_or_preserve_home_id(state: &Path, requested_id: Option<&str>) -> io::Result<String> {
    let requested = match requested_id {
        Some(raw) => Some(
            uuid::Uuid::parse_str(raw)
                .map_err(|_| io::Error::other("invalid Home UUID"))?
                .to_string(),
        ),
        None => None,
    };
    let path = state.join("home.sqlite3");
    reject_unsafe_path(&path)?;
    if path.try_exists()? {
        let existing = inspect_home_id(&path)
            .ok_or_else(|| io::Error::other("existing Home database has no readable home_id"))?;
        if let Some(expected) = requested
            && existing != expected
        {
            return Err(io::Error::other("existing Home does not match --home-id"));
        }
        return Ok(existing);
    }
    let id = requested.unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let stores = ActorStoreManager::new(state).map_err(io::Error::other)?;
    let db = stores.open_home().map_err(io::Error::other)?;
    plakd_core::home::Home::open(&*db, &id, crate::alarms::now_unix_ms())
        .map_err(|_| io::Error::other("Home admission failed"))?;
    let _ = db.checkpoint_truncate();
    Ok(id)
}

/// Check key encoding as well as private file permissions.
pub fn check_runner_key(path: &Path) -> io::Result<()> {
    let _ =
        read_runner_edge_public_key(path).map_err(|error| io::Error::other(error.to_string()))?;
    Ok(())
}

/// Reads the `0600` Ed25519 runner edge private key inside a `Zeroizing`
/// buffer and returns ONLY its printed public key (base64url SPKI).
pub fn read_runner_edge_public_key(path: &Path) -> Result<String, OpsError> {
    let raw = crate::io_file::read_private_bytes(path, 4_096)?;
    let text = std::str::from_utf8(&raw)
        .map_err(|_| OpsError::Key("runner-edge.key is not UTF-8".to_owned()))?;
    let trimmed = Zeroizing::new(text.trim().to_owned());
    let cert_key =
        carrier::private_key(trimmed.as_str()).map_err(|error| OpsError::Key(error.to_string()))?;
    Ok(carrier::printed_public_key(&cert_key))
}

/// Pre-validates that `path` is a safe destination for [`write_private_file`]
/// (absolute, no `..`, no symlinks, owner-only `0700` parent directory if it
/// already exists, non-directory target).
pub fn precheck_private_out_path(path: &Path) -> Result<(), OpsError> {
    validate_private_out_path(path)?;
    Ok(())
}

/// Atomically writes `bytes` to `path` at mode `0600` (`O_NOFOLLOW`, owner-only
/// `0700` parent directory, temp + fsync + rename + dir fsync).
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), OpsError> {
    write_private(path, bytes)?;
    Ok(())
}

/// Validates a [`HostedSettings`] document against `plakd_core`'s real
/// `HomeTransaction::put_settings` / `admit_hosted_settings` validator using an
/// in-memory SQLite Home store.
pub fn validate_hosted_settings(settings: &HostedSettings) -> Result<(), OpsError> {
    let conn = Connection::open_in_memory()
        .map_err(|error| OpsError::InvalidRequest(format!("settings validator failed: {error}")))?;
    let db = NativeDatabase::hosted(conn);
    let home = plakd_core::home::Home::open(&db, "00000000-0000-4000-8000-000000000000", 0)
        .map_err(|error| OpsError::InvalidRequest(format!("settings validator failed: {error}")))?;
    db.transaction(|tx| home.bind(tx)?.put_settings(0, settings))
        .map_err(|error| OpsError::InvalidRequest(format!("invalid settings: {error}")))?;
    Ok(())
}

/// Refuses `settings` with a template that its line would refuse at its first
/// prompt, unless the host has it already, in its `stored` settings, and no
/// profile newly reaches it or newly starts from it. Answers with the faults
/// of those. The host itself stores a template that no session can use.
pub fn admit_templates(
    settings: &HostedSettings,
    stored: Option<&HostedSettings>,
) -> Result<Vec<String>, OpsError> {
    plakd_core::line::setup::admit_templates(settings, stored)
        .map_err(|error| OpsError::InvalidRequest(format!("invalid settings: {error}")))
}

/// Parses and validates a raw JSON string as a [`HostedSettings`] document
/// against `plakd_core`'s real validator.
pub fn validate_hosted_settings_json(json_text: &str) -> Result<HostedSettings, OpsError> {
    let settings: HostedSettings = serde_json::from_str(json_text)
        .map_err(|error| OpsError::InvalidRequest(format!("invalid settings JSON: {error}")))?;
    validate_hosted_settings(&settings)?;
    Ok(settings)
}

/// Builds a minimal valid `revision: 1` [`HostedSettings`] document from
/// `--principal` values and optional `--account <kind>=<name>[:<model>]` specs,
/// validated through [`validate_hosted_settings`] (`plakd_core`'s real validator)
/// and [`admit_templates`].
pub fn build_minimal_settings(
    principals: &[String],
    accounts: &[String],
) -> Result<HostedSettings, OpsError> {
    if principals.is_empty() {
        return Err(OpsError::InvalidRequest(
            "at least one --principal is required".to_owned(),
        ));
    }
    let mut templates = BTreeMap::new();
    let mut ordered_names = Vec::new();

    if accounts.is_empty() {
        ordered_names.push("lead".to_owned());
        let (kind, model, effort) = canonical_provider_kind("openai")?;
        templates.insert(
            "lead".to_owned(),
            default_hosted_template(kind, model, effort, "Default lead template"),
        );
    } else {
        for spec in accounts {
            let (kind_raw, rest) = spec.split_once('=').ok_or_else(|| {
                OpsError::InvalidRequest(format!(
                    "invalid --account '{spec}': expected KIND=NAME or KIND=NAME:MODEL"
                ))
            })?;
            let (canonical_kind, default_model, effort) = canonical_provider_kind(kind_raw)?;
            let (name, model) = match rest.split_once(':') {
                Some((n, m)) => {
                    if m.trim().is_empty() || m.chars().any(|c| c.is_whitespace() || c.is_control())
                    {
                        return Err(OpsError::InvalidRequest(format!(
                            "invalid model in --account '{spec}'"
                        )));
                    }
                    (n, m)
                }
                None => (rest, default_model),
            };
            TemplateName::parse(name).map_err(|error| {
                OpsError::InvalidRequest(format!(
                    "invalid template name in --account '{spec}': {error}"
                ))
            })?;
            if templates.contains_key(name) {
                return Err(OpsError::InvalidRequest(format!(
                    "duplicate template name '{name}' in --account flags"
                )));
            }
            ordered_names.push(name.to_owned());
            templates.insert(
                name.to_owned(),
                default_hosted_template(
                    canonical_kind,
                    model,
                    effort,
                    &format!("{name} ({canonical_kind})"),
                ),
            );
        }
    }

    let root = ordered_names.first().cloned();
    let working_set = ordered_names.into_iter().skip(1).collect();

    let settings = HostedSettings {
        revision: HostedSettingsRevision,
        default_profile: HostedProfile {
            root,
            working_set,
            root_composition: None,
            display_name: None,
            summary: None,
            tags: Vec::new(),
        },
        profiles: BTreeMap::new(),
        templates,
        prompts: HostedPrompts {
            variant: HostedPromptVariant::Parity,
        },
        tools: HostedToolPolicy {
            web_search_max_uses: 1,
            web_search_allowed_domains: Vec::new(),
            web_search_blocked_domains: Vec::new(),
            x_search_allowed_handles: Vec::new(),
        },
        principals: principals.to_vec(),
        subagents: false,
        max_model_rounds: 16,
        compaction_enabled: false,
        compaction_trigger_percent: None,
        openai_compat: None,
        api: plakd_wire_types::hosted_settings::HostedApiSettings::default(),
        orchestration: plakd_wire_types::hosted_settings::HostedOrchestrationSettings::default(),
        line_tools: None,
    };

    validate_hosted_settings(&settings)?;
    admit_templates(&settings, None)?;
    Ok(settings)
}

/// The account kind that `kind` names, the model its template gets unless the
/// user names one, and its effort where the route requires one.
fn canonical_provider_kind(
    kind: &str,
) -> Result<(&'static str, &'static str, Option<&'static str>), OpsError> {
    match kind {
        "openai" => Ok(("openai", "gpt-5.6-luna", Some("low"))),
        "codex" | "chatgpt" => Ok(("codex", "gpt-5.6-luna", None)),
        "anthropic" => Ok(("anthropic", "claude-sonnet-5-5", Some("low"))),
        "claude" => Ok(("claude", "claude-sonnet-5-5", None)),
        "grok" | "supergrok" | "xai-oauth" => Ok(("grok", "grok-4.6", None)),
        "xai-api" => Ok(("xai-api", "grok-4.6", Some("low"))),
        "openrouter" => Ok(("openrouter", "openai/gpt-5.6-luna", None)),
        _ => Err(OpsError::InvalidRequest(format!(
            "unsupported account kind '{kind}' (expected one of: openai, codex, anthropic, claude, grok, xai-api, openrouter)"
        ))),
    }
}

fn default_hosted_template(
    account: &str,
    model: &str,
    effort: Option<&str>,
    description: &str,
) -> HostedTemplate {
    HostedTemplate {
        account: account.to_owned(),
        model: model.to_owned(),
        effort: effort.map(str::to_owned),
        processing_tier: None,
        composition: CompositionSelection::Direct,
        protocol: ProtocolSelection::Auto,
        description: description.to_owned(),
        max_tier: Tier::Mutate,
        tools: Vec::new(),
        spawns: Vec::new(),
        runner: None,
        may_adopt: false,
        delegation: Delegation::Explicit,
        cost_tier: None,
        max_turns: None,
        compaction_trigger_percent: None,
        requires_native_mint: false,
        show_model: false,
        display_name: None,
        summary: None,
        tags: Vec::new(),
    }
}

fn toml_quote(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| format!("\"{value}\""))
}

/// HTTP response returned by [`unix_admin_request`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminHttpResponse {
    /// HTTP status code.
    pub status: u16,
    /// Lowercase response headers.
    pub headers: Vec<(String, String)>,
    /// Raw response body bytes.
    pub body: Vec<u8>,
}

impl AdminHttpResponse {
    /// Decodes the response body as UTF-8 text.
    pub fn body_text(&self) -> Result<&str, std::str::Utf8Error> {
        std::str::from_utf8(&self.body)
    }

    /// Returns the first header value matching `name` (case-insensitive).
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Sends one HTTP/1.1 request over the private `0600` Unix admin socket.
pub async fn unix_admin_request(
    socket_path: &Path,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
) -> Result<AdminHttpResponse, OpsError> {
    if !path.starts_with('/') {
        return Err(OpsError::InvalidRequest(
            "path must start with '/'".to_owned(),
        ));
    }
    let method = Method::from_bytes(method.as_bytes())
        .map_err(|_| OpsError::InvalidRequest("invalid HTTP method".to_owned()))?;
    let stream = UnixStream::connect(socket_path).await?;
    let (mut sender, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| OpsError::Http(error.to_string()))?;
    let conn_task = tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut builder = Request::builder()
        .method(method)
        .uri(path)
        .header(http::header::HOST, "localhost");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let payload = body.map_or_else(Bytes::new, Bytes::copy_from_slice);
    let request = builder
        .body(Full::new(payload))
        .map_err(|error| OpsError::InvalidRequest(error.to_string()))?;

    let response = sender
        .send_request(request)
        .await
        .map_err(|error| OpsError::Http(error.to_string()))?;
    let status = response.status().as_u16();
    let resp_headers = response
        .headers()
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_owned(), v.to_str().ok()?.to_owned())))
        .collect();
    let collected = response
        .into_body()
        .collect()
        .await
        .map_err(|error| OpsError::Http(error.to_string()))?;
    conn_task.abort();

    Ok(AdminHttpResponse {
        status,
        headers: resp_headers,
        body: collected.to_bytes().to_vec(),
    })
}

/// One diagnostic check item produced by [`doctor_host`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DoctorCheck {
    /// Fixed check name.
    pub name: String,
    /// Whether the check passed.
    pub ok: bool,
    /// Non-secret diagnostic summary.
    pub detail: String,
}

/// Complete non-secret report produced by [`doctor_host`].
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct DoctorReport {
    /// True when every check passed.
    pub ok: bool,
    /// True when `host.lock` is currently held by a running process.
    pub host_running: bool,
    /// Persisted Home UUID if `home.sqlite3` exists and is readable.
    pub home_id: Option<String>,
    /// Persisted Home schema revision if `home.sqlite3` exists.
    pub home_revision: Option<u64>,
    /// Number of persisted Tree SQLite stores.
    pub persisted_trees: usize,
    /// Number of persisted Line SQLite stores.
    pub persisted_lines: usize,
    /// Individual check outcomes.
    pub checks: Vec<DoctorCheck>,
}

/// Performs non-destructive health and permission checks on a native host
/// installation without printing or returning any secret values.
pub fn doctor_host(config: &HostConfig) -> DoctorReport {
    let mut checks = Vec::new();
    let mut push = |name: &str, ok: bool, detail: String| {
        checks.push(DoctorCheck {
            name: name.to_owned(),
            ok,
            detail,
        });
    };

    check_dir_0700("state_dir", &config.state_dir, &mut push);
    check_dir_0700("config_dir", &config.config_dir, &mut push);

    // Check tokens.toml
    match TokenStore::load(&config.tokens_file) {
        Ok(store) => push(
            "tokens_file",
            true,
            format!("{} active token(s)", store.list_tokens().len()),
        ),
        Err(error) => push("tokens_file", false, error.to_string()),
    }

    // Check cookie.key
    match CookieKey::load(&config.cookie_key_file) {
        Ok(_) => push(
            "cookie_key_file",
            true,
            "present (0600, 32 bytes)".to_owned(),
        ),
        Err(error) => push("cookie_key_file", false, error.to_string()),
    }

    // Check runner-edge.key
    match open_private_ro(&config.runner_edge_key_file) {
        Ok(_) => push("runner_edge_key_file", true, "present (0600)".to_owned()),
        Err(error) if config.runners.is_empty() && error.kind() == io::ErrorKind::NotFound => {
            push("runner_edge_key_file", true, "not configured".to_owned());
        }
        Err(error) => push("runner_edge_key_file", false, error.to_string()),
    }

    // Check runner-relay.token
    match RelayAuth::load_file(&config.runner_relay_token_file) {
        Ok(_) => push("runner_relay_token_file", true, "valid (0600)".to_owned()),
        Err(error) if config.runners.is_empty() => {
            push(
                "runner_relay_token_file",
                true,
                format!("optional ({error})"),
            );
        }
        Err(error) => push("runner_relay_token_file", false, error.to_string()),
    }

    // Check optional dynamic runners.toml
    match fs::symlink_metadata(&config.runners_file) {
        Ok(_) => match DynamicRunnerStore::load(&config.runners_file) {
            Ok(store) => push(
                "runners_file",
                true,
                format!("{} dynamic runner(s) (0600)", store.entries().len()),
            ),
            Err(error) => push("runners_file", false, error.to_string()),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            push("runners_file", true, "not created yet".to_owned());
        }
        Err(error) => push("runners_file", false, error.to_string()),
    }

    // Check optional gateway key file
    if let Some(gw_key) = &config.gateway_key_file {
        match open_private_ro(gw_key) {
            Ok(_) => push("gateway_key_file", true, "present (0600)".to_owned()),
            Err(error) => push("gateway_key_file", false, error.to_string()),
        }
    }

    // Check whether host.lock is currently held without leaving a lock behind.
    let host_running = match HostLock::acquire(&config.state_dir) {
        Ok(lock) => {
            drop(lock);
            false
        }
        Err(HostLockError::Busy { .. }) => true,
        Err(error) => {
            push("host_lock", false, error.to_string());
            false
        }
    };

    // Check admin socket permissions when present.
    match fs::symlink_metadata(&config.admin_socket) {
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            let ok = meta.file_type().is_socket() && mode == 0o600;
            push(
                "admin_socket",
                ok,
                format!("mode {mode:04o}, socket={}", meta.file_type().is_socket()),
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            push(
                "admin_socket",
                !host_running,
                if host_running {
                    "missing while host is running".to_owned()
                } else {
                    "not bound (host stopped)".to_owned()
                },
            );
        }
        Err(error) => push("admin_socket", false, error.to_string()),
    }

    let nofile = current_nofile_limits();
    checks.push(check_nofile_limit(
        nofile.hard,
        config.max_open_actors,
        "environment hard limit",
    ));

    let home_db = config.state_dir.join("home.sqlite3");
    let home_revision = inspect_stored_home_revision(&home_db);
    let home_id = inspect_home_id(&home_db);
    let (persisted_trees, persisted_lines) = ActorStoreManager::new(&config.state_dir)
        .and_then(|mgr| mgr.list_persisted_actors())
        .map_or((0, 0), |p| (p.trees.len(), p.lines.len()));

    let ok = checks.iter().all(|c| c.ok);
    DoctorReport {
        ok,
        host_running,
        home_id,
        home_revision,
        persisted_trees,
        persisted_lines,
        checks,
    }
}

fn check_dir_0700(name: &str, path: &Path, push: &mut impl FnMut(&str, bool, String)) {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            push(name, false, "must not be a symlink".to_owned());
        }
        Ok(meta) if !meta.is_dir() => {
            push(name, false, "not a directory".to_owned());
        }
        Ok(meta) => {
            let mode = meta.permissions().mode() & 0o777;
            let ok = mode.trailing_zeros() >= 6;
            push(name, ok, format!("mode {mode:04o}"));
        }
        Err(error) => push(name, false, error.to_string()),
    }
}

/// Lists merged static (`host.toml`) + dynamic (`runners.toml`) runners offline
/// without contacting a running host (`online: None`).
pub fn list_runners_offline(config: &HostConfig) -> Result<RunnerListReply, OpsError> {
    let dynamic = DynamicRunnerStore::load(&config.runners_file)?;
    let merged = merge_runners(&config.runners, dynamic.entries());
    let home_db = config.state_dir.join("home.sqlite3");
    let home_id = inspect_home_id(&home_db).unwrap_or_default();
    let pins = inspect_runner_pins(&home_db);
    let runners = merged
        .into_iter()
        .map(|(name, entry)| {
            let source = if config.runners.contains_key(&name) {
                RunnerSource::Static
            } else {
                RunnerSource::Dynamic
            };
            let pinned = pins
                .get(&name)
                .is_some_and(|machine| machine == &entry.machine_id);
            RunnerListEntry {
                name,
                source,
                relay: entry.relay,
                runner_id: entry.runner_id,
                machine_id: entry.machine_id,
                os: entry.os,
                pinned,
                online: None,
                channels: None,
                channel_cap: None,
            }
        })
        .collect();
    Ok(RunnerListReply { home_id, runners })
}

/// Removes a dynamic runner from `runners.toml` and unpairs its Home SQLite
/// pin offline while holding `HostLock` (refusing static `host.toml` entries
/// and runners with active sessions).
pub fn remove_dynamic_runner_offline(
    config: &HostConfig,
    name: &str,
    lock: &HostLock,
) -> Result<RunnerRemoveReply, OpsError> {
    if lock.path() != HostLock::lock_path(&config.state_dir) {
        return Err(io::Error::other("wrong state directory lock").into());
    }
    if config.runners.contains_key(name) {
        return Err(RunnerStoreError::StaticRunner(name.to_owned()).into());
    }
    let mut store = DynamicRunnerStore::load(&config.runners_file)?;
    if !store.entries().contains_key(name) {
        return Err(RunnerStoreError::UnknownRunner(name.to_owned()).into());
    }

    let home_db = config.state_dir.join("home.sqlite3");
    if home_db.try_exists()?
        && let Some(home_id) = inspect_home_id(&home_db)
    {
        let stores = ActorStoreManager::new(&config.state_dir).map_err(io::Error::other)?;
        let db = stores.open_home().map_err(io::Error::other)?;
        let home = plakd_core::home::Home::open(&*db, &home_id, crate::alarms::now_unix_ms())
            .map_err(|error| io::Error::other(format!("home open failed: {error}")))?;
        let active_sessions = db
            .transaction::<_, plakd_core::Error>(|tx| {
                let htx = home.bind(tx)?;
                let Some(pin) = htx.runner_pin(name)? else {
                    return Ok(false);
                };
                if htx.runner_has_live_sessions(name)? {
                    return Ok(true);
                }
                let _ = htx.apply_pairing_proof(
                    plakd_core::home::PairingChange::Unpair(name),
                    Some(&pin),
                    &plakd_core::home::PairingProof::TerminalJobs(pin.clone()),
                )?;
                Ok(false)
            })
            .map_err(|error| io::Error::other(format!("home unpair failed: {error}")))?;
        let _ = db.checkpoint_truncate();
        if active_sessions {
            return Err(OpsError::InvalidRequest(format!(
                "runner '{name}' has active sessions and cannot be removed"
            )));
        }
    }

    let _ = store.remove(&config.runners, name)?;
    Ok(RunnerRemoveReply {
        name: name.to_owned(),
        removed: true,
        disconnected: false,
    })
}

fn inspect_runner_pins(path: &Path) -> BTreeMap<String, String> {
    let Ok(conn) = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    ) else {
        return BTreeMap::new();
    };
    let Ok(mut stmt) = conn.prepare("SELECT name, pin FROM home_runner_pin") else {
        return BTreeMap::new();
    };
    let Ok(rows) = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    }) else {
        return BTreeMap::new();
    };
    let mut pins = BTreeMap::new();
    for row in rows.flatten() {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&row.1)
            && let Some(machine) = val.get("machine").and_then(|v| v.as_str())
        {
            pins.insert(row.0, machine.to_owned());
        }
    }
    pins
}

/// Reads the persisted Home UUID from `home.sqlite3` read-only (`O_NOFOLLOW`),
/// returning `None` if the file does not exist or has no admitted identity.
#[must_use]
pub fn inspect_home_id(path: &Path) -> Option<String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .ok()?;
    conn.query_row(
        "SELECT id FROM home_identity WHERE singleton = 1",
        [],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let canonical = fs::canonicalize(dir.path()).unwrap();
        fs::set_permissions(&canonical, fs::Permissions::from_mode(0o700)).unwrap();
        (dir, canonical)
    }

    #[test]
    fn init_host_dir_and_doctor_succeed_with_0600_secrets() {
        let (_dir, root) = private_tempdir();
        let opts = InitHostOptions {
            state_dir: root.join("state"),
            config_dir: root.join("config"),
            listen: "127.0.0.1:8787".to_owned(),
            web_origin: "http://127.0.0.1:8787".to_owned(),
            admin_socket: None,
            generate_relay_token: true,
            overwrite_config: false,
        };
        let report = init_host_dir(&opts).unwrap();
        assert!(report.config_path.exists());
        assert!(report.tokens_path.exists());
        assert!(report.cookie_key_path.exists());
        assert!(report.runner_edge_key_path.exists());
        assert!(report.runner_relay_token_path.as_ref().unwrap().exists());
        assert_ne!(report.runner_edge_public_key, "");

        for secret_file in [
            &report.config_path,
            &report.tokens_path,
            &report.cookie_key_path,
            &report.runner_edge_key_path,
            report.runner_relay_token_path.as_ref().unwrap(),
        ] {
            let mode = fs::symlink_metadata(secret_file)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "{}", secret_file.display());
        }

        // Second init refuses overwrite unless overwrite_config = true.
        assert!(matches!(
            init_host_dir(&opts),
            Err(OpsError::AlreadyInitialized(_))
        ));

        let loaded = HostConfig::load(&report.config_path).unwrap();
        let doctor = doctor_host(&loaded);
        assert!(doctor.ok, "{doctor:?}");
        assert!(!doctor.host_running);
    }

    /// Settings whose one template, `lead`, is of `kind` with `effort`.
    fn with_effort(kind: &str, effort: Option<&str>) -> HostedSettings {
        let principal = ["alice@example.test".to_owned()];
        let mut settings = build_minimal_settings(&principal, &[format!("{kind}=lead")]).unwrap();
        settings.templates.get_mut("lead").unwrap().effort = effort.map(str::to_owned);
        settings
    }

    #[test]
    fn a_template_with_an_effort_its_route_never_sends_is_refused() {
        for (kind, admitted, refused) in [
            ("codex", "low medium high xhigh max", "none ultra"),
            ("claude", "low medium high xhigh max", "none ultra"),
            ("grok", "low medium high xhigh", "none max ultra"),
            ("grok=lead:grok-4.5", "low medium high", "xhigh"),
            ("openrouter", "low medium high xhigh max ultra", "none"),
        ] {
            let (kind, model) = kind.split_once("=lead:").unwrap_or((kind, ""));
            let admits = |effort| {
                let mut settings = with_effort(kind, effort);
                if !model.is_empty() {
                    settings.templates.get_mut("lead").unwrap().model = model.to_owned();
                }
                admit_templates(&settings, None).is_ok()
            };
            assert!(admits(None), "{kind} {model}");
            for effort in admitted.split(' ') {
                assert!(admits(Some(effort)), "{kind} {model} {effort}");
            }
            for effort in refused.split(' ') {
                assert!(!admits(Some(effort)), "{kind} {model} {effort}");
            }
        }
    }

    /// A template that was stored before its route's table changed blocks no
    /// other change, and only that one passes.
    #[test]
    fn a_template_the_host_has_already_is_refused_only_once_it_changes() {
        let stored = with_effort("openai", Some("ultra"));
        assert!(admit_templates(&stored, None).is_err());
        let admits = |change: &dyn Fn(&mut HostedSettings)| {
            let mut settings = stored.clone();
            change(&mut settings);
            admit_templates(&settings, Some(&stored)).is_ok()
        };
        let lead = |settings: &mut HostedSettings, change: &dyn Fn(&mut HostedTemplate)| {
            change(settings.templates.get_mut("lead").unwrap());
        };
        assert!(admits(&|settings| settings
            .principals
            .push("bob".to_owned())));
        assert!(admits(&|settings| lead(settings, &|lead| {
            lead.description = "Other".to_owned();
        })));
        // Another binding with the same fault.
        assert!(!admits(&|settings| lead(settings, &|lead| {
            lead.effort = None;
        })));
        assert!(!admits(&|settings| lead(settings, &|lead| {
            assert_ne!(lead.model, "gpt-6.2-sol");
            lead.model = "gpt-6.2-sol".to_owned();
        })));
        // The same binding with another fault.
        assert!(!admits(&|settings| lead(settings, &|lead| {
            lead.processing_tier = Some("priority".to_owned());
        })));
        // The same template under another name.
        assert!(!admits(&|settings| {
            let lead = settings.templates["lead"].clone();
            settings.templates.insert("second".to_owned(), lead);
        }));
    }

    /// Settings with `unused`, a template whose model its route does not have,
    /// and `helper`, which works and spawns it. The default profile and `other`
    /// start from `lead` and reach neither.
    fn with_unused() -> HostedSettings {
        let principal = ["alice@example.test".to_owned()];
        let accounts = ["lead", "helper", "unused"].map(|name| format!("openai={name}"));
        let mut settings = build_minimal_settings(&principal, &accounts).unwrap();
        settings.templates.get_mut("unused").unwrap().model = "gpt-5.4".to_owned();
        settings.templates.get_mut("helper").unwrap().spawns = vec!["unused".to_owned()];
        settings.default_profile.working_set.clear();
        let other = settings.default_profile.clone();
        settings.profiles.insert("other".to_owned(), other);
        settings
    }

    #[test]
    fn a_broken_template_the_host_has_is_refused_once_a_profile_newly_reaches_it() {
        type Change = fn(&mut HostedSettings);
        let default: [Change; 5] = [
            |settings| settings.default_profile.root = Some("unused".to_owned()),
            |settings| settings.default_profile.root = Some("helper".to_owned()),
            |settings| settings.default_profile.working_set = vec!["unused".to_owned()],
            |settings| settings.default_profile.working_set = vec!["helper".to_owned()],
            |settings| {
                // Two spawns away, with one of them back to where it started.
                let lead = settings.templates.get_mut("lead").unwrap();
                lead.spawns = vec!["helper".to_owned()];
                let helper = settings.templates.get_mut("helper").unwrap();
                helper.spawns.push("lead".to_owned());
            },
        ];
        let named: [Change; 2] = [
            |settings| {
                let other = settings.profiles.get_mut("other").unwrap();
                other.working_set = vec!["helper".to_owned()];
            },
            |settings| {
                let mut profile = settings.default_profile.clone();
                profile.root = Some("helper".to_owned());
                settings.profiles.insert("new".to_owned(), profile);
            },
        ];
        let fault = "template `unused`: model is not a reviewed OpenAI Platform model";
        for (at, change) in default.iter().chain(&named).enumerate() {
            let mut stored = with_unused();
            let mut settings = stored.clone();
            change(&mut settings);
            let refused = admit_templates(&settings, Some(&stored)).unwrap_err();
            assert!(refused.to_string().contains(fault), "{at}: {refused}");
            // Where it was so already, other edits pass.
            change(&mut stored);
            settings.principals = vec!["bob@example.test".to_owned()];
            assert_eq!(admit_templates(&settings, Some(&stored)).unwrap(), [fault]);
        }
        // Another way to it is nothing new for the same profile, unless that
        // makes it the root, but is for another profile.
        let other_root: Change = |settings| {
            settings.profiles.get_mut("other").unwrap().root = Some("unused".to_owned());
        };
        for (held, change, passes) in [
            (default[3], default[2], true),
            (default[3], default[0], false),
            (default[0], default[2], true),
            (default[3], named[0], false),
            (default[3], named[1], false),
            (named[0], other_root, false),
        ] {
            let mut stored = with_unused();
            held(&mut stored);
            let mut settings = stored.clone();
            change(&mut settings);
            assert_eq!(admit_templates(&settings, Some(&stored)).is_ok(), passes);
        }
        // That it is the default's root already makes it no other's.
        let mut stored = with_unused();
        default[0](&mut stored);
        named[0](&mut stored);
        let mut settings = stored.clone();
        other_root(&mut settings);
        assert!(admit_templates(&settings, Some(&stored)).is_err());
    }

    #[test]
    fn a_new_tier_on_a_broken_template_is_checked() {
        let stored = with_unused();
        let mut settings = stored.clone();
        let unused = settings.templates.get_mut("unused").unwrap();
        unused.processing_tier = Some("priority".to_owned());
        assert!(admit_templates(&settings, Some(&stored)).is_err());
        assert!(admit_templates(&settings, Some(&settings)).is_ok());
    }

    #[test]
    fn build_minimal_settings_validates_with_core_and_rejects_bad_inputs() {
        let default_doc = build_minimal_settings(&["alice@example.test".to_owned()], &[]).unwrap();
        assert_eq!(default_doc.principals, vec!["alice@example.test"]);
        assert_eq!(default_doc.default_profile.root.as_deref(), Some("lead"));
        assert!(default_doc.templates.contains_key("lead"));

        let multi = build_minimal_settings(
            &[
                "alice@example.test".to_owned(),
                "bob@example.test".to_owned(),
            ],
            &[
                "openai=lead".to_owned(),
                "anthropic=reviewer".to_owned(),
                "codex=coder:gpt-5.4".to_owned(),
                "claude=writer".to_owned(),
                "grok=scout".to_owned(),
                "xai-api=analyst".to_owned(),
                "openrouter=router".to_owned(),
                "chatgpt=helper".to_owned(),
                "supergrok=fast".to_owned(),
                "xai-oauth=oauth".to_owned(),
            ],
        )
        .unwrap();
        assert_eq!(multi.default_profile.root.as_deref(), Some("lead"));
        assert_eq!(multi.default_profile.working_set.len(), 9);
        assert_eq!(multi.templates["lead"].account, "openai");
        assert_eq!(multi.templates["reviewer"].account, "anthropic");
        assert_eq!(multi.templates["coder"].account, "codex");
        assert_eq!(multi.templates["coder"].model, "gpt-5.4");
        assert_eq!(multi.templates["writer"].account, "claude");
        assert_eq!(multi.templates["scout"].account, "grok");
        assert_eq!(multi.templates["analyst"].account, "xai-api");
        assert_eq!(multi.templates["router"].account, "openrouter");
        assert_eq!(multi.templates["helper"].account, "codex");
        assert_eq!(multi.templates["fast"].account, "grok");
        assert_eq!(multi.templates["oauth"].account, "grok");
        let serialized = serde_json::to_string(&multi).unwrap();
        assert_eq!(validate_hosted_settings_json(&serialized).unwrap(), multi);
        // Only the live catalog of these two tells which models they have.
        let reviewed = &multi.templates["lead"].model;
        assert_eq!(multi.templates["helper"].model, *reviewed);
        assert_eq!(
            multi.templates["router"].model,
            format!("openai/{reviewed}")
        );

        // A template that no session could start from is refused.
        for (account, reason) in [
            ("openai", "`lead`: model is not a reviewed OpenAI Platform"),
            ("anthropic", "`lead`: model is not a reviewed Anthropic API"),
            ("claude", "`lead`: model is not an enrolled Claude"),
            ("xai-api", "`lead`: model is not a reviewed xAI API"),
            ("grok", "`lead`: model is not an enrolled Grok"),
        ] {
            let spec = format!("{account}=lead:gpt-5.4");
            let refused = build_minimal_settings(&["alice@example.test".to_owned()], &[spec]);
            let refused = refused.unwrap_err().to_string();
            assert!(refused.contains(reason), "{refused}");
        }
        let mut no_effort = multi.clone();
        no_effort.templates.get_mut("reviewer").unwrap().effort = None;
        let refused = admit_templates(&no_effort, None).unwrap_err().to_string();
        assert!(
            refused.contains("`reviewer`: this route requires a template effort"),
            "{refused}"
        );

        // Duplicate principals, reserved template names, and unknown account kinds are refused.
        assert!(
            build_minimal_settings(
                &[
                    "alice@example.test".to_owned(),
                    "alice@example.test".to_owned(),
                ],
                &[]
            )
            .is_err()
        );
        assert!(
            build_minimal_settings(
                &["alice@example.test".to_owned()],
                &["openai=root".to_owned()]
            )
            .is_err()
        );
        assert!(
            build_minimal_settings(
                &["alice@example.test".to_owned()],
                &["bogus=lead".to_owned()]
            )
            .is_err()
        );
    }

    #[test]
    fn recommended_nofile_scales_with_max_open_actors() {
        assert_eq!(recommended_nofile(128), 8_192);
        assert_eq!(recommended_nofile(400), 8_192);
        assert_eq!(recommended_nofile(512), 10_240);
        assert_eq!(recommended_nofile(1_024), 20_480);
    }

    #[test]
    fn raise_nofile_is_idempotent_never_lowers_and_respects_hard_cap() {
        use std::cell::Cell;

        // Raises soft limit to recommended when hard limit is unlimited (finite target!).
        let limits = Cell::new(NofileLimits {
            soft: Some(256),
            hard: None,
        });
        let mut calls = Vec::new();
        let outcome = raise_nofile_with(
            8_192,
            false,
            || limits.get(),
            |soft, hard| {
                calls.push((soft, hard));
                limits.set(NofileLimits {
                    soft: Some(soft),
                    hard: limits.get().hard,
                });
                Ok(())
            },
        );
        assert!(outcome.raised);
        assert!(!outcome.below_recommended);
        assert_eq!(outcome.after.soft, Some(8_192));
        assert_eq!(calls, vec![(8_192, None)]);

        // Calling again is idempotent (no second setrlimit call).
        calls.clear();
        let second = raise_nofile_with(
            8_192,
            false,
            || limits.get(),
            |soft, hard| {
                calls.push((soft, hard));
                limits.set(NofileLimits {
                    soft: Some(soft),
                    hard: limits.get().hard,
                });
                Ok(())
            },
        );
        assert!(!second.raised);
        assert!(!second.below_recommended);
        assert_eq!(calls, Vec::new());

        // Never lowers an already-higher soft limit.
        let high = NofileLimits {
            soft: Some(32_768),
            hard: Some(65_536),
        };
        let mut called = false;
        let high_outcome = raise_nofile_with(
            8_192,
            false,
            || high,
            |_, _| {
                called = true;
                Ok(())
            },
        );
        assert!(!called);
        assert!(!high_outcome.raised);
        assert!(!high_outcome.below_recommended);
        assert_eq!(high_outcome.after.soft, Some(32_768));

        // Respects hard limit cap and flags below_recommended.
        let capped = Cell::new(NofileLimits {
            soft: Some(1_024),
            hard: Some(4_096),
        });
        let mut capped_calls = Vec::new();
        let capped_outcome = raise_nofile_with(
            8_192,
            false,
            || capped.get(),
            |soft, hard| {
                capped_calls.push((soft, hard));
                capped.set(NofileLimits {
                    soft: Some(soft),
                    hard: capped.get().hard,
                });
                Ok(())
            },
        );
        assert!(capped_outcome.raised);
        assert!(capped_outcome.below_recommended);
        assert_eq!(capped_outcome.after.soft, Some(4_096));
        assert_eq!(capped_calls, vec![(4_096, Some(4_096))]);

        // macOS EINVAL fallback when target > 10240 retries with 10240.
        let mac = Cell::new(NofileLimits {
            soft: Some(256),
            hard: None,
        });
        let mut mac_calls = Vec::new();
        let mac_outcome = raise_nofile_with(
            20_480,
            true,
            || mac.get(),
            |soft, hard| {
                mac_calls.push((soft, hard));
                if soft > MACOS_OPEN_MAX_FALLBACK {
                    return Err(rustix::io::Errno::INVAL);
                }
                mac.set(NofileLimits {
                    soft: Some(soft),
                    hard: mac.get().hard,
                });
                Ok(())
            },
        );
        assert!(mac_outcome.raised);
        assert!(mac_outcome.below_recommended);
        assert_eq!(mac_outcome.after.soft, Some(MACOS_OPEN_MAX_FALLBACK));
        assert_eq!(
            mac_calls,
            vec![(20_480, None), (MACOS_OPEN_MAX_FALLBACK, None)]
        );
    }

    #[test]
    fn check_nofile_limit_enforces_fail_advisory_and_pass_thresholds() {
        let fail = check_nofile_limit(Some(512), 128, "daemon soft limit");
        assert_eq!(fail.name, "nofile");
        assert!(!fail.ok);
        assert!(fail.detail.contains("512"));
        assert!(fail.detail.contains("1024"));

        let advisory = check_nofile_limit(Some(4_096), 128, "daemon soft limit");
        assert!(advisory.ok);
        assert!(advisory.detail.contains("advisory"));
        assert!(advisory.detail.contains("8192"));
        assert!(advisory.detail.contains("max_open_actors=128"));

        let boundary_ok = check_nofile_limit(Some(1_024), 128, "environment hard limit");
        assert!(boundary_ok.ok);
        assert!(boundary_ok.detail.contains("advisory"));

        let pass = check_nofile_limit(Some(8_192), 128, "daemon soft limit");
        assert!(pass.ok);
        assert!(!pass.detail.contains("advisory"));

        let unlimited = check_nofile_limit(None, 128, "environment hard limit");
        assert!(unlimited.ok);
        assert!(unlimited.detail.contains("unlimited"));

        // Higher max_open_actors raises recommended ceiling accordingly.
        let scaled_advisory = check_nofile_limit(Some(8_192), 512, "daemon soft limit");
        assert!(scaled_advisory.ok);
        assert!(scaled_advisory.detail.contains("advisory"));
        assert!(scaled_advisory.detail.contains("10240"));
    }

    #[test]
    fn host_status_distinguishes_omitted_nofile_from_unlimited_null() {
        let legacy_json = r#"{
            "pid": 1234,
            "version": "0.0.8",
            "home_id": "00000000-0000-4000-8000-000000000001",
            "uptime_ms": 10,
            "open_trees": 0,
            "open_lines": 0,
            "active_ws_sockets": 0,
            "state_dir": "/tmp/state",
            "listen_addr": "127.0.0.1:8787"
        }"#;
        let legacy: HostStatus = serde_json::from_str(legacy_json).unwrap();
        assert_eq!(legacy.nofile_soft, ReportedNofile::Unknown);
        assert_eq!(legacy.nofile_hard, ReportedNofile::Unknown);

        let unlimited_json = r#"{
            "pid": 1234,
            "version": "0.0.8",
            "home_id": "00000000-0000-4000-8000-000000000001",
            "uptime_ms": 10,
            "open_trees": 0,
            "open_lines": 0,
            "active_ws_sockets": 0,
            "state_dir": "/tmp/state",
            "listen_addr": "127.0.0.1:8787",
            "nofile_soft": 8192,
            "nofile_hard": null
        }"#;
        let modern: HostStatus = serde_json::from_str(unlimited_json).unwrap();
        assert_eq!(modern.nofile_soft, ReportedNofile::Limit(8_192));
        assert_eq!(modern.nofile_hard, ReportedNofile::Unlimited);

        let roundtrip = serde_json::to_value(&modern).unwrap();
        assert_eq!(roundtrip["nofile_soft"], serde_json::json!(8_192));
        assert_eq!(roundtrip["nofile_hard"], serde_json::Value::Null);
    }
}
