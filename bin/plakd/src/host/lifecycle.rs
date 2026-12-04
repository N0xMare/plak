//! Product reasons for admitted planned transitions, never admission authority.

use crate::hosted::host_service::wire::SessionHost;
use plakd_wire_types::lifecycle::{HostLifecycle, HostLifecyclePhase, HostLifecycleReason};

use crate::surface_protocol::PlakExtension;

fn notice(
    host: &SessionHost<PlakExtension>,
    phase: HostLifecyclePhase,
    reason: HostLifecycleReason,
) -> HostLifecycle {
    HostLifecycle {
        host_generation: host.generation(),
        phase,
        reason,
        target: None,
        retry_after_ms: None,
    }
}

/// Seeds every connection admitted before the startup inventories complete.
pub(crate) fn starting(host: &SessionHost<PlakExtension>) {
    host.publish_lifecycle(notice(
        host,
        HostLifecyclePhase::Starting,
        HostLifecycleReason::Startup,
    ));
}

/// Tells the connections seeded with `starting` that it ended. A later
/// connection gets no startup notice.
pub(crate) fn running(host: &SessionHost<PlakExtension>) {
    host.settle_lifecycle(notice(
        host,
        HostLifecyclePhase::Running,
        HostLifecycleReason::Startup,
    ));
}

pub(crate) fn stopping(host: &SessionHost<PlakExtension>) {
    if host.lifecycle().is_some_and(|notice| {
        matches!(
            notice.phase,
            HostLifecyclePhase::Stopping | HostLifecyclePhase::Restarting
        )
    }) {
        return;
    }
    host.publish_lifecycle(notice(
        host,
        HostLifecyclePhase::Stopping,
        if crate::signals::cross_key_upgrade() {
            HostLifecycleReason::CrossKeyUpgrade
        } else {
            HostLifecycleReason::Shutdown
        },
    ));
}

/// Tells every connection, and each later one, that the host holds admission
/// for a planned same-key upgrade: new prompts stay queued until the release.
pub(crate) fn holding(host: &SessionHost<PlakExtension>) {
    if host.lifecycle().is_some_and(|notice| {
        matches!(
            notice.phase,
            HostLifecyclePhase::Starting
                | HostLifecyclePhase::Draining
                | HostLifecyclePhase::Stopping
                | HostLifecyclePhase::Restarting
        )
    }) {
        return;
    }
    host.publish_lifecycle(notice(
        host,
        HostLifecyclePhase::Draining,
        HostLifecycleReason::PairedUpgrade,
    ));
}

/// Ends the hold notice for the connections that received it.
pub(crate) fn released(host: &SessionHost<PlakExtension>) {
    if !host
        .lifecycle()
        .is_some_and(|notice| notice.phase == HostLifecyclePhase::Draining)
    {
        return;
    }
    host.settle_lifecycle(notice(
        host,
        HostLifecyclePhase::Running,
        HostLifecycleReason::PairedUpgrade,
    ));
}
