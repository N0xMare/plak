//! A host's shared SuperGrok catalog: a second line of the same Ready login
//! adopts it and resolves its model without a catalog request, and anything
//! else (another login selection or credential authority, a login that is
//! not Ready or lacks consent, an ended window, another catalog revision, a
//! selection that moved during the read) reads live. A share that keeps
//! nothing never fails the read.

use std::sync::Arc;

use plakous_model::Timestamp;
use plakous_providers::auth::custody::{
    AccountFacts, Consent, CredentialCustodian, CustodySlot, CustodyStatus, IdentityDigest,
};
use plakous_providers::transport::{Client, Limits};
use plakous_providers::xai::{
    StandardXaiHttpConfig, XaiCatalogSnapshot, XaiCompatibilityAcceptance, XaiNativeAuthManager,
    XaiSubscriptionIntegrationProfile,
};

use super::catalog_share::Share;
use super::{GROK_MODEL, TestResult, Upstream, at_review, upstream};
use crate::gateway::GatewayCustody;
use crate::gateway::pins::xai::{SUPERGROK_CREDENTIAL_HEADERS, SUPERGROK_UPSTREAM_PINS};
use crate::gateway::server::{InProcessGateway, LocalCustody, new_instance};
use crate::subscriptions::NativeProvider;
use crate::subscriptions::SubscriptionPaths;
use crate::subscriptions::catalog_share::{CatalogKey, read_grok_catalog};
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
async fn a_second_grok_line_adopts_the_shared_catalog_without_a_catalog_request() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = GrokShare::default();
    let facts = fixture.facts().await?;
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(share.counts(), (1, 1));
    // The next line (a new session or a spawned Grok child) sends none.
    assert_eq!(fixture.read(&facts, &share).await?, 0);
    assert_eq!(share.counts(), (1, 0));
    Ok(())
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

#[tokio::test]
async fn a_grok_login_not_ready_or_without_consent_never_reads_the_share() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = GrokShare::default();
    let facts = fixture.facts().await?;
    fixture.read(&facts, &share).await?;
    share.counts();
    let changes: [fn(&mut AccountFacts); 3] = [
        |facts| facts.status = CustodyStatus::RefreshRequired,
        |facts| facts.status = CustodyStatus::Quarantined,
        |facts| {
            if let Some(profile) = &mut facts.profile {
                profile.consent = Consent::Required;
            }
        },
    ];
    for change in changes {
        let mut before = facts.clone();
        change(&mut before);
        assert_eq!(
            CatalogKey::of("grok", &before, XaiCatalogSnapshot::revision()),
            None
        );
        assert_eq!(fixture.read(&before, &share).await?, 1);
        assert_eq!(share.counts(), (0, 0));
    }
    Ok(())
}

#[tokio::test]
async fn a_grok_selection_that_moved_during_the_read_is_not_published() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = GrokShare::default();
    let mut before = fixture.facts().await?;
    before.selection_epoch_digest = Some(IdentityDigest::derive(b"fixture", &[b"old-login"]));
    assert_eq!(fixture.read(&before, &share).await?, 1);
    assert_eq!(share.counts(), (1, 0));
    assert!(share.kept().is_none());
    Ok(())
}

#[tokio::test]
async fn a_share_that_keeps_no_grok_catalog_never_fails_the_read() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = GrokShare::failing();
    let facts = fixture.facts().await?;
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(share.counts(), (2, 2));
    Ok(())
}
