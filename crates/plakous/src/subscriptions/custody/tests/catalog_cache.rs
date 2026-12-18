//! Gateway-custodied catalog listings.

use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

use plakous_providers::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyFuture, CustodySlot, CustodyStatus,
    ExpectedFence, RefreshRequest,
};

use super::{
    GROK_MODEL, GatewayCustody, InProcessGateway, LocalCustody, NativeProvider,
    NativeSubscriptions, SubscriptionCustodian, SubscriptionPaths, TestResult, Upstream,
    new_instance, upstream,
};

/// Reports its login Quarantined at the first facts read only: the same
/// login has recovered by the next credential read, whose Ready lease the
/// real custodian supplies.
struct RecoveringCustodian {
    local: SubscriptionCustodian,
    quarantined: Mutex<bool>,
}

impl CredentialCustodian for RecoveringCustodian {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let mut facts = self.local.facts(slot).await?;
            let mut quarantined = self
                .quarantined
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if std::mem::take(&mut *quarantined) {
                facts.status = CustodyStatus::Quarantined;
            }
            Ok(facts)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        self.local.refresh(slot, request)
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        self.local.fields(slot, expected)
    }
}

/// A host whose SuperGrok login a gateway over `upstream` holds.
fn host(root: &Path, upstream: &Upstream) -> TestResult<NativeSubscriptions> {
    use crate::gateway::pins::xai::{SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_UPSTREAM_PINS};

    let provider = NativeProvider::Xai;
    let paths = SubscriptionPaths::from_xdg_state_home(root.join("gateway"))?;
    crate::subscriptions::state::tests::child_catalog::seed_grok(&paths, "fixture-grok")?;
    let custodian = RecoveringCustodian {
        local: SubscriptionCustodian::new(super::at_review(&paths, provider)?, provider),
        quarantined: Mutex::new(true),
    };
    let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
        "grok",
        Arc::new(custodian),
        SUPERGROK_UPSTREAM_PINS,
    );
    let server = InProcessGateway::server(custody, upstream.client.clone())
        .with_dial_override("https://cli-chat-proxy.grok.com", upstream.origin.clone());
    let gateway = GatewayCustody::connect(InProcessGateway::endpoint_for(&server), None, |kind| {
        (kind == "grok").then_some(SUPERGROK_CREDENTIAL_HEADERS)
    })?;
    let subscriptions = super::at_review(
        &SubscriptionPaths::from_xdg_state_home(root.join("host-state"))?,
        provider,
    )?;
    Ok(subscriptions.with_custody(&gateway.custody()))
}

#[tokio::test]
async fn gateway_grok_listing_allows_initially_quarantined_login_to_recover() -> TestResult {
    let root = tempfile::tempdir()?;
    let upstream = upstream().await?;
    let host = host(root.path(), &upstream)?;
    let live = host.model_catalog(NativeProvider::Xai).await?;
    assert!(
        live.models()
            .iter()
            .any(|model| model.exact_id() == GROK_MODEL)
    );
    assert_eq!(live.publication_skipped(), None);
    assert_eq!(upstream.take().len(), 1);
    Ok(())
}
