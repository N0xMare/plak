//! Deterministic native allowance I/O at the feature-owned test boundary.

use super::{NativeFuture, NativeProvider, NativeSubscriptions, SubscriptionUsageRead};
use std::sync::Arc;

pub(in crate::subscriptions) type Read =
    dyn Fn(NativeProvider, bool) -> NativeFuture<'static, SubscriptionUsageRead> + Send + Sync;

impl NativeSubscriptions {
    /// Replaces native allowance I/O for deterministic host fixtures. The bool
    /// is true only for the refreshing legacy entry point.
    #[doc(hidden)]
    #[must_use]
    pub fn with_usage_fixture_for_tests(
        mut self,
        fixture: impl Fn(
            NativeProvider,
            bool,
        )
            -> std::pin::Pin<Box<dyn Future<Output = SubscriptionUsageRead> + Send>>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        self.usage_fixture = Some(Arc::new(fixture));
        self
    }
}
