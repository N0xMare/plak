//! The gateway served over its real Unix listener, composed as `plakd
//! gateway serve` composes it, for product unit tests.

use std::path::Path;

use crate::home::paths::PlakPaths;

pub(crate) struct GatewayFixture(plakd_gateway::test_service::GatewayFixture);

impl GatewayFixture {
    pub(crate) fn start(paths: &PlakPaths, state: &Path) -> Self {
        Self(plakd_gateway::test_service::GatewayFixture::start_with(
            &super::account_home(paths),
            state,
            super::composition(paths),
        ))
    }

    #[allow(clippy::unwrap_used, reason = "test fixture")]
    pub(crate) fn custody(&self) -> super::HostCustody {
        super::HostCustody::from_admin(super::AdminLink::local_service(self.address())).unwrap()
    }

    pub(crate) fn address(&self) -> super::GatewayAddress {
        self.0.address()
    }
}
