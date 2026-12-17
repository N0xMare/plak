//! `SuperGrok` consent, the selected slot and its paste login. `OAuthCore`
//! owns every token exchange; a gateway login goes through its custodian.

use std::sync::{Arc, Mutex};

use plakous_model::{Clock, Timestamp};

use super::resolver::Read;
use super::{
    REVIEWED_UNIX, SPEC, XAI_GROK_BUILD_SOURCE_REVISION as OFFICIAL,
    XAI_GROK_COMPATIBILITY_PROFILE as PROFILE, XAI_GROK_OPENCODE_SOURCE_REVISION as SOURCE,
    XaiNativeAuthError as Error,
};
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CustodySlot, CustodyStatus, RefreshRequest, login,
};
use crate::auth::subscription_limit::SubscriptionRequestGate;
use crate::auth::{AccountBinding, CredentialGeneration, CredentialStatus};
use crate::exchange::family::Client;
use crate::routes::custodied::Remote;

const NOTICE: &str = "xai.grok.compat.notice.2026-07-31.r1";
const KILL: &str = "xai.grok.compat.kill.2026-07-31.r1";
/// The login's wire identity: its subject, selection epoch and authority id.
pub(super) const SUBJECT: &str = "grok_subject";
pub(super) const SELECTION: &str = "grok_selection_epoch";
pub(super) const AUTHORITY: &str = "grok_authority_id";

/// The credential-free facts of the built-in `SuperGrok` integration.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct XaiSubscriptionIntegrationProfile;

impl XaiSubscriptionIntegrationProfile {
    #[must_use]
    pub const fn id(self) -> &'static str {
        PROFILE
    }
    #[must_use]
    pub const fn source_revision(self) -> &'static str {
        SOURCE
    }
    #[must_use]
    pub const fn official_model_source_revision(self) -> &'static str {
        OFFICIAL
    }
    #[must_use]
    pub const fn reviewed_at(self) -> u64 {
        REVIEWED_UNIX
    }
    #[must_use]
    pub const fn review_due_at(self) -> u64 {
        SPEC.review_due_unix
    }
    #[must_use]
    pub const fn notice_revision(self) -> &'static str {
        NOTICE
    }
    #[must_use]
    pub const fn kill_switch_revision(self) -> &'static str {
        KILL
    }
    #[must_use]
    pub const fn is_killed(self) -> bool {
        false
    }
}

/// A deliberate acceptance of exactly the pinned revisions.
#[derive(Clone, Copy, Debug)]
pub struct XaiCompatibilityAcceptance(u64);

impl XaiCompatibilityAcceptance {
    /// Accepts exactly every pinned profile, source, notice and kill revision.
    ///
    /// # Errors
    /// Refuses any other revision. The time is checked when the acceptance
    /// is used.
    pub fn accept_exact(
        profile: &str,
        source: &str,
        official: &str,
        notice: &str,
        kill: &str,
        at: Timestamp,
    ) -> Result<Self, Error> {
        if (profile, source, official, notice, kill) != (PROFILE, SOURCE, OFFICIAL, NOTICE, KILL) {
            return Err(Error::CompatibilityNotAccepted);
        }
        Ok(Self(at.seconds()))
    }

    fn check(self, clock: &dyn Clock) -> Result<(), Error> {
        if XaiSubscriptionIntegrationProfile.is_killed() || self.0 > clock.now().seconds() {
            return Err(Error::CompatibilityInactive);
        }
        Ok(())
    }
}

/// Credential-free selected-slot state.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct XaiSubscriptionStatus {
    generation: CredentialGeneration,
    status: CredentialStatus,
    account: AccountBinding,
}

impl XaiSubscriptionStatus {
    #[must_use]
    pub const fn generation(&self) -> CredentialGeneration {
        self.generation
    }
    #[must_use]
    pub const fn status(&self) -> CredentialStatus {
        self.status
    }
    #[must_use]
    pub const fn account_binding(&self) -> &AccountBinding {
        &self.account
    }

    /// The status `facts` show; `None` when signed out.
    fn of(facts: &AccountFacts) -> Result<Option<Self>, Error> {
        if facts.status == CustodyStatus::SignedOut {
            return Ok(None);
        }
        let status =
            login::credential_status(facts.status).ok_or(Error::of_status(facts.status))?;
        let account = facts
            .wire_identity
            .get(SUBJECT)
            .and_then(|subject| AccountBinding::new(subject).ok())
            .or_else(|| login::opaque_binding(facts.account_binding?))
            .ok_or(Error::NotReady)?;
        Ok(Some(Self {
            generation: facts.generation.ok_or(Error::NotReady)?,
            status,
            account,
        }))
    }
}

/// The offline lifecycle of the selected slot.
pub type XaiOfflineCredentialStatus = crate::auth::OfflineCredentialLifecycle;

/// The manager of one selected `SuperGrok` login, held locally or by a
/// credential custodian.
pub struct XaiNativeAuthManager {
    pub(super) slot: CustodySlot,
    pub(super) clock: Arc<dyn Clock>,
    pub(super) client: Client,
    pub(super) gate: Option<Arc<dyn SubscriptionRequestGate>>,
    pub(super) retries: bool,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
    #[cfg(target_arch = "wasm32")]
    pub(super) transport: crate::transport::RouteTransport,
    #[cfg(not(target_arch = "wasm32"))]
    local: Option<native::Local>,
    remote: Option<Arc<Remote>>,
    pub(super) read: Mutex<Option<Read>>,
}

impl XaiNativeAuthManager {
    fn with_custody(
        slot: CustodySlot,
        clock: Arc<dyn Clock>,
        client: Client,
        remote: Option<Arc<Remote>>,
    ) -> Self {
        Self {
            slot,
            clock,
            client,
            gate: None,
            retries: true,
            #[cfg(not(target_arch = "wasm32"))]
            observer: None,
            #[cfg(target_arch = "wasm32")]
            transport: crate::transport::RouteTransport::direct(),
            #[cfg(not(target_arch = "wasm32"))]
            local: None,
            remote,
            read: Mutex::new(None),
        }
    }

    async fn open_custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: &XaiCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        acceptance.check(clock.as_ref())?;
        if slot.kind() != "grok" {
            return Err(Error::NotLoggedIn);
        }
        let account = login::CustodiedAccount::open(custodian, slot.clone()).await?;
        let remote = Arc::new(Remote {
            account,
            clock: clock.clone(),
            provider: &crate::oauth::grok::Grok,
        });
        Ok(Self::with_custody(slot, clock, client, Some(remote)))
    }

    /// Opens the login a credential custodian holds for `slot`; `client` is
    /// the route's client, relayed through the custodian's gateway.
    ///
    /// # Errors
    /// Refuses an inactive acceptance and an unreadable custodian.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: XaiCompatibilityAcceptance,
    ) -> Result<Self, Error> {
        let clock = Arc::new(plakous_model::SystemClock);
        Self::open_custodied(custodian, slot, client, &acceptance, clock).await
    }

    /// Opens the login a credential custodian holds for `slot` on a hosted
    /// line, relaying through `transport` and reading time from `clock`.
    ///
    /// # Errors
    /// As the native opener, and for a transport that is not a gateway's.
    #[cfg(target_arch = "wasm32")]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        transport: &crate::transport::RouteTransport,
        acceptance: XaiCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, Error> {
        let client = Client::relayed_route(transport, crate::transport::Limits::default())
            .ok_or(Error::Custodied)?;
        let mut manager = Self::open_custodied(custodian, slot, client, &acceptance, clock).await?;
        manager.transport = transport.clone();
        Ok(manager)
    }

    /// The custodian every read and dispatch goes through.
    pub(super) fn custodian(&self) -> Result<Arc<dyn CredentialCustodian>, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(local) = &self.local {
            return Ok(Arc::new(crate::oauth::OAuthCustodian::new(
                local.core.clone(),
            )));
        }
        Ok(self.remote.clone().ok_or(Error::NotLoggedIn)?)
    }

    /// The login's facts, read fresh.
    pub(super) async fn observe(&self) -> Result<AccountFacts, Error> {
        if let Some(remote) = &self.remote {
            return Ok(remote.account.observe().await?);
        }
        Ok(self.custodian()?.facts(&self.slot).await?)
    }

    /// Meters inference and catalog requests with `gate`.
    ///
    /// # Errors
    /// Never; kept for the facade.
    pub fn with_subscription_request_gate(
        mut self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Self, Error> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(local) = &mut self.local {
            local.core_mut()?.set_gate(gate.clone());
        }
        self.gate = Some(gate);
        Ok(self)
    }

    /// Limits a catalog read to one physical request.
    ///
    /// # Errors
    /// Never; kept for the facade.
    pub fn without_catalog_retries(mut self) -> Result<Self, Error> {
        self.retries = false;
        Ok(self)
    }

    /// The current credential-free status.
    ///
    /// # Errors
    /// Refuses unsafe storage and a stored login this build cannot use.
    pub fn status(&self) -> Result<Option<XaiSubscriptionStatus>, Error> {
        if let Some(remote) = &self.remote {
            return XaiSubscriptionStatus::of(&remote.account.facts());
        }
        #[cfg(target_arch = "wasm32")]
        return Err(Error::Custodied);
        #[cfg(not(target_arch = "wasm32"))]
        native::status(&self.local()?.store)
    }

    /// Refreshes the login when its access token is due.
    ///
    /// # Errors
    /// Refuses a login that is not usable and a failed refresh.
    pub async fn refresh_if_needed(&self) -> Result<(), Error> {
        let custodian = self.custodian()?;
        let facts = custodian.facts(&self.slot).await?;
        let expected = facts
            .expected_fence()
            .ok_or(Error::of_status(facts.status))?;
        custodian
            .refresh(&self.slot, RefreshRequest::IfDue { expected })
            .await?;
        Ok(())
    }

    /// Claims one refresh regardless of the stored expiry.
    ///
    /// # Errors
    /// As [`Self::refresh_if_needed`].
    pub async fn refresh_now(&self) -> Result<(), Error> {
        self.custodian()?
            .refresh(&self.slot, RefreshRequest::Operator)
            .await?;
        Ok(())
    }

    /// The stored access token's expiry, in Unix seconds.
    ///
    /// # Errors
    /// Refuses a login without a usable stored token.
    pub fn access_expires_at(&self) -> Result<u64, Error> {
        if let Some(remote) = &self.remote {
            return login::access_expires_at(&remote.account.facts()).ok_or(Error::NotReady);
        }
        #[cfg(target_arch = "wasm32")]
        return Err(Error::Custodied);
        #[cfg(not(target_arch = "wasm32"))]
        native::access_expires_at(&self.local()?.store)
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub use native::{XaiOfflineSelectedSlot, XaiRemoteBrowserLogin};

#[cfg(not(target_arch = "wasm32"))]
mod native {
    use std::path::PathBuf;
    use std::sync::Arc;

    use plakous_model::{
        Digest, DigestDomain, SubscriptionUsageCredentialState, SubscriptionUsageRead,
        SubscriptionUsageUnavailable,
    };

    use super::{
        Client, CredentialStatus, Error, PROFILE, XaiCompatibilityAcceptance, XaiNativeAuthManager,
        XaiOfflineCredentialStatus, XaiSubscriptionIntegrationProfile, XaiSubscriptionStatus,
    };
    use crate::auth::custody::{
        AccountFacts, CredentialFields, CustodyError, CustodySlot, CustodyStatus, ExpectedFence,
        IdentityDigest, RefreshRequest, local,
    };
    use crate::auth::oauth_orchestrator::CredentialRefreshObserver;
    use crate::auth::{
        CredentialFence, CredentialSlotId, LoginReplacement, PrivateCredentialStore as Store,
        PrivateStoreError, ReadyCredentialLease, SubscriptionIntegrationProfileId,
    };
    use crate::oauth::{Login, OAuthCore, OAuthError, OAuthProvider, grok::Grok, pkce::Attempt};

    pub(super) struct Local {
        pub(super) core: Arc<OAuthCore>,
        pub(super) store: Store,
    }

    impl Local {
        pub(super) fn core_mut(&mut self) -> Result<&mut OAuthCore, Error> {
            Arc::get_mut(&mut self.core).ok_or(Error::Request)
        }
    }

    fn open(path: PathBuf, slot: CredentialSlotId) -> Result<Store, Error> {
        let profile = SubscriptionIntegrationProfileId::new(PROFILE).map_err(|_| Error::Request)?;
        Ok(Store::open_slot(path, profile, slot)?)
    }

    /// Refuses a payload a newer build wrote, and a Ready one this build
    /// cannot read.
    fn check_payload(store: &Store, ready: bool) -> Result<(), Error> {
        match store.inspect_payload(|p| Grok.decode_payload(p.expose_secret()).err())? {
            Some(Some(OAuthError::Newer)) => Err(Error::StoredCredentialWrittenByNewerBuild),
            Some(Some(_)) if ready => Err(Error::StoredCredentialFormatRetired),
            _ => Ok(()),
        }
    }

    pub(super) fn status(store: &Store) -> Result<Option<XaiSubscriptionStatus>, Error> {
        let Some(fence) = store.load()? else {
            return Ok(None);
        };
        check_payload(store, fence.status() == CredentialStatus::Ready)?;
        Ok(Some(XaiSubscriptionStatus {
            generation: fence.generation(),
            status: fence.status(),
            account: fence.account_binding().clone(),
        }))
    }

    pub(super) fn access_expires_at(store: &Store) -> Result<u64, Error> {
        store
            .inspect_payload(|p| {
                Grok.decode_payload(p.expose_secret())
                    .map(|(tokens, _)| tokens.access_expires_at_unix)
                    .map_err(|_| Error::StoredCredentialFormatRetired)
            })?
            .ok_or(Error::NotLoggedIn)?
    }

    /// The selected slot without network, consent or a client: status,
    /// local logout and the upstream account digest.
    pub struct XaiOfflineSelectedSlot(Store);

    impl XaiOfflineSelectedSlot {
        /// Opens exactly the application's private slot.
        ///
        /// # Errors
        /// Refuses an unsafe path or slot.
        pub fn open_explicit(
            path: impl Into<PathBuf>,
            slot: CredentialSlotId,
        ) -> Result<Self, Error> {
            open(path.into(), slot).map(Self)
        }

        /// The credential-free lifecycle.
        ///
        /// # Errors
        /// Refuses unsafe storage and a Ready login this build cannot read.
        pub fn status(&self) -> Result<XaiOfflineCredentialStatus, Error> {
            let checked = match self.0.load() {
                Ok(Some(fence)) => {
                    check_payload(&self.0, fence.status() == CredentialStatus::Ready)
                }
                Ok(None) => Ok(()),
                Err(error) => Err(error.into()),
            };
            match checked.and_then(|()| Ok(self.0.offline_lifecycle()?)) {
                Err(
                    Error::StoredCredentialWrittenByNewerBuild
                    | Error::Store(PrivateStoreError::WrittenByNewerBuild),
                ) => Ok(XaiOfflineCredentialStatus::WrittenByNewerBuild),
                status => status,
            }
        }

        /// Writes a local revoked tombstone without network I/O.
        ///
        /// # Errors
        /// Refuses a stale mutation or unsafe storage.
        pub fn logout_local(&self) -> Result<XaiOfflineCredentialStatus, Error> {
            Ok(self.0.logout_local()?)
        }

        /// The digest of the Ready login's upstream account; `None` when
        /// there is no Ready login to read.
        ///
        /// # Errors
        /// Refuses unsafe storage or a payload for another account.
        pub fn upstream_account_fingerprint(&self) -> Result<Option<Digest>, Error> {
            let Some(fence) = self.0.load()? else {
                return Ok(None);
            };
            if fence.status() != CredentialStatus::Ready {
                return Ok(None);
            }
            let Some(lease) = self.0.try_acquire_ready(&fence)? else {
                return Ok(None);
            };
            let (_, id) = Grok
                .decode_payload(lease.payload().expose_secret())
                .map_err(|_| Error::InvalidStoredCredential)?;
            if id.account != fence.account_binding().as_str() {
                return Err(Error::AccountChanged);
            }
            Digest::sha256(
                DigestDomain::ModelBinding,
                1,
                &[
                    b"plak.native-upstream-account.v1",
                    b"grok",
                    id.account.as_bytes(),
                ],
            )
            .map(Some)
            .map_err(|_| Error::InvalidStoredCredential)
        }
    }

    /// One paste login: the authorization URL, its PKCE and state, and the
    /// slot baseline it replaces.
    pub struct XaiRemoteBrowserLogin {
        attempt: Attempt,
        login: Login,
        url: String,
        replacement: LoginReplacement,
    }

    fn paste_error(error: &OAuthError) -> Error {
        match error {
            OAuthError::Expired => Error::LoginExpired,
            OAuthError::Refused { .. } => Error::AuthorizationDenied,
            _ => Error::InvalidCallback,
        }
    }

    impl XaiRemoteBrowserLogin {
        /// The exact authorization URL to open.
        #[must_use]
        pub fn authorization_url(&self) -> &str {
            &self.url
        }

        /// Which signed-in account this login may replace.
        pub fn set_replacement(&mut self, replacement: LoginReplacement) {
            self.replacement = replacement;
        }

        /// Checks a paste without consuming the attempt.
        ///
        /// # Errors
        /// Refuses an expired attempt, a foreign callback or a denial.
        pub fn validate_authorization_input(&self, input: &str) -> Result<(), Error> {
            self.attempt.check(input).map_err(|e| paste_error(&e))
        }

        /// Exchanges the pasted code or redirect URL and stores the login.
        ///
        /// # Errors
        /// Refuses the paste, and fails closed on the exchange, the account
        /// or the store.
        pub async fn complete(self, input: &str) -> Result<XaiSubscriptionStatus, Error> {
            let authorization = self.attempt.pasted(input).map_err(|e| paste_error(&e))?;
            let facts = self
                .login
                .complete(authorization, self.replacement)
                .await
                .map_err(|error| match error {
                    CustodyError::Unavailable => Error::LoginTokenExchange,
                    CustodyError::Store | CustodyError::Busy { .. } => Error::LoginPersistence,
                    CustodyError::UnknownAccount => Error::InvalidCallback,
                    _ => Error::LoginAccountVerification,
                })?;
            XaiSubscriptionStatus::of(&facts)?.ok_or(Error::LoginPersistence)
        }
    }

    impl XaiNativeAuthManager {
        /// Opens one explicit private slot.
        ///
        /// # Errors
        /// Refuses an inactive acceptance or an unsafe store path.
        pub fn open_selected_slot(
            path: impl Into<PathBuf>,
            id: CredentialSlotId,
            client: Client,
            acceptance: XaiCompatibilityAcceptance,
        ) -> Result<Self, Error> {
            let clock = Arc::new(plakous_model::SystemClock);
            acceptance.check(clock.as_ref())?;
            let slot = CustodySlot::new(
                id.as_str()
                    .strip_prefix("named-")
                    .map_or_else(|| "grok".into(), |name| format!("grok/{name}")),
            )
            .map_err(|_| Error::NotLoggedIn)?;
            let store = open(path.into(), id)?;
            let core = OAuthCore::new(slot.clone(), store.clone(), client.clone())
                .map_err(|_| Error::Request)?;
            let mut manager = Self::with_custody(slot, clock, client, None);
            manager.local = Some(Local {
                core: Arc::new(core),
                store,
            });
            Ok(manager)
        }

        pub(super) fn local(&self) -> Result<&Local, Error> {
            self.local.as_ref().ok_or(Error::Custodied)
        }

        /// Scopes the credential authority to a source.
        ///
        /// # Errors
        /// Refuses a manager already shared.
        pub fn with_credential_source_scope(mut self, scope: String) -> Result<Self, Error> {
            if let Some(mut local) = self.local.take() {
                let core = Arc::try_unwrap(local.core).map_err(|_| Error::Request)?;
                local.core = Arc::new(core.with_source_scope(scope));
                self.local = Some(local);
            }
            Ok(self)
        }

        /// Observes claimed refreshes.
        ///
        /// # Errors
        /// Refuses a manager already shared.
        pub fn with_credential_refresh_observer(
            mut self,
            observer: Arc<dyn CredentialRefreshObserver>,
        ) -> Result<Self, Error> {
            if let Some(local) = &mut self.local {
                local.core_mut()?.set_observer(observer);
            }
            Ok(self)
        }

        /// Observes catalog requests only.
        ///
        /// # Errors
        /// Never; kept for the facade.
        pub fn with_catalog_observer(
            mut self,
            observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
        ) -> Result<Self, Error> {
            self.observer = observer;
            Ok(self)
        }

        /// One read-only billing read. It never refreshes: an expired token
        /// reads as `RefreshRequired`.
        pub async fn subscription_usage(&self) -> SubscriptionUsageRead {
            let unavailable = |reason| SubscriptionUsageRead::Unavailable {
                observed_at: self.clock.now(),
                reason,
            };
            let Ok(custodian) = self.custodian() else {
                return unavailable(SubscriptionUsageUnavailable::LocalState);
            };
            if let Ok(facts) = custodian.facts(&self.slot).await
                && matches!(
                    facts.status,
                    CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged
                )
            {
                return unavailable(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::LoginRequired,
                ));
            }
            crate::oauth::usage::subscription_usage(&self.client, custodian.as_ref(), &self.slot)
                .await
        }

        /// Revokes the selected login at the provider.
        ///
        /// # Errors
        /// Refuses a custodied login and a login that is not usable.
        pub async fn revoke(&self) -> Result<(), Error> {
            let core = &self.local()?.core;
            let facts = core.facts(&self.slot).await?;
            let expected = facts
                .expected_fence()
                .ok_or(Error::of_status(facts.status))?;
            core.revoke(&self.slot, &expected).await?;
            Ok(())
        }

        /// Starts a paste login; `SuperGrok` always presents a paste code.
        ///
        /// # Errors
        /// Refuses a custodied login, a newer stored login and a failed
        /// discovery.
        pub async fn begin_remote_browser_login(&self) -> Result<XaiRemoteBrowserLogin, Error> {
            let login = self.local()?.core.begin_login().await?;
            let attempt = Attempt::paste(&Grok).map_err(|_| Error::RandomnessUnavailable)?;
            Ok(XaiRemoteBrowserLogin {
                url: attempt.authorization_url().expose_secret().to_owned(),
                attempt,
                login,
                replacement: LoginReplacement::AnyAccount,
            })
        }
    }

    impl local::LocalCustody for XaiNativeAuthManager {
        async fn snapshot_once(&self, slot: &CustodySlot) -> Result<local::Snapshot, CustodyError> {
            self.local
                .as_ref()
                .ok_or(CustodyError::UnknownAccount)?
                .core
                .snapshot(slot)
                .await
        }
        fn profile_active(&self) -> bool {
            !XaiSubscriptionIntegrationProfile.is_killed()
        }
        fn lease_source(&self) -> Option<local::LeaseSource<'_>> {
            self.local
                .as_ref()
                .map(|l| local::LeaseSource::new(&l.store))
        }
        fn fields_from_lease(
            lease: &ReadyCredentialLease,
        ) -> Result<CredentialFields, CustodyError> {
            let (tokens, id) = Grok
                .decode_payload(lease.payload().expose_secret())
                .map_err(|_| CustodyError::Store)?;
            if id.account != lease.fence().account_binding().as_str() {
                return Err(CustodyError::AccountChanged);
            }
            Ok(Grok.fields(&tokens, &id))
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
