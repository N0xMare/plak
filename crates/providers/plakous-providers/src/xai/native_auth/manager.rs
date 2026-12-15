//! The app-owned manager for one explicit xAI selected-account slot.

use super::RefreshForce;
use super::custodied::CustodiedLogin;
use super::{
    Arc, AsyncMutex, AuthEndpoints, CatalogReceiptCore, Client, GrokCodingProfile, LanguageModel,
    ManagerCore, ModelFamilyId, ModelId, Mutex, StandardXaiHttpConfig, SubscriptionRequestGate,
    XAI_GROK_COMPATIBILITY_PROFILE, XAI_RESPONSES_ADAPTER_REVISION, XaiCatalogSnapshot,
    XaiCompatibilityAcceptance, XaiDialect, XaiGrokSubscriptionRoute, XaiLanguageModel, XaiModel,
    XaiModelResolutionEvidence, XaiNativeAuthError, XaiNativeCatalogReceipt, XaiResolvedModel,
    XaiSubscriptionIntegrationProfile, XaiSubscriptionStatus, fmt, is_subscription_coding_model_id,
    native_route_authority, system_unix_seconds, validate_acceptance,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{
    AuthTransportError, BrowserLoginFlow, Bytes, CallbackBinding, CredentialGeneration,
    CredentialRefreshObserver, CredentialSlotId, CredentialStatus, DeviceResponse, Duration,
    HEADER_AUTHORIZATION, HEADER_X_USER_ID, HeaderValue, Instant, JwksCache, JwksResolvePolicy,
    LOGIN_TIMEOUT, MAX_AUTH_BODY_BYTES, MAX_DEVICE_INTERVAL_SECONDS, MAX_JWKS_KEYS, Method, Origin,
    PathBuf, PkceS256, PrivateCredentialStore, PrivateStoreError, Request, SecretString,
    StoredTokens, SubscriptionUsageCredentialState, SubscriptionUsageRead,
    SubscriptionUsageUnavailable, Timestamp, XAI_LOOPBACK_REDIRECT, XAI_OAUTH, XAI_OAUTH_SCOPE,
    XAI_PUBLIC_CLIENT_ID, XaiBrowserLogin, XaiDeviceLogin, XaiRemoteBrowserLogin, auth_profile_id,
    authorization_url, bearer_header, bind_loopback_listener, decode_json, network_failure,
    refuse_retired_payload, sensitive_header_value, until_deadline, urlencoded_form,
    usage_credential_refusal,
};
#[cfg(test)]
use super::{COMPATIBILITY_REVIEWED_UNIX, refuse_pinned_test_loopback};
#[cfg(not(target_arch = "wasm32"))]
use crate::auth::custody::CredentialField;

/// App-owned manager for one explicit xAI selected-account slot.
///
/// Credential bytes are intentionally not part of the public surface.
///
/// ```compile_fail
/// # use crate::xai::XaiNativeAuthManager;
/// fn expose(manager: &XaiNativeAuthManager) {
///     let _ = manager.access_token();
/// }
/// ```
pub struct XaiNativeAuthManager {
    pub(super) core: Arc<ManagerCore>,
}

/// Which catalog a resolution reads: a new catalog request, or the receipt
/// the manager already admitted.
#[derive(Clone, Copy)]
enum CatalogRead {
    Live,
    Admitted,
}

impl XaiNativeAuthManager {
    /// Opens one explicit private selected-slot record.
    ///
    /// No environment, home-directory, owner store, proxy, or endpoint
    /// discovery is consulted.
    ///
    /// # Errors
    ///
    /// Fails for an unaccepted/expired profile or unsafe explicit store path.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_selected_slot(
        path: impl Into<PathBuf>,
        slot: CredentialSlotId,
        client: Client,
        acceptance: XaiCompatibilityAcceptance,
    ) -> Result<Self, XaiNativeAuthError> {
        validate_acceptance(&acceptance, system_unix_seconds()?)?;
        let profile = auth_profile_id()?;
        let store = PrivateCredentialStore::open_slot(path, profile, slot)?;
        Ok(Self {
            core: Arc::new(ManagerCore {
                source_scope: None,
                catalog_retries: true,
                store: Some(Arc::new(store)),
                custodied: None,
                client,
                acceptance,
                endpoints: AuthEndpoints::production(),
                jwks: JwksCache::new(JwksResolvePolicy::xai(), MAX_JWKS_KEYS),
                refresh_flight: AsyncMutex::new(()),
                catalog: Mutex::new(None),
                request_gate: None,
                refresh_observer: None,
                catalog_observer: None,
                clock: Arc::new(plakous_model::SystemClock),
                #[cfg(test)]
                resolution_pause: Mutex::new(None),
                #[cfg(test)]
                refresh_probe_pause: Mutex::new(None),
            }),
        })
    }

    /// Opens the login a credential custodian holds for `slot`: facts,
    /// fields and refresh are the custodian's, and no local slot is opened.
    /// `client` is the route's client (relayed through a gateway). The
    /// credential authority is the custodian's, which it computed over its
    /// own slot, so a session bound under direct custody revalidates
    /// unchanged.
    ///
    /// # Errors
    ///
    /// Fails for an unaccepted or expired profile and for a custodian that
    /// cannot be read.
    #[cfg(not(target_arch = "wasm32"))]
    pub async fn custodied(
        custodian: Arc<dyn crate::auth::custody::CredentialCustodian>,
        slot: crate::auth::custody::CustodySlot,
        client: Client,
        acceptance: XaiCompatibilityAcceptance,
    ) -> Result<Self, XaiNativeAuthError> {
        Self::open_custodied(
            custodian,
            slot,
            client,
            acceptance,
            Arc::new(plakous_model::SystemClock),
        )
        .await
    }

    /// Opens the login a credential custodian holds for `slot` on a hosted
    /// line: catalog and usage reads relay through `transport` (a credential
    /// gateway's), whose custodian fills the credential fields; time is read
    /// from `clock`. Login, refresh and JWKS verification stay with the
    /// custodian.
    ///
    /// # Errors
    ///
    /// As [`Self::custodied`], and for a transport that is not a gateway's.
    #[cfg(target_arch = "wasm32")]
    pub async fn custodied(
        custodian: Arc<dyn crate::auth::custody::CredentialCustodian>,
        slot: crate::auth::custody::CustodySlot,
        transport: &crate::transport::RouteTransport,
        acceptance: XaiCompatibilityAcceptance,
        clock: Arc<dyn plakous_model::Clock>,
    ) -> Result<Self, XaiNativeAuthError> {
        let client = Client::relayed_route(transport, crate::transport::Limits::default())
            .ok_or(XaiNativeAuthError::Custodied)?;
        Self::open_custodied(custodian, slot, client, acceptance, clock).await
    }

    async fn open_custodied(
        custodian: Arc<dyn crate::auth::custody::CredentialCustodian>,
        slot: crate::auth::custody::CustodySlot,
        client: Client,
        acceptance: XaiCompatibilityAcceptance,
        clock: Arc<dyn plakous_model::Clock>,
    ) -> Result<Self, XaiNativeAuthError> {
        validate_acceptance(&acceptance, clock.now().seconds())?;
        let login = CustodiedLogin::open(custodian, slot).await?;
        Ok(Self {
            core: Arc::new(ManagerCore {
                source_scope: None,
                catalog_retries: true,
                #[cfg(not(target_arch = "wasm32"))]
                store: None,
                custodied: Some(login),
                client,
                acceptance,
                endpoints: AuthEndpoints::production(),
                #[cfg(not(target_arch = "wasm32"))]
                jwks: JwksCache::new(JwksResolvePolicy::xai(), MAX_JWKS_KEYS),
                refresh_flight: AsyncMutex::new(()),
                catalog: Mutex::new(None),
                request_gate: None,
                #[cfg(not(target_arch = "wasm32"))]
                refresh_observer: None,
                #[cfg(not(target_arch = "wasm32"))]
                catalog_observer: None,
                clock,
                #[cfg(test)]
                resolution_pause: Mutex::new(None),
                #[cfg(test)]
                refresh_probe_pause: Mutex::new(None),
            }),
        })
    }

    /// Scopes credential-source authority without changing provider-defined upstream identity.
    /// Unscoped callers retain their existing credential-authority bytes.
    ///
    /// # Errors
    /// Refuses changing a manager that has already been shared.
    pub fn with_credential_source_scope(
        mut self,
        scope: String,
    ) -> Result<Self, XaiNativeAuthError> {
        let core = Arc::get_mut(&mut self.core).ok_or(XaiNativeAuthError::Request)?;
        core.source_scope = Some(scope);
        Ok(self)
    }

    /// Attaches the classified physical-request gate required for inference.
    ///
    /// Leaving the gate absent keeps maintenance and catalog workflows usable,
    /// but every physical subscription inference dispatch fails closed.
    ///
    /// # Errors
    ///
    /// Returns an internal binding error if this manager has already been shared.
    pub fn with_subscription_request_gate(
        mut self,
        gate: Arc<dyn SubscriptionRequestGate>,
    ) -> Result<Self, XaiNativeAuthError> {
        let core = Arc::get_mut(&mut self.core).ok_or(XaiNativeAuthError::Request)?;
        core.request_gate = Some(gate);
        Ok(self)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Attaches a content-free claimed-refresh observer (product telemetry).
    ///
    /// # Errors
    ///
    /// Returns an internal binding error if this manager has already been shared.
    pub fn with_credential_refresh_observer(
        mut self,
        observer: Arc<dyn CredentialRefreshObserver>,
    ) -> Result<Self, XaiNativeAuthError> {
        let core = Arc::get_mut(&mut self.core).ok_or(XaiNativeAuthError::Request)?;
        core.refresh_observer = Some(observer);
        Ok(self)
    }

    /// Limits catalog resolution to one physical GET while a session is attached.
    ///
    /// # Errors
    /// Refuses configuration changes after the manager has been shared.
    pub fn without_catalog_retries(mut self) -> Result<Self, XaiNativeAuthError> {
        let core = Arc::get_mut(&mut self.core).ok_or(XaiNativeAuthError::Request)?;
        core.catalog_retries = false;
        Ok(self)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Observes catalog GETs only, never credential or usage exchanges.
    ///
    /// # Errors
    /// Returns an internal binding error if this manager has already been shared.
    pub fn with_catalog_observer(
        mut self,
        observer: Option<Arc<dyn crate::transport::ExchangeObserver>>,
    ) -> Result<Self, XaiNativeAuthError> {
        let core = Arc::get_mut(&mut self.core).ok_or(XaiNativeAuthError::Request)?;
        core.catalog_observer = observer;
        Ok(self)
    }

    /// Returns the immutable credential-free integration profile.
    #[must_use]
    pub const fn profile(&self) -> XaiSubscriptionIntegrationProfile {
        XaiSubscriptionIntegrationProfile
    }

    /// Returns the current credential-free status.
    ///
    /// # Errors
    ///
    /// Fails closed on malformed or unsafe storage.
    pub fn status(&self) -> Result<Option<XaiSubscriptionStatus>, XaiNativeAuthError> {
        if let Some(login) = &self.core.custodied {
            return login.status();
        }
        #[cfg(target_arch = "wasm32")]
        return Err(XaiNativeAuthError::Custodied);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let store = self.core.store()?;
            let Some(fence) = store.load()? else {
                return Ok(None);
            };
            refuse_retired_payload(store, &fence)?;
            Ok(Some(XaiSubscriptionStatus {
                generation: fence.generation(),
                status: fence.status(),
                account: fence.account_binding().clone(),
            }))
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Performs exactly one read-only Grok subscription usage request.
    ///
    /// This observation acquires no inference permit and grants no catalog,
    /// admission, retry, billing, or inference authority. The exact selected
    /// Ready generation remains leased through the bounded response and decode.
    ///
    /// It never starts a refresh: the hosted usage read is bounded by a timeout
    /// that may drop it, and a refresh dropped after a rotated token was issued
    /// would leave the store on a refresh token the provider may have retired.
    /// An expired access token is reported as `RefreshRequired` without network
    /// I/O; the next turn refreshes it.
    pub async fn subscription_usage(&self) -> SubscriptionUsageRead {
        let unavailable = |reason| SubscriptionUsageRead::Unavailable {
            observed_at: Timestamp::new(system_unix_seconds().unwrap_or(0), 0)
                .unwrap_or_else(|_| unreachable!("Unix epoch is a valid timestamp")),
            reason,
        };
        if self.core.ensure_active().is_err() {
            return unavailable(SubscriptionUsageUnavailable::Unqualified);
        }
        if let Some(login) = &self.core.custodied {
            return self.custodied_usage(login).await;
        }
        let Ok(store) = self.core.store() else {
            return unavailable(SubscriptionUsageUnavailable::LocalState);
        };
        // Every refusal before the HTTP exchange is local and is named as such:
        // a held refresh flight or store lease is `Busy`, a non-Ready record is
        // its exact `CredentialState`, and unsafe storage or a dead clock is
        // `LocalState`. Only the bounded exchange below may report `Transport`.
        let Some(_lifecycle) = self.core.refresh_flight.try_lock() else {
            return unavailable(SubscriptionUsageUnavailable::Busy);
        };
        let fence = match store.try_load() {
            Ok(Some(fence)) => fence,
            Ok(None) => return unavailable(SubscriptionUsageUnavailable::NotConnected),
            Err(PrivateStoreError::StoreBusy) => {
                return unavailable(SubscriptionUsageUnavailable::Busy);
            }
            Err(_) => return unavailable(SubscriptionUsageUnavailable::LocalState),
        };
        // A durable Unknown record whose claim another process still holds is
        // a refresh in flight, not a settled quarantine.
        if fence.status() == CredentialStatus::RefreshOutcomeUnknown {
            match store.refresh_outcome_settled(&fence) {
                Ok(true) => {}
                Ok(false) => return unavailable(SubscriptionUsageUnavailable::Busy),
                Err(_) => return unavailable(SubscriptionUsageUnavailable::LocalState),
            }
        }
        if let Some(reason) = usage_credential_refusal(fence.status()) {
            return unavailable(reason);
        }
        let lease = match store.try_acquire_ready(&fence) {
            Ok(Some(lease)) => lease,
            Ok(None) => return unavailable(SubscriptionUsageUnavailable::Busy),
            Err(_) => return unavailable(SubscriptionUsageUnavailable::LocalState),
        };
        let stored: StoredTokens = match serde_json::from_slice(lease.payload().expose_secret()) {
            Ok(stored) => stored,
            Err(_) => return unavailable(SubscriptionUsageUnavailable::InvalidResponse),
        };
        match stored.validate(fence.account_binding()) {
            Ok(()) => {}
            Err(XaiNativeAuthError::StoredCredentialFormatRetired) => {
                return unavailable(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::LoginRequired,
                ));
            }
            Err(XaiNativeAuthError::StoredCredentialWrittenByNewerBuild) => {
                return unavailable(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::WrittenByNewerBuild,
                ));
            }
            Err(_) => return unavailable(SubscriptionUsageUnavailable::AccountChanged),
        }
        let Ok(now) = system_unix_seconds() else {
            return unavailable(SubscriptionUsageUnavailable::LocalState);
        };
        if stored.expires_at <= now {
            return unavailable(SubscriptionUsageUnavailable::CredentialState(
                SubscriptionUsageCredentialState::RefreshRequired,
            ));
        }
        if lease.fence() != fence || stored.subject != fence.account_binding().as_str() {
            return unavailable(SubscriptionUsageUnavailable::AccountChanged);
        }

        let Ok(authorization) = bearer_header(&stored.access_token) else {
            return unavailable(SubscriptionUsageUnavailable::InvalidResponse);
        };
        let subject = CredentialField::exact(stored.subject.as_bytes().to_vec());
        let Ok(subject) = sensitive_header_value(subject.into_header_bytes()) else {
            return unavailable(SubscriptionUsageUnavailable::AccountChanged);
        };
        self.usage_exchange(authorization, subject, now, || lease.fence() == fence)
            .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The usage read of a custodied login: the same request, its
    /// credential header values the custodian's fields for fresh facts,
    /// relayed through the route's client. Refresh stays with the custodian.
    async fn custodied_usage(&self, login: &CustodiedLogin) -> SubscriptionUsageRead {
        use crate::auth::custody::CustodyStatus;
        let unavailable = |reason| SubscriptionUsageRead::Unavailable {
            observed_at: Timestamp::new(system_unix_seconds().unwrap_or(0), 0)
                .unwrap_or_else(|_| unreachable!("Unix epoch is a valid timestamp")),
            reason,
        };
        let Some(_lifecycle) = self.core.refresh_flight.try_lock() else {
            return unavailable(SubscriptionUsageUnavailable::Busy);
        };
        let facts = match login.read().await {
            Ok(facts) => facts,
            Err(XaiNativeAuthError::Transport(cause)) => {
                return unavailable(SubscriptionUsageUnavailable::Transport(cause));
            }
            Err(XaiNativeAuthError::StoredCredentialWrittenByNewerBuild) => {
                return unavailable(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::WrittenByNewerBuild,
                ));
            }
            Err(
                XaiNativeAuthError::StoredCredentialFormatRetired
                | XaiNativeAuthError::InvalidStoredCredential,
            ) => {
                return unavailable(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::LoginRequired,
                ));
            }
            Err(_) => return unavailable(SubscriptionUsageUnavailable::NotConnected),
        };
        let reason = match facts.status {
            CustodyStatus::Ready => None,
            CustodyStatus::SignedOut => Some(SubscriptionUsageUnavailable::NotConnected),
            CustodyStatus::Refreshing => Some(SubscriptionUsageUnavailable::Busy),
            CustodyStatus::WrittenByNewerBuild => {
                Some(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::WrittenByNewerBuild,
                ))
            }
            CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => {
                Some(SubscriptionUsageUnavailable::CredentialState(
                    SubscriptionUsageCredentialState::LoginRequired,
                ))
            }
            status => super::custodied::credential_status(status)
                .and_then(usage_credential_refusal)
                .or(Some(SubscriptionUsageUnavailable::NotConnected)),
        };
        if let Some(reason) = reason {
            return unavailable(reason);
        }
        let Ok(ready) = login.ready() else {
            return unavailable(SubscriptionUsageUnavailable::NotConnected);
        };
        let Ok(now) = system_unix_seconds() else {
            return unavailable(SubscriptionUsageUnavailable::LocalState);
        };
        if ready.expires_at <= now {
            return unavailable(SubscriptionUsageUnavailable::CredentialState(
                SubscriptionUsageCredentialState::RefreshRequired,
            ));
        }
        let (Ok(authorization), Ok(subject)) = (ready.authorization(), ready.subject()) else {
            return unavailable(SubscriptionUsageUnavailable::AccountChanged);
        };
        self.usage_exchange(authorization, subject, now, || true)
            .await
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// The usage request with its credential header values, its bounded
    /// exchange and decode; `held` says whether the credential it was
    /// prepared from is still held once the reply arrived.
    async fn usage_exchange(
        &self,
        authorization: HeaderValue,
        subject: HeaderValue,
        now: u64,
        held: impl Fn() -> bool,
    ) -> SubscriptionUsageRead {
        let unavailable = |reason| SubscriptionUsageRead::Unavailable {
            observed_at: Timestamp::new(system_unix_seconds().unwrap_or(0), 0)
                .unwrap_or_else(|_| unreachable!("Unix epoch is a valid timestamp")),
            reason,
        };
        let mut headers = super::usage_base_headers();
        headers.insert(HEADER_AUTHORIZATION, authorization);
        headers.insert(HEADER_X_USER_ID, subject);
        let usage_endpoint = self.core.endpoints.usage();
        let Ok(request) = Request::new(
            Origin::parse(&usage_endpoint.origin)
                .unwrap_or_else(|_| unreachable!("the reviewed usage origin is valid")),
            Method::GET,
            &usage_endpoint.path,
            headers,
            Bytes::new(),
            self.core.client.limits(),
        ) else {
            return unavailable(SubscriptionUsageUnavailable::LocalState);
        };
        let (status, is_json, body) = match self.core.execute(request).await {
            Ok(reply) => reply,
            Err(AuthTransportError::TooLarge) => {
                return unavailable(SubscriptionUsageUnavailable::InvalidResponse);
            }
            Err(AuthTransportError::Failure(failure)) => {
                return unavailable(SubscriptionUsageUnavailable::Transport(network_failure(
                    failure,
                )));
            }
        };
        let observed_at = Timestamp::new(system_unix_seconds().unwrap_or(now), 0)
            .unwrap_or_else(|_| unreachable!("Unix epoch is a valid timestamp"));
        let reason = match status.as_u16() {
            200 => None,
            401 | 403 => Some(SubscriptionUsageUnavailable::Unauthorized),
            429 => Some(SubscriptionUsageUnavailable::RateLimited),
            _ => Some(SubscriptionUsageUnavailable::ProviderUnavailable),
        };
        if let Some(reason) = reason {
            return SubscriptionUsageRead::Unavailable {
                observed_at,
                reason,
            };
        }
        if !is_json {
            return SubscriptionUsageRead::Unavailable {
                observed_at,
                reason: SubscriptionUsageUnavailable::InvalidResponse,
            };
        }
        if !held() {
            return SubscriptionUsageRead::Unavailable {
                observed_at,
                reason: SubscriptionUsageUnavailable::AccountChanged,
            };
        }
        match crate::xai::decode_grok_subscription_usage(&body, observed_at) {
            Ok(snapshot) => SubscriptionUsageRead::Snapshot(snapshot),
            Err(_) => SubscriptionUsageRead::Unavailable {
                observed_at,
                reason: SubscriptionUsageUnavailable::InvalidResponse,
            },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Begins PKCE/state/nonce browser login on the fixed loopback redirect.
    ///
    /// # Errors
    ///
    /// Fails if the compatibility profile is inactive, randomness is
    /// unavailable, or the fixed loopback socket cannot be exclusively bound.
    pub async fn begin_browser_login(&self) -> Result<XaiBrowserLogin, XaiNativeAuthError> {
        self.core.ensure_active()?;
        #[cfg(test)]
        refuse_pinned_test_loopback(self.core.endpoints.loopback_ports);
        let (listener, port) = bind_loopback_listener(self.core.endpoints.loopback_ports)
            .await
            .map_err(|_| XaiNativeAuthError::LoopbackUnavailable)?;
        let flow = self.begin_browser_login_flow(format!(
            "http://127.0.0.1:{port}{}",
            XAI_OAUTH.browser_callback_path
        ))?;
        flow.ensure_active()?;
        Ok(XaiBrowserLogin { flow, listener })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Begins a browser login that can be completed by pasting the full fixed
    /// loopback redirect URL on a different machine or in a different process.
    ///
    /// This method never binds or listens on the callback port. The xAI
    /// authorization request still uses the pinned
    /// `XAI_LOOPBACK_REDIRECT`, and completion accepts only that exact
    /// absolute callback origin, port, and path.
    ///
    /// # Errors
    ///
    /// Fails if the compatibility profile is inactive, secure randomness is
    /// unavailable, or the selected-slot baseline cannot be read safely.
    pub fn begin_remote_browser_login(&self) -> Result<XaiRemoteBrowserLogin, XaiNativeAuthError> {
        Ok(XaiRemoteBrowserLogin {
            flow: self.begin_browser_login_flow(XAI_LOOPBACK_REDIRECT.to_owned())?,
        })
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Begins an RFC 8628 device authorization flow.
    ///
    /// # Errors
    ///
    /// Fails on an inactive profile or a strict device response violation.
    pub async fn begin_device_login(&self) -> Result<XaiDeviceLogin, XaiNativeAuthError> {
        self.core.ensure_active()?;
        let authorization_deadline = self.core.flow_deadline(LOGIN_TIMEOUT)?;
        until_deadline(
            authorization_deadline,
            || XaiNativeAuthError::LoginExpired,
            self.core.validate_login_discovery(),
        )
        .await?;
        let baseline = self.core.store()?.load()?;
        let form = urlencoded_form(&[
            ("client_id", XAI_PUBLIC_CLIENT_ID),
            ("scope", XAI_OAUTH_SCOPE),
        ]);
        let response = until_deadline(
            authorization_deadline,
            || XaiNativeAuthError::LoginExpired,
            self.core.send_form(self.core.endpoints.device(), form),
        )
        .await?;
        let response_received_at = Instant::now();
        self.core.ensure_flow_active(authorization_deadline)?;
        let mut device: DeviceResponse = decode_json(&response, MAX_AUTH_BODY_BYTES)?;
        device.validate()?;
        let interval = Duration::from_secs(
            device
                .interval
                .unwrap_or(5)
                .clamp(1, MAX_DEVICE_INTERVAL_SECONDS),
        );
        let expires = Duration::from_secs(device.expires_in);
        let provider_deadline = response_received_at
            .checked_add(expires)
            .ok_or(XaiNativeAuthError::LoginExpired)?;
        let deadline = provider_deadline.min(self.core.flow_deadline(expires)?);
        self.core.ensure_flow_active(deadline)?;
        Ok(XaiDeviceLogin {
            core: Arc::clone(&self.core),
            baseline,
            device_code: SecretString::from(std::mem::take(&mut device.device_code)),
            user_code: std::mem::take(&mut device.user_code),
            verification_uri: std::mem::take(&mut device.verification_uri),
            verification_uri_complete: device.verification_uri_complete.take(),
            interval,
            deadline,
        })
    }

    /// Creates a freshly account-bound native subscription route.
    ///
    /// # Errors
    ///
    /// Requires a current Ready selected login and active compatibility profile.
    pub fn subscription_route(&self) -> Result<XaiGrokSubscriptionRoute, XaiNativeAuthError> {
        let receipt = self.current_receipt()?;
        self.subscription_route_from_receipt(&receipt)
    }

    /// The kept catalog receipt, while it is current for the selected Ready
    /// login.
    fn current_receipt(&self) -> Result<CatalogReceiptCore, XaiNativeAuthError> {
        self.core.ensure_active()?;
        if let Some(login) = &self.core.custodied {
            let ready = login.ready()?;
            return self.core.active_catalog_receipt(
                &ready.fence,
                &ready.selection_epoch,
                system_unix_seconds()?,
            );
        }
        #[cfg(target_arch = "wasm32")]
        return Err(XaiNativeAuthError::Custodied);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let fence = self
                .core
                .store()?
                .load()?
                .ok_or(XaiNativeAuthError::NotLoggedIn)?;
            if fence.status() != CredentialStatus::Ready {
                return Err(XaiNativeAuthError::NotReady);
            }
            let stored = self.core.read_stored(&fence)?;
            self.core.active_catalog_receipt(
                &fence,
                &stored.selection_epoch,
                system_unix_seconds()?,
            )
        }
    }

    fn subscription_route_from_receipt(
        &self,
        receipt: &CatalogReceiptCore,
    ) -> Result<XaiGrokSubscriptionRoute, XaiNativeAuthError> {
        let parts = native_route_authority(&self.core, receipt)?;
        XaiGrokSubscriptionRoute::from_native_authority(parts.authority, parts.admission)
            .map_err(Into::into)
    }

    /// Fetches and validates a fresh authenticated account-scoped model catalog.
    ///
    /// # Errors
    ///
    /// Fails unless the selected credential is Ready and the strict catalog
    /// admits at least one SuperGrok coding model identity.
    pub async fn refresh_catalog(&self) -> Result<XaiNativeCatalogReceipt, XaiNativeAuthError> {
        Ok(self.core.refresh_catalog_core().await?.public)
    }

    /// The catalog document this manager admitted, for a host to share with
    /// its other lines of the same custodied login; `None` before a catalog
    /// is read.
    #[must_use]
    pub fn catalog_snapshot(&self) -> Option<XaiCatalogSnapshot> {
        let catalog = self.core.catalog.lock().ok()?;
        let receipt = catalog.as_ref()?;
        Some(XaiCatalogSnapshot {
            account_binding: receipt.public.account.as_str().to_owned(),
            selection_epoch: receipt.selection_epoch.clone(),
            authority_id: receipt.authority_id.clone(),
            source_revision: XaiCatalogSnapshot::revision(),
            observed_at: receipt.public.observed_at.seconds(),
            expires_at: receipt.public.expires_at.seconds(),
            document: String::from_utf8(receipt.document.to_vec()).ok()?,
        })
    }

    /// Admits `snapshot`, a catalog another manager of the same custodied
    /// login read, as [`Self::refresh_catalog`] admits a fetched one, without
    /// a catalog request. The login's due refresh runs first; its current
    /// Ready state must name the snapshot's account, login selection and
    /// credential authority, and the snapshot's window must not have ended.
    ///
    /// # Errors
    ///
    /// Rejects a login under local custody, a login that is not Ready, a
    /// changed account or selection, a snapshot of another revision or past
    /// its window, and a document this build does not admit. A refused
    /// snapshot leaves the manager's catalog as it was.
    pub async fn adopt_catalog(
        &self,
        snapshot: &XaiCatalogSnapshot,
    ) -> Result<XaiNativeCatalogReceipt, XaiNativeAuthError> {
        Ok(self.core.adopt_catalog(snapshot).await?.public)
    }

    /// Resolves the caller's exact admitted direct Responses model.
    ///
    /// The resulting descriptor carries the immutable compatibility profile and
    /// conservative route-evidenced capabilities.
    ///
    /// # Errors
    ///
    /// Rejects non-coding identities before credential or network access.
    /// Catalog marketing aliases never expand: only exact catalog `id` values
    /// admit after authenticated discovery. Then fails unless route,
    /// compatibility, store, catalog, and model identities are current.
    pub async fn resolve_model(
        &self,
        requested_model: &str,
        client: Client,
    ) -> Result<Arc<dyn LanguageModel>, XaiNativeAuthError> {
        Ok(self
            .resolve_model_with_evidence(requested_model, client, StandardXaiHttpConfig::default())
            .await?
            .0)
    }

    /// Resolves the model, its evidence and its side-request executors as
    /// [`Self::resolve_model_with_retrieval`] does on a hosted line:
    /// inference and every side request relay through the credential
    /// gateway's `transport`, whose custodian injects the credential at
    /// dispatch.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_model_with_evidence`], and for a transport that is
    /// not a gateway's.
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn resolve_model_with_gateway(
        &self,
        requested_model: &str,
        transport: &crate::transport::RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            XaiModelResolutionEvidence,
            crate::xai::XaiRetrieval,
            crate::xai::XaiImages,
        ),
        XaiNativeAuthError,
    > {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or(XaiNativeAuthError::Custodied)?;
        self.resolve_model_with_retrieval(requested_model, client, config)
            .await
    }

    /// As [`Self::resolve_model_with_gateway`], against the catalog this
    /// manager already admitted ([`Self::refresh_catalog`] or
    /// [`Self::adopt_catalog`]) instead of a new catalog request.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_admitted_model_with_retrieval`], and for a
    /// transport that is not a gateway's.
    #[cfg(all(target_arch = "wasm32", feature = "gateway-client"))]
    pub async fn resolve_admitted_model_with_gateway(
        &self,
        requested_model: &str,
        transport: &crate::transport::RouteTransport,
        config: StandardXaiHttpConfig,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            XaiModelResolutionEvidence,
            crate::xai::XaiRetrieval,
            crate::xai::XaiImages,
        ),
        XaiNativeAuthError,
    > {
        let client = Client::relayed_route(
            transport,
            crate::transport::Limits::for_streaming_inference(),
        )
        .ok_or(XaiNativeAuthError::Custodied)?;
        self.resolve_admitted_model_with_retrieval(requested_model, client, config)
            .await
    }

    /// Resolves one exact model and its atomically corresponding evidence.
    ///
    /// The returned model and evidence are constructed while retaining a shared
    /// lease for the exact catalog-authenticating credential fence and the lock
    /// for that exact cached catalog receipt. A completed relogin, generation
    /// change, catalog mutation, or expiry before this snapshot is acquired
    /// therefore fails closed instead of returning mixed evidence.
    ///
    /// # Errors
    ///
    /// Rejects non-coding identities before credential or network access.
    /// After authenticated catalog discovery, rejects alias/marketing names
    /// (not present as exact `id`), stale credential fences, replaced catalog
    /// receipts, inactive profiles, or inconsistent route/descriptor identity.
    pub async fn resolve_model_with_evidence(
        &self,
        requested_model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
    ) -> Result<(Arc<dyn LanguageModel>, XaiModelResolutionEvidence), XaiNativeAuthError> {
        let (model, evidence) = self
            .resolve_exact_model(requested_model, client, config, CatalogRead::Live)
            .await?;
        let model: Arc<dyn LanguageModel> = model;
        Ok((model, evidence))
    }

    /// Resolves the model as [`Self::resolve_model_with_evidence`] does,
    /// with the hosted web and X search side-request executor on the same
    /// route, login, model and client.
    ///
    /// # Errors
    ///
    /// Same failures as [`Self::resolve_model_with_evidence`].
    pub async fn resolve_model_with_retrieval(
        &self,
        requested_model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            XaiModelResolutionEvidence,
            crate::xai::XaiRetrieval,
            crate::xai::XaiImages,
        ),
        XaiNativeAuthError,
    > {
        self.resolve_with_ports(requested_model, client, config, CatalogRead::Live)
            .await
    }

    /// As [`Self::resolve_model_with_retrieval`], against the catalog this
    /// manager already admitted ([`Self::refresh_catalog`] or
    /// [`Self::adopt_catalog`]) instead of a new catalog request.
    ///
    /// # Errors
    ///
    /// As [`Self::resolve_model_with_evidence`], and `CatalogUnavailable`
    /// when no admitted catalog is current for the selected Ready login.
    pub async fn resolve_admitted_model_with_retrieval(
        &self,
        requested_model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            XaiModelResolutionEvidence,
            crate::xai::XaiRetrieval,
            crate::xai::XaiImages,
        ),
        XaiNativeAuthError,
    > {
        self.resolve_with_ports(requested_model, client, config, CatalogRead::Admitted)
            .await
    }

    async fn resolve_with_ports(
        &self,
        requested_model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
        read: CatalogRead,
    ) -> Result<
        (
            Arc<dyn LanguageModel>,
            XaiModelResolutionEvidence,
            crate::xai::XaiRetrieval,
            crate::xai::XaiImages,
        ),
        XaiNativeAuthError,
    > {
        let (model, evidence) = self
            .resolve_exact_model(requested_model, client, config, read)
            .await?;
        let retrieval = model.retrieval();
        let images = model.images();
        let model: Arc<dyn LanguageModel> = model;
        Ok((model, evidence, retrieval, images))
    }

    async fn resolve_exact_model(
        &self,
        requested_model: &str,
        client: Client,
        config: StandardXaiHttpConfig,
        read: CatalogRead,
    ) -> Result<(Arc<XaiLanguageModel>, XaiModelResolutionEvidence), XaiNativeAuthError> {
        let requested = ModelId::new(requested_model)?;
        if !is_subscription_coding_model_id(requested.as_str()) {
            return Err(XaiNativeAuthError::RequestedModelNotAdmitted);
        }
        self.core.ensure_active()?;
        let receipt = match read {
            CatalogRead::Live => self.core.refresh_catalog_core().await?,
            CatalogRead::Admitted => self.current_receipt()?,
        };
        #[cfg(test)]
        self.core.pause_resolution_after_catalog().await?;
        let catalog_entry = receipt
            .public
            .entry(&requested)
            .ok_or(XaiNativeAuthError::RequestedModelNotAdmitted)?;
        let catalog_diagnostics = catalog_entry.diagnostics();
        let resolution_lease = self.core.acquire_resolution_lease(&receipt)?;
        let catalog = self
            .core
            .catalog
            .lock()
            .map_err(|_| XaiNativeAuthError::CatalogUnavailable)?;
        if catalog.as_ref() != Some(&receipt) {
            return Err(XaiNativeAuthError::CatalogUnavailable);
        }
        let route = self.subscription_route_from_receipt(&receipt)?;
        let resolved = XaiResolvedModel::new(
            route,
            XaiModel::new(requested, Some(ModelFamilyId::new("responses-family")?)),
            GrokCodingProfile::pinned_compatibility(),
            receipt.public.observed_at,
        )?;
        let identity = resolved
            .route()
            .identity()
            .ok_or(XaiNativeAuthError::CatalogUnavailable)?;
        if identity.credential_authority() != receipt.authority_id
            || resolved.route().dialect() != XaiDialect::GrokSubscriptionResponses2026_07
            || resolved.descriptor().profile().as_str() != XAI_GROK_COMPATIBILITY_PROFILE
        {
            return Err(XaiNativeAuthError::CatalogUnavailable);
        }
        let evidence = XaiModelResolutionEvidence {
            evidence_revision: 2,
            account_fingerprint: identity.account_binding(),
            credential_authority_id: identity.credential_authority().to_owned(),
            credential_authority_binding: identity.credential_authority_binding(),
            selected_credential_generation: receipt.fence.generation().get(),
            credential_selection_epoch: receipt.selection_epoch.clone(),
            route_fingerprint: identity.fingerprint().to_owned(),
            descriptor: resolved.descriptor().clone(),
            descriptor_digest: resolved.descriptor().binding_digest()?,
            dialect: resolved.route().dialect(),
            adapter_revision: XAI_RESPONSES_ADAPTER_REVISION.to_owned(),
            catalog_observed_at: receipt.public.observed_at,
            catalog_expires_at: receipt.public.expires_at,
            catalog_diagnostics,
            runtime_admission_witness: resolved
                .route()
                .runtime_admission_witness(
                    resolved.descriptor(),
                    resolved.model().remote_id(),
                    resolved.descriptor().profile(),
                )
                .map_err(|_| XaiNativeAuthError::CatalogUnavailable)?,
            profile_revision: XAI_GROK_COMPATIBILITY_PROFILE.to_owned(),
        };
        // A relayed client pools nothing per credential: the gateway does.
        #[cfg(not(target_arch = "wasm32"))]
        let client = client.with_credential_scope(
            "xai.subscription.responses",
            evidence.account_fingerprint.bytes(),
            evidence.credential_authority_binding.bytes(),
        );
        let model = XaiLanguageModel::with_config(resolved, client, config)?;
        self.core.ensure_resolution_receipt_current(&receipt)?;
        drop(catalog);
        #[cfg_attr(
            target_arch = "wasm32",
            expect(clippy::drop_non_drop, reason = "the wasm32 lease is uninhabited")
        )]
        drop(resolution_lease);
        Ok((Arc::new(model), evidence))
    }

    /// Refreshes the selected login when its exact stored expiry enters skew.
    ///
    /// # Errors
    ///
    /// Ambiguous, invalid, account-changing, or persistence failures leave the
    /// durable credential quarantined.
    pub async fn refresh_if_needed(&self) -> Result<(), XaiNativeAuthError> {
        self.core.refresh_if_needed(None, None, None).await
    }

    /// Claims one refresh grant regardless of the stored expiry (operator
    /// `refresh`, or a usage read the provider rejected with 401/403).
    ///
    /// # Errors
    ///
    /// Same fail-closed failures as [`Self::refresh_if_needed`].
    pub async fn refresh_now(&self) -> Result<(), XaiNativeAuthError> {
        self.core
            .refresh_with_force(None, None, None, RefreshForce::Always)
            .await
    }

    /// Stored access-token expiry (Unix seconds) of the Ready credential.
    ///
    /// # Errors
    ///
    /// Fails for a missing, non-Ready, or unreadable record.
    pub fn access_expires_at(&self) -> Result<u64, XaiNativeAuthError> {
        if let Some(login) = &self.core.custodied {
            return Ok(login.ready()?.expires_at);
        }
        #[cfg(target_arch = "wasm32")]
        return Err(XaiNativeAuthError::Custodied);
        #[cfg(not(target_arch = "wasm32"))]
        {
            let fence = self
                .core
                .store()?
                .load()?
                .ok_or(XaiNativeAuthError::NotLoggedIn)?;
            Ok(self.core.read_stored(&fence)?.expires_at)
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Replaces the current credential with a local revoked tombstone.
    ///
    /// # Errors
    ///
    /// Rejects stale or missing state.
    pub fn logout(&self) -> Result<CredentialGeneration, XaiNativeAuthError> {
        let store = self.core.store()?;
        let fence = store.load()?.ok_or(XaiNativeAuthError::NotLoggedIn)?;
        Ok(store.logout(fence.generation())?)
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Revokes the refresh token at the fixed issuer and then writes a local tombstone.
    ///
    /// # Errors
    ///
    /// Any non-200 or ambiguous remote result leaves the selected slot quarantined.
    pub async fn revoke(&self) -> Result<CredentialGeneration, XaiNativeAuthError> {
        self.core.revoke().await
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn begin_browser_login_flow(
        &self,
        redirect_uri: String,
    ) -> Result<BrowserLoginFlow, XaiNativeAuthError> {
        self.core.ensure_active()?;
        let deadline = self.core.flow_deadline(LOGIN_TIMEOUT)?;
        let baseline = self.core.store()?.load()?;
        let pkce = PkceS256::generate()?;
        let binding = CallbackBinding::generate()?;
        let authorization_url =
            authorization_url(&self.core.endpoints, &redirect_uri, &pkce, &binding)?;
        self.core.ensure_flow_active(deadline)?;
        Ok(BrowserLoginFlow {
            core: Arc::clone(&self.core),
            baseline,
            redirect_uri,
            pkce,
            binding,
            authorization_url,
            deadline,
            replacement: crate::auth::LoginReplacement::AnyAccount,
        })
    }

    #[cfg(test)]
    pub(super) fn open_test_slot(
        path: impl Into<PathBuf>,
        client: Client,
        issuer_origin: &str,
    ) -> Result<Self, XaiNativeAuthError> {
        let profile = auth_profile_id()?;
        let slot = CredentialSlotId::new("test-selected")?;
        let store = PrivateCredentialStore::open_slot(path, profile, slot)?;
        Ok(Self {
            core: Arc::new(ManagerCore {
                source_scope: None,
                catalog_retries: true,
                store: Some(Arc::new(store)),
                custodied: None,
                client,
                acceptance: XaiCompatibilityAcceptance {
                    accepted_at: COMPATIBILITY_REVIEWED_UNIX,
                },
                endpoints: AuthEndpoints::test(issuer_origin),
                jwks: JwksCache::new(JwksResolvePolicy::xai(), MAX_JWKS_KEYS),
                refresh_flight: AsyncMutex::new(()),
                catalog: Mutex::new(None),
                request_gate: None,
                refresh_observer: None,
                catalog_observer: None,
                clock: Arc::new(plakous_model::SystemClock),
                resolution_pause: Mutex::new(None),
                refresh_probe_pause: Mutex::new(None),
            }),
        })
    }

    #[cfg(test)]
    pub(super) fn test_subscription_route(
        &self,
        origin: crate::xai::XaiOrigin,
    ) -> Result<XaiGrokSubscriptionRoute, XaiNativeAuthError> {
        let fence = self
            .core
            .store()?
            .load()?
            .ok_or(XaiNativeAuthError::NotLoggedIn)?;
        let stored = self.core.read_stored(&fence)?;
        let receipt = self.core.active_catalog_receipt(
            &fence,
            &stored.selection_epoch,
            system_unix_seconds()?,
        )?;
        let parts = native_route_authority(&self.core, &receipt)?;
        XaiGrokSubscriptionRoute::from_native_authority_origin(
            parts.authority,
            parts.admission,
            origin,
        )
        .map_err(Into::into)
    }
}

impl fmt::Debug for XaiNativeAuthManager {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug = formatter.debug_struct("XaiNativeAuthManager");
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(store) = &self.core.store {
            debug.field("store", store);
        } else {
            debug.field("custodied", &self.core.custodied);
        }
        #[cfg(target_arch = "wasm32")]
        debug.field("custodied", &self.core.custodied);
        debug
            .field("profile", &XAI_GROK_COMPATIBILITY_PROFILE)
            .finish_non_exhaustive()
    }
}
