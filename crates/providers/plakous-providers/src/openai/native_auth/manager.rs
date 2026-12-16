//! The credential manager for one explicit Codex selected-account slot.

use super::custodied::CustodiedLogin;
use super::{
    AUTH_REQUEST_CAP, AccountBinding, Arc, AsyncMutex, AuthSingleFlight, Client, Clock,
    CodexCompatibilityAcceptance, CodexCredentialStatus, CodexSubscriptionIntegrationProfile,
    CredentialFence, CredentialRefreshObserver, CredentialStatus, Digest, DigestDomain, HeaderMap,
    HeaderName, HeaderValue, Instant, Method, Mutex, NativeCodexAuthError,
    NativeCodexCatalogWitness, OPENAI_CODEX_COMPATIBILITY_PROFILE_ID, PROFILE_KILLED,
    ProfileEndpoints, ResolvedModelDescriptor, SelectedAccount, SubscriptionRequestGate,
    SubscriptionUsageCredentialState as State, SubscriptionUsageRead,
    SubscriptionUsageUnavailable as Reason, SystemClock, Timestamp, execute_bounded, fmt,
    require_json_media_type, usage_credential_refusal, user_agent, validate_profile,
    validate_profile_policy_at,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{
    AuthProfileId, CredentialSlotId, JwksCache, JwksResolvePolicy, MAX_JWKS_NEGATIVE_KEYS, Path,
    PathBuf, PrivateCredentialStore, PrivateStoreError, RsaJwk, local_credential_status,
    parse_stored,
};
use crate::auth::custody::{CredentialCustodian, CustodySlot};
use crate::auth::native_auth::oauth::{OAuthDialect, UsageReply, UsageRequest};

/// Plak-owned credential manager for one explicit selected-account slot.
pub struct CodexSubscriptionCredentialManager {
    pub(super) clock: Arc<dyn Clock>,
    /// The private slot under local custody; `None` when a custodian holds
    /// the login.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) store: Option<Arc<PrivateCredentialStore>>,
    pub(super) custodied: Option<Arc<CustodiedLogin>>,
    pub(super) client: Client,
    pub(super) endpoints: ProfileEndpoints,
    pub(super) acceptance: CodexCompatibilityAcceptance,
    pub(super) selected: Mutex<SelectedAccount>,
    pub(super) lifecycle: AsyncMutex<()>,
    pub(super) flights: AuthSingleFlight,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) jwks: JwksCache<RsaJwk>,
    pub(super) authority_binding: Digest,
    pub(super) request_gate: Option<Arc<dyn SubscriptionRequestGate>>,
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) refresh_observer: Option<Arc<dyn CredentialRefreshObserver>>,
}

impl CodexSubscriptionCredentialManager {
    #[cfg(not(target_arch = "wasm32"))]
    /// Opens one application-selected private slot. No ambient path, home,
    /// environment, external login, or process credential is consulted.
    ///
    /// # Errors
    ///
    /// Rejects a relative/unsafe path, profile drift, kill switch, or
    /// malformed existing record.
    pub fn new(
        slot_path: impl Into<PathBuf>,
        slot: CredentialSlotId,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
    ) -> Result<Self, NativeCodexAuthError> {
        Self::new_with_endpoints(
            &slot_path.into(),
            slot,
            client,
            acceptance,
            ProfileEndpoints::production(),
            Arc::new(SystemClock),
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[cfg(any(test, feature = "openai-test-support"))]
    #[doc(hidden)]
    pub fn new_with_clock(
        slot_path: impl Into<PathBuf>,
        slot: CredentialSlotId,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, NativeCodexAuthError> {
        Self::new_with_endpoints(
            &slot_path.into(),
            slot,
            client,
            acceptance,
            ProfileEndpoints::production(),
            clock,
        )
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn new_with_endpoints(
        slot_path: &Path,
        slot: CredentialSlotId,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
        endpoints: ProfileEndpoints,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, NativeCodexAuthError> {
        validate_profile_policy_at(
            acceptance.accepted_at,
            clock.now().seconds(),
            PROFILE_KILLED,
        )?;
        let auth_profile = AuthProfileId::new(OPENAI_CODEX_COMPATIBILITY_PROFILE_ID)
            .map_err(|_| NativeCodexAuthError::Validation)?;
        let store = Arc::new(
            PrivateCredentialStore::open_slot(slot_path, auth_profile, slot)
                .map_err(|_| NativeCodexAuthError::Store)?,
        );
        let existing = store.load().map_err(|error| match error {
            PrivateStoreError::WrittenByNewerBuild => NativeCodexAuthError::WrittenByNewerBuild,
            PrivateStoreError::ForeignProfile => NativeCodexAuthError::ProfileChanged,
            _ => NativeCodexAuthError::Store,
        })?;
        let selected = SelectedAccount {
            binding: existing
                .as_ref()
                .map(|fence| fence.account_binding().clone()),
        };
        // Profile and slot only. The store path is custody location, not
        // session identity: the same login moved to another path binds the
        // same digest. The provider account stays the account binding.
        let authority_binding = Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"plak-native-codex-authority-v2",
                OPENAI_CODEX_COMPATIBILITY_PROFILE_ID.as_bytes(),
                store.slot_id().as_str().as_bytes(),
            ],
        )
        .map_err(|_| NativeCodexAuthError::Validation)?;
        Ok(Self {
            store: Some(store),
            custodied: None,
            client,
            endpoints,
            clock,
            acceptance,
            selected: Mutex::new(selected),
            lifecycle: AsyncMutex::new(()),
            flights: AuthSingleFlight::new(),
            jwks: JwksCache::new(JwksResolvePolicy::codex(), MAX_JWKS_NEGATIVE_KEYS),
            authority_binding,
            request_gate: None,
            refresh_observer: None,
        })
    }

    /// Opens the login a credential custodian holds for `slot`: facts,
    /// fields and refresh are the custodian's, and no local slot is opened.
    /// `client` is the route's client (relayed through a gateway).
    ///
    /// # Errors
    ///
    /// Rejects profile drift, expiry or kill switch, and a login the
    /// custodian reports without an account identity.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
    ) -> Result<Self, NativeCodexAuthError> {
        Self::custodied_with_clock(custodian, slot, client, acceptance, Arc::new(SystemClock)).await
    }

    /// Opens the login a credential custodian holds for `slot` on a hosted
    /// line: usage reads relay through `transport` (a credential gateway's),
    /// whose custodian fills the credential fields; time is read from
    /// `clock`. Login, refresh and JWKS verification stay with the custodian.
    ///
    /// # Errors
    ///
    /// As the native constructor, and `Unavailable` for a transport that is
    /// not a gateway's.
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn custodied(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        transport: &crate::transport::RouteTransport,
        acceptance: CodexCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, NativeCodexAuthError> {
        let client = Client::relayed_route(transport, crate::transport::Limits::default())
            .ok_or(NativeCodexAuthError::Unavailable)?;
        Self::custodied_with_clock(custodian, slot, client, acceptance, clock).await
    }

    /// [`Self::custodied`] with an explicit clock.
    ///
    /// # Errors
    ///
    /// As [`Self::custodied`].
    pub async fn custodied_with_clock(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        client: Client,
        acceptance: CodexCompatibilityAcceptance,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, NativeCodexAuthError> {
        validate_profile_policy_at(
            acceptance.accepted_at,
            clock.now().seconds(),
            PROFILE_KILLED,
        )?;
        let login = CustodiedLogin::open(custodian, slot).await?;
        Ok(Self {
            #[cfg(not(target_arch = "wasm32"))]
            store: None,
            selected: Mutex::new(SelectedAccount {
                binding: Some(login.binding.clone()),
            }),
            authority_binding: login.authority,
            custodied: Some(Arc::new(login)),
            client,
            endpoints: ProfileEndpoints::production(),
            clock,
            acceptance,
            lifecycle: AsyncMutex::new(()),
            flights: AuthSingleFlight::new(),
            #[cfg(not(target_arch = "wasm32"))]
            jwks: JwksCache::new(JwksResolvePolicy::codex(), MAX_JWKS_NEGATIVE_KEYS),
            request_gate: None,
            #[cfg(not(target_arch = "wasm32"))]
            refresh_observer: None,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The private slot, under local custody.
    pub(super) fn store(&self) -> Result<&Arc<PrivateCredentialStore>, NativeCodexAuthError> {
        self.store.as_ref().ok_or(NativeCodexAuthError::Unavailable)
    }

    /// Binds callbacks on an ephemeral port and optionally serves test catalogs
    /// at an explicit fixture origin. Never enabled by production edges.
    #[cfg(feature = "openai-test-support")]
    #[doc(hidden)]
    #[must_use]
    pub fn with_fixture_endpoints_for_tests(
        mut self,
        catalog_origin: Option<crate::openai::EndpointOrigin>,
    ) -> Self {
        self.endpoints.loopback_ports = &[0];
        if let Some(origin) = catalog_origin {
            self.endpoints.chatgpt_origin = origin;
        }
        self
    }

    /// Attaches the classified physical-request gate required for inference.
    ///
    /// Leaving the gate absent keeps maintenance and catalog workflows usable,
    /// but every physical subscription inference dispatch fails closed.
    #[must_use]
    pub fn with_subscription_request_gate(
        mut self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Self {
        self.request_gate = Some(gate);
        self
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Attaches a content-free claimed-refresh observer (product telemetry).
    #[must_use]
    pub fn with_credential_refresh_observer(
        mut self,
        observer: Arc<dyn CredentialRefreshObserver>,
    ) -> Self {
        self.refresh_observer = Some(observer);
        self
    }

    /// Returns immutable credential-free profile facts.
    #[must_use]
    pub const fn profile(&self) -> CodexSubscriptionIntegrationProfile {
        CodexSubscriptionIntegrationProfile
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Returns the exact explicit slot path selected by the application,
    /// under local custody.
    #[must_use]
    pub fn slot_path(&self) -> Option<&Path> {
        self.store.as_deref().map(PrivateCredentialStore::path)
    }

    /// Returns credential-free lifecycle status.
    ///
    /// # Errors
    ///
    /// Fails closed on unsafe or malformed storage.
    pub fn status(&self) -> Result<CodexCredentialStatus, NativeCodexAuthError> {
        if let Some(login) = &self.custodied {
            return Ok(login.last_status());
        }
        #[cfg(target_arch = "wasm32")]
        return Err(NativeCodexAuthError::Unavailable);
        #[cfg(not(target_arch = "wasm32"))]
        local_credential_status(self.store()?)
    }

    /// Stored access-token expiry (Unix seconds) of the Ready credential.
    ///
    /// # Errors
    ///
    /// Fails for a missing, non-Ready, or unreadable record.
    pub fn access_expires_at(&self) -> Result<u64, NativeCodexAuthError> {
        if let Some(login) = &self.custodied {
            return login.last_access_expires_at();
        }
        #[cfg(target_arch = "wasm32")]
        return Err(NativeCodexAuthError::Unavailable);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self.store()?;
            let fence = store
                .load()
                .map_err(|_| NativeCodexAuthError::Store)?
                .ok_or(NativeCodexAuthError::Unavailable)?;
            let lease = store
                .acquire_ready(&fence)
                .map_err(|_| NativeCodexAuthError::Unavailable)?;
            Ok(parse_stored(lease.payload())?.access_expires_at)
        }
    }

    /// Performs exactly one read-only Codex subscription usage request.
    ///
    /// This control-plane observation does not acquire an inference permit,
    /// dispatch a model request, retry, redirect, or fall back to another auth
    /// route. The selected Ready generation remains leased through the complete
    /// bounded response and is rechecked before the snapshot is returned.
    ///
    /// It never starts a refresh: Codex refresh tokens rotate, so a claimed
    /// refresh dropped mid-exchange (the hosted usage read is bounded by a
    /// timeout) would leave a durable Unknown fence that only a new login
    /// clears. An expired access token is reported as `RefreshRequired`
    /// without network I/O; the next turn refreshes it.
    pub async fn subscription_usage(&self) -> SubscriptionUsageRead {
        self.read_usage().await
    }

    async fn custodied_usage(&self, login: &CustodiedLogin) -> Result<UsageRequest, Reason> {
        let ready = login.ready().await.map_err(|error| match error {
            NativeCodexAuthError::Transport(cause) => Reason::Transport(cause),
            NativeCodexAuthError::WrittenByNewerBuild => {
                Reason::CredentialState(State::WrittenByNewerBuild)
            }
            NativeCodexAuthError::LoginRequired | NativeCodexAuthError::ProfileChanged => {
                Reason::CredentialState(State::LoginRequired)
            }
            _ => login
                .last_fence()
                .ok()
                .and_then(|fence| usage_credential_refusal(fence.status()))
                .unwrap_or(Reason::NotConnected),
        })?;
        let now = self.check_expiry(ready.access_expires_at)?;
        if self.selected_account().as_ref() != Ok(ready.fence.account_binding()) {
            return Err(Reason::AccountChanged);
        }
        let (authorization, account) = login
            .fields(&ready.expected)
            .await
            .map_err(|_| Reason::AccountChanged)?;
        Ok(UsageRequest::custodied(
            usage_headers(authorization, account),
            now,
        ))
    }
}

fn usage_headers(authorization: HeaderValue, account: HeaderValue) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("accept"),
        HeaderValue::from_static("application/json"),
    );
    headers.insert(HeaderName::from_static("authorization"), authorization);
    headers.insert(HeaderName::from_static("chatgpt-account-id"), account);
    headers.insert(
        HeaderName::from_static("user-agent"),
        HeaderValue::from_static(user_agent()),
    );
    headers
}

impl OAuthDialect for CodexSubscriptionCredentialManager {
    #[cfg(not(target_arch = "wasm32"))]
    type LoginError = NativeCodexAuthError;
    type Supplement = ();

    #[cfg(not(target_arch = "wasm32"))]
    fn generation_error(_: crate::auth::CredentialValueError) -> Self::LoginError {
        NativeCodexAuthError::LoginPersistence
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn persistence_error(error: PrivateStoreError) -> Self::LoginError {
        match error {
            PrivateStoreError::AccountReplacementRefused => {
                NativeCodexAuthError::AccountReplacementRefused
            }
            _ => NativeCodexAuthError::LoginPersistence,
        }
    }

    fn usage_now(&self) -> Option<u64> {
        Some(self.clock.now().seconds())
    }

    fn admit_usage(&self) -> Result<impl Send + '_, Reason> {
        self.validate_profile_admission()
            .map_err(|_| Reason::Unqualified)?;
        #[cfg(target_arch = "wasm32")]
        return Ok(());
        #[cfg(not(target_arch = "wasm32"))]
        {
            if self.custodied.is_some() {
                return Ok(None);
            }
            self.lifecycle
                .try_lock()
                .map(Some)
                .map_err(|_| Reason::Busy)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn selected_for_usage(&self, account: &AccountBinding) -> bool {
        self.selected_account().as_ref() == Ok(account)
    }

    async fn prepare_usage(&self) -> Result<UsageRequest, Reason> {
        if let Some(login) = &self.custodied {
            return self.custodied_usage(login).await;
        }
        #[cfg(target_arch = "wasm32")]
        return Err(Reason::NotConnected);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self.store().map_err(|_| Reason::LocalState)?;
            let lease = crate::auth::native_auth::usage_lease(store).await?;
            let credential = parse_stored(lease.payload()).map_err(|error| match error {
                NativeCodexAuthError::WrittenByNewerBuild => {
                    Reason::CredentialState(State::WrittenByNewerBuild)
                }
                _ => Reason::CredentialState(State::LoginRequired),
            })?;
            self.local_account_usage(
                lease,
                credential.access_expires_at,
                &credential.account_id,
                &credential.access_token,
                usage_headers,
            )
        }
    }

    async fn send_usage(
        &self,
        headers: HeaderMap,
        started: Instant,
    ) -> Result<(UsageReply, Self::Supplement), Reason> {
        let reply = execute_bounded(
            &self.client,
            &self.endpoints.chatgpt_origin,
            Method::GET,
            crate::openai::subscription_usage::CODEX_SUBSCRIPTION_USAGE_PATH,
            headers,
            Vec::new(),
            started + AUTH_REQUEST_CAP,
        )
        .await
        .map_err(|error| match error {
            NativeCodexAuthError::Transport(cause) => Reason::Transport(cause),
            _ => Reason::Transport(None),
        })?;
        Ok((
            (
                reply.status,
                require_json_media_type(&reply).is_ok(),
                reply.body,
            ),
            (),
        ))
    }

    fn decode_usage(
        body: &[u8],
        observed_at: Timestamp,
        (): (),
    ) -> Result<plakous_model::SubscriptionUsageSnapshot, Reason> {
        let snapshot = crate::openai::decode_codex_subscription_usage(body, observed_at)
            .map_err(|_| Reason::InvalidResponse)?;
        if snapshot.contains_ended_window() {
            return Err(Reason::Stale);
        }
        Ok(snapshot)
    }
}

impl CodexSubscriptionCredentialManager {
    pub(in crate::openai) fn validate_profile_admission(&self) -> Result<(), NativeCodexAuthError> {
        validate_profile(&self.acceptance, self.clock.now().seconds())
    }

    pub(in crate::openai) fn validate_route_resolution(&self) -> Result<(), NativeCodexAuthError> {
        self.validate_profile_admission()?;
        let _selected = self.selected_account()?;
        Ok(())
    }

    pub(super) fn selected_account(&self) -> Result<AccountBinding, NativeCodexAuthError> {
        self.selected
            .lock()
            .map_err(|_| NativeCodexAuthError::Coordination)?
            .binding
            .clone()
            .ok_or(NativeCodexAuthError::Unavailable)
    }

    pub(super) fn install_selected_account(
        &self,
        account: AccountBinding,
    ) -> Result<(), NativeCodexAuthError> {
        self.selected
            .lock()
            .map_err(|_| NativeCodexAuthError::Coordination)?
            .binding = Some(account);
        Ok(())
    }

    pub(super) fn clear_selected_account(&self) -> Result<(), NativeCodexAuthError> {
        self.selected
            .lock()
            .map_err(|_| NativeCodexAuthError::Coordination)?
            .binding = None;
        Ok(())
    }

    pub(super) fn route_account_digest(&self) -> Digest {
        if let Some(login) = &self.custodied {
            return login.account;
        }
        codex_account_digest(self.selected_account().ok().as_ref())
    }

    pub(super) fn catalog_witness_binding(
        &self,
        descriptor: &ResolvedModelDescriptor,
        credential_fence: &CredentialFence,
        credential_selection_epoch: Digest,
        observed_at: Timestamp,
        expires_at: Timestamp,
        responses_lite: bool,
    ) -> Result<Digest, NativeCodexAuthError> {
        let descriptor_binding = descriptor
            .binding_digest()
            .map_err(|_| NativeCodexAuthError::Catalog)?;
        let account_binding = self.route_account_digest();
        Digest::sha256(
            DigestDomain::ModelBinding,
            1,
            &[
                b"plak-native-codex-catalog-witness",
                self.authority_binding.bytes(),
                account_binding.bytes(),
                OPENAI_CODEX_COMPATIBILITY_PROFILE_ID.as_bytes(),
                credential_selection_epoch.bytes(),
                &credential_fence.generation().get().to_be_bytes(),
                &observed_at.seconds().to_be_bytes(),
                &observed_at.nanoseconds().to_be_bytes(),
                &expires_at.seconds().to_be_bytes(),
                &expires_at.nanoseconds().to_be_bytes(),
                descriptor.requested_model().as_str().as_bytes(),
                descriptor_binding.bytes(),
                &[u8::from(responses_lite)],
            ],
        )
        .map_err(|_| NativeCodexAuthError::Catalog)
    }

    pub(super) fn issue_catalog_witness(
        &self,
        descriptor: &ResolvedModelDescriptor,
        credential_fence: &CredentialFence,
        selection_epoch: Digest,
        observed_at: Timestamp,
        expires_at: Timestamp,
        responses_lite: bool,
    ) -> Result<NativeCodexCatalogWitness, NativeCodexAuthError> {
        if credential_fence.status() != CredentialStatus::Ready
            || credential_fence.profile_id().as_str() != OPENAI_CODEX_COMPATIBILITY_PROFILE_ID
            || credential_fence.account_binding() != &self.selected_account()?
        {
            return Err(NativeCodexAuthError::Catalog);
        }
        Ok(NativeCodexCatalogWitness::new(
            self.catalog_witness_binding(
                descriptor,
                credential_fence,
                selection_epoch,
                observed_at,
                expires_at,
                responses_lite,
            )?,
            credential_fence.clone(),
            selection_epoch,
            observed_at,
            expires_at,
            responses_lite,
        ))
    }
}

/// The account fingerprint a Codex route binds for `account`.
pub(super) fn codex_account_digest(account: Option<&AccountBinding>) -> Digest {
    Digest::sha256(
        DigestDomain::ModelBinding,
        1,
        &[
            b"plak-native-codex-account",
            OPENAI_CODEX_COMPATIBILITY_PROFILE_ID.as_bytes(),
            account.map_or(b"unselected".as_slice(), |value| value.as_str().as_bytes()),
        ],
    )
    .unwrap_or_else(|error| unreachable!("static digest version is valid: {error}"))
}

impl fmt::Debug for CodexSubscriptionCredentialManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CodexSubscriptionCredentialManager")
            .field("profile", &OPENAI_CODEX_COMPATIBILITY_PROFILE_ID)
            .field("slot", &"<explicit private path>")
            .field("credential", &"<redacted>")
            .finish()
    }
}
