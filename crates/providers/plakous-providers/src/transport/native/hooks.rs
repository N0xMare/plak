//! Exchange paths other than a client's own connections: a credential
//! gateway relay takes whole exchanges, dials its hop's connections and
//! supplies relayed bodies through these hooks.

use std::future::Future;
use std::pin::Pin;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite};

use http::{HeaderMap, Version};

use super::{BodySource, ConnectionTask, ResponseBody};
use crate::transport::{
    ErrorKind, ExchangeControl, Failure, Headers, Limits, Request, Response, StatusCode,
    WireProtocol,
};

/// A boxed hook future.
pub(in crate::transport) type HookFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Takes a client's whole exchange instead of its own connections.
pub(in crate::transport) trait Relay: Send + Sync {
    /// Performs the exchange under the client's `limits`, applying the
    /// client's gateway-hop `faults` to each relay request it sends.
    fn execute<'a>(
        &'a self,
        limits: &'a Limits,
        request: Request,
        control: ExchangeControl,
        faults: super::test_hop::HopFaults,
    ) -> HookFuture<'a, Result<Response, Failure>>;
}

/// A byte stream a [`Dialer`] opened.
pub(in crate::transport) trait DialedIo:
    AsyncRead + AsyncWrite + Send + Unpin
{
}

impl<T: AsyncRead + AsyncWrite + Send + Unpin> DialedIo for T {}

/// Opens a client's fresh connections instead of resolving its origin; the
/// connection carries plain HTTP/1.1.
pub(in crate::transport) trait Dialer: Send + Sync {
    /// Opens one connection.
    fn dial(&self) -> HookFuture<'static, Result<Box<dyn DialedIo>, Failure>>;
}

/// Supplies a response body's frames.
pub(in crate::transport) trait FrameSource: Send {
    fn requires_end(&self) -> bool;

    fn cancel(&mut self) -> HookFuture<'_, ()>;

    /// The next frame, or `None` after a clean end. Cancel-safe.
    fn frame(&mut self) -> HookFuture<'_, Option<Result<http_body::Frame<Bytes>, ErrorKind>>>;
}

/// A response another exchange path produced (a credential gateway relay):
/// its head, already validated against `limits`, and a body read from
/// `source`.
#[allow(
    dead_code,
    reason = "the credential gateway relay client builds its responses here"
)]
pub(in crate::transport) fn hooked_response(
    status: StatusCode,
    headers: HeaderMap,
    source: Box<dyn FrameSource>,
    control: ExchangeControl,
    limits: &Limits,
) -> Response {
    Response {
        status,
        version: Version::HTTP_11,
        headers: Headers::new(headers),
        connection: None,
        body: ResponseBody::fresh(
            BodySource::Hooked(source),
            ConnectionTask::closed(),
            control,
            WireProtocol::Http1,
            None,
            limits,
        ),
    }
}
