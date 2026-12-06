//! Host-bound HTTP and credential relay transport for portable family attempts.

use std::fmt;
use std::sync::Arc;

use crate::transport::{ExchangeControl, Failure, Limits, Request, host_http};
use plakous_model::HttpTransport;

#[cfg(not(feature = "gateway-client"))]
pub use host_http::{Response, ResponseBody};
#[cfg(feature = "gateway-client")]
pub use relayed::{Response, ResponseBody};

#[cfg(feature = "gateway-client")]
mod relayed;

/// A construction-bound HTTP port for a local host.
#[derive(Clone)]
pub struct Client {
    transport: Transport,
    limits: Limits,
    identity: BehaviorIdentity,
}

#[derive(Clone)]
enum Transport {
    Direct(Arc<dyn HttpTransport + Send + Sync>),
    #[cfg(feature = "gateway-client")]
    Relay(Arc<crate::transport::relay::RelayClient>),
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
            transport: Transport::Direct(port),
            limits: Limits::for_streaming_inference(),
            identity: BehaviorIdentity(identity),
        }
    }

    #[cfg(all(feature = "gateway-client", feature = "openai"))]
    pub(crate) fn relayed(
        gateway: Arc<crate::transport::relay::RelayClient>,
        identity: [u8; 32],
    ) -> Self {
        Self {
            transport: Transport::Relay(gateway),
            limits: Limits::for_streaming_inference(),
            identity: BehaviorIdentity(identity),
        }
    }

    /// Binds a route's credential gateway without permitting upstream host Fetch.
    #[cfg(feature = "gateway-client")]
    pub(crate) fn relayed_route(
        transport: &crate::transport::RouteTransport,
        limits: Limits,
    ) -> Option<Self> {
        Some(Self {
            transport: Transport::Relay(transport.gateway()?.clone()),
            limits,
            identity: BehaviorIdentity(*b"plakous-wasm-gateway-v3-relay-v1"),
        })
    }

    #[cfg(all(feature = "gateway-client", feature = "openai"))]
    pub(crate) fn journals_relay(&self) -> bool {
        match &self.transport {
            Transport::Direct(_) => false,
            Transport::Relay(gateway) => gateway.journal_protocol(),
        }
    }

    #[cfg(all(feature = "gateway-client", feature = "openai"))]
    pub(crate) async fn recover_relay(
        &self,
        locator: &plakous_model::ModelJournalLocator,
    ) -> Result<crate::transport::relay::RelayResponse, plakous_model::ModelJournalRecovery> {
        match &self.transport {
            Transport::Direct(_) => Err(plakous_model::ModelJournalRecovery::Unknown),
            Transport::Relay(gateway) => gateway.recover_transmission(locator, &self.limits).await,
        }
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
        match &self.transport {
            Transport::Direct(port) => {
                let response = host_http::execute(port, &self.limits, request, control).await;
                #[cfg(feature = "gateway-client")]
                let response = response.map(Into::into);
                response
            }
            #[cfg(feature = "gateway-client")]
            Transport::Relay(gateway) => gateway
                .execute(&self.limits, request, control.with_exact_fence())
                .await
                .map(Into::into),
        }
    }
}
