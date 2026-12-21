//! Credential and permit admission for every physical attempt.
//!
//! [`DispatchGuard::admit`] fences a logical call once: permit, due refresh,
//! account binding and generation. Later attempts are readmitted at that
//! fence, so a credential that moved or rotated refuses unsent in
//! [`Admitted::fields`]. Only a 401 moves it, through the one claimed refresh.

#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
use std::future::Future;
#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
use std::pin::Pin;
use std::sync::Arc;

use plakous_model::subscription_limit::{
    SubscriptionLimitError, SubscriptionRequestClass, SubscriptionRequestGate,
    SubscriptionRequestPermit,
};

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodySlot, CustodyStatus,
    ExpectedFence, IdentityDigest, RefreshRequest,
};
use crate::transport::TransmissionFact;

/// Why the guard refused a physical attempt. Nothing was sent.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum GuardError {
    /// The request gate refused a permit or its authorization.
    #[error("the subscription request limit refused the attempt")]
    Limit(#[from] SubscriptionLimitError),
    /// The custodian refused.
    #[error(transparent)]
    Custody(#[from] CustodyError),
    /// The credential has no account binding or generation to fence.
    #[error("the credential is not ready")]
    NotReady,
    /// This logical call already spent its one refresh after a 401.
    #[error("the credential was already refreshed once for this call")]
    AlreadyRefreshed,
    /// The refresh after a 401 left the rejected generation in place.
    #[error("the provider rejected the credential and no newer one is available")]
    StillRejected,
}

/// Catalog-admitted login boundary kept inside `dispatch` so `dispatch` does
/// not depend on `routes`.
#[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
pub(crate) trait CatalogLogin: CredentialCustodian + Send + Sync {
    fn fence(&self) -> ExpectedFence;
    fn gate(&self) -> Option<Arc<dyn SubscriptionRequestGate>>;
    fn revalidate<'a>(
        &'a self,
        slot: &'a CustodySlot,
        checked: u64,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<AccountFacts, plakous_model::RuntimeModelAuthorityError>>
                + Send
                + 'a,
        >,
    >;
}

/// Admits the physical attempts of one logical call against one custodied
/// slot. Make one per call with [`DispatchGuard::for_call`]: the single
/// refresh after a 401 is counted per guard.
#[derive(Clone)]
pub struct DispatchGuard {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    gate: Option<Arc<dyn SubscriptionRequestGate>>,
    refreshed_after_rejection: bool,
    identity: Option<Arc<AccountFacts>>,
    #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
    login: Option<Arc<dyn CatalogLogin>>,
    prepared: Option<ExpectedFence>,
    expiry: Option<(Arc<dyn plakous_model::Clock>, plakous_model::Timestamp)>,
}

impl DispatchGuard {
    /// A guard over `slot` at `custodian`; `gate`, when present, meters
    /// every physical attempt.
    #[must_use]
    pub fn new(
        custodian: Arc<dyn CredentialCustodian>,
        slot: CustodySlot,
        gate: Option<Arc<dyn SubscriptionRequestGate>>,
    ) -> Self {
        Self {
            custodian,
            slot,
            gate,
            refreshed_after_rejection: false,
            identity: None,
            #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
            login: None,
            prepared: None,
            expiry: None,
        }
    }

    /// A fresh guard for one logical call over the same slot.
    #[must_use]
    pub fn for_call(&self) -> Self {
        Self {
            refreshed_after_rejection: false,
            #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
            prepared: self.login.as_ref().map(|login| login.fence()),
            ..self.clone()
        }
    }

    #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
    pub(crate) fn catalog<L: CatalogLogin + 'static>(login: L, slot: CustodySlot) -> Self {
        let login = Arc::new(login);
        let gate = login.gate();
        let custodian: Arc<dyn CredentialCustodian> = login.clone();
        Self {
            login: Some(login),
            ..Self::new(custodian, slot, gate)
        }
    }

    pub(crate) fn for_preparation(
        &self,
        generation: u64,
    ) -> Result<Self, plakous_model::RuntimeModelAuthorityError> {
        let guard = self.for_call();
        if guard
            .prepared
            .is_some_and(|fence| fence.generation.get() != generation)
        {
            return Err(plakous_model::RuntimeModelAuthorityError::Stale);
        }
        Ok(guard)
    }

    pub(crate) async fn revalidate(
        &self,
        checked: plakous_model::Timestamp,
    ) -> Result<AccountFacts, plakous_model::RuntimeModelAuthorityError> {
        if self
            .expiry
            .as_ref()
            .is_some_and(|(clock, at)| checked.max(clock.now()) >= *at)
        {
            return Err(plakous_model::RuntimeModelAuthorityError::Stale);
        }
        #[cfg(any(feature = "openai-native-auth", feature = "xai-native-auth"))]
        if let Some(login) = &self.login {
            return login.revalidate(&self.slot, checked.seconds()).await;
        }
        self.facts().await.map_err(|error| match error {
            GuardError::Custody(CustodyError::AccountChanged) => {
                plakous_model::RuntimeModelAuthorityError::AccountChanged
            }
            _ => plakous_model::RuntimeModelAuthorityError::Unreachable,
        })
    }

    pub(crate) fn bind(mut self, facts: AccountFacts) -> Self {
        self.identity = Some(Arc::new(facts));
        self
    }

    pub(crate) fn until(
        mut self,
        clock: Arc<dyn plakous_model::Clock>,
        expiry: plakous_model::Timestamp,
    ) -> Self {
        self.expiry = Some((clock, expiry));
        self
    }

    pub(crate) fn expires_at(&self) -> Option<plakous_model::Timestamp> {
        self.expiry.as_ref().map(|(_, at)| *at)
    }

    fn check(&self, facts: &AccountFacts) -> Result<(), GuardError> {
        if facts.slot != self.slot
            || self.identity.as_ref().is_some_and(|old| {
                if facts.status != CustodyStatus::Ready {
                    return facts.account_binding.is_some()
                        && old.account_binding != facts.account_binding;
                }
                old.account_binding != facts.account_binding
                    || old.wire_identity != facts.wire_identity
                    || old.credential_authority != facts.credential_authority
                    || old.selection_epoch_digest != facts.selection_epoch_digest
            })
        {
            return Err(CustodyError::AccountChanged.into());
        }
        if let Some(expected) = self.prepared {
            if facts
                .account_binding
                .is_some_and(|account| account != expected.account_binding)
            {
                return Err(CustodyError::AccountChanged.into());
            }
            facts.check_fence(&expected)?;
        }
        Ok(())
    }

    /// Current facts, read fresh.
    pub async fn facts(&self) -> Result<AccountFacts, GuardError> {
        let facts = self.custodian.facts(&self.slot).await?;
        self.check(&facts)?;
        Ok(facts)
    }

    /// Admits a call's first physical attempt: a permit bounded by
    /// `input_tokens`, fresh facts, a due refresh and the fence.
    pub async fn admit(
        &self,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Admitted, GuardError> {
        let permit = self.permit(class, input_tokens)?;
        let before = self.facts().await?;
        let expected = before.expected_fence().ok_or(GuardError::NotReady)?;
        let facts = self
            .custodian
            .refresh(&self.slot, RefreshRequest::IfDue { expected })
            .await?;
        self.check(&facts)?;
        if facts.generation < before.generation
            || facts.selection_epoch_digest != before.selection_epoch_digest
            || facts.wire_identity != before.wire_identity
            || facts.credential_authority != before.credential_authority
        {
            return Err(CustodyError::AccountChanged.into());
        }
        let fence = ExpectedFence {
            generation: facts.generation.ok_or(GuardError::NotReady)?,
            ..expected
        };
        facts.check_fence(&fence)?;
        Ok(self.admitted(fence, facts.selection_epoch_digest, permit))
    }

    /// Admits another physical attempt at the fence `previous` was sent at,
    /// with a fresh permit and no refresh.
    pub fn readmit(
        &self,
        previous: &Settled,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Admitted, GuardError> {
        let permit = self.permit(class, input_tokens)?;
        Ok(self.admitted(previous.fence, previous.selection_epoch_digest, permit))
    }

    /// After a 401 to `rejected`, claims the call's one `AfterRejection`
    /// refresh of that generation and admits one more attempt. Refuses a
    /// second claim, an unchanged generation and another account.
    pub async fn on_unauthorized(
        &mut self,
        rejected: &Settled,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Admitted, GuardError> {
        if self.refreshed_after_rejection {
            return Err(GuardError::AlreadyRefreshed);
        }
        self.refreshed_after_rejection = true;
        let facts = self
            .custodian
            .refresh(
                &self.slot,
                RefreshRequest::AfterRejection {
                    rejected: rejected.fence,
                    selection_epoch_digest: rejected.selection_epoch_digest,
                },
            )
            .await?;
        self.check(&facts)?;
        if facts.generation <= Some(rejected.fence.generation) {
            return Err(GuardError::StillRejected);
        }
        let fence = ExpectedFence {
            generation: facts.generation.ok_or(GuardError::NotReady)?,
            ..rejected.fence
        };
        facts.check_fence(&fence)?;
        if facts.selection_epoch_digest != rejected.selection_epoch_digest {
            return Err(GuardError::Custody(CustodyError::AccountChanged));
        }
        Ok(self.admitted(
            fence,
            facts.selection_epoch_digest,
            self.permit(class, input_tokens)?,
        ))
    }

    fn permit(
        &self,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Option<Box<dyn SubscriptionRequestPermit>>, GuardError> {
        if self
            .expiry
            .as_ref()
            .is_some_and(|(clock, at)| clock.now() >= *at)
        {
            return Err(GuardError::NotReady);
        }
        Ok(match (&self.gate, class) {
            (None, _) => None,
            (Some(gate), SubscriptionRequestClass::Inference) => {
                Some(gate.acquire_inference(input_tokens.max(1))?)
            }
            (Some(gate), class) => Some(gate.acquire(class)?),
        })
    }

    fn admitted(
        &self,
        fence: ExpectedFence,
        selection_epoch_digest: Option<IdentityDigest>,
        permit: Option<Box<dyn SubscriptionRequestPermit>>,
    ) -> Admitted {
        Admitted {
            custodian: Arc::clone(&self.custodian),
            slot: self.slot.clone(),
            fence,
            selection_epoch_digest,
            permit,
            authorized: false,
            expiry: self.expiry.clone(),
        }
    }
}

/// One admitted physical attempt.
pub struct Admitted {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    fence: ExpectedFence,
    selection_epoch_digest: Option<IdentityDigest>,
    permit: Option<Box<dyn SubscriptionRequestPermit>>,
    authorized: bool,
    expiry: Option<(Arc<dyn plakous_model::Clock>, plakous_model::Timestamp)>,
}

impl Admitted {
    /// The fence the attempt was admitted at.
    #[must_use]
    pub const fn fence(&self) -> &ExpectedFence {
        &self.fence
    }

    /// The credential fields at exactly the admitted fence, revalidated by the
    /// custodian. Authorizes the permit: call it once, just before sending.
    pub async fn fields(&mut self) -> Result<CredentialFields, GuardError> {
        let fields = self.custodian.fields(&self.slot, &self.fence).await?;
        if self
            .expiry
            .as_ref()
            .is_some_and(|(clock, at)| clock.now() >= *at)
        {
            return Err(GuardError::NotReady);
        }
        if let Some(permit) = &mut self.permit {
            permit.authorize_dispatch()?;
        }
        self.authorized = true;
        Ok(fields)
    }

    /// Ends the attempt. Only `NotStarted` refunds the permit:
    /// `RequestIncomplete` and `MayHaveTransmitted` keep the charge.
    #[must_use]
    pub fn settle(mut self, sent: TransmissionFact) -> Settled {
        if self.authorized
            && sent == TransmissionFact::NotStarted
            && let Some(permit) = &mut self.permit
        {
            // A failed refund keeps the charge, the conservative outcome.
            let _ = permit.refund_not_started();
        }
        Settled {
            fence: self.fence,
            selection_epoch_digest: self.selection_epoch_digest,
        }
    }
}

/// What remains of a settled attempt: the fence it was sent at.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Settled {
    fence: ExpectedFence,
    selection_epoch_digest: Option<IdentityDigest>,
}

impl Settled {
    /// The fence the attempt was sent at.
    #[must_use]
    pub const fn fence(&self) -> &ExpectedFence {
        &self.fence
    }
}
