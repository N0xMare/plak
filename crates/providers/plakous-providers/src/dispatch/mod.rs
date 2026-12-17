//! The one attempt loop every route dispatches through.
//!
//! [`run`] sends a route's sealed bytes: before each physical attempt the
//! [`DispatchGuard`] admits it (permit, fresh facts, due refresh, fence),
//! the credential fields come from the custodian at exactly that fence, the
//! route transport sends, the retry policy classifies the outcome and the
//! codec's decoder reads the stream. Wire grammar stays in the codec.

use std::sync::Arc;

use plakous_model::subscription_limit::{
    SubscriptionLimitError, SubscriptionRequestClass, SubscriptionRequestGate,
    SubscriptionRequestPermit,
};
use plakous_model::{ModelCallContext, ModelError, ModelErrorKind, StartModelCall};

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodySlot, ExpectedFence,
    IdentityDigest, RefreshRequest,
};
use crate::codec::{Lowered, WireCodec};
use crate::registry::RouteSpec;
use crate::transport::{RouteTransport, TransmissionFact};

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

    /// The custodied slot.
    #[must_use]
    pub const fn slot(&self) -> &CustodySlot {
        &self.slot
    }

    /// Current facts, read fresh.
    ///
    /// # Errors
    /// Propagates the custodian's refusal.
    pub async fn facts(&self) -> Result<AccountFacts, GuardError> {
        Ok(self.custodian.facts(&self.slot).await?)
    }

    /// Admits one physical attempt: reserves a permit, reads facts, runs a
    /// due refresh and captures the fence the attempt's fields must match.
    /// `input_tokens` bounds an inference permit.
    ///
    /// # Errors
    /// Refuses at the request limit or when the credential is not ready.
    pub async fn admit(
        &self,
        class: SubscriptionRequestClass,
        input_tokens: u64,
    ) -> Result<Admitted, GuardError> {
        let permit = match (&self.gate, class) {
            (None, _) => None,
            (Some(gate), SubscriptionRequestClass::Inference) => {
                Some(gate.acquire_inference(input_tokens.max(1))?)
            }
            (Some(gate), class) => Some(gate.acquire(class)?),
        };
        let facts = self.facts().await?;
        let expected = facts.expected_fence().ok_or(GuardError::NotReady)?;
        let facts = self
            .custodian
            .refresh(&self.slot, RefreshRequest::IfDue { expected })
            .await?;
        self.admitted(&facts, permit)
    }

    /// After the provider answered 401 to `rejected`, claims the call's one
    /// refresh of that exact generation and admits one more attempt.
    ///
    /// # Errors
    /// Refuses a second claim in the same call, and a refresh that left the
    /// rejected generation in place.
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
        let mut admitted = self.admit(class, input_tokens).await?;
        if admitted.fence.account_binding != rejected.fence.account_binding {
            admitted.permit = None;
            return Err(GuardError::Custody(CustodyError::AccountChanged));
        }
        Ok(admitted)
    }

    fn admitted(
        &self,
        facts: &AccountFacts,
        permit: Option<Box<dyn SubscriptionRequestPermit>>,
    ) -> Result<Admitted, GuardError> {
        let fence = facts.expected_fence().ok_or(GuardError::NotReady)?;
        facts.check_fence(&fence)?;
        Ok(Admitted {
            custodian: Arc::clone(&self.custodian),
            slot: self.slot.clone(),
            fence,
            selection_epoch_digest: facts.selection_epoch_digest,
            permit,
            authorized: false,
        })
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

    /// The credential fields at exactly the admitted fence. Authorizes the
    /// permit, so call it immediately before sending, once.
    ///
    /// # Errors
    /// Refuses when the fence moved or the permit cannot be authorized.
    pub async fn fields(&mut self) -> Result<CredentialFields, GuardError> {
        let fields = self.custodian.fields(&self.slot, &self.fence).await?;
        if let Some(permit) = &mut self.permit {
            permit.authorize_dispatch()?;
        }
        self.authorized = true;
        Ok(fields)
    }

    /// Ends the attempt. Only proof that nothing was sent refunds the
    /// permit; any other fact keeps the charge.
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

/// What remains of a settled attempt: the fence a 401 rejected.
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

/// Everything one logical call dispatches with.
pub struct Dispatch {
    /// The route.
    pub spec: &'static RouteSpec,
    /// The route's codec.
    pub codec: &'static dyn WireCodec,
    /// The sealed request.
    pub lowered: Arc<Lowered>,
    /// Non-secret route headers, already added by the route's hook.
    pub headers: crate::registry::HeaderList,
    /// This call's guard.
    pub guard: DispatchGuard,
    /// Direct or through a credential gateway.
    pub transport: RouteTransport,
    /// The request class the call is metered as.
    pub class: SubscriptionRequestClass,
}

/// Runs one logical call: the attempt loop over `dispatch`.
///
/// Until the loop lands every call refuses unsent, so no route can reach
/// upstream through an unfinished path.
pub fn run(dispatch: Dispatch, call: ModelCallContext) -> StartModelCall {
    Box::pin(async move {
        let _ = (dispatch, call);
        Err(ModelError::new(
            ModelErrorKind::Unavailable,
            "the route dispatch loop is not available in this build",
        ))
    })
}

#[cfg(test)]
#[allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "unit tests may assert with expect/unwrap"
)]
mod tests;
