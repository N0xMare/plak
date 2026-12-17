use std::time::Duration;

use crate::auth::{CredentialStatus, PrivateCredentialStore};
use crate::test_http::{TestEndpoint, read_request};
pub(crate) use crate::test_http::{TestError, TestResult};
use plakous_model::{
    SubscriptionUsageCredentialState as State, SubscriptionUsageRead as Read,
    SubscriptionUsageUnavailable as Reason,
};
use tokio::io::AsyncWriteExt as _;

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

/// Drive the actual TLS client and its peer in the same scope. An extra
/// attempt fails immediately, even when the expected outcome is an error.
pub(crate) fn exchange<T>(
    peer: &TestEndpoint,
    replies: impl IntoIterator<Item = Vec<u8>>,
    operation: impl Future<Output = T>,
) -> impl Future<Output = TestResult<(T, Vec<String>)>> {
    let operation = Box::pin(operation);
    async move {
        let mut requests = Vec::new();
        let mut replies = replies.into_iter();
        let serve = async {
            loop {
                let (tcp, _) = peer.listener.accept().await?;
                let reply = replies.next().ok_or("unexpected native auth request")?;
                let mut stream = peer.acceptor.accept(tcp).await?;
                requests.push(String::from_utf8(read_request(&mut stream).await?)?);
                // A client refusing the response head may already have closed.
                let _ = stream.write_all(&reply).await;
                let _ = stream.shutdown().await;
            }
        };
        let result = tokio::select! {
            biased;
            failure = serve => return failure,
            result = tokio::time::timeout(Duration::from_secs(30), operation) => result?,
        };
        if replies.next().is_some() {
            return Err(format!("missing request after {} exchanges", requests.len()).into());
        }
        Ok((result, requests))
    }
}

pub(crate) fn json_reply(body: &serde_json::Value) -> Vec<u8> {
    crate::test_http::http_response("200 OK", body.to_string().as_bytes())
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
