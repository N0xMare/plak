//! Optional direct read-only telemetry listener for native clients over
//! Tailscale or private LAN (Proposal C; spec 04 §2.9).
//!
//! Security boundary:
//! - Zero HTTP server; framed TLS 1.3 stream with RFC 7250 raw Ed25519 public
//!   keys on both ends (`ClientCertVerifier` allowlist + client-pinned server
//!   key), no resumption, no 0-RTT, no TLS 1.2.
//! - Dedicated telemetry keypair cryptographically distinct from every host
//!   edge carrier key (both path identity and SPKI bytes verified).
//! - Live policy revalidation against `runner.toml`: removing a client from
//!   `authorized_clients` (or removing/changing `[telemetry]`) terminates
//!   affected active streams and immediately blocks re-authentication.
//! - ALPN binds protocol version and `runner_id` into the TLS transcript.
//! - Never binds wildcard (`0.0.0.0`/`::`) or public IPs (enforced on both
//!   configured addresses and actual `listener.local_addr()`).
//! - Strictly read-only: exposes only machine metrics and strips all Plak
//!   command/session outlines (`Process::plak = None`), with zero access to
//!   runner job/workspace/shell authority.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use plakd_wire_types::machines::DIRECT_TELEMETRY_ALPN_PREFIX;
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage};
use rustls::sign::CertifiedKey;
use rustls::{
    CertificateError, DigitallySignedStruct, DistinguishedName, Error, ServerConfig,
    SignatureScheme,
};
use serde::Deserialize;
use subtle::ConstantTimeEq as _;
use tokio::net::TcpListener;
use tokio::sync::{Semaphore, watch};
use tokio_rustls::TlsAcceptor;

use crate::edge::onboarding::same_file_identity;
use crate::edge::readings::Monitor;
use crate::edge::{keys, private_path};
use crate::home::{RunnerHome, RunnerToml, private_directory, write_private};
use crate::machine::Machine;
use crate::{Failure, Result};

/// Maximum concurrent direct read-only telemetry clients.
pub const MAX_DIRECT_CLIENTS: usize = 8;
/// Maximum time allowed for the mutual TLS 1.3 handshake.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Interval for revalidating `[telemetry]` authorization policy from `runner.toml`.
const POLICY_REVALIDATE_INTERVAL: Duration = Duration::from_secs(2);
/// Backoff after a transient `accept()` error (e.g., `EMFILE`) to prevent spin loops.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(100);

const fn default_true() -> bool {
    true
}

/// `[telemetry]` section in `runner.toml`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct TelemetryConfig {
    /// Local loopback or Tailscale `ip:port` (or private LAN when `allow_lan = true`).
    pub listen: String,
    /// Permit RFC 1918 / IPv6 ULA private LAN bind addresses in addition to
    /// loopback and Tailscale. Wildcard and public IPs are always refused.
    #[serde(default)]
    pub allow_lan: bool,
    /// Dedicated private Ed25519 key file (0600, parent 0700), distinct from
    /// every `[edge]` / `[edges.*]` key file.
    pub key_file: PathBuf,
    /// Explicit allowlist of authorized read-only client Ed25519 public keys
    /// (base64url SPKI). Must be non-empty.
    pub authorized_clients: Vec<String>,
    /// Include program-name-only process list (never argv/env, never Plak outlines).
    #[serde(default = "default_true")]
    pub include_processes: bool,
}

impl TelemetryConfig {
    /// Validates bind address policy, key path safety, and client allowlist.
    pub fn validate(&self) -> Result<()> {
        let addr: SocketAddr = self
            .listen
            .parse()
            .map_err(|_| Failure::new("runner.toml: [telemetry].listen must be ip:port"))?;
        admit_listen_addr(addr, self.allow_lan)?;
        if !private_path(&self.key_file) {
            return Err(Failure::new(
                "runner.toml: [telemetry].key_file must be a clean absolute path",
            ));
        }
        if self.authorized_clients.is_empty() {
            return Err(Failure::new(
                "runner.toml: [telemetry].authorized_clients must list at least one client key",
            ));
        }
        for key in &self.authorized_clients {
            crate::edge::public_key(key).map_err(|_| {
                Failure::new("runner.toml: [telemetry].authorized_clients contains an invalid key")
            })?;
        }
        Ok(())
    }

    pub fn listen_addr(&self) -> Result<SocketAddr> {
        let addr: SocketAddr = self
            .listen
            .parse()
            .map_err(|_| Failure::new("runner.toml: [telemetry].listen must be ip:port"))?;
        admit_listen_addr(addr, self.allow_lan)?;
        Ok(addr)
    }

    fn decoded_clients(&self) -> Result<Vec<Vec<u8>>> {
        let mut allowed = Vec::with_capacity(self.authorized_clients.len());
        for text in &self.authorized_clients {
            allowed.push(
                crate::edge::public_key(text)
                    .map_err(|_| Failure::new("invalid authorized client public key"))?,
            );
        }
        Ok(allowed)
    }
}

/// Admits loopback and Tailscale addresses, plus RFC 1918 / IPv6 ULA when
/// `allow_lan` is true. Always refuses wildcard (`0.0.0.0`/`::`), public IPs,
/// link-local, and IPv4-mapped IPv6 addresses.
pub fn admit_listen_addr(addr: SocketAddr, allow_lan: bool) -> Result<()> {
    let ip = addr.ip();
    if ip.is_unspecified() {
        return Err(Failure::new(
            "telemetry listener cannot use a wildcard bind address",
        ));
    }
    if ip.is_loopback() || is_tailnet(ip) || (allow_lan && is_private_lan(ip)) {
        return Ok(());
    }
    Err(Failure::new(
        "telemetry listen address must be loopback or Tailscale (100.64.0.0/10, fd7a:115c:a1e0::/48); set allow_lan = true for RFC 1918/ULA private LAN",
    ))
}

/// Tailscale IPv4 CGNAT (`100.64.0.0/10`) and IPv6 ULA (`fd7a:115c:a1e0::/48`).
#[must_use]
pub fn is_tailnet(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, ..] = v4.octets();
            a == 100 && (64..=127).contains(&b)
        }
        IpAddr::V6(v6) => {
            let [a, b, c, ..] = v6.segments();
            (a, b, c) == (0xfd7a, 0x115c, 0xa1e0)
        }
    }
}

/// Private LAN IPv4 (RFC 1918) or IPv6 ULA (`fc00::/7`, excluding Tailscale which
/// is already matched by [`is_tailnet`]).
#[must_use]
pub fn is_private_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_private(),
        IpAddr::V6(v6) => is_ipv6_ula(v6),
    }
}

const fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn verify_local_ip(ip: IpAddr) -> Result<()> {
    if ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || ip == IpAddr::V6(Ipv6Addr::LOCALHOST) {
        return Ok(());
    }
    UdpSocket::bind(SocketAddr::new(ip, 0))
        .map(|_| ())
        .map_err(|_| Failure::new(format!("telemetry listen IP {ip} is not assigned locally")))
}

/// Authenticated ALPN binding protocol version and exact `runner_id`.
#[must_use]
pub fn telemetry_alpn(runner_id: &str) -> Vec<u8> {
    let digest = ring::digest::digest(&ring::digest::SHA256, runner_id.as_bytes());
    [DIRECT_TELEMETRY_ALPN_PREFIX, digest.as_ref()].concat()
}

/// Options for `plak-runner telemetry init`.
#[allow(clippy::struct_excessive_bools, reason = "CLI init flags")]
#[derive(Clone, Debug)]
pub struct InitTelemetry {
    pub listen: String,
    pub allow_lan: bool,
    pub key_file: Option<PathBuf>,
    pub authorized_clients: Vec<String>,
    pub include_processes: bool,
    pub replace_key: bool,
    pub force: bool,
}

/// Result of `plak-runner telemetry init`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InitTelemetryResult {
    pub runner_id: String,
    pub listen: String,
    pub key_file: PathBuf,
    pub public_key: String,
}

impl InitTelemetryResult {
    #[must_use]
    pub fn to_json_string(&self) -> String {
        serde_json::json!({
            "runner_id": self.runner_id,
            "listen": self.listen,
            "key_file": self.key_file,
            "public_key": self.public_key,
        })
        .to_string()
    }
}

/// Verifies that `key_file` does not alias `runner.toml`, `runner-id`, or any
/// configured edge `key_file` or `token_file`.
fn check_protected_file_isolation(
    home: &RunnerHome,
    existing: &RunnerToml,
    key_file: &Path,
) -> Result<()> {
    let protected = [home.config_path(), home.root().join("runner-id")];
    for file in &protected {
        if same_file_identity(key_file, file)? {
            return Err(Failure::new(
                "telemetry key_file must be distinct from runner.toml and runner-id",
            ));
        }
    }
    for edge in existing.edge.iter().chain(existing.edges.values()) {
        if same_file_identity(key_file, edge.key_file())? {
            return Err(Failure::new(
                "telemetry key_file must be distinct from every [edge] key_file",
            ));
        }
        if same_file_identity(key_file, edge.token_file())? {
            return Err(Failure::new(
                "telemetry key_file must be distinct from every [edge] token_file",
            ));
        }
    }
    Ok(())
}

/// Verifies cryptographic key separation: the telemetry server's SPKI bytes
/// must not match any configured `[edge]` or `[edges.*]` public key.
fn check_edge_key_separation(existing: &RunnerToml, telemetry_spki: &[u8]) -> Result<()> {
    for edge in existing.edge.iter().chain(existing.edges.values()) {
        if let Ok(edge_pub_str) = keys::public(edge.key_file())
            && let Ok(edge_spki) = crate::edge::public_key(&edge_pub_str)
            && bool::from(edge_spki.as_slice().ct_eq(telemetry_spki))
        {
            return Err(Failure::new(
                "telemetry keypair must be cryptographically distinct from every [edge] keypair",
            ));
        }
    }
    Ok(())
}

/// Returns the stable OS machine identity matching the `runner_id` field
/// exposed by Plak hosts on `/api/machines*` (`pin.machine`), failing closed
/// when unavailable (consistent with edge onboarding).
fn telemetry_machine_id() -> Result<String> {
    crate::machine_id().map_err(|_| Failure::new("runner machine identity is unavailable"))
}

/// Configures `[telemetry]` in `runner.toml` with a dedicated `0600` Ed25519 key.
///
/// Acquires the runner configuration lock before reading/checking state,
/// rejects protected-file aliases, validates the proposed config before key
/// publication, and enforces cryptographic key separation from all edge keys.
pub fn init_telemetry(home: &RunnerHome, options: &InitTelemetry) -> Result<InitTelemetryResult> {
    let default_key = home
        .root()
        .parent()
        .unwrap_or_else(|| home.root())
        .join("telemetry")
        .join("runner.key");
    let custom_key = options.key_file.is_some();
    let key_file = options.key_file.clone().unwrap_or(default_key);
    let candidate = TelemetryConfig {
        listen: options.listen.clone(),
        allow_lan: options.allow_lan,
        key_file: key_file.clone(),
        authorized_clients: options.authorized_clients.clone(),
        include_processes: options.include_processes,
    };
    candidate.validate()?;

    let runner_id = telemetry_machine_id()?;
    let runner_dir = private_directory(home.root(), home.root())
        .map_err(|error| Failure::new(format!("runner home: {error}")))?;
    runner_dir
        .lock()
        .map_err(|error| Failure::new(format!("runner home lock: {error}")))?;

    let path = home.config_path();
    let _ = keys::existing_file(&path)
        .map_err(|_| Failure::new("runner.toml must be an owned private regular file"))?;
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(Failure::new(format!("{}: {error}", path.display()))),
    };
    let existing = if text.is_empty() {
        RunnerToml::default()
    } else {
        crate::home::parse_config(&text)?
    };
    if existing.telemetry.is_some() && !options.force {
        return Err(Failure::new(
            "runner.toml already configures [telemetry]; pass --force to update it",
        ));
    }
    check_protected_file_isolation(home, &existing, &key_file)?;

    // Build and validate the proposed runner.toml BEFORE mutating any key file.
    let mut doc: toml_edit::DocumentMut = text
        .parse()
        .map_err(|_| Failure::new("runner.toml is invalid"))?;
    let mut table = toml_edit::Table::new();
    table.insert("listen", toml_edit::value(options.listen.as_str()));
    if options.allow_lan {
        table.insert("allow_lan", toml_edit::value(true));
    }
    table.insert(
        "key_file",
        toml_edit::value(key_file.to_string_lossy().into_owned()),
    );
    let mut clients = toml_edit::Array::new();
    for client in &options.authorized_clients {
        clients.push(client.as_str());
    }
    table.insert("authorized_clients", toml_edit::value(clients));
    if !options.include_processes {
        table.insert("include_processes", toml_edit::value(false));
    }
    doc.insert("telemetry", toml_edit::Item::Table(table));
    let updated = doc.to_string();
    crate::home::validate_config_text(&updated)?;

    // Only bootstrap the default `$PLAK_HOME/telemetry` directory; for custom
    // paths require an existing owned 0700 directory (never silently chmod an
    // unrelated directory).
    let key_dir = key_file
        .parent()
        .ok_or_else(|| Failure::new("telemetry key_file has no parent directory"))?;
    if !custom_key && !key_dir.exists() {
        let _ = private_directory(key_dir, key_dir)
            .map_err(|error| Failure::new(format!("telemetry key directory: {error}")))?;
    }

    let public_key = if key_file.exists() && !options.replace_key {
        keys::public(&key_file)
            .map_err(|error| Failure::new(format!("telemetry key_file: {error}")))?
    } else {
        keys::generate_with_lock(&key_file, options.replace_key, Some(&runner_dir))
            .map_err(|error| Failure::new(format!("could not create telemetry key: {error}")))?
    };

    let spki = crate::edge::public_key(&public_key)
        .map_err(|_| Failure::new("derived telemetry public key was invalid"))?;
    check_edge_key_separation(&existing, &spki)?;
    for client in candidate.decoded_clients()? {
        if bool::from(client.as_slice().ct_eq(&spki)) {
            return Err(Failure::new(
                "telemetry server key must differ from every authorized client key",
            ));
        }
    }

    write_private(&runner_dir, Path::new("runner.toml"), updated.as_bytes())
        .map_err(|error| Failure::new(format!("{}: {error}", path.display())))?;

    Ok(InitTelemetryResult {
        runner_id,
        listen: options.listen.clone(),
        key_file,
        public_key,
    })
}

/// Live authorization snapshot shared between the handshake verifier and active
/// client streams so removals from `authorized_clients` take effect without restart.
#[derive(Clone, Debug, Eq, PartialEq)]
struct LivePolicy {
    active: bool,
    allowed: Vec<Vec<u8>>,
    include_processes: bool,
    listen: String,
    allow_lan: bool,
    key_file: PathBuf,
    server_pub: Vec<u8>,
}

impl LivePolicy {
    fn permits_client(&self, peer_spki: &[u8]) -> bool {
        if !self.active {
            return false;
        }
        allowlist_contains(&self.allowed, peer_spki)
    }
}

/// Constant-time allowlist check over all entries without short-circuiting.
fn allowlist_contains(peers: &[Vec<u8>], candidate: &[u8]) -> bool {
    let mut matched = 0u8;
    for allowed in peers {
        matched |= allowed.as_slice().ct_eq(candidate).unwrap_u8();
    }
    matched != 0
}

/// Builds the fail-closed mutual TLS 1.3 server configuration for direct telemetry.
pub fn server_config(
    key: Arc<CertifiedKey>,
    authorized_clients: &[Vec<u8>],
    runner_id: &str,
) -> Result<ServerConfig> {
    let allowlist = Arc::new(RwLock::new(authorized_clients.to_vec()));
    server_config_with_live_allowlist(key, allowlist, runner_id)
}

fn server_config_with_live_allowlist(
    key: Arc<CertifiedKey>,
    allowlist: Arc<RwLock<Vec<Vec<u8>>>>,
    runner_id: &str,
) -> Result<ServerConfig> {
    let snapshot = allowlist
        .read()
        .map_err(|_| Failure::new("telemetry allowlist lock poisoned"))?
        .clone();
    if snapshot.is_empty() {
        return Err(Failure::new(
            "direct telemetry requires at least one authorized client public key",
        ));
    }
    let Some(our_pub) = key.cert.first() else {
        return Err(Failure::new("telemetry server key has no public key"));
    };
    if allowlist_contains(&snapshot, our_pub.as_ref()) {
        return Err(Failure::new(
            "telemetry server key must differ from every authorized client key",
        ));
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = Arc::new(AllowListVerifier {
        peers: allowlist,
        provider: Arc::clone(&provider),
    });
    let mut config = ServerConfig::builder_with_details(
        provider,
        Arc::new(rustls::time_provider::DefaultTimeProvider),
    )
    .with_protocol_versions(&[&rustls::version::TLS13])
    .map_err(|_| Failure::new("TLS 1.3 unavailable"))?
    .with_client_cert_verifier(verifier)
    .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
    config.alpn_protocols = vec![telemetry_alpn(runner_id)];
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(config)
}

#[derive(Debug)]
struct AllowListVerifier {
    peers: Arc<RwLock<Vec<Vec<u8>>>>,
    provider: Arc<CryptoProvider>,
}

impl AllowListVerifier {
    fn check_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
    ) -> std::result::Result<(), Error> {
        if !chain.is_empty() {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        let Ok(guard) = self.peers.read() else {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        };
        if !allowlist_contains(&guard, cert.as_ref()) {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        Ok(())
    }
}

impl ClientCertVerifier for AllowListVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> std::result::Result<ClientCertVerified, Error> {
        self.check_cert(cert, chain)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        Err(Error::InvalidCertificate(CertificateError::BadSignature))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<rustls::client::danger::HandshakeSignatureValid, Error> {
        self.check_cert(cert, &[])?;
        if signature.scheme != SignatureScheme::ED25519 {
            return Err(Error::InvalidCertificate(CertificateError::BadSignature));
        }
        verify_tls13_signature_with_raw_key(
            message,
            &SubjectPublicKeyInfoDer::from(cert.as_ref()),
            signature,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

struct PreparedListener {
    listener: TcpListener,
    acceptor: TlsAcceptor,
    allowlist: Arc<RwLock<Vec<Vec<u8>>>>,
    initial_policy: LivePolicy,
    expected_alpn: Vec<u8>,
}

fn prepare_listener(
    home: Option<&RunnerHome>,
    listener: TcpListener,
    config: &TelemetryConfig,
    runner_id: &str,
) -> Result<PreparedListener> {
    config.validate()?;
    // Enforce address admission on the ACTUAL bound socket address, never
    // trusting `config.listen` alone (prevents wildcard pre-bound bypass).
    let bound = listener
        .local_addr()
        .map_err(|error| Failure::new(format!("telemetry local_addr: {error}")))?;
    admit_listen_addr(bound, config.allow_lan)?;

    let key = keys::load(&config.key_file)
        .map_err(|error| Failure::new(format!("telemetry key_file: {error}")))?;
    let Some(server_pub) = key.cert.first().map(|c| c.as_ref().to_vec()) else {
        return Err(Failure::new("telemetry server key has no public key"));
    };
    if let Some(home) = home {
        let runner_cfg = home.config()?;
        check_protected_file_isolation(home, &runner_cfg, &config.key_file)?;
        check_edge_key_separation(&runner_cfg, &server_pub)?;
    }
    let allowed = config.decoded_clients()?;
    let allowlist = Arc::new(RwLock::new(allowed.clone()));
    let tls_config = server_config_with_live_allowlist(key, Arc::clone(&allowlist), runner_id)?;
    let initial_policy = LivePolicy {
        active: true,
        allowed,
        include_processes: config.include_processes,
        listen: config.listen.clone(),
        allow_lan: config.allow_lan,
        key_file: config.key_file.clone(),
        server_pub,
    };
    Ok(PreparedListener {
        listener,
        acceptor: TlsAcceptor::from(Arc::new(tls_config)),
        allowlist,
        initial_policy,
        expected_alpn: telemetry_alpn(runner_id),
    })
}

/// Runs the standalone direct telemetry server (`plak-runner telemetry serve`).
///
/// Validates configuration, binds the listener, and builds the TLS acceptor
/// BEFORE starting the monitor loop or announcing readiness, so startup
/// failures return immediately instead of hanging.
pub async fn serve_standalone(runner: &Machine) -> Result<()> {
    let shutdown = crate::edge::shutdown_signal()?;
    let home = runner.runner_home();
    let config = home.config()?;
    let telemetry = config
        .telemetry
        .ok_or_else(|| Failure::new("runner.toml does not configure [telemetry]"))?;
    let runner_id = telemetry_machine_id()?;
    let addr = telemetry.listen_addr()?;
    verify_local_ip(addr.ip())?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| Failure::new(format!("telemetry bind {addr}: {error}")))?;
    let prepared = prepare_listener(Some(&home), listener, &telemetry, &runner_id)?;
    eprintln!(
        "runner telemetry: listening on {} (mTLS 1.3 read-only)",
        prepared.listener.local_addr().unwrap_or(addr)
    );
    let monitor = Arc::new(Monitor::new());
    run_with_monitor(
        Some(home),
        prepared,
        runner_id,
        monitor,
        runner,
        shutdown,
        POLICY_REVALIDATE_INTERVAL,
    )
    .await
}

/// Binds and serves direct telemetry using the validated `[telemetry]` config.
pub(crate) async fn serve_configured(
    home: &RunnerHome,
    config: &TelemetryConfig,
    runner_id: String,
    monitor: Arc<Monitor>,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    config.validate()?;
    let addr = config.listen_addr()?;
    verify_local_ip(addr.ip())?;
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| Failure::new(format!("telemetry bind {addr}: {error}")))?;
    let prepared = prepare_listener(Some(home), listener, config, &runner_id)?;
    eprintln!(
        "runner telemetry: listening on {} (mTLS 1.3 read-only)",
        prepared.listener.local_addr().unwrap_or(addr)
    );
    serve_prepared(
        Some(home.clone()),
        prepared,
        runner_id,
        monitor,
        shutdown,
        POLICY_REVALIDATE_INTERVAL,
    )
    .await
}

/// Serves direct telemetry for `runner` on an already-bound `listener`,
/// managing its own `Monitor` loop until `shutdown` becomes true.
///
/// Validates `listener.local_addr()` against the bind-address policy before
/// accepting any connection.
pub async fn serve_listener_for_machine(
    listener: TcpListener,
    config: &TelemetryConfig,
    runner: &Machine,
    shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let home = runner.runner_home();
    let runner_id = telemetry_machine_id()?;
    let prepared = prepare_listener(Some(&home), listener, config, &runner_id)?;
    let monitor = Arc::new(Monitor::new());
    run_with_monitor(
        Some(home),
        prepared,
        runner_id,
        monitor,
        runner,
        shutdown,
        POLICY_REVALIDATE_INTERVAL,
    )
    .await
}

async fn run_with_monitor(
    home: Option<RunnerHome>,
    prepared: PreparedListener,
    runner_id: String,
    monitor: Arc<Monitor>,
    runner: &Machine,
    shutdown: watch::Receiver<bool>,
    revalidate_interval: Duration,
) -> Result<()> {
    let serve = serve_prepared(
        home,
        prepared,
        runner_id,
        Arc::clone(&monitor),
        shutdown,
        revalidate_interval,
    );
    // Cancelling `monitor.run` as soon as `serve` exits ensures errors or
    // shutdown never hang waiting on the long-lived sensor loop.
    tokio::select! {
        result = serve => result,
        () = monitor.run(runner) => Ok(()),
    }
}

fn evaluate_live_policy(home: &RunnerHome, initial: &LivePolicy) -> LivePolicy {
    let Ok(cfg) = home.config() else {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    };
    let Some(ref tel) = cfg.telemetry else {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    };
    if tel.validate().is_err()
        || tel.listen != initial.listen
        || tel.allow_lan != initial.allow_lan
        || tel.include_processes != initial.include_processes
        || tel.key_file != initial.key_file
    {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    }
    let Ok(current_pub_str) = keys::public(&tel.key_file) else {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    };
    let Ok(current_pub) = crate::edge::public_key(&current_pub_str) else {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    };
    if !bool::from(current_pub.as_slice().ct_eq(&initial.server_pub))
        || check_edge_key_separation(&cfg, &current_pub).is_err()
    {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    }
    let Ok(allowed) = tel.decoded_clients() else {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    };
    if allowlist_contains(&allowed, &current_pub) {
        return LivePolicy {
            active: false,
            allowed: Vec::new(),
            ..initial.clone()
        };
    }
    LivePolicy {
        active: true,
        allowed,
        ..initial.clone()
    }
}

async fn serve_prepared(
    home: Option<RunnerHome>,
    prepared: PreparedListener,
    runner_id: String,
    monitor: Arc<Monitor>,
    mut shutdown: watch::Receiver<bool>,
    revalidate_interval: Duration,
) -> Result<()> {
    let PreparedListener {
        listener,
        acceptor,
        allowlist,
        initial_policy,
        expected_alpn,
    } = prepared;
    let include_processes = initial_policy.include_processes;
    let (policy_tx, policy_rx) = watch::channel(Arc::new(initial_policy.clone()));
    let permits = Arc::new(Semaphore::new(MAX_DIRECT_CLIENTS));

    // Live policy revalidation task: updates the handshake allowlist and
    // notifies active streams whenever `runner.toml` revokes a client or
    // disables/changes `[telemetry]`.
    let revalidate_task = home.map(|home| {
        let allowlist = Arc::clone(&allowlist);
        let policy_tx = policy_tx.clone();
        let mut stop = shutdown.clone();
        let baseline = initial_policy.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(revalidate_interval);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    () = wait_shutdown(&mut stop) => return,
                    _ = ticker.tick() => {
                        let next = evaluate_live_policy(&home, &baseline);
                        if let Ok(mut guard) = allowlist.write() {
                            *guard = if next.active { next.allowed.clone() } else { Vec::new() };
                        }
                        if **policy_tx.borrow() != next {
                            let _ = policy_tx.send(Arc::new(next));
                        }
                    }
                }
            }
        })
    });

    let result = loop {
        let stream = tokio::select! {
            () = wait_shutdown(&mut shutdown) => break Ok(()),
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(_) => {
                    tokio::select! {
                        () = wait_shutdown(&mut shutdown) => break Ok(()),
                        () = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => continue,
                    }
                }
            }
        };
        if !policy_rx.borrow().active {
            drop(stream);
            continue;
        }
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            drop(stream);
            continue;
        };
        let acceptor = acceptor.clone();
        let expected_alpn = expected_alpn.clone();
        let runner_id = runner_id.clone();
        let monitor = Arc::clone(&monitor);
        let client_shutdown = shutdown.clone();
        let mut client_policy = policy_rx.clone();
        tokio::spawn(async move {
            let _permit = permit;
            let _ = stream.set_nodelay(true);
            let Ok(Ok(tls)) =
                tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
            else {
                return;
            };
            if tls.get_ref().1.alpn_protocol() != Some(expected_alpn.as_slice()) {
                return;
            }
            let Some(peer_spki) = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|cert| cert.as_ref().to_vec())
            else {
                return;
            };
            if !client_policy.borrow().permits_client(&peer_spki) {
                return;
            }
            // Bridge global shutdown + per-client policy revocation into one
            // `watch::Receiver<bool>` for `Monitor::serve_direct`.
            let (conn_stop_tx, conn_stop_rx) = watch::channel(false);
            let mut global_stop = client_shutdown;
            let revoke_watcher = tokio::spawn(async move {
                loop {
                    tokio::select! {
                        () = wait_shutdown(&mut global_stop) => {
                            let _ = conn_stop_tx.send(true);
                            return;
                        }
                        changed = client_policy.changed() => {
                            if changed.is_err()
                                || !client_policy.borrow_and_update().permits_client(&peer_spki)
                            {
                                let _ = conn_stop_tx.send(true);
                                return;
                            }
                        }
                    }
                }
            });
            let _ = monitor
                .serve_direct(tls, &runner_id, include_processes, conn_stop_rx)
                .await;
            revoke_watcher.abort();
        });
    };

    if let Some(task) = revalidate_task {
        task.abort();
    }
    result
}

async fn wait_shutdown(shutdown: &mut watch::Receiver<bool>) {
    while !*shutdown.borrow() {
        if shutdown.changed().await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use plakd_wire_types::machines::{
        DIRECT_MODE_DETAIL, DIRECT_MODE_SUMMARY, DIRECT_TELEMETRY_SERVER_NAME, DirectSnapshot,
    };
    use plakous::runner::protocol::{VersionTriple, frame};
    use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
    use rustls::pki_types::ServerName;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio_rustls::TlsConnector;

    fn test_client_tls(
        client_key: Arc<CertifiedKey>,
        server_pub: Vec<u8>,
        alpn: Vec<u8>,
    ) -> TlsConnector {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin = Arc::new(crate::edge::policy::Pin::new(
            server_pub,
            Arc::clone(&provider),
        ));
        let mut cfg = rustls::ClientConfig::builder_with_details(
            provider,
            Arc::new(rustls::time_provider::DefaultTimeProvider),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(pin)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(client_key)));
        cfg.alpn_protocols = vec![alpn];
        cfg.resumption = Resumption::disabled();
        cfg.enable_sni = false;
        TlsConnector::from(Arc::new(cfg))
    }

    async fn read_snapshot<R: tokio::io::AsyncRead + Unpin>(
        reader: &mut R,
    ) -> std::io::Result<DirectSnapshot> {
        let mut len = [0u8; 4];
        reader.read_exact(&mut len).await?;
        let size = u32::from_be_bytes(len) as usize;
        let mut body = vec![0u8; size];
        reader.read_exact(&mut body).await?;
        frame::decode(&body).map_err(|_| std::io::Error::other("decode failed"))
    }

    #[test]
    fn address_policy_enforces_loopback_tailscale_opt_in_lan_and_rejects_mapped_v6() {
        for ok in [
            "127.0.0.1:9477",
            "[::1]:9477",
            "100.64.0.1:9477",
            "100.127.255.254:9477",
            "[fd7a:115c:a1e0::1]:9477",
        ] {
            let addr: SocketAddr = ok.parse().unwrap();
            assert!(admit_listen_addr(addr, false).is_ok(), "{ok}");
        }
        for lan in [
            "192.168.1.20:9477",
            "10.0.0.5:9477",
            "172.16.4.2:9477",
            "[fd12:3456:789a::1]:9477",
        ] {
            let addr: SocketAddr = lan.parse().unwrap();
            assert!(admit_listen_addr(addr, false).is_err(), "no lan: {lan}");
            assert!(admit_listen_addr(addr, true).is_ok(), "with lan: {lan}");
        }
        for bad in [
            "0.0.0.0:9477",
            "[::]:9477",
            "8.8.8.8:9477",
            "1.1.1.1:9477",
            "[2606:4700:4700::1111]:9477",
            "[::ffff:127.0.0.1]:9477",
            "[::ffff:8.8.8.8]:9477",
            "[::ffff:192.168.1.1]:9477",
        ] {
            let addr: SocketAddr = bad.parse().unwrap();
            assert!(admit_listen_addr(addr, false).is_err(), "{bad}");
            assert!(admit_listen_addr(addr, true).is_err(), "opt-in: {bad}");
        }
    }

    #[test]
    fn init_telemetry_rejects_copied_edge_key_protected_aliases_and_empty_clients() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = RunnerHome::of(&root, &VersionTriple::current("test", "test"));
        let key_dir = root.join("keys");
        private_directory(&key_dir, &key_dir).unwrap();
        let edge_key = key_dir.join("edge.key");
        let _edge_pub = keys::generate(&edge_key, false).unwrap();
        let edge_token = key_dir.join("edge.token");
        std::fs::write(&edge_token, "relay-secret-token\n").unwrap();
        std::fs::set_permissions(&edge_token, std::fs::Permissions::from_mode(0o600)).unwrap();
        let client_pub = keys::generate(&key_dir.join("client.key"), false).unwrap();

        // Write a real [edge] configuration in runner.toml.
        let runner_dir = private_directory(home.root(), home.root()).unwrap();
        let fp = "a".repeat(64);
        let home_uuid = "11111111-1111-4111-8111-111111111111";
        let toml = format!(
            "hosts = [\"{home_uuid}\"]\n[edge]\nurl = \"wss://relay.example/v1/test/{fp}/{home_uuid}\"\nkey_file = \"{}\"\ntoken_file = \"{}\"\n[edge.host_keys]\n\"{home_uuid}\" = \"{client_pub}\"\n",
            edge_key.display(),
            edge_token.display()
        );
        write_private(&runner_dir, Path::new("runner.toml"), toml.as_bytes()).unwrap();

        // 1. Empty authorized_clients rejected.
        let err = init_telemetry(
            &home,
            &InitTelemetry {
                listen: "127.0.0.1:9477".into(),
                allow_lan: false,
                key_file: None,
                authorized_clients: vec![],
                include_processes: true,
                replace_key: false,
                force: false,
            },
        )
        .unwrap_err();
        assert!(err.to_string().contains("authorized_clients"), "{err}");

        // 2. Identical edge key path rejected.
        assert!(
            init_telemetry(
                &home,
                &InitTelemetry {
                    listen: "127.0.0.1:9477".into(),
                    allow_lan: false,
                    key_file: Some(edge_key.clone()),
                    authorized_clients: vec![client_pub.clone()],
                    include_processes: true,
                    replace_key: false,
                    force: false,
                },
            )
            .is_err()
        );

        // 3. Edge token_file alias rejected even with replace_key=true (must not destroy token!).
        assert!(
            init_telemetry(
                &home,
                &InitTelemetry {
                    listen: "127.0.0.1:9477".into(),
                    allow_lan: false,
                    key_file: Some(edge_token.clone()),
                    authorized_clients: vec![client_pub.clone()],
                    include_processes: true,
                    replace_key: true,
                    force: false,
                },
            )
            .is_err()
        );
        assert_eq!(
            std::fs::read_to_string(&edge_token).unwrap(),
            "relay-secret-token\n"
        );

        // 4. Separate file containing a COPY of the edge private key MUST be rejected!
        let copied_edge = key_dir.join("copied-edge.key");
        std::fs::copy(&edge_key, &copied_edge).unwrap();
        std::fs::set_permissions(&copied_edge, std::fs::Permissions::from_mode(0o600)).unwrap();
        let err = init_telemetry(
            &home,
            &InitTelemetry {
                listen: "127.0.0.1:9477".into(),
                allow_lan: false,
                key_file: Some(copied_edge),
                authorized_clients: vec![client_pub.clone()],
                include_processes: true,
                replace_key: false,
                force: false,
            },
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("cryptographically distinct"),
            "{err}"
        );

        // 5. Fresh dedicated telemetry key succeeds cleanly.
        let ok = init_telemetry(
            &home,
            &InitTelemetry {
                listen: "127.0.0.1:9477".into(),
                allow_lan: false,
                key_file: None,
                authorized_clients: vec![client_pub],
                include_processes: true,
                replace_key: false,
                force: false,
            },
        )
        .unwrap();
        assert!(ok.key_file.exists());
        assert_eq!(ok.public_key.len(), 59);
        assert!(home.config().unwrap().telemetry.is_some());
    }

    #[tokio::test]
    async fn prebound_wildcard_listener_is_refused_and_startup_errors_return_immediately() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let key_dir = root.join("keys");
        private_directory(&key_dir, &key_dir).unwrap();
        let server_key = key_dir.join("telemetry.key");
        let _server_pub = keys::generate(&server_key, false).unwrap();
        let client_pub = keys::generate(&key_dir.join("client.key"), false).unwrap();

        let wildcard = TcpListener::bind("0.0.0.0:0").await.unwrap();
        let machine = Machine {
            home: root,
            version: VersionTriple::current("test", "test"),
            host_instance: "test".into(),
        };
        let cfg = TelemetryConfig {
            listen: "127.0.0.1:9477".into(),
            allow_lan: false,
            key_file: server_key,
            authorized_clients: vec![client_pub],
            include_processes: true,
        };
        let (_stop_tx, stop_rx) = watch::channel(false);
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            serve_listener_for_machine(wildcard, &cfg, &machine, stop_rx),
        )
        .await
        .expect("must return promptly without hanging on monitor");
        assert!(res.is_err(), "wildcard pre-bound listener must be rejected");
    }

    #[tokio::test]
    async fn direct_mtls_streams_revokes_live_clients_and_blocks_reauth() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = RunnerHome::of(&root, &VersionTriple::current("test", "test"));
        let key_dir = root.join("keys");
        private_directory(&key_dir, &key_dir).unwrap();

        let client_a_path = key_dir.join("client-a.key");
        let client_a_pub = keys::generate(&client_a_path, false).unwrap();
        let client_a_key = keys::load(&client_a_path).unwrap();

        let second_path = key_dir.join("client-b.key");
        let second_pub = keys::generate(&second_path, false).unwrap();

        let rogue_path = key_dir.join("rogue.key");
        let _rogue_pub = keys::generate(&rogue_path, false).unwrap();
        let rogue_key = keys::load(&rogue_path).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let init = init_telemetry(
            &home,
            &InitTelemetry {
                listen: addr.to_string(),
                allow_lan: false,
                key_file: None,
                authorized_clients: vec![client_a_pub.clone(), second_pub.clone()],
                include_processes: true,
                replace_key: false,
                force: false,
            },
        )
        .unwrap();
        let server_pub = keys::public_key(&init.public_key).unwrap();
        let runner_id = init.runner_id.clone();
        let config = home.config().unwrap().telemetry.unwrap();

        let machine = Machine {
            home: root,
            version: VersionTriple::current("test", "test"),
            host_instance: "test".into(),
        };
        let prepared = prepare_listener(Some(&home), listener, &config, &runner_id).unwrap();
        let monitor = Arc::new(Monitor::new());
        let (stop_tx, stop_rx) = watch::channel(false);

        let srv_home = home.clone();
        let srv_id = runner_id.clone();
        let srv_mon = Arc::clone(&monitor);
        let srv_task = tokio::spawn(async move {
            run_with_monitor(
                Some(srv_home),
                prepared,
                srv_id,
                srv_mon,
                &machine,
                stop_rx,
                Duration::from_millis(100),
            )
            .await
        });

        let server_name = ServerName::try_from(DIRECT_TELEMETRY_SERVER_NAME).unwrap();

        // 1. Unauthorized client key fails TLS 1.3 handshake.
        let rogue_tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let rogue_tls = test_client_tls(rogue_key, server_pub.clone(), telemetry_alpn(&runner_id));
        if let Ok(mut stream) = rogue_tls.connect(server_name.clone(), rogue_tcp).await {
            let _ = stream.write_all(&[DIRECT_MODE_SUMMARY]).await;
            let mut buf = [0u8; 8];
            assert!(matches!(stream.read(&mut buf).await, Ok(0) | Err(_)));
        }

        // 2. Wrong runner_id ALPN fails handshake.
        let wrong_tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let wrong_tls = test_client_tls(
            Arc::clone(&client_a_key),
            server_pub.clone(),
            telemetry_alpn("r-wrong-machine"),
        );
        assert!(
            wrong_tls
                .connect(server_name.clone(), wrong_tcp)
                .await
                .is_err()
        );

        // 3. Authorized client A receives summary then detail on the same socket.
        let tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let tls = test_client_tls(
            Arc::clone(&client_a_key),
            server_pub.clone(),
            telemetry_alpn(&runner_id),
        );
        let mut stream = tls.connect(server_name.clone(), tcp).await.unwrap();
        stream.write_all(&[DIRECT_MODE_SUMMARY]).await.unwrap();
        stream.flush().await.unwrap();

        let summary = tokio::time::timeout(Duration::from_secs(6), read_snapshot(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(summary.runner_id, runner_id);
        assert!(summary.detail.is_none());
        assert!(summary.readings.memory_total.is_some());

        stream.write_all(&[DIRECT_MODE_DETAIL]).await.unwrap();
        stream.flush().await.unwrap();
        let detail_snap = tokio::time::timeout(Duration::from_secs(6), read_snapshot(&mut stream))
            .await
            .unwrap()
            .unwrap();
        assert!(detail_snap.detail.is_some());

        // 4. Live revocation: remove client A from runner.toml while connected!
        init_telemetry(
            &home,
            &InitTelemetry {
                listen: addr.to_string(),
                allow_lan: false,
                key_file: Some(init.key_file.clone()),
                authorized_clients: vec![second_pub],
                include_processes: true,
                replace_key: false,
                force: true,
            },
        )
        .unwrap();

        // Client A's active stream must be terminated promptly by the runner!
        let closed = tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                match read_snapshot(&mut stream).await {
                    Ok(_) => {}
                    Err(_) => return true,
                }
            }
        })
        .await
        .expect("revoked client stream must terminate");
        assert!(closed);

        // And Client A MUST NOT be able to re-authenticate!
        let retry_tcp = tokio::net::TcpStream::connect(addr).await.unwrap();
        let retry_tls = test_client_tls(client_a_key, server_pub, telemetry_alpn(&runner_id));
        if let Ok(mut retry_stream) = retry_tls.connect(server_name, retry_tcp).await {
            let _ = retry_stream.write_all(&[DIRECT_MODE_SUMMARY]).await;
            let mut buf = [0u8; 8];
            assert!(
                matches!(retry_stream.read(&mut buf).await, Ok(0) | Err(_)),
                "revoked client must not re-authenticate"
            );
        }

        let _ = stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), srv_task).await;
    }
}
