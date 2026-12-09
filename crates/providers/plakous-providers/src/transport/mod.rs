//! Provider-blind, bounded HTTP transport and SSE framing.
//!
#![cfg_attr(
    not(target_arch = "wasm32"),
    doc = "Each [`Client::execute`] call submits exactly one HTTP request to an HTTPS
origin or a plain-HTTP loopback origin ([`Origin::loopback_http`]), on a fresh
DNS/TCP/TLS connection or, for a [`Client::pooled`] client, on an idle one
a clean earlier exchange left. The crate deliberately has no redirect,
proxy, decompression, retry, authentication, provider, model, or JSON
semantics; the one exception is that a reused connection that fails before
accepting any request byte is replaced once by a fresh one. An optional
[`AddressPolicy`] limits which resolved addresses a client connects to."
)]
//!
//! [`sse`] provides HTML5 Server-Sent Events **framing** only
//! (byte stream → complete messages); it does not interpret provider event
//! types, sequences, or `[DONE]` markers.

#[cfg(not(target_arch = "wasm32"))]
mod address;
mod control;
#[cfg(any(
    not(target_arch = "wasm32"),
    feature = "gateway-client",
    feature = "exchange"
))]
mod custodied;
mod error;
#[cfg(any(
    feature = "gateway-client",
    all(feature = "gateway-server", not(target_arch = "wasm32"))
))]
mod gateway_wire;
#[cfg(any(
    feature = "gateway-client",
    all(feature = "exchange", target_arch = "wasm32")
))]
pub(crate) mod host_http;
pub mod identity;
mod limits;
#[cfg(not(target_arch = "wasm32"))]
mod native;
mod observation;
#[cfg(feature = "gateway-client")]
pub mod relay;
#[cfg(feature = "gateway-server")]
#[cfg(not(target_arch = "wasm32"))]
pub mod relay_server;
mod request;
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
mod response_fields;
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
mod route_transport;
mod sensitive;
pub mod sse;

/// Whether provider advice forbids replay; `true` never grants permission.
#[must_use]
pub fn retry_disabled(headers: &Headers) -> bool {
    headers.iter().any(|(name, value)| {
        name.as_str() == "x-should-retry"
            && value
                .to_str()
                .is_ok_and(|value| value.trim().eq_ignore_ascii_case("false"))
    })
}

#[cfg(not(target_arch = "wasm32"))]
pub use address::AddressPolicy;
pub use bytes::Bytes;
pub use control::{CancellationToken, ExchangeControl};
pub use error::{
    ConfigError, ConnectAttempts, ConnectionUse, ErrorKind, Failure, LimitKind, Phase,
    RequestError, TlsCause, TransmissionFact, WireProtocol,
};
pub use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Version};
pub use limits::{Limits, STREAMING_IDLE_TIMEOUT};
#[cfg(feature = "fault-injection")]
#[cfg(not(target_arch = "wasm32"))]
pub use native::fault::{
    FAULTS_ENV, FaultHop, FaultPlacement, FaultPlan, FaultSpecError, PLAK_TEST_GATEWAY,
};
#[cfg(not(target_arch = "wasm32"))]
pub use native::{
    Client, Response, ResponseBody, TlsConfigIdentity, TransportBehaviorIdentity, TransportPolicy,
};
pub use observation::{ExchangeObservation, ExchangeObserver, ExchangeTerminal};
pub use request::{Headers, Origin, Request};
#[cfg(any(not(target_arch = "wasm32"), feature = "gateway-client"))]
pub use route_transport::RouteTransport;
pub use sensitive::{SensitiveBytes, sensitive_header_value};
pub use sse::{SseDecoder, SseError, SseLimits, SseMessage};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_retry_advice_only_tightens() -> Result<(), http::header::InvalidHeaderValue> {
        for (value, disabled) in [
            ("false", true),
            (" FALSE ", true),
            ("true", false),
            ("unknown", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(
                HeaderName::from_static("x-should-retry"),
                HeaderValue::from_str(value)?,
            );
            assert_eq!(retry_disabled(&Headers::new(headers)), disabled);
        }
        Ok(())
    }
}
