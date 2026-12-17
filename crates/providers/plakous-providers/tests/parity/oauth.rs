//! The subscription routes, opened through their public custodied
//! constructors over a fixture custodian.
//!
//! The custodian answers the non-secret facts the route reads and one
//! synthetic access token, as a gateway or local custody would for a Ready
//! login. It never refreshes. The request bytes are those a custodied route
//! sends, which a gateway relays unchanged.

use std::collections::BTreeMap;
use std::sync::Arc;

use plakous_model::subscription_limit::{
    InMemorySubscriptionRequestGate, SubscriptionGateClock, SubscriptionRequestLimits,
};
use plakous_providers::auth::CredentialGeneration;
use plakous_providers::auth::custody::{
    AccountFacts, Consent, CredentialCustodian, CredentialField, CredentialFields, CustodyError,
    CustodyFuture, CustodySlot, CustodyStatus, ExpectedFence, IdentityDigest, ProfileFacts,
    RefreshRequest,
};

use super::TestResult;

/// A Ready login with fixed facts and one bearer field.
pub struct FixtureCustodian {
    facts: AccountFacts,
    fields: Vec<(&'static str, &'static str)>,
}

impl FixtureCustodian {
    /// A Ready login for `slot` under the accepted `profile`.
    pub fn ready(
        slot: &CustodySlot,
        profile: (&str, &str),
        wire_identity: &[(&str, &str)],
        fields: Vec<(&'static str, &'static str)>,
    ) -> TestResult<Self> {
        let digest = |label: &str| IdentityDigest::derive(b"plakous-parity", &[label.as_bytes()]);
        Ok(Self {
            facts: AccountFacts {
                slot: slot.clone(),
                status: CustodyStatus::Ready,
                generation: Some(CredentialGeneration::new(1)?),
                access_expires_at_unix_ms: Some(4_102_444_800_000),
                selection_epoch_digest: Some(digest("selection")),
                account_binding: Some(digest("account")),
                credential_authority: Some(digest("authority")),
                profile: Some(ProfileFacts {
                    id: profile.0.to_owned(),
                    contract_revision: profile.1.to_owned(),
                    consent: Consent::Current,
                    review_expires_at_unix_ms: None,
                }),
                key: None,
                wire_identity: wire_identity
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect::<BTreeMap<_, _>>(),
            },
            fields,
        })
    }
}

impl CredentialCustodian for FixtureCustodian {
    fn facts<'a>(&'a self, _slot: &'a CustodySlot) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { Ok(self.facts.clone()) })
    }

    fn refresh<'a>(
        &'a self,
        _slot: &'a CustodySlot,
        _request: RefreshRequest,
    ) -> CustodyFuture<'a, AccountFacts> {
        Box::pin(async move { Ok(self.facts.clone()) })
    }

    fn fields<'a>(
        &'a self,
        _slot: &'a CustodySlot,
        expected: &'a ExpectedFence,
    ) -> CustodyFuture<'a, CredentialFields> {
        Box::pin(async move {
            if Some(*expected) != self.facts.expected_fence() {
                return Err(CustodyError::AccountChanged);
            }
            let mut fields = CredentialFields::new();
            for (name, value) in &self.fields {
                let field = if *name == "authorization" {
                    CredentialField::bearer(value.as_bytes())
                } else {
                    CredentialField::exact(value.as_bytes().to_vec())
                };
                fields.push(name, field);
            }
            Ok(fields)
        })
    }
}

struct ZeroClock;

impl SubscriptionGateClock for ZeroClock {
    fn now(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }
}

/// A request gate generous enough for every plan.
pub fn request_gate() -> TestResult<Arc<InMemorySubscriptionRequestGate>> {
    Ok(Arc::new(InMemorySubscriptionRequestGate::new(
        SubscriptionRequestLimits::new(4, 8, 16, 1_000_000, None, 0)?,
        Arc::new(ZeroClock),
    )))
}
