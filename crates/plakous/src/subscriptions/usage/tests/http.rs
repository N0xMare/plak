use super::*;
use crate::subscriptions::{
    SubscriptionPaths,
    state::tests::child_catalog::{seed, usage_server},
};
use std::sync::atomic::Ordering;
type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn now() -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

#[tokio::test]
async fn every_usage_read_gets_fresh_data() -> TestResult {
    let root = tempfile::tempdir()?;
    let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
    seed(&paths, now()?)?;
    let fixture = usage_server(vec![200, 200]).await?;
    let mut subscriptions = NativeSubscriptions::new(paths);
    subscriptions.codex_test_transport = Some((fixture.client, fixture.origin));
    for expected in [1, 2] {
        let fresh = subscriptions
            .subscription_usage(NativeProvider::Codex)
            .await;
        assert!(matches!(fresh, SubscriptionUsageRead::Snapshot(_)));
        assert_eq!(fixture.gets.load(Ordering::SeqCst), expected);
    }
    tokio::time::timeout(Duration::from_secs(30), fixture.server).await???;
    Ok(())
}
