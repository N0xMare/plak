//! Codex consent and slot selection. `OAuthCore` owns all token exchanges.
use super::{
    CODEX_OAUTH, NativeCodexAuthError as Error, OPENAI_CODEX_COMPATIBILITY_PROFILE_ID as PROFILE,
    OPENAI_CODEX_SOURCE_REVISION as SOURCE,
};
use crate::auth::{
    custody::{AccountFacts, CredentialCustodian, CustodyError, CustodySlot},
    subscription_limit::SubscriptionRequestGate,
};
use crate::dispatch::Client;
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
    use crate::oauth::{
        OAuthProvider,
        codex::{Codex, PORTS, REDIRECT},
    };
    const REVIEW: u64 = CodexSubscriptionIntegrationProfile.reviewed_at();
    let clock = plakous_model::FixedClock::new(Timestamp::new(REVIEW + 60, 0)?);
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

use super::super::custodied::{self, Remote};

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
    /// Opens the login a credential custodian holds for `slot`; `client` is
    /// the route's client, relayed through the custodian's gateway.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
    ) -> Result<Self, Error> {
        let clock = Arc::new(plakous_model::SystemClock);
        Self::open(custodian, slot, client, acceptance, clock).await
    }

    /// Opens the login a credential custodian holds for `slot` on a hosted
    /// line, relaying through `transport` and reading time from `clock`.
    #[cfg(any(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn gateway_custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        transport: &crate::transport::RouteTransport,
        acceptance: CodexCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        let client = Client::relayed_route(transport, crate::transport::Limits::default())
            .ok_or(Error::Unavailable)?;
        Self::open(custodian, slot, client, acceptance, clock).await
    }

    async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        // A hosted manager holds no client: the route's own relays.
        #[cfg(target_arch = "wasm32")]
        let _ = client;
        acceptance.check(clock.as_ref())?;
        if slot.kind() != "codex" {
            return Err(Error::Unavailable);
        }
        let account = custodied::CustodiedAccount::open(custodian, slot.clone()).await?;
        let remote = Arc::new(Remote {
            account,
            clock: clock.clone(),
            provider: &crate::oauth::codex::Codex,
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
    pub fn custodian(&self) -> Result<Arc<dyn CredentialCustodian>, Error> {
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
        Arc, CODEX_OAUTH, Client, Clock, CodexCompatibilityAcceptance,
        CodexSubscriptionCredentialManager, CustodySlot, Error, Origin, PROFILE,
    };
    use crate::auth::custody::RefreshRequest;
    use crate::auth::{
        CredentialSlotId, CredentialStatus, OfflineCredentialLifecycle as State,
        PrivateCredentialStore as Store, PrivateStoreError, SubscriptionIntegrationProfileId,
        oauth_orchestrator::CredentialRefreshObserver,
    };
    use crate::oauth::{LoginError, OAuthCore, OAuthError, OAuthProvider, codex::Codex};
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
    impl From<LoginError> for Error {
        fn from(error: LoginError) -> Self {
            let refusal = match error {
                LoginError::OAuth(OAuthError::Transport) => Self::LoginTokenTransport,
                LoginError::OAuth(OAuthError::Refused { .. }) => Self::LoginTokenRejected,
                LoginError::OAuth(OAuthError::Malformed) => Self::LoginTokenResponseInvalid,
                LoginError::OAuth(OAuthError::SigningKeys) => Self::LoginSigningKeys,
                LoginError::OAuth(OAuthError::Identity) => Self::LoginAccountVerification,
                LoginError::OAuth(OAuthError::Drift(reason)) => Self::CompatibilityDrift(reason),
                LoginError::OAuth(OAuthError::Expired) => Self::Callback,
                LoginError::OAuth(_) => Self::Validation,
                LoginError::Store(error) => error.into(),
                LoginError::Custody(error) => error.into(),
            };
            if refusal == Self::Store {
                Self::LoginPersistence
            } else {
                refusal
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
                return Ok(super::offline_lifecycle(remote.account.facts().status));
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
            .map_err(|error| match error {
                OAuthError::PortInUse => Error::LoopbackBusy,
                _ => Error::Binding,
            })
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
}

/// The offline lifecycle a custodied status reports.
#[cfg(not(target_arch = "wasm32"))]
const fn offline_lifecycle(
    status: crate::auth::custody::CustodyStatus,
) -> crate::auth::OfflineCredentialLifecycle {
    use crate::auth::{OfflineCredentialLifecycle as Lifecycle, custody::CustodyStatus};
    match status {
        CustodyStatus::SignedOut => Lifecycle::SignedOut,
        CustodyStatus::Ready => Lifecycle::Ready,
        CustodyStatus::RefreshRequired => Lifecycle::RefreshRequired,
        CustodyStatus::Refreshing => Lifecycle::Refreshing,
        CustodyStatus::Quarantined => Lifecycle::Quarantined,
        CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => Lifecycle::LoginRequired,
        CustodyStatus::WrittenByNewerBuild => Lifecycle::WrittenByNewerBuild,
        CustodyStatus::Revoked => Lifecycle::Revoked,
    }
}
