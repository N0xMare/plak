//! The edge carrier inside a hosted object (chapter 04 §2.9): TLS 1.3 with
//! mutually pinned raw Ed25519 public keys (RFC 7250), the runner as client
//! and the host as server, without resumption or early data, and with the
//! relay route bound into the authenticated ALPN. The handshake is the
//! native carrier's, byte for byte; rustls's unbuffered API leaves every
//! byte of I/O to the object, and its ring provider builds for wasm32.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption, UnbufferedClientConnection};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{
    AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage, UnbufferedServerConnection,
};
use rustls::sign::CertifiedKey;
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};

/// The carrier label; the SHA-256 of the relay URL follows it in the ALPN.
const LABEL: &[u8] = b"plak-runner-edge/v1;runner=client;host=server;";
/// The DER prefix of an Ed25519 `SubjectPublicKeyInfo`.
const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
/// Ciphertext held before the next record completes.
const MAX_BUFFERED: usize = 256 * 1024;

/// A failed or refused carrier. It authorizes nothing and closes the channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CarrierError(&'static str);

impl fmt::Display for CarrierError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "runner edge carrier: {}", self.0)
    }
}

impl std::error::Error for CarrierError {}

/// The authenticated ALPN for one relay route URL.
#[must_use]
pub fn alpn(relay_url: &str) -> Vec<u8> {
    let digest = ring::digest::digest(&ring::digest::SHA256, relay_url.as_bytes());
    [LABEL, digest.as_ref()].concat()
}

/// Decodes a public endpoint key in its printed form (base64url SPKI).
///
/// # Errors
/// Refuses anything but an Ed25519 key.
pub fn public_key(text: &str) -> Result<Vec<u8>, CarrierError> {
    let bytes = base64url(text).ok_or(CarrierError("invalid public key"))?;
    if text.len() != 59 || bytes.len() != 44 || !bytes.starts_with(ED25519_SPKI) {
        return Err(CarrierError("invalid public key"));
    }
    Ok(bytes)
}

/// Decodes an endpoint private key: the base64url PKCS#8 document the
/// native `runner edge-key generate` file holds.
///
/// # Errors
/// Refuses anything but an Ed25519 key.
pub fn private_key(text: &str) -> Result<Arc<CertifiedKey>, CarrierError> {
    let bytes = base64url(text.trim()).ok_or(CarrierError("invalid private key"))?;
    let private = PrivatePkcs8KeyDer::from(bytes);
    let signer = rustls::crypto::ring::sign::any_eddsa_type(&private)
        .map_err(|_| CarrierError("invalid private key"))?;
    let public = signer
        .public_key()
        .ok_or(CarrierError("invalid private key"))?
        .as_ref()
        .to_vec();
    Ok(Arc::new(CertifiedKey::new(
        vec![CertificateDer::from(public)],
        signer,
    )))
}

/// The printed public key of an endpoint key.
#[must_use]
pub fn printed_public_key(key: &CertifiedKey) -> String {
    key.cert
        .first()
        .map_or_else(String::new, |cert| base64url_encode(cert.as_ref()))
}

fn base64url(text: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
}

fn base64url_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

#[derive(Debug)]
struct Clock;

impl TimeProvider for Clock {
    fn current_time(&self) -> Option<UnixTime> {
        Some(UnixTime::since_unix_epoch(wall()))
    }
}

#[cfg(target_arch = "wasm32")]
fn wall() -> Duration {
    Duration::from_millis(js_sys::Date::now() as u64)
}

#[cfg(not(target_arch = "wasm32"))]
fn wall() -> Duration {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
}

/// Processes buffered records until the connection needs more input,
/// sealing queued plaintext whenever the connection may send it.
macro_rules! pump_records {
    ($conn:expr, $carrier:expr) => {
        loop {
            let UnbufferedStatus { discard, state } =
                $conn.process_tls_records(&mut $carrier.incoming);
            let state = state.map_err(|_| CarrierError("authentication or record failure"))?;
            let mut stop = false;
            match state {
                ConnectionState::ReadTraffic(mut traffic) => {
                    while let Some(record) = traffic.next_record() {
                        let record =
                            record.map_err(|_| CarrierError("authentication or record failure"))?;
                        $carrier.plaintext.extend_from_slice(record.payload);
                    }
                }
                ConnectionState::EncodeTlsData(mut encode) => {
                    append(
                        &mut $carrier.outgoing,
                        18 * 1024,
                        |buffer| encode.encode(buffer),
                        encode_size,
                    )?;
                }
                ConnectionState::TransmitTlsData(mut transmit) => {
                    // Plaintext is sealed only after the ALPN transcript check.
                    if $carrier.established
                        && !$carrier.pending.is_empty()
                        && let Some(mut write) = transmit.may_encrypt_app_data()
                    {
                        let pending = std::mem::take(&mut $carrier.pending);
                        append(
                            &mut $carrier.outgoing,
                            pending.len() + 1024 + pending.len() / 64,
                            |buffer| write.encrypt(&pending, buffer),
                            encrypt_size,
                        )?;
                    }
                    transmit.done();
                }
                ConnectionState::WriteTraffic(mut write) => {
                    if $carrier.established && !$carrier.pending.is_empty() {
                        let pending = std::mem::take(&mut $carrier.pending);
                        append(
                            &mut $carrier.outgoing,
                            pending.len() + 1024 + pending.len() / 64,
                            |buffer| write.encrypt(&pending, buffer),
                            encrypt_size,
                        )?;
                    }
                    stop = true;
                }
                ConnectionState::BlockedHandshake => stop = true,
                ConnectionState::PeerClosed | ConnectionState::Closed => {
                    $carrier.closed = true;
                    stop = true;
                }
                _ => return Err(CarrierError("unexpected early data")),
            }
            $carrier.incoming.drain(..discard);
            if stop {
                break;
            }
        }
    };
}

enum Conn {
    Host(UnbufferedServerConnection),
    Runner(UnbufferedClientConnection),
}

/// One endpoint of the carrier, without I/O.
pub struct Carrier {
    conn: Conn,
    alpn: Vec<u8>,
    incoming: Vec<u8>,
    outgoing: Vec<u8>,
    pending: Vec<u8>,
    plaintext: Vec<u8>,
    established: bool,
    closed: bool,
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn distinct(key: &CertifiedKey, peer: &[u8]) -> Result<(), CarrierError> {
    if key.cert.first().is_none_or(|ours| ours.as_ref() == peer) {
        return Err(CarrierError("endpoint keys must differ"));
    }
    Ok(())
}

impl Carrier {
    /// The host end (TLS server) pinned to the runner's public key.
    ///
    /// # Errors
    /// Refuses equal keys or a configuration rustls refuses.
    pub fn host(
        key: Arc<CertifiedKey>,
        runner: Vec<u8>,
        relay_url: &str,
    ) -> Result<Self, CarrierError> {
        distinct(&key, &runner)?;
        let provider = provider();
        let pin = Arc::new(Pin {
            peer: runner,
            provider: provider.clone(),
        });
        let mut config = rustls::ServerConfig::builder_with_details(provider, Arc::new(Clock))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| CarrierError("TLS 1.3 unavailable"))?
            .with_client_cert_verifier(pin)
            .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
        let alpn = alpn(relay_url);
        config.alpn_protocols = vec![alpn.clone()];
        config.session_storage = Arc::new(NoServerSessionStorage {});
        config.send_tls13_tickets = 0;
        let conn = UnbufferedServerConnection::new(Arc::new(config))
            .map_err(|_| CarrierError("server configuration refused"))?;
        Ok(Self::new(Conn::Host(conn), alpn))
    }

    /// The runner end (TLS client) pinned to the host's public key.
    ///
    /// # Errors
    /// Refuses equal keys or a configuration rustls refuses.
    pub fn runner(
        key: Arc<CertifiedKey>,
        host: Vec<u8>,
        relay_url: &str,
    ) -> Result<Self, CarrierError> {
        distinct(&key, &host)?;
        let provider = provider();
        let pin = Arc::new(Pin {
            peer: host,
            provider: provider.clone(),
        });
        let mut config = rustls::ClientConfig::builder_with_details(provider, Arc::new(Clock))
            .with_protocol_versions(&[&rustls::version::TLS13])
            .map_err(|_| CarrierError("TLS 1.3 unavailable"))?
            .dangerous()
            .with_custom_certificate_verifier(pin)
            .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key)));
        let alpn = alpn(relay_url);
        config.alpn_protocols = vec![alpn.clone()];
        config.resumption = Resumption::disabled();
        config.enable_sni = false;
        let name =
            ServerName::try_from("runner-edge.invalid").map_err(|_| CarrierError("server name"))?;
        let conn = UnbufferedClientConnection::new(Arc::new(config), name)
            .map_err(|_| CarrierError("client configuration refused"))?;
        let mut carrier = Self::new(Conn::Runner(conn), alpn);
        carrier.pump()?;
        Ok(carrier)
    }

    const fn new(conn: Conn, alpn: Vec<u8>) -> Self {
        Self {
            conn,
            alpn,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            pending: Vec::new(),
            plaintext: Vec::new(),
            established: false,
            closed: false,
        }
    }

    /// Whether the pinned handshake completed.
    #[must_use]
    pub const fn established(&self) -> bool {
        self.established
    }

    /// Whether the peer closed the carrier.
    #[must_use]
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Feeds ciphertext from the relay.
    ///
    /// # Errors
    /// Any authentication, order or transcript failure; the carrier is then
    /// unusable.
    pub fn receive(&mut self, bytes: &[u8]) -> Result<(), CarrierError> {
        if self.incoming.len() + bytes.len() > MAX_BUFFERED {
            return Err(CarrierError("unread ciphertext exceeds its bound"));
        }
        self.incoming.extend_from_slice(bytes);
        self.pump()
    }

    /// Queues plaintext; it is sealed once the handshake completes.
    ///
    /// # Errors
    /// A failed carrier.
    pub fn send(&mut self, bytes: &[u8]) -> Result<(), CarrierError> {
        if self.closed {
            return Err(CarrierError("closed"));
        }
        self.pending.extend_from_slice(bytes);
        self.pump()
    }

    /// Ciphertext to send to the relay.
    pub fn take_outgoing(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    /// Authenticated plaintext from the peer.
    pub fn take_plaintext(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.plaintext)
    }

    fn pump(&mut self) -> Result<(), CarrierError> {
        let (handshaking, alpn) = match &mut self.conn {
            Conn::Host(conn) => {
                pump_records!(conn, self);
                (
                    conn.is_handshaking(),
                    conn.alpn_protocol().map(<[u8]>::to_vec),
                )
            }
            Conn::Runner(conn) => {
                pump_records!(conn, self);
                (
                    conn.is_handshaking(),
                    conn.alpn_protocol().map(<[u8]>::to_vec),
                )
            }
        };
        if !handshaking && !self.established {
            if alpn.as_deref() != Some(self.alpn.as_slice()) {
                return Err(CarrierError("ALPN transcript mismatch"));
            }
            self.established = true;
            // Plaintext queued during the handshake goes out now.
            if !self.pending.is_empty() {
                return self.pump();
            }
        }
        Ok(())
    }
}

fn append<E>(
    outgoing: &mut Vec<u8>,
    estimate: usize,
    mut write: impl FnMut(&mut [u8]) -> Result<usize, E>,
    required: impl Fn(&E) -> Option<usize>,
) -> Result<(), CarrierError> {
    let mut size = estimate;
    for _ in 0..2 {
        let start = outgoing.len();
        outgoing.resize(start + size, 0);
        match write(&mut outgoing[start..]) {
            Ok(written) => {
                outgoing.truncate(start + written);
                return Ok(());
            }
            Err(error) => {
                outgoing.truncate(start);
                size = required(&error).ok_or(CarrierError("record encoding failed"))?;
            }
        }
    }
    Err(CarrierError("record encoding failed"))
}

const fn encode_size(error: &EncodeError) -> Option<usize> {
    match error {
        EncodeError::InsufficientSize(size) => Some(size.required_size),
        EncodeError::AlreadyEncoded => None,
    }
}

const fn encrypt_size(error: &EncryptError) -> Option<usize> {
    match error {
        EncryptError::InsufficientSize(size) => Some(size.required_size),
        EncryptError::EncryptExhausted => None,
    }
}

#[derive(Debug)]
struct Pin {
    peer: Vec<u8>,
    provider: Arc<CryptoProvider>,
}

impl Pin {
    fn check_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
    ) -> Result<(), Error> {
        if cert.as_ref() != self.peer || !chain.is_empty() {
            return Err(Error::InvalidCertificate(CertificateError::UnknownIssuer));
        }
        Ok(())
    }

    fn signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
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
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        self.check_cert(cert, chain)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        Err(Error::InvalidCertificate(CertificateError::BadSignature))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

impl ClientCertVerifier for Pin {
    fn verify_client_cert(
        &self,
        cert: &CertificateDer<'_>,
        chain: &[CertificateDer<'_>],
        _: UnixTime,
    ) -> Result<ClientCertVerified, Error> {
        self.check_cert(cert, chain)?;
        Ok(ClientCertVerified::assertion())
    }

    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        ServerCertVerifier::verify_tls12_signature(self, message, cert, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.signature(message, cert, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }

    fn requires_raw_public_keys(&self) -> bool {
        true
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
#[allow(clippy::unwrap_used, reason = "carrier fixtures")]
mod tests;
