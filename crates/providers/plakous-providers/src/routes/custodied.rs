//! A subscription login a credential gateway holds, as the custodian its
//! route dispatches through: facts from the last settled read, and an
//! `IfDue` refresh answered locally while the token is not due.

use std::sync::Arc;

use plakous_model::Clock;

use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialFields, CustodyError, CustodyFuture, CustodySlot,
    CustodyStatus, ExpectedFence, RefreshRequest, login,
};
use crate::oauth::OAuthProvider;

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

pub(crate) struct Remote {
    pub(crate) account: login::CustodiedAccount<CustodyError>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) provider: &'static dyn OAuthProvider,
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
        Box::pin(async move {
            let facts = self.facts(slot).await?;
            if let RefreshRequest::IfDue { expected } = request
                && facts.expected_fence() == Some(expected)
                && login::ready_and_not_due(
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
            self.account.fields(expected).await
        })
    }
}

/// A login dispatches only while its catalog receipt continues.
pub(crate) struct AdmittedLogin {
    pub(crate) custodian: Arc<dyn CredentialCustodian>,
    pub(crate) clock: Arc<dyn Clock>,
    pub(crate) receipt: crate::oauth::catalog::Receipt,
    /// Dispatch only the bearer, for a route whose other credential fields
    /// belong to its catalog and usage reads alone.
    pub(crate) bearer_only: bool,
}
impl AdmittedLogin {
    fn check(&self, facts: AccountFacts) -> Result<AccountFacts, CustodyError> {
        if self.receipt.continues(&facts, self.clock.now().seconds()) {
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
