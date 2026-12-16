use super::auth_binding_tests::configured_builder;
use super::tests::{manager_with_client, private_store, request_gate};
use super::*;
use crate::anthropic::oauth::CLAUDE_OAUTH_INFERENCE_SCOPE;
use crate::auth::{
    CredentialStatus,
    subscription_limit::{SubscriptionRequestClass, SubscriptionRequestGate},
};
use plakous_agent::{AgentEventKind, TurnResultOutcome};
use std::time::Duration;
use tokio::time::timeout;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[tokio::test]
async fn denied_refresh_of_an_expiring_ready_credential_never_parks_or_spins() -> TestResult {
    let temp = tempfile::tempdir()?;
    let (client, origin, peer) = tests::local_peer(vec![]).await;
    let gate = request_gate(1, 1);
    let _reserved = gate.acquire(SubscriptionRequestClass::AuthRefresh)?;
    let manager = manager_with_client(private_store(&temp), client.clone())
        .with_test_token_origin(&origin)?
        .with_subscription_request_gate(gate);
    manager.persist_test_grant("access", "refresh", 3600, CLAUDE_OAUTH_INFERENCE_SCOPE)?;
    let (model, authority, descriptor) = manager
        .resolve_oauth_model("claude-sonnet-5", client, SessionLineage::Root)
        .await?;
    let agent = configured_builder(model, authority, descriptor, temp.path())?.build()?;
    // A Ready credential enters the refresh lead after resolution. AuthRefresh
    // is denied before any HTTP request, and logging in is not the remedy.
    manager.persist_test_grant("access", "refresh", 1, CLAUDE_OAUTH_INFERENCE_SCOPE)?;
    let mut turn = agent.prompt("do not spin on a Ready credential").await?;
    let mut events = turn.take_events()?;
    let result = timeout(Duration::from_secs(2), turn.result()).await;
    agent.shutdown().await?;
    assert!(
        manager
            .status()?
            .is_some_and(|state| state.status() == CredentialStatus::Ready)
    );
    let result = result??;
    assert!(!matches!(result.outcome(), TurnResultOutcome::Completed(_)));
    while let Ok(event) = events.recv().await {
        assert!(!matches!(
            event.kind(),
            AgentEventKind::ModelCredentialWait { .. }
        ));
    }
    assert_eq!(peer.await?, Vec::<Vec<u8>>::new());
    Ok(())
}

#[tokio::test]
async fn unchanged_ready_observation_does_not_wake_the_credential_wait() -> TestResult {
    let temp = tempfile::tempdir()?;
    let manager = manager_with_client(
        private_store(&temp),
        Client::new_http1(crate::transport::Limits::default())?,
    );
    manager.persist_test_grant("access", "refresh", 3600, CLAUDE_OAUTH_INFERENCE_SCOPE)?;
    let parked = manager.status()?;
    let mut wait = Box::pin(manager.wait_for_ready(parked));
    assert!(timeout(Duration::from_millis(50), &mut wait).await.is_err());
    manager.persist_test_grant(
        "new-access",
        "new-refresh",
        3600,
        CLAUDE_OAUTH_INFERENCE_SCOPE,
    )?;
    timeout(Duration::from_secs(3), wait).await??;
    Ok(())
}
