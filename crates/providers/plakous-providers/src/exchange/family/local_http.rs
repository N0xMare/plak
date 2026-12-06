//! Host-bound HTTP and credential relay transport for portable family attempts.

use std::fmt;
use std::sync::Arc;

#[cfg(feature = "gateway-client")]
use crate::transport::relay::{RelayBodyFrame, RelayClient, RelayResponse};
use crate::transport::{
    Bytes, ExchangeControl, Failure, Headers, Limits, Request, StatusCode, host_http,
};
use plakous_model::HttpTransport;

/// A validated HTTP head and its owned body.
pub struct Response {
    status: StatusCode,
    headers: Headers,
    body: ResponseBody,
}

impl Response {
    /// Returns the upstream response status.
    pub const fn status(&self) -> StatusCode {
        self.status
    }
    /// Returns the redacted upstream headers.
    pub const fn headers(&self) -> &Headers {
        &self.headers
    }
    /// Consumes the head and returns the pull-driven body.
    pub fn into_body(self) -> ResponseBody {
        self.body
    }
}

/// A bounded body from the host HTTP port or the credential relay.
pub struct ResponseBody(Body);

enum Body {
    Host(host_http::ResponseBody),
    #[cfg(feature = "gateway-client")]
    Relay(Box<RelayResponse>),
}

impl ResponseBody {
    /// Pulls one upstream body chunk, excluding relay framing and trailers.
    pub async fn next_chunk(&mut self) -> Option<Result<Bytes, Failure>> {
        match &mut self.0 {
            Body::Host(body) => body.next_chunk().await,
            #[cfg(feature = "gateway-client")]
            Body::Relay(body) => loop {
                match body.next_frame().await? {
                    Ok(RelayBodyFrame::Data(bytes)) => break Some(Ok(bytes)),
                    Ok(RelayBodyFrame::Trailers(_)) => {}
                    Err(error) => break Some(Err(error)),
                }
            },
        }
    }

    /// Abandons the stream and joins transport cleanup.
    pub async fn close(self) -> Result<(), Failure> {
        match self.0 {
            Body::Host(body) => body.close().await,
            #[cfg(feature = "gateway-client")]
            Body::Relay(body) => {
                body.close().await;
                Ok(())
            }
        }
    }

    /// Stops after the family accepted a terminal event.
    pub async fn close_after_protocol_terminal(self) -> Result<(), Failure> {
        self.close().await
    }
}

#[derive(Clone)]
enum Carrier {
    Host(Arc<dyn HttpTransport + Send + Sync>),
    #[cfg(feature = "gateway-client")]
    Relay(Arc<RelayClient>),
}

/// A construction-bound HTTP client for the portable family host.
#[derive(Clone)]
pub struct Client {
    carrier: Carrier,
    limits: Limits,
    identity: BehaviorIdentity,
}

/// Stable identity of the host adapter's transport behavior.
#[derive(Clone, Copy)]
pub struct BehaviorIdentity([u8; 32]);

impl BehaviorIdentity {
    /// Returns identity bytes for the family execution binding.
    pub const fn as_bytes(self) -> [u8; 32] {
        self.0
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostHttpClient").finish_non_exhaustive()
    }
}

impl Client {
    /// Binds a host port and a versioned, non-secret identity of its policy.
    pub fn new(port: Arc<dyn HttpTransport + Send + Sync>, identity: [u8; 32]) -> Self {
        Self {
            carrier: Carrier::Host(port),
            limits: Limits::for_streaming_inference(),
            identity: BehaviorIdentity(identity),
        }
    }

    /// Binds a credential gateway without permitting upstream host Fetch.
    #[cfg(feature = "gateway-client")]
    pub(crate) fn relayed(
        transport: &crate::transport::RouteTransport,
        limits: Limits,
    ) -> Option<Self> {
        Some(Self {
            carrier: Carrier::Relay(transport.gateway()?.clone()),
            limits,
            identity: BehaviorIdentity(*b"plakous-wasm-gateway-v3-relay-v1"),
        })
    }

    /// The limits used to build route-bound requests.
    pub const fn limits(&self) -> &Limits {
        &self.limits
    }

    /// Behavior bound by the family to prepared operations.
    pub const fn behavior_identity(&self) -> Option<BehaviorIdentity> {
        Some(self.identity)
    }

    pub(crate) async fn execute(
        &self,
        request: Request,
        control: ExchangeControl,
    ) -> Result<Response, Failure> {
        match &self.carrier {
            Carrier::Host(port) => {
                let response = host_http::execute(port, &self.limits, request, control).await?;
                Ok(Response {
                    status: response.status(),
                    headers: response.headers().clone(),
                    body: ResponseBody(Body::Host(response.into_body())),
                })
            }
            #[cfg(feature = "gateway-client")]
            Carrier::Relay(relay) => {
                let response = relay
                    .execute(&self.limits, request, control.with_exact_fence())
                    .await?;
                Ok(Response {
                    status: response.status(),
                    headers: response.redacted_headers(),
                    body: ResponseBody(Body::Relay(Box::new(response))),
                })
            }
        }
    }
}
