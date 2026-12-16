//! A host's shared SuperGrok catalog: a second line of the same Ready login
//! adopts it and resolves its model without a catalog request, and anything
//! else (another login selection or credential authority, a login that is
//! not Ready or lacks consent, an ended window, another catalog revision, a
//! selection that moved during the read) reads live. A share that keeps
//! nothing never fails the read.

use std::sync::Arc;

use plakous_model::Timestamp;
use plakous_providers::auth::custody::{AccountFacts, CredentialCustodian, CustodySlot};
use plakous_providers::transport::{Client, Limits};
use plakous_providers::xai::{
    StandardXaiHttpConfig, XaiCatalogSnapshot, XaiCompatibilityAcceptance, XaiNativeAuthManager,
    XaiSubscriptionIntegrationProfile,
};

use super::catalog_share::{Share, check_share};
use super::{GROK_MODEL, TestResult, Upstream, at_review, upstream};
use crate::gateway::GatewayCustody;
use crate::gateway::pins::xai::{SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_UPSTREAM_PINS};
use crate::gateway::server::{InProcessGateway, LocalCustody, new_instance};
use crate::subscriptions::NativeProvider;
use crate::subscriptions::SubscriptionPaths;
use crate::subscriptions::catalog_share::read_grok_catalog;
use crate::subscriptions::custody::SubscriptionCustodian;
use crate::subscriptions::state::tests::child_catalog::seed_grok;

const SUPERGROK: &str = "https://cli-chat-proxy.grok.com";

type GrokShare = Share<XaiCatalogSnapshot>;

struct Fixture {
    _root: tempfile::TempDir,
    upstream: Upstream,
    gateway: GatewayCustody,
    slot: CustodySlot,
}

impl Fixture {
    async fn new() -> TestResult<Self> {
        let root = tempfile::tempdir()?;
        let paths = SubscriptionPaths::from_xdg_state_home(root.path())?;
        seed_grok(&paths, "fixture-grok-subject")?;
        let upstream = upstream().await?;
        let custodian = SubscriptionCustodian::new(
            at_review(&paths, NativeProvider::Xai)?,
            NativeProvider::Xai,
        );
        let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
            "grok",
            Arc::new(custodian),
            SUPERGROK_UPSTREAM_PINS,
        );
        let server = InProcessGateway::server(custody, upstream.client.clone())
            .with_dial_override(SUPERGROK, upstream.origin.clone());
        let gateway =
            GatewayCustody::connect(InProcessGateway::endpoint_for(&server), None, |kind| {
                (kind == "grok").then_some(SUPERGROK_CREDENTIAL_HEADERS)
            })?;
        Ok(Self {
            _root: root,
            upstream,
            gateway,
            slot: CustodySlot::new("grok")?,
        })
    }

    fn client(&self) -> TestResult<Client> {
        Ok(self
            .gateway
            .transport()
            .client(Client::new_http1(Limits::default())?))
    }

    /// A fresh line's manager over the gateway login.
    async fn manager(&self) -> TestResult<XaiNativeAuthManager> {
        let profile = XaiSubscriptionIntegrationProfile;
        let acceptance = XaiCompatibilityAcceptance::accept_exact(
            profile.id(),
            profile.source_revision(),
            profile.official_model_source_revision(),
            profile.notice_revision(),
            profile.kill_switch_revision(),
            now()?,
        )?;
        let custodian: Arc<dyn CredentialCustodian> = self.gateway.custodian().clone();
        Ok(XaiNativeAuthManager::custodied(
            custodian,
            self.slot.clone(),
            self.client()?,
            acceptance,
        )
        .await?)
    }

    async fn facts(&self) -> TestResult<AccountFacts> {
        Ok(self.gateway.custodian().facts(&self.slot).await?)
    }

    /// One line's catalog read with `before` facts and its model resolution
    /// against the admitted catalog; the catalog GETs it sent.
    async fn read(&self, before: &AccountFacts, share: &GrokShare) -> TestResult<usize> {
        let manager = self.manager().await?;
        self.upstream.take();
        let receipt = read_grok_catalog(
            &manager,
            self.gateway.custodian().as_ref(),
            &self.slot,
            before,
            Some(share),
            now()?,
        )
        .await?;
        assert_ne!(receipt.entries(), []);
        let (_, evidence, _, _) = manager
            .resolve_admitted_model_with_retrieval(
                GROK_MODEL,
                self.client()?,
                StandardXaiHttpConfig::default(),
            )
            .await?;
        assert_eq!(evidence.catalog_observed_at(), receipt.observed_at());
        Ok(self
            .upstream
            .take()
            .iter()
            .filter(|request| request.starts_with(b"GET /v1/models "))
            .count())
    }
}

fn now() -> TestResult<Timestamp> {
    Ok(Timestamp::new(crate::subscriptions::unix_now()?, 0)?)
}

#[tokio::test]
async fn grok_shares_only_a_ready_unchanged_login() -> TestResult {
    let fixture = Fixture::new().await?;
    check_share(fixture.facts().await?, async |facts, share| {
        fixture.read(facts, share).await
    })
    .await
}

#[tokio::test]
async fn a_shared_grok_catalog_of_another_login_revision_or_window_is_read_live() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = GrokShare::default();
    let facts = fixture.facts().await?;
    fixture.read(&facts, &share).await?;
    let (key, snapshot) = share.kept().clone().ok_or("published snapshot")?;
    let now = now()?.seconds();
    let changes: [fn(&mut XaiCatalogSnapshot, u64); 5] = [
        |snapshot, _| snapshot.selection_epoch = "foreign-selection".to_owned(),
        |snapshot, _| snapshot.authority_id = "foreign-authority".to_owned(),
        |snapshot, _| snapshot.account_binding = "foreign-subject".to_owned(),
        |snapshot, _| snapshot.source_revision = "older-build".to_owned(),
        |snapshot, now| {
            snapshot.observed_at = now - 7 * 60 * 60;
            snapshot.expires_at = now - 60 * 60;
        },
    ];
    for change in changes {
        let mut refused = snapshot.clone();
        change(&mut refused, now);
        *share.kept() = Some((key.clone(), refused));
        assert_eq!(fixture.read(&facts, &share).await?, 1);
    }
    Ok(())
}
