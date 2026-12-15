//! A host's shared Codex catalog: a second line of the same Ready login
//! adopts it without a catalog request, and anything else (another login
//! selection, a login that is not Ready or lacks consent, an ended window,
//! a selection that moved during the read) reads live. A share that keeps
//! nothing never fails the read.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use plakous_model::Timestamp;
use plakous_providers::auth::custody::{
    AccountFacts, Consent, CredentialCustodian, CustodySlot, CustodyStatus, IdentityDigest,
};
use plakous_providers::openai::{
    CodexCatalogSnapshot, CodexCompatibilityAcceptance, CodexModelResolver,
    CodexSubscriptionCredentialManager, CodexSubscriptionIntegrationProfile,
    StandardOpenAiHttpConfig,
};
use plakous_providers::transport::{Client, Limits};

use super::{
    CODEX_CREDENTIAL_HEADERS, CODEX_UPSTREAM_PINS, GatewayCustody, InProcessGateway, LocalCustody,
    NativeProvider, NativeSubscriptions, SubscriptionCustodian, SubscriptionPaths, TestResult,
    Upstream, new_instance, seed, upstream,
};
use crate::subscriptions::catalog_share::{CatalogKey, CatalogShare, ShareFuture};

/// A share that keeps one document, or none when it fails every write.
pub(super) struct Share<S = CodexCatalogSnapshot> {
    kept: Mutex<Option<(CatalogKey, S)>>,
    failing: bool,
    gets: AtomicUsize,
    puts: AtomicUsize,
}

impl<S> Default for Share<S> {
    fn default() -> Self {
        Self {
            kept: Mutex::new(None),
            failing: false,
            gets: AtomicUsize::new(0),
            puts: AtomicUsize::new(0),
        }
    }
}

impl<S> Share<S> {
    /// A share that fails every write.
    pub(super) fn failing() -> Self {
        Self {
            failing: true,
            ..Self::default()
        }
    }

    pub(super) fn kept(&self) -> std::sync::MutexGuard<'_, Option<(CatalogKey, S)>> {
        self.kept.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The `(get, put)` calls since the last count.
    pub(super) fn counts(&self) -> (usize, usize) {
        (
            self.gets.swap(0, Ordering::Relaxed),
            self.puts.swap(0, Ordering::Relaxed),
        )
    }
}

impl<S: Clone> CatalogShare<S> for Share<S> {
    fn get<'a>(&'a self, key: &'a CatalogKey) -> ShareFuture<'a, Option<S>> {
        self.gets.fetch_add(1, Ordering::Relaxed);
        let found = self
            .kept()
            .as_ref()
            .filter(|(kept, _)| kept == key)
            .map(|(_, snapshot)| snapshot.clone());
        Box::pin(async move { found })
    }

    fn put<'a>(&'a self, key: &'a CatalogKey, snapshot: &'a S) -> ShareFuture<'a, ()> {
        self.puts.fetch_add(1, Ordering::Relaxed);
        if !self.failing {
            *self.kept() = Some((key.clone(), snapshot.clone()));
        }
        Box::pin(async {})
    }
}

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
        seed(&paths, crate::subscriptions::unix_now()?)?;
        let upstream = upstream().await?;
        let custody = LocalCustody::new(new_instance().ok_or("gateway instance")?).with_kind(
            "codex",
            Arc::new(SubscriptionCustodian::new(
                NativeSubscriptions::new(paths),
                NativeProvider::Codex,
            )),
            CODEX_UPSTREAM_PINS,
        );
        let server = InProcessGateway::server(custody, upstream.client.clone())
            .with_dial_override("https://chatgpt.com", upstream.origin.clone());
        let gateway =
            GatewayCustody::connect(InProcessGateway::endpoint_for(&server), None, |kind| {
                (kind == "codex").then_some(CODEX_CREDENTIAL_HEADERS)
            })?;
        Ok(Self {
            _root: root,
            upstream,
            gateway,
            slot: CustodySlot::new("codex")?,
        })
    }

    /// A fresh line's resolver over the gateway login.
    async fn resolver(&self) -> TestResult<CodexModelResolver> {
        let profile = CodexSubscriptionIntegrationProfile;
        let acceptance = CodexCompatibilityAcceptance::accept_exact(
            profile.id(),
            profile.source_revision(),
            profile.notice_revision(),
            now()?,
        )?;
        let client = self
            .gateway
            .transport()
            .client(Client::new_http1(Limits::default())?);
        let custodian: Arc<dyn CredentialCustodian> = self.gateway.custodian().clone();
        let manager = CodexSubscriptionCredentialManager::custodied(
            custodian,
            self.slot.clone(),
            client.clone(),
            acceptance,
        )
        .await?;
        Ok(CodexModelResolver::new(
            Arc::new(manager),
            client,
            StandardOpenAiHttpConfig::default(),
        )?)
    }

    async fn facts(&self) -> TestResult<AccountFacts> {
        Ok(self.gateway.custodian().facts(&self.slot).await?)
    }

    /// One line's catalog read with `before` facts; the catalog GETs it sent.
    async fn read(&self, before: &AccountFacts, share: &Share) -> TestResult<usize> {
        let resolver = self.resolver().await?;
        self.upstream.take();
        let catalog = crate::subscriptions::catalog_share::read_codex_catalog(
            &resolver,
            self.gateway.custodian().as_ref(),
            &self.slot,
            before,
            Some(share),
            now()?,
        )
        .await?;
        assert_ne!(catalog.entries(), []);
        // The admitted catalog resolves the model either way.
        resolver.resolve_with_evidence(super::MODEL)?;
        Ok(self
            .upstream
            .take()
            .iter()
            .filter(|request| request.starts_with(b"GET /backend-api/codex/models?"))
            .count())
    }
}

fn now() -> TestResult<Timestamp> {
    Ok(Timestamp::new(crate::subscriptions::unix_now()?, 0)?)
}

#[tokio::test]
async fn a_second_line_adopts_the_shared_catalog_without_a_catalog_request() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = Share::default();
    let facts = fixture.facts().await?;
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(share.counts(), (1, 1));
    // The next line (a new session or a spawned child) sends none.
    assert_eq!(fixture.read(&facts, &share).await?, 0);
    assert_eq!(share.counts(), (1, 0));
    Ok(())
}

#[tokio::test]
async fn a_shared_catalog_of_another_selection_or_past_its_window_is_read_live() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = Share::default();
    let facts = fixture.facts().await?;
    fixture.read(&facts, &share).await?;
    let (key, snapshot) = share.kept().clone().ok_or("published snapshot")?;

    // A document read under another login selection is refused at adoption.
    let mut foreign = snapshot.clone();
    foreign.selection_epoch = "foreign-selection".to_owned();
    *share.kept() = Some((key.clone(), foreign));
    assert_eq!(fixture.read(&facts, &share).await?, 1);

    // A document whose window ended is never adopted.
    let mut ended = snapshot;
    let now = now()?.seconds();
    ended.observed_at = now - 7 * 60 * 60;
    ended.expires_at = now - 60 * 60;
    *share.kept() = Some((key, ended));
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    Ok(())
}

#[tokio::test]
async fn a_login_not_ready_or_without_consent_never_reads_the_share() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = Share::default();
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
            CatalogKey::of("codex", &before, CodexCatalogSnapshot::revision()),
            None
        );
        assert_eq!(fixture.read(&before, &share).await?, 1);
        assert_eq!(share.counts(), (0, 0));
    }
    Ok(())
}

#[tokio::test]
async fn a_selection_that_moved_during_the_read_is_not_published() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = Share::default();
    let mut before = fixture.facts().await?;
    before.selection_epoch_digest = Some(IdentityDigest::derive(b"fixture", &[b"old-login"]));
    assert_eq!(fixture.read(&before, &share).await?, 1);
    assert_eq!(share.counts(), (1, 0));
    assert!(share.kept().is_none());
    Ok(())
}

#[tokio::test]
async fn a_share_that_keeps_nothing_never_fails_the_read() -> TestResult {
    let fixture = Fixture::new().await?;
    let share = Share::failing();
    let facts = fixture.facts().await?;
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(fixture.read(&facts, &share).await?, 1);
    assert_eq!(share.counts(), (2, 2));
    Ok(())
}
