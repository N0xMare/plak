//! Where a route's exchanges go: directly upstream, or through a credential
//! gateway's relay (spec 01 §7.1).

use std::sync::Arc;

#[cfg(not(target_arch = "wasm32"))]
use crate::transport::Client;
#[cfg(not(target_arch = "wasm32"))]
use crate::transport::native::hooks::Relay;
#[cfg(target_arch = "wasm32")]
use crate::transport::relay::RelayClient;

/// How a route's client reaches upstream. The route still builds its own
/// client with its own limits, policy and identity; the transport decides
/// only whether its exchanges go directly upstream or through a credential
/// gateway, which then fills the custodied credential fields.
#[derive(Clone, Default)]
pub struct RouteTransport {
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) relay: Option<Arc<dyn Relay>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(in crate::transport) custom_client: Option<Client>,
    #[cfg(target_arch = "wasm32")]
    pub(in crate::transport) relay: Option<Arc<RelayClient>>,
}

impl RouteTransport {
    /// Directly upstream: the route's client unchanged.
    #[must_use]
    pub const fn direct() -> Self {
        Self {
            relay: None,
            #[cfg(not(target_arch = "wasm32"))]
            custom_client: None,
        }
    }

    /// Directly through a caller-supplied native client (loopback and parity tests).
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    #[must_use]
    pub fn with_client(client: Client) -> Self {
        Self {
            relay: None,
            custom_client: Some(client),
        }
    }

    /// Whether exchanges go directly upstream.
    #[must_use]
    pub const fn is_direct(&self) -> bool {
        self.relay.is_none()
    }

    /// Caller-supplied native client, if configured.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    #[must_use]
    pub const fn custom_client(&self) -> Option<&Client> {
        self.custom_client.as_ref()
    }

    /// `client` taking this transport.
    #[cfg(not(target_arch = "wasm32"))]
    #[doc(hidden)]
    #[must_use]
    pub fn client(&self, client: Client) -> Client {
        let base = self.custom_client.clone().unwrap_or(client);
        match &self.relay {
            None => base,
            Some(relay) => base.with_relay_hook(Arc::clone(relay)),
        }
    }

    /// Through the bound HTTP gateway.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub fn relayed(relay: Arc<RelayClient>) -> Self {
        Self { relay: Some(relay) }
    }

    /// Gateway used by the portable route, if any.
    #[cfg(target_arch = "wasm32")]
    #[must_use]
    pub const fn gateway(&self) -> Option<&Arc<RelayClient>> {
        self.relay.as_ref()
    }
}

impl std::fmt::Debug for RouteTransport {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.relay.is_none() {
            "RouteTransport::Direct"
        } else {
            "RouteTransport::Relayed"
        })
    }
}
