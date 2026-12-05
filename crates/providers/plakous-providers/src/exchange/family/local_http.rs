//! The host-bound direct transport for portable family attempts.

use std::fmt;
use std::sync::Arc;

use crate::transport::{ExchangeControl, Failure, Limits, Request, host_http};
use plakous_model::HttpTransport;

pub use host_http::{Response, ResponseBody};

/// A construction-bound HTTP port for a local host.
#[derive(Clone)]
pub struct Client {
    port: Arc<dyn HttpTransport + Send + Sync>,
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
            port,
            limits: Limits::for_streaming_inference(),
            identity: BehaviorIdentity(identity),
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
        host_http::execute(&self.port, &self.limits, request, control).await
    }
}
