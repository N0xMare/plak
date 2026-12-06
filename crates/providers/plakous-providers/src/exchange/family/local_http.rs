//! The host-bound direct transport for portable family attempts.

use std::fmt;
use std::sync::Arc;

use crate::transport::{ExchangeControl, Failure, Limits, Request, host_http};
use plakous_model::HttpTransport;

#[cfg(not(all(feature = "gateway-client", feature = "openai")))]
pub use host_http::{Response, ResponseBody};
#[cfg(all(feature = "gateway-client", feature = "openai"))]
pub use relayed::{Response, ResponseBody};

#[cfg(all(feature = "gateway-client", feature = "openai"))]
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
    #[cfg(all(feature = "gateway-client", feature = "openai"))]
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

    pub(super) async fn execute(
        &self,
        request: Request,
        control: ExchangeControl,
    ) -> Result<Response, Failure> {
        match &self.transport {
            Transport::Direct(port) => {
                let response = host_http::execute(port, &self.limits, request, control).await;
                #[cfg(all(feature = "gateway-client", feature = "openai"))]
                let response = response.map(Into::into);
                response
            }
            #[cfg(all(feature = "gateway-client", feature = "openai"))]
            Transport::Relay(gateway) => gateway
                .execute(&self.limits, request, control)
                .await
                .map(Into::into),
        }
    }
}
