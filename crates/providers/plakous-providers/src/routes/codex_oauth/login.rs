//! Codex consent and slot selection. `OAuthCore` owns all token exchanges.
use super::{
    CODEX_OAUTH, NativeCodexAuthError as Error, OPENAI_CODEX_COMPATIBILITY_PROFILE_ID as PROFILE,
    OPENAI_CODEX_SOURCE_REVISION as SOURCE,
};
use crate::auth::{
    custody::{
        AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture,
        CustodySlot, CustodyStatus, ExpectedFence, RefreshRequest, login,
    },
    subscription_limit::SubscriptionRequestGate,
};
use crate::exchange::family::Client;
use crate::transport::Origin;
use plakous_model::{Clock, Timestamp};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub struct CodexSubscriptionIntegrationProfile;
impl CodexSubscriptionIntegrationProfile {
    pub const fn id(self) -> &'static str {
        PROFILE
    }
    pub const fn source_revision(self) -> &'static str {
        SOURCE
    }
    pub const fn notice_revision(self) -> &'static str {
        "openai.codex.compat.notice.2026-07-31.r1"
    }
    pub const fn reviewed_at(self) -> u64 {
        1_797_033_600
    }
    pub const fn review_due_at(self) -> u64 {
        CODEX_OAUTH.review_due_unix
    }
    pub const fn kill_switch_revision(self) -> &'static str {
        "openai.codex.compat.kill.2026-07-31.r1"
    }
    pub const fn is_killed(self) -> bool {
        false
    }
}

pub struct CodexCompatibilityAcceptance(Timestamp);
impl CodexCompatibilityAcceptance {
    pub fn accept_exact(
        profile: &str,
        source: &str,
        notice: &str,
        at: Timestamp,
    ) -> Result<Self, Error> {
        if (profile, source, notice)
            != (
                PROFILE,
                SOURCE,
                CodexSubscriptionIntegrationProfile.notice_revision(),
            )
        {
            return Err(Error::ProfileNotAccepted);
        }
        Ok(Self(at))
    }
    fn check(self, clock: &dyn Clock) -> Result<(), Error> {
        if CodexSubscriptionIntegrationProfile.is_killed()
            || self.0.seconds() > clock.now().seconds()
        {
            return Err(Error::ProfileNotCurrent);
        }
        Ok(())
    }
}
#[cfg(all(test, not(target_arch = "wasm32")))]
#[test]
fn codex_consent_checks_the_clock_and_pinned_browser_callbacks()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::native_auth_fixture::ReviewClock;
    use crate::oauth::{
        OAuthProvider,
        codex::{Codex, PORTS, REDIRECT},
    };
    const REVIEW: u64 = CodexSubscriptionIntegrationProfile.reviewed_at();
    let clock = ReviewClock::<REVIEW>;
    let accept = |at| {
        CodexCompatibilityAcceptance::accept_exact(
            PROFILE,
            SOURCE,
            CodexSubscriptionIntegrationProfile.notice_revision(),
            at,
        )
        .and_then(|acceptance| acceptance.check(&clock))
    };
    assert!(accept(clock.now()).is_ok());
    assert_eq!(
        accept(Timestamp::new(REVIEW + 86400, 0)?),
        Err(Error::ProfileNotCurrent)
    );
    assert_eq!(PORTS, &[1455, 1457]);
    assert_eq!(REDIRECT, "http://localhost:1455/auth/callback");
    assert_eq!(Codex.endpoints().profile, PROFILE);
    Ok(())
}

impl From<CustodyError> for Error {
    fn from(error: CustodyError) -> Self {
        match error {
            CustodyError::AccountChanged => Self::AccountChanged,
            CustodyError::FenceMoved { .. } => Self::SelectionChanged,
            CustodyError::Store => Self::Store,
            _ => Self::Unavailable,
        }
    }
}

// Keep the gateway's fence errors intact for the dispatch guard.
impl login::CustodiedError for CustodyError {
    fn transport() -> Self {
        Self::Unavailable
    }
    fn lifecycle(_: CustodyStatus) -> Self {
        Self::Unavailable
    }
    fn refused(error: Self) -> Self {
        error
    }
    fn from_custody(error: Self) -> Self {
        error
    }
}

struct Remote {
    account: login::CustodiedAccount<CustodyError>,
    clock: Arc<dyn Clock>,
}

impl CredentialCustodian for Remote {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let facts = self.account.facts();
            if &facts.slot != slot {
                return Err(CustodyError::UnknownAccount);
            }
            Ok(facts)
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        use crate::oauth::{OAuthProvider, codex::Codex};
        Box::pin(async move {
            let facts = self.facts(slot).await?;
            if let RefreshRequest::IfDue { expected } = request
                && facts.expected_fence() == Some(expected)
                && login::ready_and_not_due(
                    &facts,
                    self.clock.now().seconds(),
                    Codex.refresh_lead().as_secs(),
                )
            {
                return Ok(facts);
            }
            self.account.refresh(request).await
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            self.account.fields(expected).await
        })
    }
}

pub struct CodexSubscriptionCredentialManager {
    pub(super) slot: CustodySlot,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) gate: Option<Arc<dyn SubscriptionRequestGate>>,
    pub(super) origin: Origin,
    #[cfg(not(target_arch = "wasm32"))]
    client: Client,
    #[cfg(not(target_arch = "wasm32"))]
    local: Option<Local>,
    remote: Option<Arc<Remote>>,
}
impl CodexSubscriptionCredentialManager {
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        #[cfg(not(target_arch = "wasm32"))] client: Client,
        #[cfg(target_arch = "wasm32")] transport: &crate::transport::RouteTransport,
        acceptance: CodexCompatibilityAcceptance,
        #[cfg(target_arch = "wasm32")] clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        let clock = Arc::new(plakous_model::SystemClock);
        #[cfg(target_arch = "wasm32")]
        Client::relayed_route(transport, crate::transport::Limits::default())
            .ok_or(Error::Unavailable)?;
        acceptance.check(clock.as_ref())?;
        if slot.kind() != "codex" {
            return Err(Error::Unavailable);
        }
        let account = login::CustodiedAccount::open(custodian, slot.clone()).await?;
        let remote = Arc::new(Remote {
            account,
            clock: clock.clone(),
        });
        Ok(Self {
            slot,
            clock,
            gate: None,
            origin: Origin::parse(CODEX_OAUTH.origin).map_err(|_| Error::Validation)?,
            remote: Some(remote),
            #[cfg(not(target_arch = "wasm32"))]
            client,
            #[cfg(not(target_arch = "wasm32"))]
            local: None,
        })
    }
    pub(super) fn custodian(&self) -> Result<Arc<dyn CredentialCustodian>, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(local) = &self.local {
            return Ok(Arc::new(crate::oauth::OAuthCustodian::new(
                local.core.clone(),
            )));
        }
        Ok(self.remote.clone().ok_or(Error::Unavailable)?)
    }
    pub(super) async fn observe(&self) -> Result<AccountFacts, Error> {
        if let Some(remote) = &self.remote {
            return Ok(remote.account.observe().await?);
        }
        Ok(self.custodian()?.facts(&self.slot).await?)
    }
    #[must_use]
    pub fn with_subscription_request_gate(
        mut self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Self {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(local) = &mut self.local {
            local.core_mut().set_gate(gate.clone());
        }
        self.gate = Some(gate);
        self
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::*;
#[cfg(not(target_arch = "wasm32"))]
mod native {
    use super::{
        AccountFacts, Arc, CODEX_OAUTH, Client, Clock, CodexCompatibilityAcceptance,
        CodexSubscriptionCredentialManager, CodexSubscriptionIntegrationProfile, CredentialFields,
        CustodyError, CustodySlot, Error, ExpectedFence, Origin, PROFILE, RefreshRequest, login,
    };
    use crate::auth::custody::{IdentityDigest, local};
    use crate::auth::{
        CredentialFence, CredentialSlotId, CredentialStatus, OfflineCredentialLifecycle as State,
        PrivateCredentialStore as Store, PrivateStoreError, ReadyCredentialLease,
        SubscriptionIntegrationProfileId, oauth_orchestrator::CredentialRefreshObserver,
    };
    use crate::oauth::{OAuthCore, OAuthError, OAuthProvider, codex::Codex};
    use plakous_model::{Digest, DigestDomain, SubscriptionUsageRead, SystemClock};
    use std::path::PathBuf;

    pub(super) struct Local {
        pub(super) core: Arc<OAuthCore>,
        store: Store,
        ephemeral: bool,
    }
    impl Local {
        pub(super) fn core_mut(&mut self) -> &mut OAuthCore {
            Arc::get_mut(&mut self.core)
                .unwrap_or_else(|| unreachable!("binding precedes publication"))
        }
    }
    impl From<PrivateStoreError> for Error {
        fn from(error: PrivateStoreError) -> Self {
            match error {
                PrivateStoreError::StoreBusy => Self::StoreBusy,
                PrivateStoreError::WrittenByNewerBuild => Self::WrittenByNewerBuild,
                PrivateStoreError::ForeignProfile => Self::ProfileChanged,
                PrivateStoreError::AccountReplacementRefused => Self::AccountReplacementRefused,
                _ => Self::Store,
            }
        }
    }
    fn open(path: PathBuf, slot: CredentialSlotId) -> Result<Store, Error> {
        let profile = SubscriptionIntegrationProfileId::new(PROFILE).map_err(|_| Error::Binding)?;
        Ok(Store::open_slot(path, profile, slot)?)
    }
    fn status(store: &Store) -> Result<State, Error> {
        let state = match store.offline_lifecycle() {
            Err(PrivateStoreError::WrittenByNewerBuild) => return Ok(State::WrittenByNewerBuild),
            s => s?,
        };
        if state == State::Ready {
            return store
                .inspect_payload(|p| match Codex.decode_payload(p.expose_secret()) {
                    Ok(_) => State::Ready,
                    Err(OAuthError::Newer) => State::WrittenByNewerBuild,
                    Err(_) => State::LoginRequired,
                })?
                .ok_or(Error::Unavailable);
        }
        Ok(state)
    }
    pub struct CodexSubscriptionLocalAdmin(Store);
    impl CodexSubscriptionLocalAdmin {
        pub async fn open(path: impl Into<PathBuf>, slot: CredentialSlotId) -> Result<Self, Error> {
            let path = path.into();
            tokio::task::spawn_blocking(move || open(path, slot).map(Self))
                .await
                .map_err(|_| Error::Coordination)?
        }
        pub async fn status(&self) -> Result<State, Error> {
            self.0.on_disk(|s| Ok(status(s))).await?
        }
        pub async fn logout_local(&self) -> Result<State, Error> {
            Ok(self.0.on_disk(Store::logout_local).await?)
        }
        pub async fn upstream_account_fingerprint(&self) -> Result<Option<Digest>, Error> {
            let Some(lease) = self
                .0
                .on_disk(|s| match s.load()? {
                    Some(f) if f.status() == CredentialStatus::Ready => s.try_acquire_ready(&f),
                    _ => Ok(None),
                })
                .await?
            else {
                return Ok(None);
            };
            let (_, id) = Codex
                .decode_payload(lease.payload().expose_secret())
                .map_err(|_| Error::Validation)?;
            if id.account != lease.fence().account_binding().as_str() {
                return Err(Error::AccountChanged);
            }
            Digest::sha256(
                DigestDomain::ModelBinding,
                1,
                &[
                    b"plak.native-upstream-account.v1",
                    b"codex",
                    id.account.as_bytes(),
                ],
            )
            .map(Some)
            .map_err(|_| Error::Validation)
        }
    }
    impl CodexSubscriptionCredentialManager {
        pub fn new(
            path: impl Into<PathBuf>,
            slot: CredentialSlotId,
            client: Client,
            acceptance: CodexCompatibilityAcceptance,
        ) -> Result<Self, Error> {
            Self::new_with_clock(path, slot, client, acceptance, Arc::new(SystemClock))
        }
        pub fn new_with_clock(
            path: impl Into<PathBuf>,
            id: CredentialSlotId,
            client: Client,
            acceptance: CodexCompatibilityAcceptance,
            clock: Arc<dyn Clock>,
        ) -> Result<Self, Error> {
            acceptance.check(clock.as_ref())?;
            let slot = CustodySlot::new(
                id.as_str()
                    .strip_prefix("named-")
                    .map_or_else(|| "codex".into(), |name| format!("codex/{name}")),
            )?;
            let store = open(path.into(), id)?;
            let core = Arc::new(OAuthCore::new(slot.clone(), store.clone(), client.clone())?);
            Ok(Self {
                slot,
                clock,
                gate: None,
                origin: Origin::parse(CODEX_OAUTH.origin).map_err(|_| Error::Validation)?,
                client,
                local: Some(Local {
                    core,
                    store,
                    ephemeral: false,
                }),
                remote: None,
            })
        }
        #[cfg(feature = "openai-test-support")]
        #[must_use]
        pub fn with_fixture_endpoints_for_tests(
            mut self,
            origin: Option<crate::routes::openai_api::EndpointOrigin>,
        ) -> Self {
            if let Some(local) = &mut self.local {
                local.ephemeral = true;
            }
            if let Some(origin) = origin
                .and_then(|o| url::Url::parse(o.as_str()).ok())
                .filter(|o| {
                    matches!(o.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
                        && o.port().is_some()
                })
                && let Ok(origin) = Origin::parse(origin.as_str())
            {
                #[cfg(feature = "fault-injection")]
                {
                    self.client = self.client.with_test_dial_override(
                        self.origin.clone(),
                        origin.clone(),
                        self.client.clone(),
                    );
                }
                self.origin = origin;
            }
            self
        }
        #[must_use]
        pub fn with_credential_refresh_observer(
            mut self,
            observer: Arc<dyn CredentialRefreshObserver>,
        ) -> Self {
            if let Some(local) = &mut self.local {
                local.core_mut().set_observer(observer);
            }
            self
        }
        fn local(&self) -> Result<&Local, Error> {
            self.local.as_ref().ok_or(Error::Unavailable)
        }
        pub fn status(&self) -> Result<State, Error> {
            if let Some(remote) = &self.remote {
                return Ok(login::offline_lifecycle(remote.account.facts().status));
            }
            status(&self.local()?.store)
        }
        pub fn access_expires_at(&self) -> Result<u64, Error> {
            self.local()?
                .store
                .inspect_payload(|p| {
                    Codex
                        .decode_payload(p.expose_secret())
                        .map(|(t, _)| t.access_expires_at_unix)
                        .map_err(|_| Error::LoginRequired)
                })?
                .ok_or(Error::Unavailable)?
        }
        pub async fn refresh_after_rejection(&self) -> Result<(), Error> {
            self.custodian()?
                .refresh(&self.slot, RefreshRequest::Operator)
                .await?;
            Ok(())
        }
        pub async fn refresh_if_needed(&self) -> Result<(), Error> {
            let custodian = self.custodian()?;
            let expected = custodian
                .facts(&self.slot)
                .await?
                .expected_fence()
                .ok_or(Error::Unavailable)?;
            custodian
                .refresh(&self.slot, RefreshRequest::IfDue { expected })
                .await?;
            Ok(())
        }
        pub async fn revoke(&self) -> Result<State, Error> {
            let core = &self.local()?.core;
            let expected = core
                .facts(&self.slot)
                .await?
                .expected_fence()
                .ok_or(Error::Unavailable)?;
            core.revoke(&self.slot, &expected).await?;
            Ok(State::Revoked)
        }
        pub async fn subscription_usage(&self) -> SubscriptionUsageRead {
            let Ok(custodian) = self.custodian() else {
                return SubscriptionUsageRead::Unavailable {
                    observed_at: self.clock.now(),
                    reason: plakous_model::SubscriptionUsageUnavailable::LocalState,
                };
            };
            crate::oauth::usage::subscription_usage(&self.client, custodian.as_ref(), &self.slot)
                .await
        }
        pub async fn begin_browser_login(&self) -> Result<crate::oauth::loopback::Browser, Error> {
            let local = self.local()?;
            let login = local.core.begin_login().await?;
            if local.ephemeral {
                login.bind(&[0]).await
            } else {
                login.loopback().await
            }
            .map_err(|_| Error::LoopbackBusy)
        }
        pub async fn begin_device_login(&self) -> Result<crate::oauth::device::Device, Error> {
            self.local()?
                .core
                .begin_login()
                .await?
                .device()
                .await
                .map_err(|_| Error::DeviceLoginUnavailable)
        }
    }
    impl local::LocalCustody for CodexSubscriptionCredentialManager {
        async fn snapshot_once(&self, slot: &CustodySlot) -> Result<local::Snapshot, CustodyError> {
            self.local
                .as_ref()
                .ok_or(CustodyError::UnknownAccount)?
                .core
                .snapshot(slot)
                .await
        }
        fn profile_active(&self) -> bool {
            !CodexSubscriptionIntegrationProfile.is_killed()
        }
        fn lease_source(&self) -> Option<local::LeaseSource<'_>> {
            self.local
                .as_ref()
                .map(|l| local::LeaseSource::new(&l.store))
        }
        fn fields_from_lease(
            lease: &ReadyCredentialLease,
        ) -> Result<CredentialFields, CustodyError> {
            let (tokens, id) = Codex
                .decode_payload(lease.payload().expose_secret())
                .map_err(|_| CustodyError::Store)?;
            if id.account != lease.fence().account_binding().as_str() {
                return Err(CustodyError::AccountChanged);
            }
            Ok(Codex.fields(&tokens, &id))
        }
        async fn refresh_rejected(
            &self,
            facts: &AccountFacts,
            _: &CredentialFence,
            rejected: &ExpectedFence,
            selection: IdentityDigest,
        ) -> Result<(), CustodyError> {
            self.local
                .as_ref()
                .ok_or(CustodyError::UnknownAccount)?
                .core
                .refresh(
                    &facts.slot,
                    RefreshRequest::AfterRejection {
                        rejected: *rejected,
                        selection_epoch_digest: Some(selection),
                    },
                )
                .await?;
            Ok(())
        }
    }
}
