//! Direct read-only client → runner telemetry over Tailscale or private LAN
//! (Proposal C; spec 04 §2.9).
//!
//! Pure-Rust transport (`tokio` + `rustls` + `ring`, zero desktop UI deps) so
//! macOS, Linux, and any future native mobile client running over Tailscale VPN
//! share the exact same authenticated, least-privilege direct channel.
//!
//! Security boundary:
//! - Mutual TLS 1.3 with pinned raw Ed25519 public keys (RFC 7250), no CA, no
//!   TLS 1.2, no resumption, no 0-RTT, no SNI.
//! - ALPN binds protocol version and exact `runner_id`.
//! - Egress IP guard validates the authority string, resolves once (capped to
//!   8 addresses), and admits only loopback or Tailscale
//!   (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), plus RFC 1918 / IPv6 ULA when
//!   `allow_lan = true`. Public, wildcard, and IPv4-mapped IPv6 addresses are
//!   always refused before dial.
//! - Client private key storage enforces descriptor-relative `O_NOFOLLOW` walks,
//!   owned `0700` parent directories, owned single-link `0400`/`0600` regular
//!   files, bounded reads, atomic publish, and `zeroize`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read as _, Write as _};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path};
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use plakd_wire_types::machines::{
    DIRECT_MODE_DETAIL, DIRECT_MODE_SUMMARY, DIRECT_TELEMETRY_ALPN_PREFIX,
    DIRECT_TELEMETRY_MAX_FRAME_BYTES, DIRECT_TELEMETRY_SERVER_NAME, DirectSnapshot,
};
use ring::rand::SecureRandom as _;
use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::sign::CertifiedKey;
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use subtle::ConstantTimeEq as _;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use zeroize::Zeroizing;

use crate::config::DirectMachineConfig;
use crate::{Error, Result};

const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
const ED25519_PKCS8: &[u8; 16] =
    b"\x30\x2e\x02\x01\x00\x30\x05\x06\x03\x2b\x65\x70\x04\x22\x04\x20";
const MAX_KEY_BYTES: usize = 4096;
const MAX_ADDR_LEN: usize = 255;
const MAX_RESOLVED_ADDRS: usize = 8;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DIAL_STEP_TIMEOUT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const DIR_FLAGS: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

/// Subscription level on a persistent direct telemetry connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DirectMode {
    Summary,
    Detail,
}

impl DirectMode {
    const fn byte(self) -> u8 {
        match self {
            Self::Summary => DIRECT_MODE_SUMMARY,
            Self::Detail => DIRECT_MODE_DETAIL,
        }
    }
}

/// Authenticated ALPN matching `plakd-runner::telemetry::telemetry_alpn`.
#[must_use]
pub fn telemetry_alpn(runner_id: &str) -> Vec<u8> {
    let digest = ring::digest::digest(&ring::digest::SHA256, runner_id.as_bytes());
    [DIRECT_TELEMETRY_ALPN_PREFIX, digest.as_ref()].concat()
}

/// Validates a `host:port` authority string before DNS resolution, refusing
/// URL syntax, userinfo, paths, whitespace, or control characters without
/// echoing untrusted input in error messages.
pub fn validate_addr(addr: &str) -> Result<()> {
    if addr.is_empty()
        || addr.len() > MAX_ADDR_LEN
        || addr.contains("://")
        || addr
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'@' | b'/' | b'\\' | b'?' | b'#'))
    {
        return Err(Error::Config(
            "direct telemetry addr must be host:port without URL syntax or credentials".into(),
        ));
    }
    let Some((host, port_str)) = addr.rsplit_once(':') else {
        return Err(Error::Config(
            "direct telemetry addr must include :port".into(),
        ));
    };
    let port: u16 = port_str
        .parse()
        .map_err(|_| Error::Config("direct telemetry addr has an invalid port".into()))?;
    if port == 0 {
        return Err(Error::Config(
            "direct telemetry addr port must be non-zero".into(),
        ));
    }
    if host.is_empty() {
        return Err(Error::Config(
            "direct telemetry addr host must be non-empty".into(),
        ));
    }
    if host.starts_with('[') {
        let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) else {
            return Err(Error::Config(
                "direct telemetry addr has malformed bracketed IPv6 host".into(),
            ));
        };
        inner
            .parse::<Ipv6Addr>()
            .map_err(|_| Error::Config("direct telemetry addr has invalid IPv6 host".into()))?;
    } else if host.contains(':') {
        return Err(Error::Config(
            "direct telemetry IPv6 addr must bracket the host as [ipv6]:port".into(),
        ));
    }
    Ok(())
}

/// Admits loopback and Tailscale peer IPs, plus RFC 1918 / IPv6 ULA private LAN
/// when `allow_lan` is true. Always refuses wildcard, public, and IPv4-mapped
/// IPv6 addresses.
pub fn admit_direct_ip(ip: IpAddr, allow_lan: bool) -> Result<()> {
    if ip.is_unspecified() {
        return Err(Error::Config(
            "direct telemetry target cannot be a wildcard address".into(),
        ));
    }
    if ip.is_loopback() || is_tailnet(ip) || (allow_lan && is_private_lan(ip)) {
        return Ok(());
    }
    Err(Error::Config(
        "direct telemetry target IP is outside loopback/Tailscale (set allow_lan = true for RFC 1918/ULA LAN)".into(),
    ))
}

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

/// Decodes a printed Ed25519 public key (base64url SPKI, 59 chars).
pub fn decode_public_key(text: &str) -> Result<Vec<u8>> {
    let text = text.trim();
    let bytes = URL_SAFE_NO_PAD
        .decode(text)
        .map_err(|_| Error::Config("invalid Ed25519 public key".into()))?;
    if text.len() != 59 || bytes.len() != 44 || !bytes.starts_with(ED25519_SPKI) {
        return Err(Error::Config("invalid Ed25519 public key".into()));
    }
    Ok(bytes)
}

fn unsafe_storage(path: &Path) -> Error {
    Error::Config(format!(
        "{}: telemetry key storage must be an owned 0700 directory and single-link 0400/0600 file",
        path.display()
    ))
}

fn walk_dir(path: &Path, create: bool) -> io::Result<(File, &OsStr)> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("missing key filename"))?;
    let mut dir = File::from(fs::open(
        if path.is_absolute() { "/" } else { "." },
        DIR_FLAGS,
        Mode::empty(),
    )?);
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("missing key parent directory"))?;
    for component in parent.components() {
        match component {
            Component::RootDir | Component::CurDir => {}
            Component::Normal(part) => {
                let open = || fs::openat(&dir, part, DIR_FLAGS, Mode::empty());
                dir = match open() {
                    Err(rustix::io::Errno::NOENT) if create => {
                        match fs::mkdirat(&dir, part, Mode::RWXU) {
                            Ok(()) | Err(rustix::io::Errno::EXIST) => {}
                            Err(err) => return Err(err.into()),
                        }
                        open()?
                    }
                    result => result?,
                }
                .into();
            }
            _ => return Err(io::Error::other("disallowed path component")),
        }
    }
    Ok((dir, name))
}

fn open_private_parent(path: &Path, create: bool) -> Result<(File, &OsStr)> {
    let (dir, name) = walk_dir(path, create)
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    let stat = fs::fstat(&dir).map_err(|_| unsafe_storage(path))?;
    if stat.st_uid != rustix::process::geteuid().as_raw() || (stat.st_mode & 0o7777) != 0o700 {
        return Err(unsafe_storage(path));
    }
    Ok((dir, name))
}

fn check_private_file(path: &Path, stat: &Stat) -> Result<()> {
    if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile
        || stat.st_uid != rustix::process::geteuid().as_raw()
        || !matches!(stat.st_mode & 0o7777, 0o400 | 0o600)
        || stat.st_nlink != 1
    {
        return Err(unsafe_storage(path));
    }
    Ok(())
}

fn read_private_key_file(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let (dir, name) = open_private_parent(path, false)?;
    let before = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    check_private_file(path, &before)?;
    let file = File::from(
        fs::openat(
            &dir,
            name,
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?,
    );
    let after = fs::fstat(&file).map_err(|_| unsafe_storage(path))?;
    check_private_file(path, &after)?;
    if (before.st_dev, before.st_ino) != (after.st_dev, after.st_ino) {
        return Err(unsafe_storage(path));
    }
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_KEY_BYTES + 1));
    file.take((MAX_KEY_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    if bytes.len() > MAX_KEY_BYTES {
        return Err(Error::Config(format!(
            "{}: key file exceeds size limit",
            path.display()
        )));
    }
    Ok(bytes)
}

/// Loads a private Ed25519 client telemetry key from an owned `0700` directory
/// and single-link `0400`/`0600` regular file (`O_NOFOLLOW`, bounded read,
/// zeroized buffer). Accepts raw 48-byte DER PKCS#8 or base64url PKCS#8.
pub fn load_client_key(path: &Path) -> Result<Arc<CertifiedKey>> {
    let raw = read_private_key_file(path)?;
    if let Some(key) = certified_key(&raw) {
        return Ok(Arc::new(key));
    }
    let text = std::str::from_utf8(&raw)
        .map_err(|_| Error::Config(format!("{}: invalid Ed25519 key", path.display())))?;
    let der = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(text.trim())
            .map_err(|_| Error::Config(format!("{}: invalid Ed25519 key", path.display())))?,
    );
    certified_key(&der)
        .map(Arc::new)
        .ok_or_else(|| Error::Config(format!("{}: invalid Ed25519 key", path.display())))
}

/// Generates a fresh `0600` Ed25519 client telemetry key file atomically inside
/// an owned `0700` directory (`O_NOFOLLOW`, exclusive temp file + atomic rename)
/// and returns its printed base64url SPKI public key.
pub fn generate_client_key(path: &Path, replace: bool) -> Result<String> {
    let (dir, name) = open_private_parent(path, true)?;
    dir.lock()
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
    let incumbent = match fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) if replace => {
            check_private_file(path, &stat)?;
            Some(stat)
        }
        Ok(_) => {
            return Err(Error::Config(format!(
                "{}: key file already exists",
                path.display()
            )));
        }
        Err(rustix::io::Errno::NOENT) => None,
        Err(err) => return Err(Error::Config(format!("{}: {err}", path.display()))),
    };

    let mut doc = Zeroizing::new([0u8; 48]);
    doc[..16].copy_from_slice(ED25519_PKCS8);
    ring::rand::SystemRandom::new()
        .fill(&mut doc[16..])
        .map_err(|_| Error::Config("CSPRNG failed".into()))?;
    let key =
        certified_key(doc.as_ref()).ok_or_else(|| Error::Config("key derivation failed".into()))?;
    let public = key
        .cert
        .first()
        .map(|cert| URL_SAFE_NO_PAD.encode(cert.as_ref()))
        .ok_or_else(|| Error::Config("missing public key".into()))?;

    let mut nonce = [0u8; 16];
    ring::rand::SystemRandom::new()
        .fill(&mut nonce)
        .map_err(|_| Error::Config("CSPRNG failed".into()))?;
    let staged = format!(".telemetry-key-{}", URL_SAFE_NO_PAD.encode(nonce));
    let file = File::from(
        fs::openat(
            &dir,
            staged.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?,
    );

    let publish = || -> Result<()> {
        fs::fchmod(&file, Mode::RUSR | Mode::WUSR)
            .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
        (&file)
            .write_all(doc.as_ref())
            .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
        file.sync_all()
            .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
        let retained = fs::fstat(&dir).map_err(|_| unsafe_storage(path))?;
        let current =
            fs::fstat(open_private_parent(path, false)?.0).map_err(|_| unsafe_storage(path))?;
        if (retained.st_dev, retained.st_ino) != (current.st_dev, current.st_ino) {
            return Err(unsafe_storage(path));
        }
        if let Some(incumbent) = incumbent {
            let current = fs::statat(&dir, name, AtFlags::SYMLINK_NOFOLLOW)
                .map_err(|_| unsafe_storage(path))?;
            check_private_file(path, &current)?;
            if (incumbent.st_dev, incumbent.st_ino) != (current.st_dev, current.st_ino) {
                return Err(unsafe_storage(path));
            }
            fs::renameat(&dir, staged.as_str(), &dir, name)
                .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
        } else {
            fs::renameat_with(
                &dir,
                staged.as_str(),
                &dir,
                name,
                fs::RenameFlags::NOREPLACE,
            )
            .map_err(|err| Error::Config(format!("{}: {err}", path.display())))?;
        }
        Ok(())
    };
    if let Err(err) = publish() {
        let _ = fs::unlinkat(&dir, staged.as_str(), AtFlags::empty());
        return Err(err);
    }
    let _ = dir.sync_all();
    Ok(public)
}

/// Prints the base64url SPKI public key of an existing private key file.
pub fn public_key_from_file(path: &Path) -> Result<String> {
    let key = load_client_key(path)?;
    key.cert
        .first()
        .map(|cert| URL_SAFE_NO_PAD.encode(cert.as_ref()))
        .ok_or_else(|| Error::Config("missing public key".into()))
}

fn certified_key(pkcs8: &[u8]) -> Option<CertifiedKey> {
    let signer =
        rustls::crypto::ring::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8)).ok()?;
    let public = signer.public_key()?.as_ref().to_vec();
    Some(CertifiedKey::new(
        vec![CertificateDer::from(public)],
        signer,
    ))
}

#[derive(Debug)]
struct PinnedServer {
    peer: Vec<u8>,
    provider: Arc<CryptoProvider>,
}

impl PinnedServer {
    fn check_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
    ) -> std::result::Result<(), rustls::Error> {
        if !chain.is_empty() || !bool::from(self.peer.as_slice().ct_eq(cert.as_ref())) {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::UnknownIssuer,
            ));
        }
        Ok(())
    }
}

impl ServerCertVerifier for PinnedServer {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        self.check_cert(cert, chain)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::InvalidCertificate(
            CertificateError::BadSignature,
        ))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.check_cert(cert, &[])?;
        if signature.scheme != SignatureScheme::ED25519 {
            return Err(rustls::Error::InvalidCertificate(
                CertificateError::BadSignature,
            ));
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

/// Incremental, cancellation-safe frame reader state retained across
/// `tokio::select!` cancellations so live mode switching never desynchronizes
/// the TLS stream framing.
#[derive(Default)]
struct FrameReader {
    header: [u8; 4],
    header_read: usize,
    body: Vec<u8>,
    body_read: usize,
}

impl FrameReader {
    /// Cancel-safe frame read: dropping the future at any await point preserves
    /// all already-consumed header or body bytes for the next call.
    async fn read_frame<R: AsyncRead + Unpin>(&mut self, reader: &mut R) -> Result<Vec<u8>> {
        while self.header_read < 4 {
            let n = reader
                .read(&mut self.header[self.header_read..])
                .await
                .map_err(|source| Error::Closed(source.to_string()))?;
            if n == 0 {
                return Err(Error::Closed("direct telemetry stream closed".into()));
            }
            self.header_read += n;
        }
        let size = u32::from_be_bytes(self.header) as usize;
        if size == 0 || size > DIRECT_TELEMETRY_MAX_FRAME_BYTES {
            return Err(Error::Protocol(format!(
                "direct telemetry frame size {size} out of bounds"
            )));
        }
        if self.body.len() != size {
            self.body.resize(size, 0);
            self.body_read = 0;
        }
        while self.body_read < size {
            let n = reader
                .read(&mut self.body[self.body_read..size])
                .await
                .map_err(|source| Error::Closed(source.to_string()))?;
            if n == 0 {
                return Err(Error::Closed("direct telemetry stream closed".into()));
            }
            self.body_read += n;
        }
        self.header_read = 0;
        self.body_read = 0;
        Ok(std::mem::take(&mut self.body))
    }
}

/// Persistent mutually-authenticated TLS 1.3 direct telemetry stream to one runner.
pub struct DirectStream {
    stream: TlsStream<TcpStream>,
    runner_id: String,
    mode: DirectMode,
    reader: FrameReader,
}

impl DirectStream {
    /// Validates `config.addr`, resolves it once, verifies every resolved IP is
    /// on loopback/Tailscale (or private LAN when `allow_lan`), performs a
    /// mutual RFC 7250 Ed25519 TLS 1.3 handshake pinned to `config.public_key`
    /// and `config.runner_id`, and sends the initial subscription mode byte.
    pub async fn connect(config: &DirectMachineConfig, initial_mode: DirectMode) -> Result<Self> {
        if config.runner_id.trim().is_empty() {
            return Err(Error::Config(
                "direct telemetry runner_id must be non-empty".into(),
            ));
        }
        validate_addr(&config.addr)?;
        let server_pub = decode_public_key(&config.public_key)?;
        let client_key = load_client_key(&config.client_key_file)?;
        if client_key
            .cert
            .first()
            .is_none_or(|ours| bool::from(ours.as_ref().ct_eq(server_pub.as_slice())))
        {
            return Err(Error::Config(
                "direct telemetry client key must differ from runner public key".into(),
            ));
        }

        tokio::time::timeout(
            CONNECT_TIMEOUT,
            Self::connect_inner(config, server_pub, client_key, initial_mode),
        )
        .await
        .map_err(|_| Error::Timeout("direct telemetry connect"))?
    }

    async fn connect_inner(
        config: &DirectMachineConfig,
        server_pub: Vec<u8>,
        client_key: Arc<CertifiedKey>,
        initial_mode: DirectMode,
    ) -> Result<Self> {
        let resolved: Vec<SocketAddr> = tokio::net::lookup_host(&config.addr)
            .await
            .map_err(|source| Error::Connect {
                url: "direct-telemetry".into(),
                source: Box::new(source),
            })?
            .collect();
        if resolved.is_empty() {
            return Err(Error::Config(
                "direct telemetry address resolved to no IPs".into(),
            ));
        }
        for addr in &resolved {
            admit_direct_ip(addr.ip(), config.allow_lan)?;
        }

        let mut last_err = None;
        let mut connected = None;
        for addr in resolved.into_iter().take(MAX_RESOLVED_ADDRS) {
            match tokio::time::timeout(DIAL_STEP_TIMEOUT, TcpStream::connect(addr)).await {
                Ok(Ok(tcp)) => {
                    let _ = tcp.set_nodelay(true);
                    connected = Some(tcp);
                    break;
                }
                Ok(Err(err)) => last_err = Some(err),
                Err(_) => {
                    last_err = Some(io::Error::new(io::ErrorKind::TimedOut, "connect timed out"));
                }
            }
        }
        let tcp = connected.ok_or_else(|| Error::Connect {
            url: "direct-telemetry".into(),
            source: Box::new(last_err.unwrap_or_else(|| {
                io::Error::new(io::ErrorKind::ConnectionRefused, "unreachable")
            })),
        })?;

        let alpn = telemetry_alpn(&config.runner_id);
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let pin = Arc::new(PinnedServer {
            peer: server_pub,
            provider: Arc::clone(&provider),
        });
        let mut tls_cfg = ClientConfig::builder_with_details(
            provider,
            Arc::new(rustls::time_provider::DefaultTimeProvider),
        )
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| Error::Config("TLS 1.3 unavailable".into()))?
        .dangerous()
        .with_custom_certificate_verifier(pin)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(client_key)));
        tls_cfg.alpn_protocols = vec![alpn.clone()];
        tls_cfg.resumption = Resumption::disabled();
        tls_cfg.enable_sni = false;

        let server_name = ServerName::try_from(DIRECT_TELEMETRY_SERVER_NAME)
            .map_err(|_| Error::Config("invalid telemetry server name".into()))?;
        let mut stream = TlsConnector::from(Arc::new(tls_cfg))
            .connect(server_name, tcp)
            .await
            .map_err(|source| Error::Socket(Box::new(source)))?;
        if stream.get_ref().1.alpn_protocol() != Some(alpn.as_slice()) {
            return Err(Error::Handshake("direct telemetry ALPN mismatch".into()));
        }

        stream
            .write_all(&[initial_mode.byte()])
            .await
            .map_err(|source| Error::Socket(Box::new(source)))?;
        stream
            .flush()
            .await
            .map_err(|source| Error::Socket(Box::new(source)))?;

        Ok(Self {
            stream,
            runner_id: config.runner_id.clone(),
            mode: initial_mode,
            reader: FrameReader::default(),
        })
    }

    /// Switches between compact summary mode and full detail mode on the live TLS stream.
    pub async fn set_mode(&mut self, mode: DirectMode) -> Result<()> {
        if self.mode == mode {
            return Ok(());
        }
        tokio::time::timeout(DIAL_STEP_TIMEOUT, async {
            self.stream.write_all(&[mode.byte()]).await?;
            self.stream.flush().await
        })
        .await
        .map_err(|_| Error::Timeout("updating telemetry mode"))?
        .map_err(|source| Error::Socket(Box::new(source)))?;
        self.mode = mode;
        Ok(())
    }

    /// Reads the next length-prefixed JSON `DirectSnapshot` from the runner.
    ///
    /// Cancellation-safe: safe to use directly inside `tokio::select!` while
    /// switching subscription modes without corrupting the stream framing.
    pub async fn next_snapshot(&mut self) -> Result<DirectSnapshot> {
        let body = tokio::time::timeout(IO_TIMEOUT, self.reader.read_frame(&mut self.stream))
            .await
            .map_err(|_| Error::Timeout("direct telemetry frame"))??;
        let snapshot: DirectSnapshot =
            serde_json::from_slice(&body).map_err(|source| Error::Decode(Box::new(source)))?;
        if snapshot.runner_id != self.runner_id {
            return Err(Error::Protocol(
                "direct telemetry runner_id did not match pinned target".into(),
            ));
        }
        Ok(snapshot)
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn private_tempdir() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = dir.path().canonicalize().unwrap();
        let sub = root.join("keys");
        std::fs::create_dir(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        (dir, sub)
    }

    #[test]
    fn egress_ip_guard_allows_loopback_tailscale_and_opt_in_lan_and_blocks_mapped_v6() {
        for ok in ["127.0.0.1", "::1", "100.64.1.2", "fd7a:115c:a1e0::5"] {
            assert!(admit_direct_ip(ok.parse().unwrap(), false).is_ok(), "{ok}");
        }
        for lan in ["192.168.1.10", "10.0.0.2", "172.16.0.9", "fd00::1"] {
            assert!(
                admit_direct_ip(lan.parse().unwrap(), false).is_err(),
                "{lan}"
            );
            assert!(admit_direct_ip(lan.parse().unwrap(), true).is_ok(), "{lan}");
        }
        for bad in [
            "0.0.0.0",
            "::",
            "8.8.8.8",
            "2606:4700:4700::1111",
            "::ffff:8.8.8.8",
            "::ffff:127.0.0.1",
            "::ffff:192.168.1.1",
            "fe80::1",
        ] {
            assert!(
                admit_direct_ip(bad.parse().unwrap(), false).is_err(),
                "{bad}"
            );
            assert!(
                admit_direct_ip(bad.parse().unwrap(), true).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn addr_validator_rejects_url_credentials_without_echoing_them() {
        assert!(validate_addr("100.64.0.2:9477").is_ok());
        assert!(validate_addr("[fd7a:115c:a1e0::1]:9477").is_ok());
        assert!(validate_addr("tars1.tailnet.ts.net:9477").is_ok());

        for bad in [
            "https://secret:token@127.0.0.1:9477/path",
            "secret_user@127.0.0.1:9477",
            "127.0.0.1:0",
            "fd7a:115c:a1e0::1:9477",
            "127.0.0.1:9477\r\n",
        ] {
            let err = validate_addr(bad).unwrap_err().to_string();
            assert!(!err.contains("secret"), "error leaked input: {err}");
        }
    }

    #[test]
    fn generated_client_key_enforces_private_dir_no_symlink_no_hardlink_and_safe_replace() {
        let (_dir, sub) = private_tempdir();
        let path = sub.join("client.key");
        let public = generate_client_key(&path, false).unwrap();
        assert_eq!(public.len(), 59);
        assert!(decode_public_key(&public).is_ok());
        assert_eq!(public_key_from_file(&path).unwrap(), public);
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        // Replacement succeeds atomically on an existing safe 0600 file.
        let rotated = generate_client_key(&path, true).unwrap();
        assert_ne!(rotated, public);
        assert_eq!(public_key_from_file(&path).unwrap(), rotated);

        // Refuses replacement and loading of a 0644 file.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_client_key(&path).is_err());
        assert!(generate_client_key(&path, true).is_err());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

        // Refuses hard-linked key files (st_nlink > 1).
        let link = sub.join("hardlink.key");
        std::fs::hard_link(&path, &link).unwrap();
        assert!(load_client_key(&path).is_err());
        assert!(generate_client_key(&path, true).is_err());
        std::fs::remove_file(&link).unwrap();

        // Refuses symlinks on both load and replace.
        let sym = sub.join("sym.key");
        std::os::unix::fs::symlink(&path, &sym).unwrap();
        assert!(load_client_key(&sym).is_err());
        assert!(generate_client_key(&sym, true).is_err());

        // Refuses a relaxed parent directory (0755).
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(load_client_key(&path).is_err());
        assert!(generate_client_key(&sub.join("other.key"), false).is_err());
    }

    #[tokio::test]
    async fn frame_reader_is_cancellation_safe_across_fragmented_header_and_body() {
        let (mut tx, mut rx) = tokio::io::duplex(64);
        let payload = b"{\"runner_id\":\"r-1\",\"live\":true}";
        let len = u32::try_from(payload.len()).unwrap().to_be_bytes();

        // Send only 2 bytes of the 4-byte header, start reading, then cancel!
        tx.write_all(&len[..2]).await.unwrap();
        let mut reader = FrameReader::default();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), reader.read_frame(&mut rx))
                .await
                .is_err()
        );

        // Send rest of header + half of body, start reading, then cancel again!
        tx.write_all(&len[2..]).await.unwrap();
        tx.write_all(&payload[..10]).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), reader.read_frame(&mut rx))
                .await
                .is_err()
        );

        // Send remainder of body and verify exact intact frame decoding!
        tx.write_all(&payload[10..]).await.unwrap();
        let decoded = reader.read_frame(&mut rx).await.unwrap();
        assert_eq!(decoded, payload);
    }
}
