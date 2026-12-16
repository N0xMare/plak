//! Amp through a credential gateway: the token stays at the gateway, which
//! fills `authorization` only on the pinned Threads API requests
//! ([`super::pins::AMP_UPSTREAM_PINS`]). Nothing here holds or sees it.

use std::sync::Arc;

use super::ExternalAgentError;
use super::amp::{AMP_DEFAULT_ORIGIN, AmpEndpoint, AmpExternalAgent, MAX_RESPONSE_BYTES};
use crate::gateway::{GatewayCustody, GatewayHttpTransport};

/// The transport [`AmpExternalAgent::through_gateway`] relays over: the
/// gateway's `amp` account, to `https://ampcode.com` only.
pub type AmpGatewayTransport = GatewayHttpTransport;

impl AmpExternalAgent {
    /// Amp at `https://ampcode.com` with the token the gateway behind
    /// `custody` holds for its `amp` account. Construction sends nothing;
    /// each call reads the account's facts first, so a gateway without a
    /// ready token answers that call alone.
    ///
    /// # Errors
    /// [`ExternalAgentError::InvalidRequest`] when the relay client cannot be
    /// configured.
    pub fn through_gateway(custody: &GatewayCustody) -> Result<Self, ExternalAgentError> {
        let transport = GatewayHttpTransport::new(
            custody,
            "amp",
            AMP_DEFAULT_ORIGIN,
            2 * 1024 * 1024,
            MAX_RESPONSE_BYTES,
        )
        .map_err(|error| ExternalAgentError::InvalidRequest(error.to_string()))?;
        Ok(Self::with_transport_credential(
            Arc::new(transport),
            AmpEndpoint::default(),
        ))
    }
}
