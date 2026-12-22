//! Operator CLI helpers for `bin/plak-host`:
//! - [`init_host_dir`]: initializes `state_dir`, `config_dir`, `host.toml`,
//!   empty `tokens.toml` (`0600`), random `cookie.key` (`0600`), Ed25519
//!   `runner-edge.key` (`0600`), and optional `runner-relay.token` (`0600`).
//! - [`unix_admin_request`]: HTTP/1.1 client over the `0600` Unix admin socket
//!   for `plak-host status | drain | backup` and local `/admin/*` commands.
//! - [`doctor_host`]: non-destructive diagnostic check of directories, private
//!   key permissions, lock status, and SQLite store inventory (never echoes secrets).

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
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use tokio::net::UnixStream;
use zeroize::Zeroizing;

use crate::auth::{AuthError, CookieKey, TokenStore};
use crate::config::{ConfigError, DEFAULT_LISTEN, HostConfig};
use crate::holder::{HostLock, HostLockError};
use crate::io_file::{ensure_private_dir, open_private_ro, reject_unsafe_path, write_private};
use crate::lifecycle::inspect_stored_home_revision;
use crate::runner_link::RelayAuth;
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
    /// Underlying I/O error.
    #[error("operator I/O error: {0}")]
    Io(#[from] io::Error),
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
}

/// Initializes a native host state/config directory pair with strict `0700`/`0600`
/// permissions, empty `tokens.toml`, random `cookie.key`, Ed25519 `runner-edge.key`,
/// optional `runner-relay.token`, and a validated `host.toml`.
pub fn init_host_dir(options: &InitHostOptions) -> Result<InitHostReport, OpsError> {
    init_host_dir_with(options, None, None, None, None)
}

/// As [`init_host_dir`], with optional endpoints and a runner pairing hint.
pub fn init_host_dir_with(
    options: &InitHostOptions,
    gateway_url: Option<&str>,
    assets_dir: Option<&Path>,
    deployment: Option<&str>,
    seed: Option<(&HostLock, &str)>,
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
    if let Some((lock, id)) = seed {
        if lock.path() != HostLock::lock_path(&options.state_dir) {
            return Err(io::Error::other("wrong state directory lock").into());
        }
        seed_home_id(&options.state_dir, id)?;
    }
    write_private(&config_path, rendered.as_bytes())?;

    Ok(InitHostReport {
        config_path,
        tokens_path,
        cookie_key_path,
        runner_edge_key_path,
        runner_edge_public_key,
        runner_relay_token_path,
    })
}

/// Seed a fresh Home through normal admission. Never rewrite an existing ID.
fn seed_home_id(state: &Path, id: &str) -> io::Result<()> {
    let id = uuid::Uuid::parse_str(id)
        .map_err(|_| io::Error::other("invalid Home UUID"))?
        .to_string();
    let path = state.join("home.sqlite3");
    reject_unsafe_path(&path)?;
    if path.try_exists()? {
        return if inspect_home_id(&path).as_ref() == Some(&id) {
            Ok(())
        } else {
            Err(io::Error::other("existing Home does not match --home-id"))
        };
    }
    let stores = ActorStoreManager::new(state).map_err(io::Error::other)?;
    let db = stores.open_home().map_err(io::Error::other)?;
    plakd_core::home::Home::open(&*db, &id, crate::alarms::now_unix_ms())
        .map_err(|_| io::Error::other("Home admission failed"))?;
    Ok(())
}

/// Check key encoding as well as private file permissions.
pub fn check_runner_key(path: &Path) -> io::Result<()> {
    let raw = crate::io_file::read_private_bytes(path, 4_096)?;
    let invalid = || io::Error::other("invalid runner edge key");
    carrier::private_key(std::str::from_utf8(&raw).map_err(|_| invalid())?.trim())
        .map_err(|_| invalid())?;
    Ok(())
}

/// Bind a private operator socket using the same safeguards as the admin API.
pub fn bind_operator_socket(path: &Path) -> io::Result<tokio::net::UnixListener> {
    crate::server::bind_unix_admin_socket(path)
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

fn inspect_home_id(path: &Path) -> Option<String> {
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
}
