//! The runner edge policy both carrier ends share (chapter 04 §2.9): the
//! endpoint key forms, the TLS configuration of each end, the authenticated
//! ALPN, the pinned raw Ed25519 key verifier and the relay leg framing. It
//! does no I/O. The native carrier here and the hosted object's
//! unbuffered carrier in `plakd-cloudflare` both compile this one file.

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{AlwaysResolvesClientRawPublicKeys, Resumption};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{
    CertificateDer, PrivatePkcs8KeyDer, ServerName, SubjectPublicKeyInfoDer, UnixTime,
};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::server::{AlwaysResolvesServerRawPublicKeys, NoServerSessionStorage};
use rustls::sign::CertifiedKey;
use rustls::time_provider::TimeProvider;
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error, ServerConfig,
    SignatureScheme,
};

/// The DER prefix of an Ed25519 `SubjectPublicKeyInfo`.
pub const ED25519_SPKI: &[u8] = b"\x30\x2a\x30\x05\x06\x03\x2b\x65\x70\x03\x21\x00";
/// The fixed TLS server name; the runner sends no SNI.
pub const SERVER_NAME: &str = "runner-edge.invalid";
/// The carrier label; the SHA-256 of the relay URL follows it in the ALPN.
const LABEL: &[u8] = b"plak-runner-edge/v1;runner=client;host=server;";

/// Largest chunk the relay forwards.
pub const CHUNK: usize = 32 * 1024;
/// Chunks in flight before the relay returns credit.
pub const WINDOW: usize = 8;
/// The relay's receipt prefix on each delivered chunk.
pub const RECEIPT: usize = 36;
/// The relay paired both legs.
pub const READY: &str = "edge-ready-v1";
/// The relay's answer to a probe while unpaired.
pub const IDLE: &str = "edge-idle-v1";
/// One chunk this leg sent was read.
pub const CREDIT: &str = "edge-credit-v1";
/// This leg read the chunk with the receipt that follows.
pub const READ: &str = "edge-read-v1:";

/// The authenticated ALPN for one relay route URL. ALPN is part of the TLS
/// transcript: the URL covers the deployment, machine fingerprint and home,
/// and TLS distinguishes client (runner) from server (host).
#[must_use]
pub fn alpn(relay_url: &str) -> Vec<u8> {
    let digest = ring::digest::digest(&ring::digest::SHA256, relay_url.as_bytes());
    [LABEL, digest.as_ref()].concat()
}

/// Decodes a peer's public endpoint key in its printed form (base64url
/// SPKI); `None` for anything but an Ed25519 key.
#[must_use]
pub fn public_key(text: &str) -> Option<Vec<u8>> {
    let bytes = URL_SAFE_NO_PAD.decode(text).ok()?;
    (text.len() == 59 && bytes.len() == 44 && bytes.starts_with(ED25519_SPKI)).then_some(bytes)
}

/// The endpoint key of a PKCS#8 Ed25519 document, presented as its raw
/// public key; `None` for anything else.
#[must_use]
pub fn certified_key(pkcs8: &[u8]) -> Option<CertifiedKey> {
    let signer =
        rustls::crypto::ring::sign::any_eddsa_type(&PrivatePkcs8KeyDer::from(pkcs8)).ok()?;
    let public = signer.public_key()?.as_ref().to_vec();
    Some(CertifiedKey::new(
        vec![CertificateDer::from(public)],
        signer,
    ))
}

/// The printed form of an endpoint key's public half.
#[must_use]
pub fn printed_public_key(key: &CertifiedKey) -> Option<String> {
    key.cert
        .first()
        .map(|cert| URL_SAFE_NO_PAD.encode(cert.as_ref()))
}

/// The runner end's TLS 1.3 client: pinned to the host's key, its own raw
/// key as client certificate, no resumption and no SNI.
///
/// # Errors
/// Refuses equal endpoint keys or a configuration rustls refuses.
pub fn client_config(
    key: Arc<CertifiedKey>,
    host: Vec<u8>,
    relay_url: &str,
    clock: Arc<dyn TimeProvider>,
) -> Result<ClientConfig, &'static str> {
    distinct(&key, &host)?;
    let provider = provider();
    let pin = Arc::new(Pin::new(host, provider.clone()));
    let mut config = ClientConfig::builder_with_details(provider, clock)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| "TLS 1.3 unavailable")?
        .dangerous()
        .with_custom_certificate_verifier(pin)
        .with_client_cert_resolver(Arc::new(AlwaysResolvesClientRawPublicKeys::new(key)));
    config.alpn_protocols = vec![alpn(relay_url)];
    config.resumption = Resumption::disabled();
    config.enable_sni = false;
    Ok(config)
}

/// The host end's TLS 1.3 server: pinned to the runner's key, its own raw
/// key as certificate, no session storage and no tickets.
///
/// # Errors
/// Refuses equal endpoint keys or a configuration rustls refuses.
#[allow(
    dead_code,
    reason = "the native runner is the host end only in its tests"
)]
pub fn server_config(
    key: Arc<CertifiedKey>,
    runner: Vec<u8>,
    relay_url: &str,
    clock: Arc<dyn TimeProvider>,
) -> Result<ServerConfig, &'static str> {
    distinct(&key, &runner)?;
    let provider = provider();
    let pin = Arc::new(Pin::new(runner, provider.clone()));
    let mut config = ServerConfig::builder_with_details(provider, clock)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|_| "TLS 1.3 unavailable")?
        .with_client_cert_verifier(pin)
        .with_cert_resolver(Arc::new(AlwaysResolvesServerRawPublicKeys::new(key)));
    config.alpn_protocols = vec![alpn(relay_url)];
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(config)
}

fn provider() -> Arc<CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

fn distinct(key: &CertifiedKey, peer: &[u8]) -> Result<(), &'static str> {
    if key.cert.first().is_none_or(|ours| ours.as_ref() == peer) {
        return Err("endpoint keys must differ");
    }
    Ok(())
}

/// Accepts only the one pinned raw public key, with no chain, signing with
/// Ed25519 under TLS 1.3.
#[derive(Debug)]
pub struct Pin {
    peer: Vec<u8>,
    provider: Arc<CryptoProvider>,
}

impl Pin {
    #[must_use]
    pub const fn new(peer: Vec<u8>, provider: Arc<CryptoProvider>) -> Self {
        Self { peer, provider }
    }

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
