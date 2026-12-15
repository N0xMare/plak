//! A SuperGrok login a credential custodian holds (spec 01 §7.1): the
//! manager's credential reads answer from the custodian's facts, its
//! `authorization` and `x-userid` values are the custodian's fields, and
//! refresh is the custodian's.
//!
//! The facts carry the route's raw binding inputs as wire identity (the
//! login selection epoch, the account subject and the credential-authority
//! id), each checked here against the facts' identity digests, so a session
//! bound under direct custody revalidates unchanged. Facts and fields are
//! read together at each refresh point and kept for the attempt's
//! synchronous checks; the custodian checks the fence again at injection.

pub(super) use crate::auth::custody::login::credential_status;
use crate::auth::custody::login::{
    CustodiedAccount, CustodiedError, CustodiedField, CustodiedView, ready_and_not_due, take_field,
};
use crate::auth::custody::{
    AccountFacts, CredentialFields, CustodyError, CustodyStatus, ExpectedFence, IdentityDigest,
    RefreshRequest,
};

use super::{
    ACCESS_REFRESH_LEAD_SECONDS, AccountBinding, Arc, CATALOG_TTL_SECONDS, CatalogReceiptCore,
    CatalogRenewal, CredentialFence, CredentialStatus, HeaderValue, ManagerCore, RefreshForce,
    XaiCatalogSnapshot, XaiNativeAuthError, XaiSubscriptionStatus, access_needs_refresh,
    auth_profile_id, sensitive_header_value, system_unix_seconds, valid_login_selection_epoch,
};
#[cfg(not(target_arch = "wasm32"))]
use super::{PrivateCredentialStore, route_credential_authority_id};

pub(super) const SELECTION_DOMAIN: &[u8] = b"plak.custody.grok-selection.v1";

/// The wire-identity key of the login's raw selection epoch, which a
/// SuperGrok route binds a session to (non-secret identity).
pub const SUPERGROK_SELECTION_EPOCH_IDENTITY: &str = "grok_selection_epoch";
/// The wire-identity key of the account subject the catalog and billing
/// reads carry as `x-userid` (non-secret identity).
pub const SUPERGROK_SUBJECT_IDENTITY: &str = "grok_subject";
/// The wire-identity key of the route credential-authority id the custodian
/// computed over its own store, which a SuperGrok route binds a session to
/// (non-secret identity).
pub const SUPERGROK_AUTHORITY_ID_IDENTITY: &str = "grok_authority_id";

/// The account and credential-authority bindings the SuperGrok route binds a
/// session to, for a stored `account` under its route `authority`.
pub(super) fn grok_subscription_bindings(
    account: &str,
    authority: &str,
) -> Option<(plakous_model::Digest, plakous_model::Digest)> {
    let identity = crate::xai::XaiRouteIdentity::new(
        crate::xai::XaiRouteKind::GrokSubscription,
        crate::xai::XaiOrigin::new(crate::xai::SUPERGROK_RESPONSES_ORIGIN).ok()?,
        crate::xai::XaiAccessMode::GrokSubscriptionOAuth,
        &crate::xai::XaiCredentialBinding::grok_subscription(account, authority).ok()?,
    )
    .ok()?;
    Some((
        identity.account_binding(),
        identity.credential_authority_binding(),
    ))
}

pub(super) fn identity(digest: plakous_model::Digest) -> IdentityDigest {
    IdentityDigest::from_bytes(*digest.bytes())
}

/// The Ready state of a custodied login, as one prepared request uses it.
pub(super) struct CustodiedReady {
    pub(super) fence: CredentialFence,
    pub(super) selection_epoch: String,
    pub(super) authority_id: String,
    /// The access-token expiry, in Unix seconds.
    pub(super) expires_at: u64,
    authorization: CustodiedField,
    subject: CustodiedField,
}

impl CustodiedReady {
    /// The custodian's `authorization` value for this fence.
    pub(super) fn authorization(&self) -> Result<HeaderValue, XaiNativeAuthError> {
        header(&self.authorization)
    }

    /// The custodian's `x-userid` value for this fence.
    pub(super) fn subject(&self) -> Result<HeaderValue, XaiNativeAuthError> {
        header(&self.subject)
    }

    /// The `authorization` field itself, for a grant that outlives this view.
    pub(super) fn authorization_field(&self) -> CustodiedField {
        Arc::clone(&self.authorization)
    }
}

impl CustodiedView<XaiNativeAuthError> for CustodiedReady {
    /// Reading the fields of fresh facts retries when the custodian reports
    /// the fence moved in between.
    const SETTLE_ATTEMPTS: usize = 3;

    fn admit(facts: &AccountFacts) -> Result<(), XaiNativeAuthError> {
        identity_of(facts)?;
        facts
            .expected_fence()
            .map(drop)
            .ok_or(XaiNativeAuthError::NotReady)
    }

    fn ready(
        facts: &AccountFacts,
        fields: &mut CredentialFields,
    ) -> Result<Self, XaiNativeAuthError> {
        let (fence, selection_epoch, authority_id) = identity_of(facts)?;
        let mut take = |name: &str| {
            take_field(fields, name).ok_or(XaiNativeAuthError::InvalidStoredCredential)
        };
        let authorization = take("authorization")?;
        let subject = take("x-userid")?;
        let expires_at = facts
            .access_expires_at_unix_ms
            .ok_or(XaiNativeAuthError::NotReady)?
            / 1000;
        Ok(Self {
            fence,
            selection_epoch,
            authority_id,
            expires_at,
            authorization,
            subject,
        })
    }
}

fn header(field: &CustodiedField) -> Result<HeaderValue, XaiNativeAuthError> {
    sensitive_header_value(field.to_vec()).map_err(|_| XaiNativeAuthError::Request)
}

impl CustodiedError for XaiNativeAuthError {
    fn transport() -> Self {
        Self::Transport(None)
    }

    fn lifecycle(status: CustodyStatus) -> Self {
        match status {
            CustodyStatus::SignedOut => Self::NotLoggedIn,
            CustodyStatus::WrittenByNewerBuild => Self::StoredCredentialWrittenByNewerBuild,
            CustodyStatus::LoginRequired | CustodyStatus::ProfileChanged => {
                Self::StoredCredentialFormatRetired
            }
            _ => Self::NotReady,
        }
    }

    fn refused(error: CustodyError) -> Self {
        match error {
            CustodyError::AccountChanged => Self::AccountChanged,
            CustodyError::UnknownAccount => Self::NotLoggedIn,
            _ => Self::NotReady,
        }
    }
}

fn lifecycle_error(status: CustodyStatus) -> XaiNativeAuthError {
    XaiNativeAuthError::lifecycle(status)
}

/// The custodian's fence for a credential of `account` under `authority`
/// at `generation`.
fn expected_fence(
    account: &AccountBinding,
    authority: &str,
    generation: crate::auth::CredentialGeneration,
) -> Option<ExpectedFence> {
    let (account, _) = grok_subscription_bindings(account.as_str(), authority)?;
    Some(ExpectedFence {
        account_binding: identity(account),
        generation,
    })
}

/// The route identity Ready `facts` name: the fence, the raw login
/// selection epoch and the credential authority id, each held to the facts'
/// digests.
fn identity_of(
    facts: &AccountFacts,
) -> Result<(CredentialFence, String, String), XaiNativeAuthError> {
    let value = |key: &str| {
        facts
            .wire_identity
            .get(key)
            .cloned()
            .ok_or(XaiNativeAuthError::InvalidStoredCredential)
    };
    let subject = value(SUPERGROK_SUBJECT_IDENTITY)?;
    let selection_epoch = value(SUPERGROK_SELECTION_EPOCH_IDENTITY)?;
    let authority_id = value(SUPERGROK_AUTHORITY_ID_IDENTITY)?;
    let generation = facts.generation.ok_or(XaiNativeAuthError::NotReady)?;
    let (account, authority) = grok_subscription_bindings(&subject, &authority_id)
        .ok_or(XaiNativeAuthError::InvalidStoredCredential)?;
    let selection = IdentityDigest::derive(
        SELECTION_DOMAIN,
        &[authority_id.as_bytes(), selection_epoch.as_bytes()],
    );
    if !valid_login_selection_epoch(&selection_epoch)
        || facts.account_binding != Some(identity(account))
        || facts.credential_authority != Some(identity(authority))
        || facts.selection_epoch_digest != Some(selection)
    {
        return Err(XaiNativeAuthError::InvalidStoredCredential);
    }
    let fence = CredentialFence::new(
        auth_profile_id()?,
        AccountBinding::new(subject)?,
        generation,
        CredentialStatus::Ready,
    );
    Ok((fence, selection_epoch, authority_id))
}

/// One SuperGrok login a custodian holds.
pub(super) type CustodiedLogin = CustodiedAccount<XaiNativeAuthError, CustodiedReady>;

impl CustodiedLogin {
    /// The kept Ready state.
    pub(super) fn ready(&self) -> Result<Arc<CustodiedReady>, XaiNativeAuthError> {
        let (facts, ready) = self.view();
        ready.ok_or_else(|| match facts.status {
            CustodyStatus::Ready => XaiNativeAuthError::NotReady,
            status => lifecycle_error(status),
        })
    }

    /// The credential-free status of the kept facts.
    pub(super) fn status(&self) -> Result<Option<XaiSubscriptionStatus>, XaiNativeAuthError> {
        let facts = self.facts();
        if facts.status == CustodyStatus::SignedOut {
            return Ok(None);
        }
        let status =
            credential_status(facts.status).ok_or_else(|| lifecycle_error(facts.status))?;
        let account = self
            .last_ready()
            .map(|ready| ready.fence.account_binding().clone())
            .ok_or(XaiNativeAuthError::NotReady)?;
        let generation = facts.generation.ok_or(XaiNativeAuthError::NotReady)?;
        Ok(Some(XaiSubscriptionStatus {
            generation,
            status,
            account,
        }))
    }

    /// Refuses unless the kept Ready state is exactly `receipt`'s credential.
    pub(super) fn require_receipt(
        &self,
        receipt: &CatalogReceiptCore,
    ) -> Result<(), XaiNativeAuthError> {
        let ready = self
            .ready()
            .map_err(|_| XaiNativeAuthError::SelectionChanged)?;
        if ready.fence != receipt.fence
            || ready.selection_epoch != receipt.selection_epoch
            || ready.authority_id != receipt.authority_id
        {
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        Ok(())
    }
}

impl ManagerCore {
    /// The current Unix time on this manager's clock.
    pub(super) fn unix_now(&self) -> u64 {
        self.clock.now().seconds()
    }

    /// The selected slot, under local custody.
    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn store(&self) -> Result<&PrivateCredentialStore, XaiNativeAuthError> {
        self.store.as_deref().ok_or(XaiNativeAuthError::Custodied)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(super) fn store_arc(&self) -> Result<Arc<PrivateCredentialStore>, XaiNativeAuthError> {
        self.store
            .as_ref()
            .map(Arc::clone)
            .ok_or(XaiNativeAuthError::Custodied)
    }

    /// The route credential-authority id: computed over the local slot, or
    /// the custodian's, which it computed over its own.
    pub(super) fn authority_id(&self) -> Result<String, XaiNativeAuthError> {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(store) = &self.store {
            return Ok(route_credential_authority_id(
                store.profile_id().as_str(),
                store.slot_id().as_str(),
                self.source_scope.as_deref(),
            ));
        }
        self.custodied
            .as_ref()
            .ok_or(XaiNativeAuthError::Custodied)?
            .ready()
            .map(|ready| ready.authority_id.clone())
    }

    /// Whether `expected` is the current route credential-authority id.
    pub(super) fn authority_is(&self, expected: &str) -> bool {
        self.authority_id()
            .is_ok_and(|authority| authority == expected)
    }

    /// Reads a custodian's current facts and fields for the synchronous
    /// checks that follow; nothing under local custody.
    pub(super) async fn observe(&self) -> Result<(), XaiNativeAuthError> {
        if let Some(login) = &self.custodied {
            login.read().await?;
        }
        Ok(())
    }

    /// The custodied counterpart of the leased catalog fetch.
    pub(super) async fn custodied_catalog(
        &self,
        login: &CustodiedLogin,
        renewal: Option<&CatalogRenewal<'_>>,
    ) -> Result<CatalogReceiptCore, XaiNativeAuthError> {
        match self
            .refresh_if_needed(
                renewal.map(|renewal| renewal.account),
                renewal.map(|renewal| renewal.selection_epoch),
                renewal.map(|renewal| renewal.authority_id),
            )
            .await
        {
            Ok(()) | Err(XaiNativeAuthError::NotReady) => {}
            Err(error) => return Err(error),
        }
        let ready = login.ready()?;
        if let Some(renewal) = renewal
            && (ready.fence.account_binding() != renewal.account
                || ready.selection_epoch != renewal.selection_epoch
                || ready.authority_id != renewal.authority_id)
        {
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        let requested_at = self.unix_now();
        let response = self
            .get_with(
                self.endpoints.catalog(),
                Some(ready.authorization()?),
                Some(
                    ready
                        .subject()
                        .map_err(|_| XaiNativeAuthError::CatalogUnavailable)?,
                ),
                renewal.is_none() && self.catalog_retries,
            )
            .await?;
        self.admit_catalog(
            &response,
            renewal,
            requested_at,
            ready.fence.clone(),
            ready.selection_epoch.clone(),
            ready.authority_id.clone(),
        )
    }

    /// Admits a catalog adopted from a host's share: under this login's own
    /// IfDue refresh and its current Ready state, only for the account,
    /// login selection and credential authority it was read for, with the
    /// window it was observed in. Nothing is sent upstream.
    pub(super) async fn adopt_catalog(
        &self,
        snapshot: &XaiCatalogSnapshot,
    ) -> Result<CatalogReceiptCore, XaiNativeAuthError> {
        self.ensure_active()?;
        let login = self
            .custodied
            .as_ref()
            .ok_or(XaiNativeAuthError::Custodied)?;
        if snapshot.source_revision != XaiCatalogSnapshot::revision() {
            return Err(XaiNativeAuthError::CatalogUnavailable);
        }
        self.refresh_if_needed(None, None, None).await?;
        let ready = login.ready()?;
        if ready.fence.account_binding().as_str() != snapshot.account_binding {
            return Err(XaiNativeAuthError::AccountChanged);
        }
        if ready.selection_epoch != snapshot.selection_epoch
            || ready.authority_id != snapshot.authority_id
        {
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        if snapshot.observed_at > system_unix_seconds()?
            || snapshot.expires_at != snapshot.observed_at.saturating_add(CATALOG_TTL_SECONDS)
        {
            return Err(XaiNativeAuthError::CatalogUnavailable);
        }
        self.admit_observed(
            snapshot.document.as_bytes(),
            snapshot.observed_at,
            ready.fence.clone(),
            ready.selection_epoch.clone(),
            ready.authority_id.clone(),
        )
    }

    /// The custodian's refresh for `force`: due-ness is judged on its clock,
    /// a rejection is refreshed only while it still holds that generation,
    /// and the answer is held to the expected account and selection.
    pub(super) async fn custodied_refresh(
        &self,
        login: &CustodiedLogin,
        expected_account: Option<&AccountBinding>,
        expected_selection_epoch: Option<&str>,
        expected_authority: Option<&str>,
        force: RefreshForce,
    ) -> Result<(), XaiNativeAuthError> {
        let _flight = self.refresh_flight.lock().await;
        let request = match force {
            RefreshForce::IfDue => {
                let facts = login.read().await?;
                match facts.expected_fence() {
                    // Ready outside the lead: the custodian's IfDue would
                    // answer these facts again, so none is sent.
                    Some(_)
                        if ready_and_not_due(
                            &facts,
                            self.unix_now(),
                            ACCESS_REFRESH_LEAD_SECONDS,
                        ) =>
                    {
                        None
                    }
                    Some(expected) if facts.status == CustodyStatus::Ready => {
                        Some(RefreshRequest::IfDue { expected })
                    }
                    _ => return Err(lifecycle_error(facts.status)),
                }
            }
            RefreshForce::Always => Some(RefreshRequest::Operator),
            RefreshForce::WhileCurrent(generation) => {
                let facts = login.facts();
                let rejected = match (expected_account, expected_authority) {
                    (Some(account), Some(authority)) => {
                        expected_fence(account, authority, generation)
                    }
                    _ => facts.account_binding.map(|account_binding| ExpectedFence {
                        account_binding,
                        generation,
                    }),
                }
                .ok_or(XaiNativeAuthError::NotReady)?;
                let selection_epoch_digest = match (expected_selection_epoch, expected_authority) {
                    (Some(selection), Some(authority)) => Some(IdentityDigest::derive(
                        SELECTION_DOMAIN,
                        &[authority.as_bytes(), selection.as_bytes()],
                    )),
                    _ => facts.selection_epoch_digest,
                };
                Some(RefreshRequest::AfterRejection {
                    rejected,
                    selection_epoch_digest,
                })
            }
        };
        let facts = match request {
            Some(request) => login.refresh(request).await?,
            None => login.facts(),
        };
        if facts.status != CustodyStatus::Ready {
            return Err(lifecycle_error(facts.status));
        }
        let ready = login.ready()?;
        if expected_account.is_some_and(|account| account != ready.fence.account_binding()) {
            return Err(XaiNativeAuthError::AccountChanged);
        }
        if expected_selection_epoch.is_some_and(|selection| selection != ready.selection_epoch)
            || expected_authority.is_some_and(|authority| authority != ready.authority_id)
        {
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        Ok(())
    }

    /// The custodied counterpart of the leased route currency check, on the
    /// kept facts.
    pub(super) fn custodied_route_current(
        &self,
        login: &CustodiedLogin,
        expected_receipt: &CatalogReceiptCore,
        witness_failures: bool,
    ) -> Result<(), XaiNativeAuthError> {
        let reject = |label: &'static str| {
            if witness_failures {
                crate::xai::route::log_authority_rejection(label);
            }
        };
        let ready = match login.ready() {
            Ok(ready) => ready,
            Err(XaiNativeAuthError::NotLoggedIn) => {
                reject("native.route_current.fence_missing");
                return Err(XaiNativeAuthError::NotLoggedIn);
            }
            Err(_) => {
                reject("native.route_current.fence_status");
                return Err(XaiNativeAuthError::SelectionChanged);
            }
        };
        let fence = &ready.fence;
        if fence.generation() != expected_receipt.fence.generation() {
            reject("native.route_current.generation");
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        if fence.account_binding() != &expected_receipt.public.account {
            reject("native.route_current.account");
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        if *fence != expected_receipt.fence {
            reject("native.route_current.fence_binding");
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        if ready.selection_epoch != expected_receipt.selection_epoch
            || ready.authority_id != expected_receipt.authority_id
        {
            reject("native.route_current.stored_selection");
            return Err(XaiNativeAuthError::SelectionChanged);
        }
        let now = self.unix_now();
        let active = self
            .active_catalog_receipt(fence, &ready.selection_epoch, now)
            .inspect_err(|_| reject("native.route_current.catalog"))?;
        if active != *expected_receipt {
            reject("native.route_current.catalog");
            return Err(XaiNativeAuthError::CatalogUnavailable);
        }
        Ok(())
    }

    /// The custodied counterpart of the leased grant: the custodian's
    /// `authorization` field for the receipt's exact fence.
    pub(super) fn custodied_grant(
        &self,
        login: &CustodiedLogin,
        expected_receipt: &CatalogReceiptCore,
    ) -> Result<crate::xai::XaiSubscriptionCredentialGrant, crate::xai::XaiAuthError> {
        let ready = login.ready().map_err(|error| match error {
            XaiNativeAuthError::NotLoggedIn => crate::xai::XaiAuthError::MissingCredential,
            _ => crate::xai::XaiAuthError::BindingMismatch,
        })?;
        if ready.fence != expected_receipt.fence
            || ready.fence.account_binding() != &expected_receipt.public.account
            || ready.selection_epoch != expected_receipt.selection_epoch
            || ready.authority_id != expected_receipt.authority_id
        {
            return Err(crate::xai::XaiAuthError::BindingMismatch);
        }
        let now = self.unix_now();
        let active = self
            .active_catalog_receipt(&ready.fence, &ready.selection_epoch, now)
            .map_err(|_| crate::xai::XaiAuthError::BindingMismatch)?;
        if active != *expected_receipt {
            return Err(crate::xai::XaiAuthError::BindingMismatch);
        }
        if access_needs_refresh(ready.expires_at, now, ACCESS_REFRESH_LEAD_SECONDS) {
            return Err(crate::xai::XaiAuthError::MissingCredential);
        }
        Ok(crate::xai::XaiSubscriptionCredentialGrant::custodied(
            ready.authorization_field(),
        ))
    }
}
