use std::fmt;

use thiserror::Error;

/// The transport phase in which an exchange failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Phase {
    /// Hostname resolution.
    Resolution,
    /// TCP connection establishment.
    Connect,
    /// TLS or negotiated HTTP connection establishment.
    Tls,
    /// Request head or body transmission.
    RequestWrite,
    /// Request transmission or response-head wait when the exact boundary is
    /// not observable.
    RequestWriteOrResponseHead,
    /// Waiting for or parsing the response head.
    ResponseHead,
    /// Pulling or validating response body bytes.
    ResponseBody,
    /// Stopping and joining connection work.
    Cleanup,
}

/// Whether request bytes could have reached the peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransmissionFact {
    /// No HTTP request bytes were submitted to the connection.
    NotStarted,
    /// Request bytes may have reached the peer, but the peer cannot hold the
    /// complete request: bytes remained local, or an HTTP/1.1 peer rejected a
    /// TLS record with `bad_record_mac` before any response byte. This is as replay-safe as
    /// [`TransmissionFact::NotStarted`].
    RequestIncomplete,
    /// The whole request may have reached the peer.
    MayHaveTransmitted,
}

impl TransmissionFact {
    /// Whether the peer cannot have received a complete request, so a replay
    /// cannot duplicate any effect or charge.
    #[must_use]
    pub const fn peer_cannot_have_acted(self) -> bool {
        matches!(self, Self::NotStarted | Self::RequestIncomplete)
    }
}

/// The configured bound that was exceeded.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum LimitKind {
    /// Number of request headers.
    RequestHeaderCount,
    /// Encoded request header bytes.
    RequestHeaderBytes,
    /// Request body bytes.
    RequestBodyBytes,
    /// Number of response headers or trailers.
    ResponseHeaderCount,
    /// Encoded response header or trailer bytes.
    ResponseHeaderBytes,
    /// One response data frame.
    ResponseChunkBytes,
    /// Total response body bytes.
    ResponseBodyBytes,
}

/// A stable, non-sensitive classification of a transport failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Caller cancellation was observed.
    Cancelled,
    /// An absolute or phase deadline elapsed.
    DeadlineExceeded,
    /// A configured resource limit was exceeded.
    LimitExceeded(LimitKind),
    /// DNS resolution failed or returned no address.
    Resolution,
    #[cfg_attr(
        not(target_arch = "wasm32"),
        doc = "The client's [`AddressPolicy`](crate::transport::AddressPolicy) refused the origin host name or resolved addresses."
    )]
    /// Nothing was connected.
    AddressRefused,
    /// TCP I/O failed.
    Io,
    /// TLS negotiation or peer verification failed.
    Tls,
    /// HTTP framing or protocol processing failed.
    Protocol,
    /// A peer response was structurally unsupported.
    InvalidResponse,
    /// An owned transport task failed unexpectedly.
    Internal,
}

/// The TLS-layer error behind an I/O failure, when Rustls reported one.
///
/// A closed, non-secret category: never key material, certificate bytes,
/// peer text or the library's message.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum TlsCause {
    /// The peer sent a fatal alert; the numeric TLS alert description.
    AlertReceived(u8),
    /// A record failed to decrypt or authenticate.
    DecryptError,
    /// A record or handshake message could not be parsed.
    InvalidMessage,
    /// A message arrived that the protocol state did not permit.
    InappropriateMessage,
    /// The peer violated the protocol in a way Rustls names.
    PeerMisbehaved,
    /// The peer lacks a capability this client requires.
    PeerIncompatible,
    /// The peer certificate was rejected.
    InvalidCertificate,
    /// The peer sent a record larger than TLS permits.
    PeerSentOversizedRecord,
    /// Any other Rustls error.
    Other,
}

impl TlsCause {
    #[cfg(not(target_arch = "wasm32"))]
    fn from_rustls(error: &rustls::Error) -> Self {
        match error {
            rustls::Error::AlertReceived(alert) => Self::AlertReceived(u8::from(*alert)),
            rustls::Error::DecryptError => Self::DecryptError,
            rustls::Error::InvalidMessage(_) => Self::InvalidMessage,
            rustls::Error::InappropriateMessage { .. }
            | rustls::Error::InappropriateHandshakeMessage { .. } => Self::InappropriateMessage,
            rustls::Error::PeerMisbehaved(_) => Self::PeerMisbehaved,
            rustls::Error::PeerIncompatible(_) => Self::PeerIncompatible,
            rustls::Error::InvalidCertificate(_) => Self::InvalidCertificate,
            rustls::Error::PeerSentOversizedRecord => Self::PeerSentOversizedRecord,
            _ => Self::Other,
        }
    }

    /// A stable label for logs.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::AlertReceived(_) => "tls_alert_received",
            Self::DecryptError => "tls_decrypt_error",
            Self::InvalidMessage => "tls_invalid_message",
            Self::InappropriateMessage => "tls_inappropriate_message",
            Self::PeerMisbehaved => "tls_peer_misbehaved",
            Self::PeerIncompatible => "tls_peer_incompatible",
            Self::InvalidCertificate => "tls_invalid_certificate",
            Self::PeerSentOversizedRecord => "tls_peer_oversized_record",
            Self::Other => "tls_other",
        }
    }

    /// The received alert description code, for [`Self::AlertReceived`].
    #[must_use]
    pub const fn alert(self) -> Option<u8> {
        match self {
            Self::AlertReceived(code) => Some(code),
            _ => None,
        }
    }
}

/// The application protocol ALPN selected for a failed exchange's connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireProtocol {
    /// HTTP/1.1, negotiated or the default without ALPN.
    Http1,
    /// HTTP/2.
    Http2,
}

impl WireProtocol {
    /// The HTTP version of the connection.
    #[must_use]
    pub const fn http_version(self) -> &'static str {
        match self {
            Self::Http1 => "http/1.1",
            Self::Http2 => "http/2",
        }
    }

    /// The ALPN protocol id.
    #[must_use]
    pub const fn alpn(self) -> &'static str {
        match self {
            Self::Http1 => "http/1.1",
            Self::Http2 => "h2",
        }
    }
}

/// Whether an exchange ran on a connection opened for it or on one a pooled
/// client kept from an earlier exchange.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ConnectionUse {
    /// A connection opened for this exchange.
    Fresh,
    /// An idle connection kept from an earlier, cleanly finished exchange.
    Reused,
    /// A connection opened for this exchange after a reused one failed
    /// with its TLS stream having accepted no byte of the request, so the
    /// peer can hold at most an incomplete prefix of it.
    ReplacedStale,
}

impl ConnectionUse {
    /// A closed label for diagnostics.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fresh => "fresh",
            Self::Reused => "reused",
            Self::ReplacedStale => "replaced_stale",
        }
    }
}

/// A redacted physical-exchange failure.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Failure {
    phase: Phase,
    transmission: TransmissionFact,
    kind: ErrorKind,
    cause: Option<&'static str>,
    http2_reason: Option<u32>,
    os_error: Option<i32>,
    tls: Option<TlsCause>,
    protocol: Option<WireProtocol>,
    http2_io: bool,
    connection: Option<ConnectionUse>,
    idle_age: Option<std::time::Duration>,
    connect_attempts: Option<ConnectAttempts>,
    request_body_bytes_written: Option<u64>,
    gateway_unreachable: bool,
}

/// Only the closed facts read from an I/O error, not the error itself.
#[cfg(not(target_arch = "wasm32"))]
pub(in crate::transport) struct IoDetail {
    cause: &'static str,
    os_error: Option<i32>,
    tls: Option<TlsCause>,
}

#[cfg(not(target_arch = "wasm32"))]
impl IoDetail {
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn from_error(io: &std::io::Error) -> Self {
        Self {
            cause: io_cause(io.kind()),
            os_error: io.raw_os_error(),
            tls: io
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<rustls::Error>())
                .map(TlsCause::from_rustls),
        }
    }

    pub(in crate::transport) const EOF: Self = Self {
        cause: "eof",
        os_error: None,
        tls: None,
    };
}

/// Content-free accounting of all TCP addresses attempted before failure.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ConnectAttempts {
    /// IPv4 addresses attempted.
    pub ipv4: u32,
    /// IPv6 addresses attempted.
    pub ipv6: u32,
}

impl ConnectAttempts {
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn record(&mut self, address: std::net::SocketAddr) {
        if address.is_ipv4() {
            self.ipv4 = self.ipv4.saturating_add(1);
        } else {
            self.ipv6 = self.ipv6.saturating_add(1);
        }
    }
}

impl Failure {
    /// Constructs a failure from closed, redaction-safe host transport facts.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub const fn from_host(phase: Phase, transmission: TransmissionFact, kind: ErrorKind) -> Self {
        Self::new(phase, transmission, kind)
    }

    pub(in crate::transport) const fn new(
        phase: Phase,
        transmission: TransmissionFact,
        kind: ErrorKind,
    ) -> Self {
        Self {
            phase,
            transmission,
            kind,
            cause: None,
            http2_reason: None,
            os_error: None,
            tls: None,
            protocol: None,
            http2_io: false,
            connection: None,
            idle_age: None,
            connect_attempts: None,
            request_body_bytes_written: None,
            gateway_unreachable: false,
        }
    }

    /// Names a closed cause category the transport itself decided.
    #[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
    pub(in crate::transport) const fn with_cause(mut self, cause: &'static str) -> Self {
        self.cause = Some(cause);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) const fn with_connect_attempts(
        mut self,
        attempts: ConnectAttempts,
    ) -> Self {
        self.connect_attempts = Some(attempts);
        self
    }

    /// Address-family counts when every TCP connection attempt failed.
    /// Addresses themselves are not retained in this redacted failure.
    #[must_use]
    pub const fn connect_attempts(self) -> Option<ConnectAttempts> {
        self.connect_attempts
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn with_protocol_cause(mut self, error: &hyper::Error) -> Self {
        use std::error::Error as _;
        let mut source = error.source();
        while let Some(value) = source {
            if let Some(io) = value.downcast_ref::<std::io::Error>() {
                return self.with_io_cause(io);
            }
            if let Some(h2) = value.downcast_ref::<h2::Error>() {
                if let Some(io) = h2.get_io() {
                    self.http2_io = true;
                    return self.with_io_cause(io);
                }
                self.cause = Some(match (h2.is_remote(), h2.is_reset(), h2.is_go_away()) {
                    (true, true, _) => "http2_remote_reset",
                    (true, _, true) => "http2_remote_goaway",
                    (false, true, _) => "http2_local_reset",
                    (false, _, true) => "http2_local_goaway",
                    _ => "http2_protocol",
                });
                self.http2_reason = h2.reason().map(u32::from);
                return self;
            }
            source = value.source();
        }
        self.cause = Some(hyper_cause(error));
        self
    }

    /// Records the I/O kind, OS error number and any Rustls error behind `io`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn with_io_cause(self, io: &std::io::Error) -> Self {
        self.with_io_cause_and_dial_proof(io, false)
    }

    /// Records diagnostics and separately carries the gateway dial's proof
    /// of unavailability before send, if the dial established it.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn with_io_cause_and_dial_proof(
        mut self,
        io: &std::io::Error,
        gateway_unreachable: bool,
    ) -> Self {
        self.gateway_unreachable = gateway_unreachable;
        self.with_io_detail(&IoDetail::from_error(io))
    }

    /// The credential gateway's listener refused the dial or was absent,
    /// before any request bytes could be written. Not derived from diagnostics.
    #[must_use]
    pub const fn gateway_unreachable_before_send(self) -> bool {
        self.gateway_unreachable
            && matches!(self.phase, Phase::Connect)
            && matches!(self.transmission, TransmissionFact::NotStarted)
    }

    #[cfg(not(target_arch = "wasm32"))]
    const fn with_io_detail(mut self, io: &IoDetail) -> Self {
        self.cause = Some(io.cause);
        self.os_error = io.os_error;
        self.tls = io.tls;
        self
    }

    /// Hyper can report only that its response channel closed. Preserve the
    /// stream's own observation in that case, without replacing a specific
    /// HTTP/2 reason, parse error, or the TLS record-rejection proof.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn with_io_fallback(self, observed: Option<&IoDetail>) -> Self {
        if self.kind == ErrorKind::Protocol
            && matches!(
                self.cause,
                Some(
                    "incomplete_message" | "channel_closed" | "request_canceled" | "http_protocol"
                )
            )
            && let Some(io) = observed
        {
            return self.with_io_detail(io);
        }
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) const fn with_peer_rejected_record(mut self) -> Self {
        self.transmission = TransmissionFact::RequestIncomplete;
        self.cause = Some("peer_rejected_record");
        self.tls = Some(TlsCause::AlertReceived(20));
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) const fn with_wire_protocol(mut self, protocol: WireProtocol) -> Self {
        self.protocol = Some(protocol);
        self
    }

    /// Names the connection the failure happened on; `None` leaves it unset.
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) fn with_connection_use(
        mut self,
        connection: impl Into<Option<ConnectionUse>>,
    ) -> Self {
        if let Some(connection) = connection.into() {
            self.connection = Some(connection);
        }
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) const fn with_idle_age(
        mut self,
        age: Option<std::time::Duration>,
    ) -> Self {
        self.idle_age = age;
        self
    }

    /// Age of the pooled connection at checkout, including a stale replacement.
    #[must_use]
    pub const fn idle_age(self) -> Option<std::time::Duration> {
        self.idle_age
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) const fn with_request_body_bytes_written(
        mut self,
        bytes: Option<u64>,
    ) -> Self {
        self.request_body_bytes_written = bytes;
        self
    }

    /// HTTP/1.1 request body bytes confirmed accepted by the transport, not
    /// including the head. This does not measure bytes received by the peer.
    /// Reports zero when the request did not start. Otherwise `None` means
    /// there was no measurement (including on HTTP/2).
    #[must_use]
    pub const fn request_body_bytes_written(self) -> Option<u64> {
        match (self.request_body_bytes_written, self.transmission) {
            (None, TransmissionFact::NotStarted) => Some(0),
            (written, _) => written,
        }
    }

    /// Closed diagnostic class, preferring a TLS cause to its I/O wrapper.
    #[must_use]
    pub fn transport_error_class(self) -> &'static str {
        if self.kind == ErrorKind::DeadlineExceeded
            || matches!(self.cause, Some("io_timeout" | "library_timeout"))
        {
            return "timeout";
        }
        if let Some(tls) = self.tls {
            return tls.label();
        }
        match self.cause {
            Some("unexpected_eof" | "incomplete_message") => "eof",
            Some(cause) => cause,
            None => match self.kind {
                ErrorKind::Cancelled => "cancelled",
                ErrorKind::DeadlineExceeded => "timeout",
                ErrorKind::LimitExceeded(_) => "limit_exceeded",
                ErrorKind::Resolution => "resolution",
                ErrorKind::AddressRefused => "address_refused",
                ErrorKind::Io => "io",
                ErrorKind::Tls => "tls",
                ErrorKind::Protocol => "protocol",
                ErrorKind::InvalidResponse => "invalid_response",
                ErrorKind::Internal => "internal",
            },
        }
    }

    /// A closed, non-sensitive transport-library cause category, when known.
    /// This never includes peer text, headers, paths, or the raw source error.
    #[must_use]
    pub const fn cause(self) -> Option<&'static str> {
        self.cause
    }

    /// The operating system's error number behind an I/O cause, when there was
    /// one. A number only; never the platform's message text.
    #[must_use]
    pub const fn os_error(self) -> Option<i32> {
        self.os_error
    }

    /// Numeric HTTP/2 reason, when the library retained one; never GOAWAY debug data.
    #[must_use]
    pub const fn http2_reason(self) -> Option<u32> {
        self.http2_reason
    }

    /// The Rustls error behind an I/O cause, when TLS reported one.
    #[must_use]
    pub const fn tls_cause(self) -> Option<TlsCause> {
        self.tls
    }

    /// The protocol ALPN selected for the failed exchange's connection, when
    /// the failure came after negotiation.
    #[must_use]
    pub const fn wire_protocol(self) -> Option<WireProtocol> {
        self.protocol
    }

    /// Whether the I/O cause was reached through the HTTP/2 connection's own
    /// I/O error rather than a stream or frame error.
    #[must_use]
    pub const fn via_http2_io(self) -> bool {
        self.http2_io
    }

    /// Whether the failed exchange ran on a fresh, reused or stale-replaced
    /// connection, when the failure came after a connection was chosen.
    #[must_use]
    pub const fn connection_use(self) -> Option<ConnectionUse> {
        self.connection
    }

    /// Returns the phase in which the failure occurred.
    #[must_use]
    pub const fn phase(self) -> Phase {
        self.phase
    }

    /// Returns the conservative transmission fact.
    #[must_use]
    pub const fn transmission(self) -> TransmissionFact {
        self.transmission
    }

    /// Returns the stable failure classification.
    #[must_use]
    pub const fn kind(self) -> ErrorKind {
        self.kind
    }

    /// One failure with exactly these facts, for classifier tests.
    ///
    /// A provider adapter decides what a transport failure means, and that
    /// decision is worth a test of its own. Producing a real one needs a peer
    /// that misbehaves in a specific way, which is a physical fixture per case;
    /// this lets a classifier be asked the question directly. It builds no
    /// exchange and reads nothing, so it cannot stand in for a physical test of
    /// the transport itself.
    #[doc(hidden)]
    #[must_use]
    pub const fn for_classifier_test(
        phase: Phase,
        transmission: TransmissionFact,
        kind: ErrorKind,
    ) -> Self {
        Self::new(phase, transmission, kind)
    }
}

#[allow(
    clippy::missing_fields_in_debug,
    reason = "gateway-local write accounting must not change the capture log format"
)]
impl fmt::Debug for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Failure")
            .field("phase", &self.phase)
            .field("transmission", &self.transmission)
            .field("kind", &self.kind)
            .field("cause", &self.cause)
            .field("http2_reason", &self.http2_reason)
            .field("os_error", &self.os_error)
            .field("tls", &self.tls.map(TlsCause::label))
            .field("tls_alert", &self.tls.and_then(TlsCause::alert))
            .field("alpn", &self.protocol.map(WireProtocol::alpn))
            .field("http2_io", &self.http2_io)
            .field("connection", &self.connection)
            .field("idle_age", &self.idle_age)
            .field("connect_attempts", &self.connect_attempts)
            .finish()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "HTTP transport failed in {:?} ({:?}, {:?})",
            self.phase, self.transmission, self.kind
        )?;
        if let Some(age) = self.idle_age {
            write!(formatter, " [idle at checkout: {} ms]", age.as_millis())?;
        }
        if let Some(attempts) = self.connect_attempts {
            write!(
                formatter,
                " [connect attempts: IPv4={}, IPv6={}]",
                attempts.ipv4, attempts.ipv6
            )?;
        }
        Ok(())
    }
}

impl std::error::Error for Failure {}

#[cfg(not(target_arch = "wasm32"))]
fn hyper_cause(error: &hyper::Error) -> &'static str {
    if error.is_parse() {
        "http_parse"
    } else if error.is_incomplete_message() {
        "incomplete_message"
    } else if error.is_closed() {
        "channel_closed"
    } else if error.is_canceled() {
        "request_canceled"
    } else if error.is_timeout() {
        "library_timeout"
    } else if error.is_user() {
        "local_body_or_service"
    } else {
        "http_protocol"
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn io_cause(kind: std::io::ErrorKind) -> &'static str {
    match kind {
        std::io::ErrorKind::ConnectionRefused => "connection_refused",
        std::io::ErrorKind::NotFound => "not_found",
        std::io::ErrorKind::ConnectionReset => "connection_reset",
        std::io::ErrorKind::ConnectionAborted => "connection_aborted",
        std::io::ErrorKind::BrokenPipe => "broken_pipe",
        std::io::ErrorKind::UnexpectedEof => "unexpected_eof",
        std::io::ErrorKind::TimedOut => "io_timeout",
        std::io::ErrorKind::NotConnected => "not_connected",
        // rustls reports TLS alerts and record errors this way.
        std::io::ErrorKind::InvalidData => "invalid_data",
        _ => "io_other",
    }
}

#[cfg(test)]
mod tests;

/// Invalid strict transport configuration.
#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum ConfigError {
    /// A count or duration limit that must be nonzero was zero.
    #[error("transport count and duration limits must be nonzero")]
    ZeroLimit,
    /// The HTTP/1 response buffer is below Hyper's safe parser minimum.
    #[error("max_response_header_bytes must be at least 8192")]
    ResponseHeaderBufferTooSmall,
    /// A limit cannot be represented by the HTTP/2 implementation.
    #[error("transport limit exceeds the HTTP/2 representable range")]
    Http2LimitTooLarge,
    /// A caller-supplied TLS behavior identity omitted its semantic revision.
    #[error("caller TLS behavior identity must use a nonzero revision")]
    UnversionedTlsIdentity,
    /// A credential gateway caller key is not a header value.
    #[error("credential gateway caller key is not a header value")]
    InvalidCallerKey,
}

/// An invalid immutable request.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
#[non_exhaustive]
pub enum RequestError {
    /// The origin is not an absolute HTTPS origin without user information,
    /// path, query, or fragment, nor a loopback HTTP origin.
    #[error("origin must be an absolute HTTPS origin or a loopback HTTP origin")]
    InvalidOrigin,
    /// The request target is not a non-network origin-form path and query.
    #[error("request target must be an origin-form path and optional query")]
    InvalidPathAndQuery,
    /// CONNECT is intentionally unsupported because it changes routing semantics.
    #[error("CONNECT requests are not supported")]
    ConnectMethod,
    /// A routing, framing, proxy, or hop-by-hop header was supplied.
    #[error("request header is controlled by the transport: {0}")]
    ControlledHeader(http::HeaderName),
    /// The immutable request exceeds a configured bound.
    #[error("request exceeds configured {0:?} limit")]
    LimitExceeded(LimitKind),
}
