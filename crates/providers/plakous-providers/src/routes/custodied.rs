//! A subscription login a credential gateway holds, as the custodian its
//! route dispatches through (spec 01 §7.1): the slot at its custodian, the
//! latest facts kept for a manager's synchronous checks, and an `IfDue`
//! refresh answered locally while the token is not due. Every observation
//! and refresh answers fresh facts and keeps them; the custodian checks the
//! fence again when it injects the fields.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use plakous_model::Clock;
use zeroize::Zeroizing;

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::auth::subscription_limit::CatalogRequestDispatch;
use crate::dispatch::Client;
use crate::dispatch::lookup::{self, Instant, LookupBudget, LookupError};
use crate::oauth::{OAuthProvider, catalog};
use crate::transport::{
    Failure, HeaderMap, HeaderName, Method, Origin, Request, RequestError, StatusCode,
    sensitive_header_value,
};
use plakous_model::subscription_limit::SubscriptionRequestGate;

/// One subscription login a custodian holds.
pub(crate) struct CustodiedAccount {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    kept: Mutex<AccountFacts>,
}

impl CustodiedAccount {
    /// Opens `slot` at `custodian` with one read.
    pub(crate) async fn open(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
    ) -> Result<Self, CustodyError> {
        let facts = custodian.facts(&slot).await?;
        Ok(Self {
            custodian,
            slot,
            kept: Mutex::new(facts),
        })
    }

    fn keep(&self, facts: AccountFacts) -> AccountFacts {
        *self.kept.lock().unwrap_or_else(PoisonError::into_inner) = facts.clone();
        facts
    }

    /// The kept facts.
    #[cfg(any(feature = "xai-native-auth", not(target_arch = "wasm32")))]
    pub(crate) fn facts(&self) -> AccountFacts {
        self.kept
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Current facts, read fresh and kept.
    pub(crate) async fn observe(&self) -> Result<AccountFacts, CustodyError> {
        Ok(self.keep(self.custodian.facts(&self.slot).await?))
    }

    /// One refresh by the custodian, then its facts, kept.
    async fn refresh(&self, request: RefreshRequest) -> Result<AccountFacts, CustodyError> {
        Ok(self.keep(self.custodian.refresh(&self.slot, request).await?))
    }
}

impl std::fmt::Debug for CustodiedAccount {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("CustodiedAccount(<custodied>)")
    }
}

/// The access-token expiry of `facts`, in Unix seconds.
pub(crate) fn access_expires_at(facts: &AccountFacts) -> Option<u64> {
    facts.access_expires_at_unix_ms.map(|ms| ms / 1000)
}

/// Whether `facts` are Ready with an access token that expires after
/// `lead_seconds` from `now` (Unix seconds): an `IfDue` refresh would only
/// answer them again, so a caller sends none.
pub(crate) fn ready_and_not_due(facts: &AccountFacts, now: u64, lead_seconds: u64) -> bool {
    facts.status == CustodyStatus::Ready
        && facts.expected_fence().is_some()
        && access_expires_at(facts)
            .is_some_and(|expires| expires > now.saturating_add(lead_seconds))
}

/// A custodied identity digest as the route binding digest of `version`.
pub(crate) fn binding_digest(
    digest: IdentityDigest,
    version: u32,
) -> Option<plakous_model::Digest> {
    plakous_model::Digest::from_sha256_bytes(
        plakous_model::DigestDomain::ModelBinding,
        version,
        *digest.as_bytes(),
    )
    .ok()
}

pub(crate) struct Remote {
    pub(crate) account: CustodiedAccount,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) provider: &'static dyn OAuthProvider,
}

impl CredentialCustodian for Remote {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let facts = self.account.observe().await?;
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
        Box::pin(async move {
            let facts = self.facts(slot).await?;
            if let RefreshRequest::IfDue { expected } = request
                && facts.expected_fence() == Some(expected)
                && ready_and_not_due(
                    &facts,
                    self.clock.now().seconds(),
                    self.provider.refresh_lead().as_secs(),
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
            self.account
                .custodian
                .fields(&self.account.slot, expected)
                .await
        })
    }
}

/// A login dispatches only while its catalog receipt continues.
pub(crate) struct AdmittedLogin {
    pub(crate) custodian: Arc<dyn CredentialCustodian>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) receipt: Mutex<catalog::Receipt>,
    pub(crate) renewal: tokio::sync::Mutex<()>,
    pub(crate) gate: Option<Arc<dyn SubscriptionRequestGate>>,
    pub(crate) client: Client,
    pub(crate) origin: Origin,
    pub(crate) path: String,
    pub(crate) headers: HeaderMap,
    pub(crate) credential_headers: &'static [&'static str],
    /// Dispatch only the bearer, for a route whose other credential fields
    /// belong to its catalog and usage reads alone.
    pub(crate) bearer_only: bool,
}
impl AdmittedLogin {
    pub(crate) fn receipt(&self) -> std::sync::MutexGuard<'_, catalog::Receipt> {
        self.receipt.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) async fn revalidate(
        &self,
        slot: &CustodySlot,
        checked: u64,
    ) -> Result<AccountFacts, plakous_model::RuntimeModelAuthorityError> {
        use plakous_model::RuntimeModelAuthorityError::{ForeignAuthority, Stale, Unreachable};
        let _flight = self.renewal.lock().await;
        let receipt = self.receipt().clone();
        let now = || self.clock.now().seconds();
        if checked.max(now()) >= receipt.expires_at() {
            return Err(Stale);
        }
        let before = self.custodian.facts(slot).await.map_err(|_| Unreachable)?;
        if !receipt.continues(&before, now()) {
            return Err(ForeignAuthority);
        }
        let expected = before.expected_fence().ok_or(ForeignAuthority)?;
        let facts = self
            .custodian
            .refresh(slot, RefreshRequest::IfDue { expected })
            .await
            .map_err(|_| Unreachable)?;
        if receipt.current(&facts, now()) {
            return Ok(facts);
        }
        if !receipt.continues(&facts, now()) {
            return Err(ForeignAuthority);
        }
        let (_, _, body) = fetch_at(
            CatalogFetch {
                custodian: self.custodian.as_ref(),
                slot,
                gate: self.gate.clone(),
                client: &self.client,
                origin: self.origin.clone(),
                path: &self.path,
                headers: self.headers.clone(),
                credential_headers: self.credential_headers,
                retries: false,
            },
            facts.clone(),
        )
        .await
        .map_err(|_| Unreachable)?;
        let current = self.custodian.facts(slot).await.map_err(|_| Unreachable)?;
        if current.expected_fence() != facts.expected_fence() || !receipt.continues(&current, now())
        {
            return Err(ForeignAuthority);
        }
        self.receipt()
            .renew(&facts, now(), &body)
            .map_err(|_| ForeignAuthority)?;
        Ok(current)
    }

    fn check(&self, facts: AccountFacts) -> Result<AccountFacts, CustodyError> {
        if self.receipt().current(&facts, self.clock.now().seconds()) {
            Ok(facts)
        } else {
            Err(CustodyError::AccountChanged)
        }
    }
}
impl CredentialCustodian for AdmittedLogin {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.facts(slot).await?) })
    }
    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { self.check(self.custodian.refresh(slot, request).await?) })
    }
    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            let mut fields = self.custodian.fields(slot, expected).await?;
            if self.clock.now().seconds() >= self.receipt().expires_at() {
                return Err(CustodyError::AccountChanged);
            }
            if !self.bearer_only {
                return Ok(fields);
            }
            let hold = fields.take_hold();
            let bearer = fields
                .take("authorization")
                .ok_or(CustodyError::CustodiedHeadersMismatch)?;
            let mut only = CredentialFields::new();
            only.push("authorization", bearer);
            Ok(match hold {
                Some(hold) => only.holding(hold),
                None => only,
            })
        })
    }
}

#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
impl crate::dispatch::CatalogLogin for AdmittedLogin {
    fn fence(&self) -> ExpectedFence {
        self.receipt().fence()
    }

    fn gate(&self) -> Option<Arc<dyn SubscriptionRequestGate>> {
        self.gate.clone()
    }

    fn revalidate<'a>(
        &'a self,
        slot: &'a CustodySlot,
        checked: u64,
    ) -> std::pin::Pin<
        Box<
            dyn Future<Output = Result<AccountFacts, plakous_model::RuntimeModelAuthorityError>>
                + Send
                + 'a,
        >,
    > {
        Box::pin(Self::revalidate(self, slot, checked))
    }
}

/// One credential-fenced GET of a subscription login's model catalog.
pub(crate) struct CatalogFetch<'a> {
    pub custodian: &'a dyn CredentialCustodian,
    pub slot: &'a CustodySlot,
    pub gate: Option<Arc<dyn SubscriptionRequestGate>>,
    pub client: &'a Client,
    pub origin: Origin,
    pub path: &'a str,
    /// The request headers besides the credential.
    pub headers: HeaderMap,
    /// The credential header names the login must supply, in order.
    pub credential_headers: &'a [&'a str],
    /// Retries transient failures within the deadline instead of one attempt.
    pub retries: bool,
}

/// Why a catalog fetch failed. Each route reports these as its own errors.
#[cfg_attr(
    not(feature = "xai-native-auth"),
    expect(dead_code, reason = "only the Grok resolver reads the status details")
)]
pub(crate) enum CatalogFetchError {
    Custody(CustodyError),
    /// The account, selection or authority changed across the refresh.
    SelectionChanged,
    /// The login supplied other credential headers than the route sends.
    CredentialHeaders,
    /// A credential field is not a valid header value.
    CredentialValue,
    Request(RequestError),
    Lookup(LookupError),
    Status(StatusCode),
    /// A 200 reply that is not JSON.
    MediaType,
}

impl From<CustodyError> for CatalogFetchError {
    fn from(error: CustodyError) -> Self {
        Self::Custody(error)
    }
}

/// The fence of a login that `facts` show usable.
fn fence_of(facts: &AccountFacts) -> Result<ExpectedFence, CustodyError> {
    facts
        .expected_fence()
        .ok_or_else(|| CustodyError::NotReady {
            facts: Box::new(facts.clone()),
        })
}

/// Refreshes a due login, checks it still names the same account, selection
/// and authority, and GETs the catalog under its fence within 30 seconds.
/// Returns the refreshed facts, their fence and the JSON body.
pub(crate) async fn fetch_catalog(
    fetch: CatalogFetch<'_>,
) -> Result<(AccountFacts, ExpectedFence, Zeroizing<Vec<u8>>), CatalogFetchError> {
    let (custodian, slot) = (fetch.custodian, fetch.slot);
    let before = custodian.facts(slot).await?;
    let expected = fence_of(&before)?;
    let facts = custodian
        .refresh(slot, RefreshRequest::IfDue { expected })
        .await?;
    if before.account_binding != facts.account_binding
        || before.selection_epoch_digest != facts.selection_epoch_digest
        || before.credential_authority != facts.credential_authority
    {
        return Err(CatalogFetchError::SelectionChanged);
    }
    fetch_at(fetch, facts).await
}

async fn fetch_at(
    fetch: CatalogFetch<'_>,
    facts: AccountFacts,
) -> Result<(AccountFacts, ExpectedFence, Zeroizing<Vec<u8>>), CatalogFetchError> {
    let CatalogFetch {
        custodian,
        slot,
        gate,
        client,
        origin,
        path,
        mut headers,
        credential_headers,
        retries,
    } = fetch;
    let fence = fence_of(&facts)?;
    let mut fields = custodian.fields(slot, &fence).await?;
    let _hold = fields.take_hold();
    if !fields.names().eq(credential_headers.iter().copied()) {
        return Err(CatalogFetchError::CredentialHeaders);
    }
    for (name, field) in fields {
        headers.insert(
            HeaderName::from_static(name),
            sensitive_header_value(field.into_header_bytes())
                .map_err(|_| CatalogFetchError::CredentialValue)?,
        );
    }
    let request = Request::new(
        origin,
        Method::GET,
        path,
        headers,
        crate::transport::Bytes::new(),
        client.limits(),
    )
    .map_err(CatalogFetchError::Request)?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let budget = if retries {
        LookupBudget::from_deadline(deadline)
    } else {
        LookupBudget::single_attempt(deadline)
    };
    let mut dispatch = CatalogRequestDispatch::new(gate);
    let reply =
        lookup::get_with_dispatch(client, request, budget, catalog::LIMIT, &mut |failure| {
            dispatch
                .observe(failure.map(Failure::transmission))
                .map_err(|_| LookupError::DispatchDenied)
        })
        .await
        .map_err(CatalogFetchError::Lookup)?;
    if reply.status != StatusCode::OK {
        return Err(CatalogFetchError::Status(reply.status));
    }
    if !reply
        .headers
        .get(&HeaderName::from_static("content-type"))
        .and_then(|v| v.to_str().ok())
        .is_some_and(crate::auth::oauth_orchestrator::is_json_media_type)
    {
        return Err(CatalogFetchError::MediaType);
    }
    Ok((facts, fence, reply.body))
}

/// Encodes the adapter-owned semantic projection without changing its JSON shape.
///
/// # Errors
///
/// Returns the same identity error for invalid serialization or evidence.
pub(crate) fn semantic_provider_evidence(
    revision: u32,
    projection: &impl serde::Serialize,
) -> Result<plakous_model::ProviderSemanticEvidence, plakous_model::ProviderConfigurationError> {
    let bytes = serde_json::to_vec(projection)
        .map_err(|_| plakous_model::ProviderConfigurationError::Identity)?;
    plakous_model::ProviderSemanticEvidence::new(revision, bytes)
}
