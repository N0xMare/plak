//! The runner edge policy both carrier ends share (chapter 04 §2.9): the
//! authenticated ALPN, the pinned raw Ed25519 key verifier and the relay leg
//! framing. It does no I/O. The native carrier here and the hosted object's
//! unbuffered carrier in `plakd-cloudflare` both compile this one file.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls13_signature_with_raw_key};
use rustls::pki_types::{CertificateDer, ServerName, SubjectPublicKeyInfoDer, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{CertificateError, DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};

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
