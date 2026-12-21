//! A platform key is pinned at configuration and cannot be renewed on 401.
use crate::auth::api_key::ApiKeyFuture;
use crate::auth::custody::{
    AccountFacts, CredentialCustodian, CredentialField, CredentialFields, CustodyError,
    CustodyFuture, CustodySlot, ExpectedFence, RefreshRequest,
};

pub(super) trait Grant: Send + Sync {
    fn prepare(&self) -> ApiKeyFuture<'_>;
    fn current(&self) -> bool;
    fn bearer(&self) -> Result<CredentialField, CustodyError>;
}

pub(super) struct PlatformKey<K> {
    pub(super) grant: K,
    pub(super) facts: AccountFacts,
}

impl<K: Grant> CredentialCustodian for PlatformKey<K> {
    fn facts<'a>(&'a self, slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            if slot != &self.facts.slot {
                return Err(CustodyError::UnknownAccount);
            }
            self.grant
                .prepare()
                .await
                .map_err(|_| CustodyError::Unavailable)?;
            if !self.grant.current() {
                return Err(CustodyError::AccountChanged);
            }
            Ok(self.facts.clone())
        })
    }

    fn refresh<'a>(
        &'a self,
        slot: &'a CustodySlot,
        request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move {
            let RefreshRequest::IfDue { expected } = request else {
                return Err(CustodyError::Disabled);
            };
            if slot != &self.facts.slot {
                return Err(CustodyError::UnknownAccount);
            }
            self.facts.check_fence(&expected)?;
            Ok(self.facts.clone())
        })
    }

    fn fields<'a>(
        &'a self,
        slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            self.facts(slot).await?.check_fence(expected)?;
            let mut fields = CredentialFields::new();
            fields.push("authorization", self.grant.bearer()?);
            Ok(fields)
        })
    }
}
