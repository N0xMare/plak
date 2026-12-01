//! Subscription logins held by a configured gateway.

use crate::hosted::agent::ProductStateRoots;
use plakous::gateway::GatewayCustody;
use plakous::subscriptions::NativeSubscriptions;

/// `subscriptions` with `gateway` holding their logins.
pub(crate) fn subscriptions_under(
    subscriptions: NativeSubscriptions,
    gateway: &GatewayCustody,
) -> NativeSubscriptions {
    subscriptions.with_custody(&gateway.custody())
}

/// `roots` whose sessions' subscription logins `gateway` holds.
pub(crate) fn roots_under(roots: ProductStateRoots, gateway: &GatewayCustody) -> ProductStateRoots {
    roots.with_subscription_custody(gateway.custody())
}
