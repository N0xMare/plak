use std::time::Duration;

use crate::auth::{CredentialStatus, PrivateCredentialStore};
pub(crate) use crate::test_http::{TestError, TestResult};
use plakous_model::{
    SubscriptionUsageCredentialState as State, SubscriptionUsageRead as Read,
    SubscriptionUsageUnavailable as Reason,
};

/// Local custody laws exercised against all native subscription dialects.
pub(crate) mod custody;

/// A cancelled or completed usage read must never claim a rotating refresh.
pub(crate) async fn expired_access(
    store: &PrivateCredentialStore,
    read: impl AsyncFn() -> Read,
) -> TestResult {
    let before = store.load()?.ok_or("missing Ready fence")?;
    assert_eq!(before.status(), CredentialStatus::Ready);
    let _ = tokio::time::timeout(Duration::ZERO, read()).await;
    assert!(matches!(
        tokio::time::timeout(Duration::from_secs(30), read()).await?,
        Read::Unavailable {
            reason: Reason::CredentialState(State::RefreshRequired),
            ..
        }
    ));
    assert_eq!(store.load()?, Some(before));
    Ok(())
}

/// The same Unknown fence is busy during refresh and quarantined after abandonment.
pub(crate) async fn peer_refresh_claim(
    peer: &PrivateCredentialStore,
    status: impl AsyncFnOnce() -> TestResult<CredentialStatus>,
    read: impl AsyncFn() -> Read,
) -> TestResult {
    let fence = peer.load()?.ok_or("missing Ready fence")?;
    let claim = peer.begin_refresh(&fence)?.start();
    assert_eq!(status().await?, CredentialStatus::RefreshOutcomeUnknown);
    assert!(matches!(
        read().await,
        Read::Unavailable {
            reason: Reason::Busy,
            ..
        }
    ));
    drop(claim);
    assert!(matches!(
        read().await,
        Read::Unavailable {
            reason: Reason::CredentialState(State::Quarantined),
            ..
        }
    ));
    Ok(())
}

/// Subscription fixture clock anchored just after the compiled review, advancing
/// monotonically so access-token refresh deadlines remain meaningful offline.
#[cfg(feature = "openai-native-auth")]
pub(crate) struct ReviewClock<const REVIEWED: u64>;

#[cfg(feature = "openai-native-auth")]
impl<const REVIEWED: u64> plakous_model::Clock for ReviewClock<REVIEWED> {
    #[allow(
        clippy::expect_used,
        reason = "A fixture review epoch plus elapsed test time must fit a Timestamp."
    )]
    fn now(&self) -> plakous_model::Timestamp {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        plakous_model::Timestamp::new(
            REVIEWED
                + 60
                + START
                    .get_or_init(std::time::Instant::now)
                    .elapsed()
                    .as_secs(),
            0,
        )
        .expect("review time")
    }
}
