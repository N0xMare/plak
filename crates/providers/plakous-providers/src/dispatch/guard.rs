//! Credential and permit admission for every physical attempt.
//!
//! [`DispatchGuard::admit`] fences a logical call once: permit, due refresh,
//! account binding and generation. Later attempts are readmitted at that
//! fence, so a credential that moved or rotated refuses unsent in
//! [`Admitted::fields`]. Only a 401 moves it, through the one claimed refresh.

use std::sync::Arc;

use plakous_model::subscription_limit::{
    SubscriptionLimitError, SubscriptionRequestClass, SubscriptionRequestGate,
    SubscriptionRequestPermit,
};

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodySlot, ExpectedFence,
    IdentityDigest, RefreshRequest,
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

/// Admits the physical attempts of one logical call against one custodied
/// slot. Make one per call with [`DispatchGuard::for_call`]: the single
/// refresh after a 401 is counted per guard.
pub struct DispatchGuard {
    custodian: Arc<dyn CredentialCustodian>,
    slot: CustodySlot,
    gate: Option<Arc<dyn SubscriptionRequestGate>>,
    refreshed_after_rejection: bool,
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
        }
    }

    /// A fresh guard for one logical call over the same slot.
    #[must_use]
    pub fn for_call(&self) -> Self {
        Self::new(
            Arc::clone(&self.custodian),
            self.slot.clone(),
            self.gate.clone(),
        )
    }

    /// Current facts, read fresh.
    pub async fn facts(&self) -> Result<AccountFacts, GuardError> {
        Ok(self.custodian.facts(&self.slot).await?)
    }

    /// Admits a call's first physical attempt: a permit bounded by
    /// `input_tokens`, fresh facts, a due refresh and the fence.
    pub async fn admit(
        &self,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Admitted, GuardError> {
        let permit = self.permit(class, input_tokens)?;
        let facts = self.facts().await?;
        let expected = facts.expected_fence().ok_or(GuardError::NotReady)?;
        let facts = self
            .custodian
            .refresh(&self.slot, RefreshRequest::IfDue { expected })
            .await?;
        let fence = facts.expected_fence().ok_or(GuardError::NotReady)?;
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
        if facts.generation == Some(rejected.fence.generation) {
            return Err(GuardError::StillRejected);
        }
        let admitted = self.admit(class, input_tokens).await?;
        if admitted.fence.account_binding != rejected.fence.account_binding {
            return Err(GuardError::Custody(CustodyError::AccountChanged));
        }
        Ok(admitted)
    }

    fn permit(
        &self,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Option<Box<dyn SubscriptionRequestPermit>>, GuardError> {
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
