//! The edge carrier inside a hosted object (chapter 04 §2.9): TLS 1.3 with
//! mutually pinned raw Ed25519 public keys (RFC 7250), the runner as client
//! and the host as server, without resumption or early data, and with the
//! relay route bound into the authenticated ALPN. The handshake is the
//! native carrier's, byte for byte; rustls's unbuffered API leaves every
//! byte of I/O to the object, and its ring provider builds for wasm32.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use plakous::model::Clock;
use rustls::client::UnbufferedClientConnection;
use rustls::pki_types::{ServerName, UnixTime};
use rustls::server::UnbufferedServerConnection;
use rustls::sign::CertifiedKey;
use rustls::time_provider::TimeProvider;
use rustls::unbuffered::{ConnectionState, EncodeError, EncryptError, UnbufferedStatus};

use super::policy::{SERVER_NAME, alpn, certified_key, client_config, server_config};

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

/// Decodes a public endpoint key in its printed form (base64url SPKI).
///
/// # Errors
/// Refuses anything but an Ed25519 key.
pub fn public_key(text: &str) -> Result<Vec<u8>, CarrierError> {
    super::policy::public_key(text).ok_or(CarrierError("invalid public key"))
}

/// Decodes an endpoint private key: the base64url PKCS#8 document the
/// native `runner edge-key generate` file holds.
///
/// # Errors
/// Refuses anything but an Ed25519 key.
pub fn private_key(text: &str) -> Result<Arc<CertifiedKey>, CarrierError> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text.trim())
        .ok()
        .and_then(|bytes| certified_key(&bytes))
        .map(Arc::new)
        .ok_or(CarrierError("invalid private key"))
}

/// Generates a fresh Ed25519 endpoint private key in its printed base64url
/// PKCS#8 form.
///
/// # Errors
/// Returns an error if the platform CSPRNG fails.
pub fn generate_key() -> Result<String, CarrierError> {
    use base64::Engine as _;
    let document =
        ring::signature::Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new())
            .map_err(|_| CarrierError("key generation failed"))?;
    Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(document.as_ref()))
}

/// The printed public key of an endpoint key.
#[must_use]
pub fn printed_public_key(key: &CertifiedKey) -> String {
    super::policy::printed_public_key(key).unwrap_or_default()
}

struct ClockTime(Arc<dyn Clock>);

impl fmt::Debug for ClockTime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClockTime")
    }
}

impl TimeProvider for ClockTime {
    fn current_time(&self) -> Option<UnixTime> {
        let now = self.0.now();
        Some(UnixTime::since_unix_epoch(Duration::new(
            now.seconds(),
            now.nanoseconds(),
        )))
    }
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

impl Carrier {
    /// The host end (TLS server) pinned to the runner's public key.
    ///
    /// # Errors
    /// Refuses equal keys or a configuration rustls refuses.
    pub fn host(
        key: Arc<CertifiedKey>,
        runner: Vec<u8>,
        relay_url: &str,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CarrierError> {
        let config = server_config(key, runner, relay_url, Arc::new(ClockTime(clock)))
            .map_err(CarrierError)?;
        let alpn = alpn(relay_url);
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
        clock: Arc<dyn Clock>,
    ) -> Result<Self, CarrierError> {
        let config = client_config(key, host, relay_url, Arc::new(ClockTime(clock)))
            .map_err(CarrierError)?;
        let alpn = alpn(relay_url);
        let name = ServerName::try_from(SERVER_NAME).map_err(|_| CarrierError("server name"))?;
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

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests;
